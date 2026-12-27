//! The running app: what input does to the session, the requests it answers,
//! and what is asked on the way out. The window itself is the shell's: gpui on
//! a desktop (`desktop.rs`), winit on a phone (`phone.rs`). Also the
//! off-screen screenshot and benchmark entry points.

use crate::images::Images;
use crate::platform::{self, Unsaved};
use crate::session::Session;
use crate::shell::{Host, Proxy};
use crate::text::Fonts;
use crate::view::{Target, View};
use crate::{Args, build_editor, no_wake};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use stet_core::editor::{Fold, Message, PaletteKind};
use stet_core::input::parse_keys;
use stet_core::{Effect, Key, KeyEvent, Mode, Mods};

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
pub enum Wake {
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

/// What the shell has to ask the writer. A desktop asks with a dialog and
/// answers later; until then nothing else gets through.
#[derive(Clone, Debug)]
pub enum Ask {
    Open,
    #[cfg_attr(target_os = "ios", allow(dead_code))]
    Folder,
    /// Where to save the document called `name`, and what was waiting on it.
    SaveAs {
        name: String,
        then: Option<Leaving>,
    },
    /// Save the document called `name` before it goes?
    Unsaved {
        name: String,
        then: Leaving,
    },
    /// Save over a file that something else changed?
    Overwrite {
        name: String,
        then: Leaving,
    },
}

pub enum Answer {
    Path(Option<PathBuf>),
    Unsaved(Unsaved),
    Overwrite(bool),
}

/// What closes once the document in front may go.
#[derive(Clone, Debug)]
pub enum Leaving {
    Tab,
    /// The app, after these tabs, which have unsaved work, are asked about.
    All(VecDeque<usize>),
}

/// How far along a touch is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Touch {
    Started,
    Moved,
    Ended,
    #[cfg_attr(not(target_os = "ios"), allow(dead_code))]
    Cancelled,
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

pub struct Running {
    pub session: Session,
    pub mods: Mods,
    pub mouse: (f32, f32),
    /// Where the view's top-left corner is in the window. Not the window's
    /// own on a phone, where the view keeps clear of the screen's edges.
    pub origin: (f32, f32),
    finger: Option<Finger>,
    /// When the finger that is down will have been held long enough.
    hold_due: Option<Instant>,
    /// The page still moving after a flick: pixels a second, and as of when.
    glide: Option<(f32, Instant)>,
    /// How much of a pinch has not yet become a step of zoom.
    #[cfg(target_os = "ios")]
    pinch: f64,
    /// The writer tapped into the text, and has not sent the on-screen
    /// keyboard away since.
    pub keyboard_wanted: bool,
    /// A key held down on an attached keyboard, and when it next repeats.
    #[cfg(target_os = "ios")]
    pub held_key: Option<(KeyEvent, Instant)>,
    /// The document last noted as the one to come back to.
    #[cfg(target_os = "ios")]
    opened: Option<std::path::PathBuf>,
    dragging: bool,
    /// The line between the document and the margin is being dragged.
    splitting: bool,
    last_click: Option<(Instant, (f32, f32), u8)>,
    title: String,
    pub ime_allowed: bool,
    recovery_due: Option<Instant>,
    pub drawn: bool,
    /// This process answers later `stet` launches.
    pub listening: bool,
    /// Effects still to be carried out: they wait while something is asked.
    queue: VecDeque<Effect>,
    /// A question is on screen, and not yet answered.
    pub asking: bool,
    /// The app is on its way out; nothing more is written down.
    quitting: bool,
    /// Assistants blocked in `stet ctl wait`, oldest first.
    waiters: VecDeque<Waiter>,
    /// Messages sent while the assistant was busy with an earlier one.
    outbox: VecDeque<String>,
    /// The assistant took a message and has not come back for another yet.
    working: Option<(String, Instant)>,
    // Dropped last: on a phone the surface points into the window.
    pub host: Host,
}

/// What can be made ready while the OS is still creating the window.
pub struct Prepared {
    pub editor: stet_core::Editor,
    fonts: std::thread::JoinHandle<Fonts>,
    touch: bool,
    /// Zoom, window size and the rest, as last left.
    pub state: platform::State,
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
        state: platform::State::load(),
    }
}

struct Waiter {
    id: u64,
    name: String,
    reply: std::sync::mpsc::Sender<String>,
}

/// An assistant that took a message and never returned is forgotten.
const WORKING_LIMIT: Duration = Duration::from_secs(30 * 60);

/// Starts the threads that feed the window from outside: scripted input, and
/// requests from `stet ctl` and later launches. True if this process is the
/// one that answers those.
pub fn feeds(args: &Args, proxy: &Proxy) -> bool {
    if args.drive {
        let proxy = proxy.clone();
        std::thread::spawn(move || {
            for line in std::io::stdin().lines().map_while(Result::ok) {
                if !proxy.send(Wake::Drive(line)) {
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
                } else if !proxy.send(Wake::Drive(line.to_string())) {
                    break;
                }
            }
        });
    }
    if args.new_window {
        return false;
    }
    let proxy = proxy.clone();
    let next_id = std::sync::atomic::AtomicU64::new(1);
    platform::listen(move |request, alive| {
        let id = next_id.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let (reply, answer) = std::sync::mpsc::channel();
        if !proxy.send(Wake::Request(id, request, reply)) {
            return r#"{"ok":false,"error":"stet is closing"}"#.to_string();
        }
        // Most requests are answered at once; an assistant waiting for a
        // message is answered when the writer sends one.
        loop {
            match answer.recv_timeout(Duration::from_millis(400)) {
                Ok(reply) => return reply,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) if alive() => {}
                Err(_) => {
                    proxy.send(Wake::Gone(id));
                    return String::new();
                }
            }
        }
    })
}

fn error(text: String) -> Option<Message> {
    Some(Message { text, error: true })
}

impl Running {
    /// Puts the prepared document into the window `host` has opened.
    pub fn new(prepared: Prepared, host: Host, wake: Arc<dyn Fn() + Send + Sync>) -> Result<Running, String> {
        let Prepared {
            mut editor,
            fonts,
            touch,
            state,
        } = prepared;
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
        view.scale = host.scale();
        view.touch = touch;
        view.zoom = state.zoom.unwrap_or(1.0).clamp(0.5, 4.0);
        view.titlebar = host.titlebar();
        (view.width, view.height) = host.size();
        #[cfg(target_os = "macos")]
        {
            view.reduce_motion = crate::macos::reduce_motion();
        }
        #[cfg(target_os = "ios")]
        {
            view.reduce_motion = crate::ios::reduce_motion();
            view.soft_keyboard = true;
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
            mods: Mods::default(),
            mouse: (0.0, 0.0),
            origin: (0.0, 0.0),
            finger: None,
            hold_due: None,
            glide: None,
            #[cfg(target_os = "ios")]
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
            queue: VecDeque::new(),
            asking: false,
            quitting: false,
            waiters: VecDeque::new(),
            outbox: VecDeque::new(),
            working: None,
            host,
        };
        crate::timing("renderer built");
        running.layout();
        running.session.settle();
        running.after_input();
        crate::timing("ready for first frame");
        Ok(running)
    }

    /// The window has another size, or another number of pixels to the point.
    pub fn resized(&mut self) {
        self.layout();
        let view = &mut self.session.view;
        view.titlebar = self.host.titlebar();
        view.follow_cursor(&mut self.session.editor);
        self.host.request_redraw();
    }

    /// Fits the view to the window: all of it on a desktop; on a phone, the
    /// part clear of the camera, the home indicator and the on-screen
    /// keyboard. Whatever the view lets bleed is drawn in the rest.
    pub fn layout(&mut self) {
        let (width, height) = self.host.size();
        // Left, top, right, bottom.
        #[cfg(not(target_os = "ios"))]
        let inset = [0.0f32; 4];
        #[cfg(target_os = "ios")]
        let inset = {
            let (inset, keyboard) = self.host.inset();
            self.session.view.keyboard = keyboard;
            inset
        };
        self.origin = (inset[0], inset[1]);
        let view = &mut self.session.view;
        view.width = (width - inset[0] - inset[2]).max(1.0);
        view.height = (height - inset[1] - inset[3]).max(1.0);
        view.bleed = inset;
        view.scale = self.host.scale();
    }

    /// Takes in what came from other threads since the last frame, and hands
    /// the renderer any new pictures.
    pub fn begin_frame(&mut self) {
        self.host.take_pictures(&mut self.session);
        #[cfg(feature = "substack")]
        self.session.publish.poll(&mut self.session.editor);
        #[cfg(feature = "youtube")]
        self.session.youtube.poll(&mut self.session.editor);
        self.session.kernels.poll(&mut self.session.editor);
        if !self.drawn {
            crate::timing("first redraw requested");
        }
        self.glide();
    }

    /// Whichever of the things waited for have come due.
    pub fn due(&mut self) {
        let now = Instant::now();
        let due = |at: Option<Instant>| at.is_some_and(|at| at <= now);
        if due(self.recovery_due) {
            self.recovery_due = None;
            self.session.editor.autosave_margin();
            self.session.editor.write_recovery();
        }
        if due(self.hold_due) {
            self.held();
        }
        #[cfg(target_os = "ios")]
        if let Some((key, _)) = self.held_key.filter(|(_, at)| *at <= now) {
            self.held_key = Some((key, now + REPEAT.1));
            self.key(key);
        }
    }

    /// When `due` next has something to do.
    pub fn next_due(&self) -> Option<Instant> {
        #[cfg(target_os = "ios")]
        let repeat = self.held_key.map(|(_, at)| at);
        #[cfg(not(target_os = "ios"))]
        let repeat = None;
        [self.recovery_due, self.hold_due, repeat].into_iter().flatten().min()
    }

    /// Something from outside the window's own events.
    pub fn wake(&mut self, wake: Wake) {
        match wake {
            Wake::Opened(files) => {
                for file in &files {
                    let editor = &mut self.session.editor;
                    if let Err(err) = editor.open_in_tab(file) {
                        editor.message = error(err);
                    }
                }
                let effects = self.session.settle();
                self.effects(effects);
                self.host.raise();
            }
            Wake::QuitRequested => self.effects(vec![Effect::CloseAll]),
            Wake::Menu(action) => match action.strip_prefix(':') {
                Some(command) => {
                    self.session.editor.run_command(command);
                    let effects = self.session.settle();
                    self.effects(effects);
                }
                None => {
                    for key in parse_keys(&action) {
                        self.key(key);
                    }
                }
            },
            Wake::Redraw => {
                self.session.kernels.poll(&mut self.session.editor);
                self.host.request_redraw()
            }
            Wake::Drive(line) => self.drive(&line),
            #[cfg(target_os = "ios")]
            Wake::Keyboard => {
                self.layout();
                if !self.session.view.keyboard {
                    // Put away, perhaps by the system's own key: it is not
                    // brought back until the text is tapped again.
                    self.keyboard_wanted = false;
                }
                self.session.view.follow_cursor(&mut self.session.editor);
                self.after_input();
            }
            #[cfg(target_os = "ios")]
            Wake::HardKey(key) => {
                self.held_key = key.map(|key| (key, Instant::now() + REPEAT.0));
                if let Some(key) = key {
                    self.key(key);
                }
            }
            #[cfg(target_os = "ios")]
            Wake::Command(command) => {
                self.session.editor.run_command(&command);
                let effects = self.session.settle();
                self.effects(effects);
            }
            #[cfg(target_os = "ios")]
            Wake::DismissKeyboard => {
                self.keyboard_wanted = false;
                self.after_input();
            }
            #[cfg(target_os = "ios")]
            Wake::Folder(dir) => {
                self.session.editor.set_folder(dir);
                self.after_input();
            }
            #[cfg(target_os = "ios")]
            Wake::Arrived => {
                self.session.editor.refresh_sidebar();
                self.after_input();
            }
            Wake::Request(id, request, reply) => self.request(id, &request, reply),
            Wake::Gone(id) => {
                self.waiters.retain(|waiter| waiter.id != id);
                self.session.kernels.forget(id);
                self.agent_changed();
            }
        }
    }

    /// Keeps the window chrome in step with the editor after any input.
    pub fn after_input(&mut self) {
        if self.quitting {
            return;
        }
        let editor = &self.session.editor;
        let title = format!(
            "{}{} — Stet",
            editor.file_name(),
            if editor.buf.is_dirty() { " •" } else { "" }
        );
        if title != self.title {
            self.host.set_title(&title);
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
            self.host.set_ime_allowed(ime);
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
        self.host.request_redraw();
    }

    fn open(&mut self, path: &Path) {
        let editor = &mut self.session.editor;
        if let Err(err) = editor.open_path(path) {
            editor.message = error(err);
        }
    }

    fn save_as(&mut self, then: Option<Leaving>) {
        let name = self.session.editor.file_name();
        self.ask(Ask::SaveAs { name, then });
    }

    /// Asks the writer something. A phone has its answer at once; a desktop
    /// brings one to `answered` when the dialog closes.
    fn ask(&mut self, ask: Ask) {
        match self.host.ask(&ask) {
            Some(answer) => self.answered(ask, answer),
            None => self.asking = true,
        }
    }

    /// Carries on from a question. `effects` then picks up what it held up.
    pub fn answered(&mut self, ask: Ask, answer: Answer) {
        self.asking = false;
        match (ask, answer) {
            (Ask::Open, Answer::Path(Some(path))) => {
                self.open(&path);
                self.settle_later();
            }
            (Ask::Open, _) if cfg!(target_os = "ios") => {
                // The app's folder is where its documents are.
                let editor = &mut self.session.editor;
                if !(editor.sidebar.visible && editor.sidebar.focused) {
                    editor.toggle_sidebar();
                }
            }
            (Ask::Folder, Answer::Path(Some(dir))) => {
                let _ = std::env::set_current_dir(&dir);
                self.session.editor.set_folder(dir);
            }
            (Ask::SaveAs { then, .. }, Answer::Path(Some(path))) => self.save(Some(&path), true, then),
            (Ask::Unsaved { then, .. }, Answer::Unsaved(Unsaved::Discard)) => self.left(then),
            (Ask::Unsaved { then, .. }, Answer::Unsaved(Unsaved::Save)) => {
                let editor = &self.session.editor;
                // Saying yes to saving is saying yes to closing; only a
                // change made elsewhere is asked about again.
                if editor.path.is_none() {
                    self.save_as(Some(then));
                } else if editor.changed_on_disk() {
                    let name = editor.file_name();
                    self.ask(Ask::Overwrite { name, then });
                } else {
                    self.save(None, false, Some(then));
                }
            }
            (Ask::Overwrite { then, .. }, Answer::Overwrite(true)) => self.save(None, true, Some(then)),
            // Backed out: whatever was closing stays open.
            _ => {}
        }
    }

    fn save(&mut self, path: Option<&Path>, force: bool, then: Option<Leaving>) {
        let editor = &mut self.session.editor;
        match (editor.save(path, force), then) {
            (Ok(()), Some(then)) => self.left(then),
            (Ok(()), None) => {}
            (Err(err), _) => editor.message = error(err),
        }
    }

    /// Lets the document in front go, once anything unsaved is dealt with.
    fn leave(&mut self, then: Leaving) {
        if !self.session.editor.buf.is_dirty() {
            return self.left(then);
        }
        let name = self.session.editor.file_name();
        self.ask(Ask::Unsaved { name, then });
    }

    /// The document in front may be discarded, or was saved.
    fn left(&mut self, then: Leaving) {
        match then {
            Leaving::Tab => {
                self.session.editor.close_tab(true);
                self.settle_later();
            }
            Leaving::All(tabs) => self.next_tab(tabs),
        }
    }

    /// Asks about each of `tabs` in turn, then quits.
    fn next_tab(&mut self, mut tabs: VecDeque<usize>) {
        let Some(index) = tabs.pop_front() else {
            return self.quit();
        };
        self.session.editor.switch_tab(index);
        self.session.settle();
        self.host.request_redraw();
        self.leave(Leaving::All(tabs));
    }

    fn settle_later(&mut self) {
        let effects = self.session.settle();
        self.queue.extend(effects);
    }

    #[cfg(not(target_os = "ios"))]
    fn quit(&mut self) {
        platform::stop_listening(self.listening);
        self.save_state();
        self.session.editor.shutdown();
        self.quitting = true;
        self.queue.clear();
        self.recovery_due = None;
        self.host.exit();
    }

    /// An iOS app is not quit from inside: closing the last document leaves
    /// an empty page, and the system ends the app when it wants the room.
    #[cfg(target_os = "ios")]
    fn quit(&mut self) {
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
    pub fn stepping_away(&mut self) {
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
            self.host.request_redraw();
        }
    }

    pub fn came_back(&mut self) {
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
        platform::State {
            theme: Some(editor.theme.name.clone()),
            zoom: Some(self.session.view.zoom),
            prose_font: editor.config.prose_font.first().cloned(),
            mono_font: editor.config.mono_font.first().cloned(),
            window: self.host.size_to_keep(),
            last: platform::remembered(editor.path.as_deref()),
            // Kept by the sheets that set them, not by the window.
            ..platform::State::load()
        }
        .save();
    }

    pub fn effects(&mut self, effects: Vec<Effect>) {
        self.queue.extend(effects);
        // A question holds up whatever was to follow it.
        while !self.asking
            && let Some(effect) = self.queue.pop_front()
        {
            match effect {
                Effect::Quit => return self.quit(),
                Effect::Close => self.leave(Leaving::Tab),
                Effect::CloseAll => {
                    let tabs = self.session.editor.dirty_tabs().into_iter().collect();
                    self.next_tab(tabs);
                }
                Effect::OpenDialog => self.ask(Ask::Open),
                Effect::ChooseFolder => {
                    #[cfg(target_os = "ios")]
                    crate::ios::choose_folder();
                    #[cfg(not(target_os = "ios"))]
                    self.ask(Ask::Folder);
                }
                Effect::SaveAsDialog => self.save_as(None),
                Effect::OpenUrl(url) => {
                    if let Err(err) = platform::open_url(&url) {
                        self.session.editor.message = error(format!("cannot open {url}: {err}"));
                    }
                }
                Effect::ToggleFullscreen => self.host.toggle_fullscreen(),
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
            self.host.request_redraw();
        }
    }

    /// One request from the socket.
    fn request(&mut self, id: u64, request: &str, reply: std::sync::mpsc::Sender<String>) {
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
            self.drive(&line);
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
            self.effects(effects);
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
            return self.effects(effects);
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
            return self.effects(effects);
        }
        let (answer, raise) = crate::ctl::handle(&mut self.session.editor, request);
        let _ = reply.send(answer.to_string());
        let effects = self.session.settle();
        self.effects(effects);
        if raise {
            self.host.raise();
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

    pub fn key(&mut self, key: KeyEvent) {
        let effects = self.session.key(key);
        self.effects(effects);
    }

    pub fn mouse_press(&mut self) {
        let now = Instant::now();
        let clicks = match self.last_click {
            Some((at, place, clicks)) if now - at < DOUBLE && self.near(place, self.mouse) && clicks < 3 => clicks + 1,
            _ => 1,
        };
        self.last_click = Some((now, self.mouse, clicks));
        let session = &mut self.session;
        if session.view.retouch.is_some() {
            session.retouch_press(self.mouse.0, self.mouse.1);
            return self.effects(Vec::new());
        }
        let command = if cfg!(target_os = "macos") {
            self.mods.sup
        } else {
            self.mods.ctrl
        };
        let editor = &mut session.editor;
        let target = session.view.target_at(self.mouse.0, self.mouse.1);
        if editor.context_menu.is_some() && !matches!(target, Some(Target::ContextRow(_) | Target::ContextMenu)) {
            // A click elsewhere only dismisses the menu.
            editor.close_context_menu();
            return self.effects(Vec::new());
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
                    editor.mouse_down(pos, clicks, self.mods.shift);
                }
            }
        }
        session.view.goal_x = None;
        let effects = session.settle();
        self.effects(effects);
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
    pub fn touch(&mut self, id: u64, phase: Touch, x: f32, y: f32) {
        let (x, y) = (x - self.origin.0, y - self.origin.1);
        let now = Instant::now();
        if phase == Touch::Started {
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
                self.mouse_press();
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
        if phase == Touch::Moved {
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
                    self.mouse_press();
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
            Doing::Undecided if phase == Touch::Ended => self.tap(),
            Doing::Scrolling => {
                let flicked = now.saturating_duration_since(finger.last.0) < Duration::from_millis(80)
                    && finger.speed.abs() > 120.0 * self.session.view.scale;
                if phase == Touch::Ended && flicked && !self.session.view.reduce_motion {
                    self.glide = Some((finger.speed, now));
                    self.host.request_redraw();
                }
            }
            Doing::Pointing => self.mouse_release(),
            Doing::Undecided | Doing::Spent => {}
        }
    }

    /// A finger touched a place and lifted: a click there. The keyboard
    /// comes only for `edit`; once typing, a tap in the text keeps it up.
    fn tap(&mut self) {
        let view = &self.session.view;
        let target = view.target_at(self.mouse.0, self.mouse.1);
        let drawer = view.drawer();
        if target.is_none() && view.retouch.is_none() && self.keyboard_wanted {
            // Asked for again even if it is thought to be up: the system
            // may have put it away since.
            self.ime_allowed = false;
        }
        self.mouse_press();
        self.mouse_release();
        // A document chosen from the drawer puts the drawer away.
        let sidebar = &mut self.session.editor.sidebar;
        if drawer && matches!(target, Some(Target::SidebarRow(_))) && !sidebar.focused {
            sidebar.visible = false;
        }
        self.after_input();
    }

    /// The finger has stayed where it came down: the menu for what is under it.
    fn held(&mut self) {
        self.hold_due = None;
        if let Some(finger) = self.finger.as_mut().filter(|finger| finger.doing == Doing::Undecided) {
            finger.doing = Doing::Spent;
            self.context_click();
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
    #[cfg(target_os = "ios")]
    pub fn pinch(&mut self, delta: f64) {
        self.pinch += delta;
        let steps = (self.pinch / 0.1).trunc();
        if steps != 0.0 {
            self.pinch -= steps * 0.1;
            let view = &mut self.session.view;
            view.set_zoom(steps as i32);
            view.follow_cursor(&mut self.session.editor);
            self.save_state();
            self.host.request_redraw();
        }
    }

    /// A right-click: the menu for whatever is under the pointer.
    pub fn context_click(&mut self) {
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
        self.effects(effects);
    }

    pub fn mouse_move(&mut self, x: f32, y: f32) {
        self.mouse = (x, y);
        if let Some(retouch) = &mut self.session.view.retouch {
            if retouch.dragging() {
                retouch.drag(x, y);
                self.host.request_redraw();
            }
            return;
        }
        if self.splitting {
            let session = &mut self.session;
            session.view.drag_split(&session.editor, x);
            self.host.request_redraw();
            return;
        }
        if self.session.view.pointer_moved(x, y) {
            self.host.request_redraw();
        }
        let over = matches!(self.session.view.target_at(x, y), Some(Target::Divider));
        self.host.set_split_cursor(over);
        if self.dragging {
            let session = &mut self.session;
            let pos = session.view.hit(&mut session.editor, x, y);
            session.editor.mouse_drag(pos);
            self.after_input();
        }
    }

    pub fn mouse_release(&mut self) {
        self.dragging = false;
        self.splitting = false;
        if let Some(retouch) = &mut self.session.view.retouch {
            return retouch.release();
        }
        self.session.editor.mouse_up();
    }

    /// How far one line of a mouse wheel goes, in pixels.
    pub fn wheel_line(&self) -> f32 {
        let config = &self.session.editor.config;
        config.font_size * config.line_height * self.session.view.scale
    }

    pub fn wheel(&mut self, pixels: f32) {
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
        self.host.request_redraw();
    }

    pub fn drop_file(&mut self, path: &Path) {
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
        self.effects(effects);
    }

    /// One scripted input line. Positions are in logical points.
    fn drive(&mut self, line: &str) {
        let (command, rest) = line.split_once(' ').unwrap_or((line, ""));
        let numbers: Vec<f32> = rest.split_whitespace().filter_map(|word| word.parse().ok()).collect();
        let scale = self.host.scale();
        let point = |at: usize| {
            (
                numbers.get(at).copied().unwrap_or(0.0) * scale,
                numbers.get(at + 1).copied().unwrap_or(0.0) * scale,
            )
        };
        match command {
            "keys" => {
                for key in parse_keys(rest) {
                    self.key(key);
                }
            }
            "text" => {
                let effects = self.session.text(rest);
                self.effects(effects);
            }
            "click" => {
                let (x, y) = point(0);
                self.mouse_move(x, y);
                let held = rest.split_whitespace().last().unwrap_or("");
                self.mods = Mods {
                    sup: held == "cmd",
                    ctrl: held == "ctrl",
                    shift: held == "shift",
                    alt: false,
                };
                for _ in 0..numbers.get(2).map_or(1, |count| *count as usize).clamp(1, 3) {
                    self.mouse_press();
                    self.mouse_release();
                }
                self.mods = Mods::default();
            }
            "move" => {
                let (x, y) = point(0);
                self.mouse_move(x, y);
            }
            "rclick" => {
                let (x, y) = point(0);
                self.mouse_move(x, y);
                self.context_click();
            }
            "drag" => {
                let ((x0, y0), (x1, y1)) = (point(0), point(2));
                self.mouse_move(x0, y0);
                self.last_click = None;
                // A fifth number: begin with a double (2) or triple (3) click.
                for _ in 1..numbers.get(4).map_or(1, |count| *count as usize).clamp(1, 3) {
                    self.mouse_press();
                    self.mouse_release();
                }
                self.mouse_press();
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
                self.host.resize(
                    numbers.first().copied().unwrap_or(1040.0),
                    numbers.get(1).copied().unwrap_or(760.0),
                );
            }
            "drop" => self.drop_file(Path::new(rest.trim())),
            "shot" => {
                // What the window shows now, straight from its own renderer.
                self.begin_frame();
                if let Err(err) = self.host.capture(&mut self.session, Path::new(rest.trim())) {
                    eprintln!("stet: shot: {err}");
                }
            }
            // A finger: `tap x y`, `hold x y`, `swipe x0 y0 x1 y1`.
            "tap" | "hold" | "swipe" => {
                let (from, to) = (point(0), if command == "swipe" { point(2) } else { point(0) });
                let at = |(x, y): (f32, f32)| (x + self.origin.0, y + self.origin.1);
                let (from, to) = (at(from), at(to));
                self.touch(0, Touch::Started, from.0, from.1);
                for step in 1..=8 {
                    let t = step as f32 / 8.0;
                    if command == "swipe" {
                        let (x, y) = (from.0 + (to.0 - from.0) * t, from.1 + (to.1 - from.1) * t);
                        self.touch(0, Touch::Moved, x, y);
                    }
                }
                if command == "hold" {
                    self.held();
                }
                self.touch(0, Touch::Ended, to.0, to.1);
                // A scripted swipe ends where it ends, with no glide after.
                self.glide = None;
            }
            "quit" => self.quit(),
            _ => {}
        }
        self.host.request_redraw();
    }
}

pub fn headless_session(args: &Args) -> Session {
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

/// Runs some work a number of times, and prints how long it takes under a label.
pub type Timer<'a> = dyn Fn(&str, u32, &mut dyn FnMut()) + 'a;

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
    for key in parse_keys("<Esc>gg") {
        session.key(key);
    }
    crate::shell::bench(&mut session, &time);
}
