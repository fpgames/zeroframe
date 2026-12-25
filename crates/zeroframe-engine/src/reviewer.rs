//! The review that decides whether a run passed: asks the model, as a reviewer, whether
//! the run's screenshots show each check, in the chosen [`ReviewMode`].

use futures_util::StreamExt;
use zeroframe_core::{CoordSpace, ExpectationCheck, TokenUsage};
use zeroframe_providers::{VisionProvider, VisionRequest, stream_with_retry};

use crate::prompt::{
    Cause, CloseLook, build_close_look_system_prompt, build_close_look_user_prompt, build_verify_system_prompt_for,
    build_verify_user_prompt, parse_cause, parse_close_look, parse_verdicts,
};
use crate::review::{CheckItem, CheckKind, ReviewImage, ReviewMode};

/// Most cited screenshots one closer look shows, and most with those around them.
const CLOSE_LOOK_CITED: usize = 4;
const CLOSE_LOOK_SHOTS: usize = 6;

/// Everything the reviewer is shown.
pub struct ReviewInput<'a> {
    /// What the run was about.
    pub task: &'a str,
    pub checks: &'a [CheckItem],
    pub shots: &'a ReviewImage,
    /// The engine's input log (see [`crate::review::input_log_line`]).
    pub inputs: &'a [String],
    /// Other engine measurements.
    pub facts: &'a [String],
    /// The unit of the positions in `inputs`.
    pub coords: CoordSpace,
    pub mode: ReviewMode,
}

pub struct ReviewOutput {
    pub checks: Vec<ExpectationCheck>,
    /// Why checks are not met, as the reviewer sees it.
    pub cause: Option<Cause>,
    /// Every request and reply of this review, for the trace.
    pub transcript: String,
    /// Why there was no review: its first request failed.
    pub error: Option<String>,
}

/// Run the review. Anything not clearly shown is not a pass; a failed request makes every check
/// `unsure`.
pub async fn review(provider: &dyn VisionProvider, input: &ReviewInput<'_>, usage: &mut TokenUsage) -> ReviewOutput {
    let shots = input.shots;
    let system = build_verify_system_prompt_for(input.mode);
    let user = build_verify_user_prompt(input.task, input.checks, shots, input.inputs, input.facts, input.coords, input.mode);
    let describe_tokens = if input.mode.describes() { 40 * shots.len() as u32 } else { 0 };
    let max_tokens = 160 + 80 * input.checks.len() as u32 + describe_tokens;
    let answer = ask(provider, &system, &user, shots.pages(input.mode), max_tokens, usage).await;
    let mut transcript = transcript_entry(&format!("review ({}) by {}:{}", input.mode.name(), provider.id(), provider.model()), &system, &user, &answer);
    let error = answer.as_ref().err().map(|e| e.to_string());
    let cause = answer.as_ref().ok().and_then(|reply| parse_cause(reply));
    let mut checks = match answer {
        Ok(reply) => parse_verdicts(&reply, input.checks, shots),
        Err(e) => input
            .checks
            .iter()
            .map(|c| ExpectationCheck::unsure(&c.text, format!("the reviewer request failed: {e}")).with_kind(c.kind.name()))
            .collect(),
    };

    if input.mode == ReviewMode::CloseLook && !checks.is_empty() {
        // A failure may be a misreading: one the closer look finds met is only unsure. That it does
        // not find the check shown either speaks for the failure.
        for (item, check) in input.checks.iter().zip(checks.iter_mut()) {
            if check.verdict != "fail" {
                continue;
            }
            let cites = cited_shots(check);
            if cites.is_empty() {
                continue;
            }
            let (list, answer) = closer_look(provider, input, item, &cites, &mut transcript, usage).await;
            if answer.and_then(Result::ok).flatten() != Some(CloseLook::Pass) {
                continue;
            }
            *check = ExpectationCheck::unsure(
                &item.text,
                format!("a closer look at {list} did not confirm the failure: it found the check met (first review said: {})", check.evidence),
            )
            .with_kind(item.kind.name());
        }
        // A closer look at the passes only matters when the run would otherwise pass.
        if checks.iter().all(ExpectationCheck::passed) {
            for (item, check) in input.checks.iter().zip(checks.iter_mut()) {
                let cites = cited_shots(check);
                let (list, answer) = closer_look(provider, input, item, &cites, &mut transcript, usage).await;
                let why = match answer {
                    None => "the cited screenshots could not be shown for a closer look".to_string(),
                    Some(Ok(Some(CloseLook::Pass))) => continue,
                    Some(Ok(Some(CloseLook::Fail(why) | CloseLook::Unsure(why)))) => format!("a closer look at {list} did not confirm it: {why}"),
                    Some(Ok(None)) => format!("the closer look at {list} gave no answer"),
                    Some(Err(e)) => format!("the closer look request failed: {e}"),
                };
                *check = ExpectationCheck::unsure(&item.text, format!("{why} (first review said: {})", check.evidence))
                    .with_kind(item.kind.name());
            }
        }
    }
    ReviewOutput { checks, cause, transcript, error }
}

/// Have `item` judged again on the screenshots `cites` alone, larger, without a word of the first
/// review: their list (`#2, #5`) and what it found, `None` when the screenshots cannot be shown.
///
/// The first review often leaves out the screenshot that decides the check, so those around the
/// cited ones are shown too (what the last cited input did is on the one after it). Outcomes and the
/// last step may be about how things ended up: for those the run's last one is always there.
async fn closer_look(
    provider: &dyn VisionProvider,
    input: &ReviewInput<'_>,
    item: &CheckItem,
    cites: &[usize],
    transcript: &mut String,
    usage: &mut TokenUsage,
) -> (String, Option<Result<Option<CloseLook>, String>>) {
    let mut cites = spread_cites(cites, CLOSE_LOOK_CITED);
    let last = input.shots.len();
    let about_the_end = match item.kind {
        CheckKind::Precondition => false,
        CheckKind::Step { n, of } => n == of,
        CheckKind::Expected => true,
    };
    if about_the_end && !cites.contains(&last) {
        cites.push(last);
    }
    cites.sort_unstable();
    let cites = &with_neighbours(cites, input.shots.len(), CLOSE_LOOK_SHOTS)[..];
    let list = cites.iter().map(|c| format!("#{c}")).collect::<Vec<_>>().join(", ");
    let Some(sheet) = input.shots.close_sheet(cites) else {
        return (list, None);
    };
    let system = build_close_look_system_prompt();
    let user = build_close_look_user_prompt(item, cites, input.shots, input.inputs, input.coords);
    let max_tokens = 400 + 70 * cites.len() as u32;
    let answer = ask(provider, &system, &user, vec![sheet], max_tokens, usage).await;
    transcript.push_str(&transcript_entry(&format!("closer look: {} ({list})", item.text), &system, &user, &answer));
    (list, Some(answer.map(|reply| parse_close_look(&reply, cites))))
}

/// The screenshot numbers of a check's `#k ...` citations.
fn cited_shots(check: &ExpectationCheck) -> Vec<usize> {
    check
        .frames
        .iter()
        .filter_map(|f| {
            let digits: String = f.trim_start_matches('#').chars().take_while(char::is_ascii_digit).collect();
            digits.parse().ok()
        })
        .collect()
}

/// At most `k` citations, the first and last kept.
fn spread_cites(cites: &[usize], k: usize) -> Vec<usize> {
    if cites.len() <= k || k < 2 {
        return cites.iter().copied().take(k.max(1)).collect();
    }
    (0..k).map(|j| cites[j * (cites.len() - 1) / (k - 1)]).collect()
}

/// `shown` (in order, numbered from 1, of `of` screenshots) with those around them, `most` in all:
/// first the one after the last, then those that follow the others, then the one before the first.
fn with_neighbours(mut shown: Vec<usize>, of: usize, most: usize) -> Vec<usize> {
    let after = shown.iter().rev().map(|k| k + 1);
    let around: Vec<usize> = after.chain(shown.first().map(|k| k.saturating_sub(1))).collect();
    for k in around {
        if shown.len() < most && (1..=of).contains(&k) && !shown.contains(&k) {
            shown.push(k);
        }
    }
    shown.sort_unstable();
    shown
}

async fn ask(
    provider: &dyn VisionProvider,
    system: &str,
    user: &str,
    sheets: Vec<(Vec<u8>, u32, u32)>,
    max_tokens: u32,
    usage: &mut TokenUsage,
) -> Result<String, String> {
    for (jpeg, width, height) in &sheets {
        usage.record_image(*width, *height, jpeg.len());
    }
    let req = VisionRequest {
        system: system.to_string(),
        user: user.to_string(),
        images: sheets.into_iter().map(|s| s.0).collect(),
        max_tokens,
        temperature: 0.0,
        thorough: true,
        session_id: None,
    };
    let mut reply = String::new();
    let error = match stream_with_retry(provider, req).await {
        Ok(mut stream) => {
            let mut err = None;
            while let Some(chunk) = stream.next().await {
                match chunk {
                    Ok(d) => reply.push_str(&d),
                    Err(e) => {
                        err = Some(e.to_string());
                        break;
                    }
                }
            }
            err
        }
        Err(e) => Some(e.to_string()),
    };
    usage.record_text(system, user, &reply);
    match error {
        Some(e) if reply.trim().is_empty() => Err(e),
        _ => Ok(reply),
    }
}

fn transcript_entry(title: &str, system: &str, user: &str, answer: &Result<String, String>) -> String {
    let reply = match answer {
        Ok(r) => r.clone(),
        Err(e) => format!("(request failed: {e})"),
    };
    format!("== {title} ==\n-- system --\n{system}\n-- user --\n{user}\n-- reply --\n{reply}\n\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn citations_are_read_back_and_thinned_keeping_both_ends() {
        let c = ExpectationCheck {
            frames: vec!["#2 step 3".into(), "#5 now".into()],
            ..ExpectationCheck::unsure("x", "y")
        };
        assert_eq!(cited_shots(&c), vec![2, 5]);
        assert_eq!(spread_cites(&[1, 2, 3, 4, 5, 6, 7], 4), vec![1, 3, 5, 7]);
        assert_eq!(spread_cites(&[3, 4], 4), vec![3, 4]);
    }

    #[test]
    fn a_closer_look_takes_in_what_came_right_after_and_before() {
        assert_eq!(with_neighbours(vec![7, 8, 9], 12, 6), vec![6, 7, 8, 9, 10]);
        assert_eq!(with_neighbours(vec![6, 8], 9, 6), vec![5, 6, 7, 8, 9]);
        assert_eq!(with_neighbours(vec![2, 5, 8, 11], 12, 6), vec![2, 5, 8, 9, 11, 12]);
        assert_eq!(with_neighbours(vec![1], 1, 6), vec![1]);
    }
}
