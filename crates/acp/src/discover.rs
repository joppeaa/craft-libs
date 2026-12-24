//! The coding agents the client knows and which of them are installed here. Nothing is started but
//! `--version`, and no login file is ever opened: only whether it stands there. Ported from
//! SolidCraft's `discover.rs`.

use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use crate::process::output_within;
use crate::program::{Program, find_program, resolve, search_dirs};

/// A coding agent that speaks ACP.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Known {
    pub id: &'static str,
    pub name: &'static str,
    /// Its program names; the first one found is used.
    pub programs: &'static [&'static str],
    /// The arguments that make it speak ACP.
    pub args: &'static [&'static str],
    /// The command that installs it, for the user to run.
    pub install: &'static str,
    /// Where its login file stands below the home folder.
    login: &'static str,
    /// A variable that names another folder for that file, and the file in it.
    moved: (&'static str, &'static str),
}

pub const KNOWN: [Known; 3] = [
    Known {
        id: "claude",
        name: "Claude Code",
        programs: &["claude-agent-acp", "claude-code-acp"],
        args: &[],
        install: "npm install -g @agentclientprotocol/claude-agent-acp",
        login: ".claude/.credentials.json",
        moved: ("CLAUDE_CONFIG_DIR", ".credentials.json"),
    },
    Known {
        id: "codex",
        name: "Codex",
        programs: &["codex-acp"],
        args: &[],
        install: "npm install -g @agentclientprotocol/codex-acp",
        login: ".codex/auth.json",
        moved: ("CODEX_HOME", "auth.json"),
    },
    Known {
        id: "opencode",
        name: "OpenCode",
        programs: &["opencode"],
        args: &["acp"],
        install: "npm install -g opencode-ai",
        login: ".local/share/opencode/auth.json",
        moved: ("XDG_DATA_HOME", "opencode/auth.json"),
    },
];

/// Where to look. [`Places::of_this_computer`] is the usual one; a test gives its own folders.
#[derive(Clone, Debug, Default)]
pub struct Places {
    /// Where programs are looked up.
    pub dirs: Vec<PathBuf>,
    pub home: Option<PathBuf>,
    /// The variables that move an agent's folder, such as `CODEX_HOME`, with their values.
    pub folders: Vec<(String, PathBuf)>,
}

impl Places {
    pub fn of_this_computer() -> Self {
        let folder = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty()).map(PathBuf::from);
        Self {
            dirs: search_dirs(),
            home: folder(if cfg!(windows) { "USERPROFILE" } else { "HOME" }),
            folders: KNOWN.iter().filter_map(|known| Some((known.moved.0.to_string(), folder(known.moved.0)?))).collect(),
        }
    }
}

/// Whether the agent looks signed in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Login {
    Found,
    Missing,
    /// It may keep its login elsewhere, such as macOS's keychain.
    Unknown,
}

/// An installed agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    pub known: Known,
    /// Ready for [`crate::Client::start`].
    pub program: Program,
    pub version: Option<String>,
    pub login: Login,
    /// Why it may not start.
    pub problem: Option<String>,
}

/// The installed agents. Runs each one's `--version` for at most `limit`, so call it from a thread
/// that may wait.
pub fn discover(limit: Duration) -> Vec<Found> {
    discover_in(&Places::of_this_computer(), limit)
}

pub fn discover_in(places: &Places, limit: Duration) -> Vec<Found> {
    KNOWN
        .iter()
        .filter_map(|known| {
            let path = known.programs.iter().find_map(|name| find_program(name, &places.dirs))?;
            let program = Program::new(path, known.args.iter().copied());
            let (version, problem) = probe(&program, &places.dirs, limit);
            Some(Found { known: *known, program, version, login: login(known, places), problem })
        })
        .collect()
}

fn login(known: &Known, places: &Places) -> Login {
    let (variable, below) = known.moved;
    let moved = places.folders.iter().find(|(name, _)| name == variable).map(|(_, folder)| folder.join(below));
    let Some(file) = moved.or_else(|| places.home.as_ref().map(|home| home.join(known.login))) else { return Login::Unknown };
    if file.is_file() {
        Login::Found
    } else if known.id == "claude" && cfg!(target_os = "macos") {
        Login::Unknown
    } else {
        Login::Missing
    }
}

/// The version `--version` prints, or why it did not.
fn probe(program: &Program, dirs: &[PathBuf], limit: Duration) -> (Option<String>, Option<String>) {
    let resolved = match resolve(&Program::new(program.path.clone(), ["--version"]), dirs) {
        Ok(resolved) => resolved,
        Err(e) => return (None, Some(e.to_string())),
    };
    let mut command = Command::new(&resolved.path);
    command.args(&resolved.args);
    // Never the app's current folder.
    if let Some(dir) = resolved.path.parent() {
        command.current_dir(dir);
    }
    if let Ok(path) = std::env::join_paths(dirs) {
        command.env("PATH", path);
    }
    match output_within(command, limit) {
        Some(text) => (version_in(&text), None),
        None => (None, Some("--version failed or took too long".to_string())),
    }
}

/// The first word that is a version number.
fn version_in(output: &str) -> Option<String> {
    output
        .split_whitespace()
        .map(|word| word.trim_start_matches('v'))
        .find(|word| word.starts_with(|c: char| c.is_ascii_digit()))
        .map(|word| word.chars().take(40).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_version_is_the_first_number() {
        assert_eq!(version_in("codex-cli 0.4.1\n"), Some("0.4.1".into()));
        assert_eq!(version_in("v1.2.3 (Claude Code)"), Some("1.2.3".into()));
        assert_eq!(version_in("no version here"), None);
    }
}
