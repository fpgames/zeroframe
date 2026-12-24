//! Plain-text and Markdown black-box QA test case parser.
//!
//! Game QA engineers typically write black-box test cases in plain text or Markdown
//! (Chinese or English) rather than raw pixel coordinates or voice prompts.
//! This parser converts `.md` / `.txt` QA documents directly into executable `TestSuiteSpec`
//! suites so AI vision agents operate the target game window step-by-step and verify
//! every stated expectation.

use anyhow::{Result, bail};

use crate::review::ReviewMode;
use crate::suite::{
    BeforeEachScript, CaseExpectations, SuiteCaseKind, SuiteCaseSpec, TestSuiteSpec,
};

#[derive(Default)]
struct RawCaseBlock {
    name: String,
    window: Option<String>,
    model: Option<String>,
    retries: Option<u32>,
    max_steps: Option<u32>,
    max_duration_ms: Option<u64>,
    dsl_lines: Vec<String>,
    steps: Vec<String>,
    expected: Vec<String>,
    preconditions: Vec<String>,
    check_steps: Option<bool>,
    review: Option<ReviewMode>,
    click_guard: Option<bool>,
}

/// Which list plain lines of a case go to.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Section {
    Steps,
    Expected,
    Preconditions,
}

const PRECONDITION_KEYS: [&str; 5] = ["preconditions", "precondition", "前提", "前提条件", "前置条件"];

fn yes(val: &str) -> Option<bool> {
    match val.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" | "是" | "开" | "开启" => Some(true),
        "false" | "0" | "no" | "off" | "否" | "关" | "关闭" => Some(false),
        _ => None,
    }
}

/// Parse a Markdown (`.md`) or plain-text (`.txt`) black-box QA test document into a `TestSuiteSpec`.
///
/// Supported conventions (Chinese & English):
/// - Optional `# Suite Title` heading
/// - Optional metadata lines before the first case:
///   `window:` / `窗口:` / `目标窗口:`, `model:` / `模型:`, `retries:` / `重试:`,
///   `max_steps:` / `最大步数:`, `before_each:` / `前置步骤:`
/// - Multiple cases split by `## <name>`, `### <name>`, `用例1：...`, `测试用例：...`,
///   `Case 1: ...`, `TC-01: ...`, `Scenario: ...`, or `---`
/// - Within each case: numbered/bulleted natural-language steps, `预期:` / `Expected:` lines,
///   or optional fenced ```` ```dsl ```` block for deterministic coordinate steps
/// - If no case headings exist at all, the entire text becomes a single AI black-box test case.
pub fn parse_text_suite(raw: &str, fallback_name: &str) -> Result<TestSuiteSpec> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("text test case document is empty");
    }

    let mut suite_name = fallback_name.to_string();
    let mut saw_suite_title = false;
    let mut suite_window: Option<String> = None;
    let mut suite_model: Option<String> = None;
    let mut suite_review_model: Option<String> = None;
    let mut suite_retries: u32 = 0;
    let mut suite_default_max_steps: Option<u32> = None;
    let mut suite_fail_fast = false;
    let mut suite_check_steps = false;
    let mut suite_review: Option<ReviewMode> = None;
    let mut suite_click_guard: Option<bool> = None;
    let mut before_each_lines: Vec<String> = Vec::new();

    let mut cases: Vec<RawCaseBlock> = Vec::new();
    let mut current: Option<RawCaseBlock> = None;
    let mut section = Section::Steps;
    let mut in_dsl_fence = false;
    let mut loose_lines: Vec<String> = Vec::new();

    for raw_line in trimmed.lines() {
        let line = raw_line.trim();

        // Fenced DSL block inside a Markdown test case (allows mixing deterministic DSL & AI text cases!)
        if line.starts_with("```") {
            if in_dsl_fence {
                in_dsl_fence = false;
            } else {
                let lang = line.trim_start_matches('`').trim().to_ascii_lowercase();
                if lang.is_empty() || lang == "dsl" || lang == "zeroframe" {
                    in_dsl_fence = true;
                }
            }
            continue;
        }
        if in_dsl_fence {
            if let Some(ref mut cur) = current {
                if !line.is_empty() {
                    cur.dsl_lines.push(line.to_string());
                }
            } else {
                loose_lines.push(line.to_string());
            }
            continue;
        }

        if line.is_empty() {
            continue;
        }

        // Top-level `# Title` (only keep the first H1; treat subsequent `# ...` header lines as comments)
        if let Some(h1) = line.strip_prefix("# ")
            && !line.starts_with("##")
            && cases.is_empty()
            && current.is_none()
        {
            if !saw_suite_title {
                let title = h1.trim();
                if !title.is_empty() {
                    suite_name = title.to_string();
                    saw_suite_title = true;
                }
            }
            continue;
        }

        // Horizontal rule `---` closes current case if non-empty.
        if line == "---" || line == "***" || line == "===" {
            if let Some(c) = current.take() {
                if !is_empty_block(&c) {
                    cases.push(c);
                }
            }
            section = Section::Steps;
            continue;
        }

        // Detect new test case heading (`## ...`, `### ...`, `用例1：...`, `Case 1: ...`, `TC-01: ...`).
        if let Some(case_title) = parse_case_heading(line) {
            if let Some(c) = current.take() {
                if !is_empty_block(&c) {
                    cases.push(c);
                }
            }
            current = Some(RawCaseBlock {
                name: case_title,
                ..Default::default()
            });
            section = Section::Steps;
            continue;
        }

        // Parse metadata key-value pairs (`key: val` or `键：值`).
        if let Some((key, val)) = split_kv(line) {
            let k = key.to_ascii_lowercase();
            match k.as_str() {
                "window" | "target" | "窗口" | "目标窗口" | "游戏窗口" => {
                    if let Some(ref mut cur) = current {
                        cur.window = Some(val.to_string());
                    } else {
                        suite_window = Some(val.to_string());
                    }
                    continue;
                }
                "model" | "模型" => {
                    if let Some(ref mut cur) = current {
                        cur.model = Some(val.to_string());
                    } else {
                        suite_model = Some(val.to_string());
                    }
                    continue;
                }
                "review_model" | "复核模型" => {
                    suite_review_model = Some(val.to_string());
                    continue;
                }
                "retries" | "retry" | "重试" | "重试次数" => {
                    if let Ok(n) = val.parse::<u32>() {
                        if let Some(ref mut cur) = current {
                            cur.retries = Some(n);
                        } else {
                            suite_retries = n;
                        }
                        continue;
                    }
                }
                "max_steps" | "最大步数" => {
                    if let Ok(n) = val.parse::<u32>() {
                        if let Some(ref mut cur) = current {
                            cur.max_steps = Some(n);
                        } else {
                            suite_default_max_steps = Some(n);
                        }
                        continue;
                    }
                }
                "max_duration_ms" | "timeout_ms" | "超时" => {
                    if let Ok(n) = val.trim_end_matches("ms").trim().parse::<u64>() {
                        if let Some(ref mut cur) = current {
                            cur.max_duration_ms = Some(n);
                            continue;
                        }
                    }
                }
                "check_steps" | "核对步骤" | "检查步骤" => {
                    if let Some(on) = yes(val) {
                        if let Some(ref mut cur) = current {
                            cur.check_steps = Some(on);
                        } else {
                            suite_check_steps = on;
                        }
                        continue;
                    }
                }
                "click_guard" | "点击确认" | "点击防护" => {
                    if let Some(on) = parse_switch(val) {
                        if let Some(ref mut cur) = current {
                            cur.click_guard = Some(on);
                        } else {
                            suite_click_guard = Some(on);
                        }
                        continue;
                    }
                }
                "review" | "复核" | "复核方式" => {
                    if let Some(mode) = ReviewMode::parse(val) {
                        if let Some(ref mut cur) = current {
                            cur.review = Some(mode);
                        } else {
                            suite_review = Some(mode);
                        }
                        continue;
                    }
                }
                k if PRECONDITION_KEYS.contains(&k) => {
                    // `前提：…` on one line is a single precondition; a bare `前提：` opens a list.
                    if val.is_empty() {
                        section = Section::Preconditions;
                    } else {
                        let cur = current.get_or_insert_with(|| RawCaseBlock {
                            name: fallback_name.to_string(),
                            ..Default::default()
                        });
                        cur.preconditions.push(val.to_string());
                    }
                    continue;
                }
                "fail_fast" => {
                    if current.is_none() {
                        suite_fail_fast = matches!(val.to_ascii_lowercase().as_str(), "true" | "1" | "yes");
                        continue;
                    }
                }
                "before_each" | "前置步骤" | "前置" if current.is_none() => {
                    if !val.is_empty() {
                        before_each_lines.push(val.to_string());
                    }
                    continue;
                }
                "steps" | "操作步骤" | "步骤" => {
                    section = Section::Steps;
                    if !val.is_empty() {
                        let cur = current.get_or_insert_with(|| RawCaseBlock {
                            name: fallback_name.to_string(),
                            ..Default::default()
                        });
                        cur.steps.push(val.to_string());
                    }
                    continue;
                }
                "expected" | "expect" | "assert" | "预期" | "预期结果" | "期望" | "期望结果" | "验证" | "断言" => {
                    section = Section::Expected;
                    if !val.is_empty() {
                        let cur = current.get_or_insert_with(|| RawCaseBlock {
                            name: fallback_name.to_string(),
                            ..Default::default()
                        });
                        cur.expected.push(val.to_string());
                    }
                    continue;
                }
                _ => {}
            }
        }

        // Section header without value (`步骤：` / `预期结果：` / `Steps:` / `Expected:`)
        let clean_header = line.trim_end_matches([':', '：']).trim().to_ascii_lowercase();
        if matches!(clean_header.as_str(), "steps" | "操作步骤" | "步骤" | "操作") {
            section = Section::Steps;
            continue;
        }
        if matches!(
            clean_header.as_str(),
            "expected" | "expect" | "预期" | "预期结果" | "期望" | "期望结果" | "验证" | "断言"
        ) {
            section = Section::Expected;
            continue;
        }
        if PRECONDITION_KEYS.contains(&clean_header.as_str()) {
            section = Section::Preconditions;
            continue;
        }

        // Regular step or expectation line
        let cleaned = strip_list_prefix(line);
        if cleaned.is_empty() {
            continue;
        }
        if let Some(ref mut cur) = current {
            if let Some((ek, ev)) = split_kv(cleaned)
                && matches!(
                    ek.to_ascii_lowercase().as_str(),
                    "expected" | "expect" | "assert" | "预期" | "预期结果" | "期望" | "验证"
                )
            {
                if !ev.is_empty() {
                    cur.expected.push(ev.to_string());
                }
                continue;
            }
            match section {
                Section::Expected => cur.expected.push(cleaned.to_string()),
                Section::Preconditions => cur.preconditions.push(cleaned.to_string()),
                Section::Steps => cur.steps.push(cleaned.to_string()),
            }
        } else {
            loose_lines.push(cleaned.to_string());
        }
    }

    if let Some(c) = current.take()
        && !is_empty_block(&c)
    {
        cases.push(c);
    }

    // Fallback: plain-text file with no explicit headings -> single natural-language AI test case.
    if cases.is_empty() && !loose_lines.is_empty() {
        cases.push(RawCaseBlock {
            name: suite_name.clone(),
            steps: loose_lines,
            ..Default::default()
        });
    }

    if cases.is_empty() {
        bail!("no test cases found in text suite `{suite_name}`");
    }

    let built_cases = cases
        .into_iter()
        .map(|b| {
            let is_dsl = !b.dsl_lines.is_empty() && b.steps.is_empty();
            let mut expect = CaseExpectations::default();
            expect.max_duration_ms = b.max_duration_ms;

            SuiteCaseSpec {
                name: b.name,
                kind: Some(if is_dsl {
                    SuiteCaseKind::Dsl
                } else {
                    SuiteCaseKind::Ai
                }),
                window: b.window,
                model: b.model,
                coord: None,
                retries: b.retries,
                max_steps: b.max_steps.or(suite_default_max_steps),
                script: is_dsl.then(|| b.dsl_lines.join("\n")),
                script_file: None,
                task: None,
                steps: b.steps,
                expected: b.expected,
                preconditions: b.preconditions,
                check_steps: b.check_steps,
                review: b.review,
                click_guard: b.click_guard,
                expect,
            }
        })
        .collect();

    Ok(TestSuiteSpec {
        name: suite_name,
        window: suite_window,
        model: suite_model,
        review_model: suite_review_model,
        mode: None,
        coord: None,
        cursor_speed: None,
        typing_interval_us: 250,
        max_image_width: 1280,
        jpeg_quality: 75,
        retries: suite_retries,
        freeze_threshold_steps: 4,
        fail_fast: suite_fail_fast,
        check_steps: suite_check_steps,
        review: suite_review,
        click_guard: suite_click_guard,
        before_each: if before_each_lines.is_empty() {
            None
        } else {
            Some(BeforeEachScript::Lines(before_each_lines))
        },
        cases: built_cases,
    })
}

/// Compile natural-language black-box test `steps` + `expected` outcomes into a concise,
/// high-precision prompt for ZeroFrame's vision agent.
pub fn format_blackbox_case_prompt(
    case_name: &str,
    steps: &[String],
    expected: &[String],
) -> String {
    let mut out = format!("Execute black-box test case: {case_name}\n");
    if !steps.is_empty() {
        out.push_str("\nTest steps (follow in order on the target window):\n");
        for (i, step) in steps.iter().enumerate() {
            out.push_str(&format!("{}. {}\n", i + 1, step.trim()));
        }
    }
    if !expected.is_empty() {
        out.push_str("\nExpected outcomes to verify visually:\n");
        for exp in expected {
            out.push_str(&format!("- {}\n", exp.trim()));
        }
        out.push_str(
            "\nRules: Execute EVERY numbered step in order. Never claim a step happened without emitting its action line first. `done` is refused in a reply that also sends input: observe the resulting screen first. Send `done \"<summary>\"` alone once the screen has shown every expected outcome; a reviewer then checks each one on the run's screenshots and the test continues if any is missing. If an expectation is not met although every step was done right, emit `checkpoint \"bug\"` then `fail \"<reason>\"`.",
        );
    }
    out
}

fn is_empty_block(b: &RawCaseBlock) -> bool {
    b.steps.is_empty() && b.expected.is_empty() && b.dsl_lines.is_empty()
}

fn parse_case_heading(line: &str) -> Option<String> {
    if let Some(rest) = line.strip_prefix("### ") {
        let t = rest.trim();
        return (!t.is_empty()).then(|| t.to_string());
    }
    if let Some(rest) = line.strip_prefix("## ") {
        let t = rest.trim();
        return (!t.is_empty()).then(|| t.to_string());
    }
    // Chinese prefixes: `用例1：...`, `测试用例 2: ...`, `【用例】...`
    for prefix in ["测试用例", "用例", "场景"] {
        if let Some(rest) = line.strip_prefix(prefix) {
            if let Some(idx) = rest.find([':', '：']) {
                let title = rest[idx + 1..].trim();
                let tag = rest[..idx].trim();
                let full = if title.is_empty() {
                    format!("{prefix}{tag}")
                } else {
                    title.to_string()
                };
                return Some(full);
            }
        }
    }
    // English prefixes: `Case 1: ...`, `Test Case 1: ...`, `Scenario: ...`, `TC-01: ...`
    let lower = line.to_ascii_lowercase();
    for prefix in ["test case", "case ", "scenario", "tc-", "tc_"] {
        if lower.starts_with(prefix)
            && let Some(idx) = line.find([':', '：'])
        {
            let title = line[idx + 1..].trim();
            if !title.is_empty() {
                return Some(title.to_string());
            }
        }
    }
    None
}

fn split_kv(line: &str) -> Option<(&str, &str)> {
    // Strip leading bullet `- ` / `* ` before key: value
    let s = line
        .strip_prefix("- ")
        .or_else(|| line.strip_prefix("* "))
        .unwrap_or(line)
        .trim();
    let (idx, sep_len) = match (s.find(':'), s.find('：')) {
        (Some(a), Some(b)) => {
            if a < b {
                (a, 1)
            } else {
                (b, '：'.len_utf8())
            }
        }
        (Some(a), None) => (a, 1),
        (None, Some(b)) => (b, '：'.len_utf8()),
        (None, None) => return None,
    };
    let key = s[..idx].trim();
    if key.is_empty() || key.len() > 24 || key.contains(' ') {
        return None;
    }
    let val = s[idx + sep_len..].trim();
    Some((key, val))
}

fn strip_list_prefix(line: &str) -> &str {
    let s = line.trim();
    if let Some(rest) = s
        .strip_prefix("- ")
        .or_else(|| s.strip_prefix("* "))
        .or_else(|| s.strip_prefix("• "))
    {
        return rest.trim();
    }
    // Strip numbered prefix like `1. `, `2) `, `1、`
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i > 0 && i < bytes.len() {
        let rest = &s[i..];
        if let Some(after) = rest
            .strip_prefix(". ")
            .or_else(|| rest.strip_prefix(") "))
            .or_else(|| rest.strip_prefix("、"))
            .or_else(|| rest.strip_prefix('.'))
        {
            return after.trim();
        }
    }
    s
}

/// `on` / `off` and their usual spellings.
fn parse_switch(val: &str) -> Option<bool> {
    match val.trim().to_ascii_lowercase().as_str() {
        "on" | "true" | "yes" | "1" | "开" | "开启" | "是" | "打开" => Some(true),
        "off" | "false" | "no" | "0" | "关" | "关闭" | "否" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_chinese_and_english_markdown_qa_cases() {
        let md = r#"
# 游戏黑盒冒烟用例集
窗口: DemoGame
重试: 1
最大步数: 12

## 用例1：主界面进入大厅
1. 点击标题画面的「开始游戏」按钮
2. 等待加载动画完成
预期：成功进入大厅界面，显示角色或功能入口

## Case 2: 3D Sprint & Aim
- Hold W+Shift for 1.5s to sprint forward
- Rotate 3D camera right and jump once
Expected: Character moves and camera turns smoothly without freezing

## 用例3：混合确定性 DSL 快捷键检查
```dsl
press esc
wait_stable 500
checkpoint "menu_ok"
done "ESC menu verified"
```
"#;
        let spec = parse_text_suite(md, "fallback").unwrap();
        assert_eq!(spec.name, "游戏黑盒冒烟用例集");
        assert_eq!(spec.window.as_deref(), Some("DemoGame"));
        assert_eq!(spec.retries, 1);
        assert_eq!(spec.cases.len(), 3);

        assert_eq!(spec.cases[0].resolved_kind(), SuiteCaseKind::Ai);
        assert_eq!(spec.cases[0].steps.len(), 2);
        assert_eq!(spec.cases[0].expected.len(), 1);
        assert_eq!(spec.cases[0].max_steps, Some(12));

        assert_eq!(spec.cases[1].resolved_kind(), SuiteCaseKind::Ai);
        assert_eq!(spec.cases[1].steps.len(), 2);
        assert_eq!(spec.cases[1].expected.len(), 1);

        assert_eq!(spec.cases[2].resolved_kind(), SuiteCaseKind::Dsl);
        assert!(spec.cases[2].script.as_deref().unwrap().contains("press esc"));
    }

    #[test]
    fn parses_preconditions_and_step_checks() {
        let md = r#"
窗口: DemoGame
核对步骤: 是
复核: 细看
复核模型: codex-cli:default
点击确认: 开

## 用例1：切换账号进入训练场
前置条件：
- 使用账号 test02 登录
步骤：
1. 切换账号为 test02
2. 从选人页进入训练场
预期：
- 进入训练场

## Case 2: menu
check_steps: no
click_guard: off
Preconditions: Logged in as guest
1. Open the menu
Expected: Menu is shown
"#;
        let spec = parse_text_suite(md, "fallback").unwrap();
        assert!(spec.check_steps);
        assert_eq!(spec.review, Some(ReviewMode::CloseLook));
        assert_eq!(spec.review_model.as_deref(), Some("codex-cli:default"));
        assert_eq!(spec.model, None);
        assert_eq!(spec.click_guard, Some(true));
        assert_eq!(spec.cases[0].click_guard, None);
        assert_eq!(spec.cases[1].click_guard, Some(false));
        let a = &spec.cases[0];
        assert_eq!(a.preconditions, vec!["使用账号 test02 登录"]);
        assert_eq!(a.steps, vec!["切换账号为 test02", "从选人页进入训练场"]);
        assert_eq!(a.expected, vec!["进入训练场"]);
        assert_eq!(a.check_steps, None);
        let b = &spec.cases[1];
        assert_eq!(b.preconditions, vec!["Logged in as guest"]);
        assert_eq!(b.steps, vec!["Open the menu"]);
        assert_eq!(b.check_steps, Some(false));
        assert!(a.compile_ai_task().unwrap().contains("Preconditions that must hold"));
        assert!(!a.review_context(true).contains("1. 切换账号为 test02"));
        assert!(a.review_context(false).contains("2. 从选人页进入训练场"));
    }

    #[test]
    fn parses_headingless_plain_text_as_single_ai_case() {
        let txt = "窗口: MyGame\n打开商城界面，确认商品列表正常加载，然后按 ESC 返回大厅。";
        let spec = parse_text_suite(txt, "商城冒烟").unwrap();
        assert_eq!(spec.window.as_deref(), Some("MyGame"));
        assert_eq!(spec.cases.len(), 1);
        assert_eq!(spec.cases[0].resolved_kind(), SuiteCaseKind::Ai);
        assert!(spec.cases[0].compile_ai_task().unwrap().contains("打开商城界面"));
    }
}
