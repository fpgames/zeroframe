use zeroframe_core::{CoordSpace, CapturedFrame};

/// Concise system prompt kept intentionally short to minimize TTFT on every step.
pub fn build_system_prompt(coord_space: CoordSpace, game_testing: bool) -> String {
    let coord_desc = match coord_space {
        CoordSpace::Norm1000 => {
            "Coordinates use normalized 0-1000 across width and 0-1000 down height of the screenshot (origin top-left)."
        }
        CoordSpace::ImagePixels => {
            "Coordinates use direct pixel coordinates of the attached screenshot (origin top-left)."
        }
        CoordSpace::LogicalPoints => {
            "Coordinates use global logical screen points (origin top-left)."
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
wait_change [timeout_ms]         wait until loading/transition changes the screen
wait_stable [timeout_ms]         wait until animation settles
checkpoint "<label>"             record QA keyframe screenshot
assert "<expectation>"           verify visual test expectation
done "<summary>"                 task or test passed
fail "<reason>"                  bug/crash/assertion failed

Rules:
- Emit every certain action visible on this screen in order, then stop so you see the updated screen.
- Stop immediately after an action that opens a new menu, scene, or loading screen.
- For game movement or camera control, prefer `hold <key> <ms>` and `aim <dx> <dy>`.
- If the game appears frozen, glitched, or fails the test expectation, emit `checkpoint "bug"` then `fail "<reason>"`.
- End with `done "<summary>"` as soon as the goal is satisfied."#
    )
}

pub fn build_user_prompt(
    task: &str,
    step: u32,
    frame: &CapturedFrame,
    history: &[String],
) -> String {
    let mut out = format!(
        "Task: {task}\nStep: {step}\nFrame: {}x{} (seq {})",
        frame.width, frame.height, frame.seq
    );
    if let Some(ref w) = frame.window {
        out.push_str(&format!("\nTarget window: {} ({})", w.title, w.app_name));
    }
    if let Some(ref d) = frame.dirty_rect {
        out.push_str(&format!(
            "\nChanged region: ({},{}) {}x{} ({:.1}%)",
            d.x,
            d.y,
            d.width,
            d.height,
            d.change_ratio * 100.0
        ));
    }
    if !history.is_empty() {
        out.push_str("\nRecent actions:\n");
        for line in history.iter().rev().take(8).rev() {
            out.push_str("- ");
            out.push_str(line);
            out.push('\n');
        }
    }
    out.push_str("\nEmit the next action lines:");
    out
}
