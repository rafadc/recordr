//! Live transcript of a recording, in the system language. The recorder's writer thread feeds
//! it the same frames it encodes; results land in a shared `Text` the GUI shows.
//! macOS 26+: SpeechAnalyzer (swift/Transcriber.swift, linked by build.rs), word by word with
//! volatile vs final text. Older macOS: SFSpeechRecognizer (`Legacy`), on-device when possible.

use std::{
    ffi::{CStr, c_char, c_void},
    ptr::NonNull,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use block2::RcBlock;
use objc2::{AnyThread, rc::Retained};
use objc2_avf_audio::{AVAudioFormat, AVAudioPCMBuffer};
use objc2_foundation::NSError;
use objc2_speech::{
    SFSpeechAudioBufferRecognitionRequest, SFSpeechRecognitionResult, SFSpeechRecognitionTask,
    SFSpeechRecognizer, SFSpeechRecognizerAuthorizationStatus,
};

pub type Transcript = Arc<Mutex<Text>>;

#[derive(Default)]
pub struct Text {
    done: String,          // final: never changes again; what analysis should read
    partial: String,       // volatile: the current best guess, still changing
    restart: bool,         // the request ended: the feeder starts a new one
    error: Option<String>, // the last failure, shown only while there's no text
}

impl Text {
    /// Everything heard so far, plus the error if nothing was.
    pub fn show(&self) -> String {
        let s = format!("{} {}", self.done, self.partial).trim().to_string();
        match &self.error {
            Some(e) if s.is_empty() => e.clone(),
            _ => s,
        }
    }

    /// The final text so far.
    pub fn done(&self) -> &str {
        &self.done
    }

    /// A SpeechAnalyzer callback (kinds as in swift/Transcriber.swift).
    fn apply(&mut self, kind: i32, s: String) {
        match kind {
            0 => self.partial = s,
            1 => {
                self.partial = s;
                self.commit();
            }
            _ => self.error = Some(s).filter(|s| !s.is_empty()),
        }
    }

    fn commit(&mut self) {
        let p = std::mem::take(&mut self.partial);
        let p = p.trim();
        if !p.is_empty() {
            self.done = format!("{} {p}", self.done).trim_start().to_string();
        }
    }

    fn update(&mut self, s: String, last: bool) {
        // ponytail: after a pause, on-device recognition sometimes drops what it had and starts
        // over without saying so; a guess that no longer starts like the old one means that.
        let first = |t: &str| t.split_whitespace().next().unwrap_or("").to_string();
        if !self.partial.is_empty() && first(&s) != first(&self.partial) {
            self.commit();
        }
        self.partial = s;
        if last {
            self.commit();
            self.restart = true;
        }
    }
}

unsafe extern "C" {
    fn rt_start(
        rate: f64,
        lang: *const c_char,
        ctx: *const c_void,
        cb: extern "C" fn(*const c_void, i32, *const c_char),
    ) -> *mut c_void;
    fn rt_feed(h: *mut c_void, p: *const f32, n: isize);
    fn rt_finish(h: *mut c_void);
}

/// Owns one `Transcript` reference until Swift says it's done (kind 3).
extern "C" fn on_result(ctx: *const c_void, kind: i32, s: *const c_char) {
    let text = ctx.cast::<Mutex<Text>>();
    if kind == 3 {
        drop(unsafe { Arc::from_raw(text) });
        return;
    }
    let s = unsafe { CStr::from_ptr(s) }.to_string_lossy().into_owned();
    unsafe { &*text }.lock().unwrap().apply(kind, s);
}

pub enum Transcriber {
    Analyzer(NonNull<c_void>),
    Legacy(Legacy),
}

impl Transcriber {
    /// None (with the reason in `text`) when no recognizer works here.
    /// `lang` is a locale id like "es-ES"; "" = the system language.
    pub fn new(rate: f64, lang: &str, text: Transcript) -> Option<Self> {
        let ctx = Arc::into_raw(text.clone()).cast::<c_void>();
        let lang = std::ffi::CString::new(lang).unwrap_or_default();
        match NonNull::new(unsafe { rt_start(rate, lang.as_ptr(), ctx, on_result) }) {
            Some(h) => Some(Transcriber::Analyzer(h)),
            None => {
                drop(unsafe { Arc::from_raw(ctx.cast::<Mutex<Text>>()) });
                // ponytail: the fallback ignores `lang` and uses the system language.
                Legacy::new(rate, text).map(Transcriber::Legacy)
            }
        }
    }

    /// Interleaved stereo frames, as the recorder gets them.
    pub fn feed(&mut self, stereo: &[f32]) {
        match self {
            Transcriber::Analyzer(h) => {
                let mono: Vec<f32> = stereo
                    .chunks_exact(2)
                    .map(|f| (f[0] + f[1]) * 0.5)
                    .collect();
                unsafe { rt_feed(h.as_ptr(), mono.as_ptr(), mono.len() as isize) };
            }
            Transcriber::Legacy(l) => l.feed(stereo),
        }
    }
}

impl Drop for Transcriber {
    /// The rest is finalized in the background and still lands in `text`.
    fn drop(&mut self) {
        if let Transcriber::Analyzer(h) = self {
            unsafe { rt_finish(h.as_ptr()) };
        }
    }
}

pub struct Legacy {
    rec: Retained<SFSpeechRecognizer>,
    format: Retained<AVAudioFormat>,
    req: Retained<SFSpeechAudioBufferRecognitionRequest>,
    _task: Retained<SFSpeechRecognitionTask>,
    text: Transcript,
    started: Instant,
}

impl Legacy {
    fn new(rate: f64, text: Transcript) -> Option<Self> {
        let fail = |e: &str| {
            text.lock().unwrap().error = Some(e.into());
            None
        };
        unsafe {
            match SFSpeechRecognizer::authorizationStatus() {
                SFSpeechRecognizerAuthorizationStatus::Denied
                | SFSpeechRecognizerAuthorizationStatus::Restricted => {
                    return fail(
                        "Live transcript needs the Speech Recognition permission (System Settings → Privacy & Security).",
                    );
                }
                SFSpeechRecognizerAuthorizationStatus::NotDetermined => {
                    // The prompt is async: the first requests fail until it's answered, then restart.
                    SFSpeechRecognizer::requestAuthorization(&RcBlock::new(|_| {}));
                }
                _ => {}
            }
            let Some(rec) = SFSpeechRecognizer::init(SFSpeechRecognizer::alloc()) else {
                return fail("Speech recognition doesn't support the system language.");
            };
            let format = AVAudioFormat::initStandardFormatWithSampleRate_channels(
                AVAudioFormat::alloc(),
                rate,
                1,
            )?;
            let (req, task) = start(&rec, &text);
            Some(Legacy {
                rec,
                format,
                req,
                _task: task,
                text,
                started: Instant::now(),
            })
        }
    }

    // ponytail: one AVAudioPCMBuffer per IOProc chunk; pool them if it shows up in a profile.
    fn feed(&mut self, stereo: &[f32]) {
        // A failing request (no permission yet) ends at once: restart at most every 2 s.
        let restart = self.started.elapsed() >= Duration::from_secs(2)
            && std::mem::take(&mut self.text.lock().unwrap().restart);
        if restart {
            unsafe { self.req.endAudio() };
            (self.req, self._task) = unsafe { start(&self.rec, &self.text) };
            self.started = Instant::now();
        }
        let frames = stereo.len() / 2;
        unsafe {
            let Some(buf) = AVAudioPCMBuffer::initWithPCMFormat_frameCapacity(
                AVAudioPCMBuffer::alloc(),
                &self.format,
                frames as u32,
            ) else {
                return;
            };
            let out = std::slice::from_raw_parts_mut((*buf.floatChannelData()).as_ptr(), frames);
            for (o, f) in out.iter_mut().zip(stereo.chunks_exact(2)) {
                *o = (f[0] + f[1]) * 0.5;
            }
            buf.setFrameLength(frames as u32);
            self.req.appendAudioPCMBuffer(&buf);
        }
    }
}

impl Drop for Legacy {
    /// The task keeps itself alive and delivers the final result into `text` shortly after.
    fn drop(&mut self) {
        unsafe { self.req.endAudio() };
    }
}

unsafe fn start(
    rec: &SFSpeechRecognizer,
    text: &Transcript,
) -> (
    Retained<SFSpeechAudioBufferRecognitionRequest>,
    Retained<SFSpeechRecognitionTask>,
) {
    let req = unsafe { SFSpeechAudioBufferRecognitionRequest::new() };
    unsafe {
        req.setShouldReportPartialResults(true);
        req.setAddsPunctuation(true);
        // Keep meeting audio on the Mac when the language allows it.
        req.setRequiresOnDeviceRecognition(rec.supportsOnDeviceRecognition());
    }
    let t = text.clone();
    let handler = RcBlock::new(
        move |res: *mut SFSpeechRecognitionResult, err: *mut NSError| {
            let mut t = t.lock().unwrap();
            if let Some(res) = unsafe { res.as_ref() } {
                let s = unsafe { res.bestTranscription().formattedString() }.to_string();
                t.update(s, unsafe { res.isFinal() });
                t.error = None;
            } else if let Some(e) = unsafe { err.as_ref() } {
                t.error = Some(format!("Transcript: {}", e.localizedDescription()));
                t.update(String::new(), true);
            }
        },
    );
    let task = unsafe { rec.recognitionTaskWithRequest_resultHandler(&req, &handler) };
    (req, task)
}

#[test]
fn keeps_text_across_restarts() {
    let mut t = Text::default();
    t.update("hola".into(), false);
    t.update("hola que tal".into(), false);
    t.update("bien".into(), false); // silent restart after a pause
    t.update("bien gracias.".into(), true);
    t.update("adiós".into(), false);
    assert_eq!(t.show(), "hola que tal bien gracias. adiós");
    assert!(t.restart);
}

#[test]
fn volatile_then_final() {
    let mut t = Text::default();
    t.apply(2, "Downloading…".into());
    assert_eq!(t.show(), "Downloading…");
    t.apply(2, "".into());
    t.apply(0, "hola".into());
    t.apply(0, "hola qué".into());
    t.apply(1, " Hola, ¿qué tal?".into());
    t.apply(0, "bien".into());
    assert_eq!(t.done(), "Hola, ¿qué tal?");
    assert_eq!(t.show(), "Hola, ¿qué tal? bien");
}

/// Real speech through SpeechAnalyzer: `say` a sentence, feed it in IOProc-sized chunks.
#[test]
#[ignore] // needs macOS 26 and may download a speech model; `cargo test -- --ignored`
fn transcribes_speech() {
    let dir = std::env::temp_dir();
    let (aiff, raw) = (dir.join("recordr-say.aiff"), dir.join("recordr-say.caf"));
    let run = |cmd: &str, args: &[&str]| {
        assert!(
            std::process::Command::new(cmd)
                .args(args)
                .status()
                .unwrap()
                .success()
        )
    };
    let sentence =
        "Hola, esto es una prueba de transcripción en directo para la reunión de mañana.";
    run(
        "say",
        &["-v", "Mónica", "-o", aiff.to_str().unwrap(), sentence],
    );
    run(
        "afconvert",
        &[
            "-f",
            "caff",
            "-d",
            "LEF32@48000",
            "-c",
            "1",
            aiff.to_str().unwrap(),
            raw.to_str().unwrap(),
        ],
    );
    let bytes = std::fs::read(&raw).unwrap();
    // ponytail: skip the CAF header by taking the trailing whole samples; a few bytes of noise at most.
    let samples: Vec<f32> = bytes[bytes.len() % 4..]
        .chunks_exact(4)
        .skip(1024)
        .map(|b| f32::from_le_bytes(b.try_into().unwrap()))
        .collect();
    let text = Transcript::default();
    let mut t = Transcriber::new(48000.0, "es-ES", text.clone()).unwrap();
    assert!(matches!(t, Transcriber::Analyzer(_)));
    let (mut volatile, mut last) = (0, String::new());
    for chunk in samples
        .chunks(512)
        .chain(std::iter::repeat_n(&[0f32; 512][..], 200))
    {
        let stereo: Vec<f32> = chunk.iter().flat_map(|&v| [v, v]).collect();
        t.feed(&stereo);
        std::thread::sleep(Duration::from_micros(10_667)); // real time
        let p = text.lock().unwrap().partial.clone();
        if !p.is_empty() && p != last {
            eprintln!("  volatile: {p}");
            volatile += 1;
            last = p;
        }
    }
    drop(t);
    for _ in 0..100 {
        if Arc::strong_count(&text) == 1 {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let t = text.lock().unwrap();
    eprintln!(
        "final: {:?} / error: {:?} / volatile frames: {volatile}",
        t.done, t.error
    );
    assert!(
        t.done.to_lowercase().contains("reunión de mañana"),
        "{:?} {:?}",
        t.done,
        t.error
    );
    assert!(volatile > 2, "no word-by-word results");
}
