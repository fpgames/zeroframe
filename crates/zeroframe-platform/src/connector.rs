//! Background input for apps that ignore window messages: the app takes it in itself.
//!
//! Many games read the mouse and keyboard from the hardware and never look at window messages. A
//! build made for testing can offer an *input connector* instead: a local pipe on which it accepts
//! input and feeds it to its own input system, as if it came from a mouse and keyboard of its own.
//! The app's hit testing, focus and key handling stay what is tested. The protocol is in
//! `docs/input-connector.md`; a ready-made script for Unity is in `connectors/unity`.
//!
//! This module speaks the protocol over any stream; where the pipe is found is up to the platform.

use std::cell::Cell;
use std::io::{BufRead, BufReader, Read, Write};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};
use zeroframe_core::MouseButton;

use crate::{PlatformError, Result};

const VERSION: u64 = 1;
/// How long the app may take for a command, beyond the time the command itself lasts.
const REPLY: Duration = Duration::from_secs(5);

/// Where an app offers its connector, by process id.
pub fn pipe_name(pid: u32) -> String {
    format!(r"\\.\pipe\zeroframe-input-{pid}")
}

type Answer = std::io::Result<String>;

pub struct Connector {
    /// A command goes out and its answer comes back on a thread of their own, so that an app that
    /// hangs does not hang ZeroFrame.
    line: mpsc::Sender<String>,
    answer: mpsc::Receiver<Answer>,
    /// Input the app (also) reads from window messages, which are then sent as well: a text field
    /// often takes its characters from there while the game itself does not.
    messages: Vec<String>,
    open: Cell<bool>,
}

/// One name per key, whatever a script calls it.
fn key_name(key: &str) -> String {
    let key = key.to_ascii_lowercase();
    match key.as_str() {
        "return" => "enter",
        "escape" => "esc",
        "spacebar" => "space",
        "lshift" => "shift",
        "control" | "lctrl" => "ctrl",
        "option" | "opt" => "alt",
        "meta" | "super" | "cmd" | "command" | "lwin" => "win",
        "pgup" => "pageup",
        "pgdn" => "pagedown",
        "ins" => "insert",
        "del" | "forwarddelete" => "delete",
        "equal" => "=",
        "minus" => "-",
        "grave" => "`",
        other => other,
    }
    .to_string()
}

fn failed(why: impl std::fmt::Display) -> PlatformError {
    PlatformError::InputFailed(format!("the app's input connector: {why}"))
}

impl Connector {
    pub fn new(stream: impl Read + Write + Send + 'static) -> Result<Self> {
        let (line, lines) = mpsc::channel::<String>();
        let (answers, answer) = mpsc::channel();
        thread::spawn(move || {
            let mut stream = BufReader::new(stream);
            // Never read before something was written: on a Windows pipe that would block the write.
            for line in lines {
                let mut reply = String::new();
                let res = stream
                    .get_mut()
                    .write_all(line.as_bytes())
                    .and_then(|()| stream.get_mut().flush())
                    .and_then(|()| stream.read_line(&mut reply))
                    .and_then(|n| if n == 0 { Err(std::io::ErrorKind::UnexpectedEof.into()) } else { Ok(reply) });
                let ended = res.is_err();
                if answers.send(res).is_err() || ended {
                    return;
                }
            }
        });
        let mut connector = Self { line, answer, messages: Vec::new(), open: Cell::new(true) };
        let hello = connector.ask(json!({"do": "hello", "version": VERSION}), Duration::ZERO)?;
        if hello["version"].as_u64() != Some(VERSION) {
            return Err(failed(format!("speaks version {}, not {VERSION}", hello["version"])));
        }
        connector.messages = hello["messages"]
            .as_array()
            .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
            .unwrap_or_default();
        Ok(connector)
    }

    /// `false` once the app closed the connector, stopped answering or answered nonsense.
    pub fn is_open(&self) -> bool {
        self.open.get()
    }

    fn ask(&self, command: Value, lasts: Duration) -> Result<Value> {
        let reply = self.exchange(command, lasts).inspect_err(|_| self.open.set(false))?;
        if reply["ok"] == true {
            Ok(reply)
        } else {
            Err(failed(reply["error"].as_str().unwrap_or("refused")))
        }
    }

    fn exchange(&self, command: Value, lasts: Duration) -> Result<Value> {
        self.line.send(format!("{command}\n")).map_err(|_| failed("closed"))?;
        let reply = match self.answer.recv_timeout(REPLY + lasts) {
            Ok(Ok(reply)) => reply,
            Ok(Err(e)) => return Err(failed(format!("closed ({e})"))),
            Err(mpsc::RecvTimeoutError::Timeout) => return Err(failed("no answer: the app may hang")),
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err(failed("closed")),
        };
        serde_json::from_str(&reply).map_err(|e| failed(format!("bad answer: {e}")))
    }

    fn send(&self, command: Value) -> Result<()> {
        self.ask(command, Duration::ZERO).map(drop)
    }

    /// Whether `kind` (`text` or `keys`) has to be sent as window messages, too.
    pub fn also_messages(&self, kind: &str) -> bool {
        self.messages.iter().any(|k| k == kind)
    }

    // Positions are shares (0 to 1) of the window's client area, from its top-left corner.

    pub fn move_to(&self, (x, y): (f64, f64)) -> Result<()> {
        self.send(json!({"do": "move", "x": x, "y": y}))
    }

    pub fn aim(&self, dx: f64, dy: f64, steps: u16) -> Result<()> {
        self.send(json!({"do": "aim", "dx": dx, "dy": dy, "steps": steps.max(1)}))
    }

    pub fn click(&self, (x, y): (f64, f64), button: MouseButton, count: u8) -> Result<()> {
        let button = match button {
            MouseButton::Left => "left",
            MouseButton::Right => "right",
            MouseButton::Middle => "middle",
        };
        self.send(json!({"do": "click", "x": x, "y": y, "button": button, "count": count.max(1)}))
    }

    pub fn drag(&self, from: (f64, f64), to: (f64, f64), ms: u64) -> Result<()> {
        let command = json!({"do": "drag", "x": from.0, "y": from.1, "x2": to.0, "y2": to.1, "ms": ms});
        self.ask(command, Duration::from_millis(ms)).map(drop)
    }

    pub fn scroll(&self, (x, y): (f64, f64), dx: i32, dy: i32) -> Result<()> {
        self.send(json!({"do": "scroll", "x": x, "y": y, "dx": dx, "dy": dy}))
    }

    pub fn key(&self, key: &str, down: bool) -> Result<()> {
        self.send(json!({"do": if down { "key_down" } else { "key_up" }, "key": key_name(key)}))
    }

    pub fn text(&self, text: &str) -> Result<()> {
        self.send(json!({"do": "text", "text": text}))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;

    /// An app that answers each command with `reply(command)` and hands over what it was told.
    fn app(reply: impl Fn(&Value) -> Option<String> + Send + 'static) -> (UnixStream, thread::JoinHandle<Vec<Value>>) {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let told = thread::spawn(move || {
            let mut out = theirs.try_clone().unwrap();
            let mut told = Vec::new();
            for line in BufReader::new(theirs).lines() {
                let Ok(line) = line else { break };
                let command: Value = serde_json::from_str(&line).unwrap();
                let answer = reply(&command);
                told.push(command);
                let Some(answer) = answer else { break };
                out.write_all(format!("{answer}\n").as_bytes()).unwrap();
            }
            told
        });
        (ours, told)
    }

    fn answer(command: &Value) -> Option<String> {
        Some(match command["do"].as_str() {
            Some("hello") => r#"{"ok":true,"version":1,"messages":["text"]}"#.into(),
            Some("scroll") => r#"{"ok":false,"error":"no wheel here"}"#.into(),
            _ => r#"{"ok":true}"#.into(),
        })
    }

    #[test]
    fn input_reaches_the_app_in_order_and_its_refusals_are_told() {
        let (stream, told) = app(answer);
        let c = Connector::new(stream).unwrap();
        assert!(c.also_messages("text") && !c.also_messages("keys"));
        c.click((0.5, 0.25), MouseButton::Left, 2).unwrap();
        c.key("W", true).unwrap();
        c.key("W", false).unwrap();
        c.key("Escape", true).unwrap();
        c.text("a \"b\"\nc").unwrap();
        let refused = c.scroll((0.5, 0.5), 0, -3).unwrap_err().to_string();
        assert!(refused.contains("no wheel here") && c.is_open(), "{refused}");
        drop(c);
        let told = told.join().unwrap();
        assert_eq!(told[1], json!({"do": "click", "x": 0.5, "y": 0.25, "button": "left", "count": 2}));
        assert_eq!((&told[2]["do"], &told[2]["key"], &told[3]["do"]), (&json!("key_down"), &json!("w"), &json!("key_up")));
        assert_eq!(told[4]["key"], "esc");
        assert_eq!(told[5]["text"], "a \"b\"\nc");
    }

    #[test]
    fn an_app_that_goes_away_or_speaks_otherwise_is_an_error() {
        let (stream, _) = app(|c| (c["do"] == "hello").then(|| r#"{"ok":true,"version":1}"#.into()));
        let c = Connector::new(stream).unwrap();
        assert!(c.move_to((0.1, 0.1)).unwrap_err().to_string().contains("closed"));
        assert!(!c.is_open() && c.move_to((0.1, 0.1)).is_err());

        let (stream, _) = app(|_| Some(r#"{"ok":true,"version":9}"#.into()));
        assert!(Connector::new(stream).err().unwrap().to_string().contains("version"));
        let (stream, _) = app(|_| Some("what?".into()));
        assert!(Connector::new(stream).is_err());
    }
}
