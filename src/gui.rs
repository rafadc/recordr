//! Window UI: a list of virtual devices on the left, the selected one's sources on the right.
// Device configs persist via eframe storage (~/Library/Application Support/recordr);
// devices that were live at quit restart on launch, and the app registers itself as a login item.

use crate::{
    Loopback, RunArgs, input_devices,
    llm::{self, LlmSettings, Notes},
    meter::Meter,
    processes,
    record::{self, Recorder},
    speakr::{self, Upload},
    strip::{self, Strip},
    transcribe::Transcript,
    tray::{self, Tray},
};
use eframe::egui;
use global_hotkey::hotkey::HotKey;
use std::collections::HashMap;
use std::time::{Duration, Instant};

struct Device {
    args: RunArgs,
    rec: Option<Recorder>, // before `live`: fields drop in order, so recording stops first
    done: Vec<(std::path::PathBuf, String)>, // finished recordings + "Name, 12:34 recorded", for `App::logic`
    transcript: Transcript,                  // of the current or last recording
    notes: Notes,                            // LLM topics/tasks + summary of that transcript
    live: Option<Loopback>,
}

impl Device {
    fn start(&mut self) -> Result<(), String> {
        self.live = Some(Loopback::create(&self.args)?);
        Ok(())
    }

    /// Stop recording, or start it (starting the device first if needed).
    fn stop_recording(&mut self) {
        if let Some(r) = self.rec.take() {
            let path = r.path.clone();
            let label = format!("{}, {} recorded", self.args.name, clock(r.elapsed()));
            drop(r); // finalizes the file
            self.done.push((path, label));
        }
    }

    fn toggle_record(&mut self, dir: &str, lang: &str) -> Result<(), String> {
        if self.rec.is_some() {
            self.stop_recording();
            return Ok(());
        }
        if self.live.is_none() {
            self.start()?;
        }
        let dev = self.live.as_ref().map_or(0, |l| l.dev_id);
        self.transcript = Transcript::default();
        self.notes = Notes::default();
        self.rec = Some(Recorder::start(
            dev,
            record::file_path(dir, &self.args.name),
            lang.into(),
            self.transcript.clone(),
        )?);
        Ok(())
    }
}

/// Global shortcuts (Carbon hot keys: no Accessibility permission needed). Presses arrive on
/// the main thread, get queued, and wake `App::logic`, which runs even while the window is hidden.
struct Hotkeys {
    manager: global_hotkey::GlobalHotKeyManager,
    registered: Vec<(String, Option<HotKey>)>, // per device: its shortcut, and the hotkey if it registered
    pressed: std::sync::mpsc::Receiver<u32>,
    hide: Option<HotKey>, // HIDE_SHORTCUT: hide/show the strip
}

/// Hides the strip to a dot, and brings it back. ponytail: fixed; a setting if it clashes.
const HIDE_SHORTCUT: &str = "Ctrl+Alt+KeyH";

impl Hotkeys {
    fn new(ctx: &egui::Context) -> Option<Self> {
        let manager = global_hotkey::GlobalHotKeyManager::new()
            .map_err(|e| eprintln!("shortcuts: {e}"))
            .ok()?;
        let (tx, pressed) = std::sync::mpsc::channel();
        let ctx = ctx.clone();
        global_hotkey::GlobalHotKeyEvent::set_event_handler(Some(
            move |e: global_hotkey::GlobalHotKeyEvent| {
                if e.state == global_hotkey::HotKeyState::Pressed {
                    let _ = tx.send(e.id);
                    ctx.request_repaint();
                }
            },
        ));
        let hide = HIDE_SHORTCUT.parse::<HotKey>().ok().filter(|h| {
            manager
                .register(*h)
                .map_err(|e| eprintln!("shortcut {HIDE_SHORTCUT}: {e}"))
                .is_ok()
        });
        Some(Hotkeys {
            manager,
            registered: vec![],
            pressed,
            hide,
        })
    }

    /// Re-register when any device's shortcut changed. Returns None if nothing changed,
    /// else the outcome: the first error, or None if all registered.
    fn sync(&mut self, devices: &[Device]) -> Option<Option<String>> {
        let wanted: Vec<&str> = devices.iter().map(|d| d.args.shortcut.as_str()).collect();
        if wanted.iter().eq(self.registered.iter().map(|(s, _)| s)) {
            return None;
        }
        for (_, h) in self.registered.drain(..) {
            if let Some(h) = h {
                let _ = self.manager.unregister(h);
            }
        }
        let mut error = None;
        for s in wanted {
            let h = (!s.is_empty()).then(|| {
                let h: HotKey = s.parse().map_err(|e| format!("Shortcut {s}: {e}"))?;
                self.manager
                    .register(h)
                    .map_err(|e| format!("Shortcut {s}: {e}"))?;
                Ok::<_, String>(h)
            });
            let h = match h {
                Some(Ok(h)) => Some(h),
                Some(Err(e)) => {
                    error.get_or_insert(e);
                    None
                }
                None => None,
            };
            self.registered.push((s.to_string(), h));
        }
        Some(error)
    }

    /// Indices of devices whose shortcut was pressed since the last call, and whether the
    /// hide shortcut was.
    fn take_pressed(&self) -> (Vec<usize>, bool) {
        let mut hide = false;
        let devices = self
            .pressed
            .try_iter()
            .filter_map(|id| {
                hide |= self.hide.is_some_and(|h| h.id() == id);
                self.registered
                    .iter()
                    .position(|(_, h)| h.is_some_and(|h| h.id() == id))
            })
            .collect();
        (devices, hide)
    }
}

#[derive(Default)]
struct App {
    devices: Vec<Device>,
    selected: usize,
    apps: Vec<AppEntry>,
    inputs: Vec<AppEntry>, // bundle = device uid
    error: Option<String>,
    login_registered: bool,
    settings_open: bool,
    strip: Strip, // the strip under the camera: live notes while recording, Record when not
    user_name: String, // setting: whose tasks to highlight; defaults to the account's first name
    perms: [Perm; 3], // re-checked on every refresh
    show_continuity: bool, // setting: list iPhone (Continuity) mics as inputs
    dark: bool,   // setting: Dark vs Bright theme
    record_dir: String, // setting: where Record saves WAVs; `~` allowed
    transcript_lang: String, // setting: live transcript locale id; "" = system language
    show_in: ShowIn, // setting: Dock icon, menu bar icon, or both
    tray: Option<Tray>, // the menu bar icon, when shown
    quitting: bool, // Quit from the menu bar: let the close through
    hotkeys: Option<Hotkeys>,
    capturing: Option<usize>, // device whose record shortcut is being typed
    shortcut_error: Option<String>, // from the last shortcut registration
    speakr: SpeakrSettings,
    speakr_token: String, // kept in the Keychain, not in eframe storage
    llm: LlmSettings,
    llm_key: String, // Keychain, like speakr_token
    llm_key_dirty: bool,
    token_dirty: bool,
    to_upload: Vec<(std::path::PathBuf, String)>, // finished recordings waiting for Upload?
    upload: Option<Upload>,
    upload_result: Option<String>, // shown until dismissed
    silence_alert: bool,           // setting: ask to stop after SILENCE_LIMIT of silence
    silence_asked: bool,           // asked once for this silent stretch; reset when sound returns
    silence_prompt: bool,          // the strip asks "Stop recording?"
    // Live level meters keyed by AppEntry::meter; None = failed, retried on the next refresh.
    meters: HashMap<String, Option<Meter>>,
    icons: HashMap<String, Option<egui::TextureHandle>>,
    installed: HashMap<String, Option<(String, egui::TextureHandle)>>, // closed apps: name + icon
    last_refresh: Option<Instant>,
}

struct AppEntry {
    bundle: String,
    name: String,
    playing: bool,
    icon: Option<egui::TextureHandle>,
    symbol: bool,               // monochrome SF Symbol: tint with the text color
    meter: Option<String>,      // key into App::meters; None = not metered
    note: Option<&'static str>, // small grey subtitle under the name
}

/// `m:ss`, or `h:mm:ss` from an hour on.
pub fn clock(d: Duration) -> String {
    let s = d.as_secs();
    match s / 3600 {
        0 => format!("{}:{:02}", s / 60, s % 60),
        h => format!("{h}:{:02}:{:02}", s / 60 % 60, s % 60),
    }
}

#[test]
fn clock_format() {
    assert_eq!(clock(Duration::from_secs(65)), "1:05");
    assert_eq!(clock(Duration::from_secs(3725)), "1:02:05");
}

const SILENCE_LIMIT: Duration = Duration::from_secs(10 * 60);
const KEY: &str = "devices";
const RUNNING: &str = "running";
const LOGIN: &str = "login_item_registered";
const SHOW_CONTINUITY: &str = "show_continuity";
const SILENCE_ALERT: &str = "silence_alert";
const DARK: &str = "dark";
const RECORD_DIR: &str = "record_dir";
const TRANSCRIPT_LANG: &str = "transcript_lang";
const LLM: &str = "llm";
const SHOW_IN: &str = "show_in";
const SPEAKR: &str = "speakr";
const USER_NAME: &str = "user_name";

#[derive(Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct SpeakrSettings {
    enabled: bool,
    server: String,
    delete_after: bool, // delete the local WAV once an upload succeeds
}

#[derive(Clone, Copy, Default, PartialEq, serde::Serialize, serde::Deserialize)]
enum ShowIn {
    #[default]
    Both,
    Dock,
    MenuBar,
}

// Palette shared with the website (docs/index.html).
const GRAPHITE: egui::Color32 = egui::Color32::from_rgb(0x33, 0x33, 0x33);
const CORAL: egui::Color32 = egui::Color32::from_rgb(0xEE, 0x76, 0x72);
const TANGERINE: egui::Color32 = egui::Color32::from_rgb(0xF7, 0xA2, 0x6F);
const CINNABAR: egui::Color32 = egui::Color32::from_rgb(0xE9, 0x54, 0x50);

/// Bright and Dark visuals in the site's palette; `ctx.set_theme` switches between them.
fn install_theme(ctx: &egui::Context) {
    for theme in [egui::Theme::Light, egui::Theme::Dark] {
        let dark = theme == egui::Theme::Dark;
        let mut v = theme.default_visuals();
        let (bg, card, field) = if dark {
            (
                egui::Color32::from_rgb(0x26, 0x26, 0x26),
                GRAPHITE,
                egui::Color32::from_rgb(0x1C, 0x1C, 0x1C),
            )
        } else {
            (
                egui::Color32::from_rgb(0xFC, 0xFA, 0xF8),
                egui::Color32::from_rgb(0xF4, 0xEC, 0xE6),
                egui::Color32::WHITE,
            )
        };
        v.panel_fill = bg;
        v.window_fill = bg;
        v.faint_bg_color = card;
        v.extreme_bg_color = field;
        v.selection.bg_fill = CORAL;
        v.selection.stroke.color = egui::Color32::WHITE;
        v.hyperlink_color = CINNABAR;
        v.widgets.hovered.weak_bg_fill = TANGERINE.gamma_multiply(0.35);
        v.widgets.hovered.bg_stroke.color = CORAL;
        v.widgets.active.weak_bg_fill = TANGERINE;
        ctx.set_visuals_of(theme, v);
    }
}

pub fn run() -> Result<(), String> {
    let mut viewport = egui::ViewportBuilder::default().with_inner_size([1100.0, 560.0]);
    if shot_mode() {
        viewport = viewport.with_decorations(false).with_transparent(true);
    }
    let opts = eframe::NativeOptions {
        viewport,
        // Dev runs: keep state in a file of your own and leave the Keychain alone.
        persistence_path: dev_state(),
        ..Default::default()
    };
    let creator: eframe::AppCreator = Box::new(|cc| {
        let mut app = App::default();
        let saved: Vec<RunArgs> = cc
            .storage
            .and_then(|s| eframe::get_value(s, KEY))
            .unwrap_or_default();
        let running: Vec<bool> = cc
            .storage
            .and_then(|s| eframe::get_value(s, RUNNING))
            .unwrap_or_default();
        app.devices = saved
            .into_iter()
            .zip(running.into_iter().chain(std::iter::repeat(false)))
            .map(|(args, run)| Device {
                // ponytail: a failed restart (e.g. revoked permission) just leaves it stopped.
                live: run.then(|| Loopback::create(&args).ok()).flatten(),
                rec: None,
                done: vec![],
                transcript: Transcript::default(),
                notes: Notes::default(),
                args,
            })
            .collect();
        // Register once only, so turning it off in System Settings sticks.
        app.login_registered = cc
            .storage
            .and_then(|s| eframe::get_value::<bool>(s, LOGIN))
            .filter(|&done| done)
            .unwrap_or_else(|| dev_state().is_none() && register_login_item());
        app.show_continuity = cc
            .storage
            .and_then(|s| eframe::get_value(s, SHOW_CONTINUITY))
            .unwrap_or(false);
        app.silence_alert = cc
            .storage
            .and_then(|s| eframe::get_value(s, SILENCE_ALERT))
            .unwrap_or(true);
        app.dark = cc
            .storage
            .and_then(|s| eframe::get_value(s, DARK))
            .unwrap_or(cc.egui_ctx.system_theme() != Some(egui::Theme::Light));
        app.record_dir = cc
            .storage
            .and_then(|s| eframe::get_value(s, RECORD_DIR))
            .unwrap_or_else(|| "~/Music/recordr".into());
        app.transcript_lang = cc
            .storage
            .and_then(|s| eframe::get_value(s, TRANSCRIPT_LANG))
            .unwrap_or_default();
        app.show_in = cc
            .storage
            .and_then(|s| eframe::get_value(s, SHOW_IN))
            .unwrap_or_default();
        app.user_name = cc
            .storage
            .and_then(|s| eframe::get_value(s, USER_NAME))
            .unwrap_or_else(|| {
                let full = objc2_foundation::NSFullUserName().to_string();
                full.split_whitespace()
                    .next()
                    .unwrap_or_default()
                    .to_string()
            });
        app.strip.show(); // it shows when recordr opens, and goes on a click outside
        strip::install_fonts(&cc.egui_ctx);
        app.apply_show_in(&cc.egui_ctx);
        // Dev runs register no global shortcuts: they would take the installed app's.
        if dev_state().is_none() {
            app.hotkeys = Hotkeys::new(&cc.egui_ctx);
        }
        app.speakr = cc
            .storage
            .and_then(|s| eframe::get_value(s, SPEAKR))
            .unwrap_or_default();
        app.speakr_token = speakr::load_token();
        app.llm_key = speakr::load_secret(llm::KEYCHAIN_SERVICE);
        app.llm = cc
            .storage
            .and_then(|s| eframe::get_value(s, LLM))
            .unwrap_or_default();
        install_theme(&cc.egui_ctx);
        cc.egui_ctx.set_theme(theme(app.dark));
        if app.devices.is_empty() {
            app.add_device();
        }
        app.refresh(&cc.egui_ctx);
        Ok(Box::new(app))
    });
    eframe::run_native("recordr", opts, creator).map_err(|e| e.to_string())
}

impl App {
    fn refresh(&mut self, ctx: &egui::Context) {
        let mut apps: Vec<AppEntry> = vec![];
        for p in processes()
            .into_iter()
            .filter(|p| !p.bundle.is_empty() && !p.bundle.starts_with("dev.recordr"))
        {
            if let Some(a) = apps.iter_mut().find(|a| a.bundle == p.bundle) {
                a.playing |= p.playing;
                continue;
            }
            let (name, icon) = match running_app(p.pid, &p.bundle) {
                Some((app, helper)) => {
                    let name = app.localizedName().map(|n| n.to_string());
                    let name = name.map(|n| if helper { format!("{n} (helper)") } else { n });
                    let icon = self
                        .icons
                        .entry(p.bundle.clone())
                        .or_insert_with(|| {
                            app.icon()
                                .and_then(|i| icon_image(&i, 64))
                                .map(|img| ctx.load_texture(&p.bundle, img, Default::default()))
                        })
                        .clone();
                    (name, icon)
                }
                None => (None, None),
            };
            let name = name.unwrap_or_else(|| p.bundle.clone());
            let name_is_helper = name.ends_with(" (helper)");
            apps.push(AppEntry {
                name,
                meter: icon.is_some().then(|| format!("app:{}", p.bundle)),
                note: name_is_helper.then_some("helper"),
                bundle: p.bundle,
                playing: p.playing,
                icon,
                symbol: false,
            });
        }
        // Stable order (it refreshes every 2 s): third-party before Apple, named before raw ids.
        apps.sort_by_key(|a| {
            (
                a.bundle.starts_with("com.apple."),
                a.name == a.bundle,
                a.name.to_lowercase(),
            )
        });
        self.apps = apps;
        self.inputs = input_devices()
            .into_iter()
            .filter(|(uid, _, t)| {
                !uid.starts_with("recordr.") && (self.show_continuity || !is_continuity(*t))
            })
            .map(|(uid, name, transport)| AppEntry {
                icon: self
                    .icons
                    .entry(uid.clone())
                    .or_insert_with(|| {
                        symbol_image(transport_symbol(transport), 64)
                            .map(|img| ctx.load_texture(&uid, img, Default::default()))
                    })
                    .clone(),
                // Opening these connects/reconfigures the remote end, so never meter them.
                meter: (!is_remote(transport)).then(|| format!("in:{uid}")),
                note: is_remote(transport).then_some("no meter"),
                bundle: uid,
                name,
                playing: false,
                symbol: true,
            })
            .collect();
        // Selected apps that aren't running: look up their name and icon on disk, once.
        for b in self.devices.iter().flat_map(|d| &d.args.apps) {
            if !self.apps.iter().any(|a| a.bundle == *b) && !self.installed.contains_key(b) {
                let found = installed_app(b)
                    .map(|(name, img)| (name, ctx.load_texture(b, img, Default::default())));
                self.installed.insert(b.clone(), found);
            }
        }
        self.perms = PERMS.map(|(_, service, _)| tcc_status(service));
        self.last_refresh = Some(Instant::now());
        // Drop meters for things that vanished, and failed ones so they get retried.
        let wanted: Vec<&String> = self
            .apps
            .iter()
            .chain(&self.inputs)
            .filter_map(|a| a.meter.as_ref())
            .collect();
        self.meters
            .retain(|k, m| m.is_some() && wanted.contains(&k));
    }

    /// Meters run while the window is visible, focused or not. They keep taps and mics open
    /// (macOS shows its recording indicators), so stop them when minimized or fully hidden.
    fn update_meters(&mut self, ctx: &egui::Context) {
        let hidden = ctx.input(|i| {
            let v = i.viewport();
            v.minimized.unwrap_or(false) || v.occluded.unwrap_or(false)
        });
        if hidden && !(self.strip.shown && self.strip.choosing) {
            self.meters.clear();
            return;
        }
        if self
            .last_refresh
            .is_none_or(|t| t.elapsed() > Duration::from_secs(2))
        {
            self.refresh(ctx); // pick up apps that started or stopped playing
        }
        for a in self.apps.iter().chain(&self.inputs) {
            let Some(key) = &a.meter else { continue };
            self.meters.entry(key.clone()).or_insert_with(|| {
                let m = if a.symbol {
                    Meter::device(&a.bundle)
                } else {
                    Meter::app(&a.bundle)
                };
                m.map_err(|e| eprintln!("meter {key}: {e}")).ok()
            });
        }
        ctx.request_repaint_after(Duration::from_millis(33));
    }

    fn apply_show_in(&mut self, ctx: &egui::Context) {
        tray::set_dock(self.show_in != ShowIn::MenuBar);
        if self.show_in == ShowIn::Dock {
            self.tray = None;
        } else if self.tray.is_none() {
            self.tray = Some(Tray::new(ctx));
        }
    }

    /// Quit from the menu bar, and closing the window: with a menu bar icon it only hides the app.
    fn handle_window(&mut self, ctx: &egui::Context) {
        use egui::ViewportCommand as Cmd;
        if tray::take_quit() {
            self.quitting = true;
            ctx.send_viewport_cmd(Cmd::Close);
        }
        if ctx.input(|i| i.viewport().close_requested()) && self.tray.is_some() && !self.quitting {
            ctx.send_viewport_cmd(Cmd::CancelClose);
            tray::hide();
        }
        let recording = self.devices.iter().any(|d| d.rec.is_some());
        if let Some(t) = &mut self.tray {
            t.set_recording(recording);
        }
    }

    /// Move finished recordings into the upload queue (or drop them if Speakr is off),
    /// and poll the running upload. Runs in `logic`, so it works while hidden.
    fn collect_recordings(&mut self, ctx: &egui::Context) {
        let mut new = false;
        for d in &mut self.devices {
            new |= !d.done.is_empty();
            if self.speakr.enabled {
                self.to_upload.append(&mut d.done);
            } else {
                d.done.clear();
            }
        }
        if new && self.speakr.enabled {
            self.strip.show(); // it asks Upload?
        }
        let Some(up) = &mut self.upload else { return };
        let Some(result) = up.poll() else {
            ctx.request_repaint_after(Duration::from_millis(200));
            return;
        };
        let path = self.upload.take().map(|u| u.path).unwrap_or_default();
        let name = file_name(&path);
        self.upload_result = Some(match result {
            Ok(()) if self.speakr.delete_after => match std::fs::remove_file(&path) {
                Ok(()) => format!("Uploaded {name} to Speakr and deleted the local file."),
                Err(e) => format!("Uploaded {name} to Speakr, but couldn't delete it: {e}"),
            },
            Ok(()) => format!("Uploaded {name} to Speakr."),
            Err(e) => format!("Couldn't upload {name}: {e}\nThe local file was kept."),
        });
    }

    /// Every recording silent for SILENCE_LIMIT: notify, show the window, and ask to stop.
    /// Runs in `logic`, so it works while hidden.
    fn check_silence(&mut self, ctx: &egui::Context) {
        let recs: Vec<&Recorder> = self.devices.iter().filter_map(|d| d.rec.as_ref()).collect();
        if !self.silence_alert
            || recs.is_empty()
            || recs.iter().any(|r| r.silent_for() < SILENCE_LIMIT)
        {
            self.silence_asked = false;
            self.silence_prompt = false;
        } else if !self.silence_asked {
            self.silence_asked = true;
            self.silence_prompt = true;
            // ponytail: osascript banner (shown as Script Editor); UNUserNotificationCenter if it needs our name or buttons.
            let _ = std::process::Command::new("osascript")
                .args(["-e", "display notification \"There has been no sound for the last 10 minutes. Open recordr to stop the recording.\" with title \"recordr: still recording\""])
                .spawn();
            if !self.strip.hidden {
                self.strip.show(); // hidden, it stays hidden: the notification is enough
            }
        }
        if self.silence_alert && !recs.is_empty() {
            ctx.request_repaint_after(Duration::from_secs(10)); // keep checking while hidden
        }
    }

    /// Refresh each device's LLM notes from its transcript. Runs in `logic`, so notes keep
    /// up while the window is hidden.
    fn update_notes(&mut self, ctx: &egui::Context) {
        if !self.llm.enabled {
            return;
        }
        let mut more = false;
        for d in &mut self.devices {
            let text = d.transcript.lock().unwrap().done().to_string();
            more |= d.notes.tick(&self.llm, &self.llm_key, &text) || d.rec.is_some();
        }
        if more {
            ctx.request_repaint_after(Duration::from_secs(1));
        }
    }

    /// Keep the strip's window in step, from `logic` (it runs while the main window is hidden).
    fn tick_strip(&mut self, ctx: &egui::Context) {
        let recording = self.devices.iter().any(|d| d.rec.is_some());
        if !recording {
            self.strip.hidden = false;
            self.strip.stop.cancel();
        }
        if recording && !self.strip.shown {
            self.strip.show(); // recording always shows it, as the strip or the dot
        }
        let asking = self.upload.is_some()
            || self.upload_result.is_some()
            || (self.speakr.enabled && !self.to_upload.is_empty());
        self.strip.tick(!recording && !asking);
        if self.strip.shown {
            // Poll hover and clicks outside (an inactive app gets no mouse-moved events), and tick
            // the clock and the Stop countdown.
            let every = if self.strip.stop.running() || !recording {
                50
            } else {
                100
            };
            ctx.request_repaint_after(Duration::from_millis(every));
        }
    }

    /// Stop the recordings writing these files (whichever device they're on now).
    fn stop_files(&mut self, files: &[std::path::PathBuf]) {
        for d in &mut self.devices {
            if d.rec.as_ref().is_some_and(|r| files.contains(&r.path)) {
                d.stop_recording();
            }
        }
    }

    /// The device the strip is about: the one recording, else the selected one.
    fn strip_device(&self) -> usize {
        self.devices
            .iter()
            .position(|d| d.rec.is_some())
            .unwrap_or(self.selected)
    }

    /// Selected apps that aren't running (Loopback::create skips them).
    fn not_running(&self, args: &RunArgs) -> Vec<String> {
        if args.system {
            return vec![];
        }
        args.apps
            .iter()
            .filter(|b| !self.apps.iter().any(|a| a.bundle == **b))
            .map(|b| match self.installed.get(b) {
                Some(Some((name, _))) => name.clone(),
                _ => b.rsplit('.').next().unwrap_or(b).to_string(),
            })
            .collect()
    }

    /// "Zoom, Shure MV7": a device's apps and inputs by name.
    fn sources(&self, args: &RunArgs) -> String {
        let apps = args.apps.iter().map(|b| {
            let running = self
                .apps
                .iter()
                .find(|a| a.bundle == *b)
                .map(|a| a.name.clone());
            let installed = || match self.installed.get(b) {
                Some(Some((name, _))) => name.clone(),
                _ => b.rsplit('.').next().unwrap_or(b).to_string(),
            };
            running.unwrap_or_else(installed)
        });
        let inputs = args.devices.iter().map(|u| {
            self.inputs
                .iter()
                .find(|i| i.bundle == *u)
                .map_or_else(|| u.clone(), |i| i.name.clone())
        });
        let all: Vec<String> = if args.system {
            std::iter::once("All system audio".to_string())
                .chain(inputs)
                .collect()
        } else {
            apps.chain(inputs).collect()
        };
        if all.is_empty() {
            "No sources yet".into()
        } else {
            all.join(", ")
        }
    }

    /// Everything the strip shows, from the app's state.
    fn strip_view(&self) -> strip::View {
        use strip::{Panel, Upload as Up};
        let i = self.strip_device();
        let d = &self.devices[i];
        let recording = d.rec.as_ref();
        let elapsed = recording.map_or(Duration::ZERO, |r| r.elapsed());
        let st = &self.strip;
        let panel = if st.hidden && recording.is_some() {
            Panel::Dot { hover: st.hover }
        } else if let Some(left) = st.stop.left(Instant::now()) {
            Panel::Stopping { left }
        } else if self.silence_prompt
            && let Some(r) = recording
        {
            Panel::Silence {
                since: r.elapsed().saturating_sub(r.silent_for()),
            }
        } else if recording.is_some() {
            Panel::Recording { open: st.hover }
        } else if let Some(up) = &self.upload {
            Panel::Upload {
                label: "Speakr".into(),
                step: Up::Busy {
                    file: file_name(&up.path),
                },
            }
        } else if let Some(msg) = &self.upload_result {
            Panel::Upload {
                label: "Speakr".into(),
                step: Up::Done { msg: msg.clone() },
            }
        } else if let Some((path, label)) = self.to_upload.first() {
            Panel::Upload {
                label: label.clone(),
                step: Up::Ask {
                    file: file_name(path),
                    delete_after: self.speakr.delete_after,
                },
            }
        } else if st.choosing {
            Panel::Choose
        } else {
            Panel::Idle
        };
        let (text, partial) = {
            let t = d.transcript.lock().unwrap();
            let all = t.show();
            let done = t.done().trim().to_string();
            let partial = all.get(done.len()..).unwrap_or("").trim().to_string();
            (if done.is_empty() { all } else { done }, partial)
        };
        let points = llm::Points::parse(&d.notes.points.text).unwrap_or_default();
        let prev = llm::Points::parse(&d.notes.points.prev).unwrap_or_default();
        let ideas: Vec<&str> = points.key_ideas.iter().map(String::as_str).collect();
        let new_ideas = llm::fresh(prev.key_ideas.iter().map(String::as_str), &ideas);
        let whats: Vec<&str> = points.tasks.iter().map(|t| t.what.as_str()).collect();
        let new_tasks = llm::fresh(prev.tasks.iter().map(|t| t.what.as_str()), &whats);
        let spot = st.spot;
        let live = self
            .apps
            .iter()
            .filter(|a| d.args.apps.contains(&a.bundle))
            .chain(
                self.inputs
                    .iter()
                    .filter(|a| d.args.devices.contains(&a.bundle)),
            )
            .map(|a| strip::Source {
                name: a.name.clone(),
                icon: a.icon.as_ref().map(|t| t.id()),
                symbol: a.symbol,
                levels: a
                    .meter
                    .as_ref()
                    .and_then(|k| self.meters.get(k)?.as_ref())
                    .map(Meter::levels),
            })
            .collect();
        strip::View {
            panel,
            notch: spot.and_then(|s| s.notch),
            header: spot.map_or(40.0, |s| s.top as f32),
            device: d.args.name.clone(),
            sources: self.sources(&d.args),
            shortcut: d.args.shortcut.clone(),
            not_running: self.not_running(&d.args),
            elapsed,
            notes_on: self.llm.enabled,
            notes_error: d.notes.points.error.clone(),
            ideas: ideas
                .iter()
                .zip(new_ideas)
                .rev()
                .map(|(t, new)| strip::Idea {
                    text: t.to_string(),
                    new,
                })
                .collect(),
            tasks: points
                .tasks
                .iter()
                .zip(new_tasks)
                .map(|(t, new)| strip::TaskRow {
                    mine: llm::is_mine(&t.who, &self.user_name),
                    who: t.who.clone(),
                    what: t.what.clone(),
                    when: t.when.clone(),
                    new,
                })
                .collect(),
            summary: d.notes.summary.text.clone(),
            done: text,
            partial,
            lang: lang_name(&self.transcript_lang),
            devices: self
                .devices
                .iter()
                .map(|d| strip::DeviceRow {
                    name: d.args.name.clone(),
                    sources: self.sources(&d.args),
                    not_running: self.not_running(&d.args),
                })
                .collect(),
            selected: i,
            live,
            saves_to: self.record_dir.clone(),
        }
    }

    /// Draw the strip (an always-on-top egui viewport) and act on its clicks.
    fn strip_ui(&mut self, ui: &mut egui::Ui) {
        let ctx = &ui.ctx().clone();
        let mut view = self.strip_view();
        let demo = std::env::var("RECORDR_DEMO").ok();
        if let Some(name) = &demo {
            strip::demo(name, &mut view);
        }
        if shot_mode() {
            // eframe can't screenshot an immediate viewport: draw the strip in the main window.
            let mut size = egui::Vec2::ZERO;
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ui, |ui| size = strip::show(ui, &view).1);
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(size));
            strip::maybe_screenshot(ctx);
            return;
        }
        let mut out = (vec![], egui::Vec2::ZERO);
        ctx.show_viewport_immediate(
            egui::ViewportId::from_hash_of("strip"),
            egui::ViewportBuilder::default()
                .with_title(strip::TITLE)
                .with_decorations(false)
                .with_transparent(true)
                .with_active(false)
                .with_inner_size([800.0, 180.0]),
            |ui, _| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show(ui, |ui| out = strip::show(ui, &view));
                if std::env::var_os("RECORDR_FOCUS_TEST").is_some() {
                    strip::focus_test(ui);
                }
            },
        );
        let (acts, size) = out;
        self.strip.size = (size.x as f64, size.y as f64);
        if demo.is_some() {
            return; // fake data: clicks do nothing
        }
        for a in acts {
            self.strip_action(a);
        }
    }

    fn strip_action(&mut self, a: strip::Action) {
        use strip::Action as A;
        let i = self.strip_device();
        match a {
            A::Record => {
                self.strip.choosing = false;
                if let Err(e) =
                    self.devices[i].toggle_record(&self.record_dir, &self.transcript_lang)
                {
                    self.error = Some(e);
                    tray::show(); // the error is on the device page
                    self.settings_open = false;
                } else {
                    self.strip.show();
                }
            }
            A::Stop => {
                if let Some(r) = &self.devices[i].rec {
                    self.strip.stop.start(Instant::now(), &r.path);
                }
            }
            A::StopNow => {
                if self.strip.stop.running() {
                    let files = self.strip.stop.cancel();
                    self.stop_files(&files);
                } else {
                    // The silence prompt: every recording has been silent, so stop them all.
                    self.devices.iter_mut().for_each(Device::stop_recording);
                }
                self.silence_prompt = false;
            }
            A::Keep => {
                self.strip.stop.cancel();
                self.silence_prompt = false;
            }
            A::Hide => self.strip.hidden = true,
            A::Show => self.strip.hidden = false,
            A::Close => (self.strip.shown, self.strip.choosing) = (false, false),
            A::Devices => {
                self.selected = i;
                self.settings_open = false;
                tray::show();
            }
            A::Settings => {
                self.settings_open = true;
                tray::show();
            }
            A::Choose(on) => self.strip.choosing = on,
            A::Select(k) => self.selected = k,
            A::NewDevice => {
                self.add_device();
                self.settings_open = false;
                self.strip.choosing = false;
                tray::show();
            }
            A::DeleteAfter(on) => self.speakr.delete_after = on,
            A::Upload | A::SkipUpload => {
                let Some((path, _)) =
                    (!self.to_upload.is_empty()).then(|| self.to_upload.remove(0))
                else {
                    return;
                };
                if a == A::SkipUpload {
                    return;
                }
                let started = if self.speakr.server.trim().is_empty()
                    || self.speakr_token.trim().is_empty()
                {
                    Err("Set the Speakr server and API token in Settings first. The local file was kept.".into())
                } else {
                    Upload::start(&self.speakr.server, &self.speakr_token, &path)
                };
                match started {
                    Ok(u) => self.upload = Some(u),
                    Err(e) => self.upload_result = Some(e),
                }
            }
            A::CancelUpload => {
                if let Some(up) = self.upload.take() {
                    let name = file_name(&up.path);
                    up.cancel();
                    self.upload_result = Some(format!(
                        "Upload of {name} cancelled. The local file was kept."
                    ));
                }
            }
            A::Dismiss => self.upload_result = None,
        }
    }

    fn add_device(&mut self) {
        let name = format!("Loopback Audio {}", self.devices.len() + 1);
        self.devices.push(Device {
            args: RunArgs {
                name,
                ..Default::default()
            },
            live: None,
            rec: None,
            done: vec![],
            transcript: Transcript::default(),
            notes: Notes::default(),
        });
        self.selected = self.devices.len() - 1;
    }
}

impl eframe::App for App {
    /// Transparent, so the strip's rounded corners are (the main window's panels cover it).
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0; 4]
    }

    /// Runs every frame, and also while the window is hidden (unlike `ui`).
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if let Some(h) = &mut self.hotkeys {
            if let Some(result) = h.sync(&self.devices) {
                self.shortcut_error = result;
            }
            let (pressed, hide) = h.take_pressed();
            for i in pressed {
                let Some(d) = self.devices.get_mut(i) else {
                    continue;
                };
                if d.rec.is_some() {
                    // Stopping waits STOP_GRACE, like the strip's Stop.
                    if let Some(r) = &d.rec {
                        self.strip.stop.start(Instant::now(), &r.path);
                    }
                    self.strip.hidden = false;
                } else {
                    match d.toggle_record(&self.record_dir, &self.transcript_lang) {
                        Ok(()) => self.strip.show(),
                        Err(e) => self.error = Some(e),
                    }
                }
            }
            if hide {
                if self.devices.iter().any(|d| d.rec.is_some()) {
                    self.strip.hidden = !self.strip.hidden;
                } else if self.strip.shown {
                    self.strip.shown = false;
                } else {
                    self.strip.show();
                }
            }
        }
        let now = Instant::now();
        let due = self.strip.stop.due(now);
        self.stop_files(&due);
        self.collect_recordings(ctx);
        self.check_silence(ctx);
        self.update_notes(ctx);
        self.handle_window(ctx);
        self.tick_strip(ctx);
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        let args: Vec<&RunArgs> = self.devices.iter().map(|d| &d.args).collect();
        eframe::set_value(storage, KEY, &args);
        let running: Vec<bool> = self.devices.iter().map(|d| d.live.is_some()).collect();
        eframe::set_value(storage, RUNNING, &running);
        eframe::set_value(storage, LOGIN, &self.login_registered);
        eframe::set_value(storage, SHOW_CONTINUITY, &self.show_continuity);
        eframe::set_value(storage, SILENCE_ALERT, &self.silence_alert);
        eframe::set_value(storage, DARK, &self.dark);
        eframe::set_value(storage, RECORD_DIR, &self.record_dir);
        eframe::set_value(storage, TRANSCRIPT_LANG, &self.transcript_lang);
        eframe::set_value(storage, SPEAKR, &self.speakr);
        eframe::set_value(storage, LLM, &self.llm);
        if std::mem::take(&mut self.llm_key_dirty) {
            speakr::save_secret(llm::KEYCHAIN_SERVICE, &self.llm_key);
        }
        if std::mem::take(&mut self.token_dirty) {
            speakr::save_token(&self.speakr_token);
        }
        eframe::set_value(storage, SHOW_IN, &self.show_in);
        eframe::set_value(storage, USER_NAME, &self.user_name);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.strip_ui(ui);
        if shot_mode() {
            return;
        }
        self.update_meters(&ui.ctx().clone());
        egui::Panel::left("devices")
            .resizable(false)
            .exact_size(180.0)
            .show(ui, |ui| {
                if ui
                    .selectable_label(false, "◉ Live room")
                    .on_hover_text("Opens the strip under the camera.")
                    .clicked()
                {
                    self.strip.show();
                    self.strip.hidden = false;
                }
                ui.separator();
                ui.heading("Devices");
                for (i, d) in self.devices.iter().enumerate() {
                    let dot = if d.live.is_some() { "● " } else { "○ " };
                    let current = i == self.selected && !self.settings_open;
                    if ui
                        .selectable_label(current, format!("{dot}{}", d.args.name))
                        .clicked()
                    {
                        self.selected = i;
                        self.settings_open = false;
                    }
                }
                ui.separator();
                if ui.button("+ New device").clicked() {
                    self.add_device();
                    self.settings_open = false;
                }
                let missing = self.perms.contains(&Perm::Denied);
                ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                    ui.add_space(4.0);
                    let label = if missing {
                        "⚠ Settings"
                    } else {
                        "⚙ Settings"
                    };
                    if ui.selectable_label(self.settings_open, label).clicked() {
                        self.settings_open = true;
                    }
                });
            });

        if self.settings_open {
            egui::CentralPanel::default().show(ui, |ui| {
                ui.heading("Settings");
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.label("Appearance");
                    let a = ui.selectable_value(&mut self.dark, false, "☀ Bright");
                    let b = ui.selectable_value(&mut self.dark, true, "☾ Dark");
                    if a.changed() || b.changed() {
                        ui.ctx().set_theme(theme(self.dark));
                    }
                });
                ui.horizontal(|ui| {
                    ui.label("Show in");
                    let before = self.show_in;
                    ui.selectable_value(&mut self.show_in, ShowIn::Both, "Dock and menu bar");
                    ui.selectable_value(&mut self.show_in, ShowIn::Dock, "Dock only");
                    ui.selectable_value(&mut self.show_in, ShowIn::MenuBar, "Menu bar only");
                    if self.show_in != before {
                        self.apply_show_in(&ui.ctx().clone());
                    }
                });
                ui.add_space(16.0);
                ui.strong("Recordings");
                ui.horizontal(|ui| {
                    ui.label("Folder");
                    ui.text_edit_singleline(&mut self.record_dir);
                    if ui.link("Show in Finder").clicked() {
                        let dir = record::file_path(&self.record_dir, "x");
                        let dir = dir.parent().unwrap_or(&dir);
                        let _ = std::fs::create_dir_all(dir);
                        let _ = std::process::Command::new("open").arg(dir).spawn();
                    }
                });
                ui.checkbox(
                    &mut self.silence_alert,
                    "Ask to stop after 10 minutes of silence",
                )
                .on_hover_text("Low background noise (below about -40 dB) counts as silence.");
                ui.horizontal(|ui| {
                    ui.label("Transcript language");
                    lang_picker(ui, &mut self.transcript_lang);
                })
                .response
                .on_hover_text("Used from the next recording. The first time, macOS downloads the language's speech model.");
                ui.add_space(16.0);
                ui.strong("Speakr");
                ui.checkbox(
                    &mut self.speakr.enabled,
                    "Offer to upload each recording to Speakr when it stops",
                );
                ui.add_enabled_ui(self.speakr.enabled, |ui| {
                    egui::Grid::new("speakr").num_columns(2).show(ui, |ui| {
                        ui.label("Server");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.speakr.server)
                                .hint_text("https://speakr.example.com"),
                        );
                        ui.end_row();
                        ui.label("API token");
                        let r = ui
                            .add(egui::TextEdit::singleline(&mut self.speakr_token).password(true));
                        self.token_dirty |= r.changed();
                        if r.lost_focus() && std::mem::take(&mut self.token_dirty) {
                            speakr::save_token(&self.speakr_token);
                        }
                        ui.end_row();
                    });
                    ui.weak(
                        "Create a token in Speakr → Account Settings → API Tokens \
                         (the Recorder preset is enough). It's stored in your Keychain.",
                    );
                });
                ui.add_space(16.0);
                ui.strong("Meeting notes (LLM)");
                ui.checkbox(
                    &mut self.llm.enabled,
                    "Show topics, tasks and a summary while recording",
                );
                ui.add_enabled_ui(self.llm.enabled, |ui| {
                    egui::Grid::new("llm").num_columns(2).show(ui, |ui| {
                        ui.label("Your name");
                        ui.text_edit_singleline(&mut self.user_name)
                            .on_hover_text("Tasks given to this name are highlighted in the strip.");
                        ui.end_row();
                        ui.label("Provider");
                        let before = self.llm.provider;
                        egui::ComboBox::from_id_salt("provider")
                            .selected_text(self.llm.provider.name())
                            .show_ui(ui, |ui| {
                                for p in llm::Provider::ALL {
                                    ui.selectable_value(&mut self.llm.provider, p, p.name());
                                }
                            });
                        if self.llm.provider != before {
                            let (server, model) = self.llm.provider.defaults();
                            (self.llm.server, self.llm.model) = (server.into(), model.into());
                        }
                        ui.end_row();
                        ui.label("Server");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.llm.server)
                                .hint_text("https://…/v1"),
                        );
                        ui.end_row();
                        ui.label("Model");
                        ui.text_edit_singleline(&mut self.llm.model);
                        ui.end_row();
                        if self.llm.provider.needs_key() {
                            ui.label("API key");
                            let r =
                                ui.add(egui::TextEdit::singleline(&mut self.llm_key).password(true));
                            self.llm_key_dirty |= r.changed();
                            if r.lost_focus() && std::mem::take(&mut self.llm_key_dirty) {
                                speakr::save_secret(llm::KEYCHAIN_SERVICE, &self.llm_key);
                            }
                            ui.end_row();
                        }
                    });
                    ui.weak(if self.llm.provider == llm::Provider::OllamaCloud {
                        "Create a key at ollama.com → Settings → Keys. It's stored in your Keychain. \
                         The transcript is sent to the provider every 20 seconds while you record."
                    } else {
                        "Any OpenAI-compatible chat API. The key is stored in your Keychain. \
                         The transcript is sent to the provider every 20 seconds while you record."
                    });
                });
                ui.add_space(16.0);
                ui.strong("Command line");
                ui.horizontal(|ui| {
                    if cli_installed() {
                        ui.colored_label(TANGERINE, format!("✔ {CLI_LINK}"));
                    } else if ui.button("Install command line tool").clicked() {
                        install_cli();
                    }
                })
                .response
                .on_hover_text(format!(
                    "Links {CLI_LINK} to this app, so `recordr` works in a terminal."
                ));
                ui.add_space(16.0);
                ui.strong("Permissions");
                for ((name, _, pane), status) in PERMS.iter().zip(self.perms) {
                    ui.horizontal(|ui| {
                        ui.label(*name);
                        match status {
                            Perm::Granted => ui.colored_label(TANGERINE, "✔ Granted"),
                            Perm::Unknown => {
                                ui.weak("Not asked yet: macOS asks when it's first needed")
                            }
                            Perm::Denied => {
                                ui.colored_label(CINNABAR, "✖ Missing");
                                if ui.link("Open System Settings").clicked() {
                                    open_settings(pane);
                                }
                                ui.weak("then relaunch recordr")
                            }
                        };
                    });
                }
                ui.add_space(16.0);
                let changed = ui
                    .checkbox(&mut self.show_continuity, "Show Continuity sources")
                    .on_hover_text("List iPhone microphones (Continuity) as inputs.")
                    .changed();
                if changed {
                    self.refresh(&ui.ctx().clone());
                }
            });
            return;
        }

        egui::CentralPanel::default().show(ui, |ui| {
            let (mut delete, mut refresh) = (false, false);
            let many = self.devices.len() > 1;
            let sel = self.selected;
            let (apps, inputs, error, meters, installed, record_dir, capturing, shortcut_error) = (
                &self.apps,
                &self.inputs,
                &mut self.error,
                &self.meters,
                &self.installed,
                &self.record_dir,
                &mut self.capturing,
                &self.shortcut_error,
            );
            let transcript_lang = &self.transcript_lang;
            let Some(d) = self.devices.get_mut(self.selected) else {
                return;
            };
            let live = d.live.is_some();

            if self.perms.contains(&Perm::Denied) {
                ui.horizontal(|ui| {
                    ui.colored_label(
                        CINNABAR,
                        "⚠ recordr is missing permissions, so devices may be silent.",
                    );
                    if ui.link("Fix in Settings").clicked() {
                        self.settings_open = true;
                    }
                });
                ui.separator();
            }

            ui.horizontal(|ui| {
                ui.add_enabled(
                    !live,
                    egui::TextEdit::singleline(&mut d.args.name).desired_width(220.0),
                );
                let label = if live { "■ Stop" } else { "▶ Start" };
                let fill = if live { CINNABAR } else { CORAL };
                let button =
                    egui::Button::new(egui::RichText::new(label).color(egui::Color32::WHITE))
                        .fill(fill);
                if ui.add(button).clicked() {
                    *error = None;
                    if live {
                        d.stop_recording();
                        d.live = None; // Drop removes the device
                    } else if let Err(e) = d.start() {
                        *error = Some(e);
                    }
                }
                record_button(ui, d, record_dir, transcript_lang, error);
                // Closed apps are skipped by Loopback::create; say so.
                let closed: Vec<String> = d
                    .args
                    .apps
                    .iter()
                    .filter(|b| !d.args.system && !apps.iter().any(|a| a.bundle == **b))
                    .map(|b| match installed.get(b) {
                        Some(Some((name, _))) => name.clone(),
                        _ => b.clone(),
                    })
                    .collect();
                if !closed.is_empty() {
                    ui.colored_label(TANGERINE, format!("⚠ Not running: {}", closed.join(", ")))
                        .on_hover_text(
                            "These apps won't be captured until they're open and play sound.",
                        );
                }
                if !live && many && ui.button("Delete").clicked() {
                    delete = true;
                }
            });
            ui.horizontal(|ui| {
                ui.label("Record shortcut");
                if *capturing == Some(sel) {
                    ui.colored_label(CORAL, "Press a shortcut… (Esc cancels)");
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
                    use egui::Key::*;
                    match key {
                        Some((Escape, _)) => *capturing = None,
                        // Modifiers arrive as key presses too; wait for the real key.
                        Some((
                            ShiftLeft | ShiftRight | ControlLeft | ControlRight | AltLeft
                            | AltRight | SuperLeft | SuperRight,
                            _,
                        )) => {}
                        // Require a modifier, so a plain letter isn't stolen from every app.
                        Some((key, m)) if m.mac_cmd || m.ctrl || m.alt => {
                            d.args.shortcut = shortcut_name(key, m);
                            *capturing = None;
                        }
                        _ => {}
                    }
                } else {
                    let text = if d.args.shortcut.is_empty() {
                        "Set…"
                    } else {
                        &d.args.shortcut
                    };
                    if ui
                        .button(text)
                        .on_hover_text("Toggles recording from any app.")
                        .clicked()
                    {
                        *capturing = Some(sel);
                    }
                    if !d.args.shortcut.is_empty() && ui.small_button("Clear").clicked() {
                        d.args.shortcut.clear();
                    }
                }
            });
            for e in [&*error, shortcut_error].into_iter().flatten() {
                ui.colored_label(ui.visuals().error_fg_color, e);
            }
            if live {
                ui.label("Live — select it as an input in any app. Stop to edit.");
            }
            if let Some(r) = &d.rec {
                ui.horizontal(|ui| {
                    ui.colored_label(CINNABAR, format!("● Recording to {}", r.path.display()));
                    if ui.link("Show in Finder").clicked() {
                        let _ = std::process::Command::new("open")
                            .arg("-R")
                            .arg(&r.path)
                            .spawn();
                    }
                });
            }
            ui.separator();

            // Sources can't change on a live tap; stop first.
            ui.add_enabled_ui(!live, |ui| {
                ui.checkbox(&mut d.args.mute, "Mute sources on speakers");
                ui.checkbox(&mut d.args.system, "All system audio");
                ui.horizontal(|ui| {
                    ui.strong("Apps");
                    if ui.small_button("↻ Refresh").clicked() {
                        refresh = true;
                    }
                });
                egui::ScrollArea::vertical().show(ui, |ui| {
                    ui.add_enabled_ui(!d.args.system, |ui| {
                        let (with_icon, other): (Vec<_>, Vec<_>) =
                            apps.iter().partition(|a| a.icon.is_some());
                        app_grid(ui, "apps", &mut d.args.apps, &with_icon, meters);
                        egui::CollapsingHeader::new(format!("Other processes ({})", other.len()))
                            .show(ui, |ui| {
                                app_grid(ui, "other", &mut d.args.apps, &other, meters);
                            });
                        // Selected apps that aren't running: shown so they can be deselected.
                        let closed: Vec<AppEntry> = d
                            .args
                            .apps
                            .iter()
                            .filter(|b| !apps.iter().any(|a| a.bundle == **b))
                            .map(|b| {
                                let found = installed.get(b).cloned().flatten();
                                AppEntry {
                                    bundle: b.clone(),
                                    name: found.as_ref().map_or_else(
                                        || b.rsplit('.').next().unwrap_or(b).to_string(),
                                        |(n, _)| n.clone(),
                                    ),
                                    playing: false,
                                    icon: found.map(|(_, t)| t),
                                    symbol: false,
                                    meter: None,
                                    note: Some("not running"),
                                }
                            })
                            .collect();
                        if !closed.is_empty() {
                            ui.add_space(8.0);
                            ui.strong("Closed apps");
                            let closed: Vec<&AppEntry> = closed.iter().collect();
                            app_grid(ui, "closed", &mut d.args.apps, &closed, meters);
                        }
                    });
                    ui.add_space(8.0);
                    ui.strong("Input devices (added as extra channels)");
                    let inputs: Vec<&AppEntry> = inputs.iter().collect();
                    app_grid(ui, "inputs", &mut d.args.devices, &inputs, meters);
                });
            });
            if delete {
                self.devices.remove(self.selected);
                self.selected = self.selected.saturating_sub(1);
            }
            if refresh {
                self.refresh(&ui.ctx().clone());
            }
        });
    }
}

// ponytail: a short fixed list; SpeechTranscriber.supportedLocales if people need more.
const LANGS: [(&str, &str); 3] = [
    ("", "System language"),
    ("es-ES", "Español"),
    ("en-US", "English"),
];

fn lang_name(id: &str) -> &'static str {
    LANGS
        .iter()
        .find(|(i, _)| *i == id)
        .map_or("System language", |(_, n)| n)
}

fn lang_picker(ui: &mut egui::Ui, lang: &mut String) {
    for (id, name) in LANGS {
        ui.selectable_value(lang, id.to_string(), name);
    }
}

/// Start/stop recording `d`, showing how long it has been recording.
fn record_button(
    ui: &mut egui::Ui,
    d: &mut Device,
    dir: &str,
    lang: &str,
    error: &mut Option<String>,
) {
    let recording = d.rec.is_some();
    let label = match &d.rec {
        Some(r) => {
            ui.ctx().request_repaint_after(Duration::from_secs(1)); // tick the timer
            format!("■ Stop recording  {}", clock(r.elapsed()))
        }
        None => "● Record".into(),
    };
    let button = egui::Button::new(egui::RichText::new(label).color(egui::Color32::WHITE))
        .fill(if recording { CINNABAR } else { TANGERINE });
    if ui
        .add(button)
        .on_hover_text("Save the device's audio as an MP3 in the Settings folder.")
        .clicked()
    {
        *error = d.toggle_record(dir, lang).err();
    }
}

/// `RECORDR_SHOT=<file.png>`: draw only the strip (see `strip::maybe_screenshot`).
fn shot_mode() -> bool {
    std::env::var_os("RECORDR_SHOT").is_some()
}

/// `RECORDR_STATE=<file>`: a dev run with its own saved state (and no Keychain, see speakr.rs).
pub fn dev_state() -> Option<std::path::PathBuf> {
    std::env::var_os("RECORDR_STATE").map(Into::into)
}

/// Open at login via SMAppService (macOS 13+). Only works from a .app bundle; no-op for `cargo run`.
/// Returns whether it registered; false means try again next launch.
fn register_login_item() -> bool {
    if !std::env::current_exe().is_ok_and(|p| p.to_string_lossy().contains(".app/")) {
        return false;
    }
    let svc = unsafe { objc2_service_management::SMAppService::mainAppService() };
    unsafe { svc.registerAndReturnError() }
        .map_err(|e| eprintln!("login item: {e:?}"))
        .is_ok()
}

const TILE: egui::Vec2 = egui::vec2(96.0, 96.0);

/// Fixed-size tiles, as many columns as fit the width.
fn app_grid(
    ui: &mut egui::Ui,
    id: &str,
    list: &mut Vec<String>,
    apps: &[&AppEntry],
    meters: &HashMap<String, Option<Meter>>,
) {
    let gap = 6.0;
    let cols = (((ui.available_width() + gap) / (TILE.x + gap)) as usize).max(1);
    egui::Grid::new(id).spacing([gap, gap]).show(ui, |ui| {
        for (i, a) in apps.iter().enumerate() {
            let levels = a
                .meter
                .as_ref()
                .and_then(|k| meters.get(k)?.as_ref())
                .map(Meter::levels);
            app_tile(ui, list, a, levels);
            if (i + 1) % cols == 0 {
                ui.end_row();
            }
        }
    });
}

/// One toggle tile: big icon on top, name below (one line, ellipsized), highlighted when on.
fn app_tile(ui: &mut egui::Ui, list: &mut Vec<String>, a: &AppEntry, levels: Option<[f32; 2]>) {
    let on = list.iter().any(|x| *x == a.bundle);
    let (rect, resp) = ui.allocate_exact_size(TILE, egui::Sense::click());
    let resp = resp.on_hover_text(format!("{}\n{}", a.name, a.bundle));
    if resp.clicked() {
        if on {
            list.retain(|x| *x != a.bundle);
        } else {
            list.push(a.bundle.clone());
        }
    }
    let visuals = ui.visuals();
    let (fill, text_color) = if on {
        (visuals.selection.bg_fill, visuals.selection.stroke.color)
    } else if resp.hovered() {
        (visuals.widgets.hovered.weak_bg_fill, visuals.text_color())
    } else {
        (visuals.faint_bg_color, visuals.text_color())
    };
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 8.0, fill);

    let icon_rect = egui::Rect::from_center_size(
        egui::pos2(rect.center().x, rect.top() + 26.0),
        egui::vec2(40.0, 40.0),
    );
    match &a.icon {
        Some(t) if a.symbol => egui::Image::new(t)
            .tint(text_color)
            .paint_at(ui, icon_rect.shrink(4.0)),
        Some(t) => egui::Image::new(t).paint_at(ui, icon_rect),
        None => {
            // No icon: a monogram so the grid stays uniform.
            let letter = a.bundle.rsplit('.').next().unwrap_or("?");
            let letter: String = letter.chars().take(1).collect::<String>().to_uppercase();
            painter.circle_filled(icon_rect.center(), 18.0, visuals.widgets.inactive.bg_fill);
            painter.text(
                icon_rect.center(),
                egui::Align2::CENTER_CENTER,
                letter,
                egui::FontId::proportional(18.0),
                text_color,
            );
        }
    }
    if a.playing {
        painter.text(
            rect.right_top() + egui::vec2(-8.0, 6.0),
            egui::Align2::RIGHT_TOP,
            "♪",
            egui::FontId::proportional(13.0),
            text_color,
        );
    }

    let label = if a.icon.is_some() || a.symbol {
        a.name.trim_end_matches(" (helper)")
    } else {
        a.bundle.rsplit('.').next().unwrap_or(&a.bundle)
    };
    let mut job = egui::text::LayoutJob::simple_singleline(
        label.to_string(),
        egui::FontId::proportional(12.0),
        text_color,
    );
    job.wrap = egui::text::TextWrapping::truncate_at_width(TILE.x - 8.0);
    job.halign = egui::Align::Center;
    let galley = ui.fonts_mut(|f| f.layout_job(job));
    painter.galley(
        egui::pos2(rect.center().x, rect.top() + 50.0),
        galley,
        text_color,
    );
    if let Some(note) = a.note {
        painter.text(
            egui::pos2(rect.center().x, rect.top() + 66.0),
            egui::Align2::CENTER_TOP,
            note,
            egui::FontId::proportional(10.0),
            text_color.gamma_multiply(0.6),
        );
    }
    if let Some(levels) = levels {
        meter_bars(&painter, rect, levels, text_color);
    }
}

/// Two thin L/R bars along the tile's bottom edge: tangerine, then coral, cinnabar near 0 dB.
fn meter_bars(painter: &egui::Painter, tile: egui::Rect, levels: [f32; 2], track: egui::Color32) {
    for (i, level) in levels.into_iter().enumerate() {
        let y = tile.bottom() - 14.0 + i as f32 * 6.0;
        let bar = egui::Rect::from_min_size(
            egui::pos2(tile.left() + 10.0, y),
            egui::vec2(TILE.x - 20.0, 4.0),
        );
        painter.rect_filled(bar, 2.0, track.gamma_multiply(0.15));
        let color = match level {
            l if l > 0.95 => CINNABAR,
            l if l > 0.8 => CORAL,
            _ => TANGERINE,
        };
        let mut lit = bar;
        lit.set_width(bar.width() * level);
        painter.rect_filled(lit, 2.0, color);
    }
}

/// The app owning this process: itself, or for helpers/extensions ("com.google.Chrome.helper")
/// the running parent app found by trimming the bundle id. Bool = it's a helper.
fn running_app(
    pid: i32,
    bundle: &str,
) -> Option<(
    objc2::rc::Retained<objc2_app_kit::NSRunningApplication>,
    bool,
)> {
    use objc2_app_kit::NSRunningApplication;
    use objc2_foundation::NSString;
    if let Some(app) = NSRunningApplication::runningApplicationWithProcessIdentifier(pid)
        && app.localizedName().is_some()
    {
        return Some((app, false));
    }
    let mut id = bundle;
    while let Some((parent, _)) = id.rsplit_once('.') {
        // ponytail: stop at "com.apple" etc; two components can't be an app id.
        if !parent.contains('.') {
            return None;
        }
        let apps = NSRunningApplication::runningApplicationsWithBundleIdentifier(
            &NSString::from_str(parent),
        );
        if let Some(app) = apps.iter().find(|a| a.localizedName().is_some()) {
            return Some((app, true));
        }
        id = parent;
    }
    None
}

/// Name and icon of an installed app that isn't running. Helper ids fall back to the parent app.
fn installed_app(bundle: &str) -> Option<(String, egui::ColorImage)> {
    use objc2_foundation::NSString;
    let ws = objc2_app_kit::NSWorkspace::sharedWorkspace();
    let mut id = bundle;
    let url = loop {
        if let Some(u) = ws.URLForApplicationWithBundleIdentifier(&NSString::from_str(id)) {
            break u;
        }
        id = id.rsplit_once('.').filter(|(p, _)| p.contains('.'))?.0;
    };
    let path = url.path()?;
    let name = url.lastPathComponent()?.to_string();
    let name = name.trim_end_matches(".app").to_string();
    Some((name, icon_image(&ws.iconForFile(&path), 64)?))
}

/// Rasterize the app's icon to px×px premultiplied RGBA.
/// iPhone microphones over Continuity (wired/wireless).
fn is_continuity(transport: u32) -> bool {
    matches!(&transport.to_be_bytes(), b"ccwd" | b"ccwl")
}

/// Inputs that live on another device: opening them for a meter would wake the iPhone
/// (Continuity) or drop AirPods into low-quality call mode (Bluetooth).
fn is_remote(transport: u32) -> bool {
    is_continuity(transport) || matches!(&transport.to_be_bytes(), b"blue" | b"blea")
}

/// SF Symbol for a Core Audio transport type.
fn transport_symbol(transport: u32) -> &'static str {
    match &transport.to_be_bytes() {
        b"bltn" => "mic.fill",
        b"blue" | b"blea" => "headphones",
        b"usb " => "cable.connector",
        b"ccwd" | b"ccwl" => "iphone",
        b"virt" => "waveform",
        b"grup" | b"agrp" => "square.stack.3d.up.fill",
        _ => "mic",
    }
}

/// SF Symbol rendered white-on-transparent (tinted at paint time).
fn symbol_image(name: &str, px: usize) -> Option<egui::ColorImage> {
    use objc2_app_kit::NSImage;
    use objc2_foundation::NSString;
    let img = NSImage::imageWithSystemSymbolName_accessibilityDescription(
        &NSString::from_str(name),
        None,
    )?;
    let mut out = icon_image(&img, px)?;
    for p in &mut out.pixels {
        *p = egui::Color32::from_white_alpha(p.a());
    }
    Some(out)
}

/// Rasterize an NSImage to px×px premultiplied RGBA, aspect-fit and centered.
fn icon_image(image: &objc2_app_kit::NSImage, px: usize) -> Option<egui::ColorImage> {
    use objc2::AllocAnyThread;
    use objc2_app_kit::{NSBitmapImageRep, NSDeviceRGBColorSpace, NSGraphicsContext};
    use objc2_foundation::{NSPoint, NSRect, NSSize};
    let rep = unsafe {
        NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bytesPerRow_bitsPerPixel(
            NSBitmapImageRep::alloc(),
            std::ptr::null_mut(),
            px as isize,
            px as isize,
            8,
            4,
            true,
            false,
            NSDeviceRGBColorSpace,
            (px * 4) as isize,
            32,
        )
    }?;
    let gc = NSGraphicsContext::graphicsContextWithBitmapImageRep(&rep)?;
    NSGraphicsContext::saveGraphicsState_class();
    NSGraphicsContext::setCurrentContext(Some(&gc));
    let side = px as f64;
    let size = image.size();
    let k = side / size.width.max(size.height).max(1.0);
    let (w, h) = (size.width * k, size.height * k);
    image.drawInRect(NSRect::new(
        NSPoint::new((side - w) / 2.0, (side - h) / 2.0),
        NSSize::new(w, h),
    ));
    gc.flushGraphics();
    NSGraphicsContext::restoreGraphicsState_class();
    let data = rep.bitmapData();
    if data.is_null() {
        return None;
    }
    let bytes = unsafe { std::slice::from_raw_parts(data, px * px * 4) };
    Some(egui::ColorImage::from_rgba_premultiplied([px, px], bytes))
}

fn theme(dark: bool) -> egui::Theme {
    if dark {
        egui::Theme::Dark
    } else {
        egui::Theme::Light
    }
}

#[derive(Clone, Copy, Default, PartialEq)]
enum Perm {
    #[default]
    Unknown,
    Granted,
    Denied,
}

/// (label, TCC service, System Settings pane) for each permission recordr needs.
const PERMS: [(&str, &str, &str); 3] = [
    (
        "Audio Capture",
        "kTCCServiceAudioCapture",
        "Privacy_ScreenCapture",
    ),
    ("Microphone", "kTCCServiceMicrophone", "Privacy_Microphone"),
    (
        "Speech Recognition",
        "kTCCServiceSpeechRecognition",
        "Privacy_SpeechRecognition",
    ),
];

/// Asks TCC whether we hold `service`, without prompting.
// ponytail: TCCAccessPreflight is private API (there's no public one for Audio Capture);
// if Apple removes it every permission just reads "Not asked yet".
fn tcc_status(service: &str) -> Perm {
    use std::ffi::{c_char, c_int, c_void};
    unsafe extern "C" {
        fn dlopen(path: *const c_char, mode: c_int) -> *mut c_void;
        fn dlsym(handle: *mut c_void, name: *const c_char) -> *mut c_void;
    }
    type Preflight = unsafe extern "C" fn(*const c_void, *const c_void) -> c_int;
    let f = unsafe {
        let h = dlopen(
            c"/System/Library/PrivateFrameworks/TCC.framework/TCC".as_ptr(),
            1,
        );
        if h.is_null() {
            return Perm::Unknown;
        }
        dlsym(h, c"TCCAccessPreflight".as_ptr())
    };
    if f.is_null() {
        return Perm::Unknown;
    }
    let f: Preflight = unsafe { std::mem::transmute(f) };
    let name = objc2_foundation::NSString::from_str(service); // toll-free bridged to CFString
    match unsafe { f(objc2::rc::Retained::as_ptr(&name).cast(), std::ptr::null()) } {
        0 => Perm::Granted,
        1 => Perm::Denied,
        _ => Perm::Unknown,
    }
}

fn file_name(path: &std::path::Path) -> String {
    path.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

/// "Ctrl+Option+Shift+Cmd+R": readable, and parseable by `global_hotkey`.
fn shortcut_name(key: egui::Key, m: egui::Modifiers) -> String {
    let mods = [
        (m.ctrl, "Ctrl"),
        (m.alt, "Option"),
        (m.shift, "Shift"),
        (m.mac_cmd, "Cmd"),
    ];
    let mut parts: Vec<&str> = mods.iter().filter(|(on, _)| *on).map(|(_, n)| *n).collect();
    parts.push(key.name());
    parts.join("+")
}

const CLI_LINK: &str = "/usr/local/bin/recordr";

fn cli_installed() -> bool {
    let exe = std::env::current_exe().ok();
    std::fs::read_link(CLI_LINK).ok() == exe
}

/// Symlink the CLI via an admin prompt (/usr/local/bin is root-owned). Doesn't wait: the
/// Settings row re-checks the link every frame.
fn install_cli() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let exe = exe
        .to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    let script = format!(
        "do shell script \"mkdir -p /usr/local/bin && ln -sf \" & quoted form of \"{exe}\" & \" {CLI_LINK}\" with administrator privileges"
    );
    let _ = std::process::Command::new("osascript")
        .args(["-e", &script])
        .spawn();
}

fn open_settings(pane: &str) {
    let url = format!("x-apple.systempreferences:com.apple.preference.security?{pane}");
    let _ = std::process::Command::new("open").arg(url).spawn();
}

#[test]
fn shortcut_names_parse() {
    let m = egui::Modifiers {
        mac_cmd: true,
        shift: true,
        ..Default::default()
    };
    for key in [
        egui::Key::R,
        egui::Key::Num1,
        egui::Key::F5,
        egui::Key::Space,
    ] {
        let name = shortcut_name(key, m);
        assert!(name.parse::<HotKey>().is_ok(), "{name}");
    }
    assert_eq!(shortcut_name(egui::Key::R, m), "Shift+Cmd+R");
}

#[test]
fn recording_icon_is_red() {
    let reddish = |on: bool| {
        let img = icon_image(&tray::icon(on).unwrap(), 32).unwrap();
        img.pixels
            .iter()
            .filter(|p| p.a() > 128 && p.r() > 150 && p.g() < 90 && p.b() < 90)
            .count()
    };
    assert!(
        reddish(true) > 50,
        "recording icon has {} red pixels",
        reddish(true)
    );
    assert_eq!(reddish(false), 0, "idle icon should stay a plain template");
}
