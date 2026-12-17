mod api;
mod auth;
mod queue;
mod runner;
mod tar;
#[cfg(test)]
#[path = "../tests/unit/mod.rs"]
mod tests;
mod tool;
mod transport;

use anyhow::{ensure, Context, Result};
use clap::{Parser, Subcommand};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    net::SocketAddr,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::{net::TcpListener, sync::Mutex};
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    listen: SocketAddr,
    endpoint: Option<String>,
    tls: Option<transport::Tls>,
    #[serde(default = "default_token_file")]
    token_file: PathBuf,
    #[serde(default = "default_state_dir")]
    state_dir: PathBuf,
    log_dir: Option<PathBuf>,
    repositories: BTreeMap<String, String>,
    #[serde(default)]
    mirrors: BTreeMap<String, PathBuf>,
    #[serde(default = "default_instance")]
    instance: String,
    image: String,
    model: String,
    review_tool: tool::ReviewTool,
    network: Option<String>,
    proxy: Option<String>,
    #[serde(default = "default_credential")]
    credential: PathBuf,
    #[serde(default = "default_job_limit")]
    job_limit: usize,
    #[serde(default = "default_queue_limit")]
    queue_limit: i64,
    #[serde(default = "default_timeout")]
    timeout_seconds: u64,
}

fn default_token_file() -> PathBuf {
    "bearer".into()
}
fn default_state_dir() -> PathBuf {
    "state".into()
}
fn default_credential() -> PathBuf {
    "login".into()
}
fn default_instance() -> String {
    "pr-review".into()
}
fn default_job_limit() -> usize {
    1
}
fn default_queue_limit() -> i64 {
    20
}
fn default_timeout() -> u64 {
    3600
}

impl Config {
    fn load(path: &Path) -> Result<Self> {
        let text = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        let mut cfg: Self =
            toml::from_str(&text).with_context(|| format!("parse {}", path.display()))?;
        let dir = fs::canonicalize(path)?
            .parent()
            .context("missing config directory")?
            .to_owned();
        let resolve = |path: &mut PathBuf| {
            *path = dir.join(&*path);
        };
        resolve(&mut cfg.token_file);
        resolve(&mut cfg.state_dir);
        resolve(&mut cfg.credential);
        resolve(&mut cfg.review_tool.directory);
        for path in cfg
            .log_dir
            .iter_mut()
            .chain(&mut cfg.review_tool.guidelines_dir)
            .chain(cfg.mirrors.values_mut())
        {
            resolve(path);
        }
        if let Some(tls) = &mut cfg.tls {
            resolve(&mut tls.cert_file);
            resolve(&mut tls.key_file);
            if let Some(ca) = &mut tls.ca_file {
                resolve(ca);
            }
        }
        Ok(cfg)
    }
}

#[derive(Clone)]
pub struct App {
    config: Arc<Config>,
    db: Arc<Mutex<rusqlite::Connection>>,
    auth: Arc<auth::AuthManager>,
    token_hash: [u8; 32],
}
fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}
fn private(path: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(path)?;
    ensure!(
        !meta.is_symlink() && meta.mode() & 0o077 == 0,
        "{} must be private",
        path.display()
    );
    Ok(())
}
fn word(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 120
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-._".contains(&byte))
}
fn valid_config(cfg: &Config) -> Result<()> {
    cfg.review_tool.validate()?;
    let local_image_id =
        cfg.image.len() == 64 && cfg.image.bytes().all(|byte| byte.is_ascii_hexdigit());
    let registry_image_digest = cfg
        .image
        .rsplit_once("@sha256:")
        .is_some_and(|(_, digest)| {
            digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
        });
    ensure!(
        local_image_id || registry_image_digest,
        "image must be pinned by registry digest or use a full local image ID"
    );
    ensure!(
        cfg.model != "REPLACE_WITH_MODEL"
            && cfg.model.len() <= 120
            && cfg.model.split(['/', ':']).all(word)
            && word(&cfg.instance),
        "invalid model/instance"
    );
    if let Some(network) = &cfg.network {
        ensure!(
            word(network)
                && !network.eq_ignore_ascii_case("host")
                && !network.eq_ignore_ascii_case("none"),
            "invalid network (host/none not allowed)"
        );
    }
    ensure!(
        (1..=1000).contains(&cfg.job_limit)
            && (1..=1000).contains(&cfg.queue_limit)
            && (1..=14400).contains(&cfg.timeout_seconds),
        "invalid resource limits"
    );
    ensure!(
        cfg.state_dir.is_absolute()
            && cfg.credential.is_absolute()
            && !cfg.state_dir.to_string_lossy().contains(':')
            && !cfg.credential.to_string_lossy().contains(':'),
        "unsafe state/credential path"
    );
    if let Some(log_dir) = &cfg.log_dir {
        ensure!(
            log_dir.is_absolute() && !log_dir.to_string_lossy().contains(':'),
            "unsafe log_dir path"
        );
    }
    cfg.endpoint()?;
    ensure!(
        !cfg.repositories.is_empty()
            && cfg.repositories.iter().all(|(id, repo)| {
                id.parse::<i64>()
                    .is_ok_and(|n| n > 0 && n.to_string() == *id)
                    && queue::repo(repo)
            }),
        "configure [repositories] as numeric GitHub ID -> OWNER/REPO"
    );
    private(&cfg.credential)?;
    for (repository, mirror) in &cfg.mirrors {
        ensure!(
            queue::repo(repository)
                && mirror.is_absolute()
                && mirror.join("objects").is_dir()
                && mirror.join("HEAD").is_file()
                && fs::canonicalize(mirror)? == *mirror
                && fs::metadata(mirror)?.mode() & 0o022 == 0,
            "invalid trusted bare mirror for {repository}"
        );
    }
    if let Some(raw_proxy) = &cfg.proxy {
        let proxy = reqwest::Url::parse(raw_proxy).context("invalid subscription proxy URL")?;
        ensure!(
            proxy.scheme() == "http"
                && proxy.has_host()
                && proxy.username().is_empty()
                && proxy.password().is_none()
                && proxy.path() == "/"
                && proxy.query().is_none()
                && proxy.fragment().is_none(),
            "invalid optional egress proxy URL"
        );
    }
    ensure!(
        cfg.credential.is_dir(),
        "credential must be the dedicated login directory"
    );
    Ok(())
}
#[derive(Parser)]
struct Args {
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Action,
}
#[derive(Subcommand)]
enum Action {
    /// Sign in to Codex on the review host using the configured image.
    Login,
    Serve,
    Status {
        id: Option<Uuid>,
    },
    Cancel {
        id: Uuid,
    },
    Resume,
}
async fn shutdown() {
    let mut term =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).unwrap();
    tokio::select! {_=tokio::signal::ctrl_c()=>{},_=term.recv()=>{}}
}
#[tokio::main]
async fn main() -> Result<()> {
    tokio_rustls::rustls::crypto::ring::default_provider()
        .install_default()
        .expect("install rustls provider");
    let args = Args::parse();
    let config = Config::load(&args.config.context("--config is required")?)?;
    private(&config.token_file)?;
    let token = fs::read_to_string(&config.token_file)?;
    let token = token.trim();
    ensure!(
        token.len() >= 32 && token.bytes().all(|b| b.is_ascii_graphic()),
        "invalid API bearer"
    );
    if !matches!(args.command, Action::Serve | Action::Login) {
        let endpoint = config.endpoint()?;
        let (method, path) = match args.command {
            Action::Status { id: None } => (reqwest::Method::GET, "/v1/status".into()),
            Action::Status { id: Some(id) } => (reqwest::Method::GET, format!("/v1/reviews/{id}")),
            Action::Cancel { id } => (reqwest::Method::POST, format!("/v1/reviews/{id}/cancel")),
            Action::Resume => (reqwest::Method::POST, "/v1/resume".into()),
            Action::Serve | Action::Login => unreachable!(),
        };
        let response = config
            .client()?
            .request(method, format!("{endpoint}{path}"))
            .bearer_auth(token)
            .send()
            .await?
            .error_for_status()?;
        println!("{}", response.text().await?);
        return Ok(());
    }
    if matches!(args.command, Action::Login) && !config.credential.exists() {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&config.credential)?;
    }
    valid_config(&config)?;
    fs::create_dir_all(&config.state_dir)?;
    fs::set_permissions(&config.state_dir, fs::Permissions::from_mode(0o700))?;
    if let Some(log_dir) = &config.log_dir {
        fs::create_dir_all(log_dir)?;
    }
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(config.state_dir.join("lock"))?;
    lock.try_lock()
        .context("another server holds the state directory")?;
    let image_cli = runner::verify(&config).await?;
    if matches!(args.command, Action::Login) {
        return auth::login(&config).await;
    }
    auth::inspect_host_auth(&config.credential.join("auth.json"))?;
    let tls = config
        .tls
        .as_ref()
        .map(transport::Tls::acceptor)
        .transpose()?;
    let tcp = TcpListener::bind(config.listen).await?;
    let db = rusqlite::Connection::open(config.state_dir.join("queue.sqlite"))?;
    queue::init(&db)?;
    let app = App {
        config: Arc::new(config),
        db: Arc::new(Mutex::new(db)),
        auth: Arc::default(),
        token_hash: Sha256::digest(token).into(),
    };
    runner::cleanup(&app, true).await?;
    eprintln!(
        "review-server listening on {}://{}: auth=subscription, image={}, codex={}",
        if tls.is_some() { "https" } else { "http" },
        app.config.listen,
        app.config.image,
        image_cli
    );
    let mut worker = tokio::spawn(runner::schedule(app.clone()));
    let router = api::router(app.clone());
    let service = async move {
        match tls {
            Some(acceptor) => {
                axum::serve(transport::TlsListener::new(tcp, acceptor), router)
                    .with_graceful_shutdown(shutdown())
                    .await
            }
            None => {
                axum::serve(tcp, router)
                    .with_graceful_shutdown(shutdown())
                    .await
            }
        }
    };
    tokio::select! {result=service=>result?,result=&mut worker=>return result?};
    worker.abort();
    let _ = worker.await;
    runner::cleanup(&app, false).await?;
    Ok(())
}
