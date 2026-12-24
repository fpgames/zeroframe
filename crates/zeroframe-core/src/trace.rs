use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use chrono::Utc;
use serde::{Deserialize, Serialize};

use crate::luma::DirtyRect;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnomalyKind {
    GameFreeze,
    ProcessExited,
    ActionTimeout,
    AssertionFailed,
    ModelError,
    /// Input was refused because the target window was not in front or the point was covered.
    InputBlocked,
}

fn checked() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum TraceEvent {
    SessionStart {
        run_id: String,
        timestamp: String,
        target: String,
        task: String,
    },
    Observe {
        step: u32,
        frame_seq: u64,
        capture_ms: u64,
        width: u32,
        height: u32,
        dirty_rect: Option<DirtyRect>,
        screenshot_path: Option<String>,
    },
    Action {
        step: u32,
        dsl: String,
        exec_ms: u64,
        wait_saved_ms: u64,
        ok: bool,
        error: Option<String>,
        /// What the engine measured about the result (e.g. `TIMED OUT after 1200 ms`, `sent`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    Checkpoint {
        step: u32,
        label: String,
        screenshot_path: Option<String>,
    },
    Assertion {
        step: u32,
        expectation: String,
        passed: bool,
        /// `false` for the agent's own `assert` lines, which nothing checked.
        #[serde(default = "checked")]
        verified: bool,
        detail: String,
    },
    Anomaly {
        step: u32,
        kind: AnomalyKind,
        detail: String,
    },
    /// A click the agent asked for: where it aimed, the frames the decision rests on, whether it
    /// was sent (and if not, why) and when. Its effect follows as a `click_effect` with the same
    /// `id`.
    Click {
        step: u32,
        id: u32,
        dsl: String,
        /// Target as a share (0..1) of the captured window or display.
        at_x: f64,
        at_y: f64,
        /// The screenshot the agent planned the click on.
        observed_seq: u64,
        observed_ms: u64,
        /// The frame checked just before sending (guard on or off; absent if none was captured).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        preclick_seq: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        preclick_ms: Option<u64>,
        /// Share of the area around the target that differs from the planned-on screenshot.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_change: Option<f32>,
        /// Which click this is on the same target in the same state (1 = the first).
        attempt: u32,
        /// Of the earlier ones, how many showed no effect.
        earlier_no_effect: u32,
        sent: bool,
        /// Why it was not sent, or what was adjusted before sending.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        /// Whether the click guard could hold clicks back (off: recorded only).
        guard: bool,
        /// Unix ms when the click was decided and, if sent, when the OS took it.
        decided_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sent_ms: Option<u64>,
    },
    /// What a sent click did: `seen` (the screen changed beyond its own animation, `after_ms`
    /// after sending; a small change away from the target only once it stayed), `none` (nothing
    /// within the effect window or by the next look, or only twitches of the background) or `unknown`
    /// (another input followed before anything changed, or the run ended; or the screen changed
    /// `after_ms` after it while an earlier click was still unanswered, so either may have done it).
    ClickEffect {
        step: u32,
        id: u32,
        effect: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after_ms: Option<u64>,
        /// Cells of the 256x160 grid that differed, beyond the screen's own animation, when the
        /// change was seen: a hover highlight is a few dozen, a new page thousands.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cells: Option<u32>,
        how: String,
    },
    SessionEnd {
        timestamp: String,
        passed: bool,
        total_steps: u32,
        total_ms: u64,
        summary: String,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    /// Number of LLM / realtime model turns executed (0 for pure deterministic DSL replay).
    pub llm_turns: u32,
    /// Estimated or provider-reported text prompt tokens (system + user + history).
    pub input_text_tokens: u64,
    /// Estimated vision tokens for attached frames using standard 28x28 patch accounting.
    pub input_image_tokens: u64,
    /// Estimated or provider-reported output tokens (plain-text action lines).
    pub output_tokens: u64,
    /// Total tokens = input_text_tokens + input_image_tokens + output_tokens.
    pub total_tokens: u64,
    /// Total JPEG bytes sent across all model turns.
    pub image_bytes_sent: u64,
    /// Cumulative milliseconds saved by WaitBudget RTT deduction.
    pub wait_saved_ms: u64,
}

impl TokenUsage {
    /// Estimate token count for mixed ASCII / CJK text (cl100k / o200k / Qwen approximate density).
    pub fn estimate_text_tokens(text: &str) -> u64 {
        if text.is_empty() {
            return 0;
        }
        let mut ascii_chars = 0usize;
        let mut non_ascii_chars = 0usize;
        for ch in text.chars() {
            if ch.is_ascii() {
                ascii_chars += 1;
            } else {
                non_ascii_chars += 1;
            }
        }
        let ascii_tok = ascii_chars.div_ceil(4) as u64;
        // CJK / multi-byte scripts typically average ~0.7-1.0 tokens per character.
        let non_ascii_tok = ((non_ascii_chars * 3).div_ceil(4)) as u64;
        (ascii_tok + non_ascii_tok).max(1)
    }

    /// Standard 28x28 vision patch token estimate matching Qwen3-VL / Doubao / patch-aligned encoders.
    pub fn estimate_image_tokens(width: u32, height: u32) -> u64 {
        if width == 0 || height == 0 {
            return 0;
        }
        (width.div_ceil(28) as u64) * (height.div_ceil(28) as u64)
    }

    pub fn record_turn(
        &mut self,
        system_prompt: &str,
        user_prompt: &str,
        frame_w: u32,
        frame_h: u32,
        jpeg_bytes: usize,
        output_text: &str,
    ) {
        self.llm_turns += 1;
        let txt_in =
            Self::estimate_text_tokens(system_prompt) + Self::estimate_text_tokens(user_prompt);
        let img_in = Self::estimate_image_tokens(frame_w, frame_h);
        let out_tok = Self::estimate_text_tokens(output_text);
        self.input_text_tokens += txt_in;
        self.input_image_tokens += img_in;
        self.output_tokens += out_tok;
        self.total_tokens = self.input_text_tokens + self.input_image_tokens + self.output_tokens;
        self.image_bytes_sent += jpeg_bytes as u64;
    }

    pub fn merge(&mut self, other: &TokenUsage) {
        self.llm_turns += other.llm_turns;
        self.input_text_tokens += other.input_text_tokens;
        self.input_image_tokens += other.input_image_tokens;
        self.output_tokens += other.output_tokens;
        self.total_tokens = self.input_text_tokens + self.input_image_tokens + self.output_tokens;
        self.image_bytes_sent += other.image_bytes_sent;
        self.wait_saved_ms += other.wait_saved_ms;
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TestReport {
    pub run_id: String,
    pub task: String,
    pub passed: bool,
    pub total_steps: u32,
    pub total_actions: u32,
    pub total_ms: u64,
    pub checkpoints: Vec<String>,
    pub anomalies: Vec<String>,
    pub summary: String,
    pub trace_dir: Option<String>,
    #[serde(default)]
    pub token_usage: TokenUsage,
    /// Each expectation checked against a fresh screenshot before the run was allowed to pass.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub verification: Vec<ExpectationCheck>,
    /// `assert` lines the agent wrote. Nothing checked them, so they are not evidence of a pass.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unverified_claims: Vec<String>,
    /// Steps whose input visibly changed the screen (the screen's own animation ignored).
    #[serde(default)]
    pub screen_reactions: u32,
}

/// Verdict on one check (a precondition, a step or an expected outcome), judged from the run's
/// screenshots once the agent said it was done.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExpectationCheck {
    pub expectation: String,
    /// What was checked: `precondition`, `step 2/3` or `expected`.
    #[serde(default = "expected_kind")]
    pub kind: String,
    /// `pass`, `fail` or `unsure`. Only `pass` with evidence counts.
    pub verdict: String,
    pub evidence: String,
    /// The screenshots the reviewer cited, in the order given (e.g. `#2 step 3 (checkpoint "shop")`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub frames: Vec<String>,
}

fn expected_kind() -> String {
    "expected".into()
}

impl ExpectationCheck {
    pub fn unsure(expectation: &str, why: impl Into<String>) -> Self {
        Self {
            expectation: expectation.to_string(),
            kind: expected_kind(),
            verdict: "unsure".into(),
            evidence: why.into(),
            frames: Vec::new(),
        }
    }

    pub fn with_kind(mut self, kind: impl Into<String>) -> Self {
        self.kind = kind.into();
        self
    }

    /// The checked text, prefixed with its kind unless it is an expected outcome.
    pub fn subject(&self) -> String {
        if self.kind.is_empty() || self.kind == "expected" {
            self.expectation.clone()
        } else {
            format!("[{}] {}", self.kind, self.expectation)
        }
    }

    /// A pass needs stated evidence; a bare `pass` proves nothing.
    pub fn passed(&self) -> bool {
        self.verdict == "pass" && !self.evidence.trim().is_empty()
    }
}

/// Writes structured JSONL test traces and keyframe screenshots for black-box game QA replay.
pub struct TestTraceRecorder {
    run_id: String,
    dir: PathBuf,
    writer: BufWriter<File>,
}

impl TestTraceRecorder {
    pub fn create(base_dir: impl AsRef<Path>, run_id: impl Into<String>) -> std::io::Result<Self> {
        let run_id = run_id.into();
        let dir = base_dir.as_ref().join(&run_id);
        fs::create_dir_all(&dir)?;
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("trace.jsonl"))?;
        Ok(Self {
            run_id,
            dir,
            writer: BufWriter::new(file),
        })
    }

    pub fn run_id(&self) -> &str {
        &self.run_id
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn record(&mut self, event: &TraceEvent) -> std::io::Result<()> {
        let line = serde_json::to_string(event)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        writeln!(self.writer, "{line}")?;
        self.writer.flush()
    }

    /// Save a text file (e.g. a reviewer's prompt and reply) next to the trace.
    pub fn save_text(&self, name: &str, text: &str) -> std::io::Result<PathBuf> {
        let safe: String = name
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
            .collect();
        let path = self.dir.join(format!("{safe}.txt"));
        fs::write(&path, text)?;
        Ok(path)
    }

    pub fn save_screenshot(&self, name: &str, jpeg: &[u8]) -> std::io::Result<PathBuf> {
        let safe: String = name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let path = self.dir.join(format!("{safe}.jpg"));
        fs::write(&path, jpeg)?;
        Ok(path)
    }

    pub fn save_report(&self, report: &TestReport) -> std::io::Result<PathBuf> {
        let path = self.dir.join("report.json");
        let json = serde_json::to_string_pretty(report)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        fs::write(&path, json)?;
        Ok(path)
    }

    /// Generate and save a standalone HTML visual timeline report (`report.html`) alongside `trace.jsonl`.
    pub fn save_html_report(&mut self, report: &TestReport) -> std::io::Result<PathBuf> {
        self.writer.flush()?;
        let events = crate::report::load_trace_events(&self.dir)?;
        let html = crate::report::render_run_html(report, &events, Some(&self.dir));
        let path = self.dir.join("report.html");
        fs::write(&path, html)?;
        Ok(path)
    }

    /// Generate and save a CI-compatible JUnit XML report (`junit.xml`) alongside `report.json`.
    pub fn save_junit_xml(&self, report: &TestReport) -> std::io::Result<PathBuf> {
        let xml = crate::report::render_run_junit_xml(report);
        let path = self.dir.join("junit.xml");
        fs::write(&path, xml)?;
        Ok(path)
    }

    pub fn now_iso() -> String {
        Utc::now().to_rfc3339()
    }
}
