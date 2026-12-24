//! What a review means for the tester's claim that the test is done or has failed.
//!
//! The tester neither passes nor fails a run by itself. A fault of the app is one the reviewer saw;
//! a slip of the tester is handed back to be put right, and what nobody can tell from the
//! screenshots ends as not confirmed instead of as a failure of the app.

use zeroframe_core::ExpectationCheck;

use crate::prompt::Cause;

/// After this many claims the reviewer could not confirm, the run ends.
const MAX_REFUSED: u32 = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Claim {
    Done(String),
    Fail(String),
}

impl Claim {
    pub fn to_dsl(&self) -> String {
        match self {
            Claim::Done(said) => format!("done \"{said}\""),
            Claim::Fail(said) => format!("fail \"{said}\""),
        }
    }
}

/// How the run goes on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Next {
    Pass(String),
    /// The tester goes on, told this.
    GoOn(String),
    Stop { summary: String, inconclusive: bool },
}

impl Next {
    pub fn told(&self) -> &str {
        match self {
            Next::Pass(_) => "confirmed by the reviewer",
            Next::GoOn(told) => told,
            Next::Stop { summary, .. } => summary,
        }
    }
}

/// The claims of a run the reviewer did not confirm.
#[derive(Debug, Default)]
pub struct Refused {
    count: u32,
    /// The checks left open by the last review, if nothing was found wrong with the app or the test.
    open: Option<Vec<usize>>,
    /// A failure was reported although the reviewer found every check met.
    disputed: bool,
}

impl Refused {
    /// `last_step`: the tester gets no further turn.
    pub fn weigh(&mut self, claim: &Claim, checks: &[ExpectationCheck], cause: Option<&Cause>, last_step: bool) -> Next {
        let all_met = !checks.is_empty() && checks.iter().all(ExpectationCheck::passed);
        if let (true, Claim::Done(said)) = (all_met, claim) {
            return Next::Pass(said.clone());
        }
        self.count += 1;
        let failed = checks.iter().any(|c| c.verdict == "fail");
        let slip = match cause {
            Some(Cause::Tester(why)) if !all_met => Some(if why.is_empty() { "a step was left out or done wrong" } else { why }),
            _ => None,
        };
        let unmet: Vec<usize> = (0..checks.len()).filter(|&i| !checks[i].passed()).collect();
        let list = unmet
            .iter()
            .map(|&i| format!("{}. {} - {}: {}", i + 1, checks[i].subject(), checks[i].verdict, checks[i].evidence))
            .collect::<Vec<_>>()
            .join("; ");
        let open = (!failed && slip.is_none()).then_some(unmet);
        let settled = match claim {
            // Screenshots cannot tell, or show no more than the time before. Trying on could only
            // spoil what was done.
            // What the app did wrong stays wrong, too: a tester that goes on may cover it up.
            Claim::Done(_) if failed => matches!(cause, Some(Cause::App(_))),
            Claim::Done(_) => open.is_some() && (matches!(cause, Some(Cause::Unclear(_))) || self.open == open),
            Claim::Fail(_) if all_met => std::mem::replace(&mut self.disputed, true),
            Claim::Fail(_) => slip.is_none(),
        };
        self.open = open;

        if settled || last_step || self.count >= MAX_REFUSED {
            let summary = match (claim, slip) {
                (_, Some(why)) => format!("NOT CONFIRMED: the test was not carried out right: {why}. Open: {list}"),
                (Claim::Fail(said), None) if failed => format!("FAIL: {said}"),
                (Claim::Done(_), None) if failed => match cause {
                    Some(Cause::App(why)) if !why.is_empty() => format!("FAIL: {why}. {list}"),
                    _ => format!("FAIL: expectations not shown on screen after {} claims: {list}", self.count),
                },
                (Claim::Fail(said), None) if all_met => {
                    format!("NOT CONFIRMED: the tester reported \"{said}\", but the reviewer found every check met")
                }
                (Claim::Fail(said), None) => {
                    format!("NOT CONFIRMED: the tester reported \"{said}\", but the screenshots do not settle it: {list}")
                }
                (Claim::Done(_), None) => format!("NOT CONFIRMED: the screenshots do not settle: {list}"),
            };
            return Next::Stop { summary, inconclusive: !failed || slip.is_some() };
        }

        // A model tends to add the missing piece to the wrong one.
        const REDO: &str = "Adding to a wrong input does not put it right: bring the app back to how it was before the first step that went wrong (clear what was entered, close what was opened), check on the screenshot that it is, then do that step and every step after it again, completely.";
        Next::GoOn(match (claim, slip) {
            (Claim::Done(said), Some(why)) => {
                format!("done \"{said}\" -> REJECTED by the reviewer: {list}. What went wrong in the test: {why}. {REDO}")
            }
            (Claim::Done(said), None) if failed => format!("done \"{said}\" -> REJECTED by the reviewer: {list}"),
            (Claim::Done(said), None) => format!(
                "done \"{said}\" -> REJECTED by the reviewer: {list}. Nothing is known to be wrong. If more can be shown without undoing what was done, show it; otherwise say done again."
            ),
            (Claim::Fail(said), Some(why)) => {
                format!("fail \"{said}\" -> NOT ACCEPTED: the test was not carried out right: {why}. {REDO}")
            }
            (Claim::Fail(said), None) => format!(
                "fail \"{said}\" -> NOT ACCEPTED: the reviewer found every check met. Say done, or fail again if the app did something wrong that the checks leave out."
            ),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn checks(verdicts: &[&str]) -> Vec<ExpectationCheck> {
        verdicts
            .iter()
            .map(|v| ExpectationCheck { verdict: v.to_string(), ..ExpectationCheck::unsure("the total is 741", "seen".to_string()) })
            .collect()
    }

    fn done() -> Claim {
        Claim::Done("ok".into())
    }

    fn fail() -> Claim {
        Claim::Fail("wrong total".into())
    }

    fn tester() -> Option<Cause> {
        Some(Cause::Tester("pressed 1 before 7".into()))
    }

    fn stops(next: &Next) -> Option<bool> {
        match next {
            Next::Stop { inconclusive, .. } => Some(*inconclusive),
            _ => None,
        }
    }

    #[test]
    fn only_a_done_with_every_check_met_passes() {
        assert_eq!(Refused::default().weigh(&done(), &checks(&["pass"]), None, true), Next::Pass("ok".into()));
        for (claim, verdicts) in [(done(), vec!["pass", "unsure"]), (done(), vec!["fail"]), (done(), vec![]), (fail(), vec!["pass"])] {
            for last in [true, false] {
                let next = Refused::default().weigh(&claim, &checks(&verdicts), None, last);
                assert!(!matches!(next, Next::Pass(_)), "{claim:?} {verdicts:?}: {next:?}");
            }
        }
    }

    #[test]
    fn a_failure_of_the_testers_own_making_is_handed_back_and_never_blamed_on_the_app() {
        let mut refused = Refused::default();
        for _ in 0..2 {
            let Next::GoOn(told) = refused.weigh(&fail(), &checks(&["fail"]), tester().as_ref(), false) else {
                panic!("not handed back")
            };
            assert!(told.contains("pressed 1 before 7") && told.contains("again"), "{told}");
        }
        let end = refused.weigh(&fail(), &checks(&["fail"]), tester().as_ref(), false);
        assert_eq!(stops(&end), Some(true), "{end:?}");
        // No turn left to put it right.
        assert_eq!(stops(&Refused::default().weigh(&done(), &checks(&["fail"]), tester().as_ref(), true)), Some(true));
    }

    #[test]
    fn a_failure_the_reviewer_saw_stands_at_once() {
        for cause in [Some(Cause::App("adds wrong".into())), Some(Cause::Unclear(String::new())), None] {
            let end = Refused::default().weigh(&fail(), &checks(&["pass", "fail"]), cause.as_ref(), false);
            assert_eq!(end, Next::Stop { summary: "FAIL: wrong total".into(), inconclusive: false });
        }
        // Also when the tester did not notice it: going on, it might make up for what the app got wrong.
        let app = Some(Cause::App("five presses, four digits".into()));
        let Next::Stop { summary, inconclusive } = Refused::default().weigh(&done(), &checks(&["pass", "fail"]), app.as_ref(), false) else {
            panic!("the run goes on")
        };
        assert!(!inconclusive && summary.starts_with("FAIL: five presses, four digits"), "{summary}");
        assert!(matches!(Refused::default().weigh(&done(), &checks(&["fail"]), None, false), Next::GoOn(_)));
        // One nobody can see is left to a person.
        assert_eq!(stops(&Refused::default().weigh(&fail(), &checks(&["unsure"]), None, false)), Some(true));
    }

    #[test]
    fn a_failure_reported_although_every_check_is_met_is_asked_about_once() {
        let mut refused = Refused::default();
        assert!(matches!(refused.weigh(&fail(), &checks(&["pass"]), None, false), Next::GoOn(_)));
        assert_eq!(stops(&refused.weigh(&fail(), &checks(&["pass"]), None, false)), Some(true));
    }

    #[test]
    fn what_screenshots_cannot_show_is_not_asked_for_again_and_again() {
        let mut refused = Refused::default();
        assert!(matches!(refused.weigh(&done(), &checks(&["pass", "unsure"]), None, false), Next::GoOn(_)));
        assert_eq!(stops(&refused.weigh(&done(), &checks(&["pass", "unsure"]), None, false)), Some(true));
        // The reviewer says outright that it cannot be told.
        let unclear = Some(Cause::Unclear("the system's language".into()));
        let end = Refused::default().weigh(&done(), &checks(&["pass", "unsure"]), unclear.as_ref(), false);
        assert_eq!(stops(&end), Some(true), "{end:?}");
        // Another check left open, or a step left out, is something new to work on.
        let mut refused = Refused::default();
        refused.weigh(&done(), &checks(&["pass", "unsure"]), None, false);
        assert!(matches!(refused.weigh(&done(), &checks(&["unsure", "pass"]), None, false), Next::GoOn(_)));
        let mut refused = Refused::default();
        refused.weigh(&done(), &checks(&["unsure"]), tester().as_ref(), false);
        assert!(matches!(refused.weigh(&done(), &checks(&["unsure"]), tester().as_ref(), false), Next::GoOn(_)));
    }
}
