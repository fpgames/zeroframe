//! Rebuild the review of a saved run from its trace, so the review can be run again offline with
//! another model or [`ReviewMode`](crate::ReviewMode), without the game.
//!
//! The rebuilt review uses the screenshots the run saved (one per step, plus checkpoints); the
//! current screen is the last of them before the review. What was not saved is left out:
//! the animation learned while the tester thought (and, for runs before v0.1.6, the notes on
//! action results such as wait timeouts).

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use zeroframe_core::{CaptureMapping, CapturedFrame, CoordSpace, LumaGrid, Rect, TraceEvent, load_trace_events};

use crate::review::{CheckItem, CheckKind, KeyframeLog, ReviewImage, ReviewMode, checklist, input_log_text, review_log};
use crate::suite::SuiteCaseSpec;

/// Everything a rebuilt review shows the reviewer.
pub struct ReplayedReview {
    /// The step the review happened at.
    pub step: u32,
    pub task: String,
    pub checks: Vec<CheckItem>,
    pub shots: ReviewImage,
    pub inputs: Vec<String>,
    pub facts: Vec<String>,
    /// The unit of the positions in `inputs`. Runs saved without it are taken to use thousandths.
    pub coords: CoordSpace,
}

/// The case a run belongs to, when known: its checks then come from the case, not the trace.
pub struct ReplayCase<'a> {
    pub case: &'a SuiteCaseSpec,
    pub check_steps: bool,
}

/// Rebuild the review a run went through at `at_step` (default: its last review) from the
/// `trace.jsonl` and screenshots in `run_dir`, with as many screenshots as `mode` looks at.
pub fn rebuild_review(run_dir: &Path, at_step: Option<u32>, case: Option<ReplayCase<'_>>, mode: ReviewMode) -> Result<ReplayedReview> {
    let events = load_trace_events(run_dir).with_context(|| format!("cannot read {}", run_dir.join("trace.jsonl").display()))?;
    if events.is_empty() {
        bail!("no trace.jsonl events in {}", run_dir.display());
    }
    let reviews: Vec<u32> = events
        .iter()
        .filter_map(|e| match e {
            TraceEvent::Checkpoint { step, label, .. } if label == "verify" => Some(*step),
            _ => None,
        })
        .collect();
    let last_step = events
        .iter()
        .filter_map(|e| match e {
            TraceEvent::Observe { step, .. } | TraceEvent::Action { step, .. } | TraceEvent::Checkpoint { step, .. } => Some(*step),
            _ => None,
        })
        .max()
        .context("the trace has no steps")?;
    let step = at_step.or_else(|| reviews.last().copied()).unwrap_or(last_step);

    let mut keyframes = KeyframeLog::default();
    let mut now: Option<CapturedFrame> = None;
    let mut task = String::new();
    let mut coords = CoordSpace::default();
    let mut inputs: Vec<String> = Vec::new();
    let (mut sent, mut failed) = (0u32, 0u32);
    let mut anomalies: Vec<String> = Vec::new();
    let mut recorded_checks: Vec<String> = Vec::new();
    for event in &events {
        match event {
            TraceEvent::SessionStart { task: t, coords: c, .. } => {
                task = t.clone();
                coords = c.unwrap_or_default();
            }
            TraceEvent::Observe { step: s, screenshot_path: Some(path), .. } if *s <= step => {
                let frame = load_frame(run_dir, path)?;
                keyframes.observed(*s, &frame, None);
                now = Some(frame);
            }
            TraceEvent::Checkpoint { step: s, label, screenshot_path: Some(path) } if *s <= step && label != "verify" => {
                let frame = load_frame(run_dir, path)?;
                keyframes.checkpoint(*s, label, &frame, None);
                now = Some(frame);
            }
            TraceEvent::Typed { step: s, screenshot_path: Some(path) } if *s <= step => {
                keyframes.typed(*s, &load_frame(run_dir, path)?, None);
            }
            TraceEvent::Checkpoint { step: s, label, .. } if *s == step && label == "verify" => break,
            TraceEvent::Checkpoint { label, .. } if label == "verify" => keyframes.sent_back(),
            TraceEvent::Action { step: s, dsl, ok, error, note, .. } if *s <= step => {
                let Ok(action) = zeroframe_dsl::parse_line(dsl) else { continue };
                // As `ActionOutcome::history_line` words it.
                let result = match (error, note) {
                    (Some(e), _) => format!("{dsl} -> FAILED: {e}"),
                    (None, Some(n)) => format!("{dsl} -> {n}"),
                    (None, None) if *ok => format!("{dsl} -> ok"),
                    (None, None) => format!("{dsl} -> FAILED"),
                };
                if action.is_input() {
                    sent += 1;
                    failed += u32::from(!*ok);
                }
                inputs.extend(input_log_text(*s, &action, &result));
            }
            TraceEvent::Anomaly { step: s, detail, .. } if *s <= step => anomalies.push(detail.clone()),
            _ => {}
        }
    }
    // The checks the run's own review used, when the case is not given (not the suite's own
    // checks, such as required checkpoints, recorded at the same step).
    if reviews.contains(&step) {
        for event in &events {
            if let TraceEvent::Assertion { step: s, expectation, verified: true, detail, .. } = event
                && *s == step
                && ["pass: ", "fail: ", "unsure: "].iter().any(|v| detail.starts_with(v))
            {
                recorded_checks.push(expectation.clone());
            }
        }
    }
    let now = now.context("no saved screenshot of the screen at that step")?;
    let shots = keyframes.review_image_up_to(&now, None, mode.max_shots());

    let (task, checks) = match case {
        Some(ReplayCase { case, check_steps }) => {
            let steps = if check_steps { case.steps.clone() } else { Vec::new() };
            let compiled = case.compile_ai_task().unwrap_or_else(|_| task.clone());
            (
                case.review_context(check_steps),
                checklist(&compiled, &case.preconditions, &steps, &case.expected),
            )
        }
        None if !recorded_checks.is_empty() => (task.clone(), recorded_checks.iter().map(|c| parse_subject(c)).collect()),
        None => (task.clone(), checklist(&task, &[], &[], &[])),
    };
    let mut facts = vec![format!("Inputs sent: {sent} ({failed} failed)")];
    for a in anomalies.iter().rev().take(3) {
        facts.push(format!("Anomaly: {a}"));
    }
    let inputs = review_log(&inputs);
    Ok(ReplayedReview { step, task, checks, shots, inputs, facts, coords })
}

/// `[precondition] x`, `[step 2/3] x` or `x` (an expected outcome), as written by
/// [`ExpectationCheck::subject`](zeroframe_core::ExpectationCheck::subject).
fn parse_subject(subject: &str) -> CheckItem {
    let expected = || CheckItem { kind: CheckKind::Expected, text: subject.trim().to_string() };
    let Some(rest) = subject.strip_prefix('[') else { return expected() };
    let Some((kind, text)) = rest.split_once("] ") else { return expected() };
    let text = text.trim().to_string();
    if kind == "precondition" {
        return CheckItem { kind: CheckKind::Precondition, text };
    }
    if let Some((n, of)) = kind.strip_prefix("step ").and_then(|k| k.split_once('/'))
        && let (Ok(n), Ok(of)) = (n.parse(), of.parse())
    {
        return CheckItem { kind: CheckKind::Step { n, of }, text };
    }
    expected()
}

/// A saved screenshot. Paths in the trace may point where the run happened; then the file is
/// looked for next to the trace.
fn load_frame(run_dir: &Path, path: &str) -> Result<CapturedFrame> {
    let given = PathBuf::from(path);
    let path = if given.exists() {
        given
    } else {
        let name = given
            .file_name()
            .map(PathBuf::from)
            .or_else(|| path.rsplit(['/', '\\']).next().map(PathBuf::from))
            .unwrap_or_default();
        run_dir.join(name)
    };
    let jpeg = std::fs::read(&path).with_context(|| format!("cannot read screenshot {}", path.display()))?;
    let rgb = image::load_from_memory(&jpeg)
        .with_context(|| format!("cannot decode screenshot {}", path.display()))?
        .to_rgb8();
    let (w, h) = (rgb.width(), rgb.height());
    Ok(CapturedFrame {
        seq: 0,
        timestamp_ms: 0,
        width: w,
        height: h,
        luma: LumaGrid::from_rgb(rgb.as_raw(), w, h),
        jpeg,
        mapping: CaptureMapping::full_display(Rect::new(0.0, 0.0, w as f64, h as f64), w, h, w, h, 1.0),
        dirty_rect: None,
        window: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subjects_read_back_into_checks() {
        assert_eq!(parse_subject("[precondition] account test02").kind, CheckKind::Precondition);
        let step = parse_subject("[step 2/3] enter training");
        assert_eq!((step.kind, step.text.as_str()), (CheckKind::Step { n: 2, of: 3 }, "enter training"));
        let plain = parse_subject("[menu] is open");
        assert_eq!((plain.kind, plain.text.as_str()), (CheckKind::Expected, "[menu] is open"));
    }
}
