//! `zeroframe setup`: make ZeroFrame known to the AI agents on this computer.
//!
//! Agents with a command for it (Claude Code, Codex) are told through that command. For the others
//! the entry is written into their settings file: nothing else in it changes, the file as it was is
//! kept next to it, and a file that is not plain JSON is left alone.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};
use zeroframe_providers::cli_bridge::find_cli_binary;

const NAME: &str = "zeroframe";

/// How an agent learns about an MCP server.
enum Via {
    /// Its own command, called with these arguments.
    Command { program: &'static str, add: &'static [&'static str], remove: &'static [&'static str] },
    /// An entry in a JSON file.
    File { path: PathBuf, key: &'static str, shape: Shape },
}

#[derive(Clone, Copy)]
enum Shape {
    /// `{"command": "...", "args": ["mcp"]}`
    Usual,
    /// The same with `"type": "stdio"`.
    Typed,
    /// `{"type": "local", "command": ["...", "mcp"], "enabled": true}`
    OpenCode,
}

pub struct Agent {
    pub id: &'static str,
    pub name: &'static str,
    via: Via,
    /// Exists when the agent is installed (for [`Via::File`]).
    home: PathBuf,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Done,
    AlreadyDone,
    /// Nothing was changed; the user has to do it by hand.
    ByHand(String),
}

/// Where programs keep their settings on this system.
pub struct Places {
    pub home: PathBuf,
    /// `~/Library/Application Support`, `%APPDATA%` or `~/.config`.
    pub settings: PathBuf,
}

impl Places {
    pub fn of_user() -> Result<Self> {
        let home = std::env::home_dir().filter(|h| !h.as_os_str().is_empty()).context("cannot tell your home folder")?;
        let settings = if cfg!(windows) {
            std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(|| home.join("AppData/Roaming"))
        } else if cfg!(target_os = "macos") {
            home.join("Library/Application Support")
        } else {
            home.join(".config")
        };
        Ok(Self { home, settings })
    }
}

/// Every agent `setup` knows, installed or not.
pub fn agents(places: &Places) -> Vec<Agent> {
    let (home, settings) = (&places.home, &places.settings);
    let file = |id, name, home: PathBuf, file: &str, key, shape| Agent {
        id,
        name,
        via: Via::File { path: home.join(file), key, shape },
        home,
    };
    vec![
        Agent {
            id: "claude-code",
            name: "Claude Code",
            via: Via::Command {
                program: "claude",
                add: &["mcp", "add", "--scope", "user", NAME, "--"],
                remove: &["mcp", "remove", "--scope", "user", NAME],
            },
            home: PathBuf::new(),
        },
        Agent {
            id: "codex",
            name: "Codex",
            via: Via::Command { program: "codex", add: &["mcp", "add", NAME, "--"], remove: &["mcp", "remove", NAME] },
            home: PathBuf::new(),
        },
        file("cursor", "Cursor", home.join(".cursor"), "mcp.json", "mcpServers", Shape::Usual),
        file("windsurf", "Windsurf", home.join(".codeium/windsurf"), "mcp_config.json", "mcpServers", Shape::Usual),
        file("claude-desktop", "Claude Desktop", settings.join("Claude"), "claude_desktop_config.json", "mcpServers", Shape::Usual),
        file("vscode", "VS Code", settings.join("Code/User"), "mcp.json", "servers", Shape::Typed),
        file("gemini-cli", "Gemini CLI", home.join(".gemini"), "settings.json", "mcpServers", Shape::Usual),
        file("qwen-code", "Qwen Code", home.join(".qwen"), "settings.json", "mcpServers", Shape::Usual),
        file("opencode", "OpenCode", home.join(".config/opencode"), "opencode.json", "mcp", Shape::OpenCode),
    ]
}

impl Agent {
    pub fn is_installed(&self) -> bool {
        match &self.via {
            Via::Command { program, .. } => find_cli_binary(program, "").is_some(),
            Via::File { .. } => self.home.is_dir(),
        }
    }

    pub fn add(&self, exe: &str) -> Result<Outcome> {
        match &self.via {
            Via::Command { program, add, remove } => {
                // An entry of an earlier installation may point to another place.
                let _ = call(program, remove);
                let args: Vec<&str> = add.iter().copied().chain([exe, "mcp"]).collect();
                call(program, &args)?;
                Ok(Outcome::Done)
            }
            Via::File { path, key, shape } => edit(path, key, Some(entry(*shape, exe))),
        }
    }

    pub fn remove(&self) -> Result<Outcome> {
        match &self.via {
            Via::Command { program, remove, .. } => {
                Ok(if call(program, remove).is_ok() { Outcome::Done } else { Outcome::AlreadyDone })
            }
            Via::File { path, key, .. } => edit(path, key, None),
        }
    }
}

/// The entry most MCP clients take, for those `setup` does not know.
pub fn snippet(exe: &str) -> Value {
    json!({ "mcpServers": { NAME: entry(Shape::Usual, exe) } })
}

fn entry(shape: Shape, exe: &str) -> Value {
    match shape {
        Shape::Usual => json!({ "command": exe, "args": ["mcp"] }),
        Shape::Typed => json!({ "type": "stdio", "command": exe, "args": ["mcp"] }),
        Shape::OpenCode => json!({ "type": "local", "command": [exe, "mcp"], "enabled": true }),
    }
}

fn call(program: &str, args: &[&str]) -> Result<()> {
    let path = find_cli_binary(program, "").with_context(|| format!("`{program}` was not found"))?;
    let out = Command::new(path).args(args).output().with_context(|| format!("could not start `{program}`"))?;
    if !out.status.success() {
        let said = [&out.stderr[..], &out.stdout[..]].map(|b| String::from_utf8_lossy(b).trim().to_string());
        bail!("`{program} {}` failed: {}", args.join(" "), said.iter().find(|s| !s.is_empty()).map_or("no message", String::as_str));
    }
    Ok(())
}

/// Set (`Some`) or remove (`None`) our entry below `key` in the JSON file `path`.
fn edit(path: &Path, key: &str, wanted: Option<Value>) -> Result<Outcome> {
    // Settings kept elsewhere through a link stay there.
    let path = &fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let before = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
    };
    let by_hand = |why: &str| {
        let what = match &wanted {
            Some(entry) => format!("add this under \"{key}\": \"{NAME}\": {entry}"),
            None => format!("remove \"{NAME}\" under \"{key}\""),
        };
        Ok(Outcome::ByHand(format!("{} {why}, so it was left alone. Please {what}", path.display())))
    };
    let mut root: Value = if before.trim().is_empty() {
        json!({})
    } else {
        match serde_json::from_str(before.trim_start_matches('\u{feff}')) {
            Ok(v) => v,
            Err(_) => return by_hand("is not plain JSON (it may have comments)"),
        }
    };
    let Some(top) = root.as_object_mut() else { return by_hand("does not hold settings in the usual form") };
    match &wanted {
        Some(entry) => {
            let Some(servers) = top.entry(key).or_insert_with(|| Value::Object(Map::new())).as_object_mut() else {
                return by_hand("does not hold settings in the usual form");
            };
            if servers.get(NAME) == Some(entry) {
                return Ok(Outcome::AlreadyDone);
            }
            servers.insert(NAME.into(), entry.clone());
        }
        None => {
            if top.get_mut(key).and_then(Value::as_object_mut).and_then(|s| s.shift_remove(NAME)).is_none() {
                return Ok(Outcome::AlreadyDone);
            }
        }
    }
    let beside = |ending: &str| {
        let mut name = path.file_name().unwrap_or_default().to_os_string();
        name.push(ending);
        path.with_file_name(name)
    };
    if !before.is_empty() {
        fs::copy(path, beside(".before-zeroframe")).with_context(|| format!("cannot keep a copy of {}", path.display()))?;
    }
    // Written beside it first: the settings are never half there.
    let new = beside(".zeroframe-new");
    fs::write(&new, serde_json::to_string_pretty(&root)? + "\n").with_context(|| format!("cannot write {}", new.display()))?;
    if let Ok(meta) = fs::metadata(path) {
        let _ = fs::set_permissions(&new, meta.permissions());
    }
    fs::rename(&new, path).with_context(|| format!("cannot write {}", path.display()))?;
    Ok(Outcome::Done)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn places(name: &str) -> Places {
        let home = std::env::temp_dir().join(format!("zf-setup-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        fs::create_dir_all(&home).unwrap();
        Places { settings: home.join("settings"), home }
    }

    fn agent(places: &Places, id: &str) -> Agent {
        agents(places).into_iter().find(|a| a.id == id).unwrap()
    }

    #[test]
    fn an_entry_is_added_and_removed_and_nothing_else_changes() {
        let places = places("edit");
        let file = places.home.join(".cursor/mcp.json");
        let cursor = agent(&places, "cursor");
        assert!(!cursor.is_installed());
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        assert!(cursor.is_installed());
        let mine = "{\n  \"z\": 1,\n  \"mcpServers\": {\n    \"other\": {\n      \"command\": \"x\"\n    }\n  },\n  \"a\": [\n    true\n  ]\n}\n";
        fs::write(&file, mine).unwrap();

        assert_eq!(cursor.add("/opt/zeroframe").unwrap(), Outcome::Done);
        assert_eq!(cursor.add("/opt/zeroframe").unwrap(), Outcome::AlreadyDone);
        let text = fs::read_to_string(&file).unwrap();
        let v: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["mcpServers"]["zeroframe"], json!({"command": "/opt/zeroframe", "args": ["mcp"]}));
        assert_eq!(v["mcpServers"]["other"]["command"], "x");
        assert!(text.find("\"z\"").unwrap() < text.find("\"a\"").unwrap(), "order kept: {text}");
        assert_eq!(fs::read_to_string(places.home.join(".cursor/mcp.json.before-zeroframe")).unwrap(), mine);

        assert_eq!(cursor.remove().unwrap(), Outcome::Done);
        assert_eq!(fs::read_to_string(&file).unwrap(), mine);
        assert_eq!(cursor.remove().unwrap(), Outcome::AlreadyDone);
        let _ = fs::remove_dir_all(places.home);
    }

    #[test]
    fn a_file_that_is_not_plain_json_is_left_alone() {
        let places = places("comments");
        let file = places.settings.join("Code/User/mcp.json");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        for odd in ["{\n  // my servers\n  \"servers\": {}\n}", "[]", "{\"servers\": 3}"] {
            fs::write(&file, odd).unwrap();
            let Outcome::ByHand(what) = agent(&places, "vscode").add("C:\\zf\\zeroframe.exe").unwrap() else { panic!("{odd}") };
            assert!(what.contains("zeroframe.exe") && what.contains("\"servers\""), "{what}");
            assert_eq!(fs::read_to_string(&file).unwrap(), odd);
        }
        let _ = fs::remove_dir_all(places.home);
    }

    #[test]
    fn an_agent_without_settings_yet_gets_them() {
        let places = places("new");
        fs::create_dir_all(places.home.join(".config/opencode")).unwrap();
        assert_eq!(agent(&places, "opencode").add("/opt/zeroframe").unwrap(), Outcome::Done);
        let v: Value = serde_json::from_str(&fs::read_to_string(places.home.join(".config/opencode/opencode.json")).unwrap()).unwrap();
        assert_eq!(v["mcp"]["zeroframe"]["command"], json!(["/opt/zeroframe", "mcp"]));
        let _ = fs::remove_dir_all(places.home);
    }
}
