pub mod executor;
pub mod prompt;
pub mod review;
pub mod runner;
pub mod screen;
pub mod suite;
pub mod text_cases;

pub use executor::{
    ActionOutcome, BatchOutcome, ExecutionContext, INPUT_BLOCKED, UNVERIFIED_CLAIM, bind_target,
    ensure_target_focused, execute_action, execute_batch, learn_animation, wait_for_screen_change,
    wait_for_screen_stable,
};
pub use prompt::{build_system_prompt, build_user_prompt};
pub use review::{KeyframeLog, ReviewImage};
pub use runner::{AgentRunner, RunOptions};
pub use screen::ScreenWatch;
pub use suite::{
    BeforeEachScript, CaseExpectations, SuiteCaseKind, SuiteCaseSpec, SuiteRunOptions, SuiteRunner,
    TestSuiteSpec,
};
pub use text_cases::{format_blackbox_case_prompt, parse_text_suite};
