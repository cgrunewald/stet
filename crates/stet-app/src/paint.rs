//! Drawing a `Frame` on a desktop: into a gpui window, and in software for
//! the pictures `--screenshot` and `stet ctl shot` take of it.
//!
//! Text is shaped and rasterized here (`text.rs`), not by gpui, so a line
//! breaks and measures the same everywhere stet runs. gpui gets each glyph as a
//! small picture and keeps it on the graphics card.

use crate::images::Decoded;
use crate::text::{Fonts, LineLayout};
use crate::view::{Frame, Layer, Quad, linear};
use cosmic_text::{Buffer, CacheKey, Color, SwashContent, SwashImage};
use gpui::{Bounds, ContentMask, Corners, Pixels, RenderImage, Rgba, Window, point, px, size};
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use stet_core::theme::Rgb;

/// Pictures in a document have slightly rounded corners.
const PICTURE_RADIUS: f32 = 4.0;
/// A glyph not drawn for this many frames gives its place up.
const GLYPH_FRAMES: u64 = 240;

/// The pictures ready to draw, by the id the view gave them.
#[derive(Default)]
pub struct Pictures {
    held: HashMap<u64, Arc<RenderImage>>,
    /// Let go of here, and still to be let go of by the window.
    gone: Vec<Arc<RenderImage>>,
}

impl Pictures {
    pub fn add(&mut self, picture: Decoded) {
        let mut pixels = picture.rgba;
        pixels.as_chunks_mut::<4>().0.iter_mut().for_each(|p| p.swap(0, 2));
        if let Some(image) = image::RgbaImage::from_raw(picture.width, picture.height, pixels) {
            let image = Arc::new(RenderImage::new(vec![image::Frame::new(image)]));
            self.gone.extend(self.held.insert(picture.id, image));
        }
    }

    pub fn drop_all(&mut self, ids: &[u64]) {
        self.gone.extend(ids.iter().filter_map(|id| self.held.remove(id)));
    }
}

fn encode(linear: f32) -> f32 {
    if linear <= 0.003_130_8 {
        linear * 12.92
    } else {
        1.055 * linear.powf(1.0 / 2.4) - 0.055
    }
}

fn mix(from: f32, to: f32, by: f32) -> f32 {
    from + (to - from) * by
}

/// Calls `draw` with each glyph of the layer's text: which one, where its
/// origin is in pixels, its colour, and the rectangle it is clipped to.
fn each_glyph(
    layer: &Layer,
    layouts: &HashMap<u64, LineLayout>,
    origin: (f32, f32),
    mut draw: impl FnMut(CacheKey, i32, i32, Color, [i32; 4]),
) {
    for item in &layer.texts {
        let Some(layout) = layouts.get(&item.key) else { continue };
        let clip = [
            (item.clip[0] + origin.0) as i32,
            (item.clip[1] + origin.1) as i32,
            (item.clip[2] + origin.0) as i32,
            (item.clip[3] + origin.1) as i32,
        ];
        let mut buffer = |buffer: &Buffer, x: f32, y: f32| {
            let (left, top) = (item.left + x + origin.0, item.top + y + origin.1);
            let shows = |run: &cosmic_text::LayoutRun| {
                let start = (top + run.line_top) as i32;
                start <= clip[3] && clip[1] <= start + run.line_height as i32
            };
            for run in buffer
                .layout_runs()
                .skip_while(|run| !shows(run))
                .take_while(|run| shows(run))
            {
                let baseline = run.line_y.round() as i32;
                for glyph in run.glyphs {
                    let at = glyph.physical((left, top), 1.0);
                    let color = glyph.color_opt.unwrap_or(item.color);
                    draw(at.cache_key, at.x, at.y + baseline, color, clip);
                }
            }
        };
        // A table row is its cells; any other line is one buffer.
        if layout.cells.is_empty() {
            buffer(&layout.buffer, 0.0, 0.0);
        }
        for cell in &layout.cells {
            buffer(&cell.buffer, cell.x, cell.y);
        }
    }
}

// ----- in a window ----------------------------------------------------------

/// gpui blends colours as they are stored; stet's are chosen to blend as light
/// does. Over a known background the two can be made to agree: these are the
/// theme's background and text, as stored.
#[derive(Clone, Copy, PartialEq)]
struct Ground {
    back: Rgb,
    text: Rgb,
}

fn stored(rgb: Rgb) -> [f32; 3] {
    [rgb.0, rgb.1, rgb.2].map(|c| c as f32 / 255.0)
}

impl Ground {
    /// The colour that, blended gpui's way, comes out as `color` (linear)
    /// would have over both the theme's background and its text.
    fn flat(&self, color: [f32; 4]) -> Rgba {
        let alpha = color[3].clamp(0.0, 1.0);
        let shade = [color[0], color[1], color[2]].map(encode);
        let rgba = |[r, g, b]: [f32; 3], a: f32| Rgba { r, g, b, a };
        if alpha >= 0.999 || alpha <= 0.0 {
            return rgba(shade, alpha);
        }
        let over = |ground: Rgb| {
            let ground = linear(ground, 1.0);
            [0, 1, 2].map(|c| encode(mix(ground[c], color[c], alpha)))
        };
        let (back, text) = (stored(self.back), stored(self.text));
        let (on_back, on_text) = (over(self.back), over(self.text));
        // How much of the difference between the two still shows through.
        let (mut shown, mut whole) = (0.0, 0.0);
        for c in 0..3 {
            shown += (on_text[c] - on_back[c]) * (text[c] - back[c]);
            whole += (text[c] - back[c]) * (text[c] - back[c]);
        }
        let alpha = if whole > 0.01 {
            (1.0 - shown / whole).clamp(0.004, 1.0)
        } else {
            alpha
        };
        // Never so weak that the colour it takes to reach the right shade over
        // the background is brighter or darker than any there is.
        let alpha = (0..3).fold(alpha, |alpha, c| {
            let moved = on_back[c] - back[c];
            let room = if moved < 0.0 { back[c] } else { 1.0 - back[c] };
            alpha.max((moved.abs() / room.max(0.001)).min(1.0))
        });
        rgba(
            [0, 1, 2].map(|c| ((on_back[c] - back[c] * (1.0 - alpha)) / alpha).clamp(0.0, 1.0)),
            alpha,
        )
    }

    /// For each coverage a glyph's edge can have, the one that makes gpui's
    /// blend of `ink` over the background match blending as light.
    fn coverage(&self, ink: Color) -> [u8; 256] {
        let rgb = Rgb(ink.r(), ink.g(), ink.b());
        let (to, from) = (linear(rgb, 1.0), linear(self.back, 1.0));
        let (ink_at, back_at) = (stored(rgb), stored(self.back));
        let opacity = ink.a() as f32 / 255.0;
        let whole: f32 = (0..3).map(|c| (ink_at[c] - back_at[c]).powi(2)).sum();
        std::array::from_fn(|covered| {
            let covered = covered as f32 / 255.0 * opacity;
            let shown = if whole > 0.01 {
                (0..3)
                    .map(|c| (encode(mix(from[c], to[c], covered)) - back_at[c]) * (ink_at[c] - back_at[c]))
                    .sum::<f32>()
                    / whole
            } else {
                covered
            };
            (shown.clamp(0.0, 1.0) * 255.0).round() as u8
        })
    }
}

struct Sprite {
    /// `None` for a glyph with nothing to draw, such as a space.
    image: Option<Arc<RenderImage>>,
    left: i32,
    top: i32,
    width: i32,
    height: i32,
    used: u64,
}

/// Draws frames into a gpui window, and keeps the glyphs it has rasterized.
pub struct Painter {
    sprites: HashMap<(CacheKey, u32), Sprite>,
    coverage: HashMap<u32, [u8; 256]>,
    ground: Ground,
    frame: u64,
}

impl Default for Painter {
    fn default() -> Painter {
        let none = Rgb(0, 0, 0);
        Painter {
            sprites: HashMap::new(),
            coverage: HashMap::new(),
            ground: Ground { back: none, text: none },
            frame: 0,
        }
    }
}

/// A rectangle of pixels in gpui's points. gpui rounds pictures out to whole
/// pixels, so one that is already on them is held a hair inside, or an error
/// in the last digit would push it onto the next.
fn on_pixels(x: i32, y: i32, width: i32, height: i32, scale: f32) -> Bounds<Pixels> {
    const HAIR: f32 = 0.02;
    Bounds {
        origin: point(px((x as f32 + HAIR) / scale), px((y as f32 + HAIR) / scale)),
        size: size(
            px((width as f32 - 2.0 * HAIR) / scale),
            px((height as f32 - 2.0 * HAIR) / scale),
        ),
    }
}

fn in_points([x, y, w, h]: [f32; 4], scale: f32) -> Bounds<Pixels> {
    Bounds {
        origin: point(px(x / scale), px(y / scale)),
        size: size(px(w / scale), px(h / scale)),
    }
}

impl Painter {
    /// Draws `frame`, whose measures are in pixels, over the whole window.
    pub fn paint(
        &mut self,
        window: &mut Window,
        frame: &Frame,
        (back, text): (Rgb, Rgb),
        pictures: &mut Pictures,
        layouts: &HashMap<u64, LineLayout>,
        fonts: &mut Fonts,
    ) {
        self.frame += 1;
        let ground = Ground { back, text };
        if ground != self.ground {
            self.ground = ground;
            self.coverage.clear();
            for (_, sprite) in self.sprites.drain() {
                pictures.gone.extend(sprite.image);
            }
        }
        let scale = window.scale_factor();
        let whole = Bounds {
            origin: point(px(0.0), px(0.0)),
            size: window.viewport_size(),
        };
        window.paint_quad(gpui::fill(whole, self.ground.flat(frame.clear)));
        for layer in [&frame.base, &frame.over] {
            window.paint_layer(whole, |window| self.quads(window, &layer.back, scale));
            let clip = ContentMask {
                bounds: in_points(layer.image_clip, scale),
            };
            window.with_content_mask(Some(clip), |window| {
                for (id, rect) in &layer.images {
                    if let Some(image) = pictures.held.get(id) {
                        let _ = window.paint_image(
                            in_points(*rect, scale),
                            Corners::all(px(PICTURE_RADIUS / scale)),
                            image.clone(),
                            0,
                            false,
                        );
                    }
                }
            });
            window.paint_layer(whole, |window| self.text(window, layer, layouts, fonts, scale));
            window.paint_layer(whole, |window| self.quads(window, &layer.front, scale));
        }
        if self.frame.is_multiple_of(60) {
            let oldest = self.frame.saturating_sub(GLYPH_FRAMES);
            self.sprites.retain(|_, sprite| {
                let keep = sprite.used >= oldest;
                if !keep {
                    pictures.gone.extend(sprite.image.take());
                }
                keep
            });
        }
        for image in pictures.gone.drain(..) {
            let _ = window.drop_image(image);
        }
    }

    fn quads(&self, window: &mut Window, quads: &[Quad], scale: f32) {
        for quad in quads {
            let [_, _, w, h] = quad.rect;
            if w <= 0.0 || h <= 0.0 || quad.color[3] <= 0.0 {
                continue;
            }
            // Without any radius gpui leaves out the softening of edges that
            // fall between pixels.
            let radius = quad.radius.min(w / 2.0).min(h / 2.0).max(0.01);
            window.paint_quad(
                gpui::fill(in_points(quad.rect, scale), self.ground.flat(quad.color)).corner_radii(px(radius / scale)),
            );
        }
    }

    fn text(
        &mut self,
        window: &mut Window,
        layer: &Layer,
        layouts: &HashMap<u64, LineLayout>,
        fonts: &mut Fonts,
        scale: f32,
    ) {
        each_glyph(layer, layouts, (0.0, 0.0), |key, x, y, color, clip| {
            // Fading text passes through a few strengths, not every one.
            let faded = if color.a() == 255 { 255 } else { color.a() & 0xf0 };
            if faded == 0 {
                return;
            }
            let color = Color::rgba(color.r(), color.g(), color.b(), faded);
            let sprite = self.sprites.entry((key, color.0)).or_insert_with(|| {
                let coverage = self
                    .coverage
                    .entry(color.0)
                    .or_insert_with(|| self.ground.coverage(color));
                sprite(fonts.swash.get_image_uncached(&mut fonts.system, key), color, coverage)
            });
            sprite.used = self.frame;
            let Some(image) = &sprite.image else { return };
            let (x, y) = (x + sprite.left, y - sprite.top);
            if x > clip[2] || y > clip[3] || x + sprite.width < clip[0] || y + sprite.height < clip[1] {
                return;
            }
            let bounds = on_pixels(x, y, sprite.width, sprite.height, scale);
            let mask = ContentMask {
                bounds: in_points(
                    [
                        clip[0] as f32,
                        clip[1] as f32,
                        (clip[2] - clip[0]).max(0) as f32,
                        (clip[3] - clip[1]).max(0) as f32,
                    ],
                    scale,
                ),
            };
            window.with_content_mask(Some(mask), |window| {
                let _ = window.paint_image(bounds, Corners::default(), image.clone(), 0, false);
            });
        });
    }
}

fn sprite(glyph: Option<SwashImage>, color: Color, coverage: &[u8; 256]) -> Sprite {
    let empty = Sprite {
        image: None,
        left: 0,
        top: 0,
        width: 0,
        height: 0,
        used: 0,
    };
    let Some(glyph) = glyph else { return empty };
    let place = glyph.placement;
    let pixels: Vec<u8> = match glyph.content {
        SwashContent::Mask => glyph
            .data
            .iter()
            .flat_map(|covered| [color.b(), color.g(), color.r(), coverage[*covered as usize]])
            .collect(),
        // An emoji: its own colours.
        SwashContent::Color | SwashContent::SubpixelMask => glyph
            .data
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|[r, g, b, a]| [*b, *g, *r, *a])
            .collect(),
    };
    match image::RgbaImage::from_raw(place.width, place.height, pixels) {
        Some(image) if place.width > 0 && place.height > 0 => Sprite {
            image: Some(Arc::new(RenderImage::new(vec![image::Frame::new(image)]))),
            left: place.left,
            top: place.top,
            width: place.width as i32,
            height: place.height as i32,
            used: 0,
        },
        _ => empty,
    }
}

// ----- in software ----------------------------------------------------------

/// Stored bytes to light, and back.
struct Curve {
    light: [f32; 256],
    stored: Vec<u8>,
}

impl Curve {
    const STEPS: usize = 1 << 14;

    fn get() -> &'static Curve {
        static CURVE: OnceLock<Curve> = OnceLock::new();
        CURVE.get_or_init(|| Curve {
            light: std::array::from_fn(|c| linear(Rgb(c as u8, 0, 0), 1.0)[0]),
            stored: (0..=Curve::STEPS)
                .map(|step| (encode(step as f32 / Curve::STEPS as f32) * 255.0).round() as u8)
                .collect(),
        })
    }

    fn store(&self, light: f32) -> u8 {
        self.stored[(light.clamp(0.0, 1.0) * Curve::STEPS as f32 + 0.5) as usize]
    }
}

/// A picture of a window, drawn without one.
pub struct Canvas {
    width: i32,
    height: i32,
    pixels: Vec<[u8; 4]>,
    glyphs: HashMap<CacheKey, Option<SwashImage>>,
}

impl Canvas {
    pub fn new(width: u32, height: u32) -> Canvas {
        Canvas {
            width: width as i32,
            height: height as i32,
            pixels: vec![[0, 0, 0, 255]; width as usize * height as usize],
            glyphs: HashMap::new(),
        }
    }

    pub fn save(&self, out: &std::path::Path) -> Result<(), String> {
        image::save_buffer(
            out,
            self.pixels.as_flattened(),
            self.width as u32,
            self.height as u32,
            image::ColorType::Rgba8,
        )
        .map_err(|err| err.to_string())
    }

    /// Draws `frame` with its top-left corner at `origin`.
    pub fn draw(
        &mut self,
        frame: &Frame,
        origin: (f32, f32),
        pictures: &Pictures,
        layouts: &HashMap<u64, LineLayout>,
        fonts: &mut Fonts,
    ) {
        let curve = Curve::get();
        let clear = frame.clear;
        self.pixels
            .fill([curve.store(clear[0]), curve.store(clear[1]), curve.store(clear[2]), 255]);
        let moved = |[x, y, w, h]: [f32; 4]| [x + origin.0, y + origin.1, w, h];
        let everywhere = [0, 0, self.width, self.height];
        for layer in [&frame.base, &frame.over] {
            for quad in &layer.back {
                self.shape(moved(quad.rect), quad.radius, everywhere, |_, _| quad.color);
            }
            let [x, y, w, h] = moved(layer.image_clip);
            let (x, y) = (x.max(0.0) as i32, y.max(0.0) as i32);
            let clip = [x, y, x + w.max(0.0) as i32, y + h.max(0.0) as i32];
            for (id, rect) in &layer.images {
                let Some(image) = pictures.held.get(id) else { continue };
                let size = image.size(0);
                let Some(bytes) = image.as_bytes(0) else { continue };
                let picture = Sampler {
                    pixels: bytes.as_chunks::<4>().0,
                    width: size.width.0,
                    height: size.height.0,
                };
                self.shape(moved(*rect), PICTURE_RADIUS, clip, |u, v| picture.at(u, v));
            }
            self.text(layer, layouts, origin, fonts);
            for quad in &layer.front {
                self.shape(moved(quad.rect), quad.radius, everywhere, |_, _| quad.color);
            }
        }
    }

    fn blend(&mut self, x: i32, y: i32, color: [f32; 3], alpha: f32) {
        let curve = Curve::get();
        let pixel = &mut self.pixels[(y * self.width + x) as usize];
        for c in 0..3 {
            let under = curve.light[pixel[c] as usize];
            pixel[c] = curve.store(mix(under, color[c], alpha));
        }
    }

    /// Fills a rounded rectangle with what `color` gives for a place in it,
    /// each way from 0 to 1.
    fn shape(&mut self, [x, y, w, h]: [f32; 4], radius: f32, clip: [i32; 4], color: impl Fn(f32, f32) -> [f32; 4]) {
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        let half = (w / 2.0, h / 2.0);
        let radius = radius.min(half.0).min(half.1);
        // The pixels whose centres are inside.
        let first = |edge: f32, least: i32| ((edge - 0.5).ceil() as i32).max(least);
        let (left, right) = (
            first(x, clip[0].max(0)),
            first(x + w, i32::MIN).min(clip[2]).min(self.width),
        );
        let (top, bottom) = (
            first(y, clip[1].max(0)),
            first(y + h, i32::MIN).min(clip[3]).min(self.height),
        );
        for py in top..bottom {
            for px in left..right {
                let at = (px as f32 + 0.5 - x, py as f32 + 0.5 - y);
                // Signed distance to a rounded box, for antialiased corners.
                let q = (
                    (at.0 - half.0).abs() - half.0 + radius,
                    (at.1 - half.1).abs() - half.1 + radius,
                );
                let distance = q.0.max(0.0).hypot(q.1.max(0.0)) + q.0.max(q.1).min(0.0) - radius;
                let covered = (0.5 - distance).clamp(0.0, 1.0);
                let [r, g, b, a] = color(at.0 / w, at.1 / h);
                if a * covered > 0.0 {
                    self.blend(px, py, [r, g, b], a * covered);
                }
            }
        }
    }

    fn text(&mut self, layer: &Layer, layouts: &HashMap<u64, LineLayout>, origin: (f32, f32), fonts: &mut Fonts) {
        let light = &Curve::get().light;
        let mut glyphs = std::mem::take(&mut self.glyphs);
        each_glyph(layer, layouts, origin, |key, x, y, color, clip| {
            let glyph = glyphs
                .entry(key)
                .or_insert_with(|| fonts.swash.get_image_uncached(&mut fonts.system, key));
            let Some(glyph) = glyph else { return };
            let place = glyph.placement;
            let (x, y) = (x + place.left, y - place.top);
            let (width, height) = (place.width as i32, place.height as i32);
            let ink = [color.r(), color.g(), color.b()].map(|c| light[c as usize]);
            for py in y.max(clip[1]).max(0)..(y + height).min(clip[3]).min(self.height) {
                for px in x.max(clip[0]).max(0)..(x + width).min(clip[2]).min(self.width) {
                    let at = ((py - y) * width + px - x) as usize;
                    let (ink, alpha) = match glyph.content {
                        SwashContent::Mask => (ink, glyph.data[at] as f32 / 255.0 * color.a() as f32 / 255.0),
                        SwashContent::Color | SwashContent::SubpixelMask => {
                            let pixel = &glyph.data[at * 4..at * 4 + 4];
                            let own = [pixel[0], pixel[1], pixel[2]].map(|c| light[c as usize]);
                            (own, pixel[3] as f32 / 255.0)
                        }
                    };
                    if alpha > 0.0 {
                        self.blend(px, py, ink, alpha);
                    }
                }
            }
        });
        self.glyphs = glyphs;
    }
}

/// Reads a stored picture at any size, smoothly.
struct Sampler<'a> {
    pixels: &'a [[u8; 4]],
    width: i32,
    height: i32,
}

impl Sampler<'_> {
    fn at(&self, u: f32, v: f32) -> [f32; 4] {
        let light = &Curve::get().light;
        let (x, y) = (u * self.width as f32 - 0.5, v * self.height as f32 - 0.5);
        let (left, top) = (x.floor(), y.floor());
        let texel = |x: i32, y: i32| {
            let (x, y) = (x.clamp(0, self.width - 1), y.clamp(0, self.height - 1));
            let [b, g, r, a] = self.pixels[(y * self.width + x) as usize];
            [
                light[r as usize],
                light[g as usize],
                light[b as usize],
                a as f32 / 255.0,
            ]
        };
        let (l, t) = (left as i32, top as i32);
        let corners = [texel(l, t), texel(l + 1, t), texel(l, t + 1), texel(l + 1, t + 1)];
        std::array::from_fn(|c| {
            let above = mix(corners[0][c], corners[1][c], x - left);
            let below = mix(corners[2][c], corners[3][c], x - left);
            mix(above, below, y - top)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIGHT: Ground = Ground {
        back: Rgb(250, 248, 243),
        text: Rgb(38, 36, 33),
    };
    const DARK: Ground = Ground {
        back: Rgb(30, 32, 40),
        text: Rgb(216, 222, 233),
    };

    /// What gpui makes of `color` over `ground`, as stored.
    fn blended(color: Rgba, ground: Rgb) -> [f32; 3] {
        let ground = stored(ground);
        let color = ([color.r, color.g, color.b], color.a);
        [0, 1, 2].map(|c| mix(ground[c], color.0[c], color.1))
    }

    #[test]
    fn see_through_colours_come_out_as_if_blended_as_light() {
        for ground in [LIGHT, DARK] {
            for alpha in [0.06, 0.2, 0.5, 0.9] {
                for rgb in [ground.text, ground.back, Rgb(0, 0, 0), Rgb(217, 65, 38)] {
                    let color = linear(rgb, alpha);
                    let got = blended(ground.flat(color), ground.back);
                    let back = linear(ground.back, 1.0);
                    for c in 0..3 {
                        let want = encode(mix(back[c], color[c], alpha));
                        assert!(
                            (got[c] - want).abs() < 0.012,
                            "{rgb:?} at {alpha}: {} is not {want}",
                            got[c]
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn solid_colours_are_left_alone() {
        let color = LIGHT.flat(linear(Rgb(217, 65, 38), 1.0));
        assert_eq!(
            [color.r, color.g, color.b].map(|c| (c * 255.0).round() as u8),
            [217, 65, 38]
        );
        assert_eq!(color.a, 1.0);
    }

    #[test]
    fn glyph_edges_keep_their_weight() {
        for ground in [LIGHT, DARK] {
            let ink = Color::rgb(ground.text.0, ground.text.1, ground.text.2);
            let coverage = ground.coverage(ink);
            assert_eq!((coverage[0], coverage[255]), (0, 255));
            assert!(coverage.is_sorted());
            let (back, text) = (linear(ground.back, 1.0), linear(ground.text, 1.0));
            let want = encode(mix(back[1], text[1], 128.0 / 255.0));
            let got = mix(
                stored(ground.back)[1],
                stored(ground.text)[1],
                coverage[128] as f32 / 255.0,
            );
            assert!((got - want).abs() < 0.012, "{got} is not {want}");
        }
    }

    #[test]
    fn stored_bytes_survive_the_round_trip() {
        let curve = Curve::get();
        for byte in 0..=255u8 {
            assert_eq!(curve.store(curve.light[byte as usize]), byte);
        }
    }
}
