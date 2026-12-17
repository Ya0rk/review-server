use super::*;
use axum::{
    body::{to_bytes, Body},
    http::Request,
};
use serde_json::{json, Value};
use tower::ServiceExt;

mod worker;

const TEMPLATE: &str = include_str!("../../server.example.toml");
const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";
const BASE: &str = "abcdef0123456789abcdef0123456789abcdef01";
const ID: &str = "53dd31cf-3c4c-43f0-86a1-8bf0b779ad8a";
const SECOND: &str = "53dd31cf-3c4c-43f0-86a1-8bf0b779ad8b";
const TOKEN: &str = "test-bearer-not-an-actual-review-service-token";

#[test]
fn subscription_requires_private_login() {
    let mut config = Config::load(Path::new("server.example.toml")).unwrap();
    assert!(config.state_dir.is_absolute());
    assert!(config.review_tool.directory.is_absolute());
    assert!(config.tls.as_ref().unwrap().key_file.is_absolute());
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    config.image = format!("example@sha256:{}", "a".repeat(64));
    config.model = "test-model".into();
    config.review_tool.directory = root.into();
    config.review_tool.guidelines_dir = None;
    let entry = root.join(&config.review_tool.entrypoint);
    fs::write(&entry, "#!/bin/sh\n").unwrap();
    fs::set_permissions(&entry, fs::Permissions::from_mode(0o700)).unwrap();
    config.credential = root.join("login");
    fs::create_dir(&config.credential).unwrap();
    fs::set_permissions(&config.credential, fs::Permissions::from_mode(0o700)).unwrap();
    let login = config.credential.join("auth.json");
    let session =
        r#"{"auth_mode":"chatgpt","tokens":{"access_token":"fake","refresh_token":"fake"}}"#;
    fs::write(&login, session).unwrap();
    fs::set_permissions(&login, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(valid_config(&config).is_err());
    config.repositories = BTreeMap::from([("42".into(), "demo/kernel".into())]);
    valid_config(&config).unwrap();
    auth::inspect_host_auth(&login).unwrap();
    config.network = Some("podman".into());
    config.proxy = Some("http://proxy.internal:3128".into());
    valid_config(&config).unwrap();
    config.network = Some("host".into());
    assert!(valid_config(&config).is_err());
    config.network = None;
    config.proxy = Some("https://proxy.internal:3128".into());
    assert!(valid_config(&config).is_err());
    config.proxy = None;
    config.log_dir = Some(root.join("logs"));
    valid_config(&config).unwrap();
    config.log_dir = Some(PathBuf::from("relative/logs"));
    assert!(valid_config(&config).is_err());
    config.log_dir = None;
    config.job_limit = 0;
    assert!(valid_config(&config).is_err());
    config.job_limit = 2;
    valid_config(&config).unwrap();
    config.job_limit = 1;
    fs::set_permissions(&login, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(auth::inspect_host_auth(&login).is_err());
    fs::set_permissions(&login, fs::Permissions::from_mode(0o600)).unwrap();
    for invalid in [
        json!({}),
        json!({"auth_mode":"chatgpt", "tokens":{"access_token":"fake"}}),
        json!({"tokens":{"access_token":"fake", "refresh_token":"fake"}}),
        json!({"auth_mode":"apikey", "tokens":{"access_token":"fake", "refresh_token":"fake"}}),
    ] {
        fs::write(&login, invalid.to_string()).unwrap();
        assert!(auth::inspect_host_auth(&login).is_err());
    }
    fs::remove_file(&login).unwrap();
    assert!(auth::inspect_host_auth(&login).is_err());
}

#[test]
fn config_defaults_and_existing_overrides() {
    let cfg: Config = toml::from_str(TEMPLATE).unwrap();
    assert_eq!(
        (cfg.job_limit, cfg.queue_limit, cfg.timeout_seconds),
        (1, 20, 3600)
    );
    assert_eq!(cfg.instance, "pr-review");
    let custom: Config = toml::from_str(&format!(
        "job_limit=5\nqueue_limit=10\ntimeout_seconds=60\ninstance='other'\ncredential='auth'\nstate_dir='data'\ntoken_file='secret'\n{TEMPLATE}"
    )).unwrap();
    assert_eq!(
        (custom.job_limit, custom.queue_limit, custom.timeout_seconds),
        (5, 10, 60)
    );
    assert_eq!(custom.instance, "other");
    assert_eq!(custom.credential, Path::new("auth"));
    assert_eq!(custom.state_dir, Path::new("data"));
    assert_eq!(custom.token_file, Path::new("secret"));
}

#[test]
fn only_tls_can_leave_loopback() {
    let mut cfg: Config = toml::from_str(TEMPLATE).unwrap();
    assert_eq!(cfg.endpoint().unwrap(), "https://10.0.0.12:18443");
    for bad in [
        "http://10.0.0.12",
        "https://user@host",
        "https://host?x",
        "https://host/#x",
    ] {
        cfg.endpoint = Some(bad.into());
        assert!(cfg.endpoint().is_err());
    }
    cfg.endpoint = None;
    cfg.tls = None;
    assert!(cfg.endpoint().is_err());
    cfg.listen = "127.0.0.1:18443".parse().unwrap();
    assert_eq!(cfg.endpoint().unwrap(), "http://127.0.0.1:18443");
    cfg.endpoint = Some("http://10.0.0.12".into());
    assert!(cfg.endpoint().is_err());
    cfg.endpoint = Some("http://[::1]:18443".into());
    cfg.endpoint().unwrap();
}

#[test]
fn removed_provider_options_are_rejected() {
    for field in ["auth_mode", "base_url"] {
        let legacy = format!("{field} = 'unused'\n{TEMPLATE}");
        assert!(toml::from_str::<Config>(&legacy).is_err());
    }
}

#[test]
fn review_tool_mounts_are_read_only_and_entry_must_be_local() {
    let parsed: Config = toml::from_str(TEMPLATE).unwrap();
    assert_eq!(parsed.review_tool.entrypoint, "aster_code_review.sh");
    let dir = tempfile::tempdir().unwrap();
    let executable = dir.path().join("review.py");
    fs::write(&executable, "#!/usr/bin/env python3\n").unwrap();
    let mut tool = tool::ReviewTool {
        directory: dir.path().to_owned(),
        entrypoint: "review.py".into(),
        guidelines_dir: None,
    };
    assert!(tool.mounts().is_err());
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(
        tool.mounts().unwrap(),
        [format!(
            "{}:/work/repo/.agents/skills/aster-code-review:ro",
            dir.path().display()
        )]
    );
    tool.guidelines_dir = Some(dir.path().into());
    assert!(tool.mounts().unwrap()[1].ends_with("/coding-guidelines:ro"));
    std::os::unix::fs::symlink(&executable, dir.path().join("alias")).unwrap();
    for invalid in ["alias", "missing", "../review.py", "python3 review.py", "."] {
        tool.entrypoint = invalid.into();
        assert!(tool.validate().is_err());
    }
}
fn request() -> Value {
    json!({"request_id":ID,"repository_id":42,"repository":"demo/kernel","pull_request":1,"comment_id":99,"requestor_id":11,"head_repository":"fork/kernel","head_sha":HEAD,"target_sha":BASE})
}
fn report() -> String {
    format!("---\nmode: diff\nhead: {}\nbase: {}\n---\n\n# Summary\n\nPlease check bounds.\n\n## Correctness\n### `kernel.rs` line 6\n\nAvoid reading past the end. @all `<img>`\n\n**Fix.** Validate length first.\n",&HEAD[..7],&BASE[..7])
}
fn app(state: &Path) -> App {
    let config = Config {
        listen: "127.0.0.1:8000".parse().unwrap(),
        endpoint: None,
        tls: None,
        token_file: PathBuf::new(),
        state_dir: state.into(),
        log_dir: None,
        repositories: BTreeMap::from([("42".into(), "demo/kernel".into())]),
        mirrors: BTreeMap::new(),
        instance: "test".into(),
        image: String::new(),
        model: "test".into(),
        review_tool: tool::ReviewTool {
            directory: PathBuf::new(),
            entrypoint: "review".into(),
            guidelines_dir: None,
        },
        network: None,
        proxy: None,
        credential: PathBuf::new(),
        job_limit: 1,
        queue_limit: 1,
        timeout_seconds: 60,
    };
    let db = rusqlite::Connection::open(state.join("queue.sqlite")).unwrap();
    queue::init(&db).unwrap();
    App {
        config: Arc::new(config),
        db: Arc::new(Mutex::new(db)),
        auth: Arc::default(),
        token_hash: Sha256::digest(TOKEN).into(),
    }
}
async fn call(app: &App, method: &str, uri: &str, payload: Value, token: &str) -> (u16, Value) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {token}"))
        .body(Body::from(payload.to_string()))
        .unwrap();
    let resp = api::router(app.clone()).oneshot(req).await.unwrap();
    let status = resp.status().as_u16();
    (
        status,
        serde_json::from_slice(&to_bytes(resp.into_body(), 16000).await.unwrap()).unwrap(),
    )
}
#[tokio::test]
async fn tls_checks_the_certificate_and_server_ip() {
    use tokio_rustls::{
        rustls::{
            pki_types::{pem::PemObject, CertificateDer},
            ClientConfig, RootCertStore,
        },
        TlsConnector,
    };
    let dir = tempfile::tempdir().unwrap();
    let credentials = |name: &str| {
        let path = dir.path().join(name);
        let status = std::process::Command::new("bash")
            .args(["deploy/init.sh", "127.0.0.1"])
            .arg(&path)
            .output()
            .unwrap();
        assert!(
            status.status.success(),
            "{}",
            String::from_utf8_lossy(&status.stderr)
        );
        let config = Config::load(&path.join("server.toml")).unwrap();
        assert_eq!(config.endpoint().unwrap(), "https://127.0.0.1:18443");
        private(&config.token_file).unwrap();
        assert_eq!(
            fs::read_to_string(&config.token_file).unwrap().trim().len(),
            64
        );
        config.tls.unwrap()
    };
    let tls = credentials("server");
    let acceptor = tls.acceptor().unwrap();
    for (root, host, accepted) in [
        (&tls, "127.0.0.1", true),
        (&tls, "127.0.0.2", false),
        (&credentials("untrusted"), "127.0.0.1", false),
    ] {
        let mut roots = RootCertStore::empty();
        roots
            .add(CertificateDer::from_pem_file(&root.cert_file).unwrap())
            .unwrap();
        let client = ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let connector = TlsConnector::from(Arc::new(client));
        let (c, s) = tokio::io::duplex(16384);
        let (client, server) = tokio::join!(
            connector.connect(host.try_into().unwrap(), c),
            acceptor.accept(s)
        );
        assert_eq!(client.is_ok(), accepted, "{client:?}");
        assert_eq!(server.is_ok(), accepted);
    }
    fs::set_permissions(&tls.key_file, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(tls.acceptor().is_err());
    let mut cfg: Config = toml::from_str(TEMPLATE).unwrap();
    cfg.tls = Some(tls);
    cfg.client().unwrap();
}

#[tokio::test]
async fn queue_auth_replay_conflict_restart_and_busy() {
    let dir = tempfile::tempdir().unwrap();
    let first = app(dir.path());
    let send = |payload| call(&first, "POST", "/v1/reviews", payload, TOKEN);
    assert_eq!(
        call(&first, "GET", "/v1/status", Value::Null, "wrong")
            .await
            .0,
        401
    );
    let mut invalid = request();
    invalid["head_repository"] = json!("https://untrusted");
    assert_eq!(send(invalid).await.0, 400);
    let initial = send(request()).await;
    assert_eq!(initial.0, 202);
    assert_eq!(initial, send(request()).await);
    let mut changed = request();
    changed["comment_id"] = json!(100);
    assert_eq!(send(changed.clone()).await.1["code"], "conflict");
    changed["request_id"] = json!(SECOND);
    assert_eq!(send(changed.clone()).await.1["code"], "busy");
    changed["pull_request"] = json!(2);
    assert_eq!(send(changed).await.0, 429);
    let reopened = app(dir.path());
    assert_eq!(
        call(
            &reopened,
            "GET",
            &format!("/v1/reviews/{ID}"),
            Value::Null,
            TOKEN
        )
        .await
        .1["head_sha"],
        HEAD
    );
    assert_eq!(
        call(
            &reopened,
            "GET",
            &format!("/v1/reviews/{ID}/result"),
            Value::Null,
            TOKEN
        )
        .await
        .0,
        409
    );
}
#[tokio::test]
async fn result_hash_expiry_and_corruption() {
    let dir = tempfile::tempdir().unwrap();
    let service = app(dir.path());
    call(&service, "POST", "/v1/reviews", request(), TOKEN).await;
    let markdown = report();
    let digest = hex::encode(Sha256::digest(markdown.as_bytes()));
    service
        .db
        .lock()
        .await
        .execute(
            "UPDATE reviews SET state='succeeded',digest=?,base=?",
            rusqlite::params![digest, BASE],
        )
        .unwrap();
    let file = dir.path().join(format!("{ID}.md"));
    fs::write(&file, &markdown).unwrap();
    let route = format!("/v1/reviews/{ID}/result");
    let result = call(&service, "GET", &route, Value::Null, TOKEN).await;
    assert_eq!(result.0, 200);
    assert_eq!(result.1["result_sha256"], digest);
    fs::write(&file, "changed").unwrap();
    assert_eq!(
        call(&service, "GET", &route, Value::Null, TOKEN).await.0,
        500
    );
    fs::remove_file(file).unwrap();
    service
        .db
        .lock()
        .await
        .execute("UPDATE reviews SET updated=unixepoch()-2678400", [])
        .unwrap();
    assert_eq!(
        call(&service, "GET", &route, Value::Null, TOKEN).await.0,
        410
    );
}
#[test]
fn actual_skill_report_must_match_snapshot() {
    let raw = report();
    runner::validate(&raw, HEAD, BASE).unwrap();
    assert!(runner::validate(&raw, BASE, HEAD).is_err());
}

#[tokio::test]
async fn operator_status_cancel_resume_and_size_limit() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(dir.path());
    let over = call(&app, "POST", "/v1/reviews", json!("x".repeat(16385)), TOKEN).await;
    assert_eq!(over, (413, json!({"code":"request_too_large"})));
    call(&app, "POST", "/v1/reviews", request(), TOKEN).await;
    let page = call(
        &app,
        "GET",
        "/v1/reviews?state=capturing&limit=1",
        Value::Null,
        TOKEN,
    )
    .await
    .1;
    assert_eq!(page["reviews"][0]["request_id"], ID);
    assert_eq!(
        call(
            &app,
            "POST",
            &format!("/v1/reviews/{ID}/cancel"),
            Value::Null,
            TOKEN
        )
        .await
        .0,
        200
    );
    {
        let storage = app.db.lock().await;
        let cancelled: bool = storage
            .query_row("SELECT cancel FROM reviews WHERE id=?", [ID], |row| {
                row.get(0)
            })
            .unwrap();
        assert!(cancelled);
        storage
            .execute("UPDATE settings SET pause='authentication'", [])
            .unwrap();
    }
    let status = call(&app, "GET", "/v1/status", Value::Null, TOKEN).await.1;
    assert_eq!(status["pause_reason"], "authentication");
    assert_eq!(status["recent"][0]["request_id"], ID);
    assert!(call(&app, "POST", "/v1/resume", Value::Null, TOKEN).await.1["pause_reason"].is_null());
}

#[test]
fn container_auth_strips_refresh_token_and_decodes_jwt_exp() {
    let dir = tempfile::tempdir().unwrap();
    let host_auth = dir.path().join("auth.json");
    // header={"alg":"none"}, payload={"exp":1800000000}
    let jwt = "eyJhbGciOiJub25lIn0.eyJleHAiOjE4MDAwMDAwMDB9.sig";
    let session = json!({
        "auth_mode": "chatgpt",
        "OPENAI_API_KEY": "unused-secret",
        "tokens": {
            "access_token": jwt,
            "refresh_token": "secret-refresh-token"
        }
    });
    fs::write(&host_auth, session.to_string()).unwrap();
    fs::set_permissions(&host_auth, fs::Permissions::from_mode(0o600)).unwrap();

    let snap = auth::inspect_host_auth(&host_auth).unwrap();
    assert_eq!(snap.access_exp, Some(1_800_000_000));
    assert!(!auth::needs_refresh(&snap, 1_799_000_000, 48 * 3600));
    assert!(auth::needs_refresh(&snap, 1_799_900_000, 48 * 3600));

    let state_dir = dir.path().join("state");
    fs::create_dir(&state_dir).unwrap();
    let container_auth = snap.write_container_auth(&state_dir).unwrap();
    assert_eq!(
        fs::metadata(&container_auth).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let stripped: Value = serde_json::from_slice(&fs::read(&container_auth).unwrap()).unwrap();
    assert_eq!(stripped["tokens"]["access_token"], jwt);
    assert_eq!(stripped["tokens"]["refresh_token"], "");
    assert!(stripped.get("OPENAI_API_KEY").is_none());
    // Host file untouched
    let host_after: Value = serde_json::from_slice(&fs::read(&host_auth).unwrap()).unwrap();
    assert_eq!(
        host_after["tokens"]["refresh_token"],
        "secret-refresh-token"
    );
}

#[tokio::test]
async fn terminal_bundles_are_removed_immediately() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();
    let service = app(state);

    // Direct remove_bundle is idempotent
    let direct_bundle = state.join(format!("{ID}.bundle"));
    fs::write(&direct_bundle, b"bundle-bytes").unwrap();
    runner::remove_bundle(state, ID);
    assert!(!direct_bundle.exists());
    runner::remove_bundle(state, ID);

    // Active row keeps its bundle; terminal row's bundle is removed immediately by prune()
    // even before 7 days, while recent .md is kept and >30d .md is removed.
    let active_id = "53dd31cf-3c4c-43f0-86a1-8bf0b779ad8c";
    let old_id = "53dd31cf-3c4c-43f0-86a1-8bf0b779ad8d";
    {
        let db = service.db.lock().await;
        let raw = request().to_string();
        db.execute(
            "INSERT INTO reviews(id,repo,pr,payload,state,updated) VALUES(?,42,1,?,'succeeded',unixepoch())",
            rusqlite::params![ID, &raw],
        )
        .unwrap();
        db.execute(
            "INSERT INTO reviews(id,repo,pr,payload,state,updated) VALUES(?,42,2,?,'queued',unixepoch())",
            rusqlite::params![active_id, &raw],
        )
        .unwrap();
        db.execute(
            "INSERT INTO reviews(id,repo,pr,payload,state,updated) VALUES(?,42,3,?,'failed',unixepoch()-2678400)",
            rusqlite::params![old_id, &raw],
        )
        .unwrap();
    }
    for name in [
        format!("{ID}.bundle"),
        format!("{ID}.md"),
        format!("{active_id}.bundle"),
        format!("{old_id}.bundle"),
        format!("{old_id}.md"),
    ] {
        fs::write(state.join(name), b"data").unwrap();
    }

    runner::prune(&service).await.unwrap();

    assert!(!state.join(format!("{ID}.bundle")).exists());
    assert!(state.join(format!("{ID}.md")).exists());
    assert!(state.join(format!("{active_id}.bundle")).exists());
    assert!(!state.join(format!("{old_id}.bundle")).exists());
    assert!(!state.join(format!("{old_id}.md")).exists());
}

#[test]
fn init_migrates_legacy_settings_table_without_pause_until() {
    let db = rusqlite::Connection::open_in_memory().unwrap();
    db.execute_batch(
        "CREATE TABLE settings(id INTEGER PRIMARY KEY CHECK(id=1), pause TEXT);
         INSERT INTO settings(id, pause) VALUES(1, 'allowance');",
    )
    .unwrap();
    queue::init(&db).unwrap();
    let (pause, pause_until): (Option<String>, Option<i64>) = db
        .query_row(
            "SELECT pause, pause_until FROM settings WHERE id=1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(pause.as_deref(), Some("allowance"));
    assert_eq!(pause_until, None);
}

#[tokio::test]
async fn pagination_and_invalid_stored_json() {
    let dir = tempfile::tempdir().unwrap();
    let service = app(dir.path());
    let mut db = service.db.lock().await;
    let mut req = serde_json::from_value::<queue::Request>(request()).unwrap();
    queue::submit(&mut db, &req, 2).unwrap();
    req.request_id = SECOND.parse().unwrap();
    req.pull_request = 2;
    queue::submit(&mut db, &req, 2).unwrap();
    let page = queue::list(&db, 0, 1, Some("capturing")).unwrap();
    assert_eq!(page["reviews"][0], queue::info(&db, ID).unwrap().unwrap());
    let next = queue::list(&db, page["next_cursor"].as_i64().unwrap(), 1, None).unwrap();
    assert!(next["next_cursor"].is_null());
    assert_eq!(next["reviews"][0]["request_id"], SECOND);
    db.execute("UPDATE reviews SET payload='invalid' WHERE id=?", [ID])
        .unwrap();
    drop(db);
    for route in [format!("/v1/reviews/{ID}"), "/v1/reviews".into()] {
        assert_eq!(
            call(&service, "GET", &route, Value::Null, TOKEN).await.0,
            500
        );
    }
}

#[test]
fn pause_priority_claim_and_cancel_during_retry() {
    use queue::Retry;
    let mut db = rusqlite::Connection::open_in_memory().unwrap();
    queue::init(&db).unwrap();
    for (pr, id) in [(1, ID), (2, SECOND)] {
        db.execute(
            "INSERT INTO reviews(id,repo,pr,payload,state) VALUES(?,42,?,?,'running')",
            rusqlite::params![id, pr, request().to_string()],
        )
        .unwrap();
    }
    assert!(!queue::requeue(&mut db, ID, Retry::Authentication).unwrap());
    assert!(!queue::requeue(&mut db, SECOND, Retry::Allowance).unwrap());
    assert_eq!(
        queue::info(&db, ID).unwrap().unwrap()["pause_reason"],
        "authentication"
    );
    assert!(!queue::claim(&db, ID).unwrap());
    db.execute("UPDATE reviews SET cancel=1 WHERE id=?", [SECOND])
        .unwrap();
    let (cancelled, rows) = queue::poll(&db).unwrap();
    assert_eq!(cancelled, [SECOND]);
    assert!(rows.is_empty());
    db.execute("UPDATE settings SET pause=NULL", []).unwrap();
    assert!(queue::claim(&db, ID).unwrap());
    queue::requeue(&mut db, ID, Retry::Allowance).unwrap();
    assert!(queue::poll(&db).unwrap().1.is_empty());
    db.execute("UPDATE settings SET pause_until=unixepoch()-1", [])
        .unwrap();
    assert_eq!(queue::poll(&db).unwrap().1.len(), 1);
    assert!(queue::claim(&db, ID).unwrap());
    db.execute("UPDATE reviews SET cancel=1 WHERE id=?", [ID])
        .unwrap();
    assert!(queue::requeue(&mut db, ID, Retry::Authentication).unwrap());
    let info = queue::info(&db, ID).unwrap().unwrap();
    assert_eq!(info["state"], "cancelled");
    assert!(info["pause_reason"].is_null());
}

#[tokio::test]
async fn subprocess_output_is_bounded_and_stderr_is_drained() {
    use tokio::process::Command;
    let run = |script: &'static str| async move {
        runner::output(Command::new("bash").args(["-c", script]), 5, 3).await
    };
    assert_eq!(
        run("head -c 200000 /dev/zero >&2; printf abc")
            .await
            .unwrap(),
        b"abc"
    );
    assert!(run("exec yes")
        .await
        .unwrap_err()
        .to_string()
        .contains("too large"));
    let error = run("echo 'Bearer fake' >&2; exit 1")
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("redacted") && !error.contains("fake"));
}
