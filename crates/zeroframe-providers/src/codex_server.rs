//! One signed-in `codex app-server` that stays open for as long as its provider does.
//!
//! `codex exec` starts Codex anew for every request, with every tool server the user configured, and
//! hands over the answer only when it is complete. The app server is started once, without tools,
//! and streams its answers.
//!
//! - Independent requests (`session_id = None`, such as reviews) always get a fresh ephemeral thread
//!   so nothing leaks from a tester into a reviewer.
//! - Stateful runs (`session_id = Some(run_id)`) reuse one persistent ephemeral thread across all
//!   turns of the run to hit OpenAI prompt-prefix caching, avoid repeated `thread/start` round-trips,
//!   support mid-turn `turn/steer` image updates, and settle `turn/interrupt` cleanly on barge-in.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::Child;
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

use crate::cli_bridge::spawn_base;
use crate::http::tokio_stream_from_rx;
use crate::{ProviderError, Result, TextStream};

/// Time for anything but the model's answer.
const REPLY: Duration = Duration::from_secs(30);
const ANSWER: Duration = Duration::from_secs(180);
/// Wait cap for `turn/interrupt` to settle before evicting a reusable thread.
const INTERRUPT_SETTLE: Duration = Duration::from_millis(1500);

type BoxWriter = Box<dyn AsyncWrite + Unpin + Send>;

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

#[derive(Default)]
struct SessionSlot {
    /// Serializes turns on the same session so an interrupted turn finishes settling before the
    /// next `turn/start` fires on the same thread.
    turn_lock: Arc<tokio::sync::Mutex<()>>,
    /// Cached Codex `threadId` for this session (`None` before turn 1 or after eviction).
    thread_id: Mutex<Option<String>>,
    /// Active `(threadId, turnId)` while a turn is running (for `turn/steer`).
    active_turn: Mutex<Option<(String, String)>>,
    /// Temporary JPEGs written by `turn/steer`, cleaned up when the turn ends.
    steer_shots: Mutex<Vec<PathBuf>>,
}

pub(crate) struct CodexServer {
    /// Closing it ends Codex, so nobody else may keep it.
    stdin: Arc<tokio::sync::Mutex<BoxWriter>>,
    waiting: Arc<Mutex<Waiting>>,
    sessions: Mutex<HashMap<String, Arc<SessionSlot>>>,
    next_id: AtomicU64,
    shot_seq: AtomicU64,
    /// Switches the user's tool servers, apps and plugins off for our threads.
    no_tools: Value,
    dir: PathBuf,
    _child: Option<Child>,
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
        Self::start_with_io(Box::new(stdin), stdout, dir, Some(child), Some(complaint)).await
    }

    async fn start_with_io<R>(
        stdin: BoxWriter,
        stdout: R,
        dir: PathBuf,
        child: Option<Child>,
        complaint: Option<Arc<Mutex<String>>>,
    ) -> Result<Self>
    where
        R: AsyncRead + Unpin + Send + 'static,
    {
        let mut server = Self {
            stdin: Arc::new(tokio::sync::Mutex::new(stdin)),
            waiting: Arc::default(),
            sessions: Mutex::default(),
            next_id: AtomicU64::new(1),
            shot_seq: AtomicU64::new(1),
            no_tools: Value::Null,
            dir,
            _child: child,
        };
        tokio::spawn(listen(stdout, server.waiting.clone(), Arc::downgrade(&server.stdin)));

        let me = json!({"name": "zeroframe", "title": "ZeroFrame", "version": env!("CARGO_PKG_VERSION")});
        if let Err(e) = server.request("initialize", json!({"clientInfo": me})).await {
            // What it said last tells more than that it quit.
            if let Some(complaint) = complaint {
                tokio::time::sleep(Duration::from_millis(100)).await;
                let text = complaint.lock().unwrap().clone();
                if !text.is_empty() {
                    return Err(failed(text));
                }
            }
            return Err(e);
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

    async fn start_thread(&self, model: Option<&str>) -> Result<String> {
        let mut params = json!({
            "ephemeral": true, "sandbox": "read-only", "approvalPolicy": "never",
            "cwd": self.dir, "config": self.no_tools,
        });
        if let Some(model) = model {
            params["model"] = model.into();
        }
        let thread = self.request("thread/start", params).await?;
        thread["thread"]["id"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| failed("it started no thread"))
    }

    async fn write_shots(&self, prefix: &str, images: &[Vec<u8>]) -> Result<(Vec<Value>, Vec<PathBuf>)> {
        let mut shots = Vec::with_capacity(images.len());
        let mut input = Vec::with_capacity(images.len() + 1);
        for jpeg in images {
            let seq = self.shot_seq.fetch_add(1, Ordering::Relaxed);
            let shot = self.dir.join(format!("{prefix}-{seq}.jpg"));
            if let Err(e) = tokio::fs::write(&shot, jpeg).await {
                for s in &shots {
                    let _ = tokio::fs::remove_file(s).await;
                }
                return Err(failed(e.to_string()));
            }
            input.push(json!({"type": "localImage", "path": shot}));
            shots.push(shot);
        }
        Ok((input, shots))
    }

    fn format_full_prompt(system: &str, user: &str) -> String {
        format!(
            "{system}\n\nDo not run commands or read files. Reply only in the format asked for.\n\n{user}"
        )
    }

    fn format_followup_prompt(user: &str) -> String {
        format!("{user}\n\nReply only in the format asked for.")
    }

    /// The answer to one isolated prompt (no session reuse; unsubscribes immediately).
    #[cfg(all(test, unix))]
    pub(crate) async fn ask(self: Arc<Self>, model: Option<&str>, prompt: String, images: &[Vec<u8>], effort: String) -> Result<TextStream> {
        self.ask_isolated(model, prompt, images, effort).await
    }

    async fn ask_isolated(self: Arc<Self>, model: Option<&str>, prompt: String, images: &[Vec<u8>], effort: String) -> Result<TextStream> {
        let thread = self.start_thread(model).await?;
        let (note_tx, mut notes) = mpsc::unbounded_channel();
        self.waiting.lock().unwrap().threads.insert(thread.clone(), note_tx);

        let (mut input, shots) = match self.write_shots(&thread, images).await {
            Ok(v) => v,
            Err(e) => {
                self.finish_ephemeral(&thread, &[]).await;
                return Err(e);
            }
        };
        input.push(json!({"type": "text", "text": prompt}));
        let started = self.request("turn/start", json!({"threadId": thread, "input": input, "effort": effort})).await;

        let (tx, rx) = mpsc::channel::<Result<String>>(64);
        let turn = match started {
            Ok(reply) => reply["turn"]["id"].clone(),
            Err(e) => {
                self.finish_ephemeral(&thread, &shots).await;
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
            self.finish_ephemeral(&thread, &shots).await;
        });
        Ok(Box::pin(tokio_stream_from_rx(rx)))
    }

    /// Answer a request, optionally reusing one persistent thread across turns of `session_id`.
    pub(crate) async fn ask_session(
        self: Arc<Self>,
        session_id: Option<&str>,
        model: Option<&str>,
        system: &str,
        user: &str,
        images: &[Vec<u8>],
        effort: String,
    ) -> Result<TextStream> {
        let Some(session_id) = session_id else {
            return self
                .ask_isolated(model, Self::format_full_prompt(system, user), images, effort)
                .await;
        };

        let slot = {
            let mut sessions = self.sessions.lock().unwrap();
            sessions
                .entry(session_id.to_string())
                .or_insert_with(|| Arc::new(SessionSlot::default()))
                .clone()
        };

        // Serialize turns on the same session so an earlier `turn/interrupt` settles before the
        // next `turn/start` runs on the same thread.
        let turn_guard = slot.turn_lock.clone().lock_owned().await;

        let cached_thread = slot.thread_id.lock().unwrap().clone();
        let mut reused = cached_thread.is_some();
        let mut thread = match cached_thread {
            Some(tid) => tid,
            None => {
                let tid = self.start_thread(model).await?;
                *slot.thread_id.lock().unwrap() = Some(tid.clone());
                tid
            }
        };

        let (note_tx, mut notes) = mpsc::unbounded_channel();
        self.waiting.lock().unwrap().threads.insert(thread.clone(), note_tx);

        let prompt = if reused {
            Self::format_followup_prompt(user)
        } else {
            Self::format_full_prompt(system, user)
        };
        let (mut input, mut shots) = match self.write_shots(&thread, images).await {
            Ok(v) => v,
            Err(e) => {
                self.waiting.lock().unwrap().threads.remove(&thread);
                return Err(e);
            }
        };
        input.push(json!({"type": "text", "text": prompt}));

        let mut started = self
            .request("turn/start", json!({"threadId": thread, "input": input, "effort": effort}))
            .await;

        // If a reused thread expired server-side, transparently open a fresh thread once.
        if started.is_err() && reused {
            self.finish_ephemeral(&thread, &shots).await;
            *slot.thread_id.lock().unwrap() = None;
            reused = false;
            thread = self.start_thread(model).await?;
            *slot.thread_id.lock().unwrap() = Some(thread.clone());
            let (new_tx, new_notes) = mpsc::unbounded_channel();
            notes = new_notes;
            self.waiting.lock().unwrap().threads.insert(thread.clone(), new_tx);
            let (mut retry_input, retry_shots) = match self.write_shots(&thread, images).await {
                Ok(v) => v,
                Err(e) => {
                    self.waiting.lock().unwrap().threads.remove(&thread);
                    return Err(e);
                }
            };
            shots = retry_shots;
            retry_input.push(json!({"type": "text", "text": Self::format_full_prompt(system, user)}));
            started = self
                .request("turn/start", json!({"threadId": thread, "input": retry_input, "effort": effort}))
                .await;
        }
        let _ = reused;

        let (tx, rx) = mpsc::channel::<Result<String>>(64);
        let turn_id = match started {
            Ok(reply) => reply["turn"]["id"].as_str().unwrap_or_default().to_string(),
            Err(e) => {
                self.finish_ephemeral(&thread, &shots).await;
                *slot.thread_id.lock().unwrap() = None;
                return Err(e);
            }
        };
        *slot.active_turn.lock().unwrap() = Some((thread.clone(), turn_id.clone()));

        tokio::spawn(async move {
            let _turn_guard = turn_guard;
            let end = tokio::select! {
                end = tokio::time::timeout(ANSWER, relay(&mut notes, &tx)) => end.unwrap_or(Err("timed out".into())),
                // Caller dropped stream early (e.g. scene-change barge-in or click guard hold).
                _ = tx.closed() => Err("stopped".into()),
            };
            *slot.active_turn.lock().unwrap() = None;

            let keep_thread = match end {
                Ok(()) => true,
                Err(mut why) => {
                    self.tell("turn/interrupt", json!({"threadId": thread, "turnId": turn_id})).await;
                    if why == "stopped" {
                        // Wait briefly for the server to finish interrupting so the same thread
                        // can be reused cleanly on the next turn without racing.
                        drain_until_done(&mut notes, INTERRUPT_SETTLE).await
                    } else {
                        if why.contains("model") && why.contains("not supported") {
                            why.push_str(&self.models().await);
                        }
                        let _ = tx.send(Err(failed(why))).await;
                        false
                    }
                }
            };

            let extra_shots: Vec<PathBuf> = std::mem::take(&mut *slot.steer_shots.lock().unwrap());
            self.waiting.lock().unwrap().threads.remove(&thread);
            for shot in shots.into_iter().chain(extra_shots) {
                let _ = tokio::fs::remove_file(shot).await;
            }
            if !keep_thread {
                {
                    let mut tid = slot.thread_id.lock().unwrap();
                    if tid.as_deref() == Some(thread.as_str()) {
                        *tid = None;
                    }
                }
                self.tell("thread/unsubscribe", json!({"threadId": thread})).await;
            }
        });
        Ok(Box::pin(tokio_stream_from_rx(rx)))
    }

    /// Push a fresh screenshot + steering instruction into an in-flight turn via `turn/steer`.
    pub(crate) async fn steer(&self, session_id: &str, images: &[Vec<u8>], note: &str) -> Result<bool> {
        let slot = match self.sessions.lock().unwrap().get(session_id).cloned() {
            Some(s) => s,
            None => return Ok(false),
        };
        let Some((thread_id, turn_id)) = slot.active_turn.lock().unwrap().clone() else {
            return Ok(false);
        };
        if turn_id.is_empty() {
            return Ok(false);
        }
        let (mut input, shots) = self.write_shots(&format!("steer-{thread_id}"), images).await?;
        input.push(json!({"type": "text", "text": note}));
        slot.steer_shots.lock().unwrap().extend(shots);

        match self
            .request(
                "turn/steer",
                json!({
                    "threadId": thread_id,
                    "expectedTurnId": turn_id,
                    "input": input,
                }),
            )
            .await
        {
            Ok(_) => Ok(true),
            Err(e) => {
                tracing::debug!(session_id, "codex turn/steer declined: {e}");
                Ok(false)
            }
        }
    }

    /// Close and unsubscribe the persistent thread associated with `session_id`.
    pub(crate) async fn end_session(&self, session_id: &str) {
        let Some(slot) = self.sessions.lock().unwrap().remove(session_id) else {
            return;
        };
        let _guard = slot.turn_lock.lock().await;
        let thread = slot.thread_id.lock().unwrap().take();
        let extra_shots: Vec<PathBuf> = std::mem::take(&mut *slot.steer_shots.lock().unwrap());
        for shot in extra_shots {
            let _ = tokio::fs::remove_file(shot).await;
        }
        if let Some(tid) = thread {
            self.waiting.lock().unwrap().threads.remove(&tid);
            self.tell("thread/unsubscribe", json!({"threadId": tid})).await;
        }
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

    async fn finish_ephemeral(&self, thread: &str, shots: &[PathBuf]) {
        self.waiting.lock().unwrap().threads.remove(thread);
        for shot in shots {
            let _ = tokio::fs::remove_file(shot).await;
        }
        self.tell("thread/unsubscribe", json!({"threadId": thread})).await;
    }
}

async fn drain_until_done(notes: &mut mpsc::UnboundedReceiver<Note>, cap: Duration) -> bool {
    tokio::time::timeout(cap, async {
        while let Some(note) = notes.recv().await {
            if matches!(note, Note::Done(_)) {
                return true;
            }
        }
        false
    })
    .await
    .unwrap_or(false)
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

async fn send(stdin: &tokio::sync::Mutex<BoxWriter>, message: &Value) -> Result<()> {
    let mut stdin = stdin.lock().await;
    let line = format!("{message}\n");
    stdin.write_all(line.as_bytes()).await.map_err(|e| failed(e.to_string()))?;
    stdin.flush().await.map_err(|e| failed(e.to_string()))
}

async fn listen<R>(stdout: R, waiting: Arc<Mutex<Waiting>>, stdin: Weak<tokio::sync::Mutex<BoxWriter>>)
where
    R: AsyncRead + Unpin + Send + 'static,
{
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

#[cfg(test)]
mod session_tests {
    use super::*;
    use futures_util::StreamExt;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    async fn collect_stream(mut s: TextStream) -> std::result::Result<String, String> {
        let mut out = String::new();
        while let Some(item) = s.next().await {
            out.push_str(&item.map_err(|e| e.to_string())?);
        }
        Ok(out)
    }

    /// Cross-platform in-memory fake `codex app-server` over `tokio::io::duplex`.
    async fn start_mock_server(
        hold_turn_until_interrupt: bool,
    ) -> (Arc<CodexServer>, Arc<Mutex<Vec<Value>>>) {
        let (client_in, server_read) = tokio::io::duplex(64 * 1024);
        let (mut server_write, client_out) = tokio::io::duplex(64 * 1024);
        let log: Arc<Mutex<Vec<Value>>> = Arc::default();
        let log_srv = log.clone();

        async fn send_reply(w: &mut tokio::io::DuplexStream, v: Value) {
            let s = format!("{v}\n");
            let _ = w.write_all(s.as_bytes()).await;
            let _ = w.flush().await;
        }

        tokio::spawn(async move {
            let mut lines = BufReader::new(server_read).lines();
            let mut thread_n = 0u64;
            let mut turn_n = 0u64;
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                log_srv.lock().unwrap().push(msg.clone());
                let id = msg.get("id").and_then(Value::as_u64);
                let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                match method {
                    "initialize" => {
                        if let Some(id) = id {
                            send_reply(&mut server_write, json!({"id": id, "result": {}})).await;
                        }
                    }
                    "account/read" => {
                        if let Some(id) = id {
                            send_reply(&mut server_write, json!({"id": id, "result": {"account": {"type": "chatgpt"}, "requiresOpenaiAuth": true}})).await;
                        }
                    }
                    "config/read" => {
                        if let Some(id) = id {
                            send_reply(&mut server_write, json!({"id": id, "result": {"config": {}}})).await;
                        }
                    }
                    "thread/start" => {
                        thread_n += 1;
                        if let Some(id) = id {
                            send_reply(&mut server_write, json!({"id": id, "result": {"thread": {"id": format!("t{thread_n}")}}})).await;
                        }
                    }
                    "turn/start" => {
                        turn_n += 1;
                        let tid = msg["params"]["threadId"].as_str().unwrap_or("t1").to_string();
                        let uid = format!("u{turn_n}");
                        if let Some(id) = id {
                            send_reply(&mut server_write, json!({"id": id, "result": {"turn": {"id": uid}}})).await;
                        }
                        send_reply(&mut server_write, json!({"method": "item/agentMessage/delta", "params": {"threadId": tid, "itemId": format!("m{turn_n}"), "delta": format!("click {turn_n}00 500\n")}})).await;
                        if !(hold_turn_until_interrupt && turn_n == 1) {
                            send_reply(&mut server_write, json!({"method": "turn/completed", "params": {"threadId": tid, "turn": {"id": uid, "status": "completed"}}})).await;
                        }
                    }
                    "turn/steer" => {
                        if let Some(id) = id {
                            send_reply(&mut server_write, json!({"id": id, "result": {"ok": true}})).await;
                        }
                    }
                    "turn/interrupt" => {
                        let tid = msg["params"]["threadId"].as_str().unwrap_or("t1").to_string();
                        let uid = msg["params"]["turnId"].as_str().unwrap_or("u1").to_string();
                        send_reply(&mut server_write, json!({"method": "turn/completed", "params": {"threadId": tid, "turn": {"id": uid, "status": "interrupted"}}})).await;
                    }
                    _ => {
                        if let Some(id) = id {
                            send_reply(&mut server_write, json!({"id": id, "result": {}})).await;
                        }
                    }
                }
            }
        });

        let dir = std::env::temp_dir().join(format!("zf-codex-duplex-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let server = CodexServer::start_with_io(Box::new(client_in), client_out, dir, None, None)
            .await
            .unwrap();
        (Arc::new(server), log)
    }

    #[tokio::test]
    async fn reuses_one_thread_per_session_and_isolates_reviews() {
        let (server, log) = start_mock_server(false).await;

        let s1 = server
            .clone()
            .ask_session(Some("run-1"), Some("gpt-5.6-terra"), "SYS_PROMPT", "step 1", &[b"img1".to_vec()], "low".into())
            .await
            .unwrap();
        assert_eq!(collect_stream(s1).await.unwrap(), "click 100 500\n");

        let s2 = server
            .clone()
            .ask_session(Some("run-1"), Some("gpt-5.6-terra"), "SYS_PROMPT", "step 2", &[b"img2".to_vec()], "low".into())
            .await
            .unwrap();
        assert_eq!(collect_stream(s2).await.unwrap(), "click 200 500\n");

        // Independent reviewer call (`session_id = None`) gets its own isolated thread.
        let rev = server
            .clone()
            .ask_session(None, Some("gpt-5.6-terra"), "REVIEW_SYS", "check", &[b"sheet".to_vec()], "medium".into())
            .await
            .unwrap();
        assert_eq!(collect_stream(rev).await.unwrap(), "click 300 500\n");

        server.end_session("run-1").await;
        tokio::time::sleep(Duration::from_millis(30)).await;

        let msgs = log.lock().unwrap().clone();
        let thread_starts: Vec<_> = msgs.iter().filter(|m| m["method"] == "thread/start").collect();
        assert_eq!(thread_starts.len(), 2, "expected 1 reused thread for run-1 + 1 isolated thread for review: {msgs:#?}");

        let turn_starts: Vec<_> = msgs.iter().filter(|m| m["method"] == "turn/start").collect();
        assert_eq!(turn_starts.len(), 3);
        assert_eq!(turn_starts[0]["params"]["threadId"], "t1");
        assert_eq!(turn_starts[1]["params"]["threadId"], "t1");
        assert_eq!(turn_starts[2]["params"]["threadId"], "t2");

        // Turn 1 carries the full system prompt; Turn 2 omits it to hit prefix cache.
        let t1_text = turn_starts[0]["params"]["input"][1]["text"].as_str().unwrap();
        let t2_text = turn_starts[1]["params"]["input"][1]["text"].as_str().unwrap();
        assert!(t1_text.contains("SYS_PROMPT") && t1_text.contains("step 1"), "{t1_text}");
        assert!(!t2_text.contains("SYS_PROMPT") && t2_text.contains("step 2"), "{t2_text}");

        let unsubs: Vec<_> = msgs
            .iter()
            .filter(|m| m["method"] == "thread/unsubscribe")
            .map(|m| m["params"]["threadId"].as_str().unwrap().to_string())
            .collect();
        assert!(unsubs.contains(&"t1".to_string()) && unsubs.contains(&"t2".to_string()), "{unsubs:?}");
    }

    #[tokio::test]
    async fn steers_active_turn_and_settles_interrupt_before_reusing_thread() {
        let (server, log) = start_mock_server(true).await;

        let mut s1 = server
            .clone()
            .ask_session(Some("run-2"), None, "SYS", "step 1", &[b"img1".to_vec()], "low".into())
            .await
            .unwrap();
        // Read the first streamed delta while turn 1 remains open on the server.
        let first = s1.next().await.unwrap().unwrap();
        assert_eq!(first, "click 100 500\n");

        // Steer the live in-flight turn with a fresh screenshot.
        let steered = server
            .steer("run-2", &[b"fresh-img".to_vec()], "scene changed")
            .await
            .unwrap();
        assert!(steered, "expected live turn/steer to succeed");

        // Dropping stream triggers turn/interrupt; server replies turn/completed(interrupted),
        // keeping t1 warm for turn 2 without racing.
        drop(s1);
        let s2 = server
            .clone()
            .ask_session(Some("run-2"), None, "SYS", "step 2", &[b"img2".to_vec()], "low".into())
            .await
            .unwrap();
        assert_eq!(collect_stream(s2).await.unwrap(), "click 200 500\n");

        server.end_session("run-2").await;
        tokio::time::sleep(Duration::from_millis(30)).await;

        let msgs = log.lock().unwrap().clone();
        let steer_msg = msgs.iter().find(|m| m["method"] == "turn/steer").expect("turn/steer must be sent");
        assert_eq!(steer_msg["params"]["threadId"], "t1");
        assert_eq!(steer_msg["params"]["expectedTurnId"], "u1");
        assert_eq!(steer_msg["params"]["input"][0]["type"], "localImage");

        let interrupt_msg = msgs.iter().find(|m| m["method"] == "turn/interrupt").expect("turn/interrupt must be sent");
        assert_eq!(interrupt_msg["params"]["threadId"], "t1");
        assert_eq!(interrupt_msg["params"]["turnId"], "u1");

        // Both turns reused the single thread `t1`.
        let turn_tids: Vec<_> = msgs
            .iter()
            .filter(|m| m["method"] == "turn/start")
            .map(|m| m["params"]["threadId"].as_str().unwrap())
            .collect();
        assert_eq!(turn_tids, vec!["t1", "t1"]);
    }
}
