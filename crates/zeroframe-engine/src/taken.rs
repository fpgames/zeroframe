//! Which kinds of input an app is known to take in background mode.
//!
//! An app may take typed characters from window messages while it reads the mouse from the hardware.
//! Clicks that do nothing are then no sign that it hangs, although typing worked.

use std::collections::BTreeSet;

use zeroframe_dsl::Action;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Pointer,
    Keys,
    Text,
}

fn kind_of(action: &Action) -> Option<Kind> {
    match action {
        a if !a.is_input() => None,
        Action::Type { .. } => Some(Kind::Text),
        Action::Press { .. } | Action::Hold { .. } | Action::KeyDown { .. } | Action::KeyUp { .. } => Some(Kind::Keys),
        _ => Some(Kind::Pointer),
    }
}

/// Input that a window which takes it nearly always answers with something to see. Moving the pointer
/// or letting go of a key often changes nothing, so silence after it says nothing.
fn shows_itself(action: &Action) -> bool {
    action.is_input() && !matches!(action, Action::Move { .. } | Action::KeyUp { .. })
}

#[derive(Debug, Default)]
pub struct TakenInput {
    /// Kinds that had an effect.
    proven: BTreeSet<Kind>,
    /// Kinds sent since the last look at the screen.
    sent: BTreeSet<Kind>,
    /// Kinds sent since anything last had an effect.
    without_effect: BTreeSet<Kind>,
}

impl TakenInput {
    pub fn sent(&mut self, action: &Action) {
        self.sent.extend(kind_of(action));
    }

    /// The screen was looked at: did what was sent show at all?
    pub fn looked(&mut self, showed: bool) {
        let sent = std::mem::take(&mut self.sent);
        if !showed {
            self.without_effect.extend(sent);
            return;
        }
        self.without_effect.clear();
        // Of several kinds sent together, only typed text is sure to show by itself.
        if sent.len() == 1 || sent.contains(&Kind::Text) {
            self.proven.extend(sent.into_iter().next_back());
        }
    }

    /// Something sent in background mode had an effect.
    pub fn has_proof(&self) -> bool {
        !self.proven.is_empty()
    }

    /// Whether silence after these actions could mean that the window ignores background input:
    /// they should have shown, and nothing of their kinds ever did before.
    pub fn silence_would_tell<'a>(&self, actions: impl IntoIterator<Item = &'a Action>) -> bool {
        let mut kinds = actions.into_iter().filter(|a| shows_itself(a)).filter_map(kind_of).peekable();
        kinds.peek().is_some() && kinds.all(|k| !self.proven.contains(&k))
    }

    /// Nothing of the kinds that had no effect lately ever had one.
    pub fn never_taken(&self) -> bool {
        !self.without_effect.is_empty() && self.without_effect.is_disjoint(&self.proven)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zeroframe_dsl::parse_script;

    fn step(taken: &mut TakenInput, script: &str, showed: bool) {
        parse_script(script).unwrap().iter().for_each(|a| taken.sent(a));
        taken.looked(showed);
    }

    #[test]
    fn typing_that_works_does_not_prove_that_clicks_do() {
        let mut taken = TakenInput::default();
        step(&mut taken, "click 500 300\ntype \"name\"", true);
        step(&mut taken, "click 500 600", false);
        assert!(taken.never_taken());
        // Keys were never seen to work either.
        step(&mut taken, "press enter", false);
        assert!(taken.never_taken());
    }

    #[test]
    fn silence_tells_nothing_after_a_move_or_input_that_worked_before() {
        let mut taken = TakenInput::default();
        let tells = |t: &TakenInput, script: &str| t.silence_would_tell(&parse_script(script).unwrap());
        assert!(tells(&taken, "click 500 300"));
        assert!(!tells(&taken, "move 500 300"));
        assert!(!tells(&taken, "key_up w\nwait 100"));
        step(&mut taken, "click 500 300", true);
        assert!(!tells(&taken, "click 500 600"));
        assert!(tells(&taken, "press esc"));
    }

    #[test]
    fn what_worked_before_and_no_longer_does_may_be_a_hang() {
        let mut taken = TakenInput::default();
        assert!(!taken.never_taken());
        step(&mut taken, "click 500 300", true);
        step(&mut taken, "click 500 600", false);
        assert!(!taken.never_taken());
        step(&mut taken, "press esc", false);
        assert!(!taken.never_taken());
    }
}
