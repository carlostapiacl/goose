//! External sandbox for the developer shell tool (`GOOSE_SANDBOX_COMMAND`).
//!
//! goose does not ship a sandbox engine here. It runs every shell command through a
//! launcher the user names, and owns the contract around it:
//!
//! - `GOOSE_SANDBOX_COMMAND` is an argv list (YAML list in config.yaml, JSON array in the
//!   environment). goose runs `<argv...> <shell> <shell flags> <command line>`. `{cwd}` in
//!   any element is replaced with the command's working directory.
//! - The launcher gets `GOOSE_SANDBOX_CWD` and `GOOSE_SANDBOX_READONLY` (an OS path list) in
//!   its environment. The read-only list is every place goose later loads code or config
//!   from, outside any sandbox. A launcher that cannot keep them read-only should refuse.
//! - Before the first command, goose runs a probe: `<argv...> <shell> -c "exit 0"` (the
//!   shell's own flags on Windows). If it
//!   does not exit 0, no shell command runs. goose never falls back to running unconfined.
//! - `GOOSE_SANDBOX_STATUS_COMMAND` (optional argv, same expansion) prints a JSON object
//!   with `active` and `engine`, at the top level or under `confinement`. `active: false`
//!   refuses like a failed probe.
//!
//! A value that is set but malformed (a plain string, an empty list) also refuses.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use serde::Serialize;
use serde_json::Value;
use tokio::sync::Mutex;

use crate::config::paths::Paths;
use crate::config::{Config, ConfigError};

pub const SANDBOX_COMMAND_KEY: &str = "GOOSE_SANDBOX_COMMAND";
pub const SANDBOX_STATUS_COMMAND_KEY: &str = "GOOSE_SANDBOX_STATUS_COMMAND";
pub const SANDBOX_CWD_ENV: &str = "GOOSE_SANDBOX_CWD";
pub const SANDBOX_READONLY_ENV: &str = "GOOSE_SANDBOX_READONLY";
const CWD_PLACEHOLDER: &str = "{cwd}";
const PROBE_TIMEOUT: Duration = Duration::from_secs(20);

/// Paths relative to the workspace that goose or git run from later, outside the sandbox.
const WORKSPACE_READONLY: [&str; 6] = [
    ".agents",
    ".goose",
    ".config/goose",
    ".gooseignore",
    ".git/hooks",
    ".git/config",
];

/// Same shape for every caller (CLI, ACP, per command), as proposed in #12805.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Confinement {
    pub mode: &'static str,
    pub active: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub engine: Option<String>,
    pub covers: Vec<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl Confinement {
    fn off() -> Self {
        Self {
            mode: "off",
            active: false,
            engine: None,
            covers: Vec::new(),
            reason: None,
        }
    }

    fn refused(reason: String) -> Self {
        Self {
            mode: "external",
            active: false,
            engine: None,
            covers: Vec::new(),
            reason: Some(reason),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct SandboxConfig {
    pub command: Vec<String>,
    pub status_command: Option<Vec<String>>,
}

/// `Ok(None)` when unset. Anything set but unusable is an error, so the caller refuses.
pub(crate) fn configured() -> Result<Option<SandboxConfig>, String> {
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

fn read_argv(config: &Config, key: &str) -> Result<Option<Vec<String>>, String> {
    match config.get_param::<Value>(key) {
        Err(ConfigError::NotFound(_)) => Ok(None),
        Err(error) => Err(format!("{key} could not be read: {error}")),
        Ok(value) => parse_argv(key, value).map(Some),
    }
}

pub(crate) fn parse_argv(key: &str, value: Value) -> Result<Vec<String>, String> {
    let argv: Vec<String> = match value {
        Value::Array(items) => items
            .into_iter()
            .map(|item| match item {
                Value::String(s) => Ok(s),
                other => Err(format!("{key} must list strings, found {other}")),
            })
            .collect::<Result<_, _>>()?,
        other => {
            return Err(format!(
                "{key} must be a list such as [\"my-sandbox\", \"--\"], found {other}"
            ))
        }
    };
    if argv.first().is_none_or(|program| program.trim().is_empty()) {
        return Err(format!("{key} is set but names no program"));
    }
    Ok(argv)
}

pub(crate) fn expand(argv: &[String], cwd: &Path) -> Vec<OsString> {
    let cwd = cwd.to_string_lossy();
    argv.iter()
        .map(|arg| OsString::from(arg.replace(CWD_PLACEHOLDER, &cwd)))
        .collect()
}

/// Every place goose later reads code or config from, outside any sandbox. Each new loader
/// should add its path here.
pub fn readonly_paths(cwd: &Path) -> Vec<PathBuf> {
    let mut paths = vec![
        Paths::config_dir(),
        Paths::plugins_dir(),
        Paths::agents_dir(),
    ];
    paths.extend(WORKSPACE_READONLY.iter().map(|rel| cwd.join(rel)));
    paths
}

pub(crate) fn launcher_env(cwd: &Path) -> Vec<(OsString, OsString)> {
    let readonly = std::env::join_paths(readonly_paths(cwd)).unwrap_or_default();
    vec![
        (SANDBOX_CWD_ENV.into(), cwd.as_os_str().to_owned()),
        (SANDBOX_READONLY_ENV.into(), readonly),
    ]
}

/// What the next shell command runs under.
#[derive(Debug, Clone)]
pub(crate) enum Plan {
    Unconfined,
    Refuse(Confinement),
    Confined(Launcher),
}

#[derive(Debug, Clone)]
pub(crate) struct Launcher {
    pub argv: Vec<OsString>,
    pub env: Vec<(OsString, OsString)>,
}

type CacheKey = (SandboxConfig, Vec<OsString>, PathBuf);

fn cache() -> &'static Mutex<HashMap<CacheKey, Confinement>> {
    static CACHE: OnceLock<Mutex<HashMap<CacheKey, Confinement>>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// The confinement shell commands get in `cwd`. `probe` is the shell invocation that must
/// succeed under the launcher, such as `["bash", "-c", "exit 0"]`. Probes once per launcher,
/// shell and directory.
pub async fn status(probe: &[OsString], cwd: &Path) -> Confinement {
    match configured() {
        Ok(None) => Confinement::off(),
        Err(reason) => Confinement::refused(reason),
        Ok(Some(config)) => cached_probe(config, probe, cwd).await,
    }
}

pub(crate) async fn plan(probe: &[OsString], cwd: &Path) -> Plan {
    let config = match configured() {
        Ok(None) => return Plan::Unconfined,
        Err(reason) => return Plan::Refuse(Confinement::refused(reason)),
        Ok(Some(config)) => config,
    };
    let argv = expand(&config.command, cwd);
    let confinement = cached_probe(config, probe, cwd).await;
    if !confinement.active {
        return Plan::Refuse(confinement);
    }
    Plan::Confined(Launcher {
        argv,
        env: launcher_env(cwd),
    })
}

async fn cached_probe(
    config: SandboxConfig,
    probe_invocation: &[OsString],
    cwd: &Path,
) -> Confinement {
    let key = (config, probe_invocation.to_vec(), cwd.to_path_buf());
    let mut cache = cache().lock().await;
    if let Some(known) = cache.get(&key) {
        return known.clone();
    }
    let result = probe(&key.0, probe_invocation, cwd).await;
    cache.insert(key, result.clone());
    result
}

async fn probe(config: &SandboxConfig, probe_invocation: &[OsString], cwd: &Path) -> Confinement {
    let mut argv = expand(&config.command, cwd);
    argv.extend(probe_invocation.iter().cloned());
    if let Err(reason) = run_quiet(&argv, cwd).await.and_then(|(code, _, stderr)| {
        if code == Some(0) {
            Ok(())
        } else {
            Err(format!(
                "probe exited with {}{}",
                code.map_or("a signal".to_string(), |c| format!("code {c}")),
                first_line(&stderr).map_or(String::new(), |l| format!(": {l}"))
            ))
        }
    }) {
        return Confinement::refused(reason);
    }

    let engine_from_argv = Path::new(&config.command[0])
        .file_name()
        .map(|name| name.to_string_lossy().into_owned());
    let Some(status_command) = &config.status_command else {
        return active(engine_from_argv);
    };
    let reported =
        run_quiet(&expand(status_command, cwd), cwd)
            .await
            .and_then(|(code, stdout, _)| {
                if code != Some(0) {
                    return Err(format!("status command exited with {code:?}"));
                }
                serde_json::from_slice::<Value>(&stdout)
                    .map_err(|error| format!("status command did not print JSON: {error}"))
            });
    match reported.map(|json| parse_status(&json)) {
        Ok((false, _)) => Confinement::refused("status command reports active: false".into()),
        Ok((true, engine)) => active(engine.or(engine_from_argv)),
        Err(reason) => Confinement::refused(reason),
    }
}

fn active(engine: Option<String>) -> Confinement {
    Confinement {
        mode: "external",
        active: true,
        engine,
        covers: vec!["shell"],
        reason: None,
    }
}

/// `active` is required to be true when present; a status without it counts as active
/// because the probe already ran confined.
pub(crate) fn parse_status(json: &Value) -> (bool, Option<String>) {
    let object = json.get("confinement").unwrap_or(json);
    let active = object
        .get("active")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let engine = object
        .get("engine")
        .and_then(Value::as_str)
        .map(str::to_string);
    (active, engine)
}

async fn run_quiet(
    argv: &[OsString],
    cwd: &Path,
) -> Result<(Option<i32>, Vec<u8>, Vec<u8>), String> {
    let mut command = tokio::process::Command::new(&argv[0]);
    command
        .args(&argv[1..])
        .current_dir(cwd)
        .envs(launcher_env(cwd))
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let output = tokio::time::timeout(PROBE_TIMEOUT, command.output())
        .await
        .map_err(|_| {
            format!(
                "{} did not answer in {PROBE_TIMEOUT:?}",
                argv[0].to_string_lossy()
            )
        })?
        .map_err(|error| format!("{} could not start: {error}", argv[0].to_string_lossy()))?;
    Ok((output.status.code(), output.stdout, output.stderr))
}

fn first_line(bytes: &[u8]) -> Option<String> {
    String::from_utf8_lossy(bytes)
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_string)
}

pub fn refusal_message(confinement: &Confinement) -> String {
    format!(
        "Not run: {SANDBOX_COMMAND_KEY} is set but the sandbox is not available ({}). \
         goose does not run shell commands outside it. Fix the sandbox or unset {SANDBOX_COMMAND_KEY}.",
        confinement.reason.as_deref().unwrap_or("unknown reason")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn argv_must_be_a_non_empty_list_of_strings() {
        assert_eq!(
            parse_argv("K", json!(["box", "--"])).unwrap(),
            vec!["box".to_string(), "--".to_string()]
        );
        assert!(parse_argv("K", json!("box --")).is_err());
        assert!(parse_argv("K", json!([])).is_err());
        assert!(parse_argv("K", json!([""])).is_err());
        assert!(parse_argv("K", json!(["box", 3])).is_err());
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
    fn status_reads_top_level_or_confinement_object() {
        assert_eq!(
            parse_status(&json!({"confinement": {"active": true, "engine": "landlock"}})),
            (true, Some("landlock".into()))
        );
        assert_eq!(parse_status(&json!({"active": false})), (false, None));
        assert_eq!(parse_status(&json!({})), (true, None));
    }

    #[test]
    fn readonly_paths_cover_workspace_loaders() {
        let paths = readonly_paths(Path::new("/w"));
        for rel in [
            ".agents",
            ".goose",
            ".config/goose",
            ".git/hooks",
            ".git/config",
        ] {
            assert!(paths.contains(&Path::new("/w").join(rel)), "{rel}");
        }
        assert!(paths.contains(&Paths::config_dir()));
    }
}
