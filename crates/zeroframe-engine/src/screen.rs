//! What the screen looked like before the latest input, and how it animates by itself.
//!
//! Shared by everything that runs actions against one target, so `wait_change`, `wait_stable` and
//! the "did the input do anything" check all compare against the screen from before the input and
//! ignore the screen's own animation.

use std::sync::{Arc, Mutex};

use zeroframe_core::motion::change_score;
use zeroframe_core::{AmbientModel, ChangeDetector, LumaGrid, MotionMask, changed_beyond_animation};
use zeroframe_dsl::Action;

use crate::taken::TakenInput;

#[derive(Clone, Default)]
pub struct ScreenWatch(Arc<Mutex<WatchState>>);

impl std::fmt::Debug for ScreenWatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScreenWatch")
            .field("has_ambient", &self.has_ambient())
            .finish()
    }
}

#[derive(Default)]
struct WatchState {
    /// Animation learned from frames taken while no input was sent.
    ambient: AmbientModel,
    /// The model from the previous observation, used until the new one has seen enough frames.
    previous: Option<AmbientModel>,
    learning: bool,
    latest: Option<LumaGrid>,
    /// A frame was captured after the latest input.
    seen_since_input: bool,
    /// The screen right before the latest input that followed a captured frame.
    before_input: Option<LumaGrid>,
    /// Whether the inputs since the last observation changed the screen, judged over the frames
    /// captured since.
    reaction: Option<Reaction>,
    /// The screen the agent was shown last.
    observed: Option<LumaGrid>,
    /// The inputs before the last observation had changed the screen by then.
    had_shown: bool,
    /// Which kinds of background input the window is known to take.
    taken: TakenInput,
}

struct Reaction {
    reference: LumaGrid,
    detector: ChangeDetector,
    frames: u32,
    seen: bool,
}

/// How long to look for a further change once the latest input has already shown what it does.
pub const FURTHER_CHANGE_MS: u64 = 2000;

/// Fewest changed cells (outside animation) that count as the window reacting.
pub const MIN_REACTION_CELLS: usize = 32;
/// Fewest changed cells worth telling about: a few characters.
const MIN_SMALL_CHANGE_CELLS: usize = 6;

/// What the inputs since the last observation did to the screen, its own animation left out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reacted {
    Yes,
    /// Too little changed to count as a reaction (a character on a display, text in a field), but
    /// not nothing.
    Barely,
    No,
    /// Most of the picture moves by itself all the time, as in a fight with a moving camera.
    CannotTell,
}

impl Reacted {
    pub fn words(self) -> &'static str {
        match self {
            Self::Yes => "yes",
            Self::Barely => "only a small part of the picture changed",
            Self::No => "no",
            Self::CannotTell => "cannot be measured, most of the picture keeps moving by itself",
        }
    }
}

impl WatchState {
    fn ambient(&self) -> Option<&AmbientModel> {
        if self.ambient.is_ready() {
            Some(&self.ambient)
        } else {
            self.previous.as_ref()
        }
    }

    fn observed(&mut self, frame: &LumaGrid) {
        self.latest = Some(frame.clone());
        self.observed = Some(frame.clone());
        self.seen_since_input = true;
        self.before_input = None;
        self.had_shown = self.reaction.take().is_some_and(|r| r.seen);
    }
}

impl ScreenWatch {
    fn with<T>(&self, f: impl FnOnce(&mut WatchState) -> T) -> T {
        f(&mut self.0.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// A new observation starts: no input has been sent since `frame`. Until the next input, every
    /// frame seen teaches what the screen does by itself.
    pub fn begin(&self, frame: &LumaGrid) {
        self.with(|s| {
            let old = std::mem::take(&mut s.ambient);
            if old.is_ready() {
                s.previous = Some(old);
            }
            s.ambient.learn(frame);
            s.learning = true;
            s.observed(frame);
        });
    }

    /// Like [`begin`](Self::begin), but right after input, while the screen may still be
    /// changing: keep the animation already learned instead of learning from these frames.
    pub fn observed(&self, frame: &LumaGrid) {
        self.with(|s| {
            s.learning = false;
            s.observed(frame);
        });
    }

    /// A frame was captured.
    pub fn saw(&self, frame: &LumaGrid) {
        self.with(|s| {
            if s.learning {
                s.ambient.learn(frame);
            }
            s.latest = Some(frame.clone());
            s.seen_since_input = true;
            if let Some(r) = s.reaction.as_mut() {
                r.frames += 1;
                if r.detector.feed(frame) {
                    r.seen = true;
                }
            }
        });
    }

    /// Frames from now on may show a transition; do not learn them as animation.
    pub fn stop_learning(&self) {
        self.with(|s| s.learning = false);
    }

    /// The screen changed for real while its animation was being learned (a popup appeared, the
    /// window was resized), and the input planned on it was held back: what was learned since
    /// the last observation is not the screen's own animation. Forget it and learn no more until
    /// the next observation. With `new_layout` (a new window size or scale), the animation
    /// learned before does not fit the screen either.
    pub fn discard_learning(&self, new_layout: bool) {
        self.with(|s| {
            if s.learning || new_layout {
                s.ambient = AmbientModel::default();
            }
            if new_layout {
                s.previous = None;
            }
            s.learning = false;
        });
    }

    pub fn is_learning(&self) -> bool {
        self.with(|s| s.learning)
    }

    /// An input is about to be sent.
    pub fn input(&self) {
        self.with(|s| {
            if s.seen_since_input || s.before_input.is_none() {
                s.before_input = s.latest.clone();
            }
            if s.reaction.is_none()
                && let Some(reference) = s.latest.clone()
            {
                let detector = ChangeDetector::new(reference.clone(), s.ambient(), MIN_REACTION_CELLS);
                s.reaction = Some(Reaction {
                    reference,
                    detector,
                    frames: 0,
                    seen: false,
                });
            }
            s.seen_since_input = false;
            s.learning = false;
        });
    }

    /// A new batch of input starts: whether it changes the screen is judged anew, not by what an
    /// earlier batch did that nobody looked at.
    pub fn new_batch(&self) {
        self.with(|s| s.reaction = None);
    }

    /// These actions were sent in background mode; did anything show?
    pub fn background_showed(&self, actions: &[Action], showed: bool) {
        self.with(|s| {
            actions.iter().for_each(|a| s.taken.sent(a));
            s.taken.looked(showed);
        });
    }

    /// Whether the window ever showed a reaction to background input.
    pub fn has_proof(&self) -> bool {
        self.with(|s| s.taken.has_proof())
    }

    /// Whether silence after these actions could mean that the window ignores background input.
    pub fn silence_would_tell(&self, actions: &[Action]) -> bool {
        self.with(|s| s.taken.silence_would_tell(actions))
    }

    /// The screen before the latest input, if input was sent since the last observation.
    pub fn reference(&self) -> Option<LumaGrid> {
        self.with(|s| s.before_input.clone())
    }

    /// The screen the agent was shown last.
    pub fn shown_to_agent(&self) -> Option<LumaGrid> {
        self.with(|s| s.observed.clone())
    }

    /// Nothing was sent since the last observation, and what was sent before it has already shown.
    pub fn has_already_shown(&self) -> bool {
        self.with(|s| s.reaction.is_none() && s.had_shown)
    }

    /// A change was seen: further waits look for a change from this frame on.
    pub fn rebase(&self, frame: &LumaGrid) {
        self.with(|s| {
            if s.before_input.is_some() {
                s.before_input = Some(frame.clone());
            }
        });
    }

    pub fn ambient(&self) -> Option<AmbientModel> {
        self.with(|s| s.ambient().cloned())
    }

    pub fn has_ambient(&self) -> bool {
        self.with(|s| s.ambient().is_some())
    }

    /// Like [`reacted`](Self::reacted), telling a small change from none.
    pub fn shown(&self, frame: &LumaGrid) -> Option<Reacted> {
        match self.reacted(frame) {
            Some(true) => return Some(Reacted::Yes),
            None if self.with(|s| s.reaction.is_none()) => return None,
            None => return Some(Reacted::CannotTell),
            Some(false) => {}
        }
        self.with(|s| {
            let reference = &s.reaction.as_ref()?.reference;
            let mask = s.ambient().filter(|a| a.is_ready()).and_then(|a| a.mask()).unwrap_or_else(|| MotionMask::for_grid(frame));
            let few = change_score(reference, frame, &mask).outside >= MIN_SMALL_CHANGE_CELLS;
            Some(if few { Reacted::Barely } else { Reacted::No })
        })
    }

    /// Whether the screen changed, beyond its own animation, after the input sent since the last
    /// observation. `None` when nothing was sent, or when most of the picture moves by itself and
    /// nothing more than that was seen. Judged over the frames captured since; with
    /// fewer than two such frames, `frame` is compared directly.
    pub fn reacted(&self, frame: &LumaGrid) -> Option<bool> {
        self.with(|s| {
            let ambient = s.ambient().cloned();
            let r = s.reaction.as_mut()?;
            if r.seen {
                return Some(true);
            }
            let changed =
                r.frames < 2 && changed_beyond_animation(&r.reference, frame, ambient.as_ref(), MIN_REACTION_CELLS);
            r.seen |= changed;
            (changed || !r.detector.is_blind()).then_some(changed)
        })
    }
}
