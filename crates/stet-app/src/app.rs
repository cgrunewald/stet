//! The window: winit events in, frames out. Also the off-screen screenshot
//! and benchmark entry points, which reuse the same session and renderer.

use crate::gpu::Gpu;
use crate::images::Images;
use crate::platform::{self, Unsaved};
use crate::session::Session;
use crate::text::Fonts;
use crate::view::{Target, View};
use crate::{Args, build_editor, no_wake};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use stet_core::editor::{Fold, Message, PaletteKind};
use stet_core::input::parse_keys;
use stet_core::{Effect, Key, KeyEvent, Mode, Mods};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition};
use winit::event::{ElementState, Ime, MouseButton, MouseScrollDelta, StartCause, TouchPhase, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key as WinitKey, ModifiersState, NamedKey};
use winit::window::{CursorIcon, Fullscreen, Window, WindowId};

/// Unsaved text is snapshotted this long after the last keystroke.
const RECOVERY_DELAY: Duration = Duration::from_millis(800);
/// A finger held still this long asks for the menu a right-click would.
const HOLD: Duration = Duration::from_millis(500);
/// A second tap, or click, this soon after the first makes a double.
const DOUBLE: Duration = Duration::from_millis(450);
/// A key held on an attached keyboard repeats after this long, then this often.
#[cfg(target_os = "ios")]
const REPEAT: (Duration, Duration) = (Duration::from_millis(400), Duration::from_millis(40));

#[derive(Debug)]
enum Wake {
    /// An image finished decoding.
    Redraw,
    /// A line from `--drive`: scripted input for end-to-end checks.
    Drive(String),
    /// A request from `stet ctl` or a later `stet` launch, and where to reply.
    Request(u64, String, std::sync::mpsc::Sender<String>),
    /// The caller of request `id` hung up before it was answered.
    Gone(u64),
    /// Files opened from outside the window (Finder, the Dock).
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    Opened(Vec<std::path::PathBuf>),
    /// The system asked the app to quit.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    QuitRequested,
    /// A native menu item: key notation, or a `:command`.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    Menu(String),
    /// The on-screen keyboard came, went or changed size.
    #[cfg(target_os = "ios")]
    Keyboard,
    /// A key of an attached keyboard that types no text went down; `None`
    /// when the keys came back up.
    #[cfg(target_os = "ios")]
    HardKey(Option<KeyEvent>),
    /// A formatting button above the on-screen keyboard: a `:command`.
    #[cfg(target_os = "ios")]
    Command(String),
    /// The button above the on-screen keyboard that puts it away.
    #[cfg(target_os = "ios")]
    DismissKeyboard,
    /// A folder chosen to work in.
    #[cfg(target_os = "ios")]
    Folder(std::path::PathBuf),
    /// Files came down from iCloud: the file browser looks again.
    #[cfg(target_os = "ios")]
    Arrived,
}

/// A finger on the screen.
struct Finger {
    id: u64,
    start: (f32, f32),
    began: Instant,
    doing: Doing,
    /// When and where it was last seen, and how fast it was moving down
    /// the screen then, in pixels a second.
    last: (Instant, f32),
    speed: f32,
}

/// What a finger has turned out to be doing.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Doing {
    /// Down, and not yet moved: a tap if it lifts, the menu if it stays.
    Undecided,
    Scrolling,
    /// Standing in for a held mouse button: dragging a selection, the line
    /// beside the margin, or a tool across a picture.
    Pointing,
    /// Nothing more comes of it: it was held for the menu, or joined by another.
    Spent,
}

struct Running {
    session: Session,
    gpu: Gpu,
    surface: wgpu::Surface<'static>,
    surface_config: wgpu::SurfaceConfiguration,
    instance: wgpu::Instance,
    mods: ModifiersState,
    mouse: (f32, f32),
    /// Where the view's top-left corner is in the window. Not the window's
    /// own on a phone, where the view keeps clear of the screen's edges.
    origin: (f32, f32),
    finger: Option<Finger>,
    /// When the finger that is down will have been held long enough.
    hold_due: Option<Instant>,
    /// The page still moving after a flick: pixels a second, and as of when.
    glide: Option<(f32, Instant)>,
    /// How much of a pinch has not yet become a step of zoom.
    pinch: f64,
    /// The writer tapped into the text, and has not sent the on-screen
    /// keyboard away since.
    keyboard_wanted: bool,
    /// A key held down on an attached keyboard, and when it next repeats.
    #[cfg(target_os = "ios")]
    held_key: Option<(KeyEvent, Instant)>,
    /// The document last noted as the one to come back to.
    #[cfg(target_os = "ios")]
    opened: Option<std::path::PathBuf>,
    dragging: bool,
    /// The line between the document and the margin is being dragged.
    splitting: bool,
    last_click: Option<(Instant, (f32, f32), u8)>,
    title: String,
    ime_allowed: bool,
    recovery_due: Option<Instant>,
    drawn: bool,
    /// This process answers later `stet` launches.
    listening: bool,
    /// Assistants blocked in `stet ctl wait`, oldest first.
    waiters: std::collections::VecDeque<Waiter>,
    /// Messages sent while the assistant was busy with an earlier one.
    outbox: std::collections::VecDeque<String>,
    /// The assistant took a message and has not come back for another yet.
    working: Option<(String, Instant)>,
    // Dropped last, after the surface that points into it.
    window: Arc<Window>,
}

/// What can be made ready while the OS is still creating the window.
pub struct Prepared {
    editor: stet_core::Editor,
    fonts: std::thread::JoinHandle<Fonts>,
    touch: bool,
}

/// Reads the config and document, and starts loading fonts on another
/// thread: scanning them, and shaping the first screen of text once so the
/// font data and shaping plans are warm when the window appears.
pub fn prepare(args: &Args) -> Prepared {
    stet_core::highlight::warm();
    let (editor, font_dirs) = build_editor(args);
    crate::timing("config and file read");
    let (config, colors) = (editor.config.clone(), editor.theme.colors);
    let sample: Vec<String> = (0..editor.buf.line_count().min(80))
        .map(|line| editor.buf.line_text(line))
        .collect();
    let fonts = std::thread::spawn(move || {
        let mut fonts = Fonts::new(&config, &font_dirs);
        crate::timing("fonts loaded");
        // Most displays that matter here are 2x; a miss only costs the warm-up.
        let font = (config.font_size * 2.0).round();
        let shape =
            |fonts: &mut Fonts, text: &str, block: stet_core::markdown::Block, face: Option<crate::text::Face>| {
                crate::text::layout_line(
                    fonts,
                    &crate::text::LineSpec {
                        text,
                        spans: &[],
                        block,
                        font,
                        line: (font * config.line_height).round(),
                        width: font * 40.0,
                        colors: &colors,
                        dim: false,
                        face,
                        bold: false,
                        table: None,
                        plain: false,
                    },
                );
            };
        for line in &sample {
            shape(&mut fonts, line, stet_core::markdown::Block::Text, None);
        }
        let pangram = "The quick brown fox jumps over the lazy dog 0123456789 #*_`[](){}<>|~-+=.,:;!?/";
        shape(&mut fonts, pangram, stet_core::markdown::Block::Heading(1), None);
        shape(&mut fonts, pangram, stet_core::markdown::Block::Code, None);
        shape(
            &mut fonts,
            pangram,
            stet_core::markdown::Block::Text,
            Some(crate::text::Face::Ui),
        );
        crate::timing("fonts warm");
        fonts
    });
    Prepared {
        editor,
        fonts,
        touch: args.touch || cfg!(target_os = "ios"),
    }
}

struct Waiter {
    id: u64,
    name: String,
    reply: std::sync::mpsc::Sender<String>,
}

/// An assistant that took a message and never returned is forgotten.
const WORKING_LIMIT: Duration = Duration::from_secs(30 * 60);

struct App {
    /// Events that arrived before the window existed.
    early: Vec<Wake>,
    listening: bool,
    prepared: Option<Prepared>,
    proxy: EventLoopProxy<Wake>,
    running: Option<Running>,
    error: Option<String>,
}

pub fn run(args: Args) -> Result<(), String> {
    let prepared = prepare(&args);
    let mut builder = EventLoop::<Wake>::with_user_event();
    #[cfg(target_os = "macos")]
    {
        // stet brings its own menu bar.
        use winit::platform::macos::EventLoopBuilderExtMacOS;
        builder.with_default_menu(false);
    }
    let event_loop = builder.build().map_err(|err| err.to_string())?;
    event_loop.set_control_flow(ControlFlow::Wait);
    let proxy = event_loop.create_proxy();
    #[cfg(target_os = "macos")]
    let _menu = {
        let to_loop = proxy.clone();
        crate::macos::install(move |event| {
            let _ = to_loop.send_event(match event {
                crate::macos::AppEvent::Open(files) => Wake::Opened(files),
                crate::macos::AppEvent::Quit => Wake::QuitRequested,
            });
        });
        let to_loop = proxy.clone();
        crate::macos::menu_bar(&prepared.editor, move |action| {
            let _ = to_loop.send_event(Wake::Menu(action));
        })
    };
    if args.drive {
        let proxy = proxy.clone();
        std::thread::spawn(move || {
            for line in std::io::stdin().lines().map_while(Result::ok) {
                if proxy.send_event(Wake::Drive(line)).is_err() {
                    break;
                }
            }
        });
    }
    if let Some(script) = args.script.clone() {
        let proxy = proxy.clone();
        std::thread::spawn(move || {
            let lines = std::fs::read_to_string(script).unwrap_or_default();
            for line in lines.lines() {
                if let Some(pause) = line.strip_prefix("wait ") {
                    std::thread::sleep(Duration::from_millis(pause.trim().parse().unwrap_or(0)));
                } else if proxy.send_event(Wake::Drive(line.to_string())).is_err() {
                    break;
                }
            }
        });
    }
    let listening = !args.new_window && {
        let proxy = proxy.clone();
        let next_id = std::sync::atomic::AtomicU64::new(1);
        platform::listen(move |request, alive| {
            let id = next_id.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let (reply, answer) = std::sync::mpsc::channel();
            if proxy.send_event(Wake::Request(id, request, reply)).is_err() {
                return r#"{"ok":false,"error":"stet is closing"}"#.to_string();
            }
            // Most requests are answered at once; an assistant waiting for a
            // message is answered when the writer sends one.
            loop {
                match answer.recv_timeout(Duration::from_millis(400)) {
                    Ok(reply) => return reply,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) if alive() => {}
                    Err(_) => {
                        let _ = proxy.send_event(Wake::Gone(id));
                        return String::new();
                    }
                }
            }
        })
    };
    let mut app = App {
        early: Vec::new(),
        listening,
        prepared: Some(prepared),
        proxy,
        running: None,
        error: None,
    };
    event_loop.run_app(&mut app).map_err(|err| err.to_string())?;
    app.error.map_or(Ok(()), Err)
}

fn map_key(event: &winit::event::KeyEvent, mods: ModifiersState) -> Option<KeyEvent> {
    let key = match &event.logical_key {
        WinitKey::Named(named) => match named {
            NamedKey::Enter => Key::Enter,
            NamedKey::Escape => Key::Esc,
            NamedKey::Backspace => Key::Backspace,
            NamedKey::Delete => Key::Delete,
            NamedKey::Tab => Key::Tab,
            NamedKey::ArrowLeft => Key::Left,
            NamedKey::ArrowRight => Key::Right,
            NamedKey::ArrowUp => Key::Up,
            NamedKey::ArrowDown => Key::Down,
            NamedKey::Home => Key::Home,
            NamedKey::End => Key::End,
            NamedKey::PageUp => Key::PageUp,
            NamedKey::PageDown => Key::PageDown,
            NamedKey::Space => Key::Char(' '),
            _ => return None,
        },
        // An on-screen keyboard types its Return and Tab keys as text.
        WinitKey::Character(text) => match text.chars().next()? {
            '\n' | '\r' => Key::Enter,
            '\t' => Key::Tab,
            c => Key::Char(c),
        },
        _ => return None,
    };
    Some(KeyEvent {
        key,
        mods: Mods {
            ctrl: mods.control_key(),
            alt: mods.alt_key(),
            shift: mods.shift_key(),
            sup: mods.super_key(),
        },
    })
}

fn error(text: String) -> Option<Message> {
    Some(Message { text, error: true })
}

impl Running {
    fn new(event_loop: &ActiveEventLoop, prepared: Prepared, proxy: EventLoopProxy<Wake>) -> Result<Running, String> {
        crate::timing("event loop ready");
        let Prepared {
            mut editor,
            fonts,
            touch,
        } = prepared;
        let state = platform::State::load();
        let size = state.window.unwrap_or((1040.0, 760.0));
        let mut attributes = Window::default_attributes().with_title("Stet");
        // A phone's window is its screen, whatever that is at the moment.
        if cfg!(not(target_os = "ios")) {
            attributes = attributes
                .with_inner_size(LogicalSize::new(
                    size.0.clamp(360.0, 8000.0),
                    size.1.clamp(240.0, 8000.0),
                ))
                .with_min_inner_size(LogicalSize::new(360.0, 240.0));
        }
        #[cfg(target_os = "macos")]
        {
            use winit::platform::macos::WindowAttributesExtMacOS;
            attributes = attributes
                .with_titlebar_transparent(true)
                .with_fullsize_content_view(true)
                .with_title_hidden(true);
        }
        let window = Arc::new(event_loop.create_window(attributes).map_err(|err| err.to_string())?);
        crate::timing("window created");
        #[cfg(target_os = "ios")]
        {
            use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
            if let Ok(RawWindowHandle::UiKit(handle)) = window.window_handle().map(|handle| handle.as_raw()) {
                crate::ios::adopt(handle.ui_view.as_ptr());
            }
        }

        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_with_display_handle(Box::new(
            event_loop.owned_display_handle(),
        )));
        let surface = instance.create_surface(window.clone()).map_err(|err| err.to_string())?;
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            compatible_surface: Some(&surface),
            ..Default::default()
        }))
        .map_err(|err| format!("no graphics adapter: {err}"))?;
        // The usual limits where the adapter has them; where it falls short
        // of one (a simulated phone does), whatever it has instead.
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))
            .or_else(|_| {
                pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
                    required_limits: adapter.limits(),
                    ..Default::default()
                }))
            })
            .map_err(|err| err.to_string())?;
        let capabilities = surface.get_capabilities(&adapter);
        let format = capabilities
            .formats
            .iter()
            .copied()
            .find(wgpu::TextureFormat::is_srgb)
            .or(capabilities.formats.first().copied())
            .ok_or("the surface supports no texture formats")?;
        // Frames are drawn on demand, so nothing is gained by queueing them
        // behind the display's refresh: show each as soon as it is ready.
        // Mailbox never tears; macOS composites every window, so immediate
        // presentation cannot tear there either.
        let present_mode = if capabilities.present_modes.contains(&wgpu::PresentMode::Mailbox) {
            wgpu::PresentMode::Mailbox
        } else if cfg!(target_os = "macos") && capabilities.present_modes.contains(&wgpu::PresentMode::Immediate) {
            wgpu::PresentMode::Immediate
        } else {
            wgpu::PresentMode::AutoVsync
        };
        let size = surface_size(&window);
        let surface_config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width: size.width.max(1),
            height: size.height.max(1),
            present_mode,
            alpha_mode: wgpu::CompositeAlphaMode::Auto,
            view_formats: vec![],
            desired_maximum_frame_latency: 1,
            color_space: wgpu::SurfaceColorSpace::Auto,
        };
        surface.configure(&device, &surface_config);
        crate::timing("gpu ready");

        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            let _ = proxy.send_event(Wake::Redraw);
        });
        let fonts = fonts.join().map_err(|_| "loading fonts failed")?;
        editor.font_families = fonts.families();
        editor.recover_untitled();
        if editor.config.sidebar {
            editor.toggle_sidebar();
            editor.sidebar.focused = false;
        }
        if editor.config.outline {
            editor.toggle_outline_panel();
        }
        let mut view = View::new(
            fonts,
            Images::new(wake.clone(), platform::cache_dir()),
            crate::data::Data::new(wake.clone()),
        );
        view.scale = window.scale_factor() as f32;
        view.touch = touch;
        view.zoom = state.zoom.unwrap_or(1.0).clamp(0.5, 4.0);
        view.titlebar = if cfg!(target_os = "macos") {
            28.0 * view.scale
        } else {
            0.0
        };
        (view.width, view.height) = (size.width as f32, size.height as f32);
        #[cfg(target_os = "macos")]
        {
            view.reduce_motion = crate::macos::reduce_motion();
        }
        #[cfg(target_os = "ios")]
        {
            use winit::platform::ios::WindowExtIOS;
            view.reduce_motion = crate::ios::reduce_motion();
            view.soft_keyboard = true;
            window.recognize_pinch_gesture(true);
        }
        let mut running = Running {
            session: Session {
                editor,
                view,
                kernels: crate::notebook::Kernels::new(wake.clone()),
                #[cfg(feature = "substack")]
                publish: crate::publish::Publisher::new(wake.clone()),
                #[cfg(feature = "youtube")]
                youtube: crate::youtube::Connector::new(wake),
            },
            gpu: Gpu::new(device, queue, format),
            surface,
            surface_config,
            instance,
            mods: ModifiersState::empty(),
            mouse: (0.0, 0.0),
            origin: (0.0, 0.0),
            finger: None,
            hold_due: None,
            glide: None,
            pinch: 0.0,
            keyboard_wanted: false,
            #[cfg(target_os = "ios")]
            held_key: None,
            #[cfg(target_os = "ios")]
            opened: None,
            dragging: false,
            splitting: false,
            last_click: None,
            title: String::new(),
            ime_allowed: false,
            recovery_due: None,
            drawn: false,
            listening: false,
            waiters: Default::default(),
            outbox: Default::default(),
            working: None,
            window,
        };
        crate::timing("renderer built");
        running.layout();
        running.session.settle();
        running.after_input();
        crate::timing("ready for first frame");
        Ok(running)
    }

    fn resize(&mut self, width: u32, height: u32) {
        self.surface_config.width = width.max(1);
        self.surface_config.height = height.max(1);
        self.surface.configure(&self.gpu.device, &self.surface_config);
        self.layout();
        let view = &mut self.session.view;
        view.titlebar = if cfg!(target_os = "macos") && self.window.fullscreen().is_none() {
            28.0 * view.scale
        } else {
            0.0
        };
        view.follow_cursor(&mut self.session.editor);
        self.window.request_redraw();
    }

    /// Fits the view to the window: all of it on a desktop; on a phone, the
    /// part clear of the camera, the home indicator and the on-screen
    /// keyboard. Whatever the view lets bleed is drawn in the rest.
    fn layout(&mut self) {
        let (width, height) = (self.surface_config.width as f32, self.surface_config.height as f32);
        // Left, top, right, bottom.
        #[cfg_attr(not(target_os = "ios"), allow(unused_mut))]
        let mut inset = [0.0f32; 4];
        #[cfg(target_os = "ios")]
        {
            // Here the window's inner area is the part the system keeps clear.
            if let (Ok(inner), Ok(outer)) = (self.window.inner_position(), self.window.outer_position()) {
                let safe = self.window.inner_size();
                let (left, top) = ((inner.x - outer.x) as f32, (inner.y - outer.y) as f32);
                inset = [
                    left,
                    top,
                    width - left - safe.width as f32,
                    height - top - safe.height as f32,
                ]
                .map(|edge| edge.max(0.0));
            }
            let scale = self.window.scale_factor() as f32;
            let covered = crate::ios::keyboard_overlap(self.ui_view()) * scale;
            // An attached keyboard leaves only a strip of shortcuts on screen.
            self.session.view.keyboard = covered > 120.0 * scale;
            inset[3] = inset[3].max(covered);
        }
        self.origin = (inset[0], inset[1]);
        let view = &mut self.session.view;
        view.width = (width - inset[0] - inset[2]).max(1.0);
        view.height = (height - inset[1] - inset[3]).max(1.0);
        view.bleed = inset;
        view.scale = self.window.scale_factor() as f32;
    }

    /// The `UIView` the window draws in.
    #[cfg(target_os = "ios")]
    fn ui_view(&self) -> *mut std::ffi::c_void {
        use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
        match self.window.window_handle().map(|handle| handle.as_raw()) {
            Ok(RawWindowHandle::UiKit(handle)) => handle.ui_view.as_ptr(),
            _ => std::ptr::null_mut(),
        }
    }

    /// Keeps the window chrome in step with the editor after any input.
    fn after_input(&mut self) {
        let editor = &self.session.editor;
        let title = format!(
            "{}{} — Stet",
            editor.file_name(),
            if editor.buf.is_dirty() { " •" } else { "" }
        );
        if title != self.title {
            self.window.set_title(&title);
            self.title = title;
        }
        // Composition belongs to typing, not to normal-mode commands.
        let labelling = self
            .session
            .view
            .retouch
            .as_ref()
            .is_some_and(|retouch| retouch.typing());
        let asked = editor.cmdline.is_some() || editor.palette.is_some() || editor.sheet.is_some() || labelling;
        let ime = editor.mode == Mode::Insert || asked;
        // Allowing composition is what raises the on-screen keyboard, which
        // takes half a phone's screen: it comes for a tap in the text or a
        // field to type in, and stays away while reading. (A keyboard with
        // real keys is heard either way.)
        #[cfg(target_os = "ios")]
        let ime = asked || (ime && self.keyboard_wanted);
        if ime != self.ime_allowed {
            self.window.set_ime_allowed(ime);
            self.ime_allowed = ime;
        }
        // An app can be ended without a word: which document was open is
        // noted when it changes, not on the way out.
        #[cfg(target_os = "ios")]
        if self.opened != self.session.editor.path {
            self.opened = self.session.editor.path.clone();
            self.save_state();
        }
        self.recovery_due = Some(Instant::now() + RECOVERY_DELAY);
        self.window.request_redraw();
    }

    fn redraw(&mut self) {
        for image in self.session.view.uploads() {
            self.gpu.upload_image(image.id, image.width, image.height, &image.rgba);
        }
        let stale = self.session.view.images.evict(Instant::now());
        self.gpu.free_images(&stale);
        #[cfg(feature = "substack")]
        self.session.publish.poll(&mut self.session.editor);
        #[cfg(feature = "youtube")]
        self.session.youtube.poll(&mut self.session.editor);
        self.session.kernels.poll(&mut self.session.editor);
        if !self.drawn {
            crate::timing("first redraw requested");
        }
        self.glide();
        let frame = self.session.view.frame(&mut self.session.editor);
        if !self.drawn {
            crate::timing("first frame laid out");
        }
        let texture = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(texture) => texture,
            // An occluded window is drawn again when it is shown (see
            // `WindowEvent::Occluded`); asking now would spin while hidden.
            wgpu::CurrentSurfaceTexture::Occluded => return,
            // A timeout drops the frame, so ask for another rather than wait
            // for input: the first frame can time out while the window is
            // still coming on screen.
            wgpu::CurrentSurfaceTexture::Timeout => {
                self.window.request_redraw();
                return;
            }
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Suboptimal(_) => {
                self.surface.configure(&self.gpu.device, &self.surface_config);
                self.window.request_redraw();
                return;
            }
            wgpu::CurrentSurfaceTexture::Lost => {
                if let Ok(surface) = self.instance.create_surface(self.window.clone()) {
                    self.surface = surface;
                    self.surface.configure(&self.gpu.device, &self.surface_config);
                    self.window.request_redraw();
                }
                return;
            }
            wgpu::CurrentSurfaceTexture::Validation => return,
        };
        if !self.drawn {
            crate::timing("first surface texture acquired");
        }
        let target = texture.texture.create_view(&wgpu::TextureViewDescriptor::default());
        let size = (self.surface_config.width, self.surface_config.height);
        let view = &mut self.session.view;
        self.gpu
            .render(&target, size, self.origin, &frame, &view.layouts, &mut view.fonts);
        self.gpu.queue.present(texture);
        if self.session.view.animating() {
            self.window.request_redraw();
        }
        if !std::mem::replace(&mut self.drawn, true) {
            crate::timing("first frame presented");
        }
    }

    fn open(&mut self, path: &Path) {
        let editor = &mut self.session.editor;
        if let Err(err) = editor.open_path(path) {
            editor.message = error(err);
        }
    }

    fn save_as(&mut self) -> bool {
        let Some(path) = platform::pick_save(&self.session.editor.file_name()) else {
            return false;
        };
        let editor = &mut self.session.editor;
        match editor.save(Some(&path), true) {
            Ok(()) => true,
            Err(err) => {
                editor.message = error(err);
                false
            }
        }
    }

    /// True when the active document may be discarded or was saved.
    fn confirm_discard(&mut self) -> bool {
        if !self.session.editor.buf.is_dirty() {
            return true;
        }
        match platform::confirm_unsaved(&self.session.editor.file_name()) {
            Unsaved::Discard => true,
            Unsaved::Cancel => false,
            Unsaved::Save if self.session.editor.path.is_none() => self.save_as(),
            Unsaved::Save => {
                let editor = &mut self.session.editor;
                // Saying yes to saving is saying yes to closing; only a
                // change made elsewhere is asked about again.
                let force = editor.changed_on_disk();
                if force && !platform::confirm_overwrite(&editor.file_name()) {
                    return false;
                }
                match editor.save(None, force) {
                    Ok(()) => true,
                    Err(err) => {
                        editor.message = error(err);
                        false
                    }
                }
            }
        }
    }

    /// Asks about every unsaved document; false if the user backs out.
    fn confirm_all(&mut self) -> bool {
        for index in self.session.editor.dirty_tabs() {
            self.session.editor.switch_tab(index);
            self.session.settle();
            self.redraw();
            if !self.confirm_discard() {
                return false;
            }
        }
        true
    }

    #[cfg(not(target_os = "ios"))]
    fn quit(&mut self, event_loop: &ActiveEventLoop) {
        platform::stop_listening(self.listening);
        self.save_state();
        self.session.editor.shutdown();
        event_loop.exit();
    }

    /// An iOS app is not quit from inside: closing the last document leaves
    /// an empty page, and the system ends the app when it wants the room.
    #[cfg(target_os = "ios")]
    fn quit(&mut self, _: &ActiveEventLoop) {
        let editor = &mut self.session.editor;
        editor.new_tab();
        // Bounded: closing from a margin closes the margin first.
        for _ in 0..256 {
            if editor.tab_count() < 2 {
                break;
            }
            editor.switch_tab(0);
            editor.close_tab(true);
        }
        editor.take_effects();
        self.session.settle();
        self.save_state();
        self.after_input();
    }

    /// What is done on the way out of the foreground, or of the window's
    /// focus: nothing typed so far is lost if this is the last that is heard.
    fn stepping_away(&mut self) {
        let editor = &mut self.session.editor;
        editor.autosave_margin();
        editor.write_recovery();
        // Nothing on a phone asks "save changes?": documents that have a
        // place are kept as they go.
        #[cfg(target_os = "ios")]
        {
            let said = editor.message.take();
            let _ = editor.save_all();
            editor.take_effects();
            editor.message = said;
            self.save_state();
            self.window.request_redraw();
        }
    }

    fn came_back(&mut self) {
        #[cfg(target_os = "macos")]
        {
            self.session.view.reduce_motion = crate::macos::reduce_motion();
        }
        #[cfg(target_os = "ios")]
        {
            self.session.view.reduce_motion = crate::ios::reduce_motion();
        }
        self.session.editor.check_disk();
        self.session.editor.refresh_sidebar();
        self.session.view.images.retry_failed();
        self.session.settle();
        self.after_input();
    }

    fn save_state(&self) {
        let editor = &self.session.editor;
        let size = self.window.inner_size().to_logical::<f32>(self.window.scale_factor());
        platform::State {
            theme: Some(editor.theme.name.clone()),
            zoom: Some(self.session.view.zoom),
            prose_font: editor.config.prose_font.first().cloned(),
            mono_font: editor.config.mono_font.first().cloned(),
            window: (self.window.fullscreen().is_none() && cfg!(not(target_os = "ios")))
                .then_some((size.width, size.height)),
            last: platform::remembered(editor.path.as_deref()),
            // Kept by the sheets that set them, not by the window.
            ..platform::State::load()
        }
        .save();
    }

    fn effects(&mut self, effects: Vec<Effect>, event_loop: &ActiveEventLoop) {
        let mut queue: std::collections::VecDeque<Effect> = effects.into();
        while let Some(effect) = queue.pop_front() {
            match effect {
                Effect::Quit => return self.quit(event_loop),
                Effect::Close if self.confirm_discard() => {
                    self.session.editor.close_tab(true);
                    queue.extend(self.session.settle());
                }
                Effect::CloseAll if self.confirm_all() => return self.quit(event_loop),
                Effect::OpenDialog => {
                    if let Some(path) = platform::pick_file() {
                        self.open(&path);
                        queue.extend(self.session.settle());
                    } else if cfg!(target_os = "ios") {
                        // The app's folder is where its documents are.
                        let editor = &mut self.session.editor;
                        if !(editor.sidebar.visible && editor.sidebar.focused) {
                            editor.toggle_sidebar();
                        }
                    }
                }
                Effect::ChooseFolder => {
                    #[cfg(target_os = "ios")]
                    crate::ios::choose_folder();
                    #[cfg(not(target_os = "ios"))]
                    if let Some(dir) = platform::pick_folder() {
                        let _ = std::env::set_current_dir(&dir);
                        self.session.editor.set_folder(dir);
                    }
                }
                Effect::SaveAsDialog => {
                    self.save_as();
                }
                Effect::OpenUrl(url) => {
                    if let Err(err) = platform::open_url(&url) {
                        self.session.editor.message = error(format!("cannot open {url}: {err}"));
                    }
                }
                Effect::ToggleFullscreen => {
                    let next = self
                        .window
                        .fullscreen()
                        .is_none()
                        .then_some(Fullscreen::Borderless(None));
                    self.window.set_fullscreen(next);
                }
                Effect::AgentMessage { text, selection } => self.agent_message(text, selection),
                Effect::ThemeChanged | Effect::FontChanged | Effect::Zoom(_) => self.save_state(),
                _ => {}
            }
        }
        self.after_input();
    }

    /// Tells the editor who is connected, for the status line and the prompt.
    fn agent_changed(&mut self) {
        if self
            .working
            .as_ref()
            .is_some_and(|(_, since)| since.elapsed() > WORKING_LIMIT)
        {
            self.working = None;
            self.outbox.clear();
        }
        let agent = match (self.waiters.front(), &self.working) {
            (Some(waiter), _) => Some(stet_core::editor::Agent {
                name: waiter.name.clone(),
                listening: true,
            }),
            (None, Some((name, _))) => Some(stet_core::editor::Agent {
                name: name.clone(),
                listening: false,
            }),
            (None, None) => None,
        };
        if self.session.editor.agent != agent {
            self.session.editor.agent = agent;
            self.window.request_redraw();
        }
    }

    /// One request from the socket.
    fn request(
        &mut self,
        id: u64,
        request: &str,
        reply: std::sync::mpsc::Sender<String>,
        event_loop: &ActiveEventLoop,
    ) {
        let parsed: serde_json::Value = serde_json::from_str(request).unwrap_or_default();
        // Operating the window itself: keys, commands, clicks, and a picture
        // of what it shows. These go through the same handlers as real input.
        let text = |key: &str| parsed[key].as_str().unwrap_or("").to_string();
        let number = |key: &str| parsed[key].as_f64().unwrap_or(0.0);
        let line = match parsed["cmd"].as_str().unwrap_or("") {
            "keys" => Some(format!("keys {}", text("keys"))),
            "type" => Some(format!("text {}", text("text"))),
            "click" => Some(format!("click {} {} {}", number("x"), number("y"), text("button")).replace(" right", "")),
            "move" => Some(format!("move {} {}", number("x"), number("y"))),
            "drag" => Some(format!(
                "drag {} {} {} {}",
                number("x"),
                number("y"),
                number("to_x"),
                number("to_y")
            )),
            "shot" => Some(format!("shot {}", text("path"))),
            _ => None,
        };
        if let Some(mut line) = line {
            if parsed["cmd"] == "click" && parsed["button"] == "right" {
                line = line.replacen("click", "rclick", 1);
            }
            if parsed["cmd"] == "shot" && text("path").is_empty() {
                let _ = reply.send(r#"{"ok":false,"error":"`path` is missing"}"#.to_string());
                return;
            }
            self.drive(&line, event_loop);
            let editor = &mut self.session.editor;
            let answer = serde_json::json!({
                "ok": true,
                "mode": format!("{:?}", editor.mode).to_lowercase(),
                "message": editor.message.as_ref().map(|message| message.text.clone()),
                "menu": editor.palette.is_some() || editor.context_menu.is_some(),
                "prompt": editor.cmdline.as_ref().map(|cmdline| cmdline.text.clone()),
                "tab": editor.active + 1,
                "title": editor.file_name(),
            });
            let _ = reply.send(answer.to_string());
            return;
        }
        if parsed["cmd"] == "command" {
            self.session.editor.run_command(&text("command"));
            let effects = self.session.settle();
            self.effects(effects, event_loop);
            let editor = &self.session.editor;
            let failed = editor.message.as_ref().is_some_and(|message| message.error);
            let answer = serde_json::json!({
                "ok": !failed,
                "message": editor.message.as_ref().map(|message| message.text.clone()),
                "error": failed.then(|| editor.message.as_ref().map(|message| message.text.clone())).flatten(),
            });
            let _ = reply.send(answer.to_string());
            return;
        }
        if parsed["cmd"] == "images" || parsed["cmd"] == "annotate" {
            let answer = crate::ctl::pictures(&mut self.session, &parsed);
            let _ = reply.send(answer.to_string());
            let effects = self.session.settle();
            return self.effects(effects, event_loop);
        }
        if parsed["cmd"] == "wait" {
            let name = parsed["name"]
                .as_str()
                .filter(|name| !name.trim().is_empty())
                .unwrap_or("Claude")
                .to_string();
            self.working = None;
            match self.outbox.pop_front() {
                Some(message) => {
                    let _ = reply.send(message);
                    self.working = Some((name, Instant::now()));
                }
                None => self.waiters.push_back(Waiter { id, name, reply }),
            }
            return self.agent_changed();
        }
        if crate::notebook::agent::COMMANDS.contains(&parsed["cmd"].as_str().unwrap_or("")) {
            crate::notebook::agent::request(&mut self.session, id, &parsed, reply);
            let effects = self.session.settle();
            return self.effects(effects, event_loop);
        }
        let (answer, raise) = crate::ctl::handle(&mut self.session.editor, request);
        let _ = reply.send(answer.to_string());
        let effects = self.session.settle();
        self.effects(effects, event_loop);
        if raise {
            self.window.set_minimized(false);
            self.window.focus_window();
        }
    }

    /// Hands the writer's message to the assistant, or queues it if the
    /// assistant is still busy with the last one.
    fn agent_message(&mut self, text: String, selection: Option<(std::ops::Range<usize>, String)>) {
        let message = crate::ctl::message(&mut self.session.editor, &text, selection).to_string();
        let mut message = Some(message);
        while let (Some(waiter), Some(text)) = (self.waiters.pop_front(), message.take()) {
            match waiter.reply.send(text) {
                Ok(()) => self.working = Some((waiter.name, Instant::now())),
                Err(unsent) => message = Some(unsent.0),
            }
        }
        let editor = &mut self.session.editor;
        match (message, &self.working) {
            (None, Some((name, _))) => {
                editor.message = Some(Message {
                    text: format!("sent to {name}"),
                    error: false,
                })
            }
            (Some(message), Some((name, _))) => {
                editor.message = Some(Message {
                    text: format!("{name} is busy; queued"),
                    error: false,
                });
                self.outbox.push_back(message);
            }
            _ => editor.message = error("no assistant is connected (one connects with `stet ctl wait`)".to_string()),
        }
        self.agent_changed();
    }

    fn key(&mut self, key: KeyEvent, event_loop: &ActiveEventLoop) {
        let effects = self.session.key(key);
        self.effects(effects, event_loop);
    }

    fn mouse_press(&mut self, event_loop: &ActiveEventLoop) {
        let now = Instant::now();
        let clicks = match self.last_click {
            Some((at, place, clicks)) if now - at < DOUBLE && self.near(place, self.mouse) && clicks < 3 => clicks + 1,
            _ => 1,
        };
        self.last_click = Some((now, self.mouse, clicks));
        let session = &mut self.session;
        if session.view.retouch.is_some() {
            session.retouch_press(self.mouse.0, self.mouse.1);
            return self.effects(Vec::new(), event_loop);
        }
        let command = if cfg!(target_os = "macos") {
            self.mods.super_key()
        } else {
            self.mods.control_key()
        };
        let editor = &mut session.editor;
        let target = session.view.target_at(self.mouse.0, self.mouse.1);
        if editor.context_menu.is_some() && !matches!(target, Some(Target::ContextRow(_) | Target::ContextMenu)) {
            // A click elsewhere only dismisses the menu.
            editor.close_context_menu();
            return self.effects(Vec::new(), event_loop);
        }
        match target {
            Some(Target::ContextRow(index)) => editor.menu_click(index),
            Some(Target::ContextMenu) => {}
            Some(Target::PaletteRow(index)) => editor.palette_click(index),
            Some(Target::Palette) => {}
            Some(Target::Scrim) => editor.close_palette(),
            Some(Target::Tab(index)) => editor.switch_tab(index),
            Some(Target::SidebarRow(index)) => editor.sidebar_click(index, command),
            Some(Target::Sidebar) => editor.sidebar.focused = true,
            Some(Target::OutlineRow(index)) => editor.outline_panel_click(index),
            Some(Target::OutlineFold(index)) => editor.outline_panel_fold(index),
            Some(Target::Outline) => {}
            Some(Target::MenuHint) => editor.open_palette(PaletteKind::Help),
            Some(Target::KeyboardDone) => self.keyboard_wanted = false,
            Some(Target::Edit) => {
                self.keyboard_wanted = true;
                // Asked for again even if it is thought to be up: the system
                // may have put it away since.
                self.ime_allowed = false;
            }
            Some(Target::SidebarScrim) => {
                editor.sidebar.visible = false;
                editor.sidebar.focused = false;
            }
            Some(Target::Note(index)) => editor.open_note(index),
            Some(Target::DataRef(index)) => session.view.toggle_preview(index),
            Some(Target::Fold(at)) => editor.fold(&(at + 1).to_string(), Fold::Toggle),
            Some(Target::ProofFold(fold)) => session.view.toggle_proof(fold),
            Some(Target::Divider) => self.splitting = true,
            Some(Target::Sheet) => {}
            Some(Target::SheetScrim) => editor.close_sheet(),
            Some(Target::SheetRow(row)) => editor.sheet_click(row),
            Some(Target::SheetButton(index)) => editor.sheet_press(index),
            Some(Target::Video(index)) => {
                // Played by whatever plays videos here.
                if let Some(video) = session.view.video(index)
                    && let Err(err) = platform::open_url(video)
                {
                    editor.message = error(format!("cannot open {video}: {err}"));
                }
            }
            Some(
                target @ (Target::TableColumn(..)
                | Target::TableRow(_)
                | Target::TableAddColumn(_)
                | Target::TableAddRow(_)),
            ) => {
                if session.view.hover_in_other_pane() {
                    editor.switch_pane();
                }
                let (x, y) = self.mouse;
                match target {
                    Target::TableColumn(line, column) => editor.table_handle(line, Some(column), x, y),
                    Target::TableRow(line) => editor.table_handle(line, None, x, y),
                    Target::TableAddColumn(line) => editor.table_extend(line, true),
                    _ => {
                        if let Target::TableAddRow(line) = target {
                            editor.table_extend(line, false)
                        }
                    }
                }
            }
            None => {
                // A click in the other pane moves the keyboard there first.
                if session.view.over_other_pane(editor, self.mouse.0) {
                    editor.switch_pane();
                }
                let pos = session.view.hit(editor, self.mouse.0, self.mouse.1);
                if command && clicks == 1 && editor.follow_link_at(pos) {
                    // Followed; nothing to select.
                } else {
                    // A double or triple click can be dragged on from, too.
                    self.dragging = true;
                    editor.mouse_down(pos, clicks, self.mods.shift_key());
                }
            }
        }
        session.view.goal_x = None;
        let effects = session.settle();
        self.effects(effects, event_loop);
    }

    /// True if two presses are close enough to be one place pressed twice:
    /// within a few pixels for a pointer, a fingertip for a finger.
    fn near(&self, a: (f32, f32), b: (f32, f32)) -> bool {
        let reach = if self.session.view.touch {
            28.0 * self.session.view.scale
        } else {
            6.0
        };
        (a.0 - b.0).abs() < reach && (a.1 - b.1).abs() < reach
    }

    /// A finger came down, moved or lifted, at a place in the window.
    fn touch(&mut self, id: u64, phase: TouchPhase, x: f32, y: f32, event_loop: &ActiveEventLoop) {
        let (x, y) = (x - self.origin.0, y - self.origin.1);
        let now = Instant::now();
        if phase == TouchPhase::Started {
            self.glide = None;
            if let Some(first) = &mut self.finger {
                // Two fingers are a pinch, or a mistake; neither is a tap.
                if std::mem::replace(&mut first.doing, Doing::Spent) == Doing::Pointing {
                    self.mouse_release();
                }
                self.hold_due = None;
                return;
            }
            self.mouse_move(x, y);
            // What is dragged with a held button is dragged with a held finger.
            let grabbed = self.session.view.retouch.is_some()
                || matches!(self.session.view.target_at(x, y), Some(Target::Divider));
            if grabbed {
                self.mouse_press(event_loop);
            } else {
                self.hold_due = Some(now + HOLD);
            }
            self.finger = Some(Finger {
                id,
                start: (x, y),
                began: now,
                doing: if grabbed { Doing::Pointing } else { Doing::Undecided },
                last: (now, y),
                speed: 0.0,
            });
            return;
        }
        let Some(mut finger) = self.finger.take_if(|finger| finger.id == id) else {
            return;
        };
        if phase == TouchPhase::Moved {
            let slop = 10.0 * self.session.view.scale;
            if finger.doing == Doing::Undecided
                && ((x - finger.start.0).abs() > slop || (y - finger.start.1).abs() > slop)
            {
                self.hold_due = None;
                // A second tap that goes on to move drags a selection out
                // from the word under it; any other moving finger scrolls.
                let again = self.last_click.is_some_and(|(at, place, _)| {
                    finger.began.saturating_duration_since(at) < DOUBLE && self.near(place, finger.start)
                });
                let on_text = self.session.view.target_at(finger.start.0, finger.start.1).is_none();
                if again && on_text {
                    self.mouse_press(event_loop);
                    finger.doing = Doing::Pointing;
                } else {
                    finger.doing = Doing::Scrolling;
                    finger.last = (now, y);
                }
            }
            match finger.doing {
                Doing::Scrolling => {
                    let (then, was) = finger.last;
                    let elapsed = now.saturating_duration_since(then).as_secs_f32();
                    if elapsed > 0.0 {
                        // Smoothed, so one late event does not set the pace of the glide.
                        finger.speed = finger.speed * 0.4 + (was - y) / elapsed * 0.6;
                    }
                    finger.last = (now, y);
                    self.wheel(was - y);
                }
                Doing::Pointing => self.mouse_move(x, y),
                Doing::Undecided | Doing::Spent => {}
            }
            self.finger = Some(finger);
            return;
        }
        // Lifted, or taken away by the system.
        self.hold_due = None;
        match finger.doing {
            Doing::Undecided if phase == TouchPhase::Ended => self.tap(event_loop),
            Doing::Scrolling => {
                let flicked = now.saturating_duration_since(finger.last.0) < Duration::from_millis(80)
                    && finger.speed.abs() > 120.0 * self.session.view.scale;
                if phase == TouchPhase::Ended && flicked && !self.session.view.reduce_motion {
                    self.glide = Some((finger.speed, now));
                    self.window.request_redraw();
                }
            }
            Doing::Pointing => self.mouse_release(),
            Doing::Undecided | Doing::Spent => {}
        }
    }

    /// A finger touched a place and lifted: a click there. The keyboard
    /// comes only for `edit`; once typing, a tap in the text keeps it up.
    fn tap(&mut self, event_loop: &ActiveEventLoop) {
        let view = &self.session.view;
        let target = view.target_at(self.mouse.0, self.mouse.1);
        let drawer = view.drawer();
        if target.is_none() && view.retouch.is_none() && self.keyboard_wanted {
            // Asked for again even if it is thought to be up: the system
            // may have put it away since.
            self.ime_allowed = false;
        }
        self.mouse_press(event_loop);
        self.mouse_release();
        // A document chosen from the drawer puts the drawer away.
        let sidebar = &mut self.session.editor.sidebar;
        if drawer && matches!(target, Some(Target::SidebarRow(_))) && !sidebar.focused {
            sidebar.visible = false;
        }
        self.after_input();
    }

    /// The finger has stayed where it came down: the menu for what is under it.
    fn held(&mut self, event_loop: &ActiveEventLoop) {
        self.hold_due = None;
        if let Some(finger) = self.finger.as_mut().filter(|finger| finger.doing == Doing::Undecided) {
            finger.doing = Doing::Spent;
            self.context_click(event_loop);
        }
    }

    /// Moves the page on after a flick, slowing as it goes.
    fn glide(&mut self) {
        let Some((speed, then)) = self.glide.take() else { return };
        let now = Instant::now();
        let elapsed = now.saturating_duration_since(then).as_secs_f32().min(0.05);
        self.wheel(speed * elapsed);
        let speed = speed * (-2.4 * elapsed).exp();
        if speed.abs() > 24.0 * self.session.view.scale {
            self.glide = Some((speed, now));
        }
    }

    /// Two fingers moved apart or together: the text grows or shrinks, a
    /// step at a time.
    fn pinch(&mut self, delta: f64) {
        self.pinch += delta;
        let steps = (self.pinch / 0.1).trunc();
        if steps != 0.0 {
            self.pinch -= steps * 0.1;
            let view = &mut self.session.view;
            view.set_zoom(steps as i32);
            view.follow_cursor(&mut self.session.editor);
            self.save_state();
            self.window.request_redraw();
        }
    }

    /// A right-click: the menu for whatever is under the pointer.
    fn context_click(&mut self, event_loop: &ActiveEventLoop) {
        let session = &mut self.session;
        let (x, y) = self.mouse;
        if session.view.retouch.is_some() {
            return;
        }
        let editor = &mut session.editor;
        editor.close_context_menu();
        match session.view.target_at(x, y) {
            Some(Target::SidebarRow(index)) => editor.sidebar_menu(index, x, y),
            Some(Target::Tab(index)) => editor.tab_menu(index, x, y),
            Some(Target::TableColumn(line, column)) => editor.table_handle(line, Some(column), x, y),
            Some(Target::TableRow(line)) => editor.table_handle(line, None, x, y),
            None if editor.palette.is_none() => {
                if session.view.over_other_pane(editor, x) {
                    editor.switch_pane();
                }
                match session.view.picture_at(x, y) {
                    // A picture comes out of the text to be worked on.
                    Some(picture) => session.retouch(picture.line, &picture.url, Some(picture.rect)),
                    None => {
                        let pos = session.view.hit(editor, x, y);
                        editor.context_menu_at(pos, x, y);
                    }
                }
            }
            _ => {}
        }
        let effects = session.settle();
        self.effects(effects, event_loop);
    }

    fn mouse_move(&mut self, x: f32, y: f32) {
        self.mouse = (x, y);
        if let Some(retouch) = &mut self.session.view.retouch {
            if retouch.dragging() {
                retouch.drag(x, y);
                self.window.request_redraw();
            }
            return;
        }
        if self.splitting {
            let session = &mut self.session;
            session.view.drag_split(&session.editor, x);
            self.window.request_redraw();
            return;
        }
        if self.session.view.pointer_moved(x, y) {
            self.window.request_redraw();
        }
        let over = matches!(self.session.view.target_at(x, y), Some(Target::Divider));
        self.window.set_cursor(if over {
            CursorIcon::ColResize
        } else {
            CursorIcon::Default
        });
        if self.dragging {
            let session = &mut self.session;
            let pos = session.view.hit(&mut session.editor, x, y);
            session.editor.mouse_drag(pos);
            self.after_input();
        }
    }

    fn mouse_release(&mut self) {
        self.dragging = false;
        self.splitting = false;
        if let Some(retouch) = &mut self.session.view.retouch {
            return retouch.release();
        }
        self.session.editor.mouse_up();
    }

    fn wheel(&mut self, pixels: f32) {
        let session = &mut self.session;
        let over = session.view.target_at(self.mouse.0, self.mouse.1);
        if session.editor.palette.is_some() || session.editor.sheet.is_some() || session.view.retouch.is_some() {
            return;
        }
        if matches!(
            over,
            Some(Target::Outline | Target::OutlineRow(_) | Target::OutlineFold(_))
        ) {
            let rows = (pixels / (28.0 * session.view.scale)).round() as isize;
            session.view.scroll_outline(
                &mut session.editor,
                if rows == 0 { pixels.signum() as isize } else { rows },
            );
        } else if matches!(over, Some(Target::Sidebar | Target::SidebarRow(_))) {
            let rows = (pixels / (28.0 * session.view.scale)).round() as isize;
            session.view.scroll_sidebar(
                &mut session.editor,
                if rows == 0 { pixels.signum() as isize } else { rows },
            );
        } else if session.view.over_other_pane(&session.editor, self.mouse.0)
            && !session.view.notes_beside(&session.editor)
        {
            // Notes beside their pins ride on the document, so it scrolls instead.
            let view = &mut session.view;
            session.editor.with_other_pane(|other| view.scroll_by(other, pixels));
        } else {
            session.view.scroll_by(&mut session.editor, pixels);
        }
        self.window.request_redraw();
    }

    fn drop_file(&mut self, path: &Path, event_loop: &ActiveEventLoop) {
        let editor = &mut self.session.editor;
        let on_margin =
            editor.margin_visible() && (self.session.view.over_other_pane(editor, self.mouse.0) != editor.in_margin());
        let note = path.extension().is_some_and(|ext| ext == "md" || ext == "markdown");
        let effects = if on_margin && !note {
            // Dropped on the margin: the file is kept with the research, not in the document.
            if let Err(err) = editor.attach_to_margin(path) {
                editor.message = error(err);
            }
            self.session.settle()
        } else if !note && (stet_core::editor::is_picture(path) || stet_core::editor::is_video(path)) {
            // A picture or a video from elsewhere is copied in beside the document.
            match self.session.editor.file_link(path) {
                Ok(link) => self.session.text(&link),
                Err(err) => {
                    self.session.editor.message = error(err);
                    self.session.settle()
                }
            }
        } else {
            self.open(path);
            self.session.settle()
        };
        self.effects(effects, event_loop);
    }

    /// One scripted input line. Positions are in logical points.
    fn drive(&mut self, line: &str, event_loop: &ActiveEventLoop) {
        let (command, rest) = line.split_once(' ').unwrap_or((line, ""));
        let numbers: Vec<f32> = rest.split_whitespace().filter_map(|word| word.parse().ok()).collect();
        let scale = self.window.scale_factor() as f32;
        let point = |at: usize| {
            (
                numbers.get(at).copied().unwrap_or(0.0) * scale,
                numbers.get(at + 1).copied().unwrap_or(0.0) * scale,
            )
        };
        match command {
            "keys" => {
                for key in parse_keys(rest) {
                    self.key(key, event_loop);
                }
            }
            "text" => {
                let effects = self.session.text(rest);
                self.effects(effects, event_loop);
            }
            "click" => {
                let (x, y) = point(0);
                self.mouse_move(x, y);
                self.mods = match rest.split_whitespace().last() {
                    Some("cmd") => ModifiersState::SUPER,
                    Some("ctrl") => ModifiersState::CONTROL,
                    Some("shift") => ModifiersState::SHIFT,
                    _ => ModifiersState::empty(),
                };
                for _ in 0..numbers.get(2).map_or(1, |count| *count as usize).clamp(1, 3) {
                    self.mouse_press(event_loop);
                    self.mouse_release();
                }
                self.mods = ModifiersState::empty();
            }
            "move" => {
                let (x, y) = point(0);
                self.mouse_move(x, y);
            }
            "rclick" => {
                let (x, y) = point(0);
                self.mouse_move(x, y);
                self.context_click(event_loop);
            }
            "drag" => {
                let ((x0, y0), (x1, y1)) = (point(0), point(2));
                self.mouse_move(x0, y0);
                self.last_click = None;
                // A fifth number: begin with a double (2) or triple (3) click.
                for _ in 1..numbers.get(4).map_or(1, |count| *count as usize).clamp(1, 3) {
                    self.mouse_press(event_loop);
                    self.mouse_release();
                }
                self.mouse_press(event_loop);
                for step in 1..=8 {
                    let t = step as f32 / 8.0;
                    self.mouse_move(x0 + (x1 - x0) * t, y0 + (y1 - y0) * t);
                }
                self.mouse_release();
            }
            "scroll" => {
                let (x, y) = point(0);
                self.mouse_move(x, y);
                self.wheel(numbers.get(2).copied().unwrap_or(0.0) * scale);
            }
            "resize" => {
                let _ = self.window.request_inner_size(LogicalSize::new(
                    numbers.first().copied().unwrap_or(1040.0),
                    numbers.get(1).copied().unwrap_or(760.0),
                ));
            }
            "drop" => self.drop_file(Path::new(rest.trim()), event_loop),
            "shot" => {
                // What the window shows now, straight from its own renderer.
                self.redraw();
                if let Err(err) = capture(&mut self.gpu, &mut self.session, Path::new(rest.trim())) {
                    eprintln!("stet: shot: {err}");
                }
            }
            // A finger: `tap x y`, `hold x y`, `swipe x0 y0 x1 y1`.
            "tap" | "hold" | "swipe" => {
                let (from, to) = (point(0), if command == "swipe" { point(2) } else { point(0) });
                let at = |(x, y): (f32, f32)| (x + self.origin.0, y + self.origin.1);
                let (from, to) = (at(from), at(to));
                self.touch(0, TouchPhase::Started, from.0, from.1, event_loop);
                for step in 1..=8 {
                    let t = step as f32 / 8.0;
                    if command == "swipe" {
                        let (x, y) = (from.0 + (to.0 - from.0) * t, from.1 + (to.1 - from.1) * t);
                        self.touch(0, TouchPhase::Moved, x, y, event_loop);
                    }
                }
                if command == "hold" {
                    self.held(event_loop);
                }
                self.touch(0, TouchPhase::Ended, to.0, to.1, event_loop);
                // A scripted swipe ends where it ends, with no glide after.
                self.glide = None;
            }
            "quit" => self.quit(event_loop),
            _ => {}
        }
        self.window.request_redraw();
    }

    fn event(&mut self, event: WindowEvent, event_loop: &ActiveEventLoop) {
        match event {
            WindowEvent::CloseRequested => self.effects(vec![Effect::CloseAll], event_loop),
            WindowEvent::Resized(size) => self.resize(size.width, size.height),
            WindowEvent::ScaleFactorChanged { .. } => {
                self.session.view.invalidate();
                let size = surface_size(&self.window);
                self.resize(size.width, size.height);
            }
            WindowEvent::RedrawRequested => self.redraw(),
            // A frame asked for while the window was hidden was dropped.
            WindowEvent::Occluded(false) => self.window.request_redraw(),
            WindowEvent::ModifiersChanged(mods) => self.mods = mods.state(),
            WindowEvent::KeyboardInput { event, .. } if event.state == ElementState::Pressed => {
                match event.logical_key {
                    WinitKey::Named(NamedKey::F11) => return self.effects(vec![Effect::ToggleFullscreen], event_loop),
                    WinitKey::Named(NamedKey::ContextMenu) | WinitKey::Named(NamedKey::F10)
                        if event.logical_key == WinitKey::Named(NamedKey::ContextMenu) || self.mods.shift_key() =>
                    {
                        self.session.editor.open_context_menu(stet_core::editor::MenuAt::Cursor);
                        return self.effects(Vec::new(), event_loop);
                    }
                    WinitKey::Named(NamedKey::F1) => {
                        self.session.editor.open_palette(PaletteKind::Help);
                        return self.effects(Vec::new(), event_loop);
                    }
                    _ => {}
                }
                if let Some(key) = map_key(&event, self.mods) {
                    self.key(key, event_loop);
                }
            }
            WindowEvent::Ime(Ime::Commit(text)) => {
                let effects = self.session.text(&text);
                self.effects(effects, event_loop);
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.mouse_move(position.x as f32 - self.origin.0, position.y as f32 - self.origin.1)
            }
            WindowEvent::Touch(touch) if self.session.view.touch => self.touch(
                touch.id,
                touch.phase,
                touch.location.x as f32,
                touch.location.y as f32,
                event_loop,
            ),
            WindowEvent::PinchGesture { delta, .. } if self.session.view.touch => self.pinch(delta),
            WindowEvent::MouseInput {
                state,
                button: MouseButton::Left,
                ..
            } => match state {
                ElementState::Pressed => self.mouse_press(event_loop),
                ElementState::Released => self.mouse_release(),
            },
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Right,
                ..
            } => self.context_click(event_loop),
            WindowEvent::MouseWheel { delta, .. } => {
                let session = &self.session;
                let line = session.editor.config.font_size * session.editor.config.line_height * session.view.scale;
                self.wheel(match delta {
                    MouseScrollDelta::LineDelta(_, y) => -y * line * 3.0,
                    MouseScrollDelta::PixelDelta(PhysicalPosition { y, .. }) => -y as f32,
                });
            }
            WindowEvent::DroppedFile(path) => self.drop_file(&path, event_loop),
            WindowEvent::Focused(true) => self.came_back(),
            WindowEvent::Focused(false) => self.stepping_away(),
            _ => {}
        }
    }
}

impl ApplicationHandler<Wake> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if let Some(running) = &mut self.running {
            // Back in the foreground, on the platforms that have one.
            if cfg!(target_os = "ios") {
                running.came_back();
            }
            return;
        }
        let Some(prepared) = self.prepared.take() else { return };
        match Running::new(event_loop, prepared, self.proxy.clone()) {
            Ok(mut running) => {
                running.listening = self.listening;
                self.running = Some(running);
                for wake in std::mem::take(&mut self.early) {
                    self.user_event(event_loop, wake);
                }
            }
            Err(err) => {
                // Said now as well: an iOS event loop never returns to say it.
                if cfg!(target_os = "ios") {
                    eprintln!("stet: {err}");
                }
                self.error = Some(err);
                event_loop.exit();
            }
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        if let Some(running) = &mut self.running {
            running.event(event, event_loop);
        }
    }

    fn suspended(&mut self, _: &ActiveEventLoop) {
        if let Some(running) = &mut self.running {
            running.stepping_away();
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, wake: Wake) {
        let Some(running) = &mut self.running else {
            // A file opened from Finder can arrive before the window does.
            return self.early.push(wake);
        };
        match wake {
            Wake::Opened(files) => {
                for file in &files {
                    let editor = &mut running.session.editor;
                    if let Err(err) = editor.open_in_tab(file) {
                        editor.message = error(err);
                    }
                }
                let effects = running.session.settle();
                running.effects(effects, event_loop);
                running.window.set_minimized(false);
                running.window.focus_window();
            }
            Wake::QuitRequested => running.effects(vec![Effect::CloseAll], event_loop),
            Wake::Menu(action) => match action.strip_prefix(':') {
                Some(command) => {
                    running.session.editor.run_command(command);
                    let effects = running.session.settle();
                    running.effects(effects, event_loop);
                }
                None => {
                    for key in parse_keys(&action) {
                        running.key(key, event_loop);
                    }
                }
            },
            Wake::Redraw => {
                running.session.kernels.poll(&mut running.session.editor);
                running.window.request_redraw()
            }
            Wake::Drive(line) => running.drive(&line, event_loop),
            #[cfg(target_os = "ios")]
            Wake::Keyboard => {
                running.layout();
                if !running.session.view.keyboard {
                    // Put away, perhaps by the system's own key: it is not
                    // brought back until the text is tapped again.
                    running.keyboard_wanted = false;
                }
                running.session.view.follow_cursor(&mut running.session.editor);
                running.after_input();
            }
            #[cfg(target_os = "ios")]
            Wake::HardKey(key) => {
                running.held_key = key.map(|key| (key, Instant::now() + REPEAT.0));
                if let Some(key) = key {
                    running.key(key, event_loop);
                }
            }
            #[cfg(target_os = "ios")]
            Wake::Command(command) => {
                running.session.editor.run_command(&command);
                let effects = running.session.settle();
                running.effects(effects, event_loop);
            }
            #[cfg(target_os = "ios")]
            Wake::DismissKeyboard => {
                running.keyboard_wanted = false;
                running.after_input();
            }
            #[cfg(target_os = "ios")]
            Wake::Folder(dir) => {
                running.session.editor.set_folder(dir);
                running.after_input();
            }
            #[cfg(target_os = "ios")]
            Wake::Arrived => {
                running.session.editor.refresh_sidebar();
                running.after_input();
            }
            Wake::Request(id, request, reply) => running.request(id, &request, reply, event_loop),
            Wake::Gone(id) => {
                running.waiters.retain(|waiter| waiter.id != id);
                running.session.kernels.forget(id);
                running.agent_changed();
            }
        }
    }

    #[cfg_attr(not(target_os = "ios"), allow(unused_variables))]
    fn new_events(&mut self, event_loop: &ActiveEventLoop, cause: StartCause) {
        #[cfg(target_os = "ios")]
        if cause == StartCause::Init {
            // The application object exists from here on.
            let to_loop = self.proxy.clone();
            crate::ios::install(move |event| {
                let _ = to_loop.send_event(match event {
                    crate::ios::AppEvent::Open(files) => Wake::Opened(files),
                    crate::ios::AppEvent::Keyboard => Wake::Keyboard,
                    crate::ios::AppEvent::Key(key) => Wake::HardKey(key),
                    crate::ios::AppEvent::Command(name) => Wake::Command(name),
                    crate::ios::AppEvent::DismissKeyboard => Wake::DismissKeyboard,
                    crate::ios::AppEvent::Folder(dir) => Wake::Folder(dir),
                    crate::ios::AppEvent::Arrived => Wake::Arrived,
                });
            });
        }
        let (StartCause::ResumeTimeReached { .. }, Some(running)) = (cause, &mut self.running) else {
            return;
        };
        // Whichever of the things waited for have come due.
        let now = Instant::now();
        let due = |at: Option<Instant>| at.is_some_and(|at| at <= now);
        if due(running.recovery_due) {
            running.recovery_due = None;
            running.session.editor.autosave_margin();
            running.session.editor.write_recovery();
        }
        if due(running.hold_due) {
            running.held(event_loop);
        }
        #[cfg(target_os = "ios")]
        if let Some((key, _)) = running.held_key.filter(|(_, at)| *at <= now) {
            running.held_key = Some((key, now + REPEAT.1));
            running.key(key, event_loop);
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let due = self.running.as_ref().and_then(|running| {
            #[cfg(target_os = "ios")]
            let repeat = running.held_key.map(|(_, at)| at);
            #[cfg(not(target_os = "ios"))]
            let repeat = None;
            [running.recovery_due, running.hold_due, repeat]
                .into_iter()
                .flatten()
                .min()
        });
        event_loop.set_control_flow(due.map_or(ControlFlow::Wait, ControlFlow::WaitUntil));
    }
}

/// The size to draw at: the window's content area, which on iOS is the
/// whole window (its inner area there is the part clear of the screen's edges).
fn surface_size(window: &Window) -> winit::dpi::PhysicalSize<u32> {
    if cfg!(target_os = "ios") {
        window.outer_size()
    } else {
        window.inner_size()
    }
}

fn headless_session(args: &Args) -> Session {
    let (editor, font_dirs) = build_editor(args);
    let mut images = Images::new(no_wake(), None);
    images.blocking = true;
    let mut data = crate::data::Data::new(no_wake());
    data.blocking = true;
    let mut view = View::new(Fonts::new(&editor.config, &font_dirs), images, data);
    view.scale = args.scale;
    view.touch = args.touch;
    // The picture is of the whole screen; the view keeps clear of its edges.
    view.bleed = args.safe.map(|edge| (edge * args.scale).round());
    let [left, top, right, bottom] = view.bleed;
    view.width = ((args.size.0 as f32 * args.scale).round() - left - right).max(1.0);
    view.height = ((args.size.1 as f32 * args.scale).round() - top - bottom).max(1.0);
    #[cfg(feature = "substack")]
    let publish = {
        let mut publish = crate::publish::Publisher::new(no_wake());
        publish.offline = true;
        publish
    };
    #[cfg(feature = "youtube")]
    let youtube = {
        let mut youtube = crate::youtube::Connector::new(no_wake());
        youtube.offline = true;
        youtube
    };
    Session {
        editor,
        view,
        kernels: crate::notebook::Kernels::new(no_wake()),
        #[cfg(feature = "substack")]
        publish,
        #[cfg(feature = "youtube")]
        youtube,
    }
}

/// Renders one frame to a PNG without opening a window.
pub fn screenshot(args: &Args) -> Result<(), String> {
    let out = args.screenshot.as_ref().ok_or("no output path")?;
    let mut session = headless_session(args);

    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default()))
        .map_err(|err| format!("no graphics adapter: {err}"))?;
    let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))
        .map_err(|err| err.to_string())?;
    let format = wgpu::TextureFormat::Rgba8UnormSrgb;
    let mut gpu = Gpu::new(device, queue, format);

    session.settle();
    for key in parse_keys(&args.keys) {
        session.key(key);
    }
    session
        .kernels
        .settle(&mut session.editor, std::time::Duration::from_secs(120));
    // The first frame requests images; the second has them.
    session.view.frame(&mut session.editor);
    for image in session.view.uploads() {
        gpu.upload_image(image.id, image.width, image.height, &image.rgba);
    }
    session.view.follow_cursor(&mut session.editor);

    capture(&mut gpu, &mut session, out)
}

/// Renders the session's current frame into a PNG.
fn capture(gpu: &mut Gpu, session: &mut Session, out: &Path) -> Result<(), String> {
    let frame = session.view.frame(&mut session.editor);
    let [left, top, right, bottom] = session.view.bleed;
    let (width, height) = (
        (session.view.width + left + right) as u32,
        (session.view.height + top + bottom) as u32,
    );
    let format = gpu.format;
    let texture = gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: None,
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let target = texture.create_view(&wgpu::TextureViewDescriptor::default());
    gpu.render(
        &target,
        (width, height),
        (left, top),
        &frame,
        &session.view.layouts,
        &mut session.view.fonts,
    );

    let stride = (width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
    let buffer = gpu.device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: (stride * height) as u64,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = gpu
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
    encoder.copy_texture_to_buffer(
        wgpu::TexelCopyTextureInfo {
            texture: &texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(stride),
                rows_per_image: Some(height),
            },
        },
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
    gpu.queue.submit(Some(encoder.finish()));
    buffer.slice(..).map_async(wgpu::MapMode::Read, |_| {});
    gpu.device
        .poll(wgpu::PollType::wait_indefinitely())
        .map_err(|err| err.to_string())?;
    let mapped = buffer.slice(..).get_mapped_range().map_err(|err| err.to_string())?;
    let mut pixels = Vec::with_capacity((width * height * 4) as usize);
    for row in mapped.chunks(stride as usize) {
        pixels.extend_from_slice(&row[..(width * 4) as usize]);
    }
    if matches!(
        format,
        wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Bgra8UnormSrgb
    ) {
        pixels
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .for_each(|pixel| pixel.swap(0, 2));
    }
    image::save_buffer(out, &pixels, width, height, image::ColorType::Rgba8).map_err(|err| err.to_string())
}

/// Prints how long the hot paths take on the given file.
pub fn bench(args: &Args) {
    let started = Instant::now();
    let mut session = headless_session(args);
    println!("startup (config, fonts, file)   {:>9.2?}", started.elapsed());
    let [prose, mono, ui] = session.view.fonts.names();
    println!("fonts (prose / code / interface) {prose} / {mono} / {ui}");
    let editor = &mut session.editor;
    let text = editor.buf.text();
    println!(
        "document                        {} bytes, {} lines",
        text.len(),
        editor.buf.line_count()
    );

    let time = |label: &str, rounds: u32, work: &mut dyn FnMut()| {
        let started = Instant::now();
        for _ in 0..rounds {
            work();
        }
        println!("{label:<32}{:>9.2?}", started.elapsed() / rounds);
    };
    time("markdown analysis", 20, &mut || {
        std::hint::black_box(stet_core::markdown::parse(&text));
    });
    time("  of which suggestions", 20, &mut || {
        std::hint::black_box(stet_core::critic::parse(&text));
    });
    time("buffer to string", 20, &mut || {
        std::hint::black_box(session.editor.buf.text());
    });
    session.settle();
    // The middle of the document, on the next line of ordinary prose.
    let middle = parse_keys(&format!(
        ":{}<CR>/^[a-z]+ [a-z]+ [a-z]<CR>:noh<CR>",
        session.editor.buf.line_count() / 2
    ));
    for key in middle {
        session.key(key);
    }
    time("first frame (cold layout)", 1, &mut || {
        std::hint::black_box(session.view.frame(&mut session.editor));
    });
    time("frame (warm)", 200, &mut || {
        std::hint::black_box(session.view.frame(&mut session.editor));
    });
    session.key(KeyEvent::new(Key::Char('i')));
    time("keystroke → frame built", 200, &mut || {
        session.key(KeyEvent::new(Key::Char('x')));
        std::hint::black_box(session.view.frame(&mut session.editor));
    });
    time("  of which analysis", 200, &mut || {
        session
            .editor
            .buf
            .replace(session.editor.cursor..session.editor.cursor, "x");
        session.editor.refresh();
    });
    time("  of which key handling", 200, &mut || {
        session.editor.handle_key(KeyEvent::new(Key::Char('x')));
    });
    session.editor.refresh();
    time("page down → frame built", 50, &mut || {
        session.key(KeyEvent::new(Key::PageDown));
        std::hint::black_box(session.view.frame(&mut session.editor));
    });

    let recovery = std::env::temp_dir().join(format!("stet-bench-recovery-{}", std::process::id()));
    session.editor.recovery_dir = Some(recovery.clone());
    time("recovery snapshot", 10, &mut || {
        session.editor.buf.replace(0..0, "x");
        session.editor.write_recovery();
    });
    session.editor.recovery_dir = None;
    let _ = std::fs::remove_dir_all(recovery);

    // Drawing: what the renderer spends on the CPU per frame.
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
    let Ok(adapter) = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default())) else {
        return;
    };
    let Ok((device, queue)) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default())) else {
        return;
    };
    let mut gpu = Gpu::new(device, queue, wgpu::TextureFormat::Bgra8UnormSrgb);
    let (width, height) = (session.view.width as u32, session.view.height as u32);
    let texture = gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: None,
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: gpu.format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
    });
    let target = texture.create_view(&wgpu::TextureViewDescriptor::default());
    for key in parse_keys("<Esc>gg") {
        session.key(key);
    }
    let frame = session.view.frame(&mut session.editor);
    time("draw (first, rasterizes glyphs)", 1, &mut || {
        gpu.render(
            &target,
            (width, height),
            (0.0, 0.0),
            &frame,
            &session.view.layouts,
            &mut session.view.fonts,
        );
    });
    time("draw (warm)", 200, &mut || {
        gpu.render(
            &target,
            (width, height),
            (0.0, 0.0),
            &frame,
            &session.view.layouts,
            &mut session.view.fonts,
        );
    });
    let _ = gpu.device.poll(wgpu::PollType::wait_indefinitely());
}
