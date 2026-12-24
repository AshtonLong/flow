//! Finds an agent's executable. An app started from the desktop has a shorter
//! `PATH` than a terminal, so the installers' usual folders are searched too.

use std::env;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use flow_core::config::ReflowAgent;

/// The executable's name; `None` for a local model, which has none.
pub fn command_name(agent: ReflowAgent) -> Option<&'static str> {
    Some(match agent {
        ReflowAgent::Codex => "codex",
        ReflowAgent::Claude => "claude",
        ReflowAgent::Antigravity => "agy",
        ReflowAgent::Opencode => "opencode",
        ReflowAgent::Local => return None,
    })
}

pub(crate) fn home() -> Option<PathBuf> {
    env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).filter(|h| !h.is_empty()).map(PathBuf::from)
}

/// Where the agents' installers, npm, Bun and nvm put executables.
fn usual_folders() -> Vec<PathBuf> {
    let mut folders = Vec::new();
    if cfg!(windows) {
        folders.extend(env::var_os("APPDATA").map(|dir| Path::new(&dir).join("npm")));
        folders.extend(env::var_os("LOCALAPPDATA").map(|dir| Path::new(&dir).join("agy").join("bin")));
    }
    if let Some(home) = home() {
        folders.extend(
            [".local/bin", ".opencode/bin", ".bun/bin", ".npm-global/bin", ".volta/bin"].map(|dir| home.join(dir)),
        );
        if let Ok(versions) = home.join(".nvm/versions/node").read_dir() {
            let mut versions: Vec<_> = versions.flatten().map(|v| v.path().join("bin")).collect();
            versions.sort();
            folders.extend(versions.into_iter().rev());
        }
    }
    if cfg!(unix) {
        folders.push("/usr/local/bin".into());
    }
    folders
}

fn search_folders() -> Vec<PathBuf> {
    let path = env::var_os("PATH").unwrap_or_default();
    env::split_paths(&path).filter(|dir| dir.is_absolute()).chain(usual_folders()).collect()
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

/// The file names a command can have. npm installs `.cmd` launchers on Windows;
/// their extensionless twin is a shell script.
fn file_names(name: &str) -> Vec<String> {
    if cfg!(windows) && Path::new(name).extension().is_none() {
        vec![format!("{name}.exe"), format!("{name}.cmd")]
    } else {
        vec![name.into()]
    }
}

fn find_in(folders: &[PathBuf], name: &str) -> Option<PathBuf> {
    let names = file_names(name);
    folders.iter().flat_map(|dir| names.iter().map(move |name| dir.join(name))).find(|path| is_executable(path))
}

/// The agent's executable: `command` when set (a path, or another name to look for).
pub fn find(agent: ReflowAgent, command: &str) -> Option<PathBuf> {
    let command = command.trim();
    if command.is_empty() {
        return find_in(&search_folders(), command_name(agent)?);
    }
    let path = match command.strip_prefix("~/").and_then(|rest| Some(home()?.join(rest))) {
        Some(path) => path,
        None => PathBuf::from(command),
    };
    if path.is_absolute() {
        return is_executable(&path).then_some(path);
    }
    // A relative path would depend on where Flow was started.
    (path.components().count() == 1).then(|| find_in(&search_folders(), command)).flatten()
}

/// `PATH` for the agent: npm's launchers need the `node` installed beside them.
pub fn path_for(executable: &Path) -> OsString {
    let folders = executable.parent().map(Path::to_path_buf).into_iter().chain(search_folders());
    env::join_paths(folders).unwrap_or_else(|_| env::var_os("PATH").unwrap_or_default())
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn finds_the_first_executable_file() {
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        fs::write(a.path().join("codex"), "not executable").unwrap();
        fs::create_dir(a.path().join("claude")).unwrap();
        for name in ["codex", "claude"] {
            let path = b.path().join(name);
            fs::write(&path, "#!/bin/sh\n").unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let folders = [a.path().to_path_buf(), b.path().to_path_buf()];
        assert_eq!(find_in(&folders, "codex"), Some(b.path().join("codex")));
        assert_eq!(find_in(&folders, "claude"), Some(b.path().join("claude")));
        assert_eq!(find_in(&folders, "agy"), None);

        let set = b.path().join("codex");
        assert_eq!(find(ReflowAgent::Claude, set.to_str().unwrap()), Some(set.clone()));
        assert_eq!(find(ReflowAgent::Claude, "/nowhere/claude"), None);
        assert_eq!(find(ReflowAgent::Claude, "bin/claude"), None);
        assert!(path_for(&set).to_str().unwrap().starts_with(b.path().to_str().unwrap()));
    }
}
