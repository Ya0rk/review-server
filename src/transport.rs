use crate::{private, Config};
use anyhow::{ensure, Context, Result};
use axum::serve::Listener;
use serde::Deserialize;
use std::{fs, io, net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};
use tokio::{
    net::{TcpListener, TcpStream},
    task::JoinSet,
    time::timeout,
};
use tokio_rustls::{
    rustls::{
        pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer},
        ServerConfig,
    },
    server::TlsStream,
    TlsAcceptor,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tls {
    pub cert_file: PathBuf,
    pub key_file: PathBuf,
    pub ca_file: Option<PathBuf>,
}

impl Tls {
    pub fn acceptor(&self) -> Result<TlsAcceptor> {
        private(&self.key_file)?;
        let certs =
            CertificateDer::pem_file_iter(&self.cert_file)?.collect::<Result<Vec<_>, _>>()?;
        let key = PrivateKeyDer::from_pem_file(&self.key_file)?;
        let config = ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .context("invalid TLS certificate or key")?;
        Ok(TlsAcceptor::from(Arc::new(config)))
    }
}

impl Config {
    pub fn endpoint(&self) -> Result<String> {
        let scheme = if self.tls.is_some() {
            "https"
        } else {
            ensure!(
                self.listen.ip().is_loopback(),
                "non-loopback listen requires [tls]"
            );
            "http"
        };
        if let Some(raw) = &self.endpoint {
            let url = reqwest::Url::parse(raw).context("invalid endpoint URL")?;
            let loopback = url.host_str().is_some_and(|host| {
                host == "localhost"
                    || host
                        .trim_matches(['[', ']'])
                        .parse::<std::net::IpAddr>()
                        .is_ok_and(|ip| ip.is_loopback())
            });
            ensure!(
                url.scheme() == scheme
                    && url.has_host()
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.query().is_none()
                    && url.fragment().is_none()
                    && url.path() == "/"
                    && (self.tls.is_some() || loopback),
                "endpoint must match the listener protocol; HTTP requires loopback"
            );
            return Ok(url.origin().ascii_serialization());
        }
        ensure!(
            !self.listen.ip().is_unspecified(),
            "set a concrete listen IP or specify endpoint"
        );
        Ok(format!("{scheme}://{}", self.listen))
    }

    pub fn client(&self) -> Result<reqwest::Client> {
        let mut builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(20))
            .no_proxy();
        if let Some(tls) = &self.tls {
            let root = tls.ca_file.as_ref().unwrap_or(&tls.cert_file);
            let cert = reqwest::Certificate::from_pem(&fs::read(root)?)?;
            builder = builder.tls_certs_only([cert]);
        }
        Ok(builder.build()?)
    }
}

pub struct TlsListener {
    tcp: TcpListener,
    acceptor: TlsAcceptor,
    pending: JoinSet<Option<(TlsStream<TcpStream>, SocketAddr)>>,
}

impl TlsListener {
    pub fn new(tcp: TcpListener, acceptor: TlsAcceptor) -> Self {
        Self {
            tcp,
            acceptor,
            pending: JoinSet::new(),
        }
    }
}

impl Listener for TlsListener {
    type Io = TlsStream<TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        // A stalled handshake must not block other requests or spawn unbounded tasks.
        loop {
            tokio::select! {
                result = self.pending.join_next(), if !self.pending.is_empty() => {
                    if let Some(Ok(Some(connection))) = result {
                        return connection;
                    }
                }
                (stream, peer) = Listener::accept(&mut self.tcp), if self.pending.len() < 64 => {
                    let acceptor = self.acceptor.clone();
                    self.pending.spawn(async move {
                        let tls = timeout(Duration::from_secs(5), acceptor.accept(stream)).await.ok()?.ok()?;
                        Some((tls, peer))
                    });
                }
            }
        }
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.tcp.local_addr()
    }
}
