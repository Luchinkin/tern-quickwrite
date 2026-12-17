//! A warm `omp --mode rpc` child: microphone capture + speech-to-text through the
//! Dictation sub-protocol, and requests through `prompt`. It is a full omp agent (tools,
//! memory, skills, MCP), so a request about the user's projects is researched first.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::os::windows::process::CommandExt;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};

use crate::{Config, Ev};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// omp's own clients allow 600 s: a cold start may download and load the speech model.
const DICTATION_TIMEOUT: Duration = Duration::from_secs(600);
/// Research (reading files, memory, the web) can take a while; Escape cancels sooner.
const PROMPT_TIMEOUT: Duration = Duration::from_secs(300);
const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);

/// Appended to omp's own system prompt, which keeps its tool and memory guidance.
const SYSTEM_PROMPT: &str = "This session serves a voice quick-write overlay: the user holds a shortcut \
anywhere on their computer and speaks a request, and your final message is inserted verbatim at their \
cursor. So the final message contains only the text to insert: no preamble, no quotes, no summary of what \
you did, and no markdown code fences unless the destination is markdown. When the request depends on facts \
you do not have (the user's projects and files, what you remember about their work, current information on \
the web), research them with your tools before answering; answer directly when it does not. For the user's \
past work, decisions and preferences, use `recall` first. This session is read-only: you may read anything \
and run commands that only inspect, but writing files, editing, deleting, committing, installing and other \
state changes are refused, so do not attempt them.";

/// `--config` overlay that makes the session read-only while keeping commands and MCP tools:
/// the tools that write are denied outright; commands that look like writes, and inline
/// interpreter code (`python -c`, `node -e`, `pwsh -Command`…), are refused by pattern (always
/// enforced); every other command, eval cell and MCP/browser call is first put to a judge
/// model. omp's default judge (TypeSafe) needs a paid account, so the overlay names a free
/// OpenRouter one; judge questions fail open when it is unavailable, the patterns never do.
const READ_ONLY_OVERLAY: &str = r#"tools:
  approval:
    edit: deny
    write: deny
    ast_edit: deny
    manage_skill: deny
    memory_edit: deny
    retain: deny
    learn: deny
    checkpoint: deny
    rewind: deny
    generate_image: deny
toolInterceptor:
  enabled: true
  rules:
    - tools: [bash]
      flags: i
      pattern: '\b(python[0-9.]*|py|node|bun|deno|ruby|perl|php)(\.exe)?\s+(-c|-e|-p|--eval|--print)\b|\b(pwsh|powershell)(\.exe)?\s[^|;&]*-(c|command|encodedcommand|ec)\b|\bcmd(\.exe)?\s+/[ck]\b|(^|[;&|(\s])(rm|rmdir|del|erase|rd|mv|move|ren|rename|cp|copy|xcopy|robocopy|mkdir|md|touch|tee|truncate|chmod|chown|ln|dd|mklink|attrib|icacls|takeown|shutdown)\s|\bsed\s+(-\w*i|--in-place)|(^|[^0-9&>=<-])>>?(?!\s*(&|/dev/null\b|nul\b|\$null\b))|\bgit\s+(commit|push|pull|reset|checkout|switch|merge|rebase|stash|clean|add|rm|mv|restore|apply|cherry-pick|revert|tag|init|clone|am|fetch|gc|prune)\b|\b(Remove-Item|Set-Content|Add-Content|Out-File|New-Item|Move-Item|Copy-Item|Rename-Item|Clear-Content|Set-ItemProperty|New-ItemProperty|Remove-ItemProperty|Stop-Process|Start-Process)\b|\b(npm|pnpm|yarn|bun|pip|pip3|uv|cargo|winget|choco|scoop)\s+(install|i|add|remove|rm|uninstall|update|upgrade|publish)\b|\breg\s+(add|delete|import)\b|\b(taskkill|sc)\s'
      message: "Blocked: quick write is read-only. This command would change files or state; use a read-only command, or answer from what you already know."
    - tools: [eval]
      pattern: '(^|[^.\w])write\(|\.write_(text|bytes)\(|\bopen\([^)\n]*,\s*[''"][wax]|\bBun\.write\(|\b(writeFile|appendFile|unlink|rmSync|rename|mkdir|copyFile)(Sync)?\(|\bos\.(remove|unlink|rename|replace|makedirs|mkdir|rmdir|system)\(|\bshutil\.|\bsubprocess\.|\bsh\(|\$`'
      message: "Blocked: quick write is read-only. Do not write, move or delete files or run shell commands from eval; read with the read, grep and find tools."
    - tools: [bash, eval, browser, computer, github, gitlab, dsm, task, "mcp__*"]
      question: "Would this tool call create, modify, move or delete any file or folder, change a git repository, install or remove software, change system or application settings, send input to other programs, or change anything in an external service or account? Answer no when it only reads, lists, searches, inspects or queries."
      message: "Blocked: quick write is read-only. This call would change something; use a read-only approach, or answer from what you already know."
modelRoles:
  judge: "openrouter/~perplexity/pplx-decider-flash-latest:free"
"#;

/// Writes the read-only overlay where omp can load it.
fn read_only_overlay() -> std::io::Result<std::path::PathBuf> {
    let dir = std::env::temp_dir().join("tern-quickwrite");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("omp-read-only.yml");
    std::fs::write(&path, READ_ONLY_OVERLAY)?;
    Ok(path)
}

/// `{"models":[{"s": selector, "n": name}, …]}` for every chat model that takes images
/// (asking sends a screenshot), sorted by selector.
pub fn list_vision_models(omp: &str) -> Result<String, String> {
    let out = Command::new(omp)
        .args(["models", "--json"])
        .current_dir(std::env::temp_dir())
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("could not run `{omp} models --json`: {e}"))?;
    let catalog: Value =
        serde_json::from_slice(&out.stdout).map_err(|e| format!("`{omp} models --json` printed no catalog: {e}"))?;
    let mut models: Vec<Value> = catalog["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|m| m["kind"] == "chat" && m["input"].as_array().is_some_and(|i| i.iter().any(|k| k == "image")))
        .filter_map(|m| {
            let selector = m["selector"].as_str()?;
            Some(json!({ "s": selector, "n": m["name"].as_str().unwrap_or(selector) }))
        })
        .collect();
    models.sort_by(|a, b| a["s"].as_str().cmp(&b["s"].as_str()));
    Ok(json!({ "models": models }).to_string())
}

type Waiters = Mutex<HashMap<String, Sender<Value>>>;

pub struct Omp {
    stdin: Arc<Mutex<ChildStdin>>,
    _child: Child,
    responses: Arc<Waiters>,
    results: Arc<Waiters>,
    /// Text of the latest assistant `message_end`.
    last_text: Arc<Mutex<Option<String>>>,
    /// Display name of the session model, once `get_state` answered.
    model: Mutex<Option<String>>,
    next_id: AtomicU64,
    /// One completion at a time: each clears the context first.
    completion: Mutex<()>,
}

impl Omp {
    pub fn spawn(cfg: &Config, tx: Sender<Ev>) -> std::io::Result<Arc<Omp>> {
        // Without the overlay the agent could write: refuse to start rather than run unguarded.
        let overlay = read_only_overlay()?;
        let mut child = Command::new(&cfg.omp)
            .args([
                "--mode",
                "rpc",
                "--no-session",
                "--no-title",
                "--thinking",
                "off",
                "--model",
                &cfg.model,
                "--append-system-prompt",
                SYSTEM_PROMPT,
            ])
            .arg("--config")
            .arg(&overlay)
            .current_dir(std::env::temp_dir())
            // Every request starts from a cleared context, and Hindsight's automatic recall would run
            // on each fresh context, delaying every request before the model starts. The `recall` and
            // `reflect` tools stay available for requests that need memory. Voice snippets are
            // not worth retaining either.
            .env("HINDSIGHT_AUTO_RECALL", "false")
            .env("HINDSIGHT_AUTO_RETAIN", "false")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()?;
        crate::win::kill_with_this_process(&child);

        let stdin = Arc::new(Mutex::new(child.stdin.take().expect("piped stdin")));
        let stdout = child.stdout.take().expect("piped stdout");
        let responses: Arc<Waiters> = Arc::default();
        let results: Arc<Waiters> = Arc::default();
        let last_text: Arc<Mutex<Option<String>>> = Arc::default();

        let reader = Reader {
            stdin: stdin.clone(),
            responses: responses.clone(),
            results: results.clone(),
            last_text: last_text.clone(),
            tx: tx.clone(),
        };
        std::thread::Builder::new().name("omp-reader".into()).spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                let Ok(frame) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                reader.route(&frame);
            }
            let _ = reader.tx.send(Ev::OmpExited);
        })?;

        let omp = Arc::new(Omp {
            stdin,
            _child: child,
            responses,
            results,
            last_text,
            model: Mutex::new(None),
            next_id: AtomicU64::new(1),
            completion: Mutex::new(()),
        });
        let probe = omp.clone();
        std::thread::spawn(move || {
            if let Ok(state) = probe.call(json!({ "type": "get_state" }), Duration::from_secs(120)) {
                let model = &state["model"];
                let name = model["name"].as_str().or(model["id"].as_str()).map(str::to_owned);
                *probe.model.lock().unwrap() = name;
            }
        });
        Ok(omp)
    }

    /// The session model's display name ("Claude Haiku 5.5"), once known.
    pub fn model_name(&self) -> Option<String> {
        self.model.lock().unwrap().clone()
    }

    fn id(&self) -> String {
        format!("qw{}", self.next_id.fetch_add(1, Ordering::Relaxed))
    }

    fn write(&self, frame: &Value) -> Result<(), String> {
        write_frame(&self.stdin, frame)
    }

    /// Sends a command and waits for its response; returns its `data`.
    fn call(&self, mut cmd: Value, timeout: Duration) -> Result<Value, String> {
        let id = self.id();
        cmd["id"] = json!(id);
        self.call_with_id(&id, cmd, timeout)
    }

    fn call_with_id(&self, id: &str, cmd: Value, timeout: Duration) -> Result<Value, String> {
        let (tx, rx) = mpsc::channel();
        self.responses.lock().unwrap().insert(id.to_owned(), tx);
        if let Err(e) = self.write(&cmd) {
            self.responses.lock().unwrap().remove(id);
            return Err(e);
        }
        let resp = rx.recv_timeout(timeout).map_err(|_| {
            self.responses.lock().unwrap().remove(id);
            format!("omp did not answer {}", cmd["type"])
        })?;
        if resp["success"].as_bool() == Some(true) {
            Ok(resp["data"].clone())
        } else {
            Err(resp["error"].as_str().unwrap_or("omp command failed").to_owned())
        }
    }

    pub fn dictation_start(&self, capture_id: &str) -> Result<(), String> {
        self.call(
            json!({ "type": "dictation_start", "captureId": capture_id }),
            DICTATION_TIMEOUT,
        )
        .map(drop)
    }

    /// Stops the microphone and returns the flushed transcript.
    pub fn dictation_stop(&self) -> Result<String, String> {
        let data = self.call(json!({ "type": "dictation_stop" }), DICTATION_TIMEOUT)?;
        Ok(data["text"].as_str().unwrap_or_default().trim().to_owned())
    }

    /// Stops the running request; its `complete` call then fails.
    pub fn abort(&self) {
        let _ = self.write(&json!({ "type": "abort" }));
    }

    /// Runs one prompt (with an optional base64 JPEG) in a cleared conversation and returns
    /// the assistant's final text.
    pub fn complete(&self, message: &str, jpeg_base64: Option<String>) -> Result<String, String> {
        let _turn = self.completion.lock().unwrap();
        self.call(json!({ "type": "clear_context" }), COMMAND_TIMEOUT)?;
        *self.last_text.lock().unwrap() = None;

        let id = self.id();
        let (tx, done) = mpsc::channel();
        self.results.lock().unwrap().insert(id.clone(), tx);
        let mut prompt = json!({ "id": id, "type": "prompt", "message": message });
        if let Some(data) = jpeg_base64 {
            prompt["images"] = json!([{ "type": "image", "mimeType": "image/jpeg", "data": data }]);
        }
        let ack = match self.call_with_id(&id, prompt, COMMAND_TIMEOUT) {
            Ok(ack) => ack,
            Err(e) => {
                self.results.lock().unwrap().remove(&id);
                return Err(e);
            }
        };
        if ack["agentInvoked"].as_bool() != Some(false) {
            let result = done.recv_timeout(PROMPT_TIMEOUT).map_err(|_| {
                self.results.lock().unwrap().remove(&id);
                self.abort();
                "it took too long".to_owned()
            })?;
            if result["status"].as_str() != Some("completed") {
                return Err(result["error"].as_str().unwrap_or("the request was stopped").to_owned());
            }
        }
        self.results.lock().unwrap().remove(&id);
        let text = self.last_text.lock().unwrap().take().unwrap_or_default();
        let text = strip_fences(text.trim());
        if text.is_empty() {
            Err("the model returned nothing".into())
        } else {
            Ok(text.to_owned())
        }
    }
}

fn write_frame(stdin: &Mutex<ChildStdin>, frame: &Value) -> Result<(), String> {
    let mut line = frame.to_string();
    line.push('\n');
    let mut stdin = stdin.lock().unwrap();
    stdin
        .write_all(line.as_bytes())
        .and_then(|_| stdin.flush())
        .map_err(|e| format!("omp stdin: {e}"))
}

struct Reader {
    stdin: Arc<Mutex<ChildStdin>>,
    responses: Arc<Waiters>,
    results: Arc<Waiters>,
    last_text: Arc<Mutex<Option<String>>>,
    tx: Sender<Ev>,
}

impl Reader {
    fn route(&self, frame: &Value) {
        match frame["type"].as_str().unwrap_or_default() {
            "response" => {
                if let Some(waiter) = frame["id"]
                    .as_str()
                    .and_then(|id| self.responses.lock().unwrap().remove(id))
                {
                    let _ = waiter.send(frame.clone());
                }
            }
            "prompt_result" => {
                if let Some(waiter) = frame["id"]
                    .as_str()
                    .and_then(|id| self.results.lock().unwrap().remove(id))
                {
                    let _ = waiter.send(frame.clone());
                }
            }
            "message_end" if frame["message"]["role"] == "assistant" => {
                let text: String = frame["message"]["content"]
                    .as_array()
                    .map(|parts| {
                        parts
                            .iter()
                            .filter(|p| p["type"] == "text")
                            .filter_map(|p| p["text"].as_str())
                            .collect()
                    })
                    .unwrap_or_default();
                *self.last_text.lock().unwrap() = Some(text);
            }
            "tool_execution_start" => {
                let label = activity(frame["toolName"].as_str().unwrap_or_default(), &frame["args"]);
                let _ = self.tx.send(Ev::Activity(label));
            }
            "dictation_transcript" => {
                let _ = self.tx.send(Ev::Preview {
                    capture_id: frame["captureId"].as_str().unwrap_or_default().to_owned(),
                    text: frame["text"].as_str().unwrap_or_default().to_owned(),
                });
            }
            // Nobody is there to answer a dialog (a tool approval, an `ask`): decline it at
            // once instead of letting the request hang. Presentation-only requests need no answer.
            "extension_ui_request" => {
                let method = frame["method"].as_str().unwrap_or_default();
                if matches!(method, "select" | "confirm" | "input" | "editor" | "ask" | "form") {
                    let id = frame["id"].clone();
                    let _ = write_frame(
                        &self.stdin,
                        &json!({ "type": "extension_ui_response", "id": id, "cancelled": true }),
                    );
                }
            }
            _ => {}
        }
    }
}

/// What the overlay says while a tool runs.
fn activity(tool: &str, args: &Value) -> String {
    let arg = |k: &str| args[k].as_str().unwrap_or_default();
    let short = |s: &str, max: usize| {
        if s.chars().count() <= max {
            s.to_owned()
        } else {
            format!("{}…", s.chars().take(max).collect::<String>())
        }
    };
    match tool {
        "read" => {
            let path = arg("path");
            if path.starts_with("http") {
                format!("Reading {}", short(path.split('/').nth(2).unwrap_or(path), 40))
            } else {
                let name = path
                    .trim_end_matches(['/', '\\'])
                    .rsplit(['/', '\\'])
                    .next()
                    .unwrap_or(path);
                format!("Reading {}", short(name.split(':').next().unwrap_or(name), 40))
            }
        }
        "grep" => format!("Searching for “{}”", short(arg("pattern"), 32)),
        "find" | "glob" | "ast_grep" => "Looking through files".into(),
        "recall" | "reflect" => "Checking memory".into(),
        "web_search" => format!("Searching the web for “{}”", short(arg("query"), 28)),
        "bash" | "eval" => "Running a command".into(),
        "lsp" => "Checking the code".into(),
        "task" => "Researching in parallel".into(),
        "" => "Researching".into(),
        other => format!("Using {}", short(other, 32)),
    }
}

/// Models sometimes wrap a command in a fence despite the instructions.
fn strip_fences(text: &str) -> &str {
    let Some(rest) = text.strip_prefix("```") else {
        return text;
    };
    let Some(body) = rest.strip_suffix("```") else {
        return text;
    };
    // Drop the language tag line.
    body.split_once('\n').map_or(body, |(_, b)| b).trim()
}
