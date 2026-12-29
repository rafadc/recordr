//! The app's state and the strip's data: recordr has no window of its own besides the strip
//! (`strip.rs`), where Devices and Settings open too. The root egui window exists only because
//! eframe needs one; it's hidden as soon as the strip is up.
// Device configs persist via eframe storage (~/Library/Application Support/recordr);
// devices that were live at quit restart on launch, and the app registers itself as a login item.

use crate::{
    Loopback, RunArgs, input_devices,
    llm::{self, LlmSettings, Notes},
    meter::Meter,
    processes,
    record::{self, Recorder},
    speakr::{self, Upload},
    strip::{self, Page, Perm, Strip},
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
    selected: usize,       // the device shown in Devices
    apps: Vec<AppEntry>,   // one per app (its helper processes included), by group bundle id
    procs: Vec<String>,    // bundle ids of every audio process, for "is it running?"
    inputs: Vec<AppEntry>, // bundle = device uid
    present: Vec<String>,  // uids of every input, shown or not (Continuity may be hidden)
    error: Option<String>,
    login_registered: bool,
    strip: Strip, // the strip under the camera: live notes while recording, Record when not
    user_name: String, // setting: whose tasks to highlight; defaults to the account's first name
    perms: [Perm; 3], // re-checked on every refresh
    show_continuity: bool, // setting: list iPhone (Continuity) mics as inputs
    record_dir: String, // setting: where Record saves MP3s; `~` allowed
    transcript_lang: String, // setting: live transcript locale id; "" = system language
    show_in: ShowIn, // setting: Dock icon, menu bar icon, or both
    dock: bool,   // the Dock icon is shown now (not while the strip is over a full-screen app)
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
    // Saved apps that aren't running: the installed app's bundle id, name and icon.
    installed: HashMap<String, Option<(String, String, egui::TextureHandle)>>,
    last_refresh: Option<Instant>,
    root_hidden: bool, // the root window, hidden once the strip is up
    demo_edits: Option<(strip::SettingsPage, String, String, String)>, // RECORDR_DEMO: typed text, shortcut
    was_active: bool, // recordr was the active app at the last frame (a Dock click opens Devices)
    chosen: std::sync::Arc<std::sync::Mutex<Option<String>>>, // folder from Choose…
}

struct AppEntry {
    bundle: String,
    name: String,
    playing: bool,
    icon: Option<egui::TextureHandle>,
    symbol: bool,          // monochrome SF Symbol: tint with the text color
    meter: Option<String>, // key into App::meters; None = not metered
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

pub fn run() -> Result<(), String> {
    // The root window: eframe needs one, recordr shows none. Transparent, because the strip's
    // framebuffer takes the root's setting (opaque gave the strip square black corners).
    let viewport = egui::ViewportBuilder::default()
        .with_inner_size([1.0, 1.0])
        .with_decorations(false)
        .with_transparent(true)
        .with_active(false);
    let opts = eframe::NativeOptions {
        viewport,
        // Dev runs: keep state in a file of your own and leave the Keychain alone.
        persistence_path: dev_state(),
        // Starting recordr doesn't take the keyboard from the app in front: it has no window
        // to type in (the strip takes it only for a text field).
        event_loop_builder: Some(Box::new(|b| {
            use winit::platform::macos::EventLoopBuilderExtMacOS;
            b.with_activate_ignoring_other_apps(false);
        })),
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
        app.was_active = true; // opening recordr isn't a Dock click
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
        let procs: Vec<_> = processes()
            .into_iter()
            .filter(|p| !p.bundle.is_empty() && !p.bundle.starts_with("dev.recordr"))
            .collect();
        self.procs = procs.iter().map(|p| p.bundle.clone()).collect();
        let mut is_app: HashMap<String, bool> = HashMap::new();
        let mut apps: Vec<AppEntry> = vec![];
        for p in procs {
            // One row per app: helpers ("Discord Helper (Renderer)") go under their app, whose
            // bundle id prefixes theirs. That id is what Add saves, so it captures them all.
            let group = group_bundle(&p.bundle, |b| {
                *is_app
                    .entry(b.to_string())
                    .or_insert_with(|| regular_app(b).is_some())
            });
            let (key, app) = match group {
                Some(g) => (g.to_string(), regular_app(g)),
                None => (p.bundle.clone(), running_app(p.pid, &p.bundle)),
            };
            if let Some(a) = apps.iter_mut().find(|a| a.bundle == key) {
                a.playing |= p.playing;
                continue;
            }
            let name = app
                .as_ref()
                .and_then(|a| a.localizedName())
                .map(|n| n.to_string());
            let icon = match &app {
                Some(app) => self
                    .icons
                    .entry(key.clone())
                    .or_insert_with(|| {
                        app.icon()
                            .and_then(|i| icon_image(&i, 64))
                            .map(|img| ctx.load_texture(&key, img, Default::default()))
                    })
                    .clone(),
                None => None,
            };
            apps.push(AppEntry {
                name: name.unwrap_or_else(|| key.clone()),
                meter: icon.is_some().then(|| format!("app:{key}")),
                bundle: key,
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
        let all = input_devices();
        self.present = all.iter().map(|(uid, _, _)| uid.clone()).collect();
        self.inputs = all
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
                bundle: uid,
                name,
                playing: false,
                symbol: true,
            })
            .collect();
        // Saved apps that aren't running: look up their name and icon on disk, once.
        for b in self.devices.iter().flat_map(|d| &d.args.apps) {
            if !self.apps.iter().any(|a| a.bundle == *b) && !self.installed.contains_key(b) {
                let found = installed_app(b).map(|(id, name, img)| {
                    let tex = ctx.load_texture(b, img, Default::default());
                    (id, name, tex)
                });
                self.installed.insert(b.clone(), found);
            }
        }
        self.icons.entry("symbol:mic".into()).or_insert_with(|| {
            symbol_image("mic", 64)
                .map(|img| ctx.load_texture("symbol:mic", img, Default::default()))
        });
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

    /// Sources are refreshed every 2 s while the strip is up (it names them and warns about
    /// closed apps). Meters run only while the strip shows them (Devices, or Change device):
    /// they keep taps and mics open, and macOS shows its recording indicators meanwhile.
    fn tick_sources(&mut self, ctx: &egui::Context) {
        let st = &self.strip;
        if !st.shown {
            self.meters.clear();
            return;
        }
        if self
            .last_refresh
            .is_none_or(|t| t.elapsed() > Duration::from_secs(2))
        {
            self.refresh(ctx); // pick up apps that started or stopped playing
        }
        let st = &self.strip;
        if !(st.choosing || (st.open && st.page == Page::Devices)) {
            self.meters.clear();
            return;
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
        self.dock = self.show_in != ShowIn::MenuBar;
        tray::set_dock(self.dock);
        if self.show_in == ShowIn::Dock {
            self.tray = None;
        } else if self.tray.is_none() {
            self.tray = Some(Tray::new(ctx));
        }
    }

    /// Quit from the menu bar; the menu bar icon's recording dot.
    fn handle_window(&mut self, ctx: &egui::Context) {
        if tray::take_quit() {
            self.quitting = true;
            ctx.send_viewport_cmd_to(egui::ViewportId::ROOT, egui::ViewportCommand::Close);
        }
        let recording = self.devices.iter().any(|d| d.rec.is_some());
        if let Some(t) = &mut self.tray {
            t.set_recording(recording);
        }
    }

    /// Open Devices or Settings in the strip, where it was left.
    fn open_page(&mut self) {
        if !self.strip.shown {
            self.strip.show();
        }
        if !self.strip.open {
            self.selected = self.strip_device();
        }
        (self.strip.open, self.strip.hidden, self.strip.choosing) = (true, false, false);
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
        // The Dock is hidden on a full-screen Space anyway: drop the icon there while the strip
        // shows, or the strip can't show at all (see `strip::full_screen_space`).
        let dock =
            self.show_in != ShowIn::MenuBar && !(self.strip.shown && strip::full_screen_space());
        if dock != self.dock {
            self.dock = dock;
            tray::set_dock(dock);
        }
        if self.strip.shown {
            // Poll hover and clicks outside (an inactive app gets no mouse-moved events), and tick
            // the clock and the Stop countdown.
            let every = if self.strip.stop.running() || !recording {
                50
            } else {
                100
            };
            ctx.request_repaint_after(Duration::from_millis(every));
        } else {
            // ponytail: polls twice a second for a Dock click (see `logic`); an app delegate's
            // applicationShouldHandleReopen if this ever shows up in Activity Monitor.
            ctx.request_repaint_after(Duration::from_millis(500));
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

    /// The row a saved bundle id belongs to: the running app it captures (an old saved helper
    /// id goes under its app), else the installed app, else itself.
    fn owner_key(&self, saved: &str) -> String {
        self.apps
            .iter()
            .find(|a| saved.starts_with(&a.bundle) || a.bundle.starts_with(saved))
            .map(|a| a.bundle.clone())
            .or_else(|| {
                self.installed
                    .get(saved)
                    .cloned()
                    .flatten()
                    .map(|(id, _, _)| id)
            })
            .unwrap_or_else(|| saved.to_string())
    }

    /// Is any audio process captured by this saved id (Loopback matches by prefix)?
    fn running(&self, saved: &str) -> bool {
        self.procs.iter().any(|p| p.starts_with(saved))
    }

    /// A saved app's name, running or not.
    fn app_name(&self, saved: &str) -> String {
        let key = self.owner_key(saved);
        if let Some(a) = self.apps.iter().find(|a| a.bundle == key) {
            return a.name.clone();
        }
        match self.installed.get(saved) {
            Some(Some((_, name, _))) => name.clone(),
            _ => saved.rsplit('.').next().unwrap_or(saved).to_string(),
        }
    }

    /// A saved input's name: live from Core Audio, else the one saved when it was added.
    fn input_name(&self, args: &RunArgs, uid: &str) -> String {
        self.inputs
            .iter()
            .find(|i| i.bundle == uid)
            .map(|i| i.name.clone())
            .or_else(|| args.input_names.get(uid).cloned())
            .unwrap_or_else(|| "USB microphone".into())
    }

    /// Selected apps that aren't running (Loopback::create skips them), one name per app.
    fn not_running(&self, args: &RunArgs) -> Vec<String> {
        if args.system {
            return vec![];
        }
        let mut names: Vec<String> = vec![];
        for b in args.apps.iter().filter(|b| !self.running(b)) {
            let n = self.app_name(b);
            if !names.contains(&n) {
                names.push(n);
            }
        }
        names
    }

    /// Saved inputs that aren't plugged in.
    fn not_connected(&self, args: &RunArgs) -> Vec<String> {
        args.devices
            .iter()
            .filter(|u| !self.present.contains(u))
            .map(|u| self.input_name(args, u))
            .collect()
    }

    /// A device's sources as rows: one per app, then its inputs.
    fn source_rows(&self, args: &RunArgs) -> Vec<strip::Row> {
        let mut rows = vec![];
        let mut seen = vec![];
        for s in args.apps.iter().filter(|_| !args.system) {
            let key = self.owner_key(s);
            if seen.contains(&key) {
                continue;
            }
            seen.push(key.clone());
            let running = self.running(s);
            match self
                .apps
                .iter()
                .find(|a| a.bundle == key)
                .filter(|_| running)
            {
                Some(a) => rows.push(self.row(a, false)),
                None => rows.push(strip::Row {
                    key,
                    input: false,
                    name: self.app_name(s),
                    icon: self
                        .installed
                        .get(s)
                        .cloned()
                        .flatten()
                        .map(|(_, _, t)| t.id()),
                    symbol: false,
                    levels: None,
                    note: Some("Not running".into()),
                }),
            }
        }
        for u in &args.devices {
            match self.inputs.iter().find(|i| i.bundle == *u) {
                Some(i) => rows.push(self.row(i, true)),
                None => rows.push(strip::Row {
                    key: u.clone(),
                    input: true,
                    name: self.input_name(args, u),
                    icon: self
                        .icons
                        .get("symbol:mic")
                        .cloned()
                        .flatten()
                        .map(|t| t.id()),
                    symbol: true,
                    levels: None,
                    note: Some(
                        if self.present.contains(u) {
                            "Hidden"
                        } else {
                            "Not connected"
                        }
                        .into(),
                    ),
                }),
            }
        }
        rows
    }

    fn row(&self, a: &AppEntry, input: bool) -> strip::Row {
        strip::Row {
            key: a.bundle.clone(),
            input,
            name: a.name.clone(),
            icon: a.icon.as_ref().map(|t| t.id()),
            symbol: a.symbol,
            levels: a
                .meter
                .as_ref()
                .and_then(|k| self.meters.get(k)?.as_ref())
                .map(Meter::levels),
            note: (input && a.meter.is_none()).then(|| "No meter".into()),
        }
    }

    /// "Zoom", "Shure MV7": a device's sources by name.
    fn sources(&self, args: &RunArgs) -> Vec<String> {
        let rows = self.source_rows(args).into_iter().map(|r| r.name);
        if args.system {
            std::iter::once("All system audio".to_string())
                .chain(rows)
                .collect()
        } else {
            rows.collect()
        }
    }

    /// "Stopped, 2 sources", "Live, all audio", "Recording 12:34".
    fn status(&self, d: &Device) -> String {
        if let Some(r) = &d.rec {
            return format!("Recording {}", clock(r.elapsed()));
        }
        let state = if d.live.is_some() { "Live" } else { "Stopped" };
        let n = self.source_rows(&d.args).len();
        match (d.args.system, n) {
            (true, _) => format!("{state}, all audio"),
            (false, 0) => format!("{state}, no sources"),
            (false, 1) => format!("{state}, 1 source"),
            (false, n) => format!("{state}, {n} sources"),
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
        } else if st.open {
            Panel::Page(st.page)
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
        let (dev, set) = (self.device_page(), self.settings_page());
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
            not_connected: self.not_connected(&d.args),
            recording: recording.is_some(),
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
                    sources: match self.sources(&d.args) {
                        s if s.is_empty() => "No sources yet".into(),
                        s => s.join(", "),
                    },
                    not_running: self.not_running(&d.args),
                    status: self.status(d),
                    live: d.live.is_some(),
                    recording: d.rec.is_some(),
                })
                .collect(),
            selected: if st.open { self.selected } else { i },
            live,
            saves_to: self.record_dir.clone(),
            max_h: spot.map_or(700.0, |s| s.frame.size.height as f32 - 200.0),
            show_background: st.show_background,
            filter: st.filter.clone(),
            renaming: st.renaming,
            focus_name: st.focus_name,
            dev,
            set,
        }
    }

    /// The selected device, for Devices.
    fn device_page(&self) -> strip::DevicePage {
        let Some(d) = self.devices.get(self.selected) else {
            return Default::default();
        };
        let args = &d.args;
        let owned: Vec<String> = args.apps.iter().map(|s| self.owner_key(s)).collect();
        let (apps, background): (Vec<&AppEntry>, Vec<&AppEntry>) = self
            .apps
            .iter()
            .filter(|a| !owned.contains(&a.bundle))
            .partition(|a| a.icon.is_some());
        let mut warnings: Vec<String> = vec![];
        let closed = self.not_running(args);
        if !closed.is_empty() {
            warnings.push(format!(
                "Not running: {}. Open it before you start.",
                closed.join(", ")
            ));
        }
        let unplugged = self.not_connected(args);
        if !unplugged.is_empty() {
            warnings.push(format!(
                "Not connected: {}. Plug it in before you start.",
                unplugged.join(", ")
            ));
        }
        if self.perms.contains(&Perm::Denied) {
            warnings.push(
                "recordr is missing permissions, so devices may be silent. See Settings.".into(),
            );
        }
        strip::DevicePage {
            name: args.name.clone(),
            status: if d.live.is_some() {
                "Live. Select it as a microphone in any app.".into()
            } else {
                "Stopped. Start it and it shows up as a microphone in every app.".into()
            },
            live: d.live.is_some(),
            recording: d.rec.as_ref().map(|r| r.path.display().to_string()),
            mute: args.mute,
            system: args.system,
            shortcut: args.shortcut.clone(),
            capturing: self.capturing == Some(self.selected),
            warnings,
            errors: [&self.error, &self.shortcut_error]
                .into_iter()
                .flatten()
                .cloned()
                .collect(),
            mine: self.source_rows(args),
            apps: apps.into_iter().map(|a| self.row(a, false)).collect(),
            background: background.into_iter().map(|a| self.row(a, false)).collect(),
            inputs: self
                .inputs
                .iter()
                .filter(|i| !args.devices.contains(&i.bundle))
                .map(|i| self.row(i, true))
                .collect(),
            can_delete: d.live.is_none() && self.devices.len() > 1,
        }
    }

    fn settings_page(&self) -> strip::SettingsPage {
        strip::SettingsPage {
            show_in: self.show_in as usize,
            continuity: self.show_continuity,
            folder: self.record_dir.clone(),
            lang: self.transcript_lang.clone(),
            silence: self.silence_alert,
            perms: self.perms,
            cli: self.strip.open && self.strip.page == Page::Settings && cli_installed(),
            speakr: self.speakr.enabled,
            server: self.speakr.server.clone(),
            token: self.speakr_token.clone(),
            notes: self.llm.enabled,
            user: self.user_name.clone(),
            provider: self.llm.provider,
            llm_server: self.llm.server.clone(),
            model: self.llm.model.clone(),
            key: self.llm_key.clone(),
        }
    }

    /// Write back what was edited in the open page.
    fn apply_page(&mut self, v: &strip::View, ctx: &egui::Context) {
        let strip::Panel::Page(page) = v.panel else {
            return;
        };
        self.strip.filter = v.filter.clone();
        match page {
            Page::Devices => {
                let renaming = self.strip.renaming;
                let Some(d) = self.devices.get_mut(self.selected) else {
                    return;
                };
                if d.live.is_none() {
                    (d.args.mute, d.args.system) = (v.dev.mute, v.dev.system);
                    if renaming {
                        d.args.name = v.dev.name.clone();
                    }
                }
            }
            Page::Settings => {
                let s = &v.set;
                let show_in = [ShowIn::Both, ShowIn::Dock, ShowIn::MenuBar][s.show_in.min(2)];
                if show_in != self.show_in {
                    self.show_in = show_in;
                    self.apply_show_in(ctx);
                }
                if s.continuity != self.show_continuity {
                    self.show_continuity = s.continuity;
                    self.refresh(ctx);
                }
                self.record_dir = s.folder.clone();
                self.transcript_lang = s.lang.clone();
                self.silence_alert = s.silence;
                self.speakr.enabled = s.speakr;
                self.speakr.server = s.server.clone();
                if s.token != self.speakr_token {
                    (self.speakr_token, self.token_dirty) = (s.token.clone(), true);
                }
                self.llm.enabled = s.notes;
                self.user_name = s.user.clone();
                if s.provider != self.llm.provider {
                    self.llm.provider = s.provider;
                    let (server, model) = s.provider.defaults();
                    (self.llm.server, self.llm.model) = (server.into(), model.into());
                } else {
                    (self.llm.server, self.llm.model) = (s.llm_server.clone(), s.model.clone());
                }
                if s.key != self.llm_key {
                    (self.llm_key, self.llm_key_dirty) = (s.key.clone(), true);
                }
            }
        }
    }

    /// Keychain writes for secrets typed in Settings, once the field lets go of the keyboard.
    fn save_secrets(&mut self) {
        if std::mem::take(&mut self.token_dirty) {
            speakr::save_token(&self.speakr_token);
        }
        if std::mem::take(&mut self.llm_key_dirty) {
            speakr::save_secret(llm::KEYCHAIN_SERVICE, &self.llm_key);
        }
    }

    /// Draw the strip (an always-on-top egui viewport) and act on its clicks.
    fn strip_ui(&mut self, ui: &mut egui::Ui) {
        let ctx = &ui.ctx().clone();
        let mut view = self.strip_view();
        let demo = std::env::var("RECORDR_DEMO").ok();
        if let Some(name) = &demo {
            strip::demo(name, &mut view);
            // Keep what was typed into the fake pages, so typing can be tried in a demo.
            if let Some((set, name, filter, shortcut)) = self.demo_edits.take() {
                (view.set, view.dev.name, view.filter) = (set, name, filter);
                view.dev.shortcut = shortcut;
            }
            view.dev.capturing = self.capturing.is_some();
        }
        if shot_mode() {
            // eframe can't screenshot an immediate viewport: draw the strip in the main window.
            let mut size = egui::Vec2::ZERO;
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ui, |ui| size = strip::show(ui, &mut view).1);
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(size));
            strip::maybe_screenshot(ctx);
            return;
        }
        let mut out = (vec![], egui::Vec2::ZERO);
        let mut wants_keys = false;
        let drop_focus = std::mem::take(&mut self.strip.drop_focus);
        ctx.show_viewport_immediate(
            egui::ViewportId::from_hash_of("strip"),
            egui::ViewportBuilder::default()
                .with_title(strip::TITLE)
                .with_decorations(false)
                .with_transparent(true)
                .with_active(false)
                .with_inner_size([800.0, 180.0]),
            |ui, _| {
                if drop_focus {
                    ui.ctx().memory_mut(|m| m.stop_text_input());
                }
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show(ui, |ui| out = strip::show(ui, &mut view));
                wants_keys = ui.ctx().egui_wants_keyboard_input();
                if std::env::var_os("RECORDR_FOCUS_TEST").is_some() {
                    strip::focus_test(ui);
                }
            },
        );
        let (acts, size) = out;
        self.strip.size = (size.x as f64, size.y as f64);
        self.strip.focus_name = false;
        if drop_focus {
            self.capturing = None;
        }
        // The strip holds the keyboard only while a field (or the shortcut capture) is active.
        let want = wants_keys || self.capturing.is_some();
        if want != self.strip.keyboard {
            self.strip.keyboard = want;
            // The field picks its look before focus moves: draw once more, or an inactive strip
            // keeps showing a white "typing" field after the keyboard went back.
            ctx.request_repaint();
            if want {
                if let Some(w) = strip::window() {
                    strip::take_keyboard(&w);
                }
            } else {
                strip::give_back_keyboard(drop_focus);
                self.save_secrets();
            }
        }
        if demo.is_some() {
            let v = &mut view;
            self.demo_edits = Some((
                std::mem::take(&mut v.set),
                std::mem::take(&mut v.dev.name),
                std::mem::take(&mut v.filter),
                std::mem::take(&mut v.dev.shortcut),
            ));
            for a in acts {
                match a {
                    strip::Action::Capture => self.capturing = Some(0),
                    strip::Action::Shortcut(s) => {
                        if let (Some(s), Some(e)) = (s, &mut self.demo_edits) {
                            e.3 = s;
                        }
                        self.capturing = None;
                    }
                    _ => {}
                }
            }
            return; // fake data: other clicks do nothing
        }
        self.apply_page(&view, ctx);
        for a in acts {
            self.strip_action(a);
        }
    }

    fn strip_action(&mut self, a: strip::Action) {
        use strip::Action as A;
        let i = self.strip_device();
        let sel = self.selected.min(self.devices.len().saturating_sub(1));
        match a {
            A::Record => {
                self.strip.choosing = false;
                let k = if self.strip.open { sel } else { i };
                match self.devices[k].toggle_record(&self.record_dir, &self.transcript_lang) {
                    Err(e) => {
                        self.error = Some(e); // shown in Devices
                        self.selected = k;
                        self.strip.page = Page::Devices;
                        self.open_page();
                    }
                    Ok(()) => {
                        self.error = None;
                        self.strip.open = false; // back to the strip, now recording
                        self.strip.show();
                    }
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
            A::Devices => self.open_page(),
            A::Settings | A::Page(Page::Settings) => {
                self.strip.page = Page::Settings;
                self.strip.renaming = false;
                self.open_page();
            }
            A::Page(Page::Devices) => {
                self.strip.page = Page::Devices;
                self.open_page();
            }
            A::Done => (self.strip.open, self.strip.renaming) = (false, false),
            A::Choose(on) => self.strip.choosing = on,
            A::Select(k) => {
                self.selected = k;
                self.strip.renaming = false;
                self.error = None;
            }
            A::NewDevice => {
                self.add_device();
                self.strip.page = Page::Devices;
                self.open_page();
                (self.strip.renaming, self.strip.focus_name) = (true, true);
            }
            A::Start(k) => {
                self.error = self.devices.get_mut(k).and_then(|d| d.start().err());
            }
            A::StopDevice(k) => {
                if let Some(d) = self.devices.get_mut(k) {
                    d.stop_recording();
                    d.live = None; // Drop removes the device
                }
            }
            A::Delete => {
                if self.devices.len() > 1 && self.devices[sel].live.is_none() {
                    self.devices.remove(sel);
                    self.selected = sel.saturating_sub(1);
                }
            }
            A::Add { key, input } => {
                let name = self
                    .inputs
                    .iter()
                    .find(|x| x.bundle == key)
                    .map(|x| x.name.clone());
                let args = &mut self.devices[sel].args;
                if input {
                    if let Some(n) = name {
                        args.input_names.insert(key.clone(), n);
                    }
                    args.devices.push(key);
                } else {
                    args.apps.push(key);
                }
            }
            A::Remove { key, input } => {
                if input {
                    let args = &mut self.devices[sel].args;
                    args.devices.retain(|u| *u != key);
                    args.input_names.remove(&key);
                } else {
                    let keep: Vec<String> = self.devices[sel]
                        .args
                        .apps
                        .iter()
                        .filter(|s| self.owner_key(s) != key)
                        .cloned()
                        .collect();
                    self.devices[sel].args.apps = keep;
                }
            }
            A::Rename(on) => {
                (self.strip.renaming, self.strip.focus_name) = (on, on);
                let name = &mut self.devices[sel].args.name;
                if !on && name.trim().is_empty() {
                    *name = format!("Loopback Audio {}", sel + 1);
                }
            }
            A::Capture => self.capturing = Some(sel),
            A::Shortcut(s) => {
                if let Some(s) = s {
                    self.devices[sel].args.shortcut = s;
                }
                self.capturing = None;
            }
            A::ClearShortcut => self.devices[sel].args.shortcut.clear(),
            A::Background(on) => self.strip.show_background = on,
            A::Reveal(path) => {
                let _ = std::process::Command::new("open")
                    .arg("-R")
                    .arg(path)
                    .spawn();
            }
            A::ShowFolder => {
                let dir = record::file_path(&self.record_dir, "x");
                let dir = dir.parent().unwrap_or(&dir);
                let _ = std::fs::create_dir_all(dir);
                let _ = std::process::Command::new("open").arg(dir).spawn();
            }
            A::ChooseFolder => {
                // osascript shows the folder picker as its own app: recordr never takes the keyboard.
                let chosen = self.chosen.clone();
                std::thread::spawn(move || {
                    let out = std::process::Command::new("osascript")
                        .args([
                            "-e",
                            "POSIX path of (choose folder with prompt \"Save recordings in\")",
                        ])
                        .output();
                    if let Ok(o) = out
                        && o.status.success()
                    {
                        let path = String::from_utf8_lossy(&o.stdout).trim().to_string();
                        *chosen.lock().unwrap() = Some(path);
                    }
                });
            }
            A::OpenPerm(k) => open_settings(PERMS[k.min(2)].2),
            A::InstallCli => install_cli(),
            A::PasteToken => {
                self.speakr_token = clipboard();
                speakr::save_token(&self.speakr_token);
            }
            A::PasteKey => {
                self.llm_key = clipboard();
                speakr::save_secret(llm::KEYCHAIN_SERVICE, &self.llm_key);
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
        if tray::take_open() {
            // The menu bar icon: open Devices, or fold it if it's open.
            if self.strip.shown && self.strip.open {
                self.strip.open = false;
            } else {
                self.open_page();
            }
        }
        // A Dock click (or Cmd-Tab) activates recordr, which has no window: open Devices.
        let mtm = objc2::MainThreadMarker::new().expect("main thread");
        let active = objc2_app_kit::NSApplication::sharedApplication(mtm).isActive();
        if active && !self.was_active && !self.strip.keyboard {
            self.open_page();
        }
        self.was_active = active;
        if let Some(dir) = self.chosen.lock().unwrap().take() {
            self.record_dir = dir.trim_end_matches('/').to_string();
        }
        self.tick_sources(ctx);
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
        if !shot_mode() && !self.root_hidden && strip::window().is_some() {
            // The strip is up: hide the root window (eframe keeps drawing for the strip).
            ui.ctx()
                .send_viewport_cmd(egui::ViewportCommand::Visible(false));
            self.root_hidden = true;
        }
    }
}

// ponytail: a short fixed list; SpeechTranscriber.supportedLocales if people need more.
pub(crate) const LANGS: [(&str, &str); 3] = [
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

/// The running app with a Dock icon whose bundle id is exactly `bundle`.
fn regular_app(bundle: &str) -> Option<objc2::rc::Retained<objc2_app_kit::NSRunningApplication>> {
    use objc2_app_kit::{NSApplicationActivationPolicy, NSRunningApplication};
    NSRunningApplication::runningApplicationsWithBundleIdentifier(
        &objc2_foundation::NSString::from_str(bundle),
    )
    .iter()
    .find(|a| a.activationPolicy() == NSApplicationActivationPolicy::Regular)
}

/// The app a process belongs to: the longest prefix of its bundle id (itself included) that
/// `is_app` says is a running app with a Dock icon. "com.hnc.Discord.helper.Renderer" →
/// "com.hnc.Discord". None for background processes with no such app.
// ponytail: Safari plays through com.apple.WebKit.GPU, which no app id prefixes; it stays a row of its own.
fn group_bundle(bundle: &str, mut is_app: impl FnMut(&str) -> bool) -> Option<&str> {
    let mut id = bundle;
    loop {
        if is_app(id) {
            return Some(id);
        }
        let (parent, _) = id.rsplit_once('.')?;
        if !parent.contains('.') {
            return None; // "com.apple" and the like aren't apps
        }
        id = parent;
    }
}

#[test]
fn groups_helpers_under_their_app() {
    let apps = [
        "com.hnc.Discord",
        "com.google.Chrome",
        "com.google.Chrome.canary",
        "com.spotify.client",
    ];
    let is_app = |b: &str| apps.contains(&b);
    assert_eq!(
        group_bundle("com.hnc.Discord.helper.Renderer", is_app),
        Some("com.hnc.Discord")
    );
    assert_eq!(
        group_bundle("com.google.Chrome.helper", is_app),
        Some("com.google.Chrome")
    );
    assert_eq!(
        group_bundle("com.google.Chrome.canary.helper", is_app),
        Some("com.google.Chrome.canary")
    );
    assert_eq!(
        group_bundle("com.spotify.client", is_app),
        Some("com.spotify.client")
    );
    assert_eq!(group_bundle("com.apple.WebKit.GPU", is_app), None);
    assert_eq!(group_bundle("coreaudiod", is_app), None);
}

/// The app owning this process: itself, or for helpers/extensions ("com.google.Chrome.helper")
/// the running parent app found by trimming the bundle id.
fn running_app(
    pid: i32,
    bundle: &str,
) -> Option<objc2::rc::Retained<objc2_app_kit::NSRunningApplication>> {
    use objc2_app_kit::NSRunningApplication;
    use objc2_foundation::NSString;
    if let Some(app) = NSRunningApplication::runningApplicationWithProcessIdentifier(pid)
        && app.localizedName().is_some()
    {
        return Some(app);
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
            return Some(app);
        }
        id = parent;
    }
    None
}

/// Bundle id, name and icon of an installed app that isn't running. Helper ids fall back to the
/// parent app.
fn installed_app(bundle: &str) -> Option<(String, String, egui::ColorImage)> {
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
    Some((
        id.to_string(),
        name,
        icon_image(&ws.iconForFile(&path), 64)?,
    ))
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

/// (label, TCC service, System Settings pane) for each permission recordr needs.
pub(crate) const PERM_NAMES: [&str; 3] = [PERMS[0].0, PERMS[1].0, PERMS[2].0];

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
pub(crate) fn shortcut_name(key: egui::Key, m: egui::Modifiers) -> String {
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

/// The clipboard's text (Paste: it reads it without the strip taking the keyboard).
fn clipboard() -> String {
    std::process::Command::new("pbpaste")
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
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

#[test]
fn loads_devices_saved_by_older_versions() {
    struct Saved(&'static str);
    impl eframe::Storage for Saved {
        fn get_string(&self, _: &str) -> Option<String> {
            Some(self.0.into())
        }
        fn set_string(&mut self, _: &str, _: String) {}
        fn remove_string(&mut self, _: &str) {}
        fn flush(&mut self) {}
    }
    // A device as recordr saved it before input names (RON, as eframe writes it), with a helper
    // id picked from the old tiles and a microphone that is now unplugged.
    let old = Saved(
        r#"[(name:"Meeting",apps:["com.hnc.Discord.helper.Renderer","us.zoom.xos"],system:false,devices:["AppleUSBAudioEngine:Acme:Mic:1234:1"],mute:true,shortcut:"Option+Cmd+R")]"#,
    );
    let saved: Vec<RunArgs> = eframe::get_value(&old, KEY).expect("old devices load");
    let args = &saved[0];
    // It records the same sources: the saved ids are kept as they were.
    assert_eq!(
        args.apps,
        ["com.hnc.Discord.helper.Renderer", "us.zoom.xos"]
    );
    assert_eq!(args.devices, ["AppleUSBAudioEngine:Acme:Mic:1234:1"]);
    assert!(args.mute && args.input_names.is_empty());
    // And it reads as one row per app, with a plain name for the unplugged mic.
    let entry = |bundle: &str, name: &str| AppEntry {
        bundle: bundle.into(),
        name: name.into(),
        playing: false,
        icon: None,
        symbol: false,
        meter: None,
    };
    let app = App {
        apps: vec![entry("com.hnc.Discord", "Discord")],
        procs: vec![
            "com.hnc.Discord.helper.Renderer".into(),
            "com.hnc.Discord.helper.GPU".into(),
        ],
        ..Default::default()
    };
    let rows: Vec<(String, Option<String>)> = app
        .source_rows(args)
        .into_iter()
        .map(|r| (r.name, r.note))
        .collect();
    let row = |n: &str, note: Option<&str>| (n.to_string(), note.map(String::from));
    assert_eq!(
        rows,
        [
            row("Discord", None),
            row("xos", Some("Not running")),
            row("USB microphone", Some("Not connected")),
        ]
    );
    assert_eq!(app.not_connected(args), ["USB microphone"]);
    // Removing the Discord row removes the old helper id with it.
    assert_eq!(
        app.owner_key("com.hnc.Discord.helper.Renderer"),
        "com.hnc.Discord"
    );
}
