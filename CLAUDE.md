# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

recordr is a Loopback-style virtual audio device app for macOS (14.2+), in Rust. It has a CLI and an egui strip under the camera (no main window). There's no driver: it uses Core Audio process taps plus aggregate devices.

All repo content (code, comments, docs, commit messages, PR descriptions) is in English, even when the conversation isn't.

Developer docs go in this file; user-facing docs (install, usage, permissions, limits) go in `README.md`. Keep each where it belongs when updating. `docs/` is the GitHub Pages site (a single static `index.html`, served from `main` → `/docs`); it repeats the README's usage guide, so update both together. Any user-visible change (UI, CLI, install, permissions) must update the site in the same PR.

## Commands

`cargo` is not on the shell PATH here; prefix commands with:
```sh
export PATH="$(dirname $(rustup which cargo)):$PATH"
```

```sh
cargo build
cargo test                       # one unit test: parses_run_args (src/main.rs)
cargo test parses_run_args       # single test by name
cargo fmt
cargo run -- list                # audio processes, device UIDs, inputs with transport fourcc
cargo run -- run <name> --app <bundle-id> [--system] [--device <uid>] [--mute]
cargo run                        # the window
```

A dev run that leaves the installed app's state alone (own state file, no Keychain, no login item), and the strip with fake data, or saved as a PNG (egui's own capture, no Screen Recording permission):
```sh
RECORDR_STATE=/tmp/recordr-dev.ron cargo run
RECORDR_STATE=/tmp/recordr-dev.ron RECORDR_DEMO=open cargo run      # states: see strip::demo
RECORDR_STATE=/tmp/recordr-dev.ron RECORDR_DEMO=open RECORDR_SHOT=/tmp/open.png cargo run
RECORDR_STATE=/tmp/recordr-dev.ron RECORDR_DEMO=idle RECORDR_FOCUS_TEST=1 cargo run   # keyboard take/give-back check, prints and exits
```
With `RECORDR_STATE` set, global record shortcuts aren't registered either, so a dev run doesn't steal the installed app's hot keys. The focus test takes the screen's keyboard focus: don't run it while someone is typing.

Build, install, and relaunch the real app (`cargo run` doesn't exercise these):
```sh
./bundle.sh && pkill -f "recordr.app/Contents/MacOS/recordr"; rm -rf /Applications/recordr.app && cp -R target/recordr.app /Applications/ && open /Applications/recordr.app
```
Only the installed `.app` gets the TCC permissions (Audio Capture, Microphone), the login item, and the icon. `bundle.sh` signs with a self-signed "recordr local signing" identity, creating it in the login keychain on first run. A stable signature makes TCC keep the grants across rebuilds; an ad-hoc signature would reset them every build. It only works on this Mac; distributing the app needs a Developer ID signature plus notarization. Permission status in Settings comes from the private `TCCAccessPreflight` (`tcc_status` in `src/gui.rs`).

Releases: every push to `main` runs `.github/workflows/nightly.yml`. It runs `RECORDR_SIGN=- ./bundle.sh --dmg` (ad-hoc signed; CI has no keychain identity) and replaces the `nightly` prerelease, tag included, with `target/recordr.dmg`.

Regenerate the icon after editing `assets/icon.svg`: `assets/make-icon.sh` (writes `assets/AppIcon.icns`).
`assets/menubar.svg` is the menu bar icon: the same loop, black on transparent, embedded with `include_bytes!` and loaded as a template image (NSImage reads SVG on macOS 14+). Keep the two in sync.

## Architecture

- **`src/main.rs`**: the CLI entry point and everything Core Audio.
  - Property helpers: `get`, `get_ids`, `get_string`, `check`.
  - `processes()`: audio processes with their bundle id and playing state.
  - `input_devices()`: input devices as uid, name, and transport type.
  - `Loopback`: a live virtual device.
    1. A `CATapDescription` stereo mixdown of the selected processes, or a global tap for `--system`.
    2. An aggregate device built from `aggregate_description` that includes the tap plus optional physical inputs. The first input device is the clock.
    3. `Drop` destroys the aggregate and the tap. Devices exist only while recordr runs.
  - The `recordr.<name>` uid prefix marks our own devices. Stale ones from a crash are removed on create, and the GUI filters them out of the inputs.
- **`src/record.rs`**: the Record button. An IOProc on the live aggregate mixes all its streams to stereo (a mono input goes to both sides) and sends them over an mpsc channel to a writer thread. The thread encodes a 128 kbps MP3 with LAME (`mp3lame-encoder`, LAME is built in, so there's no runtime dependency). Keep it MP3: Speakr's transcription backend rejected our WAVs (`unsupported_format`), both Float32 and 16-bit PCM.
  - The writer thread also tracks the last chunk above `SILENCE` (`Recorder::silent_for`). `App::check_silence` (in `logic`) notifies via `osascript` and asks to stop in the strip (unless the strip is hidden to its dot: then only the notification) once every recording has been silent for `SILENCE_LIMIT` (10 min).
- **`src/transcribe.rs`** + **`swift/Transcriber.swift`**: the live transcript panel. The recorder's writer thread feeds each chunk (mono) to a `Transcriber`; results land in `Device::transcript` (`Arc<Mutex<Text>>`: `done` = final text, never rewritten, what analysis should read; `partial` = volatile), shown in the strip.
  - macOS 26+: `SpeechAnalyzer` + `SpeechTranscriber`, Swift-only API, so `build.rs` compiles `swift/Transcriber.swift` into a static lib with a C ABI (`rt_start`/`rt_feed`/`rt_finish`, results through a callback; kind 3 = done, which releases the `Arc`). Keep `.fastResults`: without it Spanish gave no volatile text. No TCC permission needed; the language model downloads on first use. Locale from the `transcript_lang` setting (no auto-detect).
  - Older macOS: `Legacy` = `SFSpeechRecognizer` (needs `NSSpeechRecognitionUsageDescription` + the Speech Recognition permission); requests restart on final/error, at most every 2 s.
  - `cargo test transcribes_speech -- --ignored --nocapture` runs real `say` speech through it.
  - Building needs Xcode with the macOS 26 SDK (CI: `macos-26`).
- **`src/llm.rs`**: the meeting notes, shown in the strip. `Notes::tick`, called from `App::update_notes` in `logic` (so it runs hidden), sends the transcript's final text (`Text::done`) to an OpenAI-compatible `/chat/completions` (Ollama Cloud, local Ollama, OpenAI, custom). There are two `Note`s: `points` every 20 s (key ideas + tasks as JSON, parsed by `Points::parse`, which takes the outermost `{…}` and falls back to raw text in the UI) and the summary every 90 s, each only when the transcript grew. Each request runs the system `curl` on a thread. The key and the JSON body go in through a curl config on stdin (`-K -`), never argv. The key is stored in the Keychain under `recordr.llm` (`speakr::load_secret`/`save_secret`). `chat_roundtrip` tests against an in-process fake server.
- **`src/tray.rs`**: the menu bar icon (`NSStatusItem`) and the Dock activation policy (Regular vs Accessory).
  - Left click (and **Open recordr**) sets a flag that `App::logic` turns into "open Devices in the strip". Right or ctrl click attaches the menu just for that click (`setMenu` + `performClick`), then detaches it.
  - The button and menu items target a `define_class!` object; each sets a flag and wakes egui. **Quit** sets a flag that `App::handle_window` turns into a close of the root viewport, so eframe saves state.
  - A Dock click activates the app; `logic` opens Devices on the rising edge of `NSApp.isActive` (`was_active`). Taking the keyboard also activates it, so that edge is skipped while the strip holds the keyboard.
- **`src/speakr.rs`**: uploads a finished recording to Speakr (`POST /api/v1/recordings/upload`, `Authorization: Bearer`). It runs the system `curl`, with the token passed through stdin (`-K -`), and polls the child each frame from `App::logic`.
  - The token is stored with `security` under the Keychain service `recordr.speakr`.
  - Flow in `gui.rs`: `Device::stop_recording` pushes the path to `done`, then `collect_recordings` queues it and shows the strip, which walks through Upload? → Uploading… (Cancel) → result (`strip::Panel::Upload`).
  - The local file is deleted only on curl success with `delete_after` set.
- **`src/meter.rs`**: live L/R peak meters.
  - For an app: a *private, unmuted* tap and a *private* aggregate. For an input: an IOProc directly on the device.
  - The audio thread writes peaks into `AtomicU32` f32 bits, and the GUI reads them with `levels()`.
  - It assumes Float32 samples.
- **`src/gui.rs`**: the eframe app. The root viewport is a 1×1 transparent window, hidden once the strip exists (eframe draws only while some viewport is visible, so it can't start hidden). Its `transparent` flag matters: wgpu takes framebuffer alpha from the root, and without it the strip's rounded corners render black. winit's launch activation is off (`with_activate_ignoring_other_apps(false)` + `with_active(false)`), so launching never takes focus.
  - Device configs (`RunArgs`) persist through eframe storage in `~/Library/Application Support/recordr`. Storage keys: `devices`, `running`, `login_item_registered`, `show_continuity`, `silence_alert`, `record_dir`, `transcript_lang`, `llm` (enabled, provider, server, model; key in the Keychain), `show_in`, `user_name`, `speakr` (server, enabled, delete-after; the API token is in the Keychain, never in storage).
  - `App::logic` runs every frame, even while the window is hidden (eframe skips `ui` then). Anything that must work hidden goes there: per-device record shortcuts (`Hotkeys`, via the `global-hotkey` crate = Carbon hot keys, no Accessibility permission) and the menu bar icon's state. The shortcut is stored in `RunArgs::shortcut` (GUI only).
  - On launch:
    - Devices that were running at quit restart.
    - The app registers itself as a login item once through `SMAppService`, only when running from a `.app`.
  - Devices and Settings are pages of the strip (`strip::Page`): `App::device_page`/`settings_page` build them, `apply_page` writes edited fields back, `strip_action` handles the rest.
  - Sources, one row per app: `group_bundle` maps a process to the longest bundle-id prefix that is a running *Regular* app (`regular_app`), so helpers (`com.foo.helper`, `…WebContent`) fold into it; processes with no such app are "Background processes". Adding an app saves the group bundle, and `Loopback`/`Meter::app` match by prefix, so helpers are still captured. Names and icons come from `NSRunningApplication`.
  - Inputs: adding one saves its name in `RunArgs::input_names` (uid → name, GUI only), so an absent mic shows "Not connected: <name>" (older saves have no name: "USB microphone"). `loads_devices_saved_by_older_versions` guards the old format.
  - The source lists refresh every 2 s while the strip shows; meters run only while Devices or Change device is open. Keep the row order stable; don't sort by "playing".
- **`src/strip.rs`**: the strip under the camera, which replaced the Live room page. An egui *immediate* viewport (titled `strip::TITLE`, drawn from `App::ui` by `strip_ui`), with the window itself driven through AppKit, since winit can't:
  - `configure`: level 25 (above the menu bar), on all Spaces incl. full-screen (`FullScreenAuxiliary`), `canHide = false` (survives `NSApp.hide`), transparent. Clicks don't activate recordr (private `_setPreventsActivation:`), and `never_key` replaces `canBecomeKeyWindow` on winit's `WinitWindow` class with one that says no for the strip's title only, unless `KEYS` is set.
  - Keyboard: the strip takes it only while egui wants text input or a shortcut is being captured. `take_keyboard` remembers the frontmost app, sets `KEYS`, allows activation and makes the strip key; `give_back_keyboard` reactivates that app (or just deactivates recordr after a click outside, so the clicked app keeps focus). Return/Esc end the field; Esc restores the original text (`field` in `strip.rs`).
  - Devices/Settings (`Strip::open`) grow the strip downwards. A click outside folds them (`open = false`) instead of closing; `page` is kept, so reopening returns there. Heights are capped to the screen (`View::max_h`); the Devices detail column scrolls. Columns use explicit rects (`new_child`): `horizontal` caps children at one row's height and squashes a `ScrollArea`. Don't swap the window's class with `object_setClass`: that breaks KVO and crashes in `setOpaque`.
  - Full-screen Spaces: a Regular (Dock) app's windows can't show on another app's full-screen Space, whatever the collection behavior (re-ordering and the non-activating-panel style mask don't help either). `App::tick_strip` switches to Accessory while the strip shows and `strip::full_screen_space` (private `CGSSpaceGetType` == 4) is true, and back after.
  - A field's white "typing" look needs the window focus too (`memory.has_focus && input.focused`, like `Response::has_focus`): egui keeps a widget's memory focus while its window is in the background.
  - `RECORDR_DEMO` keeps typed text and the shortcut capture between frames (`App::demo_edits`), so the keyboard can be tried with fake data; other clicks do nothing.
  - eframe still runs the root `ui` while the root viewport is hidden as long as a child viewport is visible, so the strip keeps drawing. When the strip is ordered out, nothing draws; `App::tick_strip` (from `logic`) orders it back in natively, and drawing resumes.
  - An inactive app gets no mouse-moved events, so hover and clicks outside are polled (`NSEvent::mouseLocation`, `pressedMouseButtons`) in `Strip::tick`. Placement: hung from the top of the screen the mouse is on (`spot_under_mouse`, notch from `safeAreaInsets`/`auxiliaryTop*Area`); the size is what the last frame drew.
  - `View` is plain data built by `App::strip_view`; `strip::show` draws it and returns `Action`s. `StopTimer` is the 5 s Stop. `llm::fresh` marks ideas/tasks not in the previous reply (`Note::prev`); `llm::is_mine` matches tasks to the `user_name` setting.
  - Fonts: one sans family, strip only (`install_fonts`): SF (`SFNS.ttf`, variable) at wght 400/700 via `FontTweak::coords`, else Helvetica.
- **`build.rs`** embeds `Info.plist` into the binary (needed for TCC prompts even outside the bundle). `bundle.sh` also copies it into the `.app`.

## Gotchas

- New hardware or privacy access needs its usage string in `Info.plist`, or macOS denies it silently.
- Never open "remote" inputs for metering: Continuity (`ccwl`/`ccwd`, iPhone) or Bluetooth (`blue`/`blea`). Opening them wakes the iPhone or drops AirPods into call mode. See `is_remote` / `is_continuity` in `src/gui.rs`. Continuity inputs are hidden unless the "iPhone microphones" setting is on.
- `--app` matches bundle-id prefixes, but only processes that have already opened audio. Apps launched later aren't picked up.
- Mark deliberate shortcuts with `// ponytail:` comments that name the limit.

## Workflow

Work on a branch and open a pull request against `main` (`gh pr create`); don't push to `main` directly. The PR description must explain **why** the change is made (the problem or motivation), not just what changed.
