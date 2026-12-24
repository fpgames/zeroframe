//! Self-contained HTML visual timeline report and CI-friendly JUnit XML report generators
//! for single ZeroFrame runs and multi-case game QA test suites.

use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use base64::Engine;
use serde::{Deserialize, Serialize};

use crate::trace::{TestReport, TokenUsage, TraceEvent};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SuiteCaseReport {
    pub name: String,
    pub kind: String, // "dsl" | "ai"
    pub passed: bool,
    pub attempts: u32,
    pub total_ms: u64,
    pub report: TestReport,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SuiteReport {
    pub suite_id: String,
    pub name: String,
    pub timestamp: String,
    pub passed: bool,
    pub total_cases: usize,
    pub passed_cases: usize,
    pub failed_cases: usize,
    pub total_ms: u64,
    pub cases: Vec<SuiteCaseReport>,
    pub output_dir: Option<String>,
    pub html_report: Option<String>,
    pub junit_xml: Option<String>,
    #[serde(default)]
    pub token_usage: TokenUsage,
}

impl SuiteReport {
    /// Cases that count as not passed although nothing shows the app at fault.
    pub fn inconclusive_cases(&self) -> usize {
        self.cases.iter().filter(|c| !c.passed && c.report.inconclusive).count()
    }
}

/// Read all recorded `TraceEvent` entries from `<trace_dir>/trace.jsonl`.
pub fn load_trace_events(trace_dir: &Path) -> std::io::Result<Vec<TraceEvent>> {
    let path = trace_dir.join("trace.jsonl");
    if !path.exists() {
        return Ok(Vec::new());
    }
    let raw = fs::read_to_string(path)?;
    let mut events = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(ev) = serde_json::from_str::<TraceEvent>(trimmed) {
            events.push(ev);
        }
    }
    Ok(events)
}

/// Generate a single-file, self-contained HTML visual timeline report for one test run.
/// Keyframe JPEG screenshots referenced by `TraceEvent` are embedded inline as base64 data URIs
/// so the HTML file can be shared standalone or uploaded to CI artifacts.
pub fn render_run_html(
    report: &TestReport,
    events: &[TraceEvent],
    trace_dir: Option<&Path>,
) -> String {
    let mut body = String::with_capacity(8192);
    let (badge_cls, badge_txt) = match (report.passed, report.inconclusive) {
        (true, _) => ("pass", "PASSED"),
        (_, true) => ("unsure", "NOT CONFIRMED"),
        _ => ("fail", "FAILED"),
    };

    let _ = write!(
        body,
        r#"<header class="hero">
  <div>
    <div class="eyebrow">ZeroFrame Black-Box QA Visual Timeline</div>
    <h1>{}</h1>
    <p class="subtitle">Run ID: <code>{}</code> · {}</p>
  </div>
  <span class="badge {badge_cls}">{badge_txt}</span>
</header>
<section class="kpis">
  <div class="kpi"><span class="k">Duration</span><span class="v">{} ms</span></div>
  <div class="kpi"><span class="k">Steps / Turns</span><span class="v">{} / {}</span></div>
  <div class="kpi"><span class="k">Actions</span><span class="v">{}</span></div>
  <div class="kpi"><span class="k">Tokens (In/Img/Out)</span><span class="v">{}</span><span class="meta">{}/{}/{}</span></div>
  <div class="kpi"><span class="k">Checkpoints</span><span class="v">{}</span></div>
  <div class="kpi"><span class="k">Anomalies</span><span class="v {}">{}</span></div>
</section>"#,
        html_escape(&report.task),
        html_escape(&report.run_id),
        html_escape(&report.summary),
        report.total_ms,
        report.total_steps,
        report.token_usage.llm_turns,
        report.total_actions,
        report.token_usage.total_tokens,
        report.token_usage.input_text_tokens,
        report.token_usage.input_image_tokens,
        report.token_usage.output_tokens,
        report.checkpoints.len(),
        if report.anomalies.is_empty() { "" } else { "danger" },
        report.anomalies.len(),
    );

    if !report.anomalies.is_empty() {
        body.push_str(r#"<section class="card anomalies"><h2>Detected Anomalies</h2><ul>"#);
        for a in &report.anomalies {
            let _ = write!(body, "<li>{}</li>", html_escape(a));
        }
        body.push_str("</ul></section>");
    }

    if !report.verification.is_empty() {
        body.push_str(r#"<section class="card"><h2>Checked on Screen</h2><ul>"#);
        for c in &report.verification {
            let cls = if c.passed() { "pass" } else { "fail" };
            let cited = if c.frames.is_empty() {
                String::new()
            } else {
                format!(" <small>(screenshots {})</small>", html_escape(&c.frames.join(", ")))
            };
            let _ = write!(
                body,
                r#"<li><span class="tag {cls}">{}</span> {} — {}{cited}</li>"#,
                html_escape(&if c.passed() { "PASS".to_string() } else { c.verdict.to_uppercase() }),
                html_escape(&c.subject()),
                html_escape(&c.evidence)
            );
        }
        body.push_str("</ul></section>");
    }
    if !report.unverified_claims.is_empty() {
        body.push_str(
            r#"<section class="card"><h2>Model's Own Claims (not verified, not counted as passes)</h2><ul>"#,
        );
        for c in &report.unverified_claims {
            let _ = write!(body, r#"<li><span class="tag claim">CLAIM</span> {}</li>"#, html_escape(c));
        }
        body.push_str("</ul></section>");
    }

    body.push_str(r#"<section class="card"><h2>Execution Timeline</h2>"#);
    render_timeline_html(&mut body, events, trace_dir);
    body.push_str("</section>");

    wrap_html_document(&format!("ZeroFrame Report — {}", report.run_id), &body)
}

/// Generate a single-file, self-contained HTML visual report for an entire multi-case QA suite.
pub fn render_suite_html(suite: &SuiteReport) -> String {
    let mut body = String::with_capacity(16384);
    let inconclusive = suite.inconclusive_cases();
    let badge_cls = if suite.passed { "pass" } else { "fail" };
    let badge_txt = if suite.passed { "SUITE PASSED" } else { "SUITE FAILED" };

    let _ = write!(
        body,
        r#"<header class="hero">
  <div>
    <div class="eyebrow">ZeroFrame Game QA Test Suite Report</div>
    <h1>{}</h1>
    <p class="subtitle">Suite ID: <code>{}</code> · Timestamp: {}</p>
  </div>
  <span class="badge {badge_cls}">{badge_txt}</span>
</header>
<section class="kpis">
  <div class="kpi"><span class="k">Total Cases</span><span class="v">{}</span></div>
  <div class="kpi"><span class="k">Passed</span><span class="v ok">{}</span></div>
  <div class="kpi"><span class="k">Failed</span><span class="v {}">{}</span></div>
  <div class="kpi"><span class="k">Not confirmed</span><span class="v">{}</span></div>
  <div class="kpi"><span class="k">Total Duration</span><span class="v">{} ms</span></div>
  <div class="kpi"><span class="k">Total Tokens</span><span class="v">{}</span><span class="meta">{} turns · {}/{}/{} · {} KB img</span></div>
</section>"#,
        html_escape(&suite.name),
        html_escape(&suite.suite_id),
        html_escape(&suite.timestamp),
        suite.total_cases,
        suite.passed_cases,
        if suite.failed_cases > inconclusive { "danger" } else { "" },
        suite.failed_cases.saturating_sub(inconclusive),
        inconclusive,
        suite.total_ms,
        suite.token_usage.total_tokens,
        suite.token_usage.llm_turns,
        suite.token_usage.input_text_tokens,
        suite.token_usage.input_image_tokens,
        suite.token_usage.output_tokens,
        suite.token_usage.image_bytes_sent / 1024,
    );

    body.push_str(r#"<section class="card"><h2>Test Cases</h2><div class="cases">"#);
    for (idx, case) in suite.cases.iter().enumerate() {
        let (c_cls, c_txt) = match (case.passed, case.report.inconclusive) {
            (true, _) => ("pass", "PASS"),
            (_, true) => ("unsure", "NOT CONFIRMED"),
            _ => ("fail", "FAIL"),
        };
        let open_attr = if !case.passed || idx == 0 { " open" } else { "" };
        let trace_dir = case.report.trace_dir.as_deref().map(Path::new);
        let events = trace_dir
            .and_then(|d| load_trace_events(d).ok())
            .unwrap_or_default();

        let _ = write!(
            body,
            r#"<details class="case-item {c_cls}"{open_attr}>
  <summary>
    <span class="badge small {c_cls}">{c_txt}</span>
    <span class="case-title">{}</span>
    <span class="pill">{}</span>
    <span class="meta">attempts: {} · {} ms · {} actions · {} checkpoints</span>
  </summary>
  <div class="case-body">
    <p class="case-summary">{}</p>"#,
            html_escape(&case.name),
            html_escape(&case.kind.to_uppercase()),
            case.attempts,
            case.total_ms,
            case.report.total_actions,
            case.report.checkpoints.len(),
            html_escape(&case.report.summary),
        );

        if !case.report.anomalies.is_empty() {
            body.push_str(r#"<div class="anomalies-inline"><strong>Anomalies:</strong><ul>"#);
            for a in &case.report.anomalies {
                let _ = write!(body, "<li>{}</li>", html_escape(a));
            }
            body.push_str("</ul></div>");
        }

        render_timeline_html(&mut body, &events, trace_dir);
        body.push_str("</div></details>");
    }
    body.push_str("</div></section>");

    wrap_html_document(&format!("ZeroFrame Suite — {}", suite.name), &body)
}

fn render_timeline_html(out: &mut String, events: &[TraceEvent], trace_dir: Option<&Path>) {
    if events.is_empty() {
        out.push_str(r#"<p class="empty">No trace events recorded.</p>"#);
        return;
    }
    out.push_str(r#"<div class="timeline">"#);
    for ev in events {
        match ev {
            TraceEvent::SessionStart {
                run_id,
                timestamp,
                target,
                task,
                ..
            } => {
                let _ = write!(
                    out,
                    r#"<div class="ev ev-meta"><div class="ev-head"><span class="tag">START</span><code>{}</code><span class="meta">{} · {}</span></div><div class="ev-body">{}</div></div>"#,
                    html_escape(run_id),
                    html_escape(target),
                    html_escape(timestamp),
                    html_escape(task),
                );
            }
            TraceEvent::Observe {
                step,
                frame_seq,
                capture_ms,
                width,
                height,
                dirty_rect,
                screenshot_path,
            } => {
                let dirty_desc = match dirty_rect {
                    Some(d) => format!(
                        "dirty ({},{}) {}x{} · {} cells ({:.1}%)",
                        d.x,
                        d.y,
                        d.width,
                        d.height,
                        d.changed_cells,
                        d.change_ratio * 100.0
                    ),
                    None => "unchanged (0 diff)".to_string(),
                };
                let img_html = screenshot_path
                    .as_deref()
                    .and_then(|p| render_screenshot_thumb(p, trace_dir, &format!("Step {step} frame #{frame_seq}")))
                    .unwrap_or_default();
                let _ = write!(
                    out,
                    r#"<div class="ev ev-observe"><div class="ev-head"><span class="tag obs">OBSERVE</span><strong>Step {step}</strong><span class="pill">{capture_ms} ms</span><span class="meta">frame #{frame_seq} · {width}×{height} · {}</span></div>{img_html}</div>"#,
                    html_escape(&dirty_desc),
                );
            }
            TraceEvent::Action {
                step,
                dsl,
                exec_ms,
                wait_saved_ms,
                ok,
                error,
                ..
            } => {
                let status_cls = if *ok { "act-ok" } else { "act-fail" };
                let saved_pill = if *wait_saved_ms > 0 {
                    format!(r#"<span class="pill saved">-{wait_saved_ms} ms WaitBudget</span>"#)
                } else {
                    String::new()
                };
                let err_html = match error {
                    Some(e) => format!(r#"<div class="err-box">{}</div>"#, html_escape(e)),
                    None => String::new(),
                };
                let _ = write!(
                    out,
                    r#"<div class="ev ev-action {status_cls}"><div class="ev-head"><span class="tag act">ACTION</span><strong>Step {step}</strong><code class="dsl">{}</code><span class="pill">{exec_ms} ms</span>{saved_pill}</div>{err_html}</div>"#,
                    html_escape(dsl),
                );
            }
            TraceEvent::Checkpoint {
                step,
                label,
                screenshot_path,
            } => {
                let img_html = screenshot_path
                    .as_deref()
                    .and_then(|p| render_screenshot_thumb(p, trace_dir, &format!("Checkpoint: {label}")))
                    .unwrap_or_default();
                let _ = write!(
                    out,
                    r#"<div class="ev ev-checkpoint"><div class="ev-head"><span class="tag cp">CHECKPOINT</span><strong>Step {step}</strong><span>{}</span></div>{img_html}</div>"#,
                    html_escape(label),
                );
            }
            TraceEvent::Typed { step, screenshot_path } => {
                let img_html = screenshot_path
                    .as_deref()
                    .and_then(|p| render_screenshot_thumb(p, trace_dir, &format!("Step {step} after typing")))
                    .unwrap_or_default();
                let _ = write!(
                    out,
                    r#"<div class="ev ev-observe"><div class="ev-head"><span class="tag obs">TYPED</span><strong>Step {step}</strong><span class="meta">screen right after typing</span></div>{img_html}</div>"#,
                );
            }
            TraceEvent::Assertion {
                step,
                expectation,
                passed,
                verified,
                detail,
            } => {
                let (cls, lbl) = match (*verified, *passed) {
                    (false, _) => ("claim", "UNVERIFIED CLAIM"),
                    (true, true) => ("pass", "ASSERT PASS"),
                    (true, false) => ("fail", "ASSERT FAIL"),
                };
                let _ = write!(
                    out,
                    r#"<div class="ev ev-assert {cls}"><div class="ev-head"><span class="tag {cls}">{lbl}</span><strong>Step {step}</strong><span>{}</span></div><div class="ev-body">{}</div></div>"#,
                    html_escape(expectation),
                    html_escape(detail),
                );
            }
            TraceEvent::Anomaly { step, kind, detail } => {
                let _ = write!(
                    out,
                    r#"<div class="ev ev-anomaly"><div class="ev-head"><span class="tag fail">ANOMALY · {:?}</span><strong>Step {step}</strong></div><div class="ev-body">{}</div></div>"#,
                    kind,
                    html_escape(detail),
                );
            }
            TraceEvent::Click { step, dsl, sent, reason, .. } => {
                let tag = if *sent { "obs" } else { "fail" };
                let _ = write!(
                    out,
                    r#"<div class="ev ev-meta"><div class="ev-head"><span class="tag {tag}">CLICK</span><strong>Step {step}</strong><span class="meta">{} · {}</span></div></div>"#,
                    html_escape(dsl),
                    html_escape(&reason.clone().unwrap_or_else(|| if *sent { "sent".into() } else { "not sent".into() })),
                );
            }
            TraceEvent::SessionEnd {
                timestamp,
                passed,
                total_steps,
                total_ms,
                summary,
            } => {
                let cls = if *passed { "pass" } else { "fail" };
                let _ = write!(
                    out,
                    r#"<div class="ev ev-meta"><div class="ev-head"><span class="tag {cls}">END</span><span class="pill">{total_ms} ms</span><span class="meta">{total_steps} steps · {}</span></div><div class="ev-body">{}</div></div>"#,
                    html_escape(timestamp),
                    html_escape(summary),
                );
            }
        }
    }
    out.push_str("</div>");
}

fn render_screenshot_thumb(path_str: &str, trace_dir: Option<&Path>, alt: &str) -> Option<String> {
    let candidate = Path::new(path_str);
    let resolved = if candidate.exists() {
        candidate.to_path_buf()
    } else if let Some(dir) = trace_dir {
        let joined = dir.join(path_str);
        if joined.exists() {
            joined
        } else if let Some(name) = candidate.file_name() {
            let by_name = dir.join(name);
            if by_name.exists() {
                by_name
            } else {
                return None;
            }
        } else {
            return None;
        }
    } else {
        return None;
    };

    let bytes = fs::read(resolved).ok()?;
    if bytes.is_empty() {
        return None;
    }
    let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
    Some(format!(
        r#"<div class="thumb-wrap"><img class="thumb" loading="lazy" alt="{}" src="data:image/jpeg;base64,{}" onclick="openModal(this.src, this.alt)"/></div>"#,
        html_escape(alt),
        b64
    ))
}

fn wrap_html_document(title: &str, body: &str) -> String {
    format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8"/>
<meta name="viewport" content="width=device-width, initial-scale=1"/>
<title>{}</title>
<style>
:root {{
  --bg: #0b1017; --panel: #131b26; --panel-2: #182231; --border: #253449;
  --text: #e6eef8; --muted: #8ea1b8; --pass: #22c55e; --fail: #ef4444;
  --accent: #38bdf8; --warn: #f59e0b; --purple: #a855f7;
}}
* {{ box-sizing: border-box; }}
body {{ margin: 0; font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif; background: var(--bg); color: var(--text); line-height: 1.5; }}
main {{ max-width: 1120px; margin: 0 auto; padding: 28px 20px 64px; }}
.hero {{ display: flex; justify-content: space-between; align-items: flex-start; gap: 16px; margin-bottom: 20px; }}
.eyebrow {{ font-size: 12px; text-transform: uppercase; letter-spacing: .08em; color: var(--accent); font-weight: 600; }}
h1 {{ margin: 4px 0 6px; font-size: 24px; }}
h2 {{ margin: 0 0 14px; font-size: 16px; color: var(--text); }}
.subtitle {{ margin: 0; color: var(--muted); font-size: 13px; }}
code {{ background: rgba(56,189,248,.12); color: #bae6fd; padding: 2px 6px; border-radius: 5px; font-size: 12px; }}
.badge {{ padding: 6px 14px; border-radius: 999px; font-weight: 700; font-size: 12px; letter-spacing: .05em; white-space: nowrap; }}
.badge.small {{ padding: 2px 8px; font-size: 11px; }}
.badge.pass, .tag.pass {{ background: rgba(34,197,94,.16); color: #86efac; border: 1px solid rgba(34,197,94,.35); }}
.badge.unsure {{ background: rgba(245,158,11,.16); color: #fcd34d; border: 1px solid rgba(245,158,11,.35); }}
.badge.fail, .tag.fail {{ background: rgba(239,68,68,.16); color: #fca5a5; border: 1px solid rgba(239,68,68,.35); }}
.kpis {{ display: grid; grid-template-columns: repeat(auto-fit, minmax(150px, 1fr)); gap: 12px; margin-bottom: 20px; }}
.kpi {{ background: var(--panel); border: 1px solid var(--border); border-radius: 10px; padding: 14px 16px; display: flex; flex-direction: column; gap: 4px; }}
.kpi .k {{ font-size: 12px; color: var(--muted); }}
.kpi .v {{ font-size: 22px; font-weight: 700; }}
.kpi .v.ok {{ color: var(--pass); }}
.kpi .v.danger {{ color: var(--fail); }}
.card {{ background: var(--panel); border: 1px solid var(--border); border-radius: 12px; padding: 18px 20px; margin-bottom: 18px; }}
.card.anomalies {{ border-color: rgba(239,68,68,.45); background: rgba(239,68,68,.06); }}
.anomalies ul, .anomalies-inline ul {{ margin: 8px 0 0; padding-left: 20px; color: #fecaca; }}
.anomalies-inline {{ background: rgba(239,68,68,.1); border: 1px solid rgba(239,68,68,.35); border-radius: 8px; padding: 10px 12px; margin-bottom: 12px; font-size: 13px; }}
.cases {{ display: flex; flex-direction: column; gap: 12px; }}
details.case-item {{ background: var(--panel-2); border: 1px solid var(--border); border-radius: 10px; overflow: hidden; }}
details.case-item.fail {{ border-color: rgba(239,68,68,.45); }}
details.case-item > summary {{ cursor: pointer; padding: 13px 16px; display: flex; align-items: center; gap: 10px; flex-wrap: wrap; list-style: none; }}
.case-title {{ font-weight: 600; font-size: 14px; }}
.case-body {{ padding: 0 16px 16px; border-top: 1px solid var(--border); }}
.case-summary {{ color: var(--muted); font-size: 13px; margin: 12px 0; }}
.timeline {{ display: flex; flex-direction: column; gap: 10px; }}
.ev {{ background: #0f1621; border: 1px solid var(--border); border-radius: 8px; padding: 10px 12px; }}
.ev-anomaly {{ border-color: rgba(239,68,68,.55); background: rgba(239,68,68,.08); }}
.ev-action.act-fail {{ border-color: rgba(239,68,68,.45); }}
.ev-checkpoint {{ border-color: rgba(168,85,247,.4); }}
.ev-head {{ display: flex; align-items: center; gap: 8px; flex-wrap: wrap; font-size: 13px; }}
.ev-body {{ margin-top: 6px; font-size: 13px; color: var(--muted); }}
.tag {{ font-size: 10px; font-weight: 700; padding: 2px 7px; border-radius: 5px; background: rgba(148,163,184,.18); color: #cbd5e1; letter-spacing: .04em; }}
.tag.obs {{ background: rgba(56,189,248,.16); color: #7dd3fc; }}
.tag.act {{ background: rgba(245,158,11,.16); color: #fcd34d; }}
.tag.cp {{ background: rgba(168,85,247,.18); color: #d8b4fe; }}
.tag.claim {{ background: rgba(148,163,184,.16); color: #cbd5e1; border: 1px dashed rgba(148,163,184,.5); }}
.pill {{ font-size: 11px; padding: 1px 8px; border-radius: 999px; background: rgba(255,255,255,.06); color: var(--muted); }}
.pill.saved {{ background: rgba(34,197,94,.16); color: #86efac; }}
.meta {{ font-size: 12px; color: var(--muted); }}
.dsl {{ font-family: ui-monospace, SFMono-Regular, Menlo, monospace; font-size: 12px; }}
.err-box {{ margin-top: 6px; padding: 6px 10px; border-radius: 6px; background: rgba(239,68,68,.12); color: #fecaca; font-size: 12px; }}
.thumb-wrap {{ margin-top: 10px; }}
.thumb {{ max-width: 360px; max-height: 220px; border-radius: 6px; border: 1px solid var(--border); cursor: zoom-in; display: block; }}
.empty {{ color: var(--muted); font-size: 13px; }}
#modal {{ display: none; position: fixed; inset: 0; background: rgba(0,0,0,.85); z-index: 999; align-items: center; justify-content: center; flex-direction: column; padding: 24px; }}
#modal img {{ max-width: 94vw; max-height: 85vh; border-radius: 8px; border: 1px solid var(--border); }}
#modal-cap {{ margin-top: 10px; color: #cbd5e1; font-size: 13px; }}
</style>
</head>
<body>
<main>{}</main>
<div id="modal" onclick="this.style.display='none'"><img id="modal-img" alt=""/><div id="modal-cap"></div></div>
<script>
function openModal(src, alt) {{
  var m = document.getElementById('modal');
  document.getElementById('modal-img').src = src;
  document.getElementById('modal-cap').textContent = alt || '';
  m.style.display = 'flex';
}}
</script>
</body>
</html>"#,
        html_escape(title),
        body
    )
}

/// Generate a CI-friendly JUnit XML report for a single ZeroFrame run.
pub fn render_run_junit_xml(report: &TestReport) -> String {
    let errors = u32::from(!report.passed && report.inconclusive);
    let failures = u32::from(!report.passed) - errors;
    let secs = report.total_ms as f64 / 1000.0;
    let mut xml = String::with_capacity(1024);
    xml.push_str(r#"<?xml version="1.0" encoding="UTF-8"?>"#);
    xml.push('\n');
    let _ = writeln!(
        xml,
        r#"<testsuites tests="1" failures="{failures}" errors="{errors}" time="{secs:.3}">"#
    );
    let _ = writeln!(
        xml,
        r#"  <testsuite name="zeroframe" tests="1" failures="{failures}" errors="{errors}" time="{secs:.3}">"#
    );
    append_junit_testcase(&mut xml, "zeroframe", &report.task, report, report.total_ms);
    xml.push_str("  </testsuite>\n</testsuites>\n");
    xml
}

/// Generate a CI-friendly JUnit XML report for a multi-case ZeroFrame test suite.
pub fn render_suite_junit_xml(suite: &SuiteReport) -> String {
    let secs = suite.total_ms as f64 / 1000.0;
    // A test that was not carried out right or cannot be judged is an error of the test.
    let errors = suite.inconclusive_cases();
    let failures = suite.failed_cases.saturating_sub(errors);
    let mut xml = String::with_capacity(2048);
    xml.push_str(r#"<?xml version="1.0" encoding="UTF-8"?>"#);
    xml.push('\n');
    let _ = writeln!(
        xml,
        r#"<testsuites name="{}" tests="{}" failures="{failures}" errors="{errors}" time="{secs:.3}">"#,
        xml_escape(&suite.name),
        suite.total_cases
    );
    let _ = writeln!(
        xml,
        r#"  <testsuite name="{}" tests="{}" failures="{failures}" errors="{errors}" time="{secs:.3}" timestamp="{}">"#,
        xml_escape(&suite.name),
        suite.total_cases,
        xml_escape(&suite.timestamp)
    );
    for case in &suite.cases {
        let classname = format!("{}.{}", suite.name, case.kind);
        append_junit_testcase(&mut xml, &classname, &case.name, &case.report, case.total_ms);
    }
    xml.push_str("  </testsuite>\n</testsuites>\n");
    xml
}

fn append_junit_testcase(
    xml: &mut String,
    classname: &str,
    name: &str,
    report: &TestReport,
    total_ms: u64,
) {
    let secs = total_ms as f64 / 1000.0;
    let _ = writeln!(
        xml,
        r#"    <testcase classname="{}" name="{}" time="{secs:.3}">"#,
        xml_escape(classname),
        xml_escape(name),
    );
    if !report.passed {
        let unmet: Vec<String> = report
            .verification
            .iter()
            .filter(|c| !c.passed())
            .map(|c| format!("expectation not met ({}): {} - {}", c.verdict, c.subject(), c.evidence))
            .collect();
        let msg = if report.inconclusive {
            report.summary.clone()
        } else if !report.anomalies.is_empty() {
            report.anomalies.join("; ")
        } else if !unmet.is_empty() {
            unmet.join("; ")
        } else {
            report.summary.clone()
        };
        let (tag, kind) =
            if report.inconclusive { ("error", "NotConfirmed") } else { ("failure", "BlackBoxTestFailure") };
        let _ = writeln!(
            xml,
            r#"      <{tag} message="{}" type="{kind}">{}</{tag}>"#,
            xml_escape(&msg),
            xml_escape(&report.summary),
        );
    }
    let mut out = format!(
        "summary={} | steps={} | actions={} | checkpoints=[{}]",
        report.summary,
        report.total_steps,
        report.total_actions,
        report.checkpoints.join(", "),
    );
    for c in &report.verification {
        let _ = write!(out, "\nverified {}: {} - {}", c.verdict, c.subject(), c.evidence);
        if !c.frames.is_empty() {
            let _ = write!(out, " [{}]", c.frames.join(", "));
        }
    }
    for claim in &report.unverified_claims {
        let _ = write!(out, "\nmodel's own claim, not verified: {claim}");
    }
    let _ = writeln!(xml, r#"      <system-out>{}</system-out>"#, xml_escape(&out));
    if !report.anomalies.is_empty() {
        let _ = writeln!(
            xml,
            r#"      <system-err>{}</system-err>"#,
            xml_escape(&report.anomalies.join("\n")),
        );
    }
    xml.push_str("    </testcase>\n");
}

fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::luma::DirtyRect;
    use crate::trace::AnomalyKind;

    #[test]
    fn renders_html_timeline_and_junit_xml() {
        let report = TestReport {
            run_id: "run-test1".into(),
            task: "Smoke <Title> & Lobby".into(),
            passed: false,
            inconclusive: false,
            total_steps: 2,
            total_actions: 3,
            total_ms: 1450,
            checkpoints: vec!["title_ok".into()],
            anomalies: vec!["GameFreeze detected".into()],
            summary: "FAIL: frozen on loading".into(),
            trace_dir: None,
            token_usage: TokenUsage::default(),
            verification: Vec::new(),
            unverified_claims: Vec::new(),
            screen_reactions: 0,
        };
        let events = vec![
            TraceEvent::Observe {
                step: 1,
                frame_seq: 1,
                capture_ms: 2,
                width: 1280,
                height: 720,
                dirty_rect: Some(DirtyRect {
                    x: 10,
                    y: 20,
                    width: 200,
                    height: 100,
                    changed_cells: 18,
                    change_ratio: 0.045,
                }),
                screenshot_path: None,
            },
            TraceEvent::Action {
                step: 1,
                dsl: "hold w+shift 1500".into(),
                exec_ms: 1502,
                wait_saved_ms: 0,
                ok: true,
                error: None,
                note: None,
            },
            TraceEvent::Anomaly {
                step: 2,
                kind: AnomalyKind::GameFreeze,
                detail: "4 consecutive identical frames".into(),
            },
        ];

        let html = render_run_html(&report, &events, None);
        assert!(html.contains("Smoke &lt;Title&gt; &amp; Lobby"));
        assert!(html.contains("hold w+shift 1500"));
        assert!(html.contains("GameFreeze"));
        assert!(html.contains("dirty (10,20) 200x100"));

        let xml = render_run_junit_xml(&report);
        assert!(xml.contains("<testsuites tests=\"1\" failures=\"1\""));
        assert!(xml.contains("Smoke &lt;Title&gt; &amp; Lobby"));
        assert!(xml.contains("<failure message=\"GameFreeze detected\""));

        // Nothing shows the app at fault: neither a pass nor a failure.
        let open = TestReport { inconclusive: true, summary: "NOT CONFIRMED: a step was left out".into(), ..report };
        let html = render_run_html(&open, &events, None);
        assert!(html.contains("NOT CONFIRMED</span>") && !html.contains(">FAILED<"));
        let xml = render_run_junit_xml(&open);
        assert!(xml.contains("tests=\"1\" failures=\"0\" errors=\"1\""), "{xml}");
        assert!(xml.contains("<error message=\"NOT CONFIRMED: a step was left out\""), "{xml}");
    }
}
