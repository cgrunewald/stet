//! The window on a desktop: gpui's events in, frames out through `paint.rs`.
//! gpui owns the window, the keyboard and the clock; what any of it means to
//! the document is `app.rs`.

use crate::Args;
use crate::app::{self, Answer, Ask, Running, Wake};
use crate::paint::{Canvas, Painter, Pictures};
use crate::platform;
use crate::session::Session;
use futures::StreamExt;
use futures::channel::mpsc;
use gpui::{
    AnyElement, App, AppContext, Application, Bounds, Context, CursorStyle, Decorations, DispatchPhase, Element,
    ElementId, Entity, ExternalPaths, FocusHandle, GlobalElementId, Hitbox, HitboxBehavior, InputHandler,
    InspectorElementId, InteractiveElement, IntoElement, KeyDownEvent, Keystroke, LayoutId, Modifiers,
    ModifiersChangedEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement, Pixels, Point,
    Render, ResizeEdge, ScrollDelta, ScrollWheelEvent, SharedString, Style, Styled, Task, TitlebarOptions,
    UTF16Selection, Window, WindowBounds, WindowOptions, div, point, prelude::FluentBuilder, px, relative, rgb, size,
};
use std::collections::VecDeque;
use std::ops::Range;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;
use stet_core::editor::{MenuAt, PaletteKind};
use stet_core::input::parse_keys;
use stet_core::theme::Rgb;
use stet_core::{Effect, Key, KeyEvent, Mods};

/// Height of the strip at the top that moves the window, in points, where the
/// document runs up under it: always on macOS, and on Linux when the desktop
/// leaves drawing a title bar to the app.
const TITLEBAR: f32 = 28.0;
/// How near an edge resizes a window that has no frame of its own.
const EDGE: f32 = 5.0;

/// Reaches the window from other threads.
#[derive(Clone)]
pub struct Proxy(mpsc::UnboundedSender<Wake>);

impl Proxy {
    /// False once there is no window left to hear it.
    pub fn send(&self, wake: Wake) -> bool {
        self.0.unbounded_send(wake).is_ok()
    }
}

/// Something for the window to do, once the input that asked is dealt with.
enum Todo {
    Title(String),
    Raise,
    Fullscreen,
    Resize(f32, f32),
    Ask(Ask),
    Exit,
}

/// The window as the rest of stet sees it. gpui lends out its window only
/// while it calls in, so this keeps what was last known of it, and a list of
/// what to do to it next.
pub struct Host {
    scale: f32,
    /// In pixels.
    size: (f32, f32),
    fullscreen: bool,
    /// The desktop draws no title bar, so the window has to.
    frameless: bool,
    redraw: bool,
    split_cursor: bool,
    todo: Vec<Todo>,
    pictures: Pictures,
}

impl Host {
    fn of(window: &Window) -> Host {
        let mut host = Host {
            scale: 1.0,
            size: (0.0, 0.0),
            fullscreen: false,
            frameless: false,
            redraw: false,
            split_cursor: false,
            todo: Vec::new(),
            pictures: Pictures::default(),
        };
        host.look(window);
        host
    }

    /// Catches up with the window. True if what is drawn has to be laid out
    /// again, and true again if text has to be shaped again for it.
    fn look(&mut self, window: &Window) -> (bool, bool) {
        let (scale, points) = (window.scale_factor(), window.viewport_size());
        let size = (
            (f32::from(points.width) * scale).round().max(1.0),
            (f32::from(points.height) * scale).round().max(1.0),
        );
        let frameless = cfg!(target_os = "linux") && matches!(window.window_decorations(), Decorations::Client { .. });
        let now = (size, window.is_fullscreen(), frameless);
        let rescaled = scale != self.scale;
        let changed = rescaled || now != (self.size, self.fullscreen, self.frameless);
        self.scale = scale;
        (self.size, self.fullscreen, self.frameless) = now;
        (changed, rescaled)
    }

    pub fn scale(&self) -> f32 {
        self.scale
    }

    /// In pixels.
    pub fn size(&self) -> (f32, f32) {
        self.size
    }

    /// The window's size in points, to open at next time.
    pub fn size_to_keep(&self) -> Option<(f32, f32)> {
        (!self.fullscreen).then_some((self.size.0 / self.scale, self.size.1 / self.scale))
    }

    /// Height the title bar covers, in pixels.
    pub fn titlebar(&self) -> f32 {
        if (cfg!(target_os = "macos") || self.frameless) && !self.fullscreen {
            TITLEBAR * self.scale
        } else {
            0.0
        }
    }

    pub fn request_redraw(&mut self) {
        self.redraw = true;
    }

    pub fn set_title(&mut self, title: &str) {
        self.todo.push(Todo::Title(title.to_string()));
    }

    /// The next frame offers the text for composition or does not; see
    /// `Shell::paint`.
    pub fn set_ime_allowed(&mut self, _: bool) {
        self.redraw = true;
    }

    pub fn set_split_cursor(&mut self, over: bool) {
        self.redraw |= over != self.split_cursor;
        self.split_cursor = over;
    }

    pub fn toggle_fullscreen(&mut self) {
        self.todo.push(Todo::Fullscreen);
    }

    pub fn raise(&mut self) {
        self.todo.push(Todo::Raise);
    }

    pub fn resize(&mut self, width: f32, height: f32) {
        self.todo.push(Todo::Resize(width, height));
    }

    pub fn exit(&mut self) {
        self.todo.push(Todo::Exit);
    }

    /// Puts a question up. The answer comes later, through `Running::answered`.
    pub fn ask(&mut self, ask: &Ask) -> Option<Answer> {
        self.todo.push(Todo::Ask(ask.clone()));
        None
    }

    /// Takes in the pictures that are ready, and drops the ones not drawn lately.
    pub fn take_pictures(&mut self, session: &mut Session) {
        for picture in session.view.uploads() {
            self.pictures.add(picture);
        }
        let stale = session.view.images.evict(Instant::now());
        self.pictures.drop_all(&stale);
    }

    /// Draws the session's current frame into a PNG.
    pub fn capture(&mut self, session: &mut Session, out: &Path) -> Result<(), String> {
        draw(session, &self.pictures).save(out)
    }
}

fn draw(session: &mut Session, pictures: &Pictures) -> Canvas {
    let frame = session.view.frame(&mut session.editor);
    let view = &mut session.view;
    let [left, top, right, bottom] = view.bleed;
    let mut canvas = Canvas::new((view.width + left + right) as u32, (view.height + top + bottom) as u32);
    canvas.draw(&frame, (left, top), pictures, &view.layouts, &mut view.fonts);
    canvas
}

/// Renders one frame to a PNG without opening a window.
pub fn screenshot(args: &Args) -> Result<(), String> {
    let out = args.screenshot.as_ref().ok_or("no output path")?;
    let mut session = app::headless_session(args);
    session.settle();
    for key in parse_keys(&args.keys) {
        session.key(key);
    }
    session
        .kernels
        .settle(&mut session.editor, std::time::Duration::from_secs(120));
    // The first frame requests images; the second has them.
    session.view.frame(&mut session.editor);
    let mut pictures = Pictures::default();
    for picture in session.view.uploads() {
        pictures.add(picture);
    }
    session.view.follow_cursor(&mut session.editor);
    draw(&mut session, &pictures).save(out)
}

/// Times drawing the session's current frame off-screen.
pub fn bench(session: &mut Session, time: &app::Timer) {
    let (width, height) = (session.view.width as u32, session.view.height as u32);
    let frame = session.view.frame(&mut session.editor);
    let (mut canvas, pictures) = (Canvas::new(width, height), Pictures::default());
    let view = &mut session.view;
    let mut draw = || canvas.draw(&frame, (0.0, 0.0), &pictures, &view.layouts, &mut view.fonts);
    time("draw in software (first)", 1, &mut draw);
    time("draw in software (warm)", 20, &mut draw);
}

pub fn run(args: Args) -> Result<(), String> {
    let prepared = app::prepare(&args);
    let (sender, mut wakes) = mpsc::unbounded();
    let proxy = Proxy(sender);
    let gpui = Application::new();
    #[cfg(target_os = "macos")]
    {
        let to_window = proxy.clone();
        gpui.on_open_urls(move |urls| {
            let files = urls.iter().filter_map(|url| crate::macos::file_of(url)).collect();
            to_window.send(Wake::Opened(files));
        });
        let to_window = proxy.clone();
        crate::macos::install(move || {
            to_window.send(Wake::QuitRequested);
        });
    }
    gpui.run(move |cx| {
        crate::timing("event loop ready");
        #[cfg(target_os = "macos")]
        {
            let to_window = proxy.clone();
            crate::macos::menu_bar(&prepared.editor, move |action| {
                to_window.send(Wake::Menu(action));
            });
        }
        let listening = app::feeds(&args, &proxy);
        let wanted = prepared.state.window.unwrap_or((1040.0, 760.0));
        let wanted = size(px(wanted.0.clamp(360.0, 8000.0)), px(wanted.1.clamp(240.0, 8000.0)));
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(None, wanted, cx))),
            window_min_size: Some(size(px(360.0), px(240.0))),
            titlebar: Some(TitlebarOptions {
                title: Some("Stet".into()),
                appears_transparent: cfg!(target_os = "macos"),
                traffic_light_position: None,
            }),
            app_id: Some("stet".into()),
            window_decorations: Some(gpui::WindowDecorations::Server),
            ..WindowOptions::default()
        };
        let opened = cx.open_window(options, move |window, cx| {
            crate::timing("window created");
            let host = Host::of(window);
            let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
                proxy.send(Wake::Redraw);
            });
            let mut running = match Running::new(prepared, host, wake) {
                Ok(running) => running,
                Err(err) => give_up(&err),
            };
            running.listening = listening;
            cx.new(|cx| {
                let shell = Shell::new(running, window, cx);
                #[cfg(target_os = "linux")]
                if cx.compositor_name() == "X11" {
                    Shell::rouse(window, cx);
                }
                cx.spawn_in(window, async move |shell, cx| {
                    while let Some(wake) = wakes.next().await {
                        let heard = shell.update_in(cx, |shell: &mut Shell, window, cx| shell.wake(wake, window, cx));
                        if heard.is_err() {
                            break;
                        }
                    }
                })
                .detach();
                shell
            })
        });
        if let Err(err) = opened {
            give_up(&err.to_string());
        }
        cx.activate(true);
    });
    Ok(())
}

/// Without a window there is nothing to go back to.
fn give_up(err: &str) -> ! {
    eprintln!("stet: {err}");
    std::process::exit(1);
}

/// What a choice says, the key that picks it, and the answer it gives.
type Choice = (&'static str, &'static str, fn() -> Answer);

/// A yes-or-no put to the writer inside the window, for the desktops that
/// have no dialog of their own to ask with.
struct Question {
    title: String,
    detail: String,
    /// Return picks the first, and Escape the last.
    choices: Vec<Choice>,
    ask: Ask,
}

struct Shell {
    /// `None` once stet has quit.
    running: Option<Running>,
    painter: Painter,
    focus: FocusHandle,
    /// What arrived while a question was up.
    later: VecDeque<Wake>,
    question: Option<Question>,
    /// When `Running::due` is next to be called, and the timer for it.
    due: Option<(Instant, Task<()>)>,
    /// The text of the key just pressed, if it was left for the system's text
    /// input to deliver. It comes back as typed or as something composed.
    typed: Option<String>,
    /// Text still being composed.
    composing: Option<String>,
    /// Whether the window has been drawn again since it opened.
    #[cfg(target_os = "linux")]
    seen: bool,
}

impl Shell {
    /// On X11, gpui can take in the news that the window is showing while it
    /// waits for a reply to something else, and then not act on it until more
    /// arrives. Stet draws once and is still, so nothing would, and the window
    /// never appears. Asking for the focus a new window gets anyway brings an
    /// answer.
    #[cfg(target_os = "linux")]
    fn rouse(window: &mut Window, cx: &mut Context<Shell>) {
        cx.spawn_in(window, async move |shell, cx| {
            for wait in [30, 100, 300, 1000] {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(wait))
                    .await;
                let seen = shell.update_in(cx, |shell, window, _| {
                    if !shell.seen {
                        window.activate_window();
                    }
                    shell.seen
                });
                if seen.unwrap_or(true) {
                    break;
                }
            }
        })
        .detach();
    }

    fn new(running: Running, window: &mut Window, cx: &mut Context<Shell>) -> Shell {
        let focus = cx.focus_handle();
        focus.focus(window);
        cx.observe_window_activation(window, |shell, window, cx| {
            let active = window.is_window_active();
            shell.act(window, cx, |running| {
                if active {
                    running.came_back();
                } else {
                    running.stepping_away();
                }
            });
        })
        .detach();
        let this = cx.entity().downgrade();
        window.on_window_should_close(cx, move |window, cx| {
            // Closing asks about unsaved work first, then quits by itself.
            let _ = this.update(cx, |shell, cx| {
                shell.act(window, cx, |running| running.effects(vec![Effect::CloseAll]));
            });
            false
        });
        let mut shell = Shell {
            running: Some(running),
            painter: Painter::default(),
            focus,
            later: VecDeque::new(),
            question: None,
            due: None,
            typed: None,
            composing: None,
            #[cfg(target_os = "linux")]
            seen: false,
        };
        shell.sync(window, cx);
        shell
    }

    /// Does something to the running app, unless it is waiting for an answer.
    fn act(&mut self, window: &mut Window, cx: &mut Context<Shell>, work: impl FnOnce(&mut Running)) {
        if let Some(running) = self.running.as_mut().filter(|running| !running.asking) {
            work(running);
            self.sync(window, cx);
        }
    }

    fn wake(&mut self, wake: Wake, window: &mut Window, cx: &mut Context<Shell>) {
        match &self.running {
            Some(running) if running.asking && !matches!(wake, Wake::Redraw) => self.later.push_back(wake),
            _ => self.act(window, cx, |running| running.wake(wake)),
        }
    }

    /// Does to the window what the app has asked for.
    fn sync(&mut self, window: &mut Window, cx: &mut Context<Shell>) {
        let Some(running) = &mut self.running else { return };
        if std::mem::take(&mut running.host.redraw) {
            cx.notify();
        }
        for todo in std::mem::take(&mut running.host.todo) {
            match todo {
                Todo::Title(title) => window.set_window_title(&title),
                Todo::Raise => {
                    #[cfg(target_os = "macos")]
                    crate::macos::unminimize();
                    window.activate_window();
                    cx.activate(true);
                }
                Todo::Fullscreen => window.toggle_fullscreen(),
                Todo::Resize(width, height) => window.resize(size(px(width), px(height))),
                Todo::Ask(ask) => self.ask(ask, window, cx),
                Todo::Exit => {
                    // Let go of here, while there is time to: kernels are
                    // told to stop, which a process that just ends does not do.
                    self.running = None;
                    self.due = None;
                    #[cfg(target_os = "macos")]
                    crate::macos::allow_quit();
                    cx.quit();
                    return;
                }
            }
        }
        let next = self.running.as_ref().and_then(Running::next_due);
        if next != self.due.as_ref().map(|(at, _)| *at) {
            self.due = next.map(|at| {
                let timer = cx
                    .background_executor()
                    .timer(at.saturating_duration_since(Instant::now()));
                let task = cx.spawn_in(window, async move |shell, cx| {
                    timer.await;
                    let _ = shell.update_in(cx, |shell, window, cx| {
                        shell.due = None;
                        if let Some(running) = &mut shell.running {
                            running.due();
                        }
                        shell.sync(window, cx);
                    });
                });
                (at, task)
            });
        }
    }

    /// Asks with the system's dialog, or in the window where there is none.
    fn ask(&mut self, ask: Ask, window: &mut Window, cx: &mut Context<Shell>) {
        if cfg!(target_os = "linux")
            && let Some(question) = Question::new(&ask)
        {
            self.question = Some(question);
            return cx.notify();
        }
        let answer = platform::ask(&ask);
        cx.spawn_in(window, async move |shell, cx| {
            let answer = answer.await;
            let _ = shell.update_in(cx, |shell, window, cx| shell.answered(ask, answer, window, cx));
        })
        .detach();
    }

    fn answered(&mut self, ask: Ask, answer: Answer, window: &mut Window, cx: &mut Context<Shell>) {
        if let Some(running) = &mut self.running {
            running.answered(ask, answer);
            // Whatever the question held up.
            running.effects(Vec::new());
        }
        self.sync(window, cx);
        while self.running.as_ref().is_some_and(|running| !running.asking)
            && let Some(wake) = self.later.pop_front()
        {
            self.wake(wake, window, cx);
        }
    }

    fn choose(&mut self, index: usize, window: &mut Window, cx: &mut Context<Shell>) {
        if let Some(question) = self.question.take() {
            cx.notify();
            let answer = question.choices[index].2();
            self.answered(question.ask, answer, window, cx);
        }
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Shell>) {
        let held = Modifiers {
            // gpui leaves shift out where it only chose the character.
            shift: event.keystroke.modifiers.shift || window.modifiers().shift,
            ..event.keystroke.modifiers
        };
        self.typed = None;
        if let Some(question) = &self.question {
            let pressed = event.keystroke.key.as_str();
            let choice = match pressed {
                "enter" => Some(0),
                "escape" => Some(question.choices.len() - 1),
                _ => question.choices.iter().position(|(_, key, _)| *key == pressed),
            };
            if let Some(choice) = choice {
                self.choose(choice, window, cx);
            }
            return cx.stop_propagation();
        }
        // The menu bar's own: hide, minimize, and the next window.
        if cfg!(target_os = "macos") && held.platform && matches!(event.keystroke.key.as_str(), "h" | "m" | "`") {
            return;
        }
        let Some(running) = self.running.as_mut().filter(|running| !running.asking) else {
            return cx.stop_propagation();
        };
        running.mods = mods_of(held);
        let text = event.keystroke.key_char.as_deref().filter(|text| {
            // A character typed with Option is still typing on a Mac.
            let plain = !held.control && !held.platform && (cfg!(target_os = "macos") || !held.alt);
            plain && !text.is_empty() && !text.chars().any(char::is_control)
        });
        if running.ime_allowed
            && let Some(text) = text
        {
            // Left for the system's text input, which may be composing.
            self.typed = Some(text.to_string());
            return;
        }
        cx.stop_propagation();
        match event.keystroke.key.as_str() {
            "f11" => running.effects(vec![Effect::ToggleFullscreen]),
            "f1" => {
                running.session.editor.open_palette(PaletteKind::Help);
                running.effects(Vec::new());
            }
            key if key == "menu" || (key == "f10" && held.shift) => {
                running.session.editor.open_context_menu(MenuAt::Cursor);
                running.effects(Vec::new());
            }
            _ => match key_of(&event.keystroke, held) {
                Some(key) => running.key(key),
                None => return,
            },
        }
        self.sync(window, cx);
    }

    /// Text from the system: a key left for it by `key_down`, or something
    /// composed, picked from a palette or dictated.
    fn insert(&mut self, text: &str, window: &mut Window, cx: &mut Context<Shell>) {
        self.composing = None;
        let typed = self.typed.take().is_some_and(|typed| typed == text);
        let mut chars = text.chars();
        let only = chars.next().filter(|_| chars.next().is_none());
        if text.is_empty() || text.chars().all(char::is_control) {
            return;
        }
        self.act(window, cx, |running| match only.filter(|_| typed) {
            Some(c) => running.key(KeyEvent {
                key: Key::Char(c),
                mods: running.mods,
            }),
            None => {
                let effects = running.session.text(text);
                running.effects(effects);
            }
        });
    }

    /// Moves the app's pointer to a place in the window, given in points.
    fn point(running: &mut Running, at: Point<Pixels>, held: Modifiers) {
        running.mods = mods_of(held);
        let scale = running.host.scale;
        running.mouse_move(
            f32::from(at.x) * scale - running.origin.0,
            f32::from(at.y) * scale - running.origin.1,
        );
    }

    fn mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Shell>) {
        window.focus(&self.focus);
        if self.question.is_some() {
            return;
        }
        if event.button == MouseButton::Left && self.frame_press(event, window, cx) {
            return;
        }
        self.act(window, cx, |running| {
            Shell::point(running, event.position, event.modifiers);
            match event.button {
                MouseButton::Left => running.mouse_press(),
                MouseButton::Right => running.context_click(),
                _ => {}
            }
        });
    }

    /// A press on the parts of a window a desktop usually draws itself: its
    /// edges, its title bar and its buttons. False if it was not on those.
    fn frame_press(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Shell>) -> bool {
        let Some(running) = &self.running else { return false };
        if !running.host.frameless || running.host.fullscreen {
            return false;
        }
        let (x, y) = (f32::from(event.position.x), f32::from(event.position.y));
        let points = window.viewport_size();
        let (width, height) = (f32::from(points.width), f32::from(points.height));
        let edge = match (x < EDGE, x >= width - EDGE, y < EDGE, y >= height - EDGE) {
            (true, _, true, _) => Some(ResizeEdge::TopLeft),
            (true, _, _, true) => Some(ResizeEdge::BottomLeft),
            (_, true, true, _) => Some(ResizeEdge::TopRight),
            (_, true, _, true) => Some(ResizeEdge::BottomRight),
            (true, ..) => Some(ResizeEdge::Left),
            (_, true, ..) => Some(ResizeEdge::Right),
            (_, _, true, _) => Some(ResizeEdge::Top),
            (_, _, _, true) => Some(ResizeEdge::Bottom),
            _ => None,
        };
        if let Some(edge) = edge {
            window.start_window_resize(edge);
            return true;
        }
        if y >= TITLEBAR {
            return false;
        }
        match ((width - x) / TITLEBAR) as u32 {
            0 => self.act(window, cx, |running| running.effects(vec![Effect::CloseAll])),
            1 => window.zoom_window(),
            2 => window.minimize_window(),
            _ => {
                let scale = running.host.scale;
                if running.session.view.target_at(x * scale, y * scale).is_some() {
                    return false;
                }
                if event.click_count == 2 {
                    window.zoom_window();
                } else {
                    window.start_window_move();
                }
            }
        }
        true
    }

    fn scroll(&mut self, event: &ScrollWheelEvent, window: &mut Window, cx: &mut Context<Shell>) {
        self.act(window, cx, |running| {
            Shell::point(running, event.position, event.modifiers);
            let pixels = match event.delta {
                // Elsewhere a notch arrives as the lines it scrolls.
                ScrollDelta::Lines(lines) if cfg!(target_os = "macos") => lines.y * running.wheel_line() * 3.0,
                ScrollDelta::Lines(lines) => lines.y * running.wheel_line(),
                // gpui trebles what a touchpad says on Wayland.
                ScrollDelta::Pixels(delta) if cfg!(target_os = "linux") => {
                    f32::from(delta.y) * running.host.scale / 3.0
                }
                ScrollDelta::Pixels(delta) => f32::from(delta.y) * running.host.scale,
            };
            running.wheel(-pixels);
        });
    }

    fn drop_files(&mut self, files: &ExternalPaths, window: &mut Window, cx: &mut Context<Shell>) {
        let at = window.mouse_position();
        self.act(window, cx, |running| {
            Shell::point(running, at, Modifiers::default());
            for file in files.paths() {
                running.drop_file(file);
            }
        });
    }

    /// Draws a frame. gpui calls when the window needs one.
    fn paint(&mut self, hitbox: &Hitbox, window: &mut Window, cx: &mut Context<Shell>) {
        let Some(running) = &mut self.running else { return };
        let (changed, rescaled) = running.host.look(window);
        if rescaled {
            running.session.view.invalidate();
        }
        if changed {
            running.resized();
        }
        let first = !running.drawn;
        #[cfg(target_os = "linux")]
        {
            self.seen |= !first;
        }
        running.host.redraw = false;
        running.begin_frame();
        let session = &mut running.session;
        let frame = session.view.frame(&mut session.editor);
        if first {
            crate::timing("first frame laid out");
        }
        let colors = &session.editor.theme.colors;
        let view = &mut session.view;
        self.painter.paint(
            window,
            &frame,
            (colors.background, colors.text),
            &mut running.host.pictures,
            &view.layouts,
            &mut view.fonts,
        );
        window.set_cursor_style(
            if running.host.split_cursor {
                CursorStyle::ResizeColumn
            } else {
                CursorStyle::Arrow
            },
            hitbox,
        );
        // Composition belongs to typing, not to normal-mode commands.
        if running.ime_allowed && !running.asking {
            window.handle_input(&self.focus, Typing(cx.entity()), cx);
        }
        if running.session.view.animating() || std::mem::take(&mut running.host.redraw) {
            window.request_animation_frame();
        }
        if !std::mem::replace(&mut running.drawn, true) {
            crate::timing("first frame drawn");
        }
        self.sync(window, cx);
    }

    /// The title bar's buttons, where the desktop draws none.
    fn buttons(&self) -> Option<AnyElement> {
        let running = self.running.as_ref()?;
        if !running.host.frameless || running.host.fullscreen {
            return None;
        }
        let view = &running.session.view;
        let [.., ui] = view.fonts.names();
        let button = |label: &'static str| div().w(px(TITLEBAR)).flex().justify_center().child(label);
        Some(
            div()
                .absolute()
                .top_0()
                .right_0()
                .h(px(TITLEBAR))
                .flex()
                .items_center()
                .font_family(SharedString::from(ui.to_string()))
                .text_size(px(14.0))
                .text_color(rgb(hex(running.session.editor.theme.colors.muted)))
                .children([button("–"), button("□"), button("×")])
                .into_any_element(),
        )
    }

    fn question(&self, cx: &mut Context<Shell>) -> Option<AnyElement> {
        let question = self.question.as_ref()?;
        let session = &self.running.as_ref()?.session;
        let (colors, [.., ui]) = (&session.editor.theme.colors, session.view.fonts.names());
        let choices = question.choices.iter().enumerate().map(|(index, (label, ..))| {
            div()
                .px_3()
                .py_1()
                .rounded_md()
                .border_1()
                .border_color(rgb(hex(colors.rule)))
                .cursor_pointer()
                .when(index == 0, |button| button.bg(rgb(hex(colors.panel_active))))
                .child(*label)
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |shell, _, window, cx| shell.choose(index, window, cx)),
                )
        });
        let card = div()
            .w(px(420.0))
            .max_w(relative(0.9))
            .p_4()
            .flex()
            .flex_col()
            .gap_3()
            .rounded_lg()
            .border_1()
            .border_color(rgb(hex(colors.rule)))
            .bg(rgb(hex(colors.panel)))
            .text_color(rgb(hex(colors.text)))
            .child(div().text_size(px(16.0)).child(question.title.clone()))
            .child(div().text_color(rgb(hex(colors.muted))).child(question.detail.clone()))
            .child(div().flex().justify_end().gap_2().children(choices));
        Some(
            div()
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .bg(gpui::black().opacity(0.35))
                .font_family(SharedString::from(ui.to_string()))
                .text_size(px(14.0))
                .child(card)
                .into_any_element(),
        )
    }
}

impl Question {
    /// `None` for what a file dialog asks.
    fn new(ask: &Ask) -> Option<Question> {
        let (title, detail, choices): (_, _, Vec<Choice>) = match ask {
            Ask::Unsaved { name, .. } => (
                "Unsaved changes",
                platform::unsaved_text(name),
                vec![
                    ("Save (y)", "y", || Answer::Unsaved(platform::Unsaved::Save)),
                    ("Don't Save (n)", "n", || Answer::Unsaved(platform::Unsaved::Discard)),
                    ("Cancel (Esc)", "c", || Answer::Unsaved(platform::Unsaved::Cancel)),
                ],
            ),
            Ask::Overwrite { name, .. } => (
                "File changed on disk",
                platform::overwrite_text(name),
                vec![
                    ("Save Over It (y)", "y", || Answer::Overwrite(true)),
                    ("Cancel (Esc)", "n", || Answer::Overwrite(false)),
                ],
            ),
            Ask::Open | Ask::Folder | Ask::SaveAs { .. } => return None,
        };
        Some(Question {
            title: title.to_string(),
            detail,
            choices,
            ask: ask.clone(),
        })
    }
}

fn hex(color: Rgb) -> u32 {
    u32::from_be_bytes([0, color.0, color.1, color.2])
}

fn mods_of(held: Modifiers) -> Mods {
    Mods {
        ctrl: held.control,
        alt: held.alt,
        shift: held.shift,
        sup: held.platform,
    }
}

fn key_of(pressed: &Keystroke, held: Modifiers) -> Option<KeyEvent> {
    let key = match pressed.key.as_str() {
        "enter" => Key::Enter,
        "escape" => Key::Esc,
        "backspace" => Key::Backspace,
        "delete" => Key::Delete,
        "tab" => Key::Tab,
        "left" => Key::Left,
        "right" => Key::Right,
        "up" => Key::Up,
        "down" => Key::Down,
        "home" => Key::Home,
        "end" => Key::End,
        "pageup" => Key::PageUp,
        "pagedown" => Key::PageDown,
        "space" => Key::Char(' '),
        name => {
            let command = held.control || held.platform;
            match pressed.key_char.as_ref().and_then(|text| text.chars().next()) {
                Some(c) if !command && !c.is_control() => Key::Char(c),
                _ => {
                    let mut chars = name.chars();
                    let c = chars.next().filter(|_| chars.next().is_none())?;
                    // Named without its shift, which bindings spell out.
                    let c = if held.shift { c.to_uppercase().next()? } else { c };
                    Key::Char(c)
                }
            }
        }
    };
    Some(KeyEvent {
        key,
        mods: mods_of(held),
    })
}

impl Render for Shell {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .relative()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Shell::key_down))
            .on_modifiers_changed(cx.listener(|shell, event: &ModifiersChangedEvent, _, _| {
                if let Some(running) = &mut shell.running {
                    running.mods = mods_of(event.modifiers);
                }
            }))
            .on_drop(cx.listener(Shell::drop_files))
            .child(Page(cx.entity()))
            .children(self.buttons())
            .children(self.question(cx))
    }
}

/// The document and everything stet draws around it: all of the window.
struct Page(Entity<Shell>);

impl IntoElement for Page {
    type Element = Self;

    fn into_element(self) -> Self {
        self
    }
}

impl Element for Page {
    type RequestLayoutState = ();
    type PrepaintState = Hitbox;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let style = Style {
            size: size(relative(1.0).into(), relative(1.0).into()),
            ..Style::default()
        };
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        _: &mut App,
    ) -> Hitbox {
        window.insert_hitbox(bounds, HitboxBehavior::Normal)
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        hitbox: &mut Hitbox,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.0.update(cx, |shell, cx| shell.paint(hitbox, window, cx));
        // Heard wherever the pointer is: a drag goes on outside the window.
        let shell = self.0.clone();
        window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
            if phase == DispatchPhase::Bubble {
                shell.update(cx, |shell, cx| shell.mouse_down(event, window, cx));
            }
        });
        let shell = self.0.clone();
        window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
            if phase == DispatchPhase::Bubble {
                shell.update(cx, |shell, cx| {
                    shell.act(window, cx, |running| {
                        Shell::point(running, event.position, event.modifiers)
                    });
                });
            }
        });
        let shell = self.0.clone();
        window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
            if phase == DispatchPhase::Bubble && event.button == MouseButton::Left {
                shell.update(cx, |shell, cx| shell.act(window, cx, |running| running.mouse_release()));
            }
        });
        let shell = self.0.clone();
        window.on_mouse_event(move |event: &ScrollWheelEvent, phase, window, cx| {
            if phase == DispatchPhase::Bubble {
                shell.update(cx, |shell, cx| shell.scroll(event, window, cx));
            }
        });
    }
}

/// What the system's text input talks to while the writer is typing. The
/// document itself is not offered, only somewhere to put text.
struct Typing(Entity<Shell>);

impl InputHandler for Typing {
    fn selected_text_range(&mut self, _: bool, _: &mut Window, _: &mut App) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: 0..0,
            reversed: false,
        })
    }

    fn marked_text_range(&mut self, _: &mut Window, cx: &mut App) -> Option<Range<usize>> {
        let composing = self.0.read(cx).composing.as_ref()?;
        Some(0..composing.encode_utf16().count())
    }

    fn text_for_range(
        &mut self,
        _: Range<usize>,
        _: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut App,
    ) -> Option<String> {
        None
    }

    fn replace_text_in_range(&mut self, _: Option<Range<usize>>, text: &str, window: &mut Window, cx: &mut App) {
        self.0.update(cx, |shell, cx| shell.insert(text, window, cx));
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut App,
    ) {
        self.0.update(cx, |shell, _| {
            shell.composing = (!text.is_empty()).then(|| text.to_string());
        });
    }

    fn unmark_text(&mut self, _: &mut Window, cx: &mut App) {
        self.0.update(cx, |shell, _| shell.composing = None);
    }

    /// Where the list of candidates goes: at the text cursor.
    fn bounds_for_range(&mut self, _: Range<usize>, _: &mut Window, cx: &mut App) -> Option<Bounds<Pixels>> {
        let running = self.0.read(cx).running.as_ref()?;
        let (x, y) = running.session.view.cursor_point()?;
        let (scale, line) = (running.host.scale, running.wheel_line());
        Some(Bounds {
            origin: point(px(x / scale), px((y - line) / scale)),
            size: size(px(1.0), px(line / scale)),
        })
    }

    fn character_index_for_point(&mut self, _: Point<Pixels>, _: &mut Window, _: &mut App) -> Option<usize> {
        None
    }

    /// Held keys repeat, as vim's users expect, rather than offer accents.
    fn apple_press_and_hold_enabled(&mut self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(keys: &str, typed: Option<&str>, held: Modifiers) -> Option<KeyEvent> {
        let pressed = Keystroke {
            modifiers: held,
            key: keys.to_string(),
            key_char: typed.map(str::to_string),
        };
        key_of(&pressed, held)
    }

    #[test]
    fn typed_characters_come_through_as_typed() {
        let shift = Modifiers::shift();
        assert_eq!(press("a", Some("A"), shift).map(|key| key.key), Some(Key::Char('A')));
        assert_eq!(press("$", Some("$"), shift).map(|key| key.key), Some(Key::Char('$')));
        assert_eq!(
            press("space", Some(" "), shift).map(|key| key.key),
            Some(Key::Char(' '))
        );
        assert_eq!(press("enter", Some("\n"), shift).map(|key| key.key), Some(Key::Enter));
        assert_eq!(press("f5", None, Modifiers::default()), None);
    }

    #[test]
    fn shortcuts_match_the_notation_bindings_use() {
        for (notation, key, held) in [
            ("<C-r>", "r", Modifiers::control()),
            ("<C-P>", "p", Modifiers::control()),
            ("<D-\\>", "\\", Modifiers::command()),
        ] {
            let mut want = parse_keys(notation)[0];
            let mut held = held;
            held.shift = matches!(want.key, Key::Char(c) if c.is_uppercase());
            want.mods.shift = held.shift;
            assert_eq!(press(key, None, held), Some(want), "{notation}");
        }
    }
}
