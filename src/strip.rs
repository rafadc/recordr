//! The strip under the camera: a borderless egui viewport that AppKit is told to treat like a
//! non-activating overlay. egui paints it; everything about the window itself (where it sits,
//! its size, focus, Spaces, hiding) is done here on the NSWindow, because winit can't:
//! - on every Space, full-screen ones too, above the menu bar;
//! - never key, and clicks don't activate recordr, so the call keeps the keyboard;
//! - survives `NSApp.hide` (the main window hides, the strip stays);
//! - hover is polled from the global mouse position: an inactive app gets no mouse-moved events.

use std::{
    cell::RefCell,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering::Relaxed},
    time::{Duration, Instant},
};

use objc2::{
    MainThreadMarker,
    rc::Retained,
    runtime::{AnyClass, Bool, Imp, Sel},
    sel,
};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationOptions, NSColor, NSEvent, NSRunningApplication,
    NSScreen, NSWindow, NSWindowCollectionBehavior, NSWorkspace,
};
use objc2_foundation::{NSPoint, NSRect, NSSize};

/// Window title of the strip viewport; how the NSWindow is found.
pub const TITLE: &str = "recordr strip";
/// How long Stop waits, still recording, before it really stops.
pub const STOP_GRACE: Duration = Duration::from_secs(5);

/// The strip's NSWindow, once egui has created it.
pub fn window() -> Option<Retained<NSWindow>> {
    let mtm = MainThreadMarker::new()?;
    NSApplication::sharedApplication(mtm)
        .windows()
        .iter()
        .find(|w| w.title().to_string() == TITLE)
}

/// The strip may take the keyboard: only while one of its text fields or the shortcut capture
/// is active (`take_keyboard` / `give_back_keyboard`).
static KEYS: AtomicBool = AtomicBool::new(false);

thread_local! {
    // The app that had the keyboard before the strip took it, to give it back.
    static PREV: RefCell<Option<Retained<NSRunningApplication>>> = const { RefCell::new(None) };
}

/// Take the keyboard for a text field: recordr becomes the active app and the strip the key
/// window. No Space switch: the strip is on every Space and recordr has no other window.
pub fn take_keyboard(w: &NSWindow) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    KEYS.store(true, Relaxed);
    let me = NSRunningApplication::currentApplication().processIdentifier();
    let front = NSWorkspace::sharedWorkspace().frontmostApplication();
    if let Some(f) = front.filter(|f| f.processIdentifier() != me) {
        PREV.set(Some(f));
    }
    let _: () = unsafe { objc2::msg_send![w, _setPreventsActivation: false] };
    #[allow(deprecated)]
    NSApplication::sharedApplication(mtm).activateIgnoringOtherApps(true);
    w.makeKeyAndOrderFront(None);
}

/// Done typing (Return, Esc, a click elsewhere in the strip): hand the keyboard back to the app
/// that had it. After a click outside the strip, the app clicked takes it: recordr only steps
/// aside, so the previous app doesn't snatch it back.
pub fn give_back_keyboard(clicked_outside: bool) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    KEYS.store(false, Relaxed);
    let prev = PREV.take();
    let app = NSApplication::sharedApplication(mtm);
    if clicked_outside {
        app.deactivate();
    } else if app.isActive() {
        match prev {
            Some(p) => {
                p.activateWithOptions(NSApplicationActivationOptions::empty());
            }
            None => app.deactivate(),
        }
    }
}

/// winit's windows always say yes to becoming key. Make the strip say no unless a text field
/// wants the keyboard, so clicking it never takes the keyboard from the app in front.
/// (Swapping the window's class instead breaks KVO.)
fn never_key() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        unsafe extern "C" {
            fn class_replaceMethod(
                cls: *const AnyClass,
                name: Sel,
                imp: Imp,
                types: *const std::ffi::c_char,
            ) -> Option<Imp>;
        }
        extern "C-unwind" fn can(this: &NSWindow, _: Sel) -> Bool {
            Bool::new(KEYS.load(Relaxed) || this.title().to_string() != TITLE)
        }
        let Some(cls) = AnyClass::get(c"WinitWindow") else {
            return;
        };
        let imp: Imp =
            unsafe { std::mem::transmute(can as extern "C-unwind" fn(&NSWindow, Sel) -> Bool) };
        for sel in [sel!(canBecomeKeyWindow), sel!(canBecomeMainWindow)] {
            unsafe { class_replaceMethod(cls, sel, imp, c"B@:".as_ptr()) };
        }
    });
}

/// AppKit setup of the strip window (cheap; called every frame).
pub fn configure(w: &NSWindow) {
    never_key();
    // ponytail: private API (what NSPanel's non-activating style uses); an NSPanel host if it ever breaks.
    let _: () = unsafe { objc2::msg_send![w, _setPreventsActivation: !KEYS.load(Relaxed)] };
    if w.level() == 25 {
        return;
    }
    w.setCanHide(false);
    w.setLevel(25); // NSStatusWindowLevel: above the menu bar and full-screen apps
    w.setCollectionBehavior(
        NSWindowCollectionBehavior::CanJoinAllSpaces
            | NSWindowCollectionBehavior::FullScreenAuxiliary
            | NSWindowCollectionBehavior::Stationary
            | NSWindowCollectionBehavior::IgnoresCycle,
    );
    w.setOpaque(false);
    w.setBackgroundColor(Some(&NSColor::clearColor()));
    w.setHasShadow(false);
}

/// Is the active Space another app's full screen? A Regular (Dock) app's windows can't show
/// there, whatever their collection behavior; an Accessory app's can.
// ponytail: private SkyLight calls (type 4 = full-screen Space); a fullscreen-window scan via
// CGWindowList if they ever go away.
pub fn full_screen_space() -> bool {
    unsafe extern "C" {
        fn CGSMainConnectionID() -> i32;
        fn CGSGetActiveSpace(cid: i32) -> u64;
        fn CGSSpaceGetType(cid: i32, space: u64) -> i32;
    }
    unsafe {
        let cid = CGSMainConnectionID();
        CGSSpaceGetType(cid, CGSGetActiveSpace(cid)) == 4
    }
}

/// Where the strip hangs: a screen, and the camera notch on it if there is one.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Spot {
    pub frame: NSRect,
    pub notch: Option<f64>, // width of the camera housing, in points
    pub top: f64,           // height of the band beside it (the menu bar's)
}

/// The screen the mouse is on (the strip moves there when recording starts).
pub fn spot_under_mouse() -> Option<Spot> {
    let mtm = MainThreadMarker::new()?;
    let m = NSEvent::mouseLocation();
    let screens = NSScreen::screens(mtm);
    let s = screens
        .iter()
        .find(|s| contains(s.frame(), m))
        .or_else(|| NSScreen::mainScreen(mtm))?;
    let notch = (s.safeAreaInsets().top > 0.0).then(|| {
        let (l, r) = (s.auxiliaryTopLeftArea(), s.auxiliaryTopRightArea());
        s.frame().size.width - l.size.width - r.size.width
    });
    Some(Spot {
        frame: s.frame(),
        notch,
        top: s.safeAreaInsets().top.max(32.0),
    })
}

fn contains(r: NSRect, p: NSPoint) -> bool {
    p.x >= r.origin.x
        && p.x < r.origin.x + r.size.width
        && p.y >= r.origin.y
        && p.y < r.origin.y + r.size.height
}

/// Hang `w` from the top edge of `spot`, centered, `size` points big.
pub fn place(w: &NSWindow, spot: Spot, size: (f64, f64)) {
    let f = spot.frame;
    let rect = NSRect::new(
        NSPoint::new(
            (f.origin.x + (f.size.width - size.0) / 2.0).round(),
            f.origin.y + f.size.height - size.1,
        ),
        NSSize::new(size.0, size.1),
    );
    if w.frame() != rect {
        w.setFrame_display(rect, true);
    }
}

/// Is the mouse over the window right now?
pub fn mouse_over(w: &NSWindow) -> bool {
    contains(w.frame(), NSEvent::mouseLocation())
}

/// The strip's state, kept by `App`. The window itself lives as long as the app; "not shown"
/// orders it out.
#[derive(Default)]
pub struct Strip {
    pub shown: bool,    // on screen, as the strip or as the dot
    pub hidden: bool,   // reduced to the dot (only while recording)
    pub choosing: bool, // the open "Record which device?" view
    pub spot: Option<Spot>,
    pub stop: Stops,
    pub size: (f64, f64), // what the last frame drew
    pub hover: bool,
    pub open: bool, // Devices or Settings open in the strip (`page`); folded keeps `page`
    pub page: Page,
    pub renaming: bool,        // the selected device's name is being edited
    pub focus_name: bool,      // give the name field the keyboard on the next frame
    pub show_background: bool, // "Background processes" unfolded
    pub filter: String,        // "Filter sources"
    pub keyboard: bool,        // the strip holds the keyboard (a field is active)
    pub drop_focus: bool,      // end any text editing on the next frame
    pressed: bool,             // a mouse button was down at the last tick: only new clicks count
}

impl Strip {
    /// Show it on the screen the mouse is on.
    pub fn show(&mut self) {
        self.shown = true;
        self.spot = spot_under_mouse();
    }

    /// Every frame, from `App::logic` (so also while the main window is hidden): order the
    /// window in or out, keep it hung from the top of its screen, poll hover. A click outside
    /// folds an open Devices or Settings back to the strip, and otherwise closes the strip when
    /// `dismissable`.
    pub fn tick(&mut self, dismissable: bool) {
        let Some(w) = window() else {
            return;
        };
        configure(&w);
        if self.shown && self.spot.is_none() {
            self.spot = spot_under_mouse();
        }
        if let Some(s) = self.spot
            && self.size.0 > 0.0
        {
            place(&w, s, self.size);
        }
        self.hover = self.shown && mouse_over(&w);
        let pressed = NSEvent::pressedMouseButtons() != 0;
        if pressed && !self.pressed && !self.hover && self.shown {
            if self.open || self.keyboard {
                (self.open, self.renaming, self.drop_focus) = (false, false, true);
            } else if dismissable {
                (self.shown, self.choosing) = (false, false);
            }
        }
        self.pressed = pressed;
        set_shown(&w, self.shown);
    }
}

fn set_shown(w: &NSWindow, on: bool) {
    if on && !w.isVisible() {
        w.orderFrontRegardless();
    } else if !on && w.isVisible() {
        w.orderOut(None);
    }
}

/// Stop, with time to change your mind: each recording asked to stop goes on until
/// `STOP_GRACE` has passed. Keyed by the recording's file, not a device index, so two
/// countdowns don't mix and a device list that changes meanwhile can't stop the wrong one.
#[derive(Default)]
pub struct Stops(Vec<(Instant, PathBuf)>);

impl Stops {
    /// Count down to stopping the recording at `file` (pressing Stop again doesn't restart it).
    pub fn start(&mut self, now: Instant, file: &Path) {
        if !self.0.iter().any(|(_, f)| f == file) {
            self.0.push((now, file.to_path_buf()));
        }
    }
    /// Keep recording: forget every countdown.
    pub fn cancel(&mut self) -> Vec<PathBuf> {
        self.0.drain(..).map(|(_, f)| f).collect()
    }
    pub fn running(&self) -> bool {
        !self.0.is_empty()
    }
    /// Time left on the countdown that ends first.
    pub fn left(&self, now: Instant) -> Option<Duration> {
        self.0
            .iter()
            .map(|(t, _)| STOP_GRACE.saturating_sub(now - *t))
            .min()
    }
    /// The recordings whose time is up: stop them now. Each is returned once.
    pub fn due(&mut self, now: Instant) -> Vec<PathBuf> {
        let (due, wait) = self.0.drain(..).partition(|(t, _)| now - *t >= STOP_GRACE);
        self.0 = wait;
        due.into_iter().map(|(_, f)| f).collect()
    }
}

#[test]
fn stop_waits_five_seconds() {
    let t0 = Instant::now();
    let s = |x| Duration::from_secs(x);
    let (a, b) = (Path::new("a.mp3"), Path::new("b.mp3"));
    let mut stops = Stops::default();
    assert!(stops.due(t0).is_empty());
    stops.start(t0, a);
    stops.start(t0 + s(2), a); // pressing Stop again doesn't restart it
    assert_eq!(stops.left(t0 + s(2)), Some(s(3)));
    stops.start(t0 + s(3), b); // a second recording counts down on its own
    assert!(stops.due(t0 + Duration::from_millis(4999)).is_empty());
    assert_eq!(stops.due(t0 + STOP_GRACE), [a]);
    assert_eq!(stops.left(t0 + STOP_GRACE), Some(s(3)));
    assert!(stops.due(t0 + s(7)).is_empty());
    assert_eq!(stops.due(t0 + s(8)), [b]);
    assert!(!stops.running());
    stops.start(t0, a);
    assert_eq!(stops.cancel(), [a]); // Keep recording
    assert!(stops.due(t0 + s(9)).is_empty());
}

// ---- What the strip shows, and the clicks it reports back -------------------------------

pub struct Idea {
    pub text: String,
    pub new: bool, // not in the LLM's previous reply
}

pub struct TaskRow {
    pub who: String,
    pub what: String,
    pub when: String,
    pub mine: bool,
    pub new: bool,
}

pub struct DeviceRow {
    pub name: String,
    pub sources: String,
    pub not_running: Vec<String>,
    pub status: String, // "Stopped, 2 sources", "Live, all audio", "Recording 12:34"
    pub live: bool,
    pub recording: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Page {
    #[default]
    Devices,
    Settings,
}

/// A permission's state, from TCC.
#[derive(Clone, Copy, Default, PartialEq, Debug)]
pub enum Perm {
    #[default]
    Unknown,
    Granted,
    Denied,
}

/// One source row in Devices: an app (all its processes) or an input.
pub struct Row {
    pub key: String, // bundle id, or input uid
    pub input: bool,
    pub name: String,
    pub icon: Option<egui::TextureId>,
    pub symbol: bool,
    pub levels: Option<[f32; 2]>,
    pub note: Option<String>, // "Not running", "Not connected", "No meter": in place of the meter
}

/// The selected device in Devices. Fields marked "edited" are written back by `App`.
#[derive(Default)]
pub struct DevicePage {
    pub name: String, // edited while `renaming`
    pub status: String,
    pub live: bool,
    pub recording: Option<String>, // the file being written
    pub mute: bool,                // edited
    pub system: bool,              // edited
    pub shortcut: String,
    pub capturing: bool,
    pub warnings: Vec<String>, // white bars
    pub errors: Vec<String>,
    pub mine: Vec<Row>,
    pub apps: Vec<Row>,       // available apps
    pub background: Vec<Row>, // available processes without an app
    pub inputs: Vec<Row>,     // available inputs
    pub can_delete: bool,
}

/// Settings. Everything but `perms` and `cli` is edited in place and written back by `App`.
#[derive(Default)]
pub struct SettingsPage {
    pub show_in: usize, // 0 Dock and menu bar, 1 Dock only, 2 Menu bar only
    pub continuity: bool,
    pub folder: String,
    pub lang: String,
    pub silence: bool,
    pub perms: [Perm; 3],
    pub cli: bool,
    pub speakr: bool,
    pub server: String,
    pub token: String,
    pub notes: bool,
    pub user: String,
    pub provider: crate::llm::Provider,
    pub llm_server: String,
    pub model: String,
    pub key: String,
}

pub struct Source {
    pub name: String,
    pub icon: Option<egui::TextureId>,
    pub symbol: bool, // monochrome SF Symbol: tint it
    pub levels: Option<[f32; 2]>,
}

pub enum Upload {
    Ask { file: String, delete_after: bool },
    Busy { file: String },
    Done { msg: String },
}

pub enum Panel {
    Idle,   // not recording
    Choose, // not recording, picking a device
    Recording { open: bool },
    Stopping { left: Duration },
    Silence { since: Duration },
    Upload { label: String, step: Upload },
    Dot { hover: bool },
    Page(Page),
}

/// Everything the strip draws. Built by `App` from its state (or by `demo`).
pub struct View {
    pub panel: Panel,
    pub notch: Option<f64>, // camera housing width; None = no notch, the clock takes its place
    pub header: f32,        // height of the band beside the camera
    pub device: String,
    pub sources: Vec<String>, // names, for the closed strip
    pub shortcut: String,
    pub not_running: Vec<String>,
    pub not_connected: Vec<String>,
    pub recording: bool,
    pub elapsed: Duration,
    pub notes_on: bool,
    pub notes_error: Option<String>,
    pub ideas: Vec<Idea>, // newest first
    pub tasks: Vec<TaskRow>,
    pub summary: String,
    pub done: String,    // final transcript
    pub partial: String, // volatile tail, shown grey
    pub lang: &'static str,
    pub devices: Vec<DeviceRow>,
    pub selected: usize,
    pub live: Vec<Source>, // the selected device's sources, with meters
    pub saves_to: String,
    pub max_h: f32, // the tallest the strip may get (its screen minus 200 pt)
    pub show_background: bool,
    pub filter: String, // edited
    pub renaming: bool,
    pub focus_name: bool,
    pub dev: DevicePage,
    pub set: SettingsPage,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    Record,
    Stop,
    StopNow,
    Keep,
    Hide,
    Show,
    Close,
    Devices,
    Settings,
    Choose(bool),
    Select(usize),
    NewDevice,
    Upload,
    SkipUpload,
    DeleteAfter(bool),
    CancelUpload,
    Dismiss,
    Page(Page),
    Done,
    Start(usize),
    StopDevice(usize),
    Delete,
    Add { key: String, input: bool },
    Remove { key: String, input: bool },
    Rename(bool),
    Capture,
    Shortcut(Option<String>), // the captured shortcut; None = cancelled
    ClearShortcut,
    Background(bool),
    Reveal(String),
    ShowFolder,
    ChooseFolder,
    OpenPerm(usize),
    InstallCli,
    PasteToken,
    PasteKey,
}

// ---- Drawing ------------------------------------------------------------------------------

use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, FontFamily, FontId, Layout, Rect, RichText, Sense,
    Stroke, Vec2, pos2, text::LayoutJob, vec2,
};

const RED: Color32 = Color32::from_rgb(0xFF, 0x4B, 0x3E);
const GREY: Color32 = Color32::from_rgb(0xA9, 0xA9, 0xA9);
const W: Color32 = Color32::WHITE;
const B: Color32 = Color32::BLACK;
const PAD: f32 = 26.0;
const NARROW: f32 = 800.0;
const WIDE: f32 = 1060.0;
const GAP: f32 = 34.0; // between the two columns of the open strip
// ponytail: the open strip shows the newest 8 ideas and 8 tasks (yours first), no scrolling; a scroll
// area if meetings produce more than that matters.
const MAX_ROWS: usize = 8;

/// One sans family for the strip only (the main window keeps egui's font): the system font,
/// SF, whose variable weight axis gives a real regular and bold; Helvetica if SF is missing.
pub fn install_fonts(ctx: &egui::Context) {
    let mut defs = egui::FontDefinitions::default();
    let fallback = defs.families[&FontFamily::Proportional].clone();
    let sf = std::fs::read("/System/Library/Fonts/SFNS.ttf").ok();
    let helvetica = || std::fs::read("/System/Library/Fonts/Helvetica.ttc").ok();
    for (name, weight, helvetica_index) in [("strip-sans", 400.0, 0), ("strip-bold", 700.0, 1)] {
        let data = match (&sf, helvetica()) {
            (Some(bytes), _) => {
                let mut d = egui::FontData::from_owned(bytes.clone());
                d.tweak.coords = egui::epaint::text::VariationCoords::new([("wght", weight)]);
                Some(d)
            }
            (None, Some(bytes)) => {
                let mut d = egui::FontData::from_owned(bytes);
                d.index = helvetica_index;
                Some(d)
            }
            (None, None) => None,
        };
        let mut family = fallback.clone();
        if let Some(d) = data {
            defs.font_data.insert(name.into(), d.into());
            family.insert(0, name.into());
        }
        defs.families.insert(FontFamily::Name(name.into()), family);
    }
    ctx.set_fonts(defs);
}

fn font(family: &str, size: f32) -> FontId {
    FontId::new(size, FontFamily::Name(family.into()))
}
fn sans(size: f32) -> FontId {
    font("strip-sans", size)
}
fn bold(size: f32) -> FontId {
    font("strip-bold", size)
}

fn rich(s: impl Into<String>, f: FontId, c: Color32) -> RichText {
    RichText::new(s).font(f).color(c)
}

fn wrap(ui: &mut egui::Ui, t: RichText) {
    ui.add(egui::Label::new(t).wrap());
}

fn line(ui: &mut egui::Ui, t: RichText) {
    ui.add(egui::Label::new(t).truncate());
}

fn link(ui: &mut egui::Ui, s: &str, f: FontId) -> bool {
    ui.add(egui::Label::new(rich(s, f, W).underline()).sense(Sense::click()))
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .clicked()
}

fn button(ui: &mut egui::Ui, s: &str, filled: bool, size: Vec2) -> bool {
    let (fg, bg, stroke) = if filled {
        (B, W, Stroke::NONE)
    } else {
        (W, B, Stroke::new(1.0, Color32::from_gray(200)))
    };
    ui.add(
        egui::Button::new(rich(s, bold(16.0), fg))
            .fill(bg)
            .stroke(stroke)
            .corner_radius(5.0)
            .min_size(size),
    )
    .clicked()
}

fn record_button(ui: &mut egui::Ui, size: Vec2) -> bool {
    let (r, resp) = ui.allocate_exact_size(size, Sense::click());
    let p = ui.painter();
    p.rect_filled(r, 5, RED);
    let label = p.layout_no_wrap("Record".into(), bold(19.0), B);
    let x = r.center().x - (label.size().x + 22.0) / 2.0;
    p.circle_filled(pos2(x + 6.0, r.center().y), 6.5, B);
    p.galley(
        pos2(x + 22.0, r.center().y - label.size().y / 2.0),
        label,
        B,
    );
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
        .clicked()
}

/// The transcript's last words, as one line: done text white, the volatile tail grey.
fn transcript_job(done: &str, partial: &str, f: FontId, max_chars: usize) -> LayoutJob {
    let total = done.chars().count() + partial.chars().count() + 1;
    let skip = total.saturating_sub(max_chars);
    let mut job = LayoutJob::default();
    let fmt = |c| egui::TextFormat::simple(f.clone(), c);
    if skip > 0 {
        job.append("…", 0.0, fmt(W));
    }
    let done_tail: String = done.chars().skip(skip).collect();
    let skip = skip.saturating_sub(done.chars().count() + 1);
    let partial_tail: String = partial.chars().skip(skip).collect();
    job.append(done_tail.trim_start(), 0.0, fmt(W));
    if !partial_tail.is_empty() {
        job.append(" ", 0.0, fmt(W));
        job.append(partial_tail.trim(), 0.0, fmt(GREY));
    }
    job
}

/// Last sentence of the final text before the one being spoken (the notes-off strip's small line).
fn prev_sentence(done: &str) -> (&str, &str) {
    let ends: Vec<usize> = done
        .char_indices()
        .filter(|(_, c)| matches!(c, '.' | '?' | '!'))
        .map(|(i, _)| i + 1)
        .collect();
    match ends.as_slice() {
        [.., a, b] if *b == done.trim_end().len() => (done[*a..*b].trim(), ""),
        [.., a, b] => (done[*a..*b].trim(), done[*b..].trim()),
        [a] => (done[..*a].trim(), done[*a..].trim()),
        [] => ("", done.trim()),
    }
}

#[test]
fn splits_last_sentence() {
    assert_eq!(prev_sentence("One. Two? Three"), ("Two?", "Three"));
    assert_eq!(prev_sentence("One. Two."), ("Two.", ""));
    assert_eq!(prev_sentence("Just words"), ("", "Just words"));
}

impl View {
    fn width(&self) -> f32 {
        match self.panel {
            Panel::Choose | Panel::Recording { open: true } | Panel::Page(_) => WIDE,
            Panel::Dot { hover: true } => 600.0,
            Panel::Dot { hover: false } => self.notch.unwrap_or(0.0) as f32 + 112.0,
            _ => NARROW,
        }
    }
}

/// Draw the strip; returns what was clicked and the size the window should have.
pub fn show(ui: &mut egui::Ui, v: &mut View) -> (Vec<Action>, Vec2) {
    let mut acts = vec![];
    let width = v.width();
    let bg = ui.max_rect();
    let radius = if matches!(v.panel, Panel::Dot { .. }) {
        12
    } else {
        22
    };
    ui.painter().rect_filled(
        bg,
        CornerRadius {
            nw: 0,
            ne: 0,
            sw: radius,
            se: radius,
        },
        B,
    );
    ui.spacing_mut().item_spacing = vec2(8.0, 6.0);
    let vis = ui.visuals_mut();
    vis.text_cursor.stroke = Stroke::new(2.0, RED); // red is for recording, and the text cursor
    vis.selection.bg_fill = Color32::from_gray(90);
    vis.selection.stroke.color = W;
    vis.window_fill = B; // the Provider menu
    vis.window_stroke = Stroke::new(1.0, GREY);
    vis.extreme_bg_color = B;
    let wv = &mut vis.widgets;
    for w in [
        &mut wv.inactive,
        &mut wv.hovered,
        &mut wv.active,
        &mut wv.open,
    ] {
        (w.bg_fill, w.bg_stroke) = (B, Stroke::new(1.5, W)); // the Speakr checkbox
        w.weak_bg_fill = B;
        w.fg_stroke.color = W;
    }
    wv.hovered.weak_bg_fill = Color32::from_gray(40);
    ui.set_width(width);
    // The window is as tall as the last frame drew: let this frame draw taller (a scroll area
    // would otherwise never grow past it).
    ui.set_max_height(v.max_h.max(bg.height()));
    if let Panel::Dot { hover } = v.panel {
        dot(ui, v, hover, width, &mut acts);
        return (acts, vec2(width, v.header));
    }
    let a = |acts: &mut Vec<Action>, x| acts.push(x);
    let rec_links = [
        ("Hide", Action::Hide),
        ("Devices", Action::Devices),
        ("Stop", Action::Stop),
    ];
    let idle_links = [("Hide", Action::Close), ("Devices", Action::Devices)];
    let recording = format!("Recording {}", v.device);
    let rec = Status::Rec(&recording);
    match &v.panel {
        Panel::Idle | Panel::Choose => {
            header(ui, v, width, Status::Idle, &idle_links, None, &mut acts)
        }
        Panel::Recording { .. } => header(ui, v, width, rec, &rec_links, Some(2), &mut acts),
        Panel::Stopping { .. } | Panel::Silence { .. } => {
            header(ui, v, width, rec, &rec_links[..2], None, &mut acts)
        }
        Panel::Upload { label, .. } => header(
            ui,
            v,
            width,
            Status::Plain(label),
            &[("Devices", Action::Devices)],
            Some(0),
            &mut acts,
        ),
        Panel::Page(page) => {
            let mut links = vec![
                ("Devices", Action::Page(Page::Devices)),
                ("Settings", Action::Page(Page::Settings)),
                ("Done", Action::Done),
            ];
            if v.recording {
                links.push(("Stop", Action::Stop));
            }
            let status = if v.recording { rec } else { Status::Idle };
            let current = (*page == Page::Settings) as usize;
            header(ui, v, width, status, &links, Some(current), &mut acts);
        }
        Panel::Dot { .. } => unreachable!(),
    }
    // The red line under the header: recording, shrinking while Stop counts down.
    if v.recording && !matches!(v.panel, Panel::Upload { .. }) {
        let (r, _) = ui.allocate_exact_size(vec2(width, 3.0), Sense::hover());
        let frac = match v.panel {
            Panel::Stopping { left } => left.as_secs_f32() / STOP_GRACE.as_secs_f32(),
            _ => 1.0,
        };
        ui.painter().rect_filled(r, 0, Color32::from_gray(70));
        let mut red = r;
        red.set_width(r.width() * frac);
        ui.painter().rect_filled(red, 0, RED);
    }
    ui.add_space(14.0);
    ui.horizontal(|ui| {
        ui.add_space(PAD);
        ui.vertical(|ui| {
            let inner = width - 2.0 * PAD;
            ui.set_width(inner);
            match &v.panel {
                Panel::Idle => idle(ui, v, inner, &mut acts),
                Panel::Choose => choose(ui, v, inner, &mut acts),
                Panel::Recording { open: false } => collapsed(ui, v),
                Panel::Recording { open: true } => open(ui, v, inner, &mut acts),
                Panel::Stopping { left } => {
                    line(
                        ui,
                        rich(format!("Stopping in {}", left.as_secs() + 1), bold(46.0), W),
                    );
                    wrap(
                        ui,
                        rich(
                            "Still recording until then, so nothing is lost if you go back.",
                            sans(15.0),
                            W,
                        ),
                    );
                    ui.add_space(12.0);
                    ui.horizontal(|ui| {
                        if button(ui, "Keep recording", true, vec2(180.0, 48.0)) {
                            a(&mut acts, Action::Keep);
                        }
                        ui.add_space(4.0);
                        if button(ui, "Stop now", false, vec2(180.0, 48.0)) {
                            a(&mut acts, Action::StopNow);
                        }
                    });
                }
                Panel::Silence { since } => {
                    line(ui, rich("No sound for 10 minutes", bold(46.0), W));
                    wrap(
                        ui,
                        rich(
                            format!(
                                "No device that is recording has heard anything since {}.",
                                crate::gui::clock(*since)
                            ),
                            sans(15.0),
                            W,
                        ),
                    );
                    ui.add_space(12.0);
                    ui.horizontal(|ui| {
                        if button(ui, "Stop recording", true, vec2(180.0, 48.0)) {
                            a(&mut acts, Action::StopNow);
                        }
                        ui.add_space(4.0);
                        if button(ui, "Keep recording", false, vec2(180.0, 48.0)) {
                            a(&mut acts, Action::Keep);
                        }
                    });
                }
                Panel::Upload { step, .. } => upload(ui, step, &mut acts),
                Panel::Page(Page::Devices) => devices_page(ui, v, inner, &mut acts),
                Panel::Page(Page::Settings) => settings_page(ui, v, inner, &mut acts),
                Panel::Dot { .. } => {}
            }
        });
    });
    ui.add_space(24.0);
    let height = ui.cursor().top() - bg.top();
    (acts, vec2(width, height.ceil()))
}

enum Status<'a> {
    Idle,
    Rec(&'a str),
    Plain(&'a str),
}

/// The band beside the camera: status on the left, links on the right (the last one
/// underlined if `underline`). Without a notch the clock sits where the camera would be.
fn header(
    ui: &mut egui::Ui,
    v: &View,
    width: f32,
    status: Status,
    links: &[(&str, Action)],
    underline: Option<usize>, // this link is underlined, in bold
    acts: &mut Vec<Action>,
) {
    let (rect, _) = ui.allocate_exact_size(vec2(width, v.header), Sense::hover());
    // The status stays left of the camera (or of the centered clock without a notch).
    let middle = v.notch.map_or(120.0, |n| n as f32 + 16.0);
    let mut left = rect;
    left.set_width((width - middle) / 2.0);
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(left)
            .layout(Layout::left_to_right(Align::Center)),
    );
    let lui = &mut child;
    lui.add_space(PAD);
    let dot = |ui: &mut egui::Ui| ui.allocate_exact_size(vec2(14.0, 14.0), Sense::hover()).0;
    match status {
        Status::Idle => {
            let r = dot(lui);
            lui.painter()
                .circle_stroke(r.center(), 6.0, Stroke::new(2.0, W));
            line(lui, rich("Not recording", bold(14.5), W));
        }
        Status::Rec(label) => {
            let r = dot(lui);
            lui.painter().circle_filled(r.center(), 7.0, RED);
            let clock = crate::gui::clock(v.elapsed);
            if v.notch.is_some() {
                // A long device name is what gets cut, not the clock.
                lui.scope(|ui| {
                    ui.set_max_width(ui.available_width() - 80.0);
                    line(ui, rich(label, bold(14.5), W));
                });
                lui.add_space(10.0);
                lui.label(rich(&clock, bold(19.0), W));
            } else {
                line(lui, rich(label, bold(14.5), W));
                let p = ui.painter();
                p.text(rect.center(), Align2::CENTER_CENTER, clock, bold(19.0), W);
            }
        }
        Status::Plain(label) => line(lui, rich(label, bold(14.5), W)),
    }
    let mut right = rect;
    right.set_left(rect.right() - (width - middle) / 2.0);
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(right)
            .layout(Layout::right_to_left(Align::Center)),
    );
    let ui = &mut child;
    {
        ui.add_space(PAD);
        for (i, (s, act)) in links.iter().enumerate().rev() {
            let t = if underline == Some(i) {
                rich(*s, bold(14.5), W).underline()
            } else if *s == "Stop" {
                rich(*s, bold(14.5), W)
            } else {
                rich(*s, sans(14.5), W)
            };
            if ui
                .add(egui::Label::new(t).sense(Sense::click()))
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .clicked()
            {
                acts.push(act.clone());
            }
            ui.add_space(14.0);
        }
    }
}

fn idle(ui: &mut egui::Ui, v: &View, inner: f32, acts: &mut Vec<Action>) {
    let rec_w = 170.0;
    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            ui.set_width(inner - rec_w - 16.0);
            line(ui, rich(&v.device, bold(46.0), W));
        });
        if record_button(ui, vec2(rec_w, 52.0)) {
            acts.push(Action::Record);
        }
    });
    // Sources | Change device | shortcut: the last two have their room; the sources get what's
    // left, as many whole names as fit, then "+3".
    let (r, _) = ui.allocate_exact_size(vec2(inner, 22.0), Sense::hover());
    let y = r.center().y;
    if !v.shortcut.is_empty() {
        let mut job = LayoutJob::simple_singleline(v.shortcut.clone(), sans(13.0), W);
        job.wrap = egui::text::TextWrapping::truncate_at_width(rec_w);
        let g = ui.painter().layout_job(job);
        let at = pos2(r.right() - g.size().x, y - g.size().y / 2.0);
        ui.painter().galley(at, g, W);
    }
    let change = ui
        .painter()
        .layout_no_wrap("Change device".into(), bold(14.0), W);
    let link_rect = Rect::from_min_size(
        pos2(
            r.right() - rec_w - 16.0 - change.size().x,
            y - change.size().y / 2.0,
        ),
        change.size(),
    );
    let resp = ui.put(
        link_rect,
        egui::Label::new(rich("Change device", bold(14.0), W).underline()).sense(Sense::click()),
    );
    if resp
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .clicked()
    {
        acts.push(Action::Choose(true));
    }
    let room = link_rect.left() - r.left() - 16.0;
    let measure = |s: &str| {
        ui.painter()
            .layout_no_wrap(s.into(), sans(15.0), W)
            .size()
            .x
    };
    let more_w = measure(" +99");
    let (shown, hidden) = fit_names(&v.sources, room, more_w, measure);
    let mut job = LayoutJob::simple_singleline(shown, sans(15.0), W);
    if hidden > 0 {
        job.append(
            &format!(" +{hidden}"),
            0.0,
            egui::TextFormat::simple(bold(15.0), W),
        );
    }
    let g = ui.painter().layout_job(job);
    ui.painter()
        .galley(pos2(r.left(), y - g.size().y / 2.0), g, W);
    let bars = [
        (
            &v.not_running,
            "Not running",
            "Join the call first. Apps opened after you press Record aren't recorded.",
        ),
        (
            &v.not_connected,
            "Not connected",
            "Plug it in before you press Record.",
        ),
    ];
    for (names, what, hint) in bars {
        if !names.is_empty() {
            ui.add_space(8.0);
            white_bar(ui, inner, &format!("{what}: {}", names.join(", ")), 18.0);
            wrap(ui, rich(hint, sans(13.0), W));
        }
    }
}

/// As many whole names as fit in `width` ("A, B, C"), leaving `more_w` for "+N" when some
/// don't; returns the text and how many were left out. Never cuts a name.
fn fit_names(
    names: &[String],
    width: f32,
    more_w: f32,
    measure: impl Fn(&str) -> f32,
) -> (String, usize) {
    if measure(&names.join(", ")) <= width {
        return (names.join(", "), 0);
    }
    let mut shown = names.len();
    while shown > 0 && measure(&names[..shown].join(", ")) + more_w > width {
        shown -= 1;
    }
    (names[..shown].join(", "), names.len() - shown)
}

#[test]
fn fits_whole_names_then_counts_the_rest() {
    let names: Vec<String> = [
        "Discord",
        "Google Chrome",
        "Microsoft Teams",
        "Zoom",
        "Slack",
    ]
    .map(String::from)
    .to_vec();
    let len = |s: &str| s.len() as f32; // one unit per character
    assert_eq!(fit_names(&names, 100.0, 4.0, len), (names.join(", "), 0));
    let (shown, more) = fit_names(&names, 45.0, 4.0, len);
    assert_eq!(
        (shown.as_str(), more),
        ("Discord, Google Chrome, Microsoft Teams", 2)
    );
    assert_eq!(fit_names(&names, 5.0, 4.0, len), (String::new(), 5));
}

/// A white warning bar: "⚠  text", black on white.
fn white_bar(ui: &mut egui::Ui, width: f32, text: &str, size: f32) {
    egui::Frame::NONE
        .fill(W)
        .corner_radius(5.0)
        .inner_margin(egui::Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.set_width(width - 24.0);
            line(ui, rich(format!("⚠  {text}"), bold(size), B));
        });
}

fn choose(ui: &mut egui::Ui, v: &View, inner: f32, acts: &mut Vec<Action>) {
    let col = (inner - GAP) / 2.0;
    ui.horizontal_top(|ui| {
        ui.vertical(|ui| {
            ui.set_width(col);
            ui.label(rich("Record which device?", bold(15.0), W));
            for (i, d) in v.devices.iter().enumerate() {
                let (r, resp) = ui.allocate_exact_size(vec2(col, 58.0), Sense::click());
                let sel = i == v.selected;
                let fg = if sel { B } else { W };
                let p = ui.painter();
                if sel {
                    p.rect_filled(r, 5, W);
                }
                p.text(
                    r.min + vec2(14.0, 8.0),
                    Align2::LEFT_TOP,
                    &d.name,
                    bold(19.0),
                    fg,
                );
                p.text(
                    r.min + vec2(14.0, 33.0),
                    Align2::LEFT_TOP,
                    &d.sources,
                    sans(13.0),
                    fg,
                );
                if !d.not_running.is_empty() {
                    p.text(
                        pos2(r.right() - 14.0, r.center().y),
                        Align2::RIGHT_CENTER,
                        format!("⚠  Not running: {}", d.not_running.join(", ")),
                        bold(14.0),
                        fg,
                    );
                }
                if resp
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .clicked()
                {
                    acts.push(Action::Select(i));
                }
            }
            ui.add_space(8.0);
            if link(ui, "New device", bold(14.0)) {
                acts.push(Action::NewDevice);
            }
        });
        ui.add_space(GAP - ui.spacing().item_spacing.x);
        ui.vertical(|ui| {
            ui.set_width(col);
            ui.label(rich(&v.device, bold(15.0), W));
            for s in &v.live {
                let (r, _) = ui.allocate_exact_size(vec2(col, 40.0), Sense::hover());
                let icon = egui::Rect::from_min_size(r.min + vec2(0.0, 6.0), vec2(28.0, 28.0));
                if let Some(t) = s.icon {
                    let img = egui::Image::new((t, icon.size()));
                    let img = if s.symbol { img.tint(W) } else { img };
                    img.paint_at(ui, icon);
                }
                ui.painter().text(
                    pos2(r.left() + 44.0, r.center().y),
                    Align2::LEFT_CENTER,
                    &s.name,
                    bold(16.0),
                    W,
                );
                if let Some(l) = s.levels {
                    let x0 = r.left() + col * 0.4;
                    for (k, level) in l.iter().enumerate() {
                        let y = r.center().y - 4.0 + 7.0 * k as f32;
                        let track = egui::Rect::from_min_max(pos2(x0, y), pos2(r.right(), y + 4.0));
                        ui.painter().rect_filled(track, 0, Color32::from_gray(60));
                        let mut bar = track;
                        bar.set_width(track.width() * level.clamp(0.0, 1.0).sqrt());
                        ui.painter().rect_filled(bar, 0, W);
                    }
                }
            }
            ui.add_space(8.0);
            egui::Grid::new("strip-facts")
                .num_columns(2)
                .min_col_width(col * 0.4 - 8.0)
                .show(ui, |ui| {
                    let on = if v.notes_on { "On" } else { "Off" };
                    for (k, val) in [
                        ("Transcript", v.lang),
                        ("Meeting notes", on),
                        ("Saves to", v.saves_to.as_str()),
                    ] {
                        ui.label(rich(k, sans(14.0), W));
                        ui.label(rich(val, bold(14.0), W));
                        ui.end_row();
                    }
                });
            ui.add_space(20.0);
            if record_button(ui, vec2(col, 60.0)) {
                acts.push(Action::Record);
            }
        });
    });
}

fn collapsed(ui: &mut egui::Ui, v: &View) {
    if !v.notes_on {
        let (prev, now) = prev_sentence(&v.done);
        line(ui, rich(prev, sans(15.0), W));
        let job = transcript_job(now, &v.partial, bold(24.0), 120);
        ui.add(egui::Label::new(job).wrap());
        return;
    }
    match (&v.notes_error, v.ideas.first()) {
        (Some(e), _) => line(ui, rich(e, sans(15.0), RED)),
        (None, Some(i)) => line(ui, rich(&i.text, bold(25.0), W)),
        (None, None) => line(
            ui,
            rich("Key ideas show up a few seconds in.", sans(17.0), GREY),
        ),
    }
    if let Some(t) = v.tasks.iter().rev().find(|t| t.mine) {
        let who = LayoutJob::simple_singleline(format!("{}: {}", t.who, t.what), bold(19.0), B);
        row(
            ui,
            38.0,
            Some(W),
            who,
            Some((t.when.as_str(), sans(16.0), B)),
        );
    }
    let new = v.tasks.iter().filter(|t| t.new).count();
    let more = format!("+{new} task{}", if new == 1 { "" } else { "s" });
    let right = (new > 0).then_some((more.as_str(), bold(15.0), W));
    let right_w = if new > 0 { 90.0 } else { 0.0 };
    let job = fit_tail(
        ui,
        &v.done,
        &v.partial,
        sans(17.0),
        ui.available_width() - right_w,
    );
    row(ui, 30.0, None, job, right);
}

/// One row: `left` cut to fit, `right` right-aligned, on an optional rounded background.
fn row(
    ui: &mut egui::Ui,
    h: f32,
    fill: Option<Color32>,
    mut left: LayoutJob,
    right: Option<(&str, FontId, Color32)>,
) {
    let w = ui.available_width();
    let (r, _) = ui.allocate_exact_size(vec2(w, h), Sense::hover());
    let p = ui.painter();
    let pad = if fill.is_some() { 12.0 } else { 0.0 };
    if let Some(c) = fill {
        p.rect_filled(r, 5, c);
    }
    let mut right_w = 0.0;
    if let Some((s, f, c)) = right {
        let g = p.text(
            pos2(r.right() - pad, r.center().y),
            Align2::RIGHT_CENTER,
            s,
            f,
            c,
        );
        right_w = g.width() + 16.0;
    }
    left.wrap = egui::text::TextWrapping::truncate_at_width(w - 2.0 * pad - right_w);
    let g = p.layout_job(left);
    p.galley(pos2(r.left() + pad, r.center().y - g.size().y / 2.0), g, W);
}

/// The transcript's tail, as long as fits in `width` on one line: the newest words stay visible.
fn fit_tail(ui: &egui::Ui, done: &str, partial: &str, f: FontId, width: f32) -> LayoutJob {
    let mut max = 240;
    loop {
        let job = transcript_job(done, partial, f.clone(), max);
        if max <= 20 || ui.painter().layout_job(job.clone()).size().x <= width {
            return job;
        }
        max -= 8;
    }
}

fn open(ui: &mut egui::Ui, v: &View, inner: f32, acts: &mut Vec<Action>) {
    let heading = |ui: &mut egui::Ui, s: &str| ui.label(rich(s, bold(15.0), W));
    {
        {
            ui.horizontal_top(|ui| {
                if !v.notes_on {
                    let left = inner * 0.62;
                    ui.vertical(|ui| {
                        ui.set_width(left);
                        transcript_heading(ui, v);
                        let job = transcript_job(&v.done, &v.partial, sans(17.0), 900);
                        ui.add(egui::Label::new(job).wrap());
                    });
                    ui.add_space(70.0);
                    ui.vertical(|ui| {
                        heading(ui, "Meeting notes are off");
                        wrap(
                            ui,
                            rich(
                                "Turn them on in Settings to get key ideas, tasks and a summary. \
                                 The transcript is then sent to the LLM you choose.",
                                sans(14.0),
                                W,
                            ),
                        );
                        ui.add_space(16.0);
                        if button(ui, "Open Settings", false, vec2(160.0, 38.0)) {
                            acts.push(Action::Settings);
                        }
                    });
                    return;
                }
                let col = (inner - GAP) / 2.0;
                ui.vertical(|ui| {
                    ui.set_width(col);
                    heading(ui, "Key ideas");
                    if let Some(e) = &v.notes_error {
                        wrap(ui, rich(e, sans(14.0), RED));
                    }
                    for (k, i) in v.ideas.iter().take(MAX_ROWS).enumerate() {
                        let f = if k == 0 { bold(21.0) } else { sans(15.0) };
                        let mut job = LayoutJob::default();
                        if i.new {
                            let mut dot = egui::TextFormat::simple(sans(13.0), RED);
                            dot.valign = Align::Center;
                            job.append("●  ", 0.0, dot);
                        }
                        job.append(&i.text, 0.0, egui::TextFormat::simple(f, W));
                        ui.add(egui::Label::new(job).wrap());
                        ui.add_space(2.0);
                    }
                    if v.ideas.is_empty() {
                        ui.label(rich("They show up a few seconds in.", sans(15.0), GREY));
                    }
                    ui.add_space(16.0);
                    heading(ui, "Summary");
                    let (t, c) = if v.summary.is_empty() {
                        ("Updated every minute and a half.", GREY)
                    } else {
                        (v.summary.as_str(), W)
                    };
                    wrap(ui, rich(t, sans(14.0), c));
                });
                ui.add_space(GAP - ui.spacing().item_spacing.x);
                ui.vertical(|ui| {
                    ui.set_width(col);
                    heading(ui, "Tasks");
                    for t in task_rows(&v.tasks, MAX_ROWS) {
                        let (r, _) = ui.allocate_exact_size(vec2(col, 32.0), Sense::hover());
                        let fg = if t.mine { B } else { W };
                        let p = ui.painter();
                        if t.mine {
                            p.rect_filled(r, 4, W);
                        }
                        if t.new {
                            p.circle_filled(pos2(r.left() + 3.0, r.center().y), 3.0, RED);
                        }
                        let who = if t.who.trim().is_empty() { "?" } else { &t.who };
                        let y = r.center().y;
                        p.text(
                            pos2(r.left() + 11.0, y),
                            Align2::LEFT_CENTER,
                            who,
                            bold(14.0),
                            fg,
                        );
                        let when_w = 90.0;
                        let what = egui::Rect::from_min_max(
                            pos2(r.left() + 68.0, r.top()),
                            pos2(r.right() - when_w, r.bottom()),
                        );
                        let f = if t.mine { bold(14.0) } else { sans(14.0) };
                        let galley = p.layout(t.what.clone(), f, fg, what.width());
                        let galley = if galley.rows.len() > 1 {
                            // ponytail: long tasks cut to one row; wrap the rows if they get cut a lot.
                            let mut j =
                                LayoutJob::simple_singleline(t.what.clone(), sans(14.0), fg);
                            j.wrap = egui::text::TextWrapping::truncate_at_width(what.width());
                            p.layout_job(j)
                        } else {
                            galley
                        };
                        p.galley(pos2(what.left(), y - galley.size().y / 2.0), galley, fg);
                        p.text(
                            pos2(r.right() - 10.0, y),
                            Align2::RIGHT_CENTER,
                            &t.when,
                            sans(13.0),
                            fg,
                        );
                    }
                    if v.tasks.is_empty() {
                        ui.label(rich("None yet.", sans(15.0), GREY));
                    }
                    ui.add_space(16.0);
                    transcript_heading(ui, v);
                    let job = transcript_job(&v.done, &v.partial, sans(15.0), 420);
                    ui.add(egui::Label::new(job).wrap());
                });
            });
        }
    }
}

/// The open strip's task rows: the user's own first, then the newest of everyone else's, up to
/// `max`. Theirs are never cut to make room for someone else's.
fn task_rows(tasks: &[TaskRow], max: usize) -> Vec<&TaskRow> {
    let mine = tasks.iter().filter(|t| t.mine);
    let others: Vec<&TaskRow> = tasks.iter().filter(|t| !t.mine).collect();
    let room = max.saturating_sub(mine.clone().count());
    mine.chain(others[others.len().saturating_sub(room)..].iter().copied())
        .take(max)
        .collect()
}

#[test]
fn my_tasks_come_first_and_stay() {
    let t = |what: &str, mine| TaskRow {
        who: String::new(),
        what: what.into(),
        when: String::new(),
        mine,
        new: false,
    };
    let tasks = [
        t("a", false),
        t("mine1", true),
        t("b", false),
        t("c", false),
        t("mine2", true),
    ];
    let rows: Vec<&str> = task_rows(&tasks, 3)
        .iter()
        .map(|t| t.what.as_str())
        .collect();
    assert_eq!(rows, ["mine1", "mine2", "c"]);
    let rows: Vec<&str> = task_rows(&tasks, 8)
        .iter()
        .map(|t| t.what.as_str())
        .collect();
    assert_eq!(rows, ["mine1", "mine2", "a", "b", "c"]);
}

fn transcript_heading(ui: &mut egui::Ui, v: &View) {
    ui.horizontal(|ui| {
        ui.label(rich("Transcript", bold(15.0), W));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.label(rich(v.lang, bold(13.0), W));
        });
    });
}

fn upload(ui: &mut egui::Ui, step: &Upload, acts: &mut Vec<Action>) {
    match step {
        Upload::Ask { file, delete_after } => {
            line(ui, rich("Upload to Speakr?", bold(46.0), W));
            line(ui, rich(file, sans(14.0), W));
            ui.add_space(10.0);
            let mut d = *delete_after;
            if ui
                .checkbox(
                    &mut d,
                    rich(
                        "Delete the local file after a successful upload",
                        sans(15.0),
                        W,
                    ),
                )
                .changed()
            {
                acts.push(Action::DeleteAfter(d));
            }
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if button(ui, "Upload", true, vec2(150.0, 48.0)) {
                    acts.push(Action::Upload);
                }
                ui.add_space(4.0);
                if button(ui, "Don't upload", false, vec2(150.0, 48.0)) {
                    acts.push(Action::SkipUpload);
                }
            });
        }
        Upload::Busy { file } => {
            ui.horizontal(|ui| {
                ui.add(egui::Spinner::new().size(28.0).color(W));
                line(ui, rich("Uploading…", bold(46.0), W));
            });
            line(ui, rich(file, sans(14.0), W));
            ui.add_space(10.0);
            if button(ui, "Cancel", false, vec2(150.0, 48.0)) {
                acts.push(Action::CancelUpload);
            }
        }
        Upload::Done { msg } => {
            wrap(ui, rich(msg, sans(17.0), W));
            ui.add_space(10.0);
            if button(ui, "OK", true, vec2(150.0, 48.0)) {
                acts.push(Action::Dismiss);
            }
        }
    }
}

// ---- Devices and Settings, inside the strip --------------------------------------------------

const LIST_W: f32 = 252.0; // the device list in Devices
const LINE: Color32 = Color32::from_gray(0x33);
const TYPING: &str = "Typing goes to recordr until you press Return or Esc.";

fn btn(ui: &mut egui::Ui, s: &str, filled: bool, size: Vec2, f: f32) -> bool {
    let (fg, bg, stroke) = if filled {
        (B, W, Stroke::NONE)
    } else {
        (W, B, Stroke::new(1.0, Color32::from_gray(200)))
    };
    ui.add(
        egui::Button::new(rich(s, bold(f), fg))
            .fill(bg)
            .stroke(stroke)
            .corner_radius(6.0)
            .min_size(size),
    )
    .on_hover_cursor(egui::CursorIcon::PointingHand)
    .clicked()
}

/// A switch: white knob left when off, black knob on white when on.
fn switch(ui: &mut egui::Ui, on: &mut bool) -> bool {
    let (r, resp) = ui.allocate_exact_size(vec2(34.0, 20.0), Sense::click());
    if resp.clicked() {
        *on = !*on;
    }
    let p = ui.painter();
    let (fill, knob, x) = if *on {
        (W, B, r.right() - 10.0)
    } else {
        (B, W, r.left() + 10.0)
    };
    p.rect(r, 10, fill, Stroke::new(1.5, W), egui::StrokeKind::Inside);
    p.circle_filled(pos2(x, r.center().y), 6.0, knob);
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
        .clicked()
}

/// A checkbox: a white rounded square with a black tick, and its label in bold.
fn check(ui: &mut egui::Ui, on: &mut bool, label: &str) -> bool {
    let resp = ui
        .horizontal(|ui| {
            let (r, _) = ui.allocate_exact_size(vec2(20.0, 20.0), Sense::hover());
            let p = ui.painter();
            if *on {
                p.rect_filled(r, 4, W);
                let pts = [
                    r.min + vec2(5.0, 10.5),
                    r.min + vec2(8.5, 14.0),
                    r.min + vec2(15.0, 6.5),
                ];
                p.line(pts.to_vec(), Stroke::new(2.0, B));
            } else {
                p.rect_stroke(r, 4, Stroke::new(1.5, W), egui::StrokeKind::Inside);
            }
            ui.label(rich(label, bold(15.0), W));
        })
        .response
        .interact(Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    if resp.clicked() {
        *on = !*on;
    }
    resp.clicked()
}

/// A one-line text field: black with a grey outline, white while it has the keyboard. Esc puts
/// the text back as it was; Return and a click elsewhere keep it.
fn field(
    ui: &mut egui::Ui,
    id: &str,
    text: &mut String,
    width: f32,
    password: bool,
    hint: &str,
    f: FontId,
) -> egui::Response {
    let id = egui::Id::unique(("strip-field", id));
    // Like `Response::has_focus`: egui keeps a widget's focus while its window is in the
    // background, so without the window check a field stays white after the keyboard went back.
    let focused = ui.memory(|m| m.has_focus(id)) && ui.input(|i| i.focused);
    let (bg, fg, stroke) = if focused {
        (W, B, Stroke::NONE)
    } else {
        (B, W, Stroke::new(1.0, Color32::from_gray(0x8A)))
    };
    let r = egui::Frame::NONE
        .fill(bg)
        .stroke(stroke)
        .corner_radius(5.0)
        .inner_margin(egui::Margin::symmetric(10, 4))
        .show(ui, |ui| {
            ui.add(
                egui::TextEdit::singleline(text)
                    .id(id)
                    .frame(egui::Frame::NONE)
                    .password(password)
                    .hint_text(rich(hint, sans(f.size), GREY))
                    .font(f)
                    .text_color(fg)
                    .desired_width(width - 20.0),
            )
        })
        .inner;
    let orig = id.with("orig");
    if r.gained_focus() {
        ui.data_mut(|d| d.insert_temp(orig, text.clone()));
    }
    if r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
        if let Some(o) = ui.data(|d| d.get_temp::<String>(orig)) {
            *text = o;
        }
    }
    r
}

fn typing_hint(ui: &mut egui::Ui) {
    ui.label(rich(TYPING, bold(13.0), W));
}

/// A row of choices; the chosen one filled white.
fn choices(ui: &mut egui::Ui, current: usize, labels: &[&str]) -> Option<usize> {
    let mut picked = None;
    ui.horizontal(|ui| {
        for (i, l) in labels.iter().enumerate() {
            if btn(ui, l, i == current, vec2(0.0, 30.0), 14.0) {
                picked = Some(i);
            }
        }
    });
    picked
}

fn section(ui: &mut egui::Ui, s: &str) {
    ui.label(rich(s, bold(20.0), W));
}

/// Left label of a settings row, `w` wide.
fn label_w(ui: &mut egui::Ui, s: &str, w: f32) {
    let (r, _) = ui.allocate_exact_size(vec2(w, 30.0), Sense::hover());
    ui.painter().text(
        pos2(r.left(), r.center().y),
        Align2::LEFT_CENTER,
        s,
        sans(15.5),
        W,
    );
}

fn note(ui: &mut egui::Ui, s: &str) {
    wrap(ui, rich(s, sans(13.0), GREY));
}

/// One source: icon, name, meter (or a note in its place), and Add or Remove.
fn source_row(ui: &mut egui::Ui, r: &Row, button: Option<(&str, Action)>, acts: &mut Vec<Action>) {
    let w = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(vec2(w, 34.0), Sense::hover());
    let y = rect.center().y;
    let icon = Rect::from_center_size(pos2(rect.left() + 14.0, y), vec2(28.0, 28.0));
    if let Some(t) = r.icon {
        let img = egui::Image::new((t, icon.size()));
        let img = if r.symbol { img.tint(W) } else { img };
        img.paint_at(ui, icon);
    } else {
        // No icon: a monogram, so the column stays even.
        let p = ui.painter();
        p.rect_filled(icon, 7, Color32::from_gray(0x3A));
        let letter: String = r.name.chars().take(1).collect();
        p.text(icon.center(), Align2::CENTER_CENTER, letter, bold(15.0), W);
    }
    let meter_x = rect.left() + w * 0.64;
    let p = ui.painter();
    let mut job = LayoutJob::simple_singleline(r.name.clone(), bold(15.5), W);
    job.wrap = egui::text::TextWrapping::truncate_at_width(meter_x - rect.left() - 60.0);
    let g = p.layout_job(job);
    p.galley(pos2(rect.left() + 42.0, y - g.size().y / 2.0), g, W);
    if let Some(n) = &r.note {
        let c = if n == "No meter" { GREY } else { W };
        p.text(pos2(meter_x, y), Align2::LEFT_CENTER, n, bold(13.5), c);
    } else if let Some(l) = r.levels {
        meter(p, pos2(meter_x, y - 4.0), l);
    }
    if let Some((label, act)) = button {
        let b = Rect::from_min_size(pos2(rect.right() - 78.0, y - 14.0), vec2(78.0, 28.0));
        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(b));
        if btn(&mut child, label, false, b.size(), 13.0) {
            acts.push(act);
        }
    }
    let (l, _) = ui.allocate_exact_size(vec2(w, 1.0), Sense::hover());
    ui.painter().rect_filled(l, 0, LINE);
}

/// Two L/R bars, 170 pt long, white on dark grey.
fn meter(p: &egui::Painter, at: egui::Pos2, levels: [f32; 2]) {
    for (k, level) in levels.iter().enumerate() {
        let track = Rect::from_min_size(at + vec2(0.0, 8.0 * k as f32), vec2(170.0, 5.0));
        p.rect_filled(track, 2, Color32::from_gray(0x3A));
        let mut bar = track;
        bar.set_width(track.width() * level.clamp(0.0, 1.0).sqrt());
        p.rect_filled(bar, 2, W);
    }
}

fn devices_page(ui: &mut egui::Ui, v: &mut View, inner: f32, acts: &mut Vec<Action>) {
    // Explicit column rects: inside `horizontal` a column may only be one row tall, which
    // would squash the scroll area.
    let o = ui.cursor().min;
    let gap = 14.0;
    let col = |x: f32, w: f32| {
        egui::UiBuilder::new()
            .max_rect(Rect::from_min_size(pos2(x, o.y), vec2(w, v.max_h)))
            .layout(Layout::top_down(Align::Min))
    };
    let mut left = ui.new_child(col(o.x, LIST_W));
    device_list(&mut left, v, acts);
    let w = inner - LIST_W - 2.0 * gap - 1.0;
    let mut right = ui.new_child(col(o.x + LIST_W + 2.0 * gap + 1.0, w));
    device_detail(&mut right, v, w, o.y, acts);
    let bottom = left.min_rect().bottom().max(right.min_rect().bottom());
    let x = o.x + LIST_W + gap;
    ui.painter().vline(
        x,
        o.y - 8.0..=bottom,
        Stroke::new(1.0, Color32::from_gray(0x4A)),
    );
    ui.allocate_rect(
        Rect::from_min_max(o, pos2(o.x + inner, bottom)),
        Sense::hover(),
    );
}

fn device_list(ui: &mut egui::Ui, v: &View, acts: &mut Vec<Action>) {
    for (i, d) in v.devices.iter().enumerate() {
        let (r, resp) = ui.allocate_exact_size(vec2(LIST_W, 58.0), Sense::click());
        let sel = i == v.selected;
        let fg = if sel { B } else { W };
        let p = ui.painter();
        if sel {
            p.rect_filled(r, 5, W);
        }
        let mut name = LayoutJob::simple_singleline(d.name.clone(), bold(18.0), fg);
        name.wrap = egui::text::TextWrapping::truncate_at_width(LIST_W - 100.0);
        let g = p.layout_job(name);
        p.galley(r.min + vec2(14.0, 9.0), g, fg);
        let mut x = r.left() + 14.0;
        if d.recording {
            p.circle_filled(pos2(x + 5.0, r.top() + 40.0), 5.0, RED);
            x += 16.0;
        }
        p.text(
            pos2(x, r.top() + 40.0),
            Align2::LEFT_CENTER,
            &d.status,
            sans(13.0),
            fg,
        );
        if !d.recording {
            let b = Rect::from_min_size(
                pos2(r.right() - 70.0, r.center().y - 14.0),
                vec2(56.0, 28.0),
            );
            let mut child = ui.new_child(egui::UiBuilder::new().max_rect(b));
            let (label, act) = if d.live {
                ("Stop", Action::StopDevice(i))
            } else {
                ("Start", Action::Start(i))
            };
            let (bg, fg2) = if sel { (W, B) } else { (B, W) };
            let border = if sel { B } else { Color32::from_gray(200) };
            if child
                .add(
                    egui::Button::new(rich(label, bold(13.0), fg2))
                        .fill(bg)
                        .stroke(Stroke::new(1.0, border))
                        .corner_radius(6.0)
                        .min_size(b.size()),
                )
                .clicked()
            {
                acts.push(act);
            }
        }
        if resp
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .clicked()
        {
            acts.push(Action::Select(i));
        }
        ui.add_space(4.0);
    }
    ui.add_space(8.0);
    ui.horizontal(|ui| {
        ui.add_space(14.0);
        if link(ui, "New device", bold(15.0)) {
            acts.push(Action::NewDevice);
        }
    });
}

fn device_detail(ui: &mut egui::Ui, v: &mut View, w: f32, top: f32, acts: &mut Vec<Action>) {
    let d = &mut v.dev;
    let recording = d.recording.is_some();
    // Name, then the device's buttons on the right.
    if v.renaming {
        let r = field(ui, "name", &mut d.name, w, false, "Device name", bold(30.0));
        if v.focus_name {
            r.request_focus();
        }
        if r.lost_focus() {
            acts.push(Action::Rename(false));
        }
        typing_hint(ui);
    } else {
        ui.horizontal(|ui| {
            let buttons = if recording {
                0.0
            } else {
                118.0 + 80.0 + if d.can_delete { 82.0 } else { 0.0 }
            };
            ui.scope(|ui| {
                ui.set_max_width(w - buttons - 90.0);
                line(ui, rich(&d.name, bold(34.0), W));
            });
            if !d.live && link(ui, "Rename", bold(14.0)) {
                acts.push(Action::Rename(true));
            }
            if !recording {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if record_button(ui, vec2(118.0, 36.0)) {
                        acts.push(Action::Record);
                    }
                    let (s, act) = if d.live {
                        ("Stop", Action::StopDevice(v.selected))
                    } else {
                        ("Start", Action::Start(v.selected))
                    };
                    if btn(ui, s, true, vec2(72.0, 36.0), 15.0) {
                        acts.push(act);
                    }
                    if d.can_delete && btn(ui, "Delete", false, vec2(74.0, 36.0), 15.0) {
                        acts.push(Action::Delete);
                    }
                });
            }
        });
        ui.label(rich(&d.status, sans(14.5), W));
    }
    ui.add_space(6.0);
    // The rest scrolls when the strip would be taller than the screen allows.
    // The strip's header and margins take about 96 pt of `max_h`.
    let used = ui.cursor().top() - top;
    egui::ScrollArea::vertical()
        .max_height((v.max_h - 96.0 - used).max(160.0))
        .auto_shrink([false, true])
        .show(ui, |ui| {
            ui.set_width(w - 12.0);
            let w = w - 12.0;
            for t in &d.warnings {
                white_bar(ui, w, t, 15.5);
            }
            for e in &d.errors {
                wrap(ui, rich(e, bold(14.0), W));
            }
            if let Some(file) = &d.recording {
                ui.horizontal(|ui| {
                    let (r, _) = ui.allocate_exact_size(vec2(12.0, 12.0), Sense::hover());
                    ui.painter().circle_filled(r.center(), 5.0, RED);
                    ui.scope(|ui| {
                        ui.set_max_width(w - 140.0);
                        line(ui, rich(format!("Saving to {file}"), bold(14.5), W));
                    });
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if link(ui, "Show in Finder", bold(14.0)) {
                            acts.push(Action::Reveal(file.clone()));
                        }
                    });
                });
            }
            ui.horizontal(|ui| {
                for (label, on) in [
                    ("Mute sources on speakers", &mut d.mute),
                    ("All system audio", &mut d.system),
                ] {
                    ui.label(rich(label, sans(14.5), W));
                    if d.live {
                        ui.label(rich(if *on { "On" } else { "Off" }, bold(14.5), W));
                    } else {
                        switch(ui, on);
                    }
                    ui.add_space(24.0);
                }
            });
            ui.horizontal(|ui| {
                ui.label(rich("Record shortcut", sans(14.5), W));
                ui.add_space(8.0);
                if d.capturing {
                    btn(ui, "Press a shortcut…", true, vec2(0.0, 28.0), 13.0);
                    shortcut_keys(ui, acts);
                } else {
                    let s = if d.shortcut.is_empty() { "Set…" } else { &d.shortcut };
                    if btn(ui, s, false, vec2(0.0, 28.0), 13.0) {
                        acts.push(Action::Capture);
                    }
                    if !d.shortcut.is_empty() && link(ui, "Clear", sans(14.0)) {
                        acts.push(Action::ClearShortcut);
                    }
                }
            });
            if d.capturing {
                ui.label(rich(
                    "Press keys with Cmd, Ctrl or Option. Esc cancels. Typing goes to recordr until then.",
                    bold(13.0),
                    W,
                ));
            }
            ui.add_space(6.0);
            ui.label(rich("In this device", bold(16.0), W));
            let editable = !d.live;
            for r in &d.mine {
                let remove = editable.then(|| {
                    let act = Action::Remove {
                        key: r.key.clone(),
                        input: r.input,
                    };
                    ("Remove", act)
                });
                source_row(ui, r, remove, acts);
            }
            if d.mine.is_empty() {
                let s = if d.system {
                    "All system audio."
                } else {
                    "No sources yet. Add one below."
                };
                ui.label(rich(s, sans(14.5), W));
            }
            if !editable {
                ui.add_space(6.0);
                let s = if recording {
                    "To change sources, stop recording and then stop the device."
                } else {
                    "To change sources, stop the device."
                };
                ui.label(rich(s, sans(14.5), W));
                return;
            }
            ui.add_space(10.0);
            let q = v.filter.to_lowercase();
            let keep = |r: &&Row| q.is_empty() || r.name.to_lowercase().contains(&q);
            ui.horizontal(|ui| {
                ui.label(rich("Available", bold(16.0), W));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if field(ui, "filter", &mut v.filter, 180.0, false, "Filter sources", sans(14.0))
                        .has_focus()
                    {
                        ui.label(rich("Return or Esc gives the keyboard back", bold(12.0), W));
                    }
                });
            });
            if !d.system {
                for r in d.apps.iter().filter(keep) {
                    let add = Action::Add { key: r.key.clone(), input: false };
                    source_row(ui, r, Some(("Add", add)), acts);
                }
                let bg: Vec<&Row> = d.background.iter().filter(keep).collect();
                if !bg.is_empty() {
                    ui.horizontal(|ui| {
                        ui.label(rich(format!("Background processes ({})", bg.len()), sans(14.5), W));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let s = if v.show_background { "Hide" } else { "Show" };
                            if link(ui, s, bold(14.0)) {
                                acts.push(Action::Background(!v.show_background));
                            }
                        });
                    });
                    if v.show_background {
                        for r in bg {
                            let add = Action::Add { key: r.key.clone(), input: false };
                            source_row(ui, r, Some(("Add", add)), acts);
                        }
                    }
                }
            }
            ui.add_space(10.0);
            ui.label(rich("Input devices", bold(16.0), W));
            for r in d.inputs.iter().filter(keep) {
                let add = Action::Add { key: r.key.clone(), input: true };
                source_row(ui, r, Some(("Add", add)), acts);
            }
        });
}

/// While capturing a record shortcut: the first key pressed with Cmd, Ctrl or Option.
fn shortcut_keys(ui: &mut egui::Ui, acts: &mut Vec<Action>) {
    use egui::Key::*;
    let key = ui.input(|i| {
        i.events.iter().find_map(|e| match e {
            egui::Event::Key {
                key,
                pressed: true,
                modifiers,
                ..
            } => Some((*key, *modifiers)),
            _ => None,
        })
    });
    match key {
        Some((Escape, _)) => acts.push(Action::Shortcut(None)),
        // Modifiers arrive as key presses too; wait for the real key.
        Some((
            ShiftLeft | ShiftRight | ControlLeft | ControlRight | AltLeft | AltRight | SuperLeft
            | SuperRight,
            _,
        )) => {}
        // Require a modifier, so a plain letter isn't stolen from every app.
        Some((key, m)) if m.mac_cmd || m.ctrl || m.alt => {
            acts.push(Action::Shortcut(Some(crate::gui::shortcut_name(key, m))));
        }
        _ => {}
    }
}

fn settings_page(ui: &mut egui::Ui, v: &mut View, inner: f32, acts: &mut Vec<Action>) {
    let col = (inner - 2.0 * GAP) / 2.0;
    let s = &mut v.set;
    let top = ui.cursor().top();
    ui.horizontal_top(|ui| {
        ui.vertical(|ui| {
            ui.set_width(col);
            ui.spacing_mut().item_spacing.y = 8.0;
            section(ui, "General");
            ui.horizontal(|ui| {
                label_w(ui, "Show in", 90.0);
                let labels = ["Dock and menu bar", "Dock only", "Menu bar only"];
                if let Some(i) = choices(ui, s.show_in, &labels) {
                    s.show_in = i;
                }
            });
            ui.horizontal(|ui| {
                label_w(ui, "iPhone microphones", 150.0);
                switch(ui, &mut s.continuity);
                ui.label(rich("Show them as sources (Continuity)", sans(15.5), W));
            });
            ui.add_space(10.0);
            section(ui, "Recordings");
            let r = ui
                .horizontal(|ui| {
                    label_w(ui, "Folder", 90.0);
                    let w = col - 90.0 - 170.0;
                    let r = field(ui, "folder", &mut s.folder, w, false, "~/Music/recordr", sans(15.0));
                    if btn(ui, "Choose…", false, vec2(0.0, 30.0), 14.0) {
                        acts.push(Action::ChooseFolder);
                    }
                    if link(ui, "Show", bold(15.0)) {
                        acts.push(Action::ShowFolder);
                    }
                    r
                })
                .inner;
            if r.has_focus() {
                hint_under(ui, 90.0);
            }
            ui.horizontal(|ui| {
                label_w(ui, "Transcript", 90.0);
                let langs = crate::gui::LANGS;
                let current = langs.iter().position(|(id, _)| *id == s.lang).unwrap_or(0);
                let names: Vec<&str> = langs.iter().map(|(_, n)| *n).collect();
                if let Some(i) = choices(ui, current, &names) {
                    s.lang = langs[i].0.to_string();
                }
            });
            check(ui, &mut s.silence, "Ask to stop after 10 minutes of silence");
            ui.add_space(10.0);
            section(ui, "Permissions");
            for (i, (name, status)) in crate::gui::PERM_NAMES.iter().zip(s.perms).enumerate() {
                ui.horizontal(|ui| {
                    label_w(ui, name, 160.0);
                    let t = match status {
                        Perm::Granted => "✓  Granted",
                        Perm::Denied => "⚠  Missing",
                        Perm::Unknown => "Not asked yet",
                    };
                    let f = if status == Perm::Unknown { sans(15.0) } else { bold(15.5) };
                    ui.label(rich(t, f, W));
                    if status == Perm::Denied {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if link(ui, "Open System Settings", bold(15.0)) {
                                acts.push(Action::OpenPerm(i));
                            }
                        });
                    }
                });
            }
            note(ui, "macOS asks the first time each one is needed. Relaunch recordr after granting a permission.");
            ui.add_space(10.0);
            section(ui, "Command line");
            if s.cli {
                ui.label(rich("✓  Installed in /usr/local/bin/recordr", bold(15.0), W));
            } else if btn(ui, "Install command line tool", false, vec2(0.0, 34.0), 15.0) {
                acts.push(Action::InstallCli);
            }
            note(ui, "Links /usr/local/bin/recordr to this app, so recordr works in a terminal.");
        });
        let x = ui.cursor().left() + GAP - 8.0;
        ui.add_space(2.0 * GAP - ui.spacing().item_spacing.x);
        ui.vertical(|ui| {
            ui.set_width(col);
            ui.spacing_mut().item_spacing.y = 8.0;
            let lw = 124.0;
            let fw = col - lw - 8.0;
            section(ui, "Speakr");
            check(ui, &mut s.speakr, "Offer to upload each recording when it stops");
            field_row(ui, "Server", "server", &mut s.server, lw, fw, "https://speakr.example.com");
            secret_row(ui, "API token", "token", &mut s.token, lw, fw, Action::PasteToken, acts);
            note(ui, "Create it in Speakr, Account Settings, API Tokens. The Recorder preset is enough. It's stored in your Keychain.");
            ui.add_space(10.0);
            section(ui, "Meeting notes (LLM)");
            check(ui, &mut s.notes, "Show key ideas, tasks and a summary while recording");
            field_row(ui, "Your name", "user", &mut s.user, lw, fw, "");
            ui.horizontal(|ui| {
                label_w(ui, "Provider", lw);
                egui::ComboBox::from_id_salt("strip-provider")
                    .width(fw - 16.0)
                    .selected_text(rich(s.provider.name(), sans(15.0), W))
                    .show_ui(ui, |ui| {
                        for p in crate::llm::Provider::ALL {
                            ui.selectable_value(&mut s.provider, p, rich(p.name(), sans(15.0), W));
                        }
                    });
            });
            field_row(ui, "Server", "llm-server", &mut s.llm_server, lw, fw, "https://…/v1");
            field_row(ui, "Model", "model", &mut s.model, lw, fw, "");
            if s.provider.needs_key() {
                secret_row(ui, "API key", "key", &mut s.key, lw, fw, Action::PasteKey, acts);
            }
            let n = if s.provider == crate::llm::Provider::OllamaCloud {
                "Create a key at ollama.com, Settings, Keys. It's stored in your Keychain. The transcript is sent to the provider every 20 seconds while you record."
            } else {
                "Any OpenAI-compatible chat API. The key is stored in your Keychain. The transcript is sent to the provider every 20 seconds while you record."
            };
            note(ui, n);
        });
        let bottom = ui.min_rect().bottom();
        ui.painter().vline(x, top..=bottom, Stroke::new(1.0, Color32::from_gray(0x4A)));
    });
}

/// A labelled field, and while it has the keyboard, the hint under it.
fn field_row(
    ui: &mut egui::Ui,
    label: &str,
    id: &str,
    text: &mut String,
    lw: f32,
    fw: f32,
    hint: &str,
) {
    let r = ui
        .horizontal(|ui| {
            label_w(ui, label, lw);
            field(ui, id, text, fw, false, hint, sans(15.0))
        })
        .inner;
    if r.has_focus() {
        hint_under(ui, lw);
    }
}

fn hint_under(ui: &mut egui::Ui, indent: f32) {
    ui.horizontal(|ui| {
        ui.add_space(indent + 8.0);
        typing_hint(ui);
    });
}

/// A secret: a password field and Paste, which reads the clipboard without taking the keyboard.
#[allow(clippy::too_many_arguments)]
fn secret_row(
    ui: &mut egui::Ui,
    label: &str,
    id: &str,
    text: &mut String,
    lw: f32,
    fw: f32,
    paste: Action,
    acts: &mut Vec<Action>,
) {
    let r = ui
        .horizontal(|ui| {
            label_w(ui, label, lw);
            let r = field(ui, id, text, fw - 84.0, true, "", sans(15.0));
            if btn(ui, "Paste", true, vec2(76.0, 30.0), 14.0) {
                acts.push(paste);
            }
            r
        })
        .inner;
    if r.has_focus() {
        hint_under(ui, lw);
    }
}

/// Hidden: only a red dot by the camera. Hovered: the time and how to come back, never notes.
fn dot(ui: &mut egui::Ui, v: &View, hover: bool, width: f32, acts: &mut Vec<Action>) {
    let rect = egui::Rect::from_min_size(ui.max_rect().min, vec2(width, v.header));
    let resp = ui.interact(rect, egui::Id::unique("strip-dot"), Sense::click());
    let y = rect.center().y;
    let p = ui.painter();
    if !hover {
        p.circle_filled(pos2(rect.right() - 28.0, y), 7.0, RED);
    } else {
        p.circle_filled(pos2(rect.left() + 32.0, y), 7.0, RED);
        let g = p.text(
            pos2(rect.left() + 48.0, y),
            Align2::LEFT_CENTER,
            "Recording",
            bold(14.5),
            W,
        );
        p.text(
            pos2(g.right() + 10.0, y),
            Align2::LEFT_CENTER,
            crate::gui::clock(v.elapsed),
            bold(16.0),
            W,
        );
        let g = p.text(
            pos2(rect.right() - 26.0, y),
            Align2::RIGHT_CENTER,
            "Ctrl+Option+H",
            sans(14.5),
            W,
        );
        let show = p.text(
            pos2(g.left() - 18.0, y),
            Align2::RIGHT_CENTER,
            "Show",
            bold(14.5),
            W,
        );
        p.hline(show.x_range(), show.bottom(), Stroke::new(1.0, W));
    }
    if resp
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .clicked()
    {
        acts.push(Action::Show);
    }
}

/// `RECORDR_FOCUS_TEST=1`: take the keyboard, type a key into the strip from inside the process
/// (no Accessibility permission, the real keyboard untouched), give the keyboard back; print
/// each step, then quit.
pub fn focus_test(ui: &mut egui::Ui) {
    use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
    static FRAME: AtomicU32 = AtomicU32::new(0);
    static GOT: AtomicBool = AtomicBool::new(false);
    let n = FRAME.fetch_add(1, Relaxed);
    ui.ctx().request_repaint();
    let Some(w) = window() else { return };
    let mtm = MainThreadMarker::new().unwrap();
    let app = NSApplication::sharedApplication(mtm);
    let front = || {
        NSWorkspace::sharedWorkspace()
            .frontmostApplication()
            .and_then(|a| a.localizedName())
            .map(|n| n.to_string())
            .unwrap_or_default()
    };
    if ui.input(|i| {
        i.events
            .iter()
            .any(|e| matches!(e, egui::Event::Text(t) if t == "x"))
    }) {
        GOT.store(true, Relaxed);
    }
    match n {
        60 => {
            eprintln!(
                "before: front={} active={} key={}",
                front(),
                app.isActive(),
                w.isKeyWindow()
            );
            take_keyboard(&w);
        }
        90 => {
            eprintln!(
                "taken: front={} active={} key={}",
                front(),
                app.isActive(),
                w.isKeyWindow()
            );
            let ev = NSEvent::keyEventWithType_location_modifierFlags_timestamp_windowNumber_context_characters_charactersIgnoringModifiers_isARepeat_keyCode(
                objc2_app_kit::NSEventType::KeyDown,
                NSPoint::new(10.0, 10.0),
                objc2_app_kit::NSEventModifierFlags::empty(),
                0.0,
                w.windowNumber(),
                None,
                &objc2_foundation::NSString::from_str("x"),
                &objc2_foundation::NSString::from_str("x"),
                false,
                7,
            );
            if let Some(ev) = ev {
                w.sendEvent(&ev);
            }
        }
        120 => {
            eprintln!("typed: egui got the key = {}", GOT.load(Relaxed));
            give_back_keyboard(false);
        }
        150 => {
            eprintln!(
                "given back: front={} active={} key={}",
                front(),
                app.isActive(),
                w.isKeyWindow()
            );
            std::process::exit(0);
        }
        _ => {}
    }
}

// ---- Demo: fake data, for screenshots and trying layouts without a meeting -----------------

/// `RECORDR_DEMO=<state>`: replace the view with fake data in that state.
/// States: idle, not-running, not-connected, long, choose, recording, open, stopping, silence,
/// upload, dot, dot-hover, notes-off, notes-off-open, external, devices, devices-name,
/// devices-recording, settings, settings-key.
pub fn demo(name: &str, v: &mut View) {
    let s = |x: &str| x.to_string();
    v.device = s("Meeting");
    v.sources = vec![s("Zoom"), s("Studio Mic")];
    v.not_connected = vec![];
    v.recording = false;
    v.max_h = 700.0;
    v.shortcut = s("Shift+Cmd+R");
    v.not_running = vec![];
    v.elapsed = Duration::from_secs(32 * 60 + 10);
    v.notes_on = true;
    v.notes_error = None;
    v.lang = "English";
    v.saves_to = s("~/Music/recordr");
    v.notch = Some(185.0);
    v.header = 38.0;
    let ideas = [
        (
            "If it rains, lunch moves inside and the 2 pm slot is dropped",
            true,
        ),
        ("The poster goes out without prices", false),
        (
            "The small printer is shown; the big one is still broken",
            false,
        ),
        ("Welding only with prior sign-up", false),
        ("Workshops last 40 minutes, not an hour", false),
        ("Three slots of 20 people, 60 in total", false),
        ("The open day moves from the 16th to the 23rd", false),
    ];
    v.ideas = ideas
        .iter()
        .map(|(t, new)| Idea {
            text: s(t),
            new: *new,
        })
        .collect();
    let tasks = [
        ("Sam", "Confirm the room for the 23rd", "today", false),
        ("Lee", "Redo the poster without prices", "Monday", false),
        ("Kim", "Get a quote for the repair", "Tuesday", false),
        ("?", "Buy 20 pairs of welding goggles", "", true),
        (
            "Alex",
            "Test the livestream audio",
            "before the 20th",
            false,
        ),
        ("Alex", "Have the sign-up page ready", "Friday", false),
    ];
    v.tasks = tasks
        .iter()
        .map(|(who, what, when, new)| TaskRow {
            who: s(who),
            what: s(what),
            when: s(when),
            mine: *who == "Alex",
            new: *new,
        })
        .collect();
    v.summary = s(
        "The open day moves from the 16th to the 23rd because the room is taken. \
        There will be three slots of 20 people and 40-minute workshops; welding needs prior \
        sign-up. The big printer is still broken, so the small one is shown. Still open: who \
        buys the goggles and whether the whole stream goes out or only the talk.",
    );
    v.done = s(
        "First, the date. The room is taken on the 16th, so we move it to the 23rd. \
        Sam, can you confirm today? Yes, I'll call as soon as we finish. Slots: three of twenty \
        people, sixty in total, and forty-minute workshops, an hour is too long. Welding only \
        with sign-up. And the big printer? Still broken, we show the small one. Kim, get a quote \
        for the repair, for Tuesday if you can. Lee, the poster goes without prices, can you redo \
        it by Monday? Done. And if it rains? Then lunch moves inside and we drop the two o'clock \
        slot, or we won't fit. Alex, can you have the sign-up page ready by Friday? Yes, Friday. \
        And someone has to buy the welding goggles,",
    );
    v.partial = s("about twenty pairs");
    let row = |name: &str, sources: &str, status: &str, not_running: Vec<String>| DeviceRow {
        name: s(name),
        sources: s(sources),
        not_running,
        status: s(status),
        live: false,
        recording: false,
    };
    v.devices = vec![
        row("Meeting", "Zoom, Studio Mic", "Stopped, 2 sources", vec![]),
        row(
            "Podcast",
            "Spotify, Studio Mic",
            "Stopped, 2 sources",
            vec![],
        ),
        row(
            "Stream",
            "Chrome, Discord, Studio Mic",
            "Stopped, 3 sources",
            vec![s("Discord")],
        ),
        row(
            "Everything",
            "All system audio",
            "Stopped, all audio",
            vec![],
        ),
    ];
    v.selected = 0;
    v.live = vec![
        Source {
            name: s("Zoom"),
            icon: None,
            symbol: false,
            levels: Some([0.45, 0.33]),
        },
        Source {
            name: s("Studio Mic"),
            icon: None,
            symbol: true,
            levels: Some([0.12, 0.12]),
        },
    ];
    demo_pages(v);
    v.panel = match name {
        "not-connected" => {
            v.device = s("Customer interviews");
            v.sources = vec![s("Discord"), s("Google Chrome"), s("Studio Mic")];
            v.shortcut = s("Option+Cmd+R");
            v.not_connected = vec![s("Studio Mic")];
            Panel::Idle
        }
        "long" => {
            v.device = s("Customer interviews");
            v.sources = [
                "Discord",
                "Google Chrome",
                "Microsoft Teams",
                "Zoom",
                "Slack",
                "Spotify",
                "Safari",
                "Studio Mic",
            ]
            .map(s)
            .to_vec();
            v.shortcut = s("Option+Cmd+R");
            Panel::Idle
        }
        "devices" => Panel::Page(Page::Devices),
        "devices-name" => {
            v.devices
                .push(row("Loopback Audio 5", "", "Stopped, no sources", vec![]));
            v.selected = 4;
            v.renaming = true;
            v.focus_name = true;
            v.dev.name = s("Client calls");
            v.dev.mine.clear();
            v.dev.warnings.clear();
            v.dev.shortcut.clear();
            Panel::Page(Page::Devices)
        }
        "devices-recording" => {
            v.recording = true;
            v.devices[0].status = s("Recording 32:10");
            (v.devices[0].recording, v.devices[0].live) = (true, true);
            v.selected = 0;
            v.dev.name = s("Meeting");
            v.dev.status = s("Live. Select it as a microphone in any app.");
            v.dev.live = true;
            v.dev.recording = Some(s("~/Music/recordr/2026-12-23-10.00.04-Meeting.mp3"));
            v.dev.warnings.clear();
            v.dev.mine = vec![
                demo_row("Zoom", Some([0.45, 0.33]), None),
                demo_row("Studio Mic", Some([0.3, 0.3]), None),
            ];
            v.dev.mine[1].input = true;
            v.dev.shortcut = s("Option+Cmd+R");
            Panel::Page(Page::Devices)
        }
        "settings" => Panel::Page(Page::Settings),
        "settings-key" => {
            v.set.token = s("not-a-real-token");
            Panel::Page(Page::Settings)
        }
        "not-running" => {
            v.not_running = vec![s("Zoom")];
            Panel::Idle
        }
        "choose" => Panel::Choose,
        "recording" => Panel::Recording { open: false },
        "open" => Panel::Recording { open: true },
        "stopping" => Panel::Stopping {
            left: Duration::from_millis(2400),
        },
        "silence" => {
            v.elapsed = Duration::from_secs(3734);
            Panel::Silence {
                since: Duration::from_secs(52 * 60 + 14),
            }
        }
        "upload" => Panel::Upload {
            label: s("Meeting, 47:31 recorded"),
            step: Upload::Ask {
                file: s("2026-12-23-10.00.04-Meeting.mp3"),
                delete_after: false,
            },
        },
        "dot" => Panel::Dot { hover: false },
        "dot-hover" => Panel::Dot { hover: true },
        "notes-off" | "notes-off-open" => {
            v.notes_on = false;
            Panel::Recording {
                open: name == "notes-off-open",
            }
        }
        "external" => {
            v.notch = None;
            v.header = 40.0;
            Panel::Recording { open: false }
        }
        _ => Panel::Idle,
    };
}

fn demo_row(name: &str, levels: Option<[f32; 2]>, note: Option<&str>) -> Row {
    Row {
        key: name.to_lowercase(),
        input: false,
        name: name.into(),
        icon: None,
        symbol: false,
        levels,
        note: note.map(Into::into),
    }
}

/// Fake Devices (the "Stream" device selected) and Settings.
fn demo_pages(v: &mut View) {
    let s = |x: &str| x.to_string();
    v.selected = 2;
    let mut mic = demo_row("Studio Mic", Some([0.3, 0.3]), None);
    mic.input = true;
    let mut built_in = demo_row("Built-in Microphone", Some([0.06, 0.06]), None);
    built_in.input = true;
    let mut headset = demo_row("Wireless Headset", None, Some("No meter"));
    headset.input = true;
    v.dev = DevicePage {
        name: s("Stream"),
        status: s("Stopped. Start it and it shows up as a microphone in every app."),
        shortcut: s("Option+Cmd+S"),
        warnings: vec![s("Not running: Discord. Open it before you start.")],
        mine: vec![
            demo_row("Google Chrome", Some([0.52, 0.46]), None),
            demo_row("Discord", None, Some("Not running")),
            mic,
        ],
        apps: vec![
            demo_row("Zoom", Some([0.38, 0.33]), None),
            demo_row("Spotify", Some([0.23, 0.19]), None),
            demo_row("Safari", Some([0.0, 0.0]), None),
            demo_row("Slack", Some([0.0, 0.0]), None),
        ],
        background: (1..=9)
            .map(|i| demo_row(&format!("Background process {i}"), None, None))
            .collect(),
        inputs: vec![built_in, headset],
        can_delete: true,
        ..Default::default()
    };
    v.set = SettingsPage {
        folder: s("~/Music/recordr"),
        lang: s("es-ES"),
        silence: true,
        perms: [Perm::Granted, Perm::Granted, Perm::Denied],
        speakr: true,
        server: s("https://speakr.example.com"),
        token: s("not-a-real-token-1234"),
        notes: true,
        user: s("Alex"),
        provider: crate::llm::Provider::OllamaCloud,
        llm_server: s("https://ollama.com/v1"),
        model: s("deepseek-v4-flash"),
        key: s("not-a-real-key-5678"),
        ..Default::default()
    };
}

/// `RECORDR_SHOT=<file.png>` (with `RECORDR_DEMO`): save the strip as a PNG once it has settled,
/// then quit. Uses egui's own frame capture, so it needs no Screen Recording permission.
pub fn maybe_screenshot(ctx: &egui::Context) {
    use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
    static FRAMES: AtomicU32 = AtomicU32::new(0);
    let Some(path) = std::env::var_os("RECORDR_SHOT") else {
        return;
    };
    ctx.request_repaint();
    if FRAMES.fetch_add(1, Relaxed) != 15 {
        return;
    }
    ctx.request_screenshot(move |img| {
        let file = std::fs::File::create(&path).expect("screenshot file");
        let mut enc = png::Encoder::new(file, img.size[0] as u32, img.size[1] as u32);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let bytes: Vec<u8> = img.pixels.iter().flat_map(|p| p.to_array()).collect();
        enc.write_header()
            .and_then(|mut w| w.write_image_data(&bytes))
            .expect("write png");
        std::process::exit(0);
    });
}
