use crate::Config;
use anyhow::{ensure, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use sha2::{Digest, Sha256};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};
use tokio::{process::Command, sync::Mutex};

const REFRESH_THRESHOLD: i64 = 48 * 3600;
const REFRESH_INTERVAL: Duration = Duration::from_secs(3600);

pub struct AuthSnapshot {
    pub token_hash: [u8; 32],
    pub access_exp: Option<i64>,
    stripped: serde_json::Value,
}

#[derive(Default)]
pub struct AuthManager {
    last_refresh: Mutex<Option<([u8; 32], Instant)>>,
}

impl AuthManager {
    /// Serialize refreshes. A rejected token is never returned for a retry.
    pub async fn prepare_container_auth(
        &self,
        cfg: &Config,
        rejected: Option<[u8; 32]>,
    ) -> Result<(PathBuf, [u8; 32])> {
        let mut last = self.last_refresh.lock().await;
        let host_auth = cfg.credential.join("auth.json");
        let mut snapshot = inspect_host_auth(&host_auth)?;
        let recent = last.is_some_and(|(token, at)| {
            token == snapshot.token_hash && at.elapsed() < REFRESH_INTERVAL
        });
        let refresh = match rejected {
            Some(token) => token == snapshot.token_hash,
            None => needs_refresh(&snapshot, crate::now(), REFRESH_THRESHOLD),
        };
        if refresh && !recent {
            *last = Some((snapshot.token_hash, Instant::now()));
            if let Err(error) = run_host_refresh(cfg).await {
                eprintln!("host auth refresh warning: {error:#}");
            }
            snapshot = inspect_host_auth(&host_auth)?;
        }
        ensure!(
            Some(snapshot.token_hash) != rejected,
            "host token unchanged after authentication failure"
        );
        ensure!(
            !needs_refresh(&snapshot, crate::now(), 60),
            "host token expired or about to expire"
        );
        Ok((
            snapshot.write_container_auth(&cfg.state_dir)?,
            snapshot.token_hash,
        ))
    }
}

pub fn needs_refresh(snapshot: &AuthSnapshot, now_secs: i64, threshold_secs: i64) -> bool {
    snapshot
        .access_exp
        .is_some_and(|exp| exp.saturating_sub(now_secs) <= threshold_secs)
}

pub fn inspect_host_auth(path: &Path) -> Result<AuthSnapshot> {
    const LOGIN_REQUIRED: &str =
        "dedicated ChatGPT login missing; run review-server login --config <server.toml>";
    crate::private(path).context(LOGIN_REQUIRED)?;
    ensure!(path.is_file(), "auth.json must be a regular file");
    let raw = fs::read(path).context("failed to read auth.json")?;
    let mut auth: serde_json::Value =
        serde_json::from_slice(&raw).context("invalid Codex login file")?;
    ensure!(
        auth["auth_mode"].as_str() == Some("chatgpt"),
        LOGIN_REQUIRED
    );
    let access = auth["tokens"]["access_token"]
        .as_str()
        .filter(|value| !value.is_empty())
        .context(LOGIN_REQUIRED)?;
    let refresh = auth["tokens"]["refresh_token"]
        .as_str()
        .filter(|value| !value.is_empty());
    ensure!(refresh.is_some(), LOGIN_REQUIRED);
    let token_hash: [u8; 32] = Sha256::digest(access.as_bytes()).into();
    let access_exp = decode_jwt_exp(access);
    // The CLI expects a string field even when the container may not refresh.
    auth["tokens"]["refresh_token"] = "".into();
    auth.as_object_mut()
        .context(LOGIN_REQUIRED)?
        .remove("OPENAI_API_KEY");
    Ok(AuthSnapshot {
        token_hash,
        access_exp,
        stripped: auth,
    })
}

impl AuthSnapshot {
    pub fn write_container_auth(&self, state_dir: &Path) -> Result<PathBuf> {
        let serialized = serde_json::to_vec(&self.stripped)?;
        let dest = state_dir.join("container-auth.json");
        if crate::private(&dest).is_ok() && fs::read(&dest)? == serialized {
            return Ok(dest);
        }
        let tmp = state_dir.join(format!("container-auth.json.tmp.{}", std::process::id()));
        fs::write(&tmp, &serialized)?;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
        fs::rename(&tmp, &dest)?;
        Ok(dest)
    }
}

fn host_codex(cfg: &Config, interactive: bool) -> Result<Command> {
    let mut cmd = Command::new("podman");
    cmd.kill_on_drop(true).args([
        "run",
        "--rm",
        "--pull=never",
        "--http-proxy=false",
        "--read-only",
        "--cap-drop=ALL",
        "--security-opt=no-new-privileges",
        "--tmpfs",
        "/tmp:rw,nosuid,nodev,size=64m,mode=1777",
        "--workdir",
        "/tmp",
    ]);
    if interactive {
        cmd.arg("-it");
    }
    if let Some(network) = &cfg.network {
        cmd.arg("--network").arg(network);
    }
    if let Some(proxy) = &cfg.proxy {
        cmd.arg("--env").arg(format!("HTTP_PROXY={proxy}"));
        cmd.arg("--env").arg(format!("HTTPS_PROXY={proxy}"));
    }
    let login = cfg
        .credential
        .to_str()
        .context("non UTF-8 credential path")?;
    cmd.args([
        "--env",
        "HOME=/tmp",
        "--env",
        "CODEX_HOME=/login",
        "--volume",
        &format!("{login}:/login:rw"),
        "--entrypoint=codex",
        &cfg.image,
        "-c",
        "cli_auth_credentials_store=\"file\"",
        "-c",
        "forced_login_method=\"chatgpt\"",
    ]);
    Ok(cmd)
}

pub async fn login(cfg: &Config) -> Result<()> {
    let status = host_codex(cfg, true)?
        .args(["login", "--device-auth"])
        .status()
        .await?;
    ensure!(status.success(), "Codex login failed: {status}");
    let path = cfg.credential.join("auth.json");
    ensure!(
        fs::symlink_metadata(&path)?.is_file(),
        "expected a regular auth.json file"
    );
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    inspect_host_auth(&path)?;
    Ok(())
}

async fn run_host_refresh(cfg: &Config) -> Result<()> {
    let mut cmd = host_codex(cfg, false)?;
    cmd.args([
        "exec",
        "--skip-git-repo-check",
        "--sandbox",
        "danger-full-access",
        "-m",
        &cfg.model,
        "Reply ONLY with OK.",
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    let status = tokio::time::timeout(Duration::from_secs(90), cmd.status()).await??;
    ensure!(status.success(), "host auth refresh failed: {status}");
    let host_auth = cfg.credential.join("auth.json");
    ensure!(
        fs::symlink_metadata(&host_auth)?.is_file(),
        "expected a regular auth.json file"
    );
    fs::set_permissions(&host_auth, fs::Permissions::from_mode(0o600))?;
    Ok(())
}

pub fn decode_jwt_exp(token: &str) -> Option<i64> {
    let mut parts = token.split('.');
    let _header = parts.next()?;
    let payload_b64 = parts.next()?;
    let _sig = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let decoded = URL_SAFE_NO_PAD
        .decode(payload_b64.trim_end_matches('='))
        .ok()?;
    let val: serde_json::Value = serde_json::from_slice(&decoded).ok()?;
    val.get("exp")?.as_i64()
}
