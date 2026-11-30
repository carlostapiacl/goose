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

mod confinement;
mod launcher;
mod paths;
mod probe;
mod settings;

use std::future::Future;
use std::path::Path;

pub use confinement::{Confinement, SandboxMode};
pub use launcher::Launcher;
pub use paths::{file_write_refusal, note_loader_root, readonly_paths};
pub use settings::requested;

use launcher::{expand, launcher_env};
use paths::protected_paths;
use probe::{cache_key, cached, check, program_name};
use settings::configured;

pub const SANDBOX_COMMAND_KEY: &str = "GOOSE_SANDBOX_COMMAND";
pub const SANDBOX_STATUS_COMMAND_KEY: &str = "GOOSE_SANDBOX_STATUS_COMMAND";
pub const SANDBOX_CWD_ENV: &str = "GOOSE_SANDBOX_CWD";
pub const SANDBOX_READONLY_ENV: &str = "GOOSE_SANDBOX_READONLY";
const CWD_PLACEHOLDER: &str = "{cwd}";
const READONLY_PLACEHOLDER: &str = "{readonly}";
const READONLY_FLAG_PLACEHOLDER: (&str, &str) = ("{readonly:", "}");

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
