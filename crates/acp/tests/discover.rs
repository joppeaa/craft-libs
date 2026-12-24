//! Finding agents, in folders made by the test: never the real user folder.

use std::path::{Path, PathBuf};
use std::time::Duration;

use craft_acp::discover::{Login, Places, discover_in};

const AGENT: &str = env!("CARGO_BIN_EXE_craft-acp-test-agent");

fn folder(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("discover-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    assert!(std::fs::create_dir_all(&dir).is_ok());
    dir
}

/// The scripted agent under an agent's program name.
fn install(dir: &Path, name: &str) -> PathBuf {
    let path = dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    assert!(std::fs::create_dir_all(dir).is_ok());
    assert!(std::fs::hard_link(AGENT, &path).or_else(|_| std::fs::copy(AGENT, &path).map(drop)).is_ok());
    path
}

fn places(root: &Path) -> Places {
    Places { dirs: vec![root.join("bin")], home: Some(root.join("home")), folders: Vec::new() }
}

#[test]
fn an_installed_agent_is_found_with_its_version_and_login_file() {
    let root = folder("found");
    let program = install(&root.join("bin"), "opencode");
    let mut places = places(&root);
    let found = discover_in(&places, Duration::from_secs(5));
    let seen: Vec<_> = found.iter().map(|f| (f.known.id, f.version.as_deref(), f.login, f.problem.as_deref())).collect();
    assert_eq!(seen, [("opencode", Some("1.2.3"), Login::Missing, None)]);
    assert_eq!(found.first().map(|f| (f.program.path.clone(), f.program.args.clone())), Some((program, vec!["acp".to_string()])));

    let data = root.join("home/.local/share/opencode");
    assert!(std::fs::create_dir_all(&data).is_ok() && std::fs::write(data.join("auth.json"), "").is_ok());
    let login = |places: &Places| discover_in(places, Duration::from_secs(5)).first().map(|f| f.login);
    assert_eq!(login(&places), Some(Login::Found));
    // A variable that moves the agent's folder is followed.
    places.folders = vec![("XDG_DATA_HOME".to_string(), root.join("elsewhere"))];
    assert_eq!(login(&places), Some(Login::Missing));
}

#[test]
fn a_version_that_never_comes_is_given_up() {
    let root = folder("stalls");
    install(&root.join("bin"), "codex-acp");
    let found = discover_in(&places(&root), Duration::from_millis(300));
    let seen: Vec<_> = found.iter().map(|f| (f.known.id, f.version.is_none(), f.problem.is_some())).collect();
    assert_eq!(seen, [("codex", true, true)]);
}

#[test]
fn nothing_is_found_where_nothing_is() {
    let root = folder("empty");
    assert!(discover_in(&places(&root), Duration::from_secs(1)).is_empty());
}
