//! What an agent that can only run commands relies on: JSON on standard output and nothing else, a
//! picture where it asked for one, and an exit code that tells whether it worked.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use serde_json::Value;

fn folder(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("zf-cli-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn zeroframe(args: &[&str]) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_zeroframe"));
    c.arg("--mock").args(args);
    c
}

fn json(out: &Output) -> Value {
    let text = String::from_utf8_lossy(&out.stdout);
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text}\n{}", String::from_utf8_lossy(&out.stderr)))
}

#[test]
fn a_window_can_be_found_looked_at_and_operated_from_a_shell() {
    let dir = folder("shell");
    let windows = json(&zeroframe(&["windows"]).output().unwrap());
    let id = windows[0]["window_id"].as_u64().unwrap().to_string();

    let shot = dir.join("shot.jpg");
    let out = zeroframe(&["observe", "--window-id", &id, "--out", shot.to_str().unwrap()]).output().unwrap();
    assert!(out.status.success());
    assert_eq!(json(&out)["screenshot"], shot.to_str().unwrap());
    assert!(std::fs::read(&shot).unwrap().starts_with(&[0xFF, 0xD8]));

    // Action lines from standard input, and a picture of the result.
    let after = dir.join("after.jpg");
    let mut act = zeroframe(&["act", "-", "--window-id", &id, "--out", after.to_str().unwrap()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    act.stdin.take().unwrap().write_all(b"click 500 500\ntype \"hello\"\n").unwrap();
    let out = act.wait_with_output().unwrap();
    assert!(out.status.success());
    let result = json(&out);
    assert_eq!(result["outcomes"].as_array().unwrap().len(), 2);
    assert_eq!(result["screen_changed"], true);
    assert_ne!(std::fs::read(&after).unwrap(), std::fs::read(&shot).unwrap());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn what_did_not_work_is_told_by_the_exit_code() {
    for (args, why) in [
        (vec!["act", "click 1 1"], "--window-id"),
        (vec!["act", "click 1 1\nclik 1 1", "--window", "DemoGame"], "line 2"),
        (vec!["act", "fail \"wrong colour\"", "--window", "DemoGame"], "wrong colour"),
        (vec!["observe", "--window", "no such window"], "no such window"),
    ] {
        let out = zeroframe(&args).output().unwrap();
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success() && said.contains(why), "{args:?}: {said}");
    }
}

#[test]
fn the_guide_is_printed_without_the_skill_heading() {
    let out = zeroframe(&["guide"]).output().unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.starts_with("# ") && text.contains("zeroframe act") && text.contains("desktop_act"), "{text}");
}

#[test]
fn setup_changes_only_the_agent_it_was_asked_for() {
    let home = folder("setup");
    for agent in [".cursor", ".gemini"] {
        std::fs::create_dir_all(home.join(agent)).unwrap();
    }
    let setup = |args: &[&str]| {
        let mut c = zeroframe(&["setup"]);
        c.args(args).env("HOME", &home).env("USERPROFILE", &home).env("APPDATA", home.join("settings"));
        let out = c.output().unwrap();
        (out.status.success(), String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr))
    };
    let (ok, said) = setup(&["--list"]);
    assert!(ok && said.contains("mcpServers"), "{said}");
    assert!(!home.join(".cursor/mcp.json").exists());

    let (ok, said) = setup(&["cursor"]);
    assert!(ok && said.contains("Cursor: added"), "{said}");
    let written: Value = serde_json::from_str(&std::fs::read_to_string(home.join(".cursor/mcp.json")).unwrap()).unwrap();
    assert_eq!(written["mcpServers"]["zeroframe"]["args"][0], "mcp");
    assert!(!home.join(".gemini/settings.json").exists());

    let (ok, said) = setup(&["cursor", "--remove"]);
    assert!(ok && said.contains("Cursor: removed"), "{said}");
    let (ok, said) = setup(&["curser"]);
    assert!(!ok && said.contains("unknown agent") && said.contains("claude-code"), "{said}");
    let _ = std::fs::remove_dir_all(home);
}

#[test]
fn service_status_prints_valid_json() {
    let dir = folder("service");
    let out = Command::new(env!("CARGO_BIN_EXE_zeroframe"))
        .args(["service", "status", "--state-dir", dir.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let v = json(&out);
    assert!(v["platform"].is_string(), "{v}");
    assert!(v["installed"].is_boolean(), "{v}");
    assert!(v["running"].is_boolean(), "{v}");
    let _ = std::fs::remove_dir_all(dir);
}
