pub mod claim;
pub mod click_guard;
pub mod executor;
pub mod prompt;
pub mod replay;
pub mod review;
pub mod reviewer;
pub mod runner;
pub mod screen;
pub mod suite;
pub mod taken;
pub mod text_cases;
pub mod typed;

pub use executor::{
    ActionOutcome, BatchOutcome, ExecutionContext, ForegroundBurst, INPUT_BLOCKED, UNVERIFIED_CLAIM,
    bind_target, capture_user_focus, ensure_target_focused, execute_action, execute_batch,
    execute_batch_with_focus, keep_focus_enabled, learn_animation, restore_user_focus,
    wait_for_screen_change, wait_for_screen_stable,
};
pub use prompt::{build_system_prompt, build_user_prompt};
pub use review::{CheckItem, CheckKind, KeyframeLog, ReviewImage, ReviewMode, checklist};
pub use replay::{ReplayCase, ReplayedReview, rebuild_review};
pub use reviewer::{ReviewInput, ReviewOutput, review};
pub use runner::{AgentRunner, RunOptions};
pub use screen::ScreenWatch;
pub use suite::{
    AiCaseExecutor, BeforeEachScript, CaseExpectations, SuiteCaseKind, SuiteCaseSpec,
    SuiteRunOptions, SuiteRunner, TestSuiteSpec,
};
pub use text_cases::{format_blackbox_case_prompt, parse_text_suite};
pub use typed::TypedText;
