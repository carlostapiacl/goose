//! The paths goose loads code or config from outside the sandbox, and the file tools' check
//! against writing them.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use super::launcher::{readonly_flag, with_cwd};
use super::settings::{configured, SandboxConfig};
use super::SANDBOX_COMMAND_KEY;
use crate::config::paths::{Paths, SourceDirs};
use crate::config::Config;

/// Paths relative to the workspace that goose or git load later, outside the sandbox.
const WORKSPACE_READONLY: [&str; 5] = [
    ".agents",
    ".goose",
    ".config/goose",
    ".git/hooks",
    ".git/config",
];

/// Every place goose later reads code or config from, outside any sandbox: the config
/// files `Config` actually loads (including `GOOSE_ADDITIONAL_CONFIG_FILES`), the plugin and
/// agent homes, Summon's recipe and agent directories (taken from Summon itself), and the
/// workspace loaders. A new loader adds its path here.
pub fn readonly_paths(cwd: &Path) -> Vec<PathBuf> {
    unique(base_paths(cwd))
}

fn base_paths(cwd: &Path) -> Vec<PathBuf> {
    let mut paths = vec![
        Paths::config_dir(),
        Paths::plugins_dir(),
        Paths::agents_dir(),
    ];
    // Relative entries (GOOSE_RECIPE_PATH, GOOSE_ADDITIONAL_CONFIG_FILES) are read from
    // goose's own directory, but the launcher runs in the session's.
    let absolute = |path: &PathBuf| std::path::absolute(path).unwrap_or_else(|_| path.clone());
    paths.extend(SourceDirs::for_working_dir(cwd).all().map(absolute));
    paths.extend(Config::global().config_paths().iter().map(absolute));
    paths.extend(WORKSPACE_READONLY.iter().map(|rel| cwd.join(rel)));
    // In a linked worktree or a checkout with a separate git dir, `.git` is a file and git
    // reads hooks and config from the directories it names.
    if let Ok(canonical) = cwd.canonicalize() {
        let own = canonical.join(".git");
        for git_dir in crate::hints::import_files::git_metadata_directories(&canonical)
            .into_iter()
            .filter(|git_dir| *git_dir != own)
        {
            paths.push(git_dir.join("hooks"));
            paths.push(git_dir.join("config"));
        }
    }
    // Plugin hooks were loaded from the directory goose started in, which a resumed session
    // can leave different from its own (the CLI changes into the session's directory later).
    for root in loader_roots() {
        paths.extend(WORKSPACE_READONLY.iter().map(|rel| root.join(rel)));
    }
    paths
}

fn loader_roots_registry() -> &'static std::sync::Mutex<Vec<PathBuf>> {
    static ROOTS: OnceLock<std::sync::Mutex<Vec<PathBuf>>> = OnceLock::new();
    ROOTS.get_or_init(Default::default)
}

/// Records a workspace goose loaded code from at startup (plugin hooks), so its loaders stay
/// protected for the rest of the process whatever directory a session runs in.
pub fn note_loader_root(root: &Path) {
    let root = std::path::absolute(root).unwrap_or_else(|_| root.to_path_buf());
    let mut roots = loader_roots_registry()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if !roots.contains(&root) {
        roots.push(root);
    }
}

fn loader_roots() -> Vec<PathBuf> {
    loader_roots_registry()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

/// The base list plus the launcher programs themselves: a launcher stored in a writable
/// root could otherwise be rewritten by the command it confines. Any argument that names an
/// existing file, as the launcher will see it (`["node", "/opt/box/adapter.mjs"]`,
/// `{cwd}/adapter.mjs`, a path relative to the session), is launcher code too.
pub(super) fn protected_paths(config: &SandboxConfig, cwd: &Path) -> Vec<PathBuf> {
    protected_entries(config, cwd)
        .into_iter()
        .map(|(path, _)| path)
        .collect()
}

/// Each protected path with the comparable form it resolves to.
fn protected_entries(config: &SandboxConfig, cwd: &Path) -> Vec<(PathBuf, PathBuf)> {
    let mut paths = base_paths(cwd);
    paths.push(PathBuf::from(&config.command[0]));
    if let Some(status_command) = &config.status_command {
        paths.push(PathBuf::from(&status_command[0]));
    }
    paths.extend(
        config
            .command
            .iter()
            .chain(config.status_command.iter().flatten())
            .filter(|arg| !arg.starts_with('-') && readonly_flag(arg).is_none())
            .map(|arg| cwd.join(with_cwd(arg, cwd)))
            .filter(|path| path.is_file()),
    );
    unique_resolved(paths)
}

/// The file tools run inside goose, outside the launcher. With a sandbox asked for they may
/// not write where the shell can't: one `write` to config.yaml would otherwise turn the
/// sandbox off for the next command.
pub fn file_write_refusal(path: &Path, cwd: &Path) -> Option<String> {
    let protected = match configured() {
        Ok(None) => return None,
        Ok(Some(config)) => protected_entries(&config, cwd),
        // Which programs are launcher code is unknown, so nothing is written, as nothing runs.
        Err(error) => {
            return Some(format!(
                "{} was not written: the sandbox settings are unusable ({error})",
                path.display()
            ))
        }
    };
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    // The target, and every directory `write` would create on the way: `.goose/x/../../out`
    // creates `.goose/x` although the file lands outside. Directories that already exist are
    // only passed through.
    let mut prefix = PathBuf::new();
    let mut checked = Vec::new();
    for component in path.components() {
        prefix.push(component);
        if prefix == path || std::fs::symlink_metadata(&prefix).is_err() {
            checked.push(prefix.clone());
        }
    }
    for target in checked {
        let target = comparable(&resolved(&target));
        if let Some((protected, _)) = protected.iter().find(|(_, real)| target.starts_with(real)) {
            return Some(format!(
                "{} is read-only while {SANDBOX_COMMAND_KEY} is set: goose loads {} outside the sandbox",
                path.display(),
                protected.display()
            ));
        }
    }
    hard_link_refusal(&path)
}

/// A second name for a file elsewhere (a hard link made from the workspace) can't be told
/// apart from the path alone, and writing through it changes the protected file.
#[cfg(unix)]
fn hard_link_refusal(path: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path).ok()?;
    (meta.is_file() && meta.nlink() > 1).then(|| {
        format!(
            "{} was not written: it has {} hard links while {SANDBOX_COMMAND_KEY} is set, and one may be a file goose loads outside the sandbox",
            path.display(),
            meta.nlink()
        )
    })
}

#[cfg(not(unix))]
fn hard_link_refusal(_path: &Path) -> Option<String> {
    None
}

/// Resolves the path the way the kernel will: symlinks as far as it exists, then `..`
/// lexically through the directories a write would create. Neither a link in the workspace
/// (also one to a file not created yet) nor a missing directory can then alias a protected
/// path.
fn resolved(path: &Path) -> PathBuf {
    resolved_within(path, 0)
}

/// Linux gives up after 40 links in one lookup; so does this.
const MAX_LINKS: usize = 40;

fn resolved_within(path: &Path, depth: usize) -> PathBuf {
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            part => {
                out.push(part);
                if let Ok(real) = out.canonicalize() {
                    out = real;
                } else if depth < MAX_LINKS {
                    // A dangling link: a write through it creates its target.
                    if let Ok(target) = std::fs::read_link(&out) {
                        let parent = out.parent().map(Path::to_path_buf).unwrap_or_default();
                        out = resolved_within(&parent.join(target), depth + 1);
                    }
                }
            }
        }
    }
    out
}

/// macOS and Windows file systems ignore case by default, so `.GIT/HOOKS` is `.git/hooks`.
fn comparable(path: &Path) -> PathBuf {
    if cfg!(any(target_os = "macos", windows)) {
        PathBuf::from(path.to_string_lossy().to_lowercase())
    } else {
        path.to_path_buf()
    }
}

/// A launcher treats each entry as its whole subtree, so an entry that resolves inside
/// another adds nothing, and an engine that holds absent paths with placeholders can trip
/// on the pair. Compared resolved: a child that is a symlink out of its parent stays.
fn unique(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    unique_resolved(paths)
        .into_iter()
        .map(|(path, _)| path)
        .collect()
}

fn unique_resolved(paths: Vec<PathBuf>) -> Vec<(PathBuf, PathBuf)> {
    let mut seen = HashSet::new();
    let paths: Vec<(PathBuf, PathBuf)> = paths
        .into_iter()
        .filter(|path| !path.as_os_str().is_empty() && seen.insert(path.clone()))
        .map(|path| {
            let real = comparable(&resolved(&path));
            (path, real)
        })
        .collect();
    paths
        .iter()
        .filter(|(path, real)| {
            !paths.iter().any(|(other, other_real)| {
                other != path && path.starts_with(other) && real.starts_with(other_real)
            })
        })
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launcher_programs_are_protected_and_paths_listed_once() {
        let config = SandboxConfig {
            command: vec!["/opt/box/run".into()],
            status_command: Some(vec!["/opt/box/status".into()]),
        };
        let paths = protected_paths(&config, Path::new("/w"));
        assert!(paths.contains(&PathBuf::from("/opt/box/run")));
        assert!(paths.contains(&PathBuf::from("/opt/box/status")));
        assert_eq!(unique(paths.clone()), paths);
        let adapter = tempfile::NamedTempFile::new().unwrap();
        let adapter = adapter.path().to_str().unwrap().to_string();
        let interpreted = SandboxConfig {
            command: vec!["/usr/bin/node".into(), adapter.clone(), "--".into()],
            status_command: None,
        };
        let paths = protected_paths(&interpreted, Path::new("/w"));
        assert!(paths.contains(&PathBuf::from(&adapter)));
        assert!(!paths.contains(&PathBuf::from("--")));
        let a = PathBuf::from("/a");
        let b = PathBuf::from("/b");
        assert_eq!(
            unique(vec![a.clone(), b.clone(), a.join("x"), a.clone()]),
            vec![a, b]
        );
    }

    #[cfg(unix)]
    #[test]
    fn nested_entries_are_listed_once_unless_a_link_leaves_the_parent() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let goose = root.join(".goose");
        std::fs::create_dir_all(root.join("elsewhere")).unwrap();
        assert_eq!(
            unique(vec![goose.clone(), goose.join("agents"), PathBuf::new()]),
            vec![goose.clone()]
        );
        std::fs::create_dir_all(&goose).unwrap();
        std::os::unix::fs::symlink(root.join("elsewhere"), goose.join("recipes")).unwrap();
        assert_eq!(
            unique(vec![goose.clone(), goose.join("recipes")]),
            vec![goose.clone(), goose.join("recipes")]
        );
    }

    #[cfg(unix)]
    #[test]
    fn resolved_follows_links_and_missing_parents() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join(".git/hooks")).unwrap();
        std::os::unix::fs::symlink(root.join(".git/hooks"), root.join("link")).unwrap();
        let hooks = root.join(".git/hooks/x");
        assert_eq!(resolved(&root.join("link/x")), hooks);
        assert_eq!(resolved(&root.join("new/dir/../../.git/hooks/x")), hooks);
        assert_eq!(resolved(&root.join("./.git/./hooks/x")), hooks);
        assert_eq!(resolved(&root.join("new/../link/x")), hooks);
        // A link to a file not created yet resolves to where the write would land.
        std::os::unix::fs::symlink(root.join(".git/hooks/post-merge"), root.join("dangling"))
            .unwrap();
        assert_eq!(
            resolved(&root.join("dangling")),
            root.join(".git/hooks/post-merge")
        );
        // A loop ends instead of recursing forever.
        std::os::unix::fs::symlink(root.join("loop-b"), root.join("loop-a")).unwrap();
        std::os::unix::fs::symlink(root.join("loop-a"), root.join("loop-b")).unwrap();
        let _ = resolved(&root.join("loop-a"));
    }

    #[test]
    fn workspaces_goose_loaded_from_stay_protected_from_any_session() {
        let started = tempfile::tempdir().unwrap();
        let session = tempfile::tempdir().unwrap();
        note_loader_root(started.path());
        let paths = readonly_paths(session.path());
        let started = std::path::absolute(started.path()).unwrap();
        for rel in [".agents", ".goose"] {
            assert!(
                paths.iter().any(|path| started.join(rel).starts_with(path)),
                "{rel} of the start directory: {paths:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn adapter_scripts_are_protected_wherever_they_are_named() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        std::fs::write(cwd.join("adapter.mjs"), "").unwrap();
        std::fs::write(cwd.join("status.mjs"), "").unwrap();
        let config = SandboxConfig {
            command: vec![
                "/usr/bin/node".into(),
                "{cwd}/adapter.mjs".into(),
                "--write".into(),
                "{cwd}".into(),
                "{readonly:--deny}".into(),
            ],
            status_command: Some(vec!["/usr/bin/node".into(), "status.mjs".into()]),
        };
        let paths = protected_paths(&config, &cwd);
        assert!(paths.contains(&cwd.join("adapter.mjs")), "{paths:?}");
        assert!(paths.contains(&cwd.join("status.mjs")), "{paths:?}");
        assert!(!paths.contains(&cwd), "the workspace itself stays writable");
    }

    #[test]
    fn readonly_paths_cover_workspace_loaders() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let paths = readonly_paths(cwd);
        for rel in [
            ".agents",
            ".goose",
            ".config/goose",
            ".git/hooks",
            ".git/config",
            ".goose/recipes",
            ".claude/agents",
        ] {
            assert!(
                paths.iter().any(|path| cwd.join(rel).starts_with(path)),
                "{rel}"
            );
        }
        assert!(
            !paths.contains(&cwd.join(".goose/recipes")),
            "nested entries are listed once, under their ancestor"
        );
        assert!(paths.contains(&Paths::config_dir()));
        assert!(paths.contains(&Paths::plugins_dir()));
        assert!(paths.iter().all(|path| path.is_absolute()));
    }
}
