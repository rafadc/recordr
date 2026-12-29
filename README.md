# recordr

recordr creates virtual audio inputs on your Mac. It routes sound from your apps and microphones into an input that any app (Zoom, OBS, Logic…) can pick as a microphone. You don't install a driver. It needs **macOS 14.2 or later**.

## Install

Download the latest nightly build: [recordr.dmg](https://github.com/rafadc/recordr/releases/download/nightly/recordr.dmg) (Apple Silicon). Open it and drag recordr into Applications.

recordr isn't notarized, so macOS blocks it the first time you open it. Go to System Settings → Privacy & Security and click **Open Anyway**. Or run:

```sh
xattr -dr com.apple.quarantine /Applications/recordr.app
```

Each nightly build has a new signature, so macOS asks for the permissions again after an update.

To build it from source instead (Rust needed):

```sh
./bundle.sh
cp -R target/recordr.app /Applications/
```

Open recordr from Applications, Spotlight, or Raycast. The first time you open it, recordr adds itself to your login items so your devices come back after a restart. To turn that off, go to System Settings → General → Login Items.

## Using it

recordr has no window. It lives in **the strip under the camera**: a black band that hangs from the top of the screen, around the camera notch (or centered at the top on a display without one), above every app, full-screen calls included (over a full-screen app, recordr's Dock icon goes away while the strip shows; the Dock is hidden there anyway). Devices and Settings open inside it, and it grows downwards to show them. Click **Devices** in the strip, the menu bar icon, or recordr in the Dock to open it.

1. **Create a device.** In **Devices**, click **New device** and type its name (**Rename** changes it later).
2. **Pick sources.** The selected device shows what's **In this device** and what's **Available**; click **Add** or **Remove**. **Filter sources** narrows the list.
   - **Apps**: apps that have played sound since they launched, one row per app. Adding an app also captures its helper processes (a browser's or Discord's audio often comes from one). Processes with no app are under **Background processes**.
   - **Input devices**: microphones and other inputs. They're added as extra channels.
   - **All system audio**: captures everything instead of specific apps.
   - **Mute sources on speakers**: you stop hearing the selected apps, but they still go into the device.
3. **Start it.** Click **Start** (next to the device in the list, or at the top). The device appears as an input in every app. To change its sources, stop it first. **Done** folds Devices back into the strip.
4. **Record it (optional).** Click **● Record** to save the device's audio as an MP3 file (stereo, 128 kbps; microphones are mixed in). It starts the device if it isn't running. To record from any app, click **Record shortcut → Set…** and press a key combination with ⌘, ⌃ or ⌥. Each device has its own shortcut, and it works even while the strip is closed. Recordings go to `~/Music/recordr` as `YYYY-MM-DD-hh.mm.ss-<device-name>.mp3`; change the folder in Settings. If every recording stays silent for 10 minutes, recordr shows a notification and asks whether to stop recording. If you stop it and Speakr is on, it then asks whether to upload the file.

   **The strip** is also where you follow a meeting.
   - **Not recording**, it shows when recordr opens and goes away when you click anywhere else. It shows the device you'll record, its sources (as many as fit, then "+3"), and a big **● Record** button. **Change device** opens a list of your devices, with live levels for the selected one. If an app the device records isn't running, or a microphone isn't plugged in, it warns you (an app opened after you press Record isn't recorded), but you can still record. The menu bar icon, the Dock icon or **⌃⌥H** bring it back.
   - **Devices and Settings**: a click outside folds them back into the strip instead of closing it, so you can go copy a key from your browser; **Devices** opens them again where you were. While recording, the time and **Stop** stay at the top, Devices shows only the device's sources, and moving the mouse away doesn't fold it.
   - **The keyboard**: clicking the strip never takes the keyboard from your call. It takes it only while you type in one of its fields (a name, a server, a key, the filter) or set a shortcut, and says so under the field. Return keeps what you typed, Esc puts it back, and either gives the keyboard back to the app you were in; so does a click elsewhere. **Paste** next to a token or key pastes it without the strip taking the keyboard.
   - **While recording**, it stays at the top of the screen the mouse was on when recording started. It shows the newest key idea, your newest task and the line being said now; move the mouse over it to see everything: key ideas, tasks (yours highlighted), the summary and the transcript. New items since the LLM's previous update get a red dot.
   - **Stop** (and a device's Record shortcut while it records) waits 5 seconds, still recording, with **Keep recording** and **Stop now**, so nothing is lost if you change your mind.
   - **Hide** (or **⌃⌥H**) shrinks it to a red dot by the camera, for screen sharing. Moving the mouse over the dot shows only the time and how to come back, never your notes. Click the dot or press **⌃⌥H** to bring the strip back.
   - If every recording stays silent for 10 minutes, the strip asks whether to stop (it stops at once). While it's hidden, you get only the macOS notification. With Speakr on, it asks whether to upload each recording when it stops.

   The transcript appears word by word. It runs on your Mac with Apple's speech recognition (macOS 26 or later; older versions use the previous recognizer, which is less accurate). Pick the language you speak in Settings; the first time, macOS downloads that language's model. The transcript isn't saved yet.

   With **Meeting notes** on in Settings, recordr asks an LLM about the transcript as you go: **Key ideas** and **Tasks** (who, what, when), refreshed every 20 seconds, then a running **Summary** (every 90 seconds). It keeps updating while the strip is closed or hidden. Without meeting notes, the strip shows the transcript instead.

Each source in Devices shows live L/R level bars, so you can see what's making sound. The meters run only while Devices (or Change device) is open, and macOS shows its recording indicators during that time.

A saved microphone that isn't plugged in shows as **Not connected: <name>**. Microphones saved by older versions of recordr didn't keep their name, so they show as **Not connected: USB microphone**. Both are skipped when the device starts, like closed apps.

Devices and their sources are saved. Devices that were running when you quit start again when recordr opens.

### Settings

Open **Settings** at the top of the strip, next to **Devices**.
- **Show in**: **Dock and menu bar** (default), **Dock only**, or **Menu bar only**. The menu bar icon is recordr's loop, and it turns into a red dot while a device records. Click it to open Devices in the strip; right-click it for **Open recordr** and **Quit recordr**.
- **iPhone microphones** (off by default): lists your iPhone's microphone as an input (Continuity). iPhone and Bluetooth microphones never get a level meter, because opening them wakes the iPhone or switches AirPods to call quality.
- **Recordings → Folder**: where **● Record** saves files. The default is `~/Music/recordr`. **Choose…** picks it in a Finder dialog; **Show** opens it.
- **Recordings → Transcript**: System language (default), Español or English. It applies from the next recording.
- **Ask to stop after 10 minutes of silence**: on by default. Low background noise (below about -40 dB) still counts as silence.
- **Permissions**: see below.
- **Command line**: see below.
- **Speakr**: upload recordings to your [Speakr](https://github.com/murtaza-nasir/speakr) server for transcription. Turn it on, then enter the server URL and an API token. Create the token in Speakr → Account Settings → API Tokens; the Recorder preset is enough. recordr stores the token in your Keychain. Each time a recording stops, the strip asks whether to upload it. **Delete the local file after a successful upload** is remembered, and the file is deleted only when the upload succeeds. If you skip, cancel, or the upload fails, the file stays.
- **Meeting notes (LLM)**: off by default. **Your name** (your macOS account's first name to start with) is how recordr spots your tasks to highlight them. Pick a provider: **Ollama Cloud** (create a key at ollama.com → Settings → Keys), **Ollama (local)**, **OpenAI**, or any other OpenAI-compatible server. The server and model are filled in for you and can be changed. The key is stored in your Keychain. While you record, the transcript is sent to that provider.

## Permissions

macOS asks for these permissions the first time recordr needs them:
- **Audio Capture**, to capture app audio. If your devices are silent, check System Settings → Privacy & Security → Screen & System Audio Recording.
- **Microphone**, for input levels and for mixing in microphones.
- **Speech Recognition**, for the live transcript, only on macOS before 26.

**Settings → Permissions** in the strip shows whether each one is granted. If one is missing, Devices shows a warning. Use **Open System Settings** to grant it, then relaunch recordr.

## Command line

The app's binary also works from a terminal. Put it on your PATH once with **Settings → Install command line tool** in the strip, or by hand:

```sh
sudo ln -s /Applications/recordr.app/Contents/MacOS/recordr /usr/local/bin/recordr
```

Then:

```sh
recordr list                                              # audio processes, devices and inputs
recordr run Podcast --app com.spotify.client              # Spotify -> "Podcast" input
recordr run Call --app com.google.Chrome --device BuiltInMicrophoneDevice
recordr run Everything --system --mute                    # all system audio, silenced on speakers
```

The device exists until you press Ctrl-C. From a terminal, macOS asks for the permissions on behalf of your terminal app (Terminal, iTerm…), not recordr.

## Limits

- An app only appears once it has played sound. An app launched after you start a device isn't captured until you stop and start the device again.
- Input devices are added as extra channels. They aren't mixed into the stereo pair.
- There's no per-source volume and no channel mapping.
- It isn't notarized, so macOS asks you to allow it the first time (see Install). Builds are Apple Silicon only.
