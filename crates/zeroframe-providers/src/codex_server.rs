//! One signed-in `codex app-server` that stays open for as long as its provider does.
//!
//! `codex exec` starts Codex anew for every request, with every tool server the user configured, and
//! hands over the answer only when it is complete. The app server is started once, without tools,
//! and streams its answers. Every request gets a thread of its own, so none sees another's.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

use crate::cli_bridge::spawn_base;
use crate::http::tokio_stream_from_rx;
use crate::{ProviderError, Result, TextStream};

/// Time for anything but the model's answer.
const REPLY: Duration = Duration::from_secs(30);
const ANSWER: Duration = Duration::from_secs(180);

pub(crate) fn failed(detail: impl Into<String>) -> ProviderError {
    ProviderError::CliFailed { program: "codex".into(), detail: detail.into() }
}

/// How long Codex thinks: little for a quick tester, more for a reviewer, or what
/// `ZEROFRAME_CODEX_EFFORT` says for both.
pub(crate) fn effort(thorough: bool) -> String {
    std::env::var("ZEROFRAME_CODEX_EFFORT")
        .map(|v| v.trim().to_ascii_lowercase())
        .ok()
        .filter(|v| !v.is_empty() && v.chars().all(|c| c.is_ascii_alphabetic()))
        .unwrap_or_else(|| if thorough { "medium" } else { "low" }.into())
}

/// What the server says about one thread.
enum Note {
    /// A message begins; commentary is not part of the answer.
    Message { id: String, commentary: bool },
    Delta { id: String, text: String },
    /// A message as a whole, for servers that did not stream it.
    Whole { id: String, text: String },
    Done(std::result::Result<(), String>),
}

#[derive(Default)]
struct Waiting {
    closed: bool,
    replies: HashMap<u64, oneshot::Sender<std::result::Result<Value, String>>>,
    threads: HashMap<String, mpsc::UnboundedSender<Note>>,
}

pub(crate) struct CodexServer {
    /// Closing it ends Codex, so nobody else may keep it.
    stdin: Arc<tokio::sync::Mutex<ChildStdin>>,
    waiting: Arc<Mutex<Waiting>>,
    next_id: AtomicU64,
    /// Switches the user's tool servers, apps and plugins off for our threads.
    no_tools: Value,
    dir: PathBuf,
    _child: Child,
}

impl Drop for CodexServer {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl CodexServer {
    pub(crate) async fn start(program: &Path) -> Result<Self> {
        let dir = std::env::temp_dir().join(format!("zeroframe-codex-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).map_err(|e| failed(e.to_string()))?;
        let mut cmd = spawn_base(program);
        // Not started in `dir`: Windows does not remove a directory a program was started in.
        cmd.arg("app-server").current_dir(std::env::temp_dir());
        let mut child = cmd.spawn().map_err(|e| failed(e.to_string()))?;
        let complaint = Arc::new(Mutex::new(String::new()));
        if let Some(stderr) = child.stderr.take() {
            let complaint = complaint.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if !line.trim().is_empty() {
                        *complaint.lock().unwrap() = line.trim().chars().take(300).collect();
                    }
                }
            });
        }
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return Err(failed("no connection to it"));
        };
        let mut server = Self {
            stdin: Arc::new(tokio::sync::Mutex::new(stdin)),
            waiting: Arc::default(),
            next_id: AtomicU64::new(1),
            no_tools: Value::Null,
            dir,
            _child: child,
        };
        tokio::spawn(listen(stdout, server.waiting.clone(), Arc::downgrade(&server.stdin)));

        let me = json!({"name": "zeroframe", "title": "ZeroFrame", "version": env!("CARGO_PKG_VERSION")});
        if let Err(e) = server.request("initialize", json!({"clientInfo": me})).await {
            // What it said last tells more than that it quit.
            tokio::time::sleep(Duration::from_millis(100)).await;
            let complaint = complaint.lock().unwrap().clone();
            return Err(if complaint.is_empty() { e } else { failed(complaint) });
        }
        send(&server.stdin, &json!({"method": "initialized"})).await?;

        // Both only help: a server that does not know them can still answer.
        let account = server.request("account/read", json!({})).await.unwrap_or_default();
        if account["requiresOpenaiAuth"] == true && account["account"].is_null() {
            return Err(ProviderError::MissingCredentials {
                provider: "codex-cli".into(),
                hint: "Codex is not signed in: run `codex login` once on this computer".into(),
            });
        }
        let config = server.request("config/read", json!({"includeLayers": false})).await.unwrap_or_default();
        server.no_tools = no_tools(&config["config"]);
        Ok(server)
    }

    pub(crate) fn is_open(&self) -> bool {
        !self.waiting.lock().unwrap().closed
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        {
            let mut waiting = self.waiting.lock().unwrap();
            if waiting.closed {
                return Err(failed("it has quit"));
            }
            waiting.replies.insert(id, tx);
        }
        send(&self.stdin, &json!({"id": id, "method": method, "params": params})).await?;
        match tokio::time::timeout(REPLY, rx).await {
            Ok(Ok(reply)) => reply.map_err(failed),
            Ok(Err(_)) => Err(failed("it has quit")),
            Err(_) => {
                self.waiting.lock().unwrap().replies.remove(&id);
                Err(failed(format!("no reply to {method}")))
            }
        }
    }

    /// Like [`Self::request`], for what nobody waits for.
    async fn tell(&self, method: &str, params: Value) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let _ = send(&self.stdin, &json!({"id": id, "method": method, "params": params})).await;
    }

    /// The answer to one prompt, as it is written.
    pub(crate) async fn ask(self: Arc<Self>, model: Option<&str>, prompt: String, images: &[Vec<u8>], effort: String) -> Result<TextStream> {
        let mut params = json!({
            "ephemeral": true, "sandbox": "read-only", "approvalPolicy": "never",
            "cwd": self.dir, "config": self.no_tools,
        });
        if let Some(model) = model {
            params["model"] = model.into();
        }
        let thread = self.request("thread/start", params).await?;
        let thread = thread["thread"]["id"].as_str().ok_or_else(|| failed("it started no thread"))?.to_string();
        let (note_tx, mut notes) = mpsc::unbounded_channel();
        self.waiting.lock().unwrap().threads.insert(thread.clone(), note_tx);

        let mut shots = Vec::with_capacity(images.len());
        let mut input = Vec::new();
        for (i, jpeg) in images.iter().enumerate() {
            let shot = self.dir.join(format!("{thread}-{}.jpg", i + 1));
            let written = tokio::fs::write(&shot, jpeg).await;
            input.push(json!({"type": "localImage", "path": shot}));
            shots.push(shot);
            if let Err(e) = written {
                self.finish(&thread, &shots).await;
                return Err(failed(e.to_string()));
            }
        }
        input.push(json!({"type": "text", "text": prompt}));
        let started = self.request("turn/start", json!({"threadId": thread, "input": input, "effort": effort})).await;

        let (tx, rx) = mpsc::channel::<Result<String>>(64);
        let turn = match started {
            Ok(reply) => reply["turn"]["id"].clone(),
            Err(e) => {
                self.finish(&thread, &shots).await;
                return Err(e);
            }
        };
        tokio::spawn(async move {
            let end = tokio::select! {
                end = tokio::time::timeout(ANSWER, relay(&mut notes, &tx)) => end.unwrap_or(Err("timed out".into())),
                // Nobody reads on: the run has what it needs, or was stopped.
                _ = tx.closed() => Err("stopped".into()),
            };
            if let Err(mut why) = end {
                if why.contains("model") && why.contains("not supported") {
                    why.push_str(&self.models().await);
                }
                self.tell("turn/interrupt", json!({"threadId": thread, "turnId": turn})).await;
                let _ = tx.send(Err(failed(why))).await;
            }
            self.finish(&thread, &shots).await;
        });
        Ok(Box::pin(tokio_stream_from_rx(rx)))
    }

    /// What to do when the account may not use the model.
    async fn models(&self) -> String {
        let list = self.request("model/list", json!({})).await.unwrap_or_default();
        let ids: Vec<&str> = list["data"].as_array().into_iter().flatten().filter_map(|m| m["id"].as_str()).collect();
        if ids.is_empty() {
            return String::new();
        }
        let first = ids[0];
        format!(" (this account can use: {}; choose one with --model codex-cli:{first}, or sign in with another account)", ids.join(", "))
    }

    async fn finish(&self, thread: &str, shots: &[PathBuf]) {
        self.waiting.lock().unwrap().threads.remove(thread);
        for shot in shots {
            let _ = tokio::fs::remove_file(shot).await;
        }
        self.tell("thread/unsubscribe", json!({"threadId": thread})).await;
    }
}

/// Pass on the text of the answer until the turn ends.
async fn relay(notes: &mut mpsc::UnboundedReceiver<Note>, tx: &mpsc::Sender<Result<String>>) -> std::result::Result<(), String> {
    let mut commentary = HashSet::new();
    let mut written: Option<String> = None;
    while let Some(note) = notes.recv().await {
        let (id, text) = match note {
            Note::Message { id, commentary: true } => {
                commentary.insert(id);
                continue;
            }
            Note::Message { .. } => continue,
            Note::Whole { ref id, .. } if written.as_ref() == Some(id) => continue,
            Note::Delta { id, text } | Note::Whole { id, text } => (id, text),
            Note::Done(end) => {
                return match end {
                    Ok(()) if written.is_none() => Err("it gave no answer".into()),
                    end => end,
                };
            }
        };
        if text.is_empty() || commentary.contains(&id) {
            continue;
        }
        // Another message starts on a line of its own.
        let text = if written.as_ref().is_some_and(|w| *w != id) { format!("\n{text}") } else { text };
        written = Some(id);
        let _ = tx.send(Ok(text)).await;
    }
    Err("it has quit".into())
}

async fn send(stdin: &tokio::sync::Mutex<ChildStdin>, message: &Value) -> Result<()> {
    let mut stdin = stdin.lock().await;
    let line = format!("{message}\n");
    stdin.write_all(line.as_bytes()).await.map_err(|e| failed(e.to_string()))?;
    stdin.flush().await.map_err(|e| failed(e.to_string()))
}

async fn listen(stdout: ChildStdout, waiting: Arc<Mutex<Waiting>>, stdin: Weak<tokio::sync::Mutex<ChildStdin>>) {
    let mut lines = BufReader::new(stdout).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let Ok(message) = serde_json::from_str::<Value>(&line) else { continue };
        let id = message.get("id").filter(|id| !id.is_null());
        match (id, message["method"].as_str()) {
            // It asks for a permission or a tool: there is none.
            (Some(id), Some(_)) => {
                let no = json!({"id": id, "error": {"code": -32601, "message": "not available here"}});
                if let Some(stdin) = stdin.upgrade() {
                    let _ = send(&stdin, &no).await;
                }
            }
            (Some(id), None) => {
                let reply = match message.get("error") {
                    Some(e) => Err(e["message"].as_str().unwrap_or("unknown error").to_string()),
                    None => Ok(message["result"].clone()),
                };
                let waiter = id.as_u64().and_then(|id| waiting.lock().unwrap().replies.remove(&id));
                if let Some(waiter) = waiter {
                    let _ = waiter.send(reply);
                }
            }
            (None, Some(method)) => {
                let params = &message["params"];
                if let (Some(thread), Some(note)) = (params["threadId"].as_str(), note(method, params))
                    && let Some(tx) = waiting.lock().unwrap().threads.get(thread)
                {
                    let _ = tx.send(note);
                }
            }
            (None, None) => {}
        }
    }
    let mut waiting = waiting.lock().unwrap();
    // Whoever still waits sees its channel close.
    *waiting = Waiting { closed: true, ..Waiting::default() };
}

fn note(method: &str, params: &Value) -> Option<Note> {
    let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
    let item = &params["item"];
    match method {
        "item/agentMessage/delta" => Some(Note::Delta { id: text(&params["itemId"]), text: text(&params["delta"]) }),
        "item/started" if item["type"] == "agentMessage" => {
            Some(Note::Message { id: text(&item["id"]), commentary: item["phase"] == "commentary" })
        }
        "item/completed" if item["type"] == "agentMessage" && item["phase"] != "commentary" => {
            Some(Note::Whole { id: text(&item["id"]), text: text(&item["text"]) })
        }
        "turn/completed" => Some(Note::Done(match params["turn"]["status"].as_str() {
            Some("completed") => Ok(()),
            status => Err(params["turn"]["error"]["message"].as_str().or(status).unwrap_or("it failed").to_string()),
        })),
        _ => None,
    }
}

/// Settings that keep Codex from starting the user's tool servers for a thread.
fn no_tools(config: &Value) -> Value {
    let mut off = Map::new();
    off.insert("features.apps".into(), false.into());
    off.insert("features.plugins".into(), false.into());
    // A name with other characters cannot be put in a dotted key.
    let plain = |name: &&String| name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    for name in config["mcp_servers"].as_object().into_iter().flat_map(Map::keys).filter(plain) {
        off.insert(format!("mcp_servers.{name}.enabled"), false.into());
    }
    Value::Object(off)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use futures_util::StreamExt;
    use std::os::unix::fs::PermissionsExt;

    /// A stand-in for Codex that notes each start and answers from a script.
    fn fake(dir: &Path, account: &str, on_turn: &str) -> PathBuf {
        let path = dir.join("codex");
        let script = format!(
            r#"#!/bin/sh
echo start >> "{dir}/starts"
n=0
while read -r line; do
  printf '%s\n' "$line" >> "{dir}/asked"
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"error"'*) ;;
    *'"account/read"'*) echo '{{"id":'$id',"result":{account}}}' ;;
    *'"model/list"'*) echo '{{"id":'$id',"result":{{"data":[{{"id":"small"}},{{"id":"tiny"}}]}}}}' ;;
    *'"config/read"'*) echo '{{"id":'$id',"result":{{"config":{{"mcp_servers":{{"shop-tools":{{}}}}}}}}}}' ;;
    *'"thread/start"'*) n=$((n+1)); echo '{{"id":'$id',"result":{{"thread":{{"id":"t'$n'"}}}}}}' ;;
    *'"turn/start"'*) echo '{{"id":'$id',"result":{{"turn":{{"id":"u'$n'"}}}}}}'
{on_turn}
      ;;
    *'"id"'*) echo '{{"id":'$id',"result":{{}}}}' ;;
  esac
done
"#,
            dir = dir.display()
        );
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("zf-fake-codex-{name}-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    const SIGNED_IN: &str = r#"{"account":{"type":"chatgpt"},"requiresOpenaiAuth":true}"#;
    const ANSWERS: &str = r#"
      echo '{"id":7,"method":"item/commandExecution/requestApproval","params":{"threadId":"t'$n'"}}'
      echo '{"method":"item/started","params":{"threadId":"t'$n'","item":{"type":"agentMessage","id":"a","phase":"commentary"}}}'
      echo '{"method":"item/agentMessage/delta","params":{"threadId":"t'$n'","itemId":"a","delta":"let me look"}}'
      echo '{"method":"item/agentMessage/delta","params":{"threadId":"t'$n'","itemId":"b","delta":"click 1"}}'
      echo '{"method":"item/agentMessage/delta","params":{"threadId":"other","itemId":"b","delta":"not mine"}}'
      echo '{"method":"item/agentMessage/delta","params":{"threadId":"t'$n'","itemId":"b","delta":" 2"}}'
      echo '{"method":"item/completed","params":{"threadId":"t'$n'","item":{"type":"agentMessage","id":"b","text":"click 1 2"}}}'
      echo '{"method":"item/completed","params":{"threadId":"t'$n'","item":{"type":"agentMessage","id":"c","text":"done"}}}'
      echo '{"method":"turn/completed","params":{"threadId":"t'$n'","turn":{"id":"u","status":"completed"}}}'"#;

    async fn text(stream: TextStream) -> std::result::Result<String, String> {
        let pieces: Vec<_> = stream.collect().await;
        pieces.into_iter().map(|p| p.map_err(|e| e.to_string())).collect()
    }

    #[tokio::test]
    async fn one_codex_answers_every_request_without_the_users_tools() {
        let dir = scratch("stays");
        let server = Arc::new(CodexServer::start(&fake(&dir, SIGNED_IN, ANSWERS)).await.unwrap());
        for _ in 0..3 {
            let answer = server.clone().ask(None, "what next?".into(), &[b"jpeg".to_vec(), b"another".to_vec()], effort(true)).await.unwrap();
            assert_eq!(text(answer).await.unwrap(), "click 1 2\ndone");
        }
        assert_eq!(std::fs::read_to_string(dir.join("starts")).unwrap().lines().count(), 1);
        let asked = std::fs::read_to_string(dir.join("asked")).unwrap();
        assert_eq!(asked.matches(r#""mcp_servers.shop-tools.enabled":false"#).count(), 3, "{asked}");
        assert_eq!(asked.matches(r#""effort":"medium""#).count(), 3, "{asked}");
        assert_eq!(asked.matches(r#""type":"localImage""#).count(), 6, "{asked}");
        assert!(asked.contains("not available here"), "{asked}");
        assert!(server.is_open());
        // Nothing is left behind.
        let shots = server.dir.clone();
        drop(server);
        for _ in 0..100 {
            if !shots.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!shots.exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_failed_turn_a_crash_and_a_missing_login_are_told_apart() {
        let dir = scratch("fails");
        let limit = r#"echo '{"method":"turn/completed","params":{"threadId":"t1","turn":{"status":"failed","error":{"message":"usage limit reached"}}}}'"#;
        let server = Arc::new(CodexServer::start(&fake(&dir, SIGNED_IN, limit)).await.unwrap());
        let answer = text(server.clone().ask(None, "?".into(), &[], "low".into()).await.unwrap()).await;
        assert!(answer.unwrap_err().contains("usage limit reached"));
        assert!(server.is_open());

        let refused = limit.replace("usage limit reached", "The big model is not supported with this account.");
        let server = Arc::new(CodexServer::start(&fake(&dir, SIGNED_IN, &refused)).await.unwrap());
        let answer = text(server.clone().ask(None, "?".into(), &[], "low".into()).await.unwrap()).await.unwrap_err();
        assert!(answer.contains("can use: small, tiny;") && answer.contains("codex-cli:small"), "{answer}");

        let old = dir.join("old");
        std::fs::write(&old, "#!/bin/sh\necho 'unknown variant in config.toml' >&2\nexit 1\n").unwrap();
        std::fs::set_permissions(&old, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(matches!(CodexServer::start(&old).await, Err(e) if e.to_string().contains("unknown variant")));

        let server = Arc::new(CodexServer::start(&fake(&dir, SIGNED_IN, "exit 1")).await.unwrap());
        let answer = text(server.clone().ask(None, "?".into(), &[], "low".into()).await.unwrap()).await;
        assert!(answer.unwrap_err().contains("quit"));
        assert!(!server.is_open());

        let signed_out = CodexServer::start(&fake(&dir, r#"{"account":null,"requiresOpenaiAuth":true}"#, "")).await;
        assert!(matches!(signed_out, Err(ProviderError::MissingCredentials { hint, .. }) if hint.contains("codex login")));
        let _ = std::fs::remove_dir_all(dir);
    }
}
