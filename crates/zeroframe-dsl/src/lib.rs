use zeroframe_core::MouseButton;
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ParseError {
    #[error("empty or comment line")]
    Empty,
    #[error("unknown command: {0}")]
    UnknownCommand(String),
    #[error("invalid arguments for `{cmd}`: {detail}")]
    InvalidArgs { cmd: String, detail: String },
}

/// Atomic desktop & black-box game-testing action parsed from plain-text DSL lines.
/// How long `wait_change` waits when the script does not say.
pub const DEFAULT_WAIT_CHANGE_MS: u64 = 5_000;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Action {
    Click {
        x: f64,
        y: f64,
        button: MouseButton,
        count: u8,
    },
    Move {
        x: f64,
        y: f64,
    },
    /// Relative mouse delta (for 3D FPS / TPS camera look & pointer-lock games).
    MoveRel {
        dx: f64,
        dy: f64,
        steps: u16,
    },
    Drag {
        x1: f64,
        y1: f64,
        x2: f64,
        y2: f64,
        duration_ms: u64,
    },
    Scroll {
        dx: i32,
        dy: i32,
        at: Option<(f64, f64)>,
    },
    Type {
        text: String,
    },
    /// Tap a single key or chord like `enter`, `cmd+c`, `ctrl+shift+r`, `w`.
    Press {
        keys: Vec<String>,
    },
    KeyDown {
        key: String,
    },
    KeyUp {
        key: String,
    },
    /// Hold a key or chord for `duration_ms` (e.g. `hold w+shift 1500` for sprinting in games).
    Hold {
        keys: Vec<String>,
        duration_ms: u64,
    },
    /// Wait `duration_ms` (automatically eligible for WaitBudget deduction during model turns).
    Wait {
        duration_ms: u64,
    },
    /// Wait until the screen luma grid changes significantly (e.g. loading screen finishes).
    WaitChange {
        timeout_ms: u64,
    },
    /// Wait until consecutive frames settle (animation / transition finishes).
    WaitStable {
        timeout_ms: u64,
    },
    /// Capture a labeled screenshot + trace marker for game QA reports.
    Checkpoint {
        label: String,
    },
    /// Assert a black-box visual expectation.
    Assert {
        expectation: String,
    },
    /// On-demand accessibility / UIA inspection.
    Inspect {
        at: Option<(f64, f64)>,
    },
    Say {
        text: String,
    },
    Done {
        summary: String,
    },
    Fail {
        reason: String,
    },
}

impl Action {
    pub fn to_dsl(&self) -> String {
        match self {
            Self::Click {
                x,
                y,
                button,
                count,
            } => match (button, count) {
                (MouseButton::Left, 1) => format!("click {x:.0} {y:.0}"),
                (MouseButton::Left, 2) => format!("double {x:.0} {y:.0}"),
                (MouseButton::Right, 1) => format!("right {x:.0} {y:.0}"),
                (MouseButton::Middle, 1) => format!("middle {x:.0} {y:.0}"),
                _ => format!("click {x:.0} {y:.0}"),
            },
            Self::Move { x, y } => format!("move {x:.0} {y:.0}"),
            Self::MoveRel { dx, dy, steps } => {
                if *steps <= 1 {
                    format!("move_rel {dx:.0} {dy:.0}")
                } else {
                    format!("aim {dx:.0} {dy:.0} {steps}")
                }
            }
            Self::Drag {
                x1,
                y1,
                x2,
                y2,
                duration_ms,
            } => format!("drag {x1:.0} {y1:.0} {x2:.0} {y2:.0} {duration_ms}"),
            Self::Scroll { dx, dy, at } => match at {
                Some((x, y)) => format!("scroll {dy} {dx} at {x:.0} {y:.0}"),
                None if *dx == 0 => format!("scroll {dy}"),
                None => format!("scroll {dy} {dx}"),
            },
            Self::Type { text } => format!("type {:?}", text),
            Self::Press { keys } => format!("press {}", keys.join("+")),
            Self::KeyDown { key } => format!("key_down {key}"),
            Self::KeyUp { key } => format!("key_up {key}"),
            Self::Hold { keys, duration_ms } => format!("hold {} {duration_ms}", keys.join("+")),
            Self::Wait { duration_ms } => format!("wait {duration_ms}"),
            Self::WaitChange { timeout_ms } => format!("wait_change {timeout_ms}"),
            Self::WaitStable { timeout_ms } => format!("wait_stable {timeout_ms}"),
            Self::Checkpoint { label } => format!("checkpoint {:?}", label),
            Self::Assert { expectation } => format!("assert {:?}", expectation),
            Self::Inspect { at } => match at {
                Some((x, y)) => format!("inspect {x:.0} {y:.0}"),
                None => "inspect".to_string(),
            },
            Self::Say { text } => format!("say {:?}", text),
            Self::Done { summary } => format!("done {:?}", summary),
            Self::Fail { reason } => format!("fail {:?}", reason),
        }
    }

    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Done { .. } | Self::Fail { .. })
    }

    /// Actions that send mouse or keyboard input to the target.
    pub fn is_input(&self) -> bool {
        matches!(
            self,
            Self::Click { .. }
                | Self::Move { .. }
                | Self::MoveRel { .. }
                | Self::Drag { .. }
                | Self::Scroll { .. }
                | Self::Type { .. }
                | Self::Press { .. }
                | Self::KeyDown { .. }
                | Self::KeyUp { .. }
                | Self::Hold { .. }
        )
    }
}

const KEYWORDS: &[&str] = &[
    "click",
    "tap",
    "tap_xy",
    "double",
    "double_click",
    "right",
    "right_click",
    "middle",
    "move",
    "move_rel",
    "aim",
    "drag",
    "scroll",
    "type",
    "press",
    "key",
    "hotkey",
    "key_down",
    "key_up",
    "hold",
    "wait",
    "sleep",
    "wait_change",
    "wait_stable",
    "checkpoint",
    "assert",
    "inspect",
    "say",
    "done",
    "fail",
];

/// Streaming line parser: feed SSE deltas as they arrive and immediately execute completed lines.
#[derive(Debug, Default)]
pub struct StreamingActionParser {
    pending: String,
    in_fence: bool,
}

impl StreamingActionParser {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed a streamed text chunk and immediately yield all completed actions.
    pub fn feed(&mut self, delta: &str) -> Vec<Action> {
        self.pending.push_str(delta);
        let mut actions = Vec::new();
        while let Some(pos) = self.pending.find(['\n', '\r']) {
            let line = self.pending[..pos].to_string();
            let skip = if self.pending[pos..].starts_with("\r\n") {
                2
            } else {
                1
            };
            self.pending.drain(..pos + skip);
            actions.extend(self.parse_segment_line(&line));
        }
        actions
    }

    /// Flush any final unterminated line at EOF.
    pub fn finish(&mut self) -> Vec<Action> {
        if self.pending.is_empty() {
            return Vec::new();
        }
        let line = std::mem::take(&mut self.pending);
        self.parse_segment_line(&line)
    }

    fn parse_segment_line(&mut self, raw: &str) -> Vec<Action> {
        let trimmed = raw.trim();
        if trimmed.starts_with("```") {
            self.in_fence = !self.in_fence;
            return Vec::new();
        }
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with("//") {
            return Vec::new();
        }
        parse_line_multi(trimmed)
    }
}

/// Parse an entire multi-line DSL script (ignores comments and blank lines, reports errors with line numbers).
pub fn parse_script(script: &str) -> Result<Vec<Action>, (usize, ParseError)> {
    let mut out = Vec::new();
    for (idx, raw) in script.lines().enumerate() {
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || trimmed.starts_with('#')
            || trimmed.starts_with("//")
            || trimmed.starts_with("```")
        {
            continue;
        }
        let multi = parse_line_multi(trimmed);
        if !multi.is_empty() {
            out.extend(multi);
        } else if let Err(e) = parse_line(trimmed) {
            return Err((idx + 1, e));
        }
    }
    Ok(out)
}

/// Parse a line that may contain one action or multiple actions glued together
/// (e.g. `click 500 300; wait 100` or `click 500 300press enter` from fast inference engines).
pub fn parse_line_multi(line: &str) -> Vec<Action> {
    if let Ok(single) = parse_line(line) {
        if carries_free_text(&single) {
            return vec![single];
        }
        // Still try splitting if the line has explicit separators or glued commands.
        let pieces = split_glued_commands(line);
        if pieces.len() > 1 {
            let parsed: Vec<Action> = pieces
                .iter()
                .filter_map(|p| parse_line(p.trim()).ok())
                .collect();
            if parsed.len() == pieces.len() {
                return parsed;
            }
        }
        return vec![single];
    }

    let pieces = split_glued_commands(line);
    if pieces.len() > 1 {
        let parsed: Vec<Action> = pieces
            .iter()
            .filter_map(|p| parse_line(p.trim()).ok())
            .collect();
        if parsed.len() == pieces.len() {
            return parsed;
        }
    }
    Vec::new()
}

fn carries_free_text(action: &Action) -> bool {
    matches!(
        action,
        Action::Type { .. }
            | Action::Checkpoint { .. }
            | Action::Assert { .. }
            | Action::Say { .. }
            | Action::Done { .. }
            | Action::Fail { .. }
    )
}

fn split_glued_commands(line: &str) -> Vec<&str> {
    let bytes = line.as_bytes();
    let mut pieces = Vec::new();
    let mut start = 0usize;
    let mut in_quotes = false;
    let mut escaped = false;
    let mut i = 0usize;

    while i < bytes.len() {
        let b = bytes[i];
        if escaped {
            escaped = false;
            i += 1;
            continue;
        }
        if b == b'\\' && in_quotes {
            escaped = true;
            i += 1;
            continue;
        }
        if b == b'"' {
            in_quotes = !in_quotes;
            i += 1;
            continue;
        }
        if in_quotes {
            i += 1;
            continue;
        }

        if b == b';' || b == b',' {
            let mut next = i + 1;
            while next < bytes.len() && bytes[next].is_ascii_whitespace() {
                next += 1;
            }
            if next < bytes.len() && starts_with_keyword(&line[next..]) {
                pieces.push(&line[start..i]);
                start = next;
                i = next;
                continue;
            }
        } else if b.is_ascii_digit() && i + 1 < bytes.len() && bytes[i + 1].is_ascii_alphabetic() {
            let next = i + 1;
            // Don't split unit suffixes like `500ms` or `1.5s`.
            let rest = &line[next..];
            if !rest.starts_with("ms") && !rest.starts_with("s ") && rest != "s" && starts_with_keyword(rest) {
                pieces.push(&line[start..next]);
                start = next;
                i = next;
                continue;
            }
        }
        i += 1;
    }
    pieces.push(&line[start..]);
    pieces
}

fn starts_with_keyword(s: &str) -> bool {
    let word: String = s
        .chars()
        .take_while(|c| c.is_ascii_alphabetic() || *c == '_')
        .collect::<String>()
        .to_ascii_lowercase();
    KEYWORDS.contains(&word.as_str())
}

/// Parse a single DSL action line.
pub fn parse_line(raw: &str) -> Result<Action, ParseError> {
    let line = raw.trim().trim_start_matches("- ").trim();
    if line.is_empty() || line.starts_with('#') || line.starts_with("//") {
        return Err(ParseError::Empty);
    }

    let (cmd_raw, rest) = split_cmd(line);
    let cmd = cmd_raw.to_ascii_lowercase();

    match cmd.as_str() {
        "click" | "tap" | "tap_xy" => {
            let (x, y) = parse_two_f64(&cmd, rest)?;
            Ok(Action::Click {
                x,
                y,
                button: MouseButton::Left,
                count: 1,
            })
        }
        "double" | "double_click" => {
            let (x, y) = parse_two_f64(&cmd, rest)?;
            Ok(Action::Click {
                x,
                y,
                button: MouseButton::Left,
                count: 2,
            })
        }
        "right" | "right_click" => {
            let (x, y) = parse_two_f64(&cmd, rest)?;
            Ok(Action::Click {
                x,
                y,
                button: MouseButton::Right,
                count: 1,
            })
        }
        "middle" | "middle_click" => {
            let (x, y) = parse_two_f64(&cmd, rest)?;
            Ok(Action::Click {
                x,
                y,
                button: MouseButton::Middle,
                count: 1,
            })
        }
        "move" => {
            let (x, y) = parse_two_f64(&cmd, rest)?;
            Ok(Action::Move { x, y })
        }
        "move_rel" | "aim" => {
            let parts: Vec<&str> = rest.split_whitespace().collect();
            if parts.len() < 2 {
                return Err(ParseError::InvalidArgs {
                    cmd,
                    detail: "expected `<dx> <dy> [steps]`".into(),
                });
            }
            let dx = parse_f64(&cmd, parts[0])?;
            let dy = parse_f64(&cmd, parts[1])?;
            let steps = if parts.len() >= 3 {
                parts[2].parse::<u16>().unwrap_or(1).max(1)
            } else if cmd == "aim" {
                8
            } else {
                1
            };
            Ok(Action::MoveRel { dx, dy, steps })
        }
        "drag" => {
            let parts: Vec<&str> = rest.split_whitespace().collect();
            if parts.len() < 4 {
                return Err(ParseError::InvalidArgs {
                    cmd,
                    detail: "expected `<x1> <y1> <x2> <y2> [duration_ms]`".into(),
                });
            }
            let x1 = parse_f64(&cmd, parts[0])?;
            let y1 = parse_f64(&cmd, parts[1])?;
            let x2 = parse_f64(&cmd, parts[2])?;
            let y2 = parse_f64(&cmd, parts[3])?;
            let duration_ms = parts
                .get(4)
                .and_then(|s| parse_duration_ms(s).ok())
                .unwrap_or(180);
            Ok(Action::Drag {
                x1,
                y1,
                x2,
                y2,
                duration_ms,
            })
        }
        "scroll" => {
            let parts: Vec<&str> = rest.split_whitespace().collect();
            if parts.is_empty() {
                return Err(ParseError::InvalidArgs {
                    cmd,
                    detail: "expected `<dy|up|down> [dx] [at <x> <y>]`".into(),
                });
            }
            let mut idx = 1usize;
            let dy = match parts[0].to_ascii_lowercase().as_str() {
                "up" => 5,
                "down" => -5,
                _ => parts[0]
                    .parse::<i32>()
                    .map_err(|_| ParseError::InvalidArgs {
                        cmd: cmd.clone(),
                        detail: format!("invalid scroll dy `{}`", parts[0]),
                    })?,
            };
            let mut dx = 0i32;
            let mut at = None;
            if idx < parts.len() && parts[idx].eq_ignore_ascii_case("at") {
                if idx + 2 < parts.len() {
                    at = Some((parse_f64(&cmd, parts[idx + 1])?, parse_f64(&cmd, parts[idx + 2])?));
                }
            } else if idx < parts.len() {
                if let Ok(v) = parts[idx].parse::<i32>() {
                    dx = v;
                    idx += 1;
                }
                if idx + 2 < parts.len() && parts[idx].eq_ignore_ascii_case("at") {
                    at = Some((parse_f64(&cmd, parts[idx + 1])?, parse_f64(&cmd, parts[idx + 2])?));
                }
            }
            Ok(Action::Scroll { dx, dy, at })
        }
        "type" => {
            let text = parse_text_arg(&cmd, rest)?;
            Ok(Action::Type { text })
        }
        "press" | "key" | "hotkey" => {
            let keys = parse_key_chord(&cmd, rest)?;
            Ok(Action::Press { keys })
        }
        "key_down" => {
            let key = rest.trim().to_ascii_lowercase();
            if key.is_empty() {
                return Err(ParseError::InvalidArgs {
                    cmd,
                    detail: "expected key name".into(),
                });
            }
            Ok(Action::KeyDown { key })
        }
        "key_up" => {
            let key = rest.trim().to_ascii_lowercase();
            if key.is_empty() {
                return Err(ParseError::InvalidArgs {
                    cmd,
                    detail: "expected key name".into(),
                });
            }
            Ok(Action::KeyUp { key })
        }
        "hold" => {
            let parts: Vec<&str> = rest.split_whitespace().collect();
            if parts.len() < 2 {
                return Err(ParseError::InvalidArgs {
                    cmd,
                    detail: "expected `<key[+key2]> <duration_ms>`".into(),
                });
            }
            let keys = parse_key_chord(&cmd, parts[0])?;
            let duration_ms = parse_duration_ms(parts[1]).map_err(|detail| {
                ParseError::InvalidArgs {
                    cmd: cmd.clone(),
                    detail,
                }
            })?;
            Ok(Action::Hold { keys, duration_ms })
        }
        "wait" | "sleep" => {
            let token = rest.split_whitespace().next().unwrap_or("250");
            let duration_ms = parse_duration_ms(token).map_err(|detail| {
                ParseError::InvalidArgs {
                    cmd: cmd.clone(),
                    detail,
                }
            })?;
            Ok(Action::Wait { duration_ms })
        }
        "wait_change" => {
            let timeout_ms = rest
                .split_whitespace()
                .next()
                .and_then(|t| parse_duration_ms(t).ok())
                .unwrap_or(DEFAULT_WAIT_CHANGE_MS);
            Ok(Action::WaitChange { timeout_ms })
        }
        "wait_stable" => {
            let timeout_ms = rest
                .split_whitespace()
                .next()
                .and_then(|t| parse_duration_ms(t).ok())
                .unwrap_or(3_000);
            Ok(Action::WaitStable { timeout_ms })
        }
        "checkpoint" => {
            let label = parse_text_arg(&cmd, rest)?;
            Ok(Action::Checkpoint { label })
        }
        "assert" => {
            let expectation = parse_text_arg(&cmd, rest)?;
            Ok(Action::Assert { expectation })
        }
        "inspect" => {
            let parts: Vec<&str> = rest.split_whitespace().collect();
            let at = if parts.len() >= 2 {
                Some((parse_f64(&cmd, parts[0])?, parse_f64(&cmd, parts[1])?))
            } else {
                None
            };
            Ok(Action::Inspect { at })
        }
        "say" => Ok(Action::Say {
            text: parse_text_arg(&cmd, rest)?,
        }),
        "done" => Ok(Action::Done {
            summary: if rest.trim().is_empty() {
                "completed".into()
            } else {
                parse_text_arg(&cmd, rest)?
            },
        }),
        "fail" => Ok(Action::Fail {
            reason: parse_text_arg(&cmd, rest)?,
        }),
        _ => Err(ParseError::UnknownCommand(cmd)),
    }
}

fn split_cmd(line: &str) -> (&str, &str) {
    match line.find(char::is_whitespace) {
        Some(idx) => (&line[..idx], line[idx..].trim()),
        None => (line, ""),
    }
}

fn parse_f64(cmd: &str, token: &str) -> Result<f64, ParseError> {
    token
        .trim_end_matches(',')
        .parse::<f64>()
        .map_err(|_| ParseError::InvalidArgs {
            cmd: cmd.to_string(),
            detail: format!("invalid number `{token}`"),
        })
}

fn parse_two_f64(cmd: &str, rest: &str) -> Result<(f64, f64), ParseError> {
    let parts: Vec<&str> = rest.split_whitespace().collect();
    if parts.len() < 2 {
        return Err(ParseError::InvalidArgs {
            cmd: cmd.to_string(),
            detail: "expected `<x> <y>`".into(),
        });
    }
    Ok((parse_f64(cmd, parts[0])?, parse_f64(cmd, parts[1])?))
}

fn parse_key_chord(cmd: &str, rest: &str) -> Result<Vec<String>, ParseError> {
    let token = rest.split_whitespace().next().unwrap_or("").trim();
    if token.is_empty() {
        return Err(ParseError::InvalidArgs {
            cmd: cmd.to_string(),
            detail: "expected key or chord like `w+shift` or `cmd+k`".into(),
        });
    }
    let keys: Vec<String> = token
        .split('+')
        .map(|k| k.trim().to_ascii_lowercase())
        .filter(|k| !k.is_empty())
        .collect();
    if keys.is_empty() {
        return Err(ParseError::InvalidArgs {
            cmd: cmd.to_string(),
            detail: "empty key chord".into(),
        });
    }
    Ok(keys)
}

fn parse_duration_ms(token: &str) -> Result<u64, String> {
    let t = token.trim().to_ascii_lowercase();
    if let Some(ms) = t.strip_suffix("ms") {
        let v: f64 = ms.parse().map_err(|_| format!("invalid ms `{token}`"))?;
        return Ok(v.max(0.0).round() as u64);
    }
    if let Some(s) = t.strip_suffix('s') {
        let v: f64 = s.parse().map_err(|_| format!("invalid seconds `{token}`"))?;
        return Ok((v.max(0.0) * 1000.0).round() as u64);
    }
    let v: f64 = t
        .parse()
        .map_err(|_| format!("invalid duration `{token}`"))?;
    // Heuristic: bare values <= 20 with decimal point (e.g. `wait 1.5`) are seconds; integers >= 20 are ms.
    if token.contains('.') && v <= 60.0 {
        Ok((v.max(0.0) * 1000.0).round() as u64)
    } else {
        Ok(v.max(0.0).round() as u64)
    }
}

fn parse_text_arg(cmd: &str, rest: &str) -> Result<String, ParseError> {
    let trimmed = rest.trim();
    if trimmed.is_empty() {
        return Err(ParseError::InvalidArgs {
            cmd: cmd.to_string(),
            detail: "expected quoted or plain text".into(),
        });
    }
    if trimmed.starts_with('"') && trimmed.ends_with('"') && trimmed.len() >= 2 {
        let inner = &trimmed[1..trimmed.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => out.push('\\'),
                }
            } else {
                out.push(c);
            }
        }
        return Ok(out);
    }
    Ok(trimmed.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_game_and_desktop_dsl() {
        let script = r#"
            # Black-box game smoke test
            click 500 620
            wait_change 5000
            hold w+shift 1500
            aim 120 -30 10
            type "PlayerOne_测试"
            press enter
            checkpoint "entered_lobby"
            assert "Main lobby HUD is visible"
            done "Smoke test passed"
        "#;
        let actions = parse_script(script).unwrap();
        assert_eq!(actions.len(), 9);
        assert_eq!(
            actions[2],
            Action::Hold {
                keys: vec!["w".into(), "shift".into()],
                duration_ms: 1500
            }
        );
        assert_eq!(
            actions[3],
            Action::MoveRel {
                dx: 120.0,
                dy: -30.0,
                steps: 10
            }
        );
        assert_eq!(
            actions[4],
            Action::Type {
                text: "PlayerOne_测试".into()
            }
        );
    }

    #[test]
    fn streaming_parser_handles_partial_chunks_and_glued_lines() {
        let mut p = StreamingActionParser::new();
        assert!(p.feed("click 380 ").is_empty());
        let a1 = p.feed("200press enter\nho");
        assert_eq!(
            a1,
            vec![
                Action::Click {
                    x: 380.0,
                    y: 200.0,
                    button: MouseButton::Left,
                    count: 1
                },
                Action::Press {
                    keys: vec!["enter".into()]
                },
            ]
        );
        let a2 = p.feed("ld space 0.4s; wait 200ms");
        assert!(a2.is_empty());
        let a3 = p.finish();
        assert_eq!(
            a3,
            vec![
                Action::Hold {
                    keys: vec!["space".into()],
                    duration_ms: 400
                },
                Action::Wait { duration_ms: 200 },
            ]
        );
    }
}
