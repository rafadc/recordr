//! Live meeting notes: every so often, send the final transcript so far to an LLM and show
//! (1) key ideas + assigned tasks (as JSON), refreshed often, and (2) a running summary, refreshed less often.
//! Any OpenAI-compatible chat API works (Ollama Cloud, local Ollama, OpenAI…). Like speakr.rs it
//! runs the system `curl`, with the API key and the request going in through stdin, never argv.

use std::{
    io::Write,
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};

pub const KEYCHAIN_SERVICE: &str = "recordr.llm";

#[derive(Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub enum Provider {
    #[default]
    OllamaCloud,
    Ollama,
    OpenAi,
    Custom,
}

impl Provider {
    pub const ALL: [Provider; 4] = [Self::OllamaCloud, Self::Ollama, Self::OpenAi, Self::Custom];

    pub fn name(self) -> &'static str {
        match self {
            Self::OllamaCloud => "Ollama Cloud",
            Self::Ollama => "Ollama (local)",
            Self::OpenAi => "OpenAI",
            Self::Custom => "Other (OpenAI-compatible)",
        }
    }

    /// (server, model) to start from; both stay editable.
    pub fn defaults(self) -> (&'static str, &'static str) {
        match self {
            Self::OllamaCloud => ("https://ollama.com/v1", "deepseek-v4-flash"),
            Self::Ollama => ("http://localhost:11434/v1", "gpt-oss:20b"),
            Self::OpenAi => ("https://api.openai.com/v1", "gpt-4.1-mini"),
            Self::Custom => ("", ""),
        }
    }

    pub fn needs_key(self) -> bool {
        self != Self::Ollama
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct LlmSettings {
    pub enabled: bool,
    pub provider: Provider,
    pub server: String,
    pub model: String,
}

impl Default for LlmSettings {
    fn default() -> Self {
        let p = Provider::OllamaCloud;
        let (server, model) = p.defaults();
        LlmSettings {
            enabled: false,
            provider: p,
            server: server.into(),
            model: model.into(),
        }
    }
}

// ponytail: fixed cadence, whole transcript each time (an hour is ~15k tokens); summarize
// incrementally if meetings get long enough to hit the model's context.
const POINTS_EVERY: Duration = Duration::from_secs(20);
const SUMMARY_EVERY: Duration = Duration::from_secs(90);

const POINTS_PROMPT: &str = "You take live notes during a meeting. You get its transcript so far \
(automatic speech recognition: expect mistakes, no speaker names). Reply with only a JSON object, \
no markdown fences, no preamble, written in the language of the transcript:\n\
{\"key_ideas\": [\"one short line per key idea, decision or topic, in order\"], \
\"tasks\": [{\"who\": \"who took or was given it, '?' if unclear\", \"what\": \"the task\", \
\"when\": \"deadline if said, else empty\"}]}\n\
Use empty lists when there is nothing yet. Stick to what was said.";

const SUMMARY_PROMPT: &str = "You write the running summary of a meeting from its transcript so \
far (automatic speech recognition: expect mistakes, no speaker names). Reply in the language of \
the transcript, in plain text, no markdown, no preamble: a few short paragraphs covering what was \
discussed, the decisions taken and open questions. Stick to what was said.";

/// Key ideas and tasks, parsed from the `points` note's JSON reply.
#[derive(Default, Deserialize)]
#[serde(default)]
pub struct Points {
    pub key_ideas: Vec<String>,
    pub tasks: Vec<Task>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct Task {
    pub who: String,
    pub what: String,
    pub when: String,
}

impl Points {
    /// Models sometimes wrap the JSON in fences or prose: take the outermost `{…}`.
    pub fn parse(reply: &str) -> Option<Points> {
        let (a, b) = (reply.find('{')?, reply.rfind('}')?);
        serde_json::from_str(reply.get(a..=b)?).ok()
    }
}

/// Which of `now` weren't in `prev`. Every reply rewrites the whole list, so compare loosely
/// (case and surrounding spaces ignored).
// ponytail: exact match; a reworded idea counts as new. Fuzzy matching if that gets noisy.
pub fn fresh<'a>(prev: impl IntoIterator<Item = &'a str>, now: &[&str]) -> Vec<bool> {
    let key = |s: &str| s.trim().to_lowercase();
    let prev: Vec<String> = prev.into_iter().map(key).collect();
    now.iter().map(|s| !prev.contains(&key(s))).collect()
}

/// Is a task's `who` the user? Matches the first word of their name, whole words only, any case.
pub fn is_mine(who: &str, user: &str) -> bool {
    let Some(first) = user.split_whitespace().next() else {
        return false;
    };
    let first = first.to_lowercase();
    who.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .any(|w| w == first)
}

/// One request in flight on a background thread.
struct Job(Arc<Mutex<Option<Result<String, String>>>>);

impl Job {
    fn start(s: &LlmSettings, key: &str, system: &str, transcript: &str) -> Job {
        let slot = Arc::new(Mutex::new(None));
        let out = slot.clone();
        let (url, key) = (
            format!("{}/chat/completions", s.server.trim().trim_end_matches('/')),
            key.to_string(),
        );
        let body = serde_json::json!({
            "model": s.model.trim(),
            "messages": [
                {"role": "system", "content": system},
                {"role": "user", "content": transcript},
            ],
            "stream": false,
        })
        .to_string();
        std::thread::spawn(move || {
            *out.lock().unwrap() = Some(chat(&url, &key, &body));
        });
        Job(slot)
    }

    fn take(&self) -> Option<Result<String, String>> {
        self.0.lock().unwrap().take()
    }
}

/// POST `body` to `url`; the reply's first message.
fn chat(url: &str, key: &str, body: &str) -> Result<String, String> {
    let mut child = Command::new("/usr/bin/curl")
        .args([
            "-sS",
            "--fail-with-body",
            "--max-time",
            "120",
            "-K",
            "-",
            url,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("curl: {e}"))?;
    let mut config = String::from("header = \"Content-Type: application/json\"\n");
    let key = key.trim().replace(['"', '\\', '\n'], "");
    if !key.is_empty() {
        config += &format!("header = \"Authorization: Bearer {key}\"\n");
    }
    config += &format!("data-binary = \"{}\"\n", quote(body));
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(config.as_bytes());
    }
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&out.stdout);
    if !out.status.success() {
        // OpenAI-style APIs (and LiteLLM) explain the failure in error.message; else curl's own error.
        let api = serde_json::from_str::<serde_json::Value>(&text).ok();
        let msg = match api.as_ref().and_then(|v| v["error"]["message"].as_str()) {
            Some(m) => m.to_string(),
            None => format!(
                "{} {}",
                String::from_utf8_lossy(&out.stderr).trim(),
                text.trim()
            ),
        };
        return Err(msg.trim().chars().take(300).collect());
    }
    let v: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| format!("bad reply: {e}"))?;
    v["choices"][0]["message"]["content"]
        .as_str()
        .map(|s| s.trim().to_string())
        .ok_or_else(|| format!("bad reply: {}", text.chars().take(200).collect::<String>()))
}

/// A string inside double quotes in a curl config file (compact JSON has no raw newlines).
fn quote(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// One kind of note, refreshed when the transcript has grown and `every` has passed.
#[derive(Default)]
pub struct Note {
    pub text: String,
    pub prev: String, // the reply before `text`: what's new is in `text` but not here
    pub error: Option<String>,
    job: Option<Job>,
    sent: Option<(Instant, usize)>, // when, and the transcript length then
}

impl Note {
    /// True while there's something left to do (keep ticking).
    fn tick(
        &mut self,
        every: Duration,
        prompt: &str,
        s: &LlmSettings,
        key: &str,
        transcript: &str,
    ) -> bool {
        if let Some(r) = self.job.as_ref().and_then(Job::take) {
            self.job = None;
            match r {
                Ok(t) => {
                    self.prev = std::mem::replace(&mut self.text, t);
                    self.error = None;
                }
                Err(e) => self.error = Some(e),
            }
        }
        let stale = self.sent.is_none_or(|(_, len)| transcript.len() > len);
        if self.job.is_none() && stale && !transcript.trim().is_empty() {
            if self.sent.is_none_or(|(at, _)| at.elapsed() >= every) {
                self.job = Some(Job::start(s, key, prompt, transcript));
                self.sent = Some((Instant::now(), transcript.len()));
            }
        }
        self.job.is_some() || stale
    }
}

#[derive(Default)]
pub struct Notes {
    pub points: Note,
    pub summary: Note,
}

impl Notes {
    /// Call often (every frame is fine). True while it needs more calls.
    pub fn tick(&mut self, s: &LlmSettings, key: &str, transcript: &str) -> bool {
        let a = self
            .points
            .tick(POINTS_EVERY, POINTS_PROMPT, s, key, transcript);
        let b = self
            .summary
            .tick(SUMMARY_EVERY, SUMMARY_PROMPT, s, key, transcript);
        a || b
    }
}

#[test]
fn chat_roundtrip() {
    // A one-shot fake server: check what curl sent, answer like an OpenAI-compatible API.
    use std::io::{BufRead, BufReader, Read};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (mut sock, _) = listener.accept().unwrap();
        let mut r = BufReader::new(sock.try_clone().unwrap());
        let (mut len, mut auth) = (0, String::new());
        loop {
            let mut line = String::new();
            r.read_line(&mut line).unwrap();
            let l = line.to_lowercase();
            if let Some(v) = l.strip_prefix("content-length:") {
                len = v.trim().parse().unwrap();
            }
            if l.starts_with("authorization:") {
                auth = line.trim().to_string();
            }
            if line == "\r\n" {
                break;
            }
        }
        let mut body = vec![0; len];
        r.read_exact(&mut body).unwrap();
        let req: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let reply = serde_json::json!({"choices": [{"message": {"content": format!(" {} ", req["messages"][1]["content"].as_str().unwrap())}}]}).to_string();
        write!(
            sock,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{reply}",
            reply.len()
        )
        .unwrap();
        (auth, req["model"].as_str().unwrap().to_string())
    });
    let s = LlmSettings {
        enabled: true,
        provider: Provider::Custom,
        server: format!("http://127.0.0.1:{port}/v1/"),
        model: "m".into(),
    };
    let transcript = "Dijo \"hola\" y C:\\ruta\nnueva línea ✓";
    let job = Job::start(&s, "sk-1", "sys", transcript);
    let got = loop {
        if let Some(r) = job.take() {
            break r;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(got.unwrap(), transcript); // came back intact, trimmed
    assert_eq!(
        server.join().unwrap(),
        ("Authorization: Bearer sk-1".into(), "m".into())
    );
}

#[test]
fn parses_points() {
    let p = Points::parse("```json\n{\"key_ideas\": [\"Budget\"], \"tasks\": [{\"who\": \"Ana\", \"what\": \"Send it\"}]}\n```").unwrap();
    assert_eq!(p.key_ideas, ["Budget"]);
    assert_eq!(
        (p.tasks[0].who.as_str(), p.tasks[0].when.as_str()),
        ("Ana", "")
    );
    assert!(Points::parse("no json").is_none());
}

#[test]
fn spots_new_items_and_my_tasks() {
    let prev = ["Budget is 10k", "Launch in May"];
    assert_eq!(
        fresh(
            prev,
            &["launch in may ", "Hire two people", "Budget is 10k"]
        ),
        [false, true, false]
    );
    assert_eq!(fresh([], &["a"]), [true]);
    assert!(is_mine("Robin", "Robin Example"));
    assert!(is_mine("robin y Marta", "Robin"));
    assert!(!is_mine("Robinson", "Robin"));
    assert!(!is_mine("?", ""));
}
