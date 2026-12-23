use zeroframe_core::{CapturedFrame, CoordSpace, ExpectationCheck};

/// How many recent action results the model sees.
pub const HISTORY_LINES: usize = 10;

/// Concise system prompt kept intentionally short to minimize TTFT on every step.
pub fn build_system_prompt(coord_space: CoordSpace, game_testing: bool) -> String {
    let coord_desc = match coord_space {
        CoordSpace::Norm1000 => {
            "Coordinates: x and y are BOTH 0-1000 across the screenshot, never pixels. (0,0) is the top-left corner, (1000,1000) the bottom-right, 500 500 the centre. Example: a button 3/4 of the way down is at y=750 whatever the image height."
        }
        CoordSpace::ImagePixels => {
            "Coordinates: pixels of the attached screenshot (origin top-left)."
        }
        CoordSpace::LogicalPoints => {
            "Coordinates: global logical screen points (origin top-left)."
        }
    };

    let role = if game_testing {
        "You are ZeroFrame, an ultra-fast black-box game QA & desktop automation agent."
    } else {
        "You are ZeroFrame, an ultra-fast desktop automation agent."
    };

    format!(
        r#"{role}
{coord_desc}
Reply ONLY with plain-text action lines, one command per line. No prose, no markdown fences, no JSON.

Commands:
click <x> <y>                    left click
double <x> <y>                   double click
right <x> <y>                    right click
move <x> <y>                     move cursor
drag <x1> <y1> <x2> <y2> [ms]    drag from (x1,y1) to (x2,y2)
aim <dx> <dy> [steps]            relative mouse delta for 3D game camera
scroll <dy|up|down> [at <x> <y>] scroll wheel
type "<text>"                    type text
press <key[+key2]>               tap key or shortcut (e.g. enter, esc, cmd+k, w)
hold <key[+key2]> <ms>           hold key/chord for ms (e.g. hold w+shift 1500)
wait <ms>                        wait milliseconds
wait_change [timeout_ms]         wait until your last input visibly changes the screen
wait_stable [timeout_ms]         wait until transitions settle (looping animation ignored)
checkpoint "<label>"             record QA keyframe screenshot
assert "<expectation>"           note what you see (your claim only; it never passes a test)
done "<summary>"                 goal met on THIS screenshot (checked by a reviewer)
fail "<reason>"                  bug/crash/assertion failed

Rules:
- Emit every certain action visible on this screen in order, then stop so you see the updated screen.
- Stop immediately after an action that opens a new menu, scene, or loading screen.
- For game movement or camera control, prefer `hold <key> <ms>` and `aim <dx> <dy>`.
- Recent actions show results. "FAILED", "TIMED OUT" or "did not react" mean it did not work: do not assume it did.
- If the game appears frozen, glitched, or fails the test expectation, emit `checkpoint "bug"` then `fail "<reason>"`.
- Send `done "<summary>"` only in a reply with no input actions, once the current screenshot shows every expectation is met. A reviewer then checks each expectation on a fresh screenshot; if one is not visible, the test continues."#
    )
}

/// Per-step prompt. Everything positional is given in the model's coordinate unit only, so it is
/// never tempted to mix pixel values into 0-1000 coordinates.
pub fn build_user_prompt(
    task: &str,
    step: u32,
    frame: &CapturedFrame,
    coord_space: CoordSpace,
    reacted: Option<bool>,
    history: &[String],
) -> String {
    let mut out = format!("Task: {task}\nStep: {step}");
    if coord_space == CoordSpace::ImagePixels {
        out.push_str(&format!("\nScreenshot: {}x{} px", frame.width, frame.height));
    }
    if let Some(ref w) = frame.window {
        out.push_str(&format!("\nTarget window: {} ({})", w.title, w.app_name));
    }
    if let Some(reacted) = reacted {
        out.push_str(if reacted {
            "\nScreen reacted to your last inputs: yes"
        } else {
            "\nScreen reacted to your last inputs: NO (its own background animation is ignored)"
        });
    }
    if !history.is_empty() {
        out.push_str("\nRecent actions and results:\n");
        for line in history.iter().rev().take(HISTORY_LINES).rev() {
            out.push_str("- ");
            out.push_str(line);
            out.push('\n');
        }
    }
    out.push_str("\nEmit the next action lines:");
    out
}

pub fn build_verify_system_prompt() -> String {
    r#"You are a strict QA reviewer. A tester agent claims its goal is met. Judge ONLY from the attached screenshot, taken just now, and the measured facts.
For every numbered expectation reply exactly one line:
pass <n> "<what on the screenshot proves it>"
fail <n> "<what contradicts it>"
unsure <n> "<what is missing>"
Rules:
- pass only when the screenshot or the measured facts show it. The agent's summary and its assert lines are claims, not evidence.
- Something that only an earlier moment could show (a transition, a sound, a value that already changed back) is unsure unless the measured facts show it.
- No other text."#
        .to_string()
}

pub fn build_verify_user_prompt(
    task: &str,
    expectations: &[String],
    claim: &str,
    facts: &[String],
) -> String {
    let mut out = format!("Task: {task}\nAgent's claim (unverified): {claim}\n\nExpectations:\n");
    for (i, e) in expectations.iter().enumerate() {
        out.push_str(&format!("{}. {e}\n", i + 1));
    }
    if !facts.is_empty() {
        out.push_str("\nMeasured by the test engine:\n");
        for f in facts {
            out.push_str("- ");
            out.push_str(f);
            out.push('\n');
        }
    }
    out.push_str("\nOne verdict line per expectation:");
    out
}

/// Read the reviewer's verdict lines. Expectations it skipped or garbled are `unsure`.
pub fn parse_verdicts(reply: &str, expectations: &[String]) -> Vec<ExpectationCheck> {
    let mut found: Vec<Option<(String, String)>> = vec![None; expectations.len()];
    for line in reply.lines() {
        let line = line.trim().trim_start_matches(['-', '*', ' ']).trim();
        let mut parts = line.splitn(3, char::is_whitespace);
        let verdict = parts.next().unwrap_or("").to_ascii_lowercase();
        let verdict = verdict.trim_end_matches([':', '.']);
        if !matches!(verdict, "pass" | "fail" | "unsure") {
            continue;
        }
        let Some(n) = parts
            .next()
            .and_then(|n| n.trim_matches(['#', '.', ':', ')']).parse::<usize>().ok())
        else {
            continue;
        };
        if n == 0 || n > expectations.len() || found[n - 1].is_some() {
            continue;
        }
        let evidence = parts.next().unwrap_or("").trim().trim_matches('"').trim().to_string();
        found[n - 1] = Some((verdict.to_string(), evidence));
    }
    expectations
        .iter()
        .zip(found)
        .map(|(e, f)| {
            let (verdict, evidence) =
                f.unwrap_or_else(|| ("unsure".into(), "the reviewer gave no verdict".into()));
            ExpectationCheck {
                expectation: e.clone(),
                verdict,
                evidence,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use zeroframe_core::{CaptureMapping, DirtyRect, LumaGrid, Rect};

    fn frame() -> CapturedFrame {
        CapturedFrame {
            seq: 7,
            timestamp_ms: 0,
            width: 1280,
            height: 765,
            jpeg: Vec::new(),
            luma: LumaGrid::solid(0),
            dirty_rect: Some(DirtyRect {
                x: 640,
                y: 600,
                width: 100,
                height: 80,
                changed_cells: 90,
                change_ratio: 0.1,
            }),
            mapping: CaptureMapping::full_display(Rect::new(0.0, 0.0, 1280.0, 765.0), 1280, 765, 1280, 765, 1.0),
            window: None,
        }
    }

    #[test]
    fn normalized_prompts_never_show_pixel_values() {
        let p = build_user_prompt("open settings", 2, &frame(), CoordSpace::Norm1000, Some(false), &[]);
        for px in ["1280", "765", "640", "600"] {
            assert!(!p.contains(px), "pixel value {px} leaked into: {p}");
        }
        assert!(p.contains("reacted to your last inputs: NO"));
        let sys = build_system_prompt(CoordSpace::Norm1000, true);
        assert!(sys.contains("BOTH 0-1000") && sys.contains("never pixels"));

        let p = build_user_prompt("x", 1, &frame(), CoordSpace::ImagePixels, None, &[]);
        assert!(p.contains("1280x765 px"));
    }

    #[test]
    fn verdicts_default_to_unsure_and_only_pass_counts() {
        let exp = vec!["menu open".to_string(), "volume at 0".to_string(), "saved".to_string()];
        let v = parse_verdicts(
            "pass 1 \"menu visible\"\n- FAIL 2: \"slider at 80\"\nnonsense\npass 9 \"x\"",
            &exp,
        );
        assert_eq!(v.len(), 3);
        assert!(v[0].passed());
        assert_eq!(v[0].evidence, "menu visible");
        assert_eq!(v[1].verdict, "fail");
        assert_eq!(v[2].verdict, "unsure");
        assert!(!v[2].passed());
    }
}
