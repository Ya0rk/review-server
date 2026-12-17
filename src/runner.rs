use crate::{
    queue::{self, Retry},
    tar, App, Config,
};
use anyhow::{bail, ensure, Context, Result};
use rusqlite::{params, OptionalExtension};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, path::Path, process::Stdio, time::Duration};
use tokio::{io::AsyncReadExt, process::Command, task::JoinSet};

const CAPTURE_LIMIT: usize = 4;
const STDERR_LOG_LIMIT: usize = 4096;
pub const REPORT_LIMIT: usize = 2 * 1024 * 1024;
const LOG_LIMIT: usize = 32 * 1024 * 1024;
const TAR_OVERHEAD: usize = 64 * 1024;
const LAUNCH_STAGGER: Duration = Duration::from_secs(2);

fn sanitize_stderr(raw: &[u8]) -> String {
    let truncated = raw.len() > STDERR_LOG_LIMIT;
    let slice = &raw[..raw.len().min(STDERR_LOG_LIMIT)];
    let text = String::from_utf8_lossy(slice);
    let mut cleaned = String::with_capacity(text.len());
    for line in text.lines() {
        let lower = line.to_ascii_lowercase();
        if lower.contains("bearer ")
            || lower.contains("access_token")
            || lower.contains("refresh_token")
            || lower.contains("authorization:")
        {
            cleaned.push_str("[redacted line]\n");
        } else {
            cleaned.push_str(line);
            cleaned.push('\n');
        }
    }
    let trimmed = cleaned.trim();
    if truncated {
        format!("{trimmed} ... (truncated)")
    } else {
        trimmed.to_owned()
    }
}

pub(crate) async fn output(command: &mut Command, seconds: u64, limit: usize) -> Result<Vec<u8>> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut stdout = child
        .stdout
        .take()
        .context("missing stdout")?
        .take(limit as u64 + 1);
    let mut stderr = child.stderr.take().context("missing stderr")?;
    let mut bytes = Vec::new();
    let mut errors = Vec::new();
    let read = async {
        stdout.read_to_end(&mut bytes).await?;
        if bytes.len() > limit {
            return Err(std::io::Error::other("subprocess output too large"));
        }
        Ok(())
    };
    // Keep draining stderr so a verbose subprocess cannot block on a full pipe.
    let drain = async {
        (&mut stderr)
            .take(STDERR_LOG_LIMIT as u64 + 1)
            .read_to_end(&mut errors)
            .await?;
        tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await
    };
    let (_, _, status) = tokio::time::timeout(Duration::from_secs(seconds), async {
        tokio::try_join!(read, drain, child.wait())
    })
    .await??;
    if !status.success() {
        let program = command.as_std().get_program().to_string_lossy();
        bail!("{program} failed ({status}): {}", sanitize_stderr(&errors));
    }
    Ok(bytes)
}

async fn pod_timeout(args: &[&str], seconds: u64) -> Result<String> {
    let bytes = output(Command::new("podman").args(args), seconds, 1024 * 1024).await?;
    Ok(String::from_utf8(bytes)?)
}
async fn pod(args: &[&str]) -> Result<String> {
    pod_timeout(args, 60).await
}
async fn copy_archive(src: &str, limit: usize) -> Result<Vec<u8>> {
    output(
        Command::new("podman").args(["cp", src, "-"]),
        60,
        limit + TAR_OVERHEAD,
    )
    .await
}
fn path(value: &Path) -> Result<&str> {
    value.to_str().context("non UTF-8 path")
}
fn container(id: &str) -> String {
    format!("aster-review-{id}")
}
pub async fn verify(config: &Config) -> Result<String> {
    ensure!(
        pod(&["info", "--format", "{{.Host.Security.Rootless}} "])
            .await?
            .trim()
            == "true",
        "rootless Podman required"
    );
    if let Some(network) = &config.network {
        let info = pod(&[
            "network",
            "inspect",
            network,
            "--format",
            "{{.Driver}} {{.Internal}}",
        ])
        .await?;
        let parts: Vec<_> = info.split_whitespace().collect();
        ensure!(
            parts.first().copied() == Some("bridge"),
            "review network must be a Podman bridge"
        );
        if parts.get(1).copied() == Some("true") {
            ensure!(
                config.proxy.is_some(),
                "internal Podman bridge requires proxy to be configured"
            );
        }
    }
    let image_cli = pod(&[
        "run", "--rm", "--pull=never", "--network=none", "--read-only", "--cap-drop=ALL",
        "--security-opt=no-new-privileges", "--tmpfs", "/work:rw,nosuid,nodev,size=32m",
        "--env", "HOME=/work/home", "--env", "CODEX_HOME=/work/codex", "--entrypoint=bash",
        &config.image, "-ec", include_str!("../runtime/check_image.sh"),
    ]).await.context("review image preflight failed: check bundled codex --version, codex exec --help, git, jq and Python 3.11+")?;
    let image_cli = image_cli.trim();
    ensure!(
        !image_cli.is_empty() && image_cli.len() <= 256 && !image_cli.chars().any(char::is_control),
        "unexpected output from image's codex --version"
    );
    Ok(image_cli.to_owned())
}
async fn capture(app: &App, req: &queue::Request) -> Result<String> {
    let id = req.request_id.to_string();
    let mirror = |repository: &str| {
        app.config
            .mirrors
            .get(repository)
            .map(|dir| path(dir))
            .transpose()
            .map(|dir| dir.unwrap_or(""))
    };
    let mut command = Command::new("timeout");
    if let Some(proxy) = app.config.proxy.as_deref() {
        for key in ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"] {
            command.env(key, proxy);
        }
    }
    command.args([
        "--kill-after=5",
        "600",
        "bash",
        "-c",
        include_str!("../runtime/capture.sh"),
        "capture",
        path(&app.config.state_dir)?,
        &id,
        &req.repository,
        &req.head_repository,
        &req.target_sha,
        &req.head_sha,
        mirror(&req.repository)?,
        mirror(&req.head_repository)?,
    ]);
    let text = String::from_utf8(output(&mut command, 615, 256).await?)?;
    let base = text.trim();
    ensure!(queue::sha(base), "capture failed");
    Ok(base.to_owned())
}
async fn launch(app: &App, req: &queue::Request, base: &str, container_auth: &Path) -> Result<()> {
    let cfg = &app.config;
    let id = req.request_id.to_string();
    let name = container(&id);
    let bundle = format!(
        "{}:/snapshot.bundle:ro",
        path(&cfg.state_dir.join(format!("{id}.bundle")))?
    );
    let login = format!("{}:/run/review-login/auth.json:ro", path(container_auth)?);
    let mounts = cfg.review_tool.mounts()?;
    let mut args = vec!["create"];
    for mount in &mounts {
        args.extend(["--volume", mount.as_str()]);
    }
    if let Some(network) = &cfg.network {
        args.extend(["--network", network.as_str()]);
    }
    let http_proxy_env = cfg.proxy.as_ref().map(|p| format!("HTTP_PROXY={p}"));
    let https_proxy_env = cfg.proxy.as_ref().map(|p| format!("HTTPS_PROXY={p}"));
    if let (Some(http), Some(https)) = (&http_proxy_env, &https_proxy_env) {
        args.extend(["--env", http.as_str(), "--env", https.as_str()]);
    }
    let options = [
        "--name",
        &name,
        "--label",
        &format!("aster.review={}", cfg.instance),
        "--pull=never",
        "--http-proxy=false",
        "--env",
        &format!("REVIEW_MODEL={}", cfg.model),
        "--cap-drop=ALL",
        "--read-only",
        "--volume",
        "/work",
        "--security-opt=no-new-privileges",
        "--cpus=2",
        "--memory=4g",
        "--pids-limit=256",
        "--log-driver=none",
        "--tmpfs",
        "/tmp:rw,nosuid,nodev,size=512m",
        "--volume",
        &bundle,
        "--volume",
        &login,
        "--entrypoint=bash",
        &cfg.image,
        "-c",
        concat!(
            include_str!("../runtime/checkout.sh"),
            "\n",
            include_str!("../runtime/job.sh")
        ),
        "review",
        &req.head_sha,
        &req.target_sha,
        base,
        &cfg.review_tool.entrypoint,
    ];
    args.extend(options);
    pod(&args).await?;
    pod(&["start", &name]).await?;
    Ok(())
}
async fn collect(app: &App, req: &queue::Request, base: &str) -> Result<String> {
    let id = req.request_id.to_string();
    let name = container(&id);
    let src = format!("{name}:/work/result/review.md");
    let archive = copy_archive(&src, REPORT_LIMIT).await?;
    let bytes = tar::extract_single_file(&archive, "review.md", REPORT_LIMIT, true)?;
    let report = std::str::from_utf8(bytes).context("review report is not valid UTF-8")?;
    validate(report, &req.head_sha, base)?;
    let tmp = app.config.state_dir.join(format!("{id}.tmp"));
    std::fs::write(&tmp, report)?;
    std::fs::rename(tmp, app.config.state_dir.join(format!("{id}.md")))?;
    Ok(hex::encode(Sha256::digest(report.as_bytes())))
}
pub fn validate(report: &str, head: &str, base: &str) -> Result<()> {
    ensure!(
        report.len() <= REPORT_LIMIT && !report.contains('\0'),
        "invalid report"
    );
    let (front, body) = report
        .strip_prefix("---\n")
        .and_then(|text| text.split_once("\n---\n"))
        .context("report header missing")?;
    for (key, expected) in [("head: ", head), ("base: ", base)] {
        let mut vals = front.lines().filter_map(|line| line.strip_prefix(key));
        ensure!(
            vals.next()
                .is_some_and(|val| val.len() >= 7 && expected.starts_with(val))
                && vals.next().is_none(),
            "report snapshot mismatch"
        );
    }
    ensure!(
        front.lines().any(|line| line == "mode: diff")
            && body.trim_start().starts_with("# Summary\n")
            && !body.contains("<!-- SUMMARY -->")
            && body
                .trim_start()
                .lines()
                .skip(1)
                .take_while(|line| !line.starts_with("## "))
                .any(|line| !line.trim().is_empty()),
        "missing review summary"
    );
    Ok(())
}
async fn save_log(app: &App, name: &str) -> Result<()> {
    let Some(log_dir) = &app.config.log_dir else {
        return Ok(());
    };
    let Some(id) = name.strip_prefix("aster-review-") else {
        return Ok(());
    };
    let src = format!("{name}:/work/agent.log");
    let archive = copy_archive(&src, LOG_LIMIT).await?;
    let bytes = tar::extract_single_file(&archive, "agent.log", LOG_LIMIT, false)?;
    let tmp = log_dir.join(format!("{id}.log.tmp"));
    let dest = log_dir.join(format!("{id}.log"));
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    std::fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(&tmp)?
        .write_all(bytes)?;
    std::fs::rename(tmp, dest)?;
    Ok(())
}

async fn owned_containers(app: &App) -> Result<String> {
    pod(&[
        "ps",
        "-a",
        "--filter",
        &format!("label=aster.review={}", app.config.instance),
        "--format",
        "{{.Names}}",
    ])
    .await
}

async fn remove_owned(app: &App, name: &str) -> Result<()> {
    if let Err(err) = save_log(app, name).await {
        eprintln!("container={name} log_save_warning={err}");
    }
    pod(&["rm", "-f", "-v", name]).await?;
    Ok(())
}

async fn cleanup_failed_job(app: &App, name: &str) -> Result<()> {
    if !owned_containers(app).await?.lines().any(|n| n == name) {
        return Ok(());
    }
    if let Err(err) = remove_owned(app, name).await {
        let status = pod(&["inspect", "--format", "{{.State.Status}}", name])
            .await
            .with_context(|| format!("could not verify state after removal failed: {err:#}"))?;
        let status = status.trim();
        if !matches!(status, "exited" | "stopped") {
            return Err(err).with_context(|| format!("container state={status}"));
        }
        eprintln!("container={name} state={status} cleanup_warning={err:#}");
    }
    Ok(())
}

pub(crate) fn remove_bundle(state_dir: &Path, id: &str) {
    if uuid::Uuid::parse_str(id).is_err() {
        return;
    }
    if let Err(err) = std::fs::remove_file(state_dir.join(format!("{id}.bundle"))) {
        if err.kind() != std::io::ErrorKind::NotFound {
            eprintln!("request={id} bundle_remove_warning={err}");
        }
    }
}

async fn requeue(app: &App, id: &str, reason: Retry) -> Result<()> {
    if queue::requeue(&mut *app.db.lock().await, id, reason)? {
        remove_bundle(&app.config.state_dir, id);
    }
    Ok(())
}

async fn wait_for_job(app: &App, id: &str, name: &str, seconds: u64) -> Result<Option<i32>> {
    let args = ["wait", "--interval", "1s", name];
    let wait = pod_timeout(&args, seconds);
    tokio::pin!(wait);
    let mut poll = tokio::time::interval(Duration::from_secs(2));
    loop {
        tokio::select! {
            code = &mut wait => return Ok(Some(code?.trim().parse()?)),
            _ = poll.tick() => {
                let cancelled: bool = app.db.lock().await.query_row(
                    "SELECT cancel FROM reviews WHERE id=?", [id], |row| row.get(0),
                )?;
                if cancelled { return Ok(None); }
            }
        }
    }
}

async fn work(app: &App, req: &queue::Request, row: queue::Pending) -> Result<()> {
    let id = &row.id;
    let name = container(id);
    if row.state == "capturing" {
        let base = capture(app, req).await?;
        let changed = app.db.lock().await.execute(
            "UPDATE reviews SET base=?,state='queued',updated=unixepoch() WHERE id=? AND state='capturing' AND cancel=0",
            params![base, id],
        )?;
        if changed == 0 {
            remove_bundle(&app.config.state_dir, id);
        }
        return Ok(());
    }
    let base = row.base.context("missing snapshot")?;
    let mut timeout = app.config.timeout_seconds;
    let mut token_hash = None;
    let mut exit = None;
    if row.state == "running" {
        // After a crash, attach only to a container owned by this instance.
        if !owned_containers(app).await?.lines().any(|n| n == name) {
            return requeue(app, id, Retry::Interrupted).await;
        }
        let status = pod(&[
            "inspect",
            "--format",
            "{{.State.Status}} {{.State.ExitCode}}",
            &name,
        ])
        .await?;
        if let Some(code) = status.trim().strip_prefix("exited ") {
            exit = Some(code.parse()?);
        } else if status.starts_with("running ") {
            timeout = timeout.saturating_sub((crate::now() - row.updated).max(0) as u64);
        } else {
            remove_owned(app, &name).await?;
            return requeue(app, id, Retry::Interrupted).await;
        }
    } else {
        if !queue::claim(&*app.db.lock().await, id)? {
            return Ok(());
        }
        let (login, hash) = match app.auth.prepare_container_auth(&app.config, None).await {
            Ok(auth) => auth,
            Err(err) => {
                eprintln!("request={id} auth preparation failed: {err:#}");
                return requeue(app, id, Retry::Authentication).await;
            }
        };
        let blocked: bool = app.db.lock().await.query_row(
            "SELECT cancel OR (SELECT pause FROM settings) IS NOT NULL FROM reviews WHERE id=?",
            [id],
            |row| row.get(0),
        )?;
        if blocked {
            return requeue(app, id, Retry::Interrupted).await;
        }
        launch(app, req, &base, &login).await?;
        token_hash = Some(hash);
    }
    if exit.is_none() {
        ensure!(timeout > 0, "job timed out");
        exit = wait_for_job(app, id, &name, timeout).await?;
    }
    if exit == Some(0) {
        let digest = collect(app, req, &base).await?;
        app.db.lock().await.execute(
            "UPDATE reviews SET state=CASE WHEN cancel THEN 'cancelled' ELSE 'succeeded' END,
             error=NULL,digest=?,updated=unixepoch() WHERE id=?",
            params![digest, id],
        )?;
        remove_bundle(&app.config.state_dir, id);
        return remove_owned(app, &name).await;
    }
    remove_owned(app, &name).await?;
    let reason = match exit {
        None => Retry::Interrupted,
        Some(75) => Retry::Allowance,
        Some(77) if !row.auth_retried && token_hash.is_some() => {
            match app
                .auth
                .prepare_container_auth(&app.config, token_hash)
                .await
            {
                Ok(_) => Retry::AuthRecovered,
                Err(err) => {
                    eprintln!("request={id} auth recovery failed: {err:#}");
                    Retry::Authentication
                }
            }
        }
        Some(77) => Retry::Authentication,
        Some(code) => bail!("job exited with code {code}"),
    };
    requeue(app, id, reason).await
}

pub(crate) async fn run_task(app: App, row: queue::Pending) {
    let id = row.id.clone();
    let capturing = row.state == "capturing";
    let (error, detail) = match serde_json::from_str::<queue::Request>(&row.payload) {
        Ok(req) if req.request_id.to_string() == id && req.valid(&app.config.repositories) => {
            let Err(err) = work(&app, &req, row).await else {
                return;
            };
            let error = if capturing {
                "capture_failed"
            } else {
                "execution_failed"
            };
            (error, err)
        }
        _ => ("invalid_payload", anyhow::anyhow!("invalid stored request")),
    };
    eprintln!("request={id} error={error} detail={detail:#}");
    if !capturing {
        let name = container(&id);
        // Keep the scheduler slot until the container is gone or confirmed stopped.
        let mut delay = 5;
        while let Err(err) = cleanup_failed_job(&app, &name).await {
            eprintln!("request={id} cleanup_warning={err:#} retry_in={delay}s");
            tokio::time::sleep(Duration::from_secs(delay)).await;
            delay = (delay * 2).min(60);
        }
    }
    let update = app.db.lock().await.execute(
        "UPDATE reviews SET state=CASE WHEN cancel THEN 'cancelled' ELSE 'failed' END,
         error=?,updated=unixepoch() WHERE id=? AND state IN ('capturing','queued','running')",
        params![error, id],
    );
    if let Err(err) = update {
        eprintln!("request={id} storage error: {err}");
    } else {
        remove_bundle(&app.config.state_dir, &id);
    }
}

pub async fn schedule(app: App) -> Result<()> {
    let mut active = HashMap::new();
    let mut tasks = JoinSet::new();
    let mut sweep_at = 0;
    let mut last_launch: Option<std::time::Instant> = None;
    loop {
        while let Some(done) = tasks.try_join_next_with_id() {
            let task_id = match done {
                Ok((id, ())) => id,
                Err(err) => {
                    eprintln!("scheduler task join error: {err}");
                    err.id()
                }
            };
            active.retain(|_, (task, _)| *task != task_id);
        }
        let polled = queue::poll(&*app.db.lock().await);
        match polled {
            Ok((cancelled, rows)) => {
                for id in cancelled {
                    remove_bundle(&app.config.state_dir, &id);
                }
                let mut captures = active.values().filter(|(_, capture)| *capture).count();
                for row in rows {
                    if active.contains_key(&row.id) {
                        continue;
                    }
                    let capturing = row.state == "capturing";
                    if capturing {
                        if captures >= CAPTURE_LIMIT {
                            continue;
                        }
                        captures += 1;
                    } else if row.state == "queued" {
                        if active.len() - captures >= app.config.job_limit
                            || last_launch.is_some_and(|t| t.elapsed() < LAUNCH_STAGGER)
                        {
                            continue;
                        }
                        last_launch = Some(std::time::Instant::now());
                    }
                    let id = row.id.clone();
                    let task = tasks.spawn(run_task(app.clone(), row));
                    active.insert(id, (task.id(), capturing));
                }
            }
            Err(err) => eprintln!("scheduler poll error: {err:#}"),
        }
        if crate::now() >= sweep_at {
            match prune(&app).await {
                Ok(()) => sweep_at = crate::now() + 3600,
                Err(err) => {
                    eprintln!("prune error: {err:#}");
                    sweep_at = crate::now() + 300;
                }
            }
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

pub(crate) async fn prune(app: &App) -> Result<()> {
    let app = app.clone();
    tokio::task::spawn_blocking(move || {
        // Check only artifacts that still exist. Never hold the DB lock across filesystem I/O.
        for entry in std::fs::read_dir(&app.config.state_dir)? {
            let file = entry?.path();
            let Some(ext @ ("md" | "bundle")) = file.extension().and_then(|s| s.to_str()) else { continue };
            let Some(id) = file.file_stem().and_then(|s| s.to_str()) else { continue };
            if uuid::Uuid::parse_str(id).is_err() { continue; }
            let expired: bool = app.db.blocking_lock().prepare_cached(
                "SELECT state IN ('succeeded','failed','cancelled') AND (? OR updated<unixepoch()-2592000) FROM reviews WHERE id=?",
            )?.query_row(params![ext == "bundle", id], |row| row.get(0)).optional()?.unwrap_or(false);
            if expired {
                if let Err(err) = std::fs::remove_file(file) {
                    if err.kind() != std::io::ErrorKind::NotFound { return Err(err.into()); }
                }
            }
        }
        app.db.blocking_lock().execute(
            "DELETE FROM reviews INDEXED BY reviews_updated
             WHERE updated<unixepoch()-7776000 AND state IN ('succeeded','failed','cancelled')", [],
        )?;
        Ok(())
    }).await?
}

pub async fn cleanup(app: &App, only_orphans: bool) -> Result<()> {
    for name in owned_containers(app).await?.lines() {
        let Some(id) = name.strip_prefix("aster-review-") else {
            continue;
        };
        let running: bool = app.db.lock().await.query_row(
            "SELECT EXISTS(SELECT 1 FROM reviews WHERE id=? AND state='running')",
            [id],
            |row| row.get(0),
        )?;
        if running
            && (only_orphans
                || pod(&[
                    "inspect",
                    "--format",
                    "{{.State.Status}} {{.State.ExitCode}}",
                    name,
                ])
                .await?
                .trim()
                    == "exited 0")
        {
            continue;
        }
        remove_owned(app, name).await?;
    }
    Ok(())
}
