//! Which file to start for a program the caller names, always without a shell. A bare name is looked
//! up on `PATH` and in npm's and the usual user folders, never in the current folder. npm's `.cmd`
//! shim on Windows is not run through `cmd`: the node script or program it names is started itself,
//! and a shim of any other shape is refused.

use std::ffi::OsString;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

/// The longest shim read; npm's are under 1 KiB.
const MAX_SHIM_BYTES: u64 = 64 * 1024;

/// A program to start: a bare name or an absolute path, and its arguments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Program {
    pub path: PathBuf,
    pub args: Vec<String>,
}

impl Program {
    pub fn new(path: impl Into<PathBuf>, args: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self { path: path.into(), args: args.into_iter().map(Into::into).collect() }
    }
}

/// Why a program cannot be started.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProgramError {
    NotFound(PathBuf),
    /// A relative path: it would be looked up in the current folder.
    Relative(PathBuf),
    /// A script that only a shell can run.
    Shim(PathBuf),
    /// A node script and no node program to run it with.
    NoNode(PathBuf),
}

impl std::fmt::Display for ProgramError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound(path) => write!(f, "program not found: {}", path.display()),
            Self::Relative(path) => write!(f, "not a program name or a full path: {}", path.display()),
            Self::Shim(path) => write!(f, "cannot be started without a shell: {}", path.display()),
            Self::NoNode(path) => write!(f, "node was not found to run {}", path.display()),
        }
    }
}

impl std::error::Error for ProgramError {}

/// The folders programs are looked up in: `PATH`, then npm's and the usual user folders.
pub fn search_dirs() -> Vec<PathBuf> {
    search_dirs_in(|name| std::env::var_os(name), cfg!(windows))
}

/// [`search_dirs`] for the environment `var` answers from. Only absolute folders are kept.
pub fn search_dirs_in(var: impl Fn(&str) -> Option<OsString>, windows: bool) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = var("PATH").map(|path| std::env::split_paths(&path).collect()).unwrap_or_default();
    let folder = |name: &str| var(name).filter(|value| !value.is_empty()).map(PathBuf::from);
    if let Some(prefix) = folder("NPM_CONFIG_PREFIX") {
        dirs.push(if windows { prefix } else { prefix.join("bin") });
    }
    if let Some(home) = folder(if windows { "USERPROFILE" } else { "HOME" }) {
        for below in [".local/bin", ".npm-global/bin", ".npm-packages/bin", ".volta/bin", ".bun/bin", ".cargo/bin", ".grok/bin", "bin"] {
            dirs.push(home.join(below));
        }
        dirs.extend(nvm_dirs(&home));
    }
    if windows {
        dirs.extend(folder("APPDATA").map(|data| data.join("npm")));
        dirs.extend(["ProgramFiles", "ProgramFiles(x86)"].into_iter().filter_map(folder).map(|files| files.join("nodejs")));
        dirs.extend(folder("NVM_SYMLINK"));
    } else {
        dirs.extend(["/opt/homebrew/bin", "/usr/local/bin", "/home/linuxbrew/.linuxbrew/bin", "/usr/bin"].map(PathBuf::from));
    }
    let mut kept: Vec<PathBuf> = Vec::new();
    for dir in dirs {
        if dir.is_absolute() && !kept.contains(&dir) {
            kept.push(dir);
        }
    }
    kept
}

/// The `bin` folders of the node versions nvm holds, the newest first.
fn nvm_dirs(home: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(home.join(".nvm/versions/node")) else { return Vec::new() };
    let mut versions: Vec<PathBuf> = entries.flatten().take(256).map(|entry| entry.path()).collect();
    let number = |path: &PathBuf| -> Vec<u64> {
        let name = path.file_name().and_then(|name| name.to_str()).unwrap_or("");
        name.trim_start_matches('v').split('.').map(|part| part.parse().unwrap_or(0)).collect()
    };
    versions.sort_by_key(|path| std::cmp::Reverse(number(path)));
    versions.into_iter().map(|path| path.join("bin")).collect()
}

/// The first program of this bare name in `dirs`. On Windows a name without extension means its
/// `.exe`, `.cmd` or `.bat`; npm's extensionless shell script beside them is not taken.
pub fn find_program(name: &str, dirs: &[PathBuf]) -> Option<PathBuf> {
    let extended = cfg!(windows) && Path::new(name).extension().is_none();
    let names: Vec<String> =
        if extended { ["exe", "cmd", "bat"].iter().map(|ext| format!("{name}.{ext}")).collect() } else { vec![name.to_string()] };
    dirs.iter().filter(|dir| dir.is_absolute()).flat_map(|dir| names.iter().map(move |name| dir.join(name))).find(|path| can_run(path))
}

#[cfg(unix)]
fn can_run(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|data| data.is_file() && data.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn can_run(path: &Path) -> bool {
    path.is_file()
}

/// The file to start and the arguments it takes.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Resolved {
    pub path: PathBuf,
    pub args: Vec<String>,
}

pub(crate) fn resolve(program: &Program, dirs: &[PathBuf]) -> Result<Resolved, ProgramError> {
    let path = locate(&program.path, dirs)?;
    let extension = extension_of(&path);
    let mut resolved = match extension.as_str() {
        "cmd" | "bat" => through_shim(&path, dirs)?,
        "ps1" => return Err(ProgramError::Shim(path)),
        _ => Resolved { path, args: Vec::new() },
    };
    resolved.args.extend(program.args.iter().cloned());
    Ok(resolved)
}

fn extension_of(path: &Path) -> String {
    path.extension().and_then(|ext| ext.to_str()).unwrap_or("").to_ascii_lowercase()
}

fn locate(path: &Path, dirs: &[PathBuf]) -> Result<PathBuf, ProgramError> {
    let not_found = || ProgramError::NotFound(path.to_path_buf());
    if path.is_absolute() {
        if cfg!(windows) && path.extension().is_none() {
            return ["exe", "cmd", "bat"].iter().map(|ext| path.with_extension(ext)).find(|sibling| sibling.is_file()).ok_or_else(not_found);
        }
        return if path.is_file() { Ok(path.to_path_buf()) } else { Err(not_found()) };
    }
    let mut parts = path.components();
    match (parts.next(), parts.next()) {
        (Some(Component::Normal(name)), None) => name.to_str().and_then(|name| find_program(name, dirs)).ok_or_else(not_found),
        _ => Err(ProgramError::Relative(path.to_path_buf())),
    }
}

/// What a shim starts: the file beside it, and node's own flags when it is a node script.
#[derive(Debug, PartialEq, Eq)]
struct ShimTarget {
    node_flags: Option<Vec<String>>,
    /// The target from the shim's folder.
    below: String,
}

/// The last line of an npm or pnpm shim that passes the arguments on: `[interpreter [flags]]
/// "%dp0%\target" %*`.
fn parse_shim(text: &str) -> Option<ShimTarget> {
    let line = text.lines().map(str::trim).rfind(|line| line.ends_with("%*"))?;
    let call = line.strip_suffix("%*")?.trim_end().strip_suffix('"')?;
    let (before, quoted) = call.rsplit_once('"')?;
    let below = quoted.strip_prefix("%dp0%").or_else(|| quoted.strip_prefix("%~dp0"))?.to_string();
    let command = before.rsplit('&').next()?.trim().trim_start_matches('@');
    if command.is_empty() {
        return Some(ShimTarget { node_flags: None, below });
    }
    let (interpreter, flags) = match command.strip_prefix('"') {
        Some(rest) => rest.split_once('"')?,
        None => command.split_once(char::is_whitespace).unwrap_or((command, "")),
    };
    let node = ["%_prog%", "%~dp0\\node.exe", "%dp0%\\node.exe", "node", "node.exe"].iter().any(|name| interpreter.eq_ignore_ascii_case(name));
    let flags: Vec<String> = flags.split_whitespace().map(str::to_string).collect();
    (node && flags.iter().all(|flag| flag.starts_with('-') && !flag.contains(['%', '"']))).then_some(ShimTarget { node_flags: Some(flags), below })
}

/// `below` from the folder `dir`, with `\` or `/` and `..` in it.
fn join_below(dir: &Path, below: &str) -> Option<PathBuf> {
    let mut path = dir.to_path_buf();
    for part in below.split(['\\', '/']) {
        match part {
            "" | "." => {}
            ".." => path = path.parent()?.to_path_buf(),
            _ if part.contains(['%', ':']) => return None,
            _ => path.push(part),
        }
    }
    Some(path)
}

fn read_shim(path: &Path) -> Option<String> {
    let mut text = String::new();
    std::fs::File::open(path).ok()?.take(MAX_SHIM_BYTES + 1).read_to_string(&mut text).ok()?;
    (text.len() as u64 <= MAX_SHIM_BYTES).then_some(text)
}

fn through_shim(shim: &Path, dirs: &[PathBuf]) -> Result<Resolved, ProgramError> {
    let refused = || ProgramError::Shim(shim.to_path_buf());
    let target = read_shim(shim).and_then(|text| parse_shim(&text)).ok_or_else(refused)?;
    let dir = shim.parent().ok_or_else(refused)?;
    let file = join_below(dir, &target.below).filter(|file| file.is_file()).ok_or_else(refused)?;
    let extension = extension_of(&file);
    let Some(mut args) = target.node_flags else {
        return if extension == "exe" { Ok(Resolved { path: file, args: Vec::new() }) } else { Err(refused()) };
    };
    if !["js", "cjs", "mjs", ""].contains(&extension.as_str()) {
        return Err(refused());
    }
    let beside = dir.join("node.exe");
    let node = if beside.is_file() { Some(beside) } else { find_program("node", dirs) };
    let node = node.filter(|node| !["cmd", "bat", "ps1"].contains(&extension_of(node).as_str())).ok_or_else(|| ProgramError::NoNode(file.clone()))?;
    args.push(file.to_string_lossy().into_owned());
    Ok(Resolved { path: node, args })
}

#[cfg(test)]
mod tests {
    use super::*;

    const NPM: &str = "@ECHO off\r\nGOTO start\r\n:find_dp0\r\nSET dp0=%~dp0\r\nEXIT /b\r\n:start\r\nSETLOCAL\r\nCALL :find_dp0\r\n\r\nIF EXIST \"%dp0%\\node.exe\" (\r\n  SET \"_prog=%dp0%\\node.exe\"\r\n) ELSE (\r\n  SET \"_prog=node\"\r\n  SET PATHEXT=%PATHEXT:;.JS;=;%\r\n)\r\n\r\nendLocal & goto #_undefined_# 2>NUL || title %COMSPEC% & \"%_prog%\"  \"%dp0%\\node_modules\\@scope\\agent\\dist\\index.js\" %*\r\n";
    const PNPM: &str = "@IF EXIST \"%~dp0\\node.exe\" (\r\n  \"%~dp0\\node.exe\" --no-warnings \"%~dp0\\..\\lib\\cli.js\" %*\r\n) ELSE (\r\n  @SET PATHEXT=%PATHEXT:;.JS;=;%\r\n  node --no-warnings \"%~dp0\\..\\lib\\cli.js\" %*\r\n)\r\n";

    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("craft-acp-program-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(std::fs::create_dir_all(&dir).is_ok());
        dir
    }

    fn write(path: &Path, text: &str) {
        assert!(path.parent().is_some_and(|dir| std::fs::create_dir_all(dir).is_ok()) && std::fs::write(path, text).is_ok());
    }

    #[test]
    fn npm_and_pnpm_shims_name_their_script() {
        assert_eq!(parse_shim(NPM), Some(ShimTarget { node_flags: Some(vec![]), below: "\\node_modules\\@scope\\agent\\dist\\index.js".into() }));
        assert_eq!(parse_shim(PNPM), Some(ShimTarget { node_flags: Some(vec!["--no-warnings".into()]), below: "\\..\\lib\\cli.js".into() }));
        assert_eq!(parse_shim("@\"%~dp0\\agent.exe\" %*"), Some(ShimTarget { node_flags: None, below: "\\agent.exe".into() }));
    }

    #[test]
    fn any_other_script_is_refused() {
        for text in [
            "",
            "@echo off\r\nstart calc\r\n",
            "python \"%~dp0\\agent.py\" %*",
            "node \"C:\\elsewhere\\agent.js\" %*",
            "node -e \"code\" \"%~dp0\\agent.js\" %*",
            "\"%_prog%\" \"%dp0%\\agent.js\"",
        ] {
            assert_eq!(parse_shim(text), None, "{text}");
        }
        assert_eq!(join_below(Path::new("/a"), "\\b\\%X%"), None);
        assert_eq!(join_below(Path::new("/a/b"), "\\..\\c"), Some(PathBuf::from("/a/c")));
    }

    #[test]
    fn a_shim_starts_node_with_the_script_and_the_arguments() {
        let dir = folder("shim");
        let script = dir.join("node_modules").join("@scope").join("agent").join("dist").join("index.js");
        write(&script, "");
        write(&dir.join("agent.cmd"), NPM);
        write(&dir.join("node.exe"), "");
        let program = Program::new(dir.join("agent.cmd"), ["acp"]);
        let resolved = resolve(&program, &[]);
        assert_eq!(resolved, Ok(Resolved { path: dir.join("node.exe"), args: vec![script.to_string_lossy().into_owned(), "acp".into()] }));
        // Without node anywhere it is said so.
        assert!(std::fs::remove_file(dir.join("node.exe")).is_ok());
        assert_eq!(resolve(&program, &[]), Err(ProgramError::NoNode(script)));
        write(&dir.join("other.cmd"), "@echo hi\r\n");
        assert_eq!(resolve(&Program::new(dir.join("other.cmd"), ["x"]), &[]), Err(ProgramError::Shim(dir.join("other.cmd"))));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_name_is_never_looked_up_in_the_current_folder() {
        let relative = Program::new(Path::new("dir").join("agent"), Vec::<String>::new());
        assert_eq!(resolve(&relative, &[]), Err(ProgramError::Relative(relative.path.clone())));
        // The test runs in the crate's folder, where Cargo.toml stands.
        assert!(Path::new("Cargo.toml").is_file());
        assert_eq!(find_program("Cargo.toml", &[PathBuf::from("."), PathBuf::new()]), None);
    }

    #[test]
    fn search_folders_are_absolute_and_listed_once() {
        let home = folder("home");
        for version in ["v9.1.0", "v20.0.0", "v9.12.0"] {
            write(&home.join(".nvm/versions/node").join(version).join("bin/node"), "");
        }
        let path = std::env::join_paths([home.join("first"), PathBuf::from("."), home.join("first")]).unwrap_or_default();
        let dirs = search_dirs_in(
            |name| match name {
                "PATH" => Some(path.clone()),
                "HOME" => Some(home.clone().into_os_string()),
                _ => None,
            },
            false,
        );
        assert_eq!(dirs.first(), Some(&home.join("first")));
        assert!(dirs.iter().all(|dir| dir.is_absolute()));
        assert_eq!(dirs.iter().filter(|dir| **dir == home.join("first")).count(), 1);
        let nvm: Vec<&PathBuf> = dirs.iter().filter(|dir| dir.starts_with(home.join(".nvm"))).collect();
        let expected = ["v20.0.0", "v9.12.0", "v9.1.0"].map(|version| home.join(".nvm/versions/node").join(version).join("bin"));
        assert_eq!(nvm, expected.iter().collect::<Vec<_>>());
        let _ = std::fs::remove_dir_all(&home);
    }
}
