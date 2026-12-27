//! What makes stet a Mac app rather than a program with a window: files opened
//! from Finder or the Dock arrive as tabs, Quit asks about unsaved work, and
//! the menu bar offers every command.

use muda::accelerator::{Accelerator, Code, Modifiers};
use muda::{AboutMetadata, Menu, MenuItem, PredefinedMenuItem, Submenu};
use objc2::runtime::{AnyClass, AnyObject, Sel};
use objc2::sel;
use objc2_foundation::{NSString, NSURL};
use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use stet_core::input::parse_keys;
use stet_core::{Editor, Key, KeyEvent};

static SINK: OnceLock<Box<dyn Fn() + Send + Sync>> = OnceLock::new();
/// The editor has let everything go: the next request to quit is its own.
static QUITTING: AtomicBool = AtomicBool::new(false);

/// The file a `file:` URL from Finder or the Dock names.
pub fn file_of(url: &str) -> Option<PathBuf> {
    let url = NSURL::URLWithString(&NSString::from_str(url)).filter(|url| url.isFileURL())?;
    url.path().map(|path| PathBuf::from(path.to_string()))
}

// gpui owns the application delegate, and passes on the files it is asked to
// open. Asking before quitting it leaves out, so that is added to its class
// when the app starts.

/// `NSTerminateCancel`: quitting goes through the editor so unsaved
/// documents are asked about; the editor then ends the event loop itself.
extern "C" fn should_terminate(_this: &AnyObject, _cmd: Sel, _sender: &AnyObject) -> usize {
    match SINK.get() {
        Some(sink) if !QUITTING.load(Ordering::Relaxed) => {
            sink();
            0
        }
        _ => 1,
    }
}

/// Lets the app end: call once nothing is left to ask about.
pub fn allow_quit() {
    QUITTING.store(true, Ordering::Relaxed);
}

/// Teaches the application delegate to ask before quitting, which calls
/// `asked` (Dock menu, log out). Call after gpui's application exists.
pub fn install(asked: impl Fn() + Send + Sync + 'static) {
    let Some(class) = AnyClass::get(c"GPUIApplicationDelegate") else {
        return;
    };
    if SINK.set(Box::new(asked)).is_err() {
        return;
    }
    let class = class as *const AnyClass as *mut AnyClass;
    // SAFETY: the function matches the signature its type encoding states
    // (`Q@:@`), and the class exists for the life of the process.
    unsafe {
        let quit: objc2::runtime::Imp =
            std::mem::transmute(should_terminate as extern "C" fn(&AnyObject, Sel, &AnyObject) -> usize);
        objc2::ffi::class_addMethod(class, sel!(applicationShouldTerminate:), quit, c"Q@:@".as_ptr());
    }
}

/// Brings the window back out of the Dock. Call on the main thread.
pub fn unminimize() {
    use objc2::{class, msg_send};
    // SAFETY: the shared application and its list of windows are the
    // process's own, and each message takes and returns what is stated.
    unsafe {
        let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
        let windows: *mut AnyObject = msg_send![app, windows];
        let count: usize = msg_send![windows, count];
        for index in 0..count {
            let window: *mut AnyObject = msg_send![windows, objectAtIndex: index];
            let minimized: bool = msg_send![window, isMiniaturized];
            if minimized {
                let _: () = msg_send![window, deminiaturize: std::ptr::null::<AnyObject>()];
            }
        }
    }
}

/// System Settings → Accessibility → Display → Reduce motion.
pub fn reduce_motion() -> bool {
    use objc2::{class, msg_send};
    // SAFETY: `NSWorkspace.sharedWorkspace` is a class property that returns
    // the process's one workspace object, and the accessor takes no
    // arguments and returns a BOOL.
    unsafe {
        let workspace: *mut AnyObject = msg_send![class!(NSWorkspace), sharedWorkspace];
        !workspace.is_null() && msg_send![workspace, accessibilityDisplayShouldReduceMotion]
    }
}

/// What a menu item does: the same keys the shortcut sends, or a command.
const MENUS: &[(&str, &[(&str, &str)])] = &[
    (
        "File",
        &[
            ("New Tab", "<D-t>"),
            ("Open…", "<D-o>"),
            ("Go to File…", "<D-p>"),
            ("", ""),
            ("Save", "<D-s>"),
            ("Save As…", "<D-S-s>"),
            ("Publish to Substack…", ":publish"),
            ("Connect YouTube…", ":youtube"),
            ("", ""),
            ("Close Tab", "<D-w>"),
        ],
    ),
    (
        "Edit",
        &[
            ("Undo", "<D-z>"),
            ("Redo", "<D-S-z>"),
            ("", ""),
            ("Cut", "<D-x>"),
            ("Copy", "<D-c>"),
            ("Paste", "<D-v>"),
            ("Paste as Plain Text", "<D-S-v>"),
            ("Select All", "<D-a>"),
            ("", ""),
            ("Find…", "<D-f>"),
            ("Find Next", "<D-g>"),
            ("Find Previous", "<D-S-g>"),
            ("", ""),
            ("Bold", "<D-b>"),
            ("Italic", "<D-i>"),
            ("Link", "<D-k>"),
        ],
    ),
    (
        "View",
        &[
            ("File Browser", "<D-\\>"),
            ("Theme…", "<D-S-t>"),
            ("Writing Font…", ":font"),
            ("Code Font…", ":monofont"),
            ("", ""),
            ("Focus Mode", "<D-S-d>"),
            ("Typewriter Scrolling", ":typewriter"),
            ("", ""),
            ("Zoom In", "<D-=>"),
            ("Zoom Out", "<D-->"),
            ("Actual Size", "<D-0>"),
            ("", ""),
            ("Enter Full Screen", "<D-S-f>"),
        ],
    ),
    (
        "Go",
        &[
            ("Follow Link", "<D-CR>"),
            ("Back", "<D-[>"),
            ("Forward", "<D-]>"),
            ("", ""),
            ("Notes Linking Here…", "<D-S-l>"),
            ("", ""),
            ("Next Tab", "<D-S-]>"),
            ("Previous Tab", "<D-S-[>"),
        ],
    ),
    (
        "Review",
        &[
            ("Suggest Edits", "<D-S-e>"),
            ("", ""),
            ("Accept Suggestion", "<D-S-y>"),
            ("Reject Suggestion", "<D-S-n>"),
            ("Next Suggestion", ":nextsuggestion"),
            ("Previous Suggestion", ":prevsuggestion"),
            ("", ""),
            ("Accept All", ":acceptall"),
            ("Reject All", ":rejectall"),
            ("", ""),
            ("Message Assistant…", "<D-S-a>"),
        ],
    ),
];

const HELP: &[(&str, &str)] = &[("All Commands…", "<D-/>"), ("Actions Here…", "<D-.>")];

fn accelerator(event: &KeyEvent) -> Option<Accelerator> {
    let code = match event.key {
        Key::Enter => Code::Enter,
        Key::Char(c) => match c.to_ascii_lowercase() {
            'a' => Code::KeyA,
            'b' => Code::KeyB,
            'c' => Code::KeyC,
            'd' => Code::KeyD,
            'e' => Code::KeyE,
            'f' => Code::KeyF,
            'g' => Code::KeyG,
            'i' => Code::KeyI,
            'k' => Code::KeyK,
            'l' => Code::KeyL,
            'n' => Code::KeyN,
            'o' => Code::KeyO,
            'p' => Code::KeyP,
            'q' => Code::KeyQ,
            's' => Code::KeyS,
            't' => Code::KeyT,
            'v' => Code::KeyV,
            'w' => Code::KeyW,
            'x' => Code::KeyX,
            'y' => Code::KeyY,
            'z' => Code::KeyZ,
            '0' => Code::Digit0,
            '=' => Code::Equal,
            '-' => Code::Minus,
            '/' => Code::Slash,
            '.' => Code::Period,
            '\\' => Code::Backslash,
            '[' => Code::BracketLeft,
            ']' => Code::BracketRight,
            _ => return None,
        },
        _ => return None,
    };
    let mut mods = Modifiers::empty();
    mods.set(Modifiers::META, event.mods.sup);
    mods.set(Modifiers::SHIFT, event.mods.shift);
    mods.set(Modifiers::CONTROL, event.mods.ctrl);
    mods.set(Modifiers::ALT, event.mods.alt);
    Some(Accelerator::new(mods, code))
}

fn item(editor: &Editor, label: &str, action: &str) -> MenuItem {
    // A shortcut the user rebound stays out of the menu, so theirs wins.
    let shortcut = parse_keys(action)
        .first()
        .copied()
        .filter(|event| !action.starts_with(':') && !editor.has_binding(event))
        .and_then(|event| accelerator(&event));
    MenuItem::with_id(action, label, true, shortcut)
}

/// Builds the menu bar and installs it. `chosen` receives the action of
/// each item picked: key notation, or a `:command`.
pub fn menu_bar(editor: &Editor, chosen: impl Fn(String) + Send + Sync + 'static) -> Option<()> {
    let menu = Menu::new();
    let about = AboutMetadata {
        name: Some("Stet".into()),
        version: Some(env!("CARGO_PKG_VERSION").into()),
        copyright: Some("© ArchAstro. MIT license.".into()),
        ..Default::default()
    };
    let app = Submenu::new("Stet", true);
    app.append_items(&[
        &PredefinedMenuItem::about(Some("About Stet"), Some(about)),
        &PredefinedMenuItem::separator(),
        &PredefinedMenuItem::hide(None),
        &PredefinedMenuItem::hide_others(None),
        &PredefinedMenuItem::show_all(None),
        &PredefinedMenuItem::separator(),
        &item(editor, "Quit Stet", "<D-q>"),
    ])
    .ok()?;
    menu.append(&app).ok()?;
    let fill = |submenu: &Submenu, entries: &[(&str, &str)]| {
        for (label, action) in entries {
            let added = if label.is_empty() {
                submenu.append(&PredefinedMenuItem::separator())
            } else {
                submenu.append(&item(editor, label, action))
            };
            added.ok()?;
        }
        Some(())
    };
    for (title, entries) in MENUS {
        let submenu = Submenu::new(*title, true);
        fill(&submenu, entries)?;
        menu.append(&submenu).ok()?;
    }
    let window = Submenu::new("Window", true);
    window
        .append_items(&[&PredefinedMenuItem::minimize(None), &PredefinedMenuItem::maximize(None)])
        .ok()?;
    menu.append(&window).ok()?;
    let help = Submenu::new("Help", true);
    fill(&help, HELP)?;
    menu.append(&help).ok()?;
    menu.init_for_nsapp();
    window.set_as_windows_menu_for_nsapp();
    help.set_as_help_menu_for_nsapp();
    muda::MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |event: muda::MenuEvent| {
        chosen(event.id.0)
    })));
    // Kept for as long as the app runs.
    std::mem::forget(menu);
    Some(())
}
