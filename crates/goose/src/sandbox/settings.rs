//! Reading `GOOSE_SANDBOX_COMMAND` and `GOOSE_SANDBOX_STATUS_COMMAND` from goose's config.

use std::path::Path;

use super::{
    CWD_PLACEHOLDER, READONLY_FLAG_PLACEHOLDER, SANDBOX_COMMAND_KEY, SANDBOX_STATUS_COMMAND_KEY,
};
use crate::config::search_path::SearchPaths;
use crate::config::{Config, ConfigError};

#[derive(Debug)]
pub(super) struct SandboxConfig {
    pub(super) command: Vec<String>,
    pub(super) status_command: Option<Vec<String>>,
}

/// `Ok(None)` when unset. Anything set but unusable is an error, so the caller refuses.
pub(super) fn configured() -> Result<Option<SandboxConfig>, String> {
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
