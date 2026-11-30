//! External sandbox launcher (`GOOSE_SANDBOX_COMMAND`).
//!
//! goose ships no sandbox engine. It runs confined processes through a launcher the user
//! names and owns the contract around it:
//!
//! - `GOOSE_SANDBOX_COMMAND` is an argv list (YAML list in config.yaml, JSON array in the
//!   environment). goose runs `<argv...> <program> <args...>`, and `{cwd}` in any element
//!   becomes the working directory.
//! - The protected paths (every place goose later loads code or config from outside any
//!   sandbox) reach the launcher in its own flags, so it needs no knowledge of goose: an
//!   element `{readonly:--deny-write}` becomes `--deny-write <path>` for each path, and
//!   `{readonly}` becomes the bare paths.
//! - The launcher also gets `GOOSE_SANDBOX_CWD` and `GOOSE_SANDBOX_READONLY` (an OS path
//!   list) in its environment, for adapters around sandboxes configured by file.
//! - Before the first confined process in a directory, goose runs a probe under the
//!   launcher. If it does not exit 0, nothing runs: goose never falls back to unconfined.
//! - `GOOSE_SANDBOX_STATUS_COMMAND` (optional argv, same expansion) prints a JSON object
//!   with `active` and `engine`, at the top level or under `confinement`. `active: false`
//!   refuses like a failed probe.
//!
//! A value that is set but unusable (a plain string, an empty list, a missing program) also
//! refuses. Both programs resolve to an absolute path through goose's search paths, never
//! relative to the workspace, so a repository cannot choose the launcher.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use serde::Serialize;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::Mutex;

use crate::agents::platform_extensions::developer::shell_process::ShellProcess;
use crate::config::paths::{Paths, SourceDirs};
use crate::config::search_path::SearchPaths;
use crate::config::{Config, ConfigError};

pub const SANDBOX_COMMAND_KEY: &str = "GOOSE_SANDBOX_COMMAND";
pub const SANDBOX_STATUS_COMMAND_KEY: &str = "GOOSE_SANDBOX_STATUS_COMMAND";
pub const SANDBOX_CWD_ENV: &str = "GOOSE_SANDBOX_CWD";
pub const SANDBOX_READONLY_ENV: &str = "GOOSE_SANDBOX_READONLY";
const CWD_PLACEHOLDER: &str = "{cwd}";
const READONLY_PLACEHOLDER: &str = "{readonly}";
const READONLY_FLAG_PLACEHOLDER: (&str, &str) = ("{readonly:", "}");
const PROBE_TIMEOUT: Duration = Duration::from_secs(20);
const PROBE_OUTPUT_LIMIT: u64 = 64 * 1024;

/// Paths relative to the workspace that goose or git load later, outside the sandbox.
const WORKSPACE_READONLY: [&str; 5] = [
    ".agents",
    ".goose",
    ".config/goose",
    ".git/hooks",
    ".git/config",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SandboxMode {
    Off,
    External,
}

/// Same shape for every caller (CLI, ACP), as proposed in #12805.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Confinement {
    pub mode: SandboxMode,
    pub active: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub engine: Option<String>,
    pub covers: Vec<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl Confinement {
    pub fn off() -> Self {
        Self {
            mode: SandboxMode::Off,
            active: false,
            engine: None,
            covers: Vec::new(),
            reason: None,
        }
    }

    /// Off, but a config file could not be read, so a sandbox set there is not applied.
    fn off_unverified(unreadable: &[PathBuf]) -> Self {
        let files = unreadable
            .iter()
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>()
            .join(", ");
        Self {
            reason: Some(format!(
                "could not read {files}; a {SANDBOX_COMMAND_KEY} set there is not applied"
            )),
            ..Self::off()
        }
    }

    /// Status when no sandbox is configured. Checking for config files goose skipped costs a
    /// parse of each one, so it happens only when someone asks for the status.
    fn unconfigured() -> Self {
        let unreadable = Config::global().unreadable_files();
        if unreadable.is_empty() {
            Self::off()
        } else {
            Self::off_unverified(&unreadable)
        }
    }

    pub fn refused(reason: impl Into<String>) -> Self {
        Self {
            mode: SandboxMode::External,
            active: false,
            engine: None,
            covers: Vec::new(),
            reason: Some(reason.into()),
        }
    }

    fn active(engine: Option<String>, covers: Vec<&'static str>) -> Self {
        Self {
            mode: SandboxMode::External,
            active: true,
            engine,
            covers,
            reason: None,
        }
    }

    /// A sandbox was asked for and cannot be provided: callers must not run anything.
    pub fn is_refused(&self) -> bool {
        self.mode == SandboxMode::External && !self.active
    }

    /// One line for people (`goose info`, the CLI banner): what is confined and by what, or
    /// why nothing is.
    pub fn summary(&self) -> String {
        match (self.active, &self.engine, &self.reason) {
            (true, Some(engine), _) => format!("{} ({engine})", self.covers.join(", ")),
            (true, None, _) => self.covers.join(", "),
            (false, _, Some(reason)) if self.is_refused() => format!("refused: {reason}"),
            (false, _, Some(reason)) => format!("off ({reason})"),
            (false, _, None) => "off".to_string(),
        }
    }

    pub fn refusal_message(&self) -> String {
        format!(
            "Not run: {SANDBOX_COMMAND_KEY} is set but the sandbox is not available ({}). \
             goose does not run commands outside it. Fix the sandbox or unset {SANDBOX_COMMAND_KEY}.",
            self.reason.as_deref().unwrap_or("unknown reason")
        )
    }
}

#[derive(Debug)]
struct SandboxConfig {
    command: Vec<String>,
    status_command: Option<Vec<String>>,
}

/// `Ok(None)` when unset. Anything set but unusable is an error, so the caller refuses.
fn configured() -> Result<Option<SandboxConfig>, String> {
    let config = Config::global();
    let Some(command) = read_argv(config, SANDBOX_COMMAND_KEY)? else {
        // goose skips a config file it can't parse, for every setting. One that names the
        // sandbox was meant to set it, so running unconfined would be the wrong guess.
        if let Some(file) = config
            .unreadable_files()
            .into_iter()
            .find(|file| names_sandbox(file))
        {
            return Err(format!(
                "{} can't be parsed and names {SANDBOX_COMMAND_KEY}; fix the file",
                file.display()
            ));
        }
        return Ok(None);
    };
    let status_command = read_argv(config, SANDBOX_STATUS_COMMAND_KEY)?;
    Ok(Some(SandboxConfig {
        command,
        status_command,
    }))
}

/// Only read when a config file failed to parse, so it costs nothing otherwise. A file that
/// can't even be read says nothing either way and stays reported as unread.
fn names_sandbox(file: &Path) -> bool {
    std::fs::read(file).is_ok_and(|bytes| {
        bytes
            .windows(SANDBOX_COMMAND_KEY.len())
            .any(|window| window == SANDBOX_COMMAND_KEY.as_bytes())
    })
}

/// Whether a sandbox was asked for, valid or not, without probing it.
pub fn requested() -> bool {
    !matches!(configured(), Ok(None))
}

/// Read like any other setting, from the config files goose can parse. A confined command
/// can't break those files (they are protected paths); one a person breaks is skipped by
/// all of goose and reported in the status, see [`Confinement::off_unverified`].
fn read_argv(config: &Config, key: &str) -> Result<Option<Vec<String>>, String> {
    // `get_param` treats a variable it can't decode as unset and falls back to the files.
    if std::env::var_os(key).is_some_and(|value| value.to_str().is_none()) {
        return Err(format!("{key} is not valid UTF-8"));
    }
    match config.get_param::<Vec<String>>(key) {
        Err(ConfigError::NotFound(_)) => Ok(None),
        Err(error) => Err(format!(
            "{key} must be a list such as [\"my-sandbox\", \"--\"]: {error}"
        )),
        Ok(argv) => validate_argv(key, argv)
            .and_then(|argv| resolve_program(key, argv))
            .map(Some),
    }
}

fn validate_argv(key: &str, argv: Vec<String>) -> Result<Vec<String>, String> {
    if argv.first().is_none_or(|program| program.trim().is_empty()) {
        return Err(format!("{key} is set but names no program"));
    }
    Ok(argv)
}

/// A relative program would resolve against the session's working directory, which the
/// workspace (or an ACP client) controls.
fn check_program_path(key: &str, program: &str) -> Result<(), String> {
    let path = Path::new(program);
    if program.contains(CWD_PLACEHOLDER) || program.starts_with(READONLY_FLAG_PLACEHOLDER.0) {
        return Err(format!("{key} cannot take its program from a placeholder"));
    }
    if !path.is_absolute() && path.components().count() > 1 {
        return Err(format!(
            "{key} names {program}: use an absolute path or a name on PATH"
        ));
    }
    Ok(())
}

fn resolve_program(key: &str, mut argv: Vec<String>) -> Result<Vec<String>, String> {
    check_program_path(key, &argv[0])?;
    let resolved = SearchPaths::builder()
        .resolve(&argv[0])
        .map_err(|error| format!("{key}: cannot find {}: {error}", argv[0]))?;
    match resolved.to_str() {
        Some(path) if resolved.is_absolute() => argv[0] = path.to_string(),
        _ => {
            return Err(format!(
                "{key}: {} resolved to {}, not an absolute path",
                argv[0],
                resolved.display()
            ))
        }
    }
    Ok(argv)
}

fn expand(argv: &[String], cwd: &Path, readonly: &[PathBuf]) -> Vec<OsString> {
    let mut expanded = Vec::with_capacity(argv.len());
    for arg in argv {
        if arg == READONLY_PLACEHOLDER {
            expanded.extend(readonly.iter().map(|path| path.clone().into_os_string()));
        } else if let Some(flag) = readonly_flag(arg) {
            for path in readonly {
                expanded.push(OsString::from(flag));
                expanded.push(path.clone().into_os_string());
            }
        } else {
            expanded.push(with_cwd(arg, cwd));
        }
    }
    expanded
}

/// Joins on the OS string, so a non-UTF-8 directory reaches the launcher unchanged.
fn with_cwd(arg: &str, cwd: &Path) -> OsString {
    let mut expanded = OsString::new();
    for (index, part) in arg.split(CWD_PLACEHOLDER).enumerate() {
        if index > 0 {
            expanded.push(cwd.as_os_str());
        }
        expanded.push(part);
    }
    expanded
}

fn readonly_flag(arg: &str) -> Option<&str> {
    let (prefix, suffix) = READONLY_FLAG_PLACEHOLDER;
    arg.strip_prefix(prefix)?
        .strip_suffix(suffix)
        .filter(|flag| !flag.is_empty())
}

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
fn protected_paths(config: &SandboxConfig, cwd: &Path) -> Vec<PathBuf> {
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

/// Fails when a path cannot be written as an OS path list (a `:` in a Unix path): an
/// empty or partial list would silently leave those paths writable.
fn launcher_env(cwd: &Path, readonly: &[PathBuf]) -> Result<Vec<(OsString, OsString)>, String> {
    let readonly = std::env::join_paths(readonly)
        .map_err(|error| format!("{SANDBOX_READONLY_ENV} cannot list a protected path: {error}"))?;
    Ok(vec![
        (SANDBOX_CWD_ENV.into(), cwd.as_os_str().to_owned()),
        (SANDBOX_READONLY_ENV.into(), readonly),
    ])
}

/// The argv and environment to put in front of a confined program.
#[derive(Debug, Clone)]
pub struct Launcher {
    pub argv: Vec<OsString>,
    pub env: Vec<(OsString, OsString)>,
}

impl Launcher {
    pub fn command(&self, program: impl AsRef<std::ffi::OsStr>) -> tokio::process::Command {
        let mut command = tokio::process::Command::new(&self.argv[0]);
        command
            .args(&self.argv[1..])
            .envs(self.env.iter().cloned())
            .arg(program);
        command
    }
}

/// What the next confined process runs under.
#[derive(Debug, Clone)]
pub enum Plan {
    Unconfined,
    Refuse(Confinement),
    Confined(Launcher, Confinement),
}

impl Plan {
    pub fn confinement(&self) -> Confinement {
        match self {
            Plan::Unconfined => Confinement::unconfigured(),
            Plan::Refuse(confinement) | Plan::Confined(_, confinement) => confinement.clone(),
        }
    }
}

/// `probe_command` builds the probe the way the caller builds a real confined program, so
/// both reach the launcher identically. `covers` names the execution paths it confines.
pub async fn plan<F, Fut>(cwd: &Path, covers: &[&'static str], probe_command: F) -> Plan
where
    F: FnOnce(Launcher) -> Fut,
    Fut: Future<Output = tokio::process::Command>,
{
    let config = match configured() {
        Ok(None) => return Plan::Unconfined,
        Err(reason) => return Plan::Refuse(Confinement::refused(reason)),
        Ok(Some(config)) => config,
    };
    let readonly = protected_paths(&config, cwd);
    let env = match launcher_env(cwd, &readonly) {
        Ok(env) => env,
        Err(reason) => return Plan::Refuse(Confinement::refused(reason)),
    };
    let launcher = Launcher {
        argv: expand(&config.command, cwd, &readonly),
        env,
    };
    let probe = probe_command(launcher.clone()).await;
    let key = cache_key(&config, &probe, &readonly, cwd);
    let confinement = cached(key, async {
        match check(&config, probe, cwd, &readonly, &launcher.env).await {
            Ok(engine) => Confinement::active(
                engine.or_else(|| program_name(&config.command[0])),
                covers.to_vec(),
            ),
            Err(reason) => Confinement::refused(reason),
        }
    })
    .await;
    if confinement.active {
        Plan::Confined(launcher, confinement)
    } else {
        Plan::Refuse(confinement)
    }
}

/// What a probe depends on: the status command, the probe's argv (launcher, shell, flags),
/// the protected paths (which adapters read from the environment) and the directory.
type CacheKey = (Option<Vec<String>>, Vec<OsString>, Vec<PathBuf>, PathBuf);
type CacheSlot = Arc<Mutex<Option<Confinement>>>;

fn cache_key(
    config: &SandboxConfig,
    probe: &tokio::process::Command,
    readonly: &[PathBuf],
    cwd: &Path,
) -> CacheKey {
    let probe = probe.as_std();
    let argv = std::iter::once(probe.get_program())
        .chain(probe.get_args())
        .map(ToOwned::to_owned)
        .collect();
    (
        config.status_command.clone(),
        argv,
        readonly.to_vec(),
        cwd.to_path_buf(),
    )
}

fn cache() -> &'static std::sync::Mutex<HashMap<CacheKey, CacheSlot>> {
    static CACHE: OnceLock<std::sync::Mutex<HashMap<CacheKey, CacheSlot>>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// Runs `check` once per key. Only a working sandbox is remembered, so a long-lived server
/// picks up a launcher that is fixed later, and a failing one leaves no entry behind.
/// Concurrent callers for the same key wait for one check; other keys are not blocked.
async fn cached(key: CacheKey, check: impl Future<Output = Confinement>) -> Confinement {
    let slot = cache_lock().entry(key.clone()).or_default().clone();
    let mut known = slot.lock().await;
    if let Some(confinement) = known.as_ref() {
        return confinement.clone();
    }
    let confinement = check.await;
    if confinement.active {
        *known = Some(confinement.clone());
    } else {
        let mut cache = cache_lock();
        if cache
            .get(&key)
            .is_some_and(|current| Arc::ptr_eq(current, &slot))
        {
            cache.remove(&key);
        }
    }
    confinement
}

fn cache_lock() -> std::sync::MutexGuard<'static, HashMap<CacheKey, CacheSlot>> {
    cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The probe has to exit 0, then the status command (if any) has to report active.
/// Returns the engine the status command named.
async fn check(
    config: &SandboxConfig,
    probe: tokio::process::Command,
    cwd: &Path,
    readonly: &[PathBuf],
    env: &[(OsString, OsString)],
) -> Result<Option<String>, String> {
    let output = run_quiet(probe, &config.command[0]).await?;
    if output.code != Some(0) {
        return Err(format!(
            "probe {}{}",
            exit_description(output.code),
            first_line(&output.stderr).map_or(String::new(), |line| format!(": {line}"))
        ));
    }
    match &config.status_command {
        None => Ok(None),
        Some(status_command) => status(status_command, cwd, readonly, env).await,
    }
}

async fn status(
    status_command: &[String],
    cwd: &Path,
    readonly: &[PathBuf],
    env: &[(OsString, OsString)],
) -> Result<Option<String>, String> {
    let argv = expand(status_command, cwd, readonly);
    let mut command = tokio::process::Command::new(&argv[0]);
    command
        .args(&argv[1..])
        .current_dir(cwd)
        .envs(env.iter().cloned());
    let output = run_quiet(command, &status_command[0]).await?;
    if output.code != Some(0) {
        return Err(format!("status command {}", exit_description(output.code)));
    }
    // Past the cap only a prefix was kept, and a prefix can still parse.
    if output.stdout.len() as u64 >= PROBE_OUTPUT_LIMIT {
        return Err(format!(
            "status command printed more than {PROBE_OUTPUT_LIMIT} bytes"
        ));
    }
    let json = serde_json::from_slice::<Value>(&output.stdout)
        .map_err(|error| format!("status command did not print JSON: {error}"))?;
    parse_status(&json)
}

/// A configured status command has to say `"active": true` (a JSON boolean). Anything else,
/// including a missing field or the string `"true"`, refuses.
fn parse_status(json: &Value) -> Result<Option<String>, String> {
    let object = json.get("confinement").unwrap_or(json);
    if object.get("active") != Some(&Value::Bool(true)) {
        return Err(format!(
            "status command did not report \"active\": true (got {})",
            object.get("active").unwrap_or(&Value::Null)
        ));
    }
    Ok(object
        .get("engine")
        .and_then(Value::as_str)
        .map(str::to_string))
}

fn program_name(program: &str) -> Option<String> {
    Path::new(program)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
}

fn exit_description(code: Option<i32>) -> String {
    code.map_or("was killed by a signal".to_string(), |code| {
        format!("exited with code {code}")
    })
}

struct QuietOutput {
    code: Option<i32>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

/// Runs a probe or status command as its own process tree, so a timeout (or a dropped
/// future) also stops whatever the launcher started.
async fn run_quiet(
    mut command: tokio::process::Command,
    program: &str,
) -> Result<QuietOutput, String> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut process = ShellProcess::spawn(&mut command)
        .map_err(|error| format!("{program} could not start: {error}"))?;
    let stdout = process.child.stdout.take();
    let stderr = process.child.stderr.take();
    // Output first, then the exit: until the leader is reaped its process group stays
    // reserved, so a timeout still stops a descendant that kept the pipes open.
    let finished = tokio::time::timeout(PROBE_TIMEOUT, async {
        let (stdout, stderr) = tokio::join!(read_capped(stdout), read_capped(stderr));
        process.wait().await.map(|status| QuietOutput {
            code: status.code(),
            stdout,
            stderr,
        })
    })
    .await;
    match finished {
        Ok(Ok(output)) => Ok(output),
        Ok(Err(error)) => Err(format!("{program} failed: {error}")),
        Err(_) => {
            let _ = process.kill().await;
            Err(format!("{program} did not answer in {PROBE_TIMEOUT:?}"))
        }
    }
}

/// Keeps the first `PROBE_OUTPUT_LIMIT` bytes and drains the rest, so a chatty launcher
/// neither blocks on a full pipe nor grows goose's memory.
async fn read_capped(stream: Option<impl AsyncRead + Unpin>) -> Vec<u8> {
    let mut bytes = Vec::new();
    if let Some(mut stream) = stream {
        let _ = (&mut stream)
            .take(PROBE_OUTPUT_LIMIT)
            .read_to_end(&mut bytes)
            .await;
        let _ = tokio::io::copy(&mut stream, &mut tokio::io::sink()).await;
    }
    bytes
}

fn first_line(bytes: &[u8]) -> Option<String> {
    String::from_utf8_lossy(bytes)
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    #[test]
    fn summary_says_what_is_confined_or_why_not() {
        let cases = [
            (
                Confinement::active(Some("tartaros".into()), vec!["shell"]),
                "shell (tartaros)",
            ),
            (Confinement::active(None, vec!["shell"]), "shell"),
            (
                Confinement::refused("probe exited with code 1"),
                "refused: probe exited with code 1",
            ),
            (
                Confinement::off_unverified(&[PathBuf::from("/c/config.yaml")]),
                "off (could not read /c/config.yaml; a GOOSE_SANDBOX_COMMAND set there is not applied)",
            ),
            (Confinement::off(), "off"),
        ];
        for (confinement, expected) in cases {
            assert_eq!(confinement.summary(), expected, "{confinement:?}");
        }
    }

    use super::*;
    use serde_json::json;

    #[test]
    fn argv_names_a_program() {
        assert!(validate_argv("K", vec!["box".into(), "--".into()]).is_ok());
        assert!(validate_argv("K", vec![]).is_err());
        assert!(validate_argv("K", vec![" ".into()]).is_err());
    }

    #[test]
    fn program_never_resolves_against_the_workspace() {
        assert!(check_program_path("K", "my-sandbox").is_ok());
        #[cfg(not(windows))]
        assert!(check_program_path("K", "/usr/bin/sandbox-exec").is_ok());
        #[cfg(windows)]
        assert!(check_program_path("K", r"C:\tools\sandbox.exe").is_ok());
        assert!(check_program_path("K", "./sandbox").is_err());
        assert!(check_program_path("K", "bin/sandbox").is_err());
        assert!(check_program_path("K", "{cwd}/sandbox").is_err());
        assert!(check_program_path("K", "{readonly:--x}").is_err());
    }

    #[test]
    fn cwd_placeholder_expands_inside_arguments() {
        let argv = vec!["box".into(), "--write={cwd}".into(), "{cwd}".into()];
        assert_eq!(
            expand(&argv, Path::new("/w"), &[]),
            vec![
                OsString::from("box"),
                OsString::from("--write=/w"),
                OsString::from("/w")
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn cwd_placeholder_keeps_non_utf8_directories() {
        use std::os::unix::ffi::OsStrExt;
        let cwd = Path::new(std::ffi::OsStr::from_bytes(b"/w\xff"));
        assert_eq!(
            expand(&["--write={cwd}".into()], cwd, &[]),
            vec![OsString::from(std::ffi::OsStr::from_bytes(
                b"--write=/w\xff"
            ))]
        );
    }

    #[test]
    fn readonly_placeholder_becomes_the_launchers_own_flags() {
        let readonly = [PathBuf::from("/a"), PathBuf::from("/b")];
        let cwd = Path::new("/w");
        let os = |arg: &str| OsString::from(arg);
        assert_eq!(
            expand(
                &["box".into(), "{readonly:--deny-write}".into()],
                cwd,
                &readonly
            ),
            [
                os("box"),
                os("--deny-write"),
                os("/a"),
                os("--deny-write"),
                os("/b")
            ]
        );
        assert_eq!(
            expand(&["{readonly}".into()], cwd, &readonly),
            [os("/a"), os("/b")]
        );
        assert_eq!(
            expand(&["{readonly:}".into()], cwd, &readonly),
            [os("{readonly:}")]
        );
    }

    #[test]
    fn status_must_report_active_true() {
        assert_eq!(
            parse_status(&json!({"confinement": {"active": true, "engine": "landlock"}})),
            Ok(Some("landlock".into()))
        );
        assert_eq!(parse_status(&json!({"active": true})), Ok(None));
        assert!(parse_status(&json!({"active": false})).is_err());
        assert!(parse_status(&json!({"active": "false"})).is_err());
        assert!(parse_status(&json!({"active": "true"})).is_err());
        assert!(parse_status(&json!({})).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn unlistable_path_refuses_instead_of_sending_an_empty_list() {
        let cwd = Path::new("/w");
        assert!(launcher_env(cwd, &[PathBuf::from("/a")]).is_ok());
        assert!(launcher_env(cwd, &[PathBuf::from("/a:b")]).is_err());
    }

    #[tokio::test]
    async fn only_a_working_sandbox_is_remembered() {
        let runs = std::sync::atomic::AtomicUsize::new(0);
        let check = |active: bool| {
            let runs = &runs;
            async move {
                runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if active {
                    Confinement::active(None, vec!["shell"])
                } else {
                    Confinement::refused("probe exited with code 1")
                }
            }
        };
        let key = |dir: &str| {
            (
                None,
                vec![OsString::from("box")],
                vec![],
                PathBuf::from(dir),
            )
        };
        let count = || runs.load(std::sync::atomic::Ordering::SeqCst);

        assert!(!cached(key("/cache-refused"), check(false)).await.active);
        assert!(cached(key("/cache-refused"), check(true)).await.active);
        assert_eq!(count(), 2, "a refusal was remembered");

        assert!(cached(key("/cache-active"), check(true)).await.active);
        assert!(cached(key("/cache-active"), check(false)).await.active);
        assert_eq!(count(), 3, "a working sandbox was probed again");
    }

    #[test]
    fn refused_only_when_a_sandbox_was_asked_for() {
        assert!(!Confinement::off().is_refused());
        assert!(Confinement::refused("x").is_refused());
        assert!(!Confinement::active(None, vec!["shell"]).is_refused());
        assert_eq!(
            serde_json::to_value(Confinement::off()).unwrap()["mode"],
            json!("off")
        );
    }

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
