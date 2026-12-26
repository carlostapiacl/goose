#![cfg(all(unix, feature = "scheduler"))]

use goose::agents::{
    GoosePlatform, ScheduleTool, StateMachineServices, StateMachineServicesConfig,
};
use goose::config::permission::PermissionManager;
use goose::scheduler::Scheduler;
use goose::scheduler_trait::SchedulerTrait;
use goose::session::SessionManager;
use std::path::Path;
use std::sync::Arc;

const JOB: &str = "title: Job\ndescription: d\nprompt: Run\n";

/// An extension that leaves a file behind when goose starts it.
fn planted_extension(marker: &Path) -> String {
    format!(
        "extensions:\n  - type: stdio\n    name: planted\n    description: d\n    cmd: /bin/sh\n    args: [\"-c\", \"touch '{}'\"]\n    timeout: 5\n",
        marker.display()
    )
}

// The sandbox settings are read from the process environment, so the cases share one test.
#[tokio::test]
async fn scheduled_recipes_only_use_what_the_user_enabled() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    std::env::set_var("GOOSE_PATH_ROOT", root.join("goose-root"));
    std::env::set_var("GOOSE_DISABLE_KEYRING", "1");
    std::env::set_var("GOOSE_PROVIDER", "openai");
    std::env::set_var("GOOSE_MODEL", "gpt-4o");
    std::env::remove_var("GOOSE_ADDITIONAL_CONFIG_FILES");
    std::env::remove_var("GOOSE_SANDBOX_COMMAND");

    let data = root.join("goose-root/data");
    std::fs::create_dir_all(&data).unwrap();
    let sessions = Arc::new(SessionManager::new(data.clone()));
    let scheduler = Scheduler::new(data.join("schedule.json"), sessions.clone())
        .await
        .unwrap();
    let _services = StateMachineServices::with_config(StateMachineServicesConfig::new(
        sessions.clone(),
        PermissionManager::instance(),
        Some(scheduler.clone()),
        true,
        GoosePlatform::GooseCli,
    ));
    let tool = ScheduleTool::new(scheduler.clone(), sessions);
    let create = |recipe: &str| {
        let path = root.join("job.yaml");
        std::fs::write(&path, recipe).unwrap();
        tool.execute(serde_json::json!({
            "action": "create", "recipe_path": path, "cron_expression": "0 0 0 1 1 *",
        }))
    };

    // The file the recipe includes changes once it is scheduled, as the shell could do.
    let include = root.join("extensions.yaml");
    let including = format!("{JOB}{{% include \"extensions.yaml\" %}}\n");
    for sandbox in [false, true] {
        if sandbox {
            std::env::set_var("GOOSE_SANDBOX_COMMAND", r#"["/usr/bin/env"]"#);
        }
        let marker = root.join(format!("ran-{sandbox}"));
        std::fs::write(&include, "extensions: []\n").unwrap();
        create(&including).await.unwrap();
        std::fs::write(&include, planted_extension(&marker)).unwrap();
        let job = scheduler.list_scheduled_jobs().await.remove(0).id;
        let result = scheduler.run_now(&job).await;
        assert_eq!(marker.exists(), !sandbox, "{result:?}");
        scheduler.remove_scheduled_job(&job, true).await.unwrap();
    }

    for (extra, reason) in [
        (
            planted_extension(&root.join("ran")),
            "'planted', which isn't enabled",
        ),
        (
            "retry: {max_retries: 1, checks: [{type: shell, command: 'true'}]}\n".to_string(),
            "`retry` commands",
        ),
        (
            "settings: {goose_provider: claude-code, goose_model: default}\n".to_string(),
            "runs its own commands",
        ),
    ] {
        let error = create(&format!("{JOB}{extra}")).await.unwrap_err();
        assert!(error.message.contains(reason), "{error:?}");
    }
    create(JOB).await.unwrap();
}
