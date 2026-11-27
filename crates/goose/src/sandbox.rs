//! External sandbox launcher (`GOOSE_SANDBOX_COMMAND`).
//!
//! goose ships no sandbox engine. It runs confined processes through a launcher the user
//! names and owns the contract around it:
//!
//! - `GOOSE_SANDBOX_COMMAND` is an argv list (YAML list in config.yaml, JSON array in the
//!   environment). goose runs `<argv...> <program> <args...>`, and `{cwd}` in any element
//!   becomes the working directory.
//! - The launcher gets `GOOSE_SANDBOX_CWD` and `GOOSE_SANDBOX_READONLY` (an OS path list) in
//!   its environment. The read-only list is every place goose later loads code or config
//!   from outside any sandbox. A launcher that cannot keep them read-only should refuse.
//! - Before the first confined process in a directory, goose runs a probe under the
//!   launcher. If it does not exit 0, nothing runs: goose never falls back to unconfined.
//! - `GOOSE_SANDBOX_STATUS_COMMAND` (optional argv, same expansion) prints a JSON object
//!   with `active` and `engine`, at the top level or under `confinement`. `active: false`
//!   refuses like a failed probe.
//!
//! A value that is set but unusable (a plain string, an empty list, an unreadable config
//! file) also refuses. Both programs resolve to an absolute path through goose's search
//! paths, never relative to the workspace, so a repository cannot choose the launcher.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use serde::Serialize;
use serde_json::Value;
use tokio::sync::Mutex;

use crate::config::paths::Paths;
use crate::config::search_path::SearchPaths;
use crate::config::{Config, ConfigError};

pub const SANDBOX_COMMAND_KEY: &str = "GOOSE_SANDBOX_COMMAND";
pub const SANDBOX_STATUS_COMMAND_KEY: &str = "GOOSE_SANDBOX_STATUS_COMMAND";
pub const SANDBOX_CWD_ENV: &str = "GOOSE_SANDBOX_CWD";
pub const SANDBOX_READONLY_ENV: &str = "GOOSE_SANDBOX_READONLY";
const CWD_PLACEHOLDER: &str = "{cwd}";
const PROBE_TIMEOUT: Duration = Duration::from_secs(20);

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

    pub fn refusal_message(&self) -> String {
        format!(
            "Not run: {SANDBOX_COMMAND_KEY} is set but the sandbox is not available ({}). \
             goose does not run commands outside it. Fix the sandbox or unset {SANDBOX_COMMAND_KEY}.",
            self.reason.as_deref().unwrap_or("unknown reason")
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct SandboxConfig {
    command: Vec<String>,
    status_command: Option<Vec<String>>,
}

/// `Ok(None)` when unset. Anything set but unusable is an error, so the caller refuses.
fn configured() -> Result<Option<SandboxConfig>, String> {
    let config = Config::global();
    let Some(command) = read_argv(config, SANDBOX_COMMAND_KEY)? else {
        return Ok(None);
    };
    let status_command = read_argv(config, SANDBOX_STATUS_COMMAND_KEY)?;
    Ok(Some(SandboxConfig {
        command,
        status_command,
    }))
}

/// Whether a sandbox was asked for, valid or not, without probing it.
pub fn requested() -> bool {
    !matches!(configured(), Ok(None))
}

/// Strict read: an unreadable config file must refuse, not look unset.
fn read_argv(config: &Config, key: &str) -> Result<Option<Vec<String>>, String> {
    match config.get_param_strict::<Vec<String>>(key) {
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
    if program.contains(CWD_PLACEHOLDER) {
        return Err(format!(
            "{key} cannot take its program from {CWD_PLACEHOLDER}"
        ));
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

fn expand(argv: &[String], cwd: &Path) -> Vec<OsString> {
    let cwd = cwd.to_string_lossy();
    argv.iter()
        .map(|arg| OsString::from(arg.replace(CWD_PLACEHOLDER, &cwd)))
        .collect()
}

/// Every place goose later reads code or config from, outside any sandbox: the config
/// files `Config` actually loads (including `GOOSE_ADDITIONAL_CONFIG_FILES`), the user-level
/// loaders, and the workspace loaders. A new loader adds its path here.
pub fn readonly_paths(cwd: &Path) -> Vec<PathBuf> {
    let mut paths = vec![
        Paths::config_dir(),
        Paths::plugins_dir(),
        Paths::agents_dir(),
    ];
    paths.extend(Config::global().config_paths().iter().cloned());
    paths.extend(WORKSPACE_READONLY.iter().map(|rel| cwd.join(rel)));
    paths.dedup();
    paths
}

/// Fails when a path cannot be written as an OS path list (a `:` in a Unix path): an
/// empty or partial list would silently leave those paths writable.
fn launcher_env(cwd: &Path) -> Result<Vec<(OsString, OsString)>, String> {
    let readonly = std::env::join_paths(readonly_paths(cwd))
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
            Plan::Unconfined => Confinement::off(),
            Plan::Refuse(confinement) | Plan::Confined(_, confinement) => confinement.clone(),
        }
    }
}

/// `probe` is the invocation that must succeed under the launcher, such as
/// `["bash", "-c", "exit 0"]`; `covers` names the execution paths it confines.
pub async fn plan(probe: &[OsString], cwd: &Path, covers: &[&'static str]) -> Plan {
    let config = match configured() {
        Ok(None) => return Plan::Unconfined,
        Err(reason) => return Plan::Refuse(Confinement::refused(reason)),
        Ok(Some(config)) => config,
    };
    let env = match launcher_env(cwd) {
        Ok(env) => env,
        Err(reason) => return Plan::Refuse(Confinement::refused(reason)),
    };
    let argv = expand(&config.command, cwd);
    let confinement = cached_probe(config, probe, cwd, covers, &env).await;
    if !confinement.active {
        return Plan::Refuse(confinement);
    }
    Plan::Confined(Launcher { argv, env }, confinement)
}

type CacheKey = (SandboxConfig, Vec<OsString>, PathBuf);
type CacheSlot = Arc<Mutex<Option<Confinement>>>;

fn cache() -> &'static std::sync::Mutex<HashMap<CacheKey, CacheSlot>> {
    static CACHE: OnceLock<std::sync::Mutex<HashMap<CacheKey, CacheSlot>>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// Probes once per launcher, invocation and directory. Only a working sandbox is cached,
/// so a long-lived server picks up a launcher that is fixed later. Concurrent callers for
/// the same key wait for one probe; other keys are not blocked.
async fn cached_probe(
    config: SandboxConfig,
    probe_invocation: &[OsString],
    cwd: &Path,
    covers: &[&'static str],
    env: &[(OsString, OsString)],
) -> Confinement {
    let key = (config, probe_invocation.to_vec(), cwd.to_path_buf());
    let slot = cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .entry(key.clone())
        .or_default()
        .clone();
    let mut known = slot.lock().await;
    if let Some(confinement) = known.as_ref() {
        return confinement.clone();
    }
    let result = probe(&key.0, probe_invocation, cwd, covers, env).await;
    if result.active {
        *known = Some(result.clone());
    }
    result
}

async fn probe(
    config: &SandboxConfig,
    probe_invocation: &[OsString],
    cwd: &Path,
    covers: &[&'static str],
    env: &[(OsString, OsString)],
) -> Confinement {
    let mut argv = expand(&config.command, cwd);
    argv.extend(probe_invocation.iter().cloned());
    let (code, _, stderr) = match run_quiet(&argv, cwd, env).await {
        Ok(output) => output,
        Err(reason) => return Confinement::refused(reason),
    };
    if code != Some(0) {
        return Confinement::refused(format!(
            "probe exited with {}{}",
            code.map_or("a signal".to_string(), |c| format!("code {c}")),
            first_line(&stderr).map_or(String::new(), |line| format!(": {line}"))
        ));
    }

    let engine_from_argv = Path::new(&config.command[0])
        .file_name()
        .map(|name| name.to_string_lossy().into_owned());
    let Some(status_command) = &config.status_command else {
        return Confinement::active(engine_from_argv, covers.to_vec());
    };
    let (code, stdout, _) = match run_quiet(&expand(status_command, cwd), cwd, env).await {
        Ok(output) => output,
        Err(reason) => return Confinement::refused(reason),
    };
    if code != Some(0) {
        return Confinement::refused(format!("status command exited with {code:?}"));
    }
    match serde_json::from_slice::<Value>(&stdout) {
        Err(error) => Confinement::refused(format!("status command did not print JSON: {error}")),
        Ok(json) => match parse_status(&json) {
            Ok(engine) => Confinement::active(engine.or(engine_from_argv), covers.to_vec()),
            Err(reason) => Confinement::refused(reason),
        },
    }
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

async fn run_quiet(
    argv: &[OsString],
    cwd: &Path,
    env: &[(OsString, OsString)],
) -> Result<(Option<i32>, Vec<u8>, Vec<u8>), String> {
    let program = argv[0].to_string_lossy();
    let mut command = tokio::process::Command::new(&argv[0]);
    command
        .args(&argv[1..])
        .current_dir(cwd)
        .envs(env.iter().cloned())
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let output = tokio::time::timeout(PROBE_TIMEOUT, command.output())
        .await
        .map_err(|_| format!("{program} did not answer in {PROBE_TIMEOUT:?}"))?
        .map_err(|error| format!("{program} could not start: {error}"))?;
    Ok((output.status.code(), output.stdout, output.stderr))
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
        assert!(check_program_path("K", "tartaros").is_ok());
        assert!(check_program_path("K", "/usr/bin/sandbox-exec").is_ok());
        assert!(check_program_path("K", "./sandbox").is_err());
        assert!(check_program_path("K", "bin/sandbox").is_err());
        assert!(check_program_path("K", "{cwd}/sandbox").is_err());
    }

    #[test]
    fn cwd_placeholder_expands_inside_arguments() {
        let argv = vec!["box".into(), "--write={cwd}".into(), "{cwd}".into()];
        assert_eq!(
            expand(&argv, Path::new("/w")),
            vec![
                OsString::from("box"),
                OsString::from("--write=/w"),
                OsString::from("/w")
            ]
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
        assert!(launcher_env(Path::new("/w:with-colon")).is_err());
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
    fn readonly_paths_cover_workspace_loaders() {
        let paths = readonly_paths(Path::new("/w"));
        for rel in WORKSPACE_READONLY {
            assert!(paths.contains(&Path::new("/w").join(rel)), "{rel}");
        }
        assert!(paths.contains(&Paths::config_dir()));
        assert!(paths.contains(&Paths::plugins_dir()));
        for config_file in Config::global().config_paths() {
            assert!(paths.contains(config_file), "{}", config_file.display());
        }
    }
}
