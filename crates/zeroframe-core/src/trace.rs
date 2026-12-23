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
        detail: String,
    },
    Anomaly {
        step: u32,
        kind: AnomalyKind,
        detail: String,
    },
    SessionEnd {
        timestamp: String,
        passed: bool,
        total_steps: u32,
        total_ms: u64,
        summary: String,
    },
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
