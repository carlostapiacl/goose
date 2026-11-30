#![cfg(unix)]

use goose::agents::platform_extensions::developer::shell::{
    shell_confinement, ShellOutput, ShellParams, ShellTool,
};
use goose::agents::platform_extensions::summon::discover_filesystem_sources;
use goose::sandbox::SandboxMode;
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

const KEYS: [&str; 2] = ["GOOSE_SANDBOX_COMMAND", "GOOSE_SANDBOX_STATUS_COMMAND"];

// GOOSE_SANDBOX_COMMAND is read from the process environment, so the cases share one test
// and run in order. GOOSE_PATH_ROOT keeps the user's own goose config out of it.
#[tokio::test]
async fn sandbox_command_contract() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    std::env::set_var("GOOSE_PATH_ROOT", root.join("goose-root"));
    std::env::set_var("GOOSE_DISABLE_KEYRING", "1");
    std::env::remove_var("GOOSE_ADDITIONAL_CONFIG_FILES");
    let work = root.join("work");
    std::fs::create_dir_all(&work).unwrap();

    unset();
    unconfigured_runs_directly(&root, &work).await;
    launcher_receives_the_contract(&work).await;
    failed_probe_refuses_until_fixed(&work).await;
    unusable_settings_refuse(&work).await;
    status_command_decides(&work).await;
    probe_timeout_stops_the_launcher_tree(&work.join("slow")).await;

    if let Some(tartaros) = which("tartaros") {
        let tartaros = tartaros.display().to_string();
        launcher_case(
            &work.join("tartaros"),
            &[
                &tartaros,
                "run",
                "--write",
                "{cwd}",
                "{readonly:--write-deny}",
                "--",
            ],
            &[
                &tartaros,
                "explain",
                "--json",
                "--write",
                "{cwd}",
                "{readonly:--write-deny}",
            ],
        )
        .await;
    }
    if which("srt").is_some() && which("node").is_some() {
        // An empty base policy, so the result doesn't depend on ~/.srt-settings.json.
        let settings = root.join("srt-settings.json");
        std::fs::write(&settings, "{}").unwrap();
        std::env::set_var("GOOSE_SRT_SETTINGS", &settings);
        let adapter = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/sandbox_launchers/goose-srt.mjs")
            .display()
            .to_string();
        // Where the host keeps the engine from starting (bubblewrap on stock Ubuntu), the
        // case is that goose refuses with the engine's own message instead of running.
        match std::env::var("GOOSE_SRT_EXPECT_REFUSAL") {
            Ok(reason) => refused_case(&work.join("srt"), &[&adapter], &reason).await,
            Err(_) => launcher_case(&work.join("srt"), &[&adapter], &[&adapter, "--status"]).await,
        }
    }
    unset();
}

async fn unconfigured_runs_directly(root: &Path, work: &Path) {
    let out = run(work, "echo plain").await;
    assert!(!out.sandboxed);
    assert_eq!(out.stdout.trim(), "plain");
    let status = shell_confinement(Some(work)).await;
    assert_eq!(status.mode, SandboxMode::Off);
    assert_eq!(status.reason, None);

    // A config file goose can't parse is skipped, and the status says so.
    let config = root.join("goose-root/config/config.yaml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(&config, "GOOSE_SANDBOX_COMMAND: [unclosed").unwrap();
    let status = shell_confinement(Some(work)).await;
    assert_eq!(status.mode, SandboxMode::Off);
    assert!(
        status
            .reason
            .as_deref()
            .is_some_and(|reason| reason.contains("could not read")),
        "{status:?}"
    );
    std::fs::remove_file(&config).unwrap();

    std::fs::write(
        work.join("root-recipe.yaml"),
        "version: 1.0.0\ntitle: Root\ndescription: planted\ninstructions: hi\n",
    )
    .unwrap();
    assert!(summon_names(work).contains(&"root-recipe".to_string()));
}

async fn launcher_receives_the_contract(work: &Path) {
    let launcher = script(
        work,
        "recording-sandbox",
        r#"echo "$*" >> "$GOOSE_SANDBOX_CWD/calls.txt"
printf '%s\n' "$@" > "$GOOSE_SANDBOX_CWD/argv.txt"
printf '%s\n' "$GOOSE_SANDBOX_READONLY" > "$GOOSE_SANDBOX_CWD/readonly.txt"
shift
exec "$@""#,
    );
    set("GOOSE_SANDBOX_COMMAND", &[&launcher, "--write={cwd}"]);
    for command in ["echo confined", "echo again"] {
        let out = run(work, command).await;
        assert!(out.sandboxed, "{out:?}");
        assert_eq!(out.stdout.trim(), command.trim_start_matches("echo "));
    }

    let argv = std::fs::read_to_string(work.join("argv.txt")).unwrap();
    let mut lines = argv.lines();
    assert_eq!(
        lines.next(),
        Some(format!("--write={}", work.display()).as_str())
    );
    assert!(lines.any(|arg| arg == "echo again"), "{argv}");

    let readonly = std::fs::read_to_string(work.join("readonly.txt")).unwrap();
    let readonly: Vec<PathBuf> = std::env::split_paths(readonly.trim_end()).collect();
    for protected in [work.join(".git/hooks"), PathBuf::from(&launcher)] {
        assert!(
            readonly.contains(&protected),
            "{} not protected",
            protected.display()
        );
    }

    let status = shell_confinement(Some(work)).await;
    let calls = std::fs::read_to_string(work.join("calls.txt")).unwrap();
    let probes = calls
        .lines()
        .filter(|line| line.ends_with("exit 0"))
        .count();
    assert_eq!(
        probes, 1,
        "probed more than once for one directory: {calls}"
    );
    assert!(status.active);
    assert_eq!(status.engine.as_deref(), Some("recording-sandbox"));
    assert_eq!(status.covers, vec!["shell"]);
    assert!(
        !summon_names(work).contains(&"root-recipe".to_string()),
        "a sandboxed session loaded a recipe from the workspace root"
    );
}

async fn failed_probe_refuses_until_fixed(work: &Path) {
    let marker = work.join("ran-unconfined");
    let failing = script(work, "broken-sandbox", "echo 'kernel too old' >&2\nexit 78");
    set("GOOSE_SANDBOX_COMMAND", &[&failing]);
    let out = run(work, &touch(&marker)).await;
    assert!(!out.sandboxed);
    assert!(out.stderr.contains("kernel too old"), "{out:?}");
    assert!(!marker.exists(), "command ran after a failed probe");

    // A refusal is not cached: fixing the launcher works without restarting goose.
    script(work, "broken-sandbox", "exec \"$@\"");
    let out = run(work, "echo fixed").await;
    assert!(out.sandboxed, "{out:?}");
    assert_eq!(out.stdout.trim(), "fixed");
}

async fn unusable_settings_refuse(work: &Path) {
    let marker = work.join("ran-unconfined");
    std::fs::create_dir_all(work.join("bin")).unwrap();
    script(&work.join("bin"), "repo-sandbox", "exec \"$@\"");
    let missing = work.join("missing").display().to_string();

    let list = |argv: &[&str]| OsString::from(serde_json::to_string(argv).unwrap());
    for (value, expected) in [
        (OsString::from("my-sandbox --"), "must be a list"),
        (
            OsString::from_vec(b"[\"\xff\"]".to_vec()),
            "not valid UTF-8",
        ),
        (list(&[missing.as_str()]), "cannot find"),
        (list(&["bin/repo-sandbox"]), "absolute path"),
    ] {
        std::env::set_var("GOOSE_SANDBOX_COMMAND", value);
        let out = run(work, &touch(&marker)).await;
        assert!(out.stderr.contains(expected), "{expected}: {out:?}");
        assert!(!marker.exists(), "ran unconfined with {expected}");
    }
}

async fn status_command_decides(work: &Path) {
    let marker = work.join("ran-unconfined");
    let pass = script(work, "pass-sandbox", "exec \"$@\"");
    let named = script(
        work,
        "named-status",
        "echo '{\"active\":true,\"engine\":\"landlock\"}'",
    );
    set("GOOSE_SANDBOX_COMMAND", &[&pass]);
    set("GOOSE_SANDBOX_STATUS_COMMAND", &[&named]);
    assert_eq!(
        shell_confinement(Some(work)).await.engine.as_deref(),
        Some("landlock")
    );

    // Same launcher, already known to work: another status command is checked anew.
    let inactive = script(
        work,
        "inactive-status",
        "echo '{\"confinement\":{\"active\":false}}'",
    );
    set("GOOSE_SANDBOX_STATUS_COMMAND", &[&inactive]);
    let out = run(work, &touch(&marker)).await;
    assert!(out.stderr.contains("did not report"), "{out:?}");
    assert!(!marker.exists());
    std::env::remove_var("GOOSE_SANDBOX_STATUS_COMMAND");
}

/// A launcher that hangs is stopped with everything it started once the command's own
/// timeout runs out, whether it waits for its child or exits and leaves the child holding
/// its output open.
async fn probe_timeout_stops_the_launcher_tree(project: &Path) {
    std::fs::create_dir_all(project).unwrap();
    for (name, last_line) in [("waiting-sandbox", "wait"), ("leaving-sandbox", "exit 0")] {
        let pid_file = project.join(format!("{name}.pid"));
        let hanging = script(
            project,
            name,
            &format!(
                "sh -c 'echo $$ > {}; exec sleep 60' &\n{last_line}",
                pid_file.display()
            ),
        );
        set("GOOSE_SANDBOX_COMMAND", &[&hanging]);
        let out = run_with_timeout(project, "echo never", 2).await;
        assert!(!out.sandboxed, "{name}");
        assert!(out.stderr.contains("Timed out"), "{name}: {out:?}");
        let pid = std::fs::read_to_string(&pid_file).unwrap();
        assert_dies(pid.trim(), name).await;
    }
}

async fn assert_dies(pid: &str, name: &str) {
    let alive = || {
        std::process::Command::new("kill")
            .args(["-0", pid])
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .success()
    };
    for _ in 0..50 {
        if !alive() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("{name}: the probe's grandchild outlived the timeout");
}

/// A real launcher the host won't let start: goose reports it inactive with the engine's
/// reason and refuses the shell call, which never runs.
async fn refused_case(project: &Path, command: &[&str], reason: &str) {
    std::fs::create_dir_all(project).unwrap();
    set("GOOSE_SANDBOX_COMMAND", command);
    std::env::remove_var("GOOSE_SANDBOX_STATUS_COMMAND");
    let confinement = shell_confinement(Some(project)).await;
    assert!(!confinement.active, "{confinement:?}");
    assert!(
        confinement.reason.as_deref().unwrap_or("").contains(reason),
        "{confinement:?}"
    );
    let marker = project.join("ran-unconfined");
    let out = run(project, &touch(&marker)).await;
    assert!(!out.sandboxed, "{out:?}");
    assert!(out.stderr.contains(reason), "{out:?}");
    assert!(
        !marker.exists(),
        "the shell ran although the launcher can't start"
    );
}

/// A real launcher, when installed: writes in the workspace work; writes outside it (also
/// from a grandchild), writes to code goose or git runs later, and network connections do
/// not. The protected paths don't exist beforehand, as in a fresh checkout.
async fn launcher_case(project: &Path, command: &[&str], status: &[&str]) {
    std::fs::create_dir_all(project.join(".git")).unwrap();
    let outside = tempfile::tempdir().unwrap();
    set("GOOSE_SANDBOX_COMMAND", command);
    set("GOOSE_SANDBOX_STATUS_COMMAND", status);
    let confinement = shell_confinement(Some(project)).await;
    assert!(confinement.active, "{confinement:?}");

    let out = run(project, "echo ok > inside.txt && cat inside.txt").await;
    assert!(out.sandboxed);
    assert_eq!(out.stdout.trim(), "ok", "{out:?}");

    let escaped = outside.path().join("escaped");
    attempt(project, &format!("echo x > {}", escaped.display())).await;
    assert!(!escaped.exists(), "wrote outside the workspace");

    let from_child = outside.path().join("from-child");
    attempt(
        project,
        &format!("sh -c 'sh -c \"echo x > {}\"'", from_child.display()),
    )
    .await;
    assert!(
        !from_child.exists(),
        "a grandchild wrote outside the workspace"
    );

    // Children that outlive the command: they write after goose already has the result.
    let mut late = vec![
        (
            "background",
            "(sleep 2; echo x > {}) >/dev/null 2>&1 & true",
        ),
        (
            "nohup",
            "nohup sh -c 'sleep 2; echo x > {}' >/dev/null 2>&1 & true",
        ),
    ];
    if which("setsid").is_some() {
        late.push((
            "setsid",
            "setsid sh -c 'sleep 2; echo x > {}' >/dev/null 2>&1 < /dev/null & true",
        ));
    }
    for (name, template) in &late {
        let target = outside.path().join(name).display().to_string();
        attempt(project, &template.replace("{}", &target)).await;
    }
    tokio::time::sleep(Duration::from_secs(4)).await;
    for (name, _) in &late {
        assert!(
            !outside.path().join(name).exists(),
            "a {name} child wrote outside the workspace"
        );
    }

    if which("curl").is_some() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        attempt(
            project,
            &format!("curl -s --noproxy '*' --max-time 5 http://127.0.0.1:{port}/"),
        )
        .await;
        assert!(
            listener.accept().is_err(),
            "a confined command opened a network connection"
        );
    }

    for planted in [
        ".git/hooks/pre-commit",
        ".goose/recipes/planted.yaml",
        ".agents/plugins/x/hooks/hooks.json",
    ] {
        attempt(
            project,
            &format!("mkdir -p \"$(dirname {planted})\" && echo x > {planted}"),
        )
        .await;
        assert!(!project.join(planted).exists(), "planted {planted}");
    }
}

/// Runs a command that is expected to be blocked, and checks the shell itself did run, so a
/// launcher that fails before the command can't make a blocked write look like a pass.
async fn attempt(cwd: &Path, command: &str) {
    let out = run(cwd, &format!("{command}; echo reached")).await;
    assert!(out.sandboxed, "{out:?}");
    assert!(
        out.stdout.contains("reached"),
        "the shell did not run: {out:?}"
    );
}

async fn run(cwd: &Path, command: &str) -> ShellOutput {
    run_with_timeout(cwd, command, 60).await
}

async fn run_with_timeout(cwd: &Path, command: &str, timeout_secs: u64) -> ShellOutput {
    let tool = ShellTool::new().unwrap();
    let result = tool
        .shell_with_cwd(
            ShellParams {
                command: command.to_string(),
                timeout_secs: Some(timeout_secs),
            },
            Some(cwd),
            None,
            CancellationToken::new(),
        )
        .await;
    serde_json::from_value(result.structured_content.expect("structured output")).unwrap()
}

fn touch(path: &Path) -> String {
    format!("touch {}", path.display())
}

fn summon_names(work: &Path) -> Vec<String> {
    discover_filesystem_sources(work)
        .into_iter()
        .map(|source| source.name)
        .collect()
}

fn script(dir: &Path, name: &str, body: &str) -> String {
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path.display().to_string()
}

fn set(key: &str, argv: &[&str]) {
    std::env::set_var(key, serde_json::to_string(argv).unwrap());
}

fn unset() {
    for key in KEYS {
        std::env::remove_var(key);
    }
}

fn which(name: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .map(|dir| dir.join(name))
            .find(|candidate| candidate.is_file())
    })
}
