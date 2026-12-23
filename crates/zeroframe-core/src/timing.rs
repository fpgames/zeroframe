use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::coords::Point;

/// Cursor travel speed profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CursorSpeed {
    /// Zero-interpolation immediate warp (fastest for automated game tests & batch actions).
    #[default]
    Fast,
    /// Smooth critically damped spring motion (~30-80 ms).
    Balanced,
    /// Deliberate motion (useful for visual demos & hover-sensitive game UIs).
    Deliberate,
}

impl CursorSpeed {
    pub fn points_per_second(self) -> Option<f64> {
        match self {
            Self::Fast => None,
            Self::Balanced => Some(5000.0),
            Self::Deliberate => Some(2500.0),
        }
    }
}

/// Critically damped spring ease curve (k = 6.0, normalized to [0, 1]).
/// Starts snappy and glides smoothly to exact target without overshoot.
pub fn cursor_ease(t: f64) -> f64 {
    const DAMPING_K: f64 = 6.0;
    let t = t.clamp(0.0, 1.0);
    let u = DAMPING_K * t;
    let denom = 1.0 - (1.0 + DAMPING_K) * (-DAMPING_K).exp();
    (1.0 - (1.0 + u) * (-u).exp()) / denom
}

/// Generate intermediate points for moving the cursor from `from` to `to`.
pub fn plan_cursor_path(from: Point, to: Point, speed: CursorSpeed) -> Vec<(Point, Duration)> {
    let Some(pps) = speed.points_per_second() else {
        return vec![(to, Duration::ZERO)];
    };
    let dx = to.x - from.x;
    let dy = to.y - from.y;
    let dist = dx.hypot(dy);
    if dist < 2.0 {
        return vec![(to, Duration::ZERO)];
    }
    let total_secs = (dist / pps).clamp(0.012, 0.25);
    let steps = ((total_secs * 120.0).ceil() as usize).clamp(2, 30);
    let step_dt = Duration::from_secs_f64(total_secs / steps as f64);

    (1..=steps)
        .map(|i| {
            let e = cursor_ease(i as f64 / steps as f64);
            (Point::new(from.x + dx * e, from.y + dy * e), step_dt)
        })
        .collect()
}

/// Latency-compensated WaitBudget: deducts model inference / network RTT already elapsed
/// from explicit `wait <ms>` commands so the agent doesn't double-wait.
#[derive(Debug, Clone)]
pub struct WaitBudget {
    remaining: Duration,
}

impl WaitBudget {
    pub fn from_elapsed(elapsed: Duration) -> Self {
        Self { remaining: elapsed }
    }

    pub fn from_since(started: Instant) -> Self {
        Self {
            remaining: started.elapsed(),
        }
    }

    pub fn zero() -> Self {
        Self {
            remaining: Duration::ZERO,
        }
    }

    /// Consume credit against `requested`, returning `(actual_sleep, covered_by_credit)`.
    pub fn consume(&mut self, requested: Duration) -> (Duration, Duration) {
        let covered = self.remaining.min(requested);
        self.remaining = self.remaining.saturating_sub(covered);
        let actual = requested.saturating_sub(covered);
        (actual, covered)
    }

    pub fn remaining(&self) -> Duration {
        self.remaining
    }

    /// Drop all credit. Called after every input action: the credit is model latency that passed
    /// *before* the reply, so it can only cover waits that come before any input. A `wait` after a
    /// click must give the game the full time to react to that click.
    pub fn forfeit(&mut self) {
        self.remaining = Duration::ZERO;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spring_ease_endpoints_and_monotonicity() {
        assert!((cursor_ease(0.0) - 0.0).abs() < 1e-12);
        assert!((cursor_ease(1.0) - 1.0).abs() < 1e-12);
        assert!(cursor_ease(0.5) > 0.8);
    }

    #[test]
    fn wait_budget_deducts_model_rtt() {
        let mut credit = WaitBudget::from_elapsed(Duration::from_millis(650));
        let (actual1, cov1) = credit.consume(Duration::from_millis(500));
        assert_eq!(actual1, Duration::ZERO);
        assert_eq!(cov1, Duration::from_millis(500));

        let (actual2, cov2) = credit.consume(Duration::from_millis(500));
        assert_eq!(actual2, Duration::from_millis(350));
        assert_eq!(cov2, Duration::from_millis(150));
    }

    #[test]
    fn wait_after_input_is_never_deducted() {
        let mut credit = WaitBudget::from_elapsed(Duration::from_millis(3000));
        credit.forfeit();
        let (actual, covered) = credit.consume(Duration::from_millis(800));
        assert_eq!(actual, Duration::from_millis(800));
        assert_eq!(covered, Duration::ZERO);
    }
}
