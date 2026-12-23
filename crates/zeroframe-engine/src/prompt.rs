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
    r#"You are a strict QA reviewer. A tester agent claims its goal is met. Judge ONLY from the attached screenshots and the measured facts.
The image holds the run's screenshots in time order, each numbered in its top-left corner (left to right, then top to bottom); the last one is the screen right now.
For every numbered expectation reply exactly one line:
pass <n> #<shot>[,#<shot>...] "<what those screenshots show that proves it>"
fail <n> #<shot> "<what contradicts it>"
unsure <n> "<what is missing>"
Rules:
- pass only with evidence you can point at in the cited screenshots, cited in the order things happened. The agent's summary, its assert lines and checkpoint names are claims, not evidence.
- An expectation about an earlier moment (a screen that opened and was closed again) is judged on the screenshot of that moment. If no screenshot shows it, answer unsure.
- One line per expectation, no other text."#
        .to_string()
}

pub fn build_verify_user_prompt(
    task: &str,
    expectations: &[String],
    claim: &str,
    facts: &[String],
    shots: &[String],
) -> String {
    let mut out = format!("Task: {task}\nAgent's claim (unverified): {claim}\n\nScreenshots:\n");
    for (i, s) in shots.iter().enumerate() {
        out.push_str(&format!("#{} {s}\n", i + 1));
    }
    out.push_str("\nExpectations:\n");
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

/// `#2,#5 "text"` -> ([2, 5], "text").
fn split_citations(rest: &str) -> (Vec<usize>, String) {
    let mut cites = Vec::new();
    let mut s = rest.trim_start();
    loop {
        s = s.trim_start_matches([',', ' ', '\t']);
        let Some(after) = s.strip_prefix('#') else { break };
        let digits: String = after.chars().take_while(char::is_ascii_digit).collect();
        if digits.is_empty() {
            break;
        }
        cites.push(digits.parse().unwrap_or(0));
        s = &after[digits.len()..];
    }
    (cites, s.trim().trim_matches('"').trim().to_string())
}

/// Read the reviewer's verdict lines against the numbered screenshots `shots`. An expectation
/// that was skipped, given contradicting verdicts, passed without evidence or without a valid
/// screenshot citation is `unsure`, never a pass.
pub fn parse_verdicts(reply: &str, expectations: &[String], shots: &[String]) -> Vec<ExpectationCheck> {
    struct Seen {
        verdict: String,
        evidence: String,
        cites: Vec<usize>,
        conflict: bool,
    }
    let mut found: Vec<Option<Seen>> = (0..expectations.len()).map(|_| None).collect();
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
        if n == 0 || n > expectations.len() {
            continue;
        }
        let (cites, evidence) = split_citations(parts.next().unwrap_or(""));
        match &mut found[n - 1] {
            Some(seen) => {
                if seen.verdict != verdict {
                    seen.conflict = true;
                }
            }
            slot => {
                *slot = Some(Seen {
                    verdict: verdict.to_string(),
                    evidence,
                    cites,
                    conflict: false,
                })
            }
        }
    }
    let shot_count = shots.len().max(1);
    expectations
        .iter()
        .zip(found)
        .map(|(e, f)| {
            let Some(mut seen) = f else {
                return ExpectationCheck::unsure(e, "the reviewer gave no verdict");
            };
            if seen.conflict {
                return ExpectationCheck::unsure(e, "the reviewer gave conflicting verdicts");
            }
            if seen.cites.is_empty() && shot_count == 1 {
                seen.cites.push(1);
            }
            if let Some(bad) = seen.cites.iter().find(|&&c| c == 0 || c > shot_count) {
                return ExpectationCheck::unsure(e, format!("cited screenshot #{bad} does not exist"));
            }
            if seen.verdict == "pass" {
                if seen.evidence.is_empty() {
                    return ExpectationCheck::unsure(e, "pass without stated evidence");
                }
                if seen.cites.is_empty() {
                    return ExpectationCheck::unsure(e, "pass without citing a screenshot");
                }
                if seen.cites.windows(2).any(|w| w[1] < w[0]) {
                    return ExpectationCheck::unsure(e, "screenshots cited out of time order");
                }
            }
            ExpectationCheck {
                expectation: e.clone(),
                frames: seen
                    .cites
                    .iter()
                    .map(|&c| format!("#{c} {}", shots.get(c - 1).map_or("", String::as_str)).trim().to_string())
                    .collect(),
                verdict: seen.verdict,
                evidence: seen.evidence,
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
        let shots = vec!["step 1".to_string(), "now".to_string()];
        let v = parse_verdicts(
            "pass 1 #2 \"menu visible\"\n- FAIL 2: #1 \"slider at 80\"\nnonsense\npass 9 #1 \"x\"",
            &exp,
            &shots,
        );
        assert_eq!(v.len(), 3);
        assert!(v[0].passed());
        assert_eq!(v[0].evidence, "menu visible");
        assert_eq!(v[0].frames, vec!["#2 now"]);
        assert_eq!(v[1].verdict, "fail");
        assert_eq!(v[2].verdict, "unsure");
        assert!(!v[2].passed());
    }

    #[test]
    fn a_pass_needs_evidence_a_citation_and_no_contradiction() {
        let exp: Vec<String> = (1..=6).map(|i| format!("e{i}")).collect();
        let shots: Vec<String> = ["start", "training", "menu", "now"].iter().map(|s| s.to_string()).collect();
        let v = parse_verdicts(
            "pass 1\npass 2 #2 \"\"\npass 3 #2 \"seen\"\nfail 3 #4 \"gone\"\npass 4 \"no shot\"\npass 5 #3,#2 \"backwards\"\npass 6 #2, #3 \"training then menu\"",
            &exp,
            &shots,
        );
        assert!(v[..5].iter().all(|c| !c.passed() && c.verdict == "unsure"), "{v:#?}");
        assert!(v[2].evidence.contains("conflicting"));
        assert!(v[3].evidence.contains("citing"));
        assert!(v[4].evidence.contains("order"));
        assert!(v[5].passed());
        assert_eq!(v[5].frames, vec!["#2 training", "#3 menu"]);
        // With a single screenshot the citation is implied.
        let one = parse_verdicts("pass 1 \"visible\"", &exp[..1], &["now".to_string()]);
        assert!(one[0].passed());
        // A pass with an empty evidence string never counts, however it was built.
        let bare = ExpectationCheck { evidence: " ".into(), ..one[0].clone() };
        assert!(!bare.passed());
    }
}
