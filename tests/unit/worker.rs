use super::*;
use std::time::Duration;
use tokio::time::timeout;

async fn run_one(service: &App) -> Value {
    let mut rows = queue::poll(&*service.db.lock().await).unwrap().1;
    assert_eq!(rows.len(), 1);
    runner::run_task(service.clone(), rows.pop().unwrap()).await;
    queue::info(&*service.db.lock().await, ID).unwrap().unwrap()
}

#[tokio::test]
async fn restart_and_auth_recovery() {
    // Isolate the fake Podman PATH from other tests, even when run in parallel.
    if std::env::var_os("REVIEW_TEST_CHILD").is_none() {
        let tools = tempfile::tempdir().unwrap();
        let podman = tools.path().join("podman");
        fs::write(
            &podman,
            r#"#!/bin/bash
set -eu
echo "$1" >> calls
case "$1" in
    ps) [[ ! -e fail-ps ]] || exit 1; echo "aster-review-$REVIEW_ID";;
    inspect)
        if [[ $3 == '{{.State.Status}}' ]]; then
            echo "$(<cleanup-state)"
        else
            echo 'running 0'
        fi;;
    wait) [[ ! -e cleanup-state ]] || exit 1; echo "$(<exit)";;
    cp) exec /usr/bin/tar -cf - review.md;;
    rm) [[ ! -e cleanup-state ]];;
    create|start) ;;
    run) if [[ -e rotate ]]; then /bin/mv rotate auth.json; fi;;
    *) exit 2;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(&podman, fs::Permissions::from_mode(0o700)).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tests::worker::restart_and_auth_recovery",
                "--nocapture",
            ])
            .current_dir(tools.path())
            .env_clear()
            .env("PATH", tools.path())
            .env("REVIEW_ID", ID)
            .env("REVIEW_TEST_CHILD", "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        return;
    }

    let root = std::env::current_dir().unwrap();
    let mut service = app(&root);
    let cfg = Arc::get_mut(&mut service.config).unwrap();
    cfg.credential = root.clone();
    cfg.review_tool.directory = root.clone();
    cfg.review_tool.entrypoint = "podman".into();
    let set_state = |state: &str| {
        service
            .db
            .try_lock()
            .unwrap()
            .execute(
                "UPDATE reviews SET state=?,base=?,error=NULL",
                rusqlite::params![state, BASE],
            )
            .unwrap();
    };
    call(&service, "POST", "/v1/reviews", request(), TOKEN).await;
    set_state("running");
    fs::write("exit", "0").unwrap();
    fs::write("review.md", report()).unwrap();
    let result = run_one(&service).await;
    assert_eq!(result["state"], "succeeded");
    assert_eq!(
        fs::read_to_string("calls").unwrap(),
        "ps\ninspect\nwait\ncp\nrm\n"
    );
    assert_eq!(fs::read_to_string(format!("{ID}.md")).unwrap(), report());

    // Keep the task and snapshot while Podman cannot confirm that the job stopped.
    set_state("running");
    let bundle = root.join(format!("{ID}.bundle"));
    fs::write(&bundle, "snapshot").unwrap();
    fs::write("fail-ps", "").unwrap();
    assert!(timeout(Duration::from_secs(1), run_one(&service))
        .await
        .is_err());
    fs::remove_file("fail-ps").unwrap();
    fs::write("cleanup-state", "running").unwrap();
    let job = run_one(&service);
    tokio::pin!(job);
    assert!(timeout(Duration::from_secs(1), &mut job).await.is_err());
    assert!(bundle.exists());
    fs::write("cleanup-state", "exited").unwrap();
    let result = timeout(Duration::from_secs(6), job).await.unwrap();
    assert_eq!(result["state"], "failed");
    assert!(!bundle.exists());
    fs::remove_file("cleanup-state").unwrap();

    set_state("queued");
    fs::write("exit", "77").unwrap();
    let login = |token: &str| {
        json!({"auth_mode":"chatgpt", "tokens":{
        "access_token":token,"refresh_token":"test"}})
        .to_string()
    };
    fs::write("auth.json", login("first")).unwrap();
    fs::set_permissions("auth.json", fs::Permissions::from_mode(0o600)).unwrap();
    fs::write("rotate", login("second")).unwrap();
    let recovered = run_one(&service).await;
    assert_eq!(recovered["state"], "queued");
    assert!(recovered["pause_reason"].is_null());
    let failed = run_one(&service).await;
    assert_eq!(failed["pause_reason"], "authentication");
    assert_eq!(failed["attempt"], 2);

    call(&service, "POST", "/v1/resume", Value::Null, TOKEN).await;
    let unchanged = run_one(&service).await;
    assert_eq!(unchanged["pause_reason"], "authentication");
    let hash = Sha256::digest("second").into();
    assert!(service
        .auth
        .prepare_container_auth(&service.config, Some(hash))
        .await
        .is_err());
    assert_eq!(
        fs::read_to_string("calls")
            .unwrap()
            .lines()
            .filter(|s| *s == "run")
            .count(),
        2
    );
}
