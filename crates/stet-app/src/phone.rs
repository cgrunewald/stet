//! The window on a phone: winit events in, frames out through `gpu.rs`. gpui,
//! which draws every desktop's window, does not run on iOS.

use crate::Args;
use crate::app::{self, Answer, Ask, Prepared, Running, Touch, Wake};
use crate::gpu::Gpu;
use crate::platform;
use crate::session::Session;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;
use stet_core::editor::{MenuAt, PaletteKind};
use stet_core::input::parse_keys;
use stet_core::{Effect, Key, KeyEvent, Mods};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition};
use winit::event::{ElementState, Ime, MouseButton, MouseScrollDelta, StartCause, TouchPhase, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key as WinitKey, NamedKey};
use winit::platform::ios::WindowExtIOS;
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::{CursorIcon, Window, WindowId};

/// Reaches the event loop from other threads.
#[derive(Clone)]
pub struct Proxy(EventLoopProxy<Wake>);

impl Proxy {
    /// False once there is no loop left to hear it.
    pub fn send(&self, wake: Wake) -> bool {
        self.0.send_event(wake).is_ok()
    }
}

/// The window, and what draws in it.
pub struct Host {
    gpu: Gpu,
    surface: wgpu::Surface<'static>,
    surface_config: wgpu::SurfaceConfiguration,
    instance: wgpu::Instance,
    // Dropped last, after the surface that points into it.
    window: Arc<Window>,
}

impl Host {
    fn open(event_loop: &ActiveEventLoop) -> Result<Host, String> {
        // A phone's window is its screen, whatever that is at the moment.
        let attributes = Window::default_attributes().with_title("Stet");
        let window = Arc::new(event_loop.create_window(attributes).map_err(|err| err.to_string())?);
        crate::timing("window created");
        if let Ok(RawWindowHandle::UiKit(handle)) = window.window_handle().map(|handle| handle.as_raw()) {
            crate::ios::adopt(handle.ui_view.as_ptr());
        }
        window.recognize_pinch_gesture(true);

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
        let size = window.outer_size();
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
        Ok(Host {
            gpu: Gpu::new(device, queue, format),
            surface,
            surface_config,
            instance,
            window,
        })
    }

    pub fn scale(&self) -> f32 {
        self.window.scale_factor() as f32
    }

    /// The size to draw at, in pixels: all of the screen.
    pub fn size(&self) -> (f32, f32) {
        (self.surface_config.width as f32, self.surface_config.height as f32)
    }

    /// A phone's window is not the writer's to size, so none is remembered.
    pub fn size_to_keep(&self) -> Option<(f32, f32)> {
        None
    }

    pub fn titlebar(&self) -> f32 {
        0.0
    }

    /// The left, top, right and bottom edges to keep clear of, in pixels, and
    /// whether the on-screen keyboard is up.
    pub fn inset(&self) -> ([f32; 4], bool) {
        let (width, height) = self.size();
        let mut inset = [0.0f32; 4];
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
        let scale = self.scale();
        let covered = crate::ios::keyboard_overlap(self.ui_view()) * scale;
        inset[3] = inset[3].max(covered);
        // An attached keyboard leaves only a strip of shortcuts on screen.
        (inset, covered > 120.0 * scale)
    }

    /// The `UIView` the window draws in.
    fn ui_view(&self) -> *mut std::ffi::c_void {
        match self.window.window_handle().map(|handle| handle.as_raw()) {
            Ok(RawWindowHandle::UiKit(handle)) => handle.ui_view.as_ptr(),
            _ => std::ptr::null_mut(),
        }
    }

    pub fn request_redraw(&mut self) {
        self.window.request_redraw();
    }

    pub fn set_title(&mut self, title: &str) {
        self.window.set_title(title);
    }

    pub fn set_ime_allowed(&mut self, allowed: bool) {
        self.window.set_ime_allowed(allowed);
    }

    pub fn set_split_cursor(&mut self, over: bool) {
        self.window.set_cursor(if over {
            CursorIcon::ColResize
        } else {
            CursorIcon::Default
        });
    }

    pub fn toggle_fullscreen(&mut self) {}

    pub fn raise(&mut self) {
        self.window.set_minimized(false);
        self.window.focus_window();
    }

    pub fn resize(&mut self, width: f32, height: f32) {
        let _ = self.window.request_inner_size(LogicalSize::new(width, height));
    }

    /// iOS has no dialogs to stop and ask with, so every answer is ready.
    pub fn ask(&mut self, ask: &Ask) -> Option<Answer> {
        Some(match ask {
            Ask::Open | Ask::Folder => Answer::Path(platform::pick_file()),
            Ask::SaveAs { name, .. } => Answer::Path(platform::pick_save(name)),
            Ask::Unsaved { name, .. } => Answer::Unsaved(platform::confirm_unsaved(name)),
            Ask::Overwrite { name, .. } => Answer::Overwrite(platform::confirm_overwrite(name)),
        })
    }

    /// Uploads the pictures that are ready, and drops the ones not drawn lately.
    pub fn take_pictures(&mut self, session: &mut Session) {
        for image in session.view.uploads() {
            self.gpu.upload_image(image.id, image.width, image.height, &image.rgba);
        }
        let stale = session.view.images.evict(Instant::now());
        self.gpu.free_images(&stale);
    }

    /// Renders the session's current frame into a PNG.
    pub fn capture(&mut self, session: &mut Session, out: &Path) -> Result<(), String> {
        capture(&mut self.gpu, session, out)
    }

    fn surface_resized(&mut self, width: u32, height: u32) {
        self.surface_config.width = width.max(1);
        self.surface_config.height = height.max(1);
        self.surface.configure(&self.gpu.device, &self.surface_config);
    }

    /// Draws a frame of the session. False if the system had nowhere to put it.
    fn present(&mut self, session: &mut Session, origin: (f32, f32), first: bool) -> bool {
        let frame = session.view.frame(&mut session.editor);
        if first {
            crate::timing("first frame laid out");
        }
        let texture = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(texture) => texture,
            // An occluded window is drawn again when it is shown (see
            // `WindowEvent::Occluded`); asking now would spin while hidden.
            wgpu::CurrentSurfaceTexture::Occluded => return false,
            // A timeout drops the frame, so ask for another rather than wait
            // for input: the first frame can time out while the window is
            // still coming on screen.
            wgpu::CurrentSurfaceTexture::Timeout => {
                self.window.request_redraw();
                return false;
            }
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Suboptimal(_) => {
                self.surface.configure(&self.gpu.device, &self.surface_config);
                self.window.request_redraw();
                return false;
            }
            wgpu::CurrentSurfaceTexture::Lost => {
                if let Ok(surface) = self.instance.create_surface(self.window.clone()) {
                    self.surface = surface;
                    self.surface.configure(&self.gpu.device, &self.surface_config);
                    self.window.request_redraw();
                }
                return false;
            }
            wgpu::CurrentSurfaceTexture::Validation => return false,
        };
        if first {
            crate::timing("first surface texture acquired");
        }
        let target = texture.texture.create_view(&wgpu::TextureViewDescriptor::default());
        let size = (self.surface_config.width, self.surface_config.height);
        let view = &mut session.view;
        self.gpu
            .render(&target, size, origin, &frame, &view.layouts, &mut view.fonts);
        self.gpu.queue.present(texture);
        true
    }
}

fn redraw(running: &mut Running) {
    running.begin_frame();
    let first = !running.drawn;
    if !running.host.present(&mut running.session, running.origin, first) {
        return;
    }
    if running.session.view.animating() {
        running.host.request_redraw();
    }
    if !std::mem::replace(&mut running.drawn, true) {
        crate::timing("first frame presented");
    }
}

struct App {
    /// Events that arrived before the window existed.
    early: Vec<Wake>,
    listening: bool,
    prepared: Option<Prepared>,
    proxy: Proxy,
    running: Option<Running>,
    error: Option<String>,
}

pub fn run(args: Args) -> Result<(), String> {
    let prepared = app::prepare(&args);
    let event_loop = EventLoop::<Wake>::with_user_event()
        .build()
        .map_err(|err| err.to_string())?;
    event_loop.set_control_flow(ControlFlow::Wait);
    let proxy = Proxy(event_loop.create_proxy());
    let listening = app::feeds(&args, &proxy);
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

fn map_key(event: &winit::event::KeyEvent, mods: Mods) -> Option<KeyEvent> {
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
    Some(KeyEvent { key, mods })
}

fn event(running: &mut Running, event: WindowEvent) {
    match event {
        WindowEvent::CloseRequested => running.effects(vec![Effect::CloseAll]),
        WindowEvent::Resized(size) => {
            running.host.surface_resized(size.width, size.height);
            running.resized();
        }
        WindowEvent::ScaleFactorChanged { .. } => {
            running.session.view.invalidate();
            let size = running.host.window.outer_size();
            running.host.surface_resized(size.width, size.height);
            running.resized();
        }
        WindowEvent::RedrawRequested => redraw(running),
        // A frame asked for while the window was hidden was dropped.
        WindowEvent::Occluded(false) => running.host.request_redraw(),
        WindowEvent::ModifiersChanged(mods) => {
            let mods = mods.state();
            running.mods = Mods {
                ctrl: mods.control_key(),
                alt: mods.alt_key(),
                shift: mods.shift_key(),
                sup: mods.super_key(),
            };
        }
        WindowEvent::KeyboardInput { event, .. } if event.state == ElementState::Pressed => {
            match event.logical_key {
                WinitKey::Named(NamedKey::F11) => return running.effects(vec![Effect::ToggleFullscreen]),
                WinitKey::Named(NamedKey::ContextMenu) | WinitKey::Named(NamedKey::F10)
                    if event.logical_key == WinitKey::Named(NamedKey::ContextMenu) || running.mods.shift =>
                {
                    running.session.editor.open_context_menu(MenuAt::Cursor);
                    return running.effects(Vec::new());
                }
                WinitKey::Named(NamedKey::F1) => {
                    running.session.editor.open_palette(PaletteKind::Help);
                    return running.effects(Vec::new());
                }
                _ => {}
            }
            if let Some(key) = map_key(&event, running.mods) {
                running.key(key);
            }
        }
        WindowEvent::Ime(Ime::Commit(text)) => {
            let effects = running.session.text(&text);
            running.effects(effects);
        }
        WindowEvent::CursorMoved { position, .. } => running.mouse_move(
            position.x as f32 - running.origin.0,
            position.y as f32 - running.origin.1,
        ),
        WindowEvent::Touch(touch) if running.session.view.touch => {
            let phase = match touch.phase {
                TouchPhase::Started => Touch::Started,
                TouchPhase::Moved => Touch::Moved,
                TouchPhase::Ended => Touch::Ended,
                TouchPhase::Cancelled => Touch::Cancelled,
            };
            running.touch(touch.id, phase, touch.location.x as f32, touch.location.y as f32);
        }
        WindowEvent::PinchGesture { delta, .. } if running.session.view.touch => running.pinch(delta),
        WindowEvent::MouseInput {
            state,
            button: MouseButton::Left,
            ..
        } => match state {
            ElementState::Pressed => running.mouse_press(),
            ElementState::Released => running.mouse_release(),
        },
        WindowEvent::MouseInput {
            state: ElementState::Pressed,
            button: MouseButton::Right,
            ..
        } => running.context_click(),
        WindowEvent::MouseWheel { delta, .. } => {
            let line = running.wheel_line();
            running.wheel(match delta {
                MouseScrollDelta::LineDelta(_, y) => -y * line * 3.0,
                MouseScrollDelta::PixelDelta(PhysicalPosition { y, .. }) => -y as f32,
            });
        }
        WindowEvent::DroppedFile(path) => running.drop_file(&path),
        WindowEvent::Focused(true) => running.came_back(),
        WindowEvent::Focused(false) => running.stepping_away(),
        _ => {}
    }
}

impl App {
    fn start(&mut self, event_loop: &ActiveEventLoop, prepared: Prepared) -> Result<Running, String> {
        crate::timing("event loop ready");
        let host = Host::open(event_loop)?;
        let proxy = self.proxy.clone();
        let mut running = Running::new(
            prepared,
            host,
            Arc::new(move || {
                proxy.send(Wake::Redraw);
            }),
        )?;
        running.listening = self.listening;
        Ok(running)
    }
}

impl ApplicationHandler<Wake> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if let Some(running) = &mut self.running {
            // Back in the foreground.
            return running.came_back();
        }
        let Some(prepared) = self.prepared.take() else { return };
        match self.start(event_loop, prepared) {
            Ok(mut running) => {
                for wake in std::mem::take(&mut self.early) {
                    running.wake(wake);
                }
                self.running = Some(running);
            }
            Err(err) => {
                // Said now as well: an iOS event loop never returns to say it.
                eprintln!("stet: {err}");
                self.error = Some(err);
                event_loop.exit();
            }
        }
    }

    fn window_event(&mut self, _: &ActiveEventLoop, _: WindowId, window_event: WindowEvent) {
        if let Some(running) = &mut self.running {
            event(running, window_event);
        }
    }

    fn suspended(&mut self, _: &ActiveEventLoop) {
        if let Some(running) = &mut self.running {
            running.stepping_away();
        }
    }

    fn user_event(&mut self, _: &ActiveEventLoop, wake: Wake) {
        match &mut self.running {
            Some(running) => running.wake(wake),
            // A file can be opened before the window is there.
            None => self.early.push(wake),
        }
    }

    fn new_events(&mut self, _: &ActiveEventLoop, cause: StartCause) {
        if cause == StartCause::Init {
            // The application object exists from here on.
            let to_loop = self.proxy.clone();
            crate::ios::install(move |event| {
                let _ = to_loop.send(match event {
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
        if let (StartCause::ResumeTimeReached { .. }, Some(running)) = (cause, &mut self.running) {
            running.due();
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let due = self.running.as_ref().and_then(Running::next_due);
        event_loop.set_control_flow(due.map_or(ControlFlow::Wait, ControlFlow::WaitUntil));
    }
}

/// Renders one frame to a PNG without opening a window.
pub fn screenshot(args: &Args) -> Result<(), String> {
    let out = args.screenshot.as_ref().ok_or("no output path")?;
    let mut session = app::headless_session(args);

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

/// Times drawing the session's current frame off-screen.
pub fn bench(session: &mut Session, time: &app::Timer) {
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
