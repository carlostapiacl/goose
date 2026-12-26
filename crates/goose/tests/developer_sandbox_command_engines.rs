#![cfg(unix)]

use goose::agents::platform_extensions::developer::shell::{
    shell_confinement, ShellOutput, ShellParams, ShellTool,
};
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

    // The generic contract (fake launchers) is in developer_sandbox_command.rs; this file only
    // runs it against the real engines that are installed.
    unset();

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
            Ok(reason) => {
                refused_case(
                    &work.join("srt"),
                    &[&adapter],
                    &[&adapter, "--status"],
                    &reason,
                )
                .await
            }
            Err(_) => launcher_case(&work.join("srt"), &[&adapter], &[&adapter, "--status"]).await,
        }
    }
    unset();
}

/// A real launcher the host won't let start: goose reports it inactive with the engine's
/// reason and refuses the shell call, which never runs.
async fn refused_case(project: &Path, command: &[&str], status: &[&str], reason: &str) {
    std::fs::create_dir_all(project).unwrap();
    set("GOOSE_SANDBOX_COMMAND", command);
    set("GOOSE_SANDBOX_STATUS_COMMAND", status);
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

    // git works at the top of a repository and in a subdirectory, which has no `.git`.
    let repo = project.join("repo");
    let sub = repo.join("src");
    std::fs::create_dir_all(&sub).unwrap();
    let init = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(&repo)
        .status()
        .unwrap();
    assert!(init.success());
    let mut broken = Vec::new();
    // The index is outside the working directory of a session in the subdirectory.
    for (dir, command) in [
        (&repo, "echo x > file && git add file && git -c user.name=t -c user.email=t@t commit -qm t && echo clean"),
        (&sub, "echo x > file && git status --short && echo clean"),
    ] {
        let out = run(dir, command).await;
        assert!(out.sandboxed, "{out:?}");
        if !out.stdout.contains("clean") {
            broken.push(format!("{}: {out:?}", dir.display()));
        }
    }

    // Outside a repository, a `.git` file that names another git directory can't be planted.
    let lone = tempfile::tempdir().unwrap();
    let lone = lone.path().canonicalize().unwrap();
    attempt(&lone, "echo 'gitdir: ../evil' > .git").await;
    let planted = std::fs::read_to_string(lone.join(".git")).unwrap_or_default();
    assert!(!planted.contains("evil"), "planted a .git file");
    println!("GIT {}: {broken:#?}", command[0]);
    assert!(broken.is_empty(), "git: {broken:#?}");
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
    let tool = ShellTool::new();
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
