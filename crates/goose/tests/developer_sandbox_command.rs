#![cfg(unix)]

use goose::agents::platform_extensions::developer::shell::{
    shell_confinement, ShellOutput, ShellParams, ShellTool,
};
use goose::sandbox::SandboxMode;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use tokio_util::sync::CancellationToken;

const KEYS: [&str; 2] = ["GOOSE_SANDBOX_COMMAND", "GOOSE_SANDBOX_STATUS_COMMAND"];

// GOOSE_SANDBOX_COMMAND is read from the process environment, so the cases share one test
// and run in order.
#[tokio::test]
async fn sandbox_command_contract() {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().canonicalize().unwrap();

    unset();
    let out = run(&work, "echo plain").await;
    assert!(!out.sandboxed);
    assert_eq!(out.stdout.trim(), "plain");
    assert_eq!(shell_confinement(Some(&work)).await.mode, SandboxMode::Off);

    let launcher = script(
        &work,
        "recording-sandbox",
        r#"printf '%s\n' "$@" > "$GOOSE_SANDBOX_CWD/argv.txt"
printf '%s\n' "$GOOSE_SANDBOX_READONLY" > "$GOOSE_SANDBOX_CWD/readonly.txt"
shift
exec "$@""#,
    );
    set("GOOSE_SANDBOX_COMMAND", &[&launcher, "--write={cwd}"]);
    let out = run(&work, "echo confined").await;
    assert!(out.sandboxed, "{out:?}");
    assert_eq!(out.stdout.trim(), "confined");
    let argv = std::fs::read_to_string(work.join("argv.txt")).unwrap();
    let mut lines = argv.lines();
    assert_eq!(
        lines.next(),
        Some(format!("--write={}", work.display()).as_str())
    );
    assert!(lines.any(|arg| arg == "echo confined"), "{argv}");
    let readonly = std::fs::read_to_string(work.join("readonly.txt")).unwrap();
    assert!(readonly.contains(&work.join(".git/hooks").display().to_string()));
    let status = shell_confinement(Some(&work)).await;
    assert!(status.active);
    assert_eq!(status.engine.as_deref(), Some("recording-sandbox"));
    assert_eq!(status.covers, vec!["shell"]);

    let marker = work.join("ran-unconfined");
    let failing = script(
        &work,
        "broken-sandbox",
        "echo 'kernel too old' >&2\nexit 78",
    );
    set("GOOSE_SANDBOX_COMMAND", &[&failing]);
    let out = run(&work, &format!("touch {}", marker.display())).await;
    assert!(!out.sandboxed);
    assert!(out.stderr.contains("kernel too old"), "{out:?}");
    assert!(!marker.exists(), "command ran after a failed probe");

    // A refusal is not cached: fixing the launcher works without restarting goose.
    script(&work, "broken-sandbox", "exec \"$@\"");
    let out = run(&work, "echo fixed").await;
    assert!(out.sandboxed, "{out:?}");
    assert_eq!(out.stdout.trim(), "fixed");

    std::env::set_var("GOOSE_SANDBOX_COMMAND", "my-sandbox --");
    let out = run(&work, &format!("touch {}", marker.display())).await;
    assert!(out.stderr.contains("must be a list"), "{out:?}");
    assert!(!marker.exists());

    set(
        "GOOSE_SANDBOX_COMMAND",
        &[&work.join("missing").display().to_string()],
    );
    let out = run(&work, &format!("touch {}", marker.display())).await;
    assert!(out.stderr.contains("cannot find"), "{out:?}");
    assert!(!marker.exists());

    std::fs::create_dir_all(work.join("bin")).unwrap();
    script(&work.join("bin"), "repo-sandbox", "exec \"$@\"");
    set("GOOSE_SANDBOX_COMMAND", &["bin/repo-sandbox"]);
    let out = run(&work, &format!("touch {}", marker.display())).await;
    assert!(out.stderr.contains("absolute path"), "{out:?}");
    assert!(!marker.exists(), "the workspace chose the launcher");

    let pass = script(&work, "pass-sandbox", "exec \"$@\"");
    let inactive = script(
        &work,
        "inactive-status",
        "echo '{\"confinement\":{\"active\":false}}'",
    );
    set("GOOSE_SANDBOX_COMMAND", &[&pass]);
    set("GOOSE_SANDBOX_STATUS_COMMAND", &[&inactive]);
    let out = run(&work, &format!("touch {}", marker.display())).await;
    assert!(out.stderr.contains("did not report"), "{out:?}");
    assert!(!marker.exists());

    let named = script(
        &work,
        "named-status",
        "echo '{\"active\":true,\"engine\":\"landlock\"}'",
    );
    set("GOOSE_SANDBOX_STATUS_COMMAND", &[&named]);
    assert_eq!(
        shell_confinement(Some(&work)).await.engine.as_deref(),
        Some("landlock")
    );

    if let Some(tartaros) = which("tartaros") {
        tartaros_case(&tartaros, &work).await;
    }
    unset();
}

/// The real launcher, when installed: writes in the workspace work; writes outside it, from
/// any descendant, writes to code goose or git runs later, and network connections do not.
async fn tartaros_case(tartaros: &Path, work: &Path) {
    let project = work.join("project");
    std::fs::create_dir_all(project.join(".git/hooks")).unwrap();
    let outside = tempfile::tempdir().unwrap();
    let tartaros = tartaros.display().to_string();
    set(
        "GOOSE_SANDBOX_COMMAND",
        &[&tartaros, "run", "--write", "{cwd}", "--"],
    );
    set(
        "GOOSE_SANDBOX_STATUS_COMMAND",
        &[&tartaros, "explain", "--json", "--write", "{cwd}"],
    );
    let status = shell_confinement(Some(&project)).await;
    assert!(status.active, "{status:?}");

    let out = run(&project, "echo ok > inside.txt && cat inside.txt").await;
    assert!(out.sandboxed);
    assert_eq!(out.stdout.trim(), "ok", "{out:?}");

    let escaped = outside.path().join("escaped");
    run(&project, &format!("echo x > {}", escaped.display())).await;
    assert!(!escaped.exists(), "wrote outside the workspace");

    let from_child = outside.path().join("from-child");
    run(
        &project,
        &format!("sh -c 'sh -c \"echo x > {}\"'", from_child.display()),
    )
    .await;
    assert!(
        !from_child.exists(),
        "a grandchild wrote outside the workspace"
    );

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    run(
        &project,
        &format!("curl -s --max-time 5 http://127.0.0.1:{port}/"),
    )
    .await;
    assert!(
        listener.accept().is_err(),
        "a confined command opened a network connection"
    );

    run(&project, "echo x > .git/hooks/pre-commit").await;
    assert!(
        !project.join(".git/hooks/pre-commit").exists(),
        "planted a git hook"
    );
}

async fn run(cwd: &Path, command: &str) -> ShellOutput {
    let tool = ShellTool::new().unwrap();
    let result = tool
        .shell_with_cwd(
            ShellParams {
                command: command.to_string(),
                timeout_secs: Some(60),
            },
            Some(cwd),
            None,
            CancellationToken::new(),
        )
        .await;
    serde_json::from_value(result.structured_content.expect("structured output")).unwrap()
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
