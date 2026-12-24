use zeroframe_core::{CapturedFrame, CoordSpace, ExpectationCheck};

use crate::review::{CheckItem, CheckKind, ReviewImage, ReviewMode};
use crate::screen::Reacted;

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
- The screenshot shows what your last inputs did once the screen had settled. Begin a reply with a wait only if something is still to come, e.g. a loading screen that has not finished.
- In a scene that runs in real time, inputs sent back to back cancel or hide each other: let each finish (`wait <ms>`) before the next, and take a `checkpoint` while the effect of one that has to be shown is on screen. Send nothing until the game takes input (a countdown, an intro).
- For game movement or camera control, prefer `hold <key> <ms>` and `aim <dx> <dy>`.
- Recent actions show results. "FAILED", "TIMED OUT" or "did not react" mean it did not work: do not assume it did.
- A result that is not as expected may be your own slip: compare what you sent with the task first, and put a slip right or do that part again.
- Only if the game itself appears frozen, glitched, or wrong after the right inputs, emit `checkpoint "bug"` then `fail "<reason>"`. A reviewer checks that too.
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
    reacted: Option<Reacted>,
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
        out.push_str(match reacted {
            Reacted::Yes => "\nScreen reacted to your last inputs: yes",
            Reacted::Barely => "\nScreen reacted to your last inputs: only a small part changed; look whether it is what you meant",
            Reacted::CannotTell => "\nScreen reacted to your last inputs: cannot be measured, most of the picture keeps moving by itself; look yourself",
            Reacted::No => "\nScreen reacted to your last inputs: NO (its own background animation is ignored)",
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

/// One line per screenshot, written before any verdict in the `describe` and `close_look` modes.
const DESCRIBE_LINE: &str = "#<shot>: <what it shows, with the text or state that tells it apart>";

/// How to judge, whatever the game and the check. Rules for one kind of screen, input or wording do
/// not belong here: they help one case and mislead the next.
const JUDGING: &str = r#"- Judge what a check is meant to establish, as a sensible human tester would, not its wording.
- What a check says was done must really have happened during the run, steps in their order; that things look right in the end does not show it. How it was triggered does not matter, unless the check is about that.
- The inputs tell what was sent, the screenshots what came of it: together they are the evidence. pass only when they show everything the check asks for.
- For something that changes, cite a screenshot before it and one after it that visibly differ, in that order.
- An input that something on the screen was in the way of, such as a dialog that had just come up, did not reach its target. Noticing that and repeating it is up to the tester: what follows from the missing input is no fault of the app.
- A slip the tester put right later in the run does not count against a check. What the app did wrong does, even if it went right another time.
- How things end is judged by the last screenshot: a result reached during the run and undone since does not hold.
- Tell a screenshot by what is on it, not by the step it was taken at.
- What is asked for only under a condition holds when that condition never came up.
- fail only when the evidence goes against what is meant. When it cannot show it, or is too small to read, answer unsure."#;

pub fn build_verify_system_prompt() -> String {
    build_verify_system_prompt_for(ReviewMode::Standard)
}

pub fn build_verify_system_prompt_for(mode: ReviewMode) -> String {
    let order = if mode.describes() {
        format!("First, before judging anything, write one line per screenshot:\n{DESCRIBE_LINE}\nThen for every numbered check exactly one line:")
    } else {
        "For every numbered check reply exactly one line:".to_string()
    };
    format!(
        r#"You are an experienced QA reviewer. Judge ONLY from the attached screenshots and what the test engine measured. Nobody's description of the run is evidence.
The attached images hold the run's screenshots in time order, each numbered in its top-left corner (left to right, then top to bottom, image after image); the last one is the screen right now.
{order}
pass <n> #<shot>[,#<shot>...] "<what those screenshots show that proves it>"
fail <n> #<shot> "<what contradicts it>"
unsure <n> "<what is missing>"
Unless every check is a pass, add one last line on why, one of
cause tester "<what the tester did wrong, left out or gave up on>"
cause app "<what the app did wrong although the right inputs were sent>"
cause unclear "<what cannot be told>"
Rules:
{JUDGING}
- Nothing but those lines."#
    )
}

/// Heads the list of screenshots.
const SHOTS_HEADER: &str = "Screenshots, as measured by the test engine (each taken at the start of its step, before that step's inputs):";

/// Heads the list of inputs. Their positions are easily taken for pixels of the image shown.
fn inputs_header(coords: CoordSpace) -> String {
    let unit = match coords {
        CoordSpace::Norm1000 => "thousandths of the window's width and height (500 500 is its centre), not pixels",
        CoordSpace::ImagePixels => "pixels of the full-size screenshot the tester saw, not of the smaller ones here",
        CoordSpace::LogicalPoints => "points of the whole desktop, not pixels of the screenshots here",
    };
    format!("\nInputs the engine sent, with results (positions are in {unit}):\n")
}

/// The reviewer's question: the task, the measured screenshots and inputs, and the checks. The
/// tester's own words (its summary, checkpoint names, assert lines) are left out.
pub fn build_verify_user_prompt(
    task: &str,
    checks: &[CheckItem],
    shots: &ReviewImage,
    inputs: &[String],
    facts: &[String],
    coords: CoordSpace,
    mode: ReviewMode,
) -> String {
    let mut out = format!("Task given to the tester:\n{}\n\n{SHOTS_HEADER}\n", task.trim());
    for line in shots.shot_lines() {
        out.push_str(&line);
        out.push('\n');
    }
    if !inputs.is_empty() {
        out.push_str(&inputs_header(coords));
        for line in inputs {
            out.push_str(line);
            out.push('\n');
        }
    }
    if !facts.is_empty() {
        out.push_str("\nOther measurements:\n");
        for f in facts {
            out.push_str("- ");
            out.push_str(f);
            out.push('\n');
        }
    }
    out.push_str("\nChecks:\n");
    for (i, c) in checks.iter().enumerate() {
        out.push_str(&format!("{}. [{}] {}\n", i + 1, c.kind.name(), c.text));
    }
    out.push_str(if mode.describes() {
        "\nFirst one line per screenshot, then one verdict line per check:"
    } else {
        "\nOne verdict line per check:"
    });
    out
}

/// `#3: lobby, 总览 tab` lines of a reply: (screenshot, description).
pub fn parse_descriptions(reply: &str) -> Vec<(usize, String)> {
    reply
        .lines()
        .filter_map(|line| {
            let line = line.trim().trim_start_matches(['-', '*', ' ']);
            let rest = line.strip_prefix('#').or_else(|| line.strip_prefix('＃'))?;
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            let text = rest[digits.len()..].trim_start().strip_prefix([':', '：'])?;
            Some((digits.parse().ok()?, text.trim().to_string()))
        })
        .collect()
}

pub fn build_close_look_system_prompt() -> String {
    format!(
        r#"You are an experienced QA reviewer. The image shows some screenshots of one test run in time order, each with its number in the run in its top-left corner. Judge one check ONLY from them and what the test engine measured.
First, before judging, write one line per screenshot:
{DESCRIBE_LINE}
Then, for each thing the check asks for, leaving none out, exactly one line:
pass #<shot>[,#<shot>...] "<what those screenshots show that proves it>"
fail #<shot> "<what contradicts it>"
unsure "<what is missing>"
Rules:
{JUDGING}
- Nothing but those lines."#
    )
}

/// The closer look at one check: the check and the screenshots `shown`, as measured by the engine.
/// What the first review said is left out: a reviewer asked to confirm it answers for its wording
/// instead of for the check.
pub fn build_close_look_user_prompt(
    check: &CheckItem,
    shown: &[usize],
    shots: &ReviewImage,
    inputs: &[String],
    coords: CoordSpace,
) -> String {
    let lines = shots.shot_lines();
    let mut out = format!("{SHOTS_HEADER}\n");
    for &k in shown {
        if let Some(line) = lines.get(k.wrapping_sub(1)) {
            out.push_str(line);
            out.push('\n');
        }
    }
    let hidden: Vec<String> = (1..=lines.len()).filter(|k| !shown.contains(k)).map(|k| format!("#{k}")).collect();
    if !hidden.is_empty() {
        out.push_str(&format!("Also taken in this run, but not in the image: {}.\n", hidden.join(", ")));
    }
    out.push_str(&format!("The run's last screenshot is #{}.\n", lines.len()));
    if !inputs.is_empty() && check.kind != CheckKind::Expected {
        out.push_str(&inputs_header(coords));
        for line in inputs {
            out.push_str(line);
            out.push('\n');
        }
    }
    out.push_str(&format!("\nCheck: [{}] {}\n", check.kind.name(), check.text));
    out.push_str("\nFirst one line per screenshot, then one verdict line for each thing the check asks for:");
    out
}

/// Who a review holds responsible for checks that are not met.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Cause {
    /// The test was not carried out right, so it says nothing about the app: what went wrong.
    Tester(String),
    /// The app did not do what it should.
    App(String),
    Unclear(String),
}

/// The `cause ...` line of a review. The last one counts.
pub fn parse_cause(reply: &str) -> Option<Cause> {
    reply.lines().rev().find_map(|line| {
        let line = line.trim().trim_start_matches(['-', '*', ' ']);
        let (word, rest) = line.split_once(char::is_whitespace)?;
        if !word.trim_end_matches(':').eq_ignore_ascii_case("cause") {
            return None;
        }
        let rest = rest.trim();
        let (who, why) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        let why = split_citations(why).1;
        match who.trim_end_matches(':').to_ascii_lowercase().as_str() {
            "tester" => Some(Cause::Tester(why)),
            "app" => Some(Cause::App(why)),
            "unclear" => Some(Cause::Unclear(why)),
            _ => None,
        }
    })
}

/// What a closer look found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloseLook {
    /// Everything the check asks for is shown.
    Pass,
    /// Something goes against it: what.
    Fail(String),
    /// Something is not shown: what.
    Unsure(String),
}

/// The conclusion from a closer look at the screenshots `shown`: only as good as its worst line, so
/// proving one of the things a check asks for does not pass the rest. `None` without any verdict.
pub fn parse_close_look(reply: &str, shown: &[usize]) -> Option<CloseLook> {
    let (mut passed, mut failed, mut unsure) = (false, Vec::new(), Vec::new());
    for line in reply.lines() {
        let line = line.trim().trim_start_matches(['-', '*', ' ']);
        let (verdict, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        let verdict = verdict.trim_end_matches([':', '.']).to_ascii_lowercase();
        if !matches!(verdict.as_str(), "pass" | "fail" | "unsure") {
            continue;
        }
        // Some reviewers number their lines.
        let rest = rest.trim_start().trim_start_matches(|c: char| c.is_ascii_digit() || ".:)".contains(c));
        let (cites, why) = split_citations(rest);
        let seen = !cites.is_empty() && cites.iter().all(|k| shown.contains(k)) && !why.is_empty();
        match verdict.as_str() {
            "pass" if seen => passed = true,
            "fail" if seen => failed.push(why),
            "unsure" if !why.is_empty() => unsure.push(why),
            "unsure" => unsure.push("not shown".into()),
            _ => unsure.push("no screenshot was named for it, or not what is on it".into()),
        }
    }
    match (failed.is_empty(), unsure.is_empty()) {
        (false, _) => Some(CloseLook::Fail(failed.join("; "))),
        (true, false) => Some(CloseLook::Unsure(unsure.join("; "))),
        (true, true) => passed.then_some(CloseLook::Pass),
    }
}

/// `#2,#5 "text"`, `#5,6,8`, `#5-#8`, `#5、#6` -> (shots, "text"). After a list separator or a
/// range sign a number belongs to the citation even without its `#`.
pub(crate) fn split_citations(rest: &str) -> (Vec<usize>, String) {
    let c: Vec<char> = rest.chars().collect();
    let n = c.len();
    let skip_ws = |mut i: usize| {
        while i < n && c[i].is_whitespace() {
            i += 1;
        }
        i
    };
    // An optional (or required) `#` and digits at `i`: (number, index after it).
    let number = |i: usize, need_hash: bool| -> Option<(usize, usize)> {
        let mut j = i;
        if j < n && (c[j] == '#' || c[j] == '＃') {
            j += 1;
        } else if need_hash {
            return None;
        }
        let digits_from = j;
        while j < n && c[j].is_ascii_digit() {
            j += 1;
        }
        (j > digits_from).then(|| (c[digits_from..j].iter().collect::<String>().parse().unwrap_or(usize::MAX), j))
    };
    let mut cites = Vec::new();
    let mut i = skip_ws(0);
    if let Some((first, after)) = number(i, true) {
        cites.push(first);
        i = after;
        loop {
            let j = skip_ws(i);
            if j >= n {
                i = j;
                break;
            }
            match c[j] {
                '-' | '–' | '—' | '~' | '～' => {
                    let Some((to, after)) = number(skip_ws(j + 1), false) else { break };
                    let from = cites.last().copied().unwrap_or(0);
                    if to > from && to - from <= 32 {
                        cites.extend(from + 1..=to);
                    } else {
                        cites.push(to);
                    }
                    i = after;
                }
                ',' | '，' | '、' | ';' | '；' | '&' | '+' | '/' => match number(skip_ws(j + 1), false) {
                    Some((v, after)) => {
                        cites.push(v);
                        i = after;
                    }
                    None => {
                        i = j + 1;
                        break;
                    }
                },
                '#' | '＃' => match number(j, true) {
                    Some((v, after)) => {
                        cites.push(v);
                        i = after;
                    }
                    None => break,
                },
                _ => break,
            }
        }
    }
    let tail: String = c[i.min(n)..].iter().collect();
    let evidence = tail
        .trim()
        .trim_start_matches([':', '：'])
        .trim()
        .trim_matches(['"', '“', '”', '「', '」'])
        .trim()
        .to_string();
    (cites, evidence)
}

/// Read the reviewer's verdict lines against the numbered screenshots. A check that was skipped,
/// given contradicting verdicts, passed without evidence or without a valid screenshot citation,
/// passed on neighbouring screenshots that are all the same picture, or a step shown done before an
/// earlier step, is `unsure`, never a pass.
pub fn parse_verdicts(reply: &str, checks: &[CheckItem], shots: &ReviewImage) -> Vec<ExpectationCheck> {
    struct Seen {
        verdict: String,
        evidence: String,
        cites: Vec<usize>,
        conflict: bool,
    }
    let mut found: Vec<Option<Seen>> = (0..checks.len()).map(|_| None).collect();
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
        let n = match n {
            n if (1..=checks.len()).contains(&n) => n,
            // With a single check every verdict is about it, whatever number it was given (the
            // screenshot's, for one).
            _ if checks.len() == 1 => 1,
            _ => continue,
        };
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
    // Screenshots of one screen (a page left and returned to) may stand for each other: which
    // visit the reviewer meant cannot be told. The earliest each citation can be, in order, or
    // `None` when no order of the visits fits.
    let earliest_in_order = |cites: &[usize]| -> Option<usize> {
        let mut at = 1;
        for &c in cites {
            at = (at..=shot_count).find(|&e| e == c || shots.same_screen(c, e))?;
        }
        Some(at)
    };
    let latest_visit = |c: usize| (c..=shot_count).rev().find(|&e| e == c || shots.same_screen(c, e)).unwrap_or(c);
    let list = |cites: &[usize]| cites.iter().map(|c| format!("#{c}")).collect::<Vec<_>>().join(", ");
    let frames_of = |cites: &[usize]| -> Vec<String> {
        cites
            .iter()
            .map(|&c| format!("#{c} {}", shots.details.get(c - 1).map_or("", String::as_str)).trim().to_string())
            .collect()
    };
    let mut cited: Vec<Vec<usize>> = Vec::with_capacity(checks.len());
    let mut out: Vec<ExpectationCheck> = checks
        .iter()
        .zip(found)
        .map(|(item, f)| {
            let unsure = |why: String| ExpectationCheck::unsure(&item.text, why).with_kind(item.kind.name());
            let check = (|| {
                let Some(mut seen) = f else {
                    return (unsure("the reviewer gave no verdict".into()), Vec::new());
                };
                if seen.conflict {
                    return (unsure("the reviewer gave conflicting verdicts".into()), Vec::new());
                }
                seen.cites.dedup();
                if seen.cites.is_empty() && shot_count == 1 {
                    seen.cites.push(1);
                }
                if let Some(bad) = seen.cites.iter().find(|&&c| c == 0 || c > shot_count) {
                    return (unsure(format!("cited screenshot #{bad} does not exist")), Vec::new());
                }
                if seen.verdict == "pass" {
                    if seen.evidence.is_empty() {
                        return (unsure("pass without stated evidence".into()), Vec::new());
                    }
                    if seen.cites.is_empty() {
                        return (unsure("pass without citing a screenshot".into()), Vec::new());
                    }
                    if earliest_in_order(&seen.cites).is_none() {
                        let mut check = unsure(format!(
                            "screenshots cited out of time order: {} (reviewer said: {})",
                            list(&seen.cites),
                            seen.evidence
                        ));
                        check.frames = frames_of(&seen.cites);
                        return (check, Vec::new());
                    }
                    // Neighbouring screenshots of one picture: nothing visibly happened between
                    // them. (A page left and come back to is fine: something else lies between.)
                    if seen.cites.len() >= 2
                        && seen.cites.windows(2).all(|w| w[1] == w[0] + 1 && shots.same_picture(w[0], w[1]))
                    {
                        let mut check = unsure(format!(
                            "the cited screenshots {} are the same picture: nothing visibly happened between them (reviewer said: {})",
                            list(&seen.cites),
                            seen.evidence
                        ));
                        check.frames = frames_of(&seen.cites);
                        return (check, Vec::new());
                    }
                }
                let check = ExpectationCheck {
                    expectation: item.text.clone(),
                    kind: item.kind.name(),
                    frames: frames_of(&seen.cites),
                    verdict: seen.verdict,
                    evidence: seen.evidence,
                };
                (check, seen.cites)
            })();
            cited.push(check.1);
            check.0
        })
        .collect();
    // Steps must be shown done in their order (counting a revisited screen as any of its visits).
    let mut latest: Option<(usize, usize, usize)> = None;
    for ((item, check), cites) in checks.iter().zip(out.iter_mut()).zip(&cited) {
        let CheckKind::Step { n, .. } = item.kind else { continue };
        let Some(&done_at) = cites.iter().max().filter(|_| check.passed()) else { continue };
        let latest_possible = cites.iter().map(|&c| latest_visit(c)).max().unwrap_or(done_at);
        match latest {
            Some((prev, prev_at, prev_earliest)) if latest_possible < prev_earliest => {
                let frames = std::mem::take(&mut check.frames);
                *check = ExpectationCheck::unsure(
                    &item.text,
                    format!(
                        "shown done (#{done_at}) before step {prev} (#{prev_at}), which comes first (reviewer said: {})",
                        check.evidence
                    ),
                )
                .with_kind(item.kind.name());
                check.frames = frames;
            }
            _ => latest = Some((n, done_at, earliest_in_order(cites).unwrap_or(done_at))),
        }
    }
    out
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
        let p = build_user_prompt("open settings", 2, &frame(), CoordSpace::Norm1000, Some(Reacted::No), &[]);
        for px in ["1280", "765", "640", "600"] {
            assert!(!p.contains(px), "pixel value {px} leaked into: {p}");
        }
        assert!(p.contains("reacted to your last inputs: NO"));
        let sys = build_system_prompt(CoordSpace::Norm1000, true);
        assert!(sys.contains("BOTH 0-1000") && sys.contains("never pixels"));

        let p = build_user_prompt("x", 1, &frame(), CoordSpace::ImagePixels, None, &[]);
        assert!(p.contains("1280x765 px"));
    }

    fn expected(texts: &[&str]) -> Vec<CheckItem> {
        texts
            .iter()
            .map(|t| CheckItem { kind: CheckKind::Expected, text: t.to_string() })
            .collect()
    }

    fn shots(labels: &[&str]) -> ReviewImage {
        ReviewImage::described(labels.iter().map(|s| s.to_string()).collect())
    }

    #[test]
    fn verdicts_default_to_unsure_and_only_pass_counts() {
        let exp = expected(&["menu open", "volume at 0", "saved"]);
        let v = parse_verdicts(
            "pass 1 #2 \"menu visible\"\n- FAIL 2: #1 \"slider at 80\"\nnonsense\npass 9 #1 \"x\"",
            &exp,
            &shots(&["step 1", "now"]),
        );
        assert_eq!(v.len(), 3);
        assert!(v[0].passed());
        assert_eq!(v[0].evidence, "menu visible");
        assert_eq!(v[0].frames, vec!["#2 now"]);
        assert_eq!(v[0].kind, "expected");
        assert_eq!(v[1].verdict, "fail");
        assert_eq!(v[2].verdict, "unsure");
        assert!(!v[2].passed());
    }

    #[test]
    fn a_single_check_is_judged_whatever_number_the_reviewer_gave_it() {
        let one = expected(&["the list shows 5 items"]);
        let labels: Vec<String> = (1..=10).map(|i| format!("step {i}")).collect();
        let sheet = shots(&labels.iter().map(String::as_str).collect::<Vec<_>>());
        // The screenshot's number written in place of the check's, twice.
        let v = parse_verdicts("pass 10 #10 \"5 items listed\"\npass 10 #10 \"list open\"", &one, &sheet);
        assert!(v[0].passed(), "{v:#?}");
        assert_eq!((v[0].evidence.as_str(), v[0].frames.len()), ("5 items listed", 1));
        // Every other rule still holds, and a verdict against it is not dropped for its number.
        let v = parse_verdicts("pass 10 \"5 items\"", &one, &sheet);
        assert!(!v[0].passed() && v[0].evidence.contains("citing"), "{v:#?}");
        let v = parse_verdicts("pass 1 #10 \"list open\"\nfail 2 #10 \"only 4 items\"", &one, &sheet);
        assert!(!v[0].passed() && v[0].evidence.contains("conflicting"), "{v:#?}");
        // With several checks nobody can tell which one was meant.
        let v = parse_verdicts("pass 10 #10 \"x\"", &expected(&["a", "b"]), &sheet);
        assert!(v.iter().all(|c| c.evidence.contains("no verdict")), "{v:#?}");
    }

    #[test]
    fn a_pass_needs_evidence_a_citation_and_no_contradiction() {
        let exp = expected(&["e1", "e2", "e3", "e4", "e5", "e6"]);
        let sheet = shots(&["start", "training", "menu", "now"]);
        let v = parse_verdicts(
            "pass 1\npass 2 #2 \"\"\npass 3 #2 \"seen\"\nfail 3 #4 \"gone\"\npass 4 \"no shot\"\npass 5 #3,#2 \"backwards\"\npass 6 #2, #3 \"training then menu\"",
            &exp,
            &sheet,
        );
        assert!(v[..5].iter().all(|c| !c.passed() && c.verdict == "unsure"), "{v:#?}");
        assert!(v[2].evidence.contains("conflicting"));
        assert!(v[3].evidence.contains("citing"));
        assert!(v[4].evidence.contains("order"));
        assert!(v[5].passed());
        assert_eq!(v[5].frames, vec!["#2 training", "#3 menu"]);
        // With a single screenshot the citation is implied.
        let one = parse_verdicts("pass 1 \"visible\"", &exp[..1], &shots(&["now"]));
        assert!(one[0].passed());
        // A pass with an empty evidence string never counts, however it was built.
        let bare = ExpectationCheck { evidence: " ".into(), ..one[0].clone() };
        assert!(!bare.passed());
    }

    #[test]
    fn a_closer_look_answers_for_the_check_itself() {
        let sheet = shots(&["step 1", "step 2", "now"]);
        let check = CheckItem { kind: CheckKind::Precondition, text: "account test02".into() };
        let inputs = ["step 1: type \"test02\" -> sent".to_string()];
        let ask = |shown: &[usize]| build_close_look_user_prompt(&check, shown, &sheet, &inputs, CoordSpace::Norm1000);
        let user = ask(&[1, 2]);
        assert!(user.contains("#1 step 1\n#2 step 2"), "{user}");
        assert!(user.contains("Check: [precondition] account test02\n"), "{user}");
        // It knows that the run went on after what it is shown.
        assert!(user.contains("not in the image: #3.\nThe run's last screenshot is #3."), "{user}");
        assert!(!ask(&[1, 2, 3]).contains("not in the image"));
        // It is not asked to agree with anybody.
        for text in [&user, &build_close_look_system_prompt()] {
            assert!(!text.contains("first review") && !text.contains("confirm") && !text.contains("reject"), "{text}");
        }
    }

    #[test]
    fn a_closer_look_is_as_good_as_its_worst_line() {
        let look = |reply: &str| parse_close_look(reply, &[2, 3]);
        assert_eq!(look("#2: menu\n#3: lobby\npass #2 \"menu\"\n- PASS 2: #2,#3 \"lobby\""), Some(CloseLook::Pass));
        assert_eq!(look("pass #2 \"menu\"\nunsure \"no lobby\""), Some(CloseLook::Unsure("no lobby".into())));
        assert_eq!(look("unsure \"no lobby\"\nfail #3 \"an error\"\npass #2 \"menu\""), Some(CloseLook::Fail("an error".into())));
        // Nothing named, nothing said, or a screenshot that was not shown.
        for reply in ["pass \"menu\"", "pass #2", "pass #1 \"menu\"", "fail #9 \"gone\""] {
            assert!(matches!(look(reply), Some(CloseLook::Unsure(_))), "{reply}");
        }
        assert_eq!(look("#2: menu\nlooks fine"), None);
    }

    #[test]
    fn a_review_tells_a_slip_of_the_tester_from_a_fault_of_the_app() {
        let cause = |reply: &str| parse_cause(reply);
        assert_eq!(
            cause("fail 1 #2 \"999\"\ncause tester \"pressed 1, 4, 7 instead of 7, 4, 1\""),
            Some(Cause::Tester("pressed 1, 4, 7 instead of 7, 4, 1".into()))
        );
        assert_eq!(cause("- Cause: APP: \"the total is wrong\""), Some(Cause::App("the total is wrong".into())));
        assert_eq!(cause("cause unclear"), Some(Cause::Unclear(String::new())));
        assert_eq!(cause("pass 1 #2 \"the cause is shown\"\ncause of it \"x\""), None);
        // A cause is no verdict.
        let v = parse_verdicts("cause tester \"x\"", &expected(&["e1"]), &shots(&["now"]));
        assert_eq!(v[0].evidence, "the reviewer gave no verdict");
    }

    #[test]
    fn every_review_judges_by_the_same_rules() {
        for text in [
            build_verify_system_prompt(),
            build_verify_system_prompt_for(ReviewMode::Describe),
            build_close_look_system_prompt(),
        ] {
            assert!(text.contains(JUDGING), "{text}");
        }
    }

    #[test]
    fn citation_lists_and_ranges_are_read_whole() {
        let cases: &[(&str, &[usize], &str)] = &[
            ("#5,6,8 \"a\"", &[5, 6, 8], "a"),
            ("#5, 6, 8 \"a\"", &[5, 6, 8], "a"),
            ("#5-#8 \"a\"", &[5, 6, 7, 8], "a"),
            ("#5-8 a", &[5, 6, 7, 8], "a"),
            ("#5–7 \"a\"", &[5, 6, 7], "a"),
            ("#5、#6 “a”", &[5, 6], "a"),
            ("#5 #6 \"a\"", &[5, 6], "a"),
            ("#2, \"a\"", &[2], "a"),
            ("#3: \"3 enemies left\"", &[3], "3 enemies left"),
            ("#3 3 enemies left", &[3], "3 enemies left"),
            ("#8-#5 \"a\"", &[8, 5], "a"),
            ("\"no shot\"", &[], "no shot"),
        ];
        for (text, want, evidence) in cases {
            let (cites, ev) = split_citations(text);
            assert_eq!(&cites, want, "{text}");
            assert_eq!(ev, *evidence, "{text}");
        }
        // Every listed screenshot is checked, so a missing one is caught.
        let exp = expected(&["e1"]);
        let v = parse_verdicts("pass 1 #2,3,9 \"x\"", &exp, &shots(&["a", "b", "c", "now"]));
        assert!(v[0].evidence.contains("#9 does not exist"), "{v:#?}");
        let v = parse_verdicts("pass 1 #3,2 \"x\"", &exp, &shots(&["a", "b", "c", "now"]));
        assert!(v[0].evidence.contains("order"), "{v:#?}");
    }

    #[test]
    fn steps_must_be_shown_in_order_and_identical_shots_prove_no_change() {
        let checks = vec![
            CheckItem { kind: CheckKind::Precondition, text: "account test02".into() },
            CheckItem { kind: CheckKind::Step { n: 1, of: 2 }, text: "switch account".into() },
            CheckItem { kind: CheckKind::Step { n: 2, of: 2 }, text: "enter training".into() },
            CheckItem { kind: CheckKind::Expected, text: "character moved".into() },
        ];
        let sheet = shots(&["a", "b", "c", "now"]);
        let v = parse_verdicts(
            "pass 1 #1 \"test02 typed\"\npass 2 #3 \"account list shows test02\"\npass 3 #2 \"training\"\npass 4 #3,#4 \"moved left\"",
            &checks,
            &sheet,
        );
        assert!(v[0].passed() && v[1].passed() && v[3].passed(), "{v:#?}");
        assert_eq!(v[0].kind, "precondition");
        assert_eq!(v[2].kind, "step 2/2");
        assert!(!v[2].passed() && v[2].evidence.contains("before step 1"), "{v:#?}");

        // Neighbouring screenshots of one picture show that nothing visibly happened.
        let img = ReviewImage::described_with_same(vec!["a".into(), "b".into(), "now".into()], &[(1, 2)]);
        let v = parse_verdicts("pass 1 #1,#2 \"jumped then moved left\"", &checks[3..], &img);
        assert!(!v[0].passed() && v[0].evidence.contains("same picture"), "{v:#?}");
        let v = parse_verdicts("pass 1 #2,#3 \"moved left\"", &checks[3..], &img);
        assert!(v[0].passed(), "{v:#?}");
        // A page left and come back to (#1 and #3 one picture, #2 in between) is fine for a state.
        let img = first_and_last_identical();
        let v = parse_verdicts("pass 1 #1,#3 \"the lobby before and after\"", &checks[3..], &img);
        assert!(v[0].passed(), "{v:#?}");

        // A screen the run returns to may stand for any of its visits: a step shown on the lobby
        // the run ends on (#4, the same screen as #1) is not out of order.
        let labels: Vec<String> = ["a", "b", "c", "now"].iter().map(|s| s.to_string()).collect();
        let img = ReviewImage::described_with_same_screen(labels.clone(), &[(1, 4)]);
        let v = parse_verdicts(
            "pass 1 #1 \"test02 typed\"\npass 2 #4 \"lobby with test02\"\npass 3 #3 \"training\"\npass 4 #3,#4 \"moved left\"",
            &checks,
            &img,
        );
        assert!(v.iter().all(ExpectationCheck::passed), "{v:#?}");
        let v = parse_verdicts("pass 1 #4,#2 \"lobby, then the shop\"", &checks[3..], &img);
        assert!(v[0].passed(), "{v:#?}");
        // Without a revisit the order still counts.
        let img = ReviewImage::described(labels);
        let v = parse_verdicts("pass 1 #3,#2 \"lobby, then the shop\"", &checks[3..], &img);
        assert!(!v[0].passed() && v[0].evidence.contains("out of time order: #3, #2 (reviewer said: lobby, then the shop)"), "{v:#?}");
        assert_eq!(v[0].frames.len(), 2, "the reviewer's citations are kept: {v:#?}");
        let v = parse_verdicts("pass 1 #1 \"test02 typed\"\npass 2 #4 \"lobby\"\npass 3 #3 \"training\"", &checks[..3], &img);
        assert!(!v[2].passed() && v[2].evidence.contains("before step 1"), "{v:#?}");
    }

    /// step 1, step 2, now - where `now` repeats step 1.
    fn first_and_last_identical() -> ReviewImage {
        let mut log = crate::review::KeyframeLog::default();
        let mut a = frame();
        a.jpeg = tiny_jpeg(0);
        log.observed(1, &a, None);
        let mut b = frame();
        b.luma = LumaGrid::solid(200);
        b.jpeg = tiny_jpeg(200);
        log.observed(2, &b, None);
        let img = log.review_image(&a, None);
        assert_eq!(img.labels, vec!["step 1", "step 2", "now"]);
        assert!(img.same_picture(1, 3) && !img.same_picture(1, 2));
        assert!(img.shot_lines()[2].ends_with("100% of the picture differs from #2"), "{:?}", img.shot_lines());
        img
    }

    fn tiny_jpeg(shade: u8) -> Vec<u8> {
        let img = image::RgbImage::from_pixel(64, 40, image::Rgb([shade, shade, shade]));
        let mut out = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 80)
            .encode(img.as_raw(), 64, 40, image::ExtendedColorType::Rgb8)
            .unwrap();
        out
    }
}
