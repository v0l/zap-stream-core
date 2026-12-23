use rustls::ClientConfig;
use rustls::pki_types::ServerName;
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::runtime::Handle;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;
use tracing::{info, warn};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlsPin {
    pub server_name: String,
    pub addr: SocketAddr,
}

pub struct TlsForwardRelay {
    port: u16,
    task: JoinHandle<()>,
}

impl TlsForwardRelay {
    pub fn start(
        handle: &Handle,
        pin: TlsPin,
        config: Arc<ClientConfig>,
        deadline: Duration,
    ) -> io::Result<Self> {
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        info!(
            "rtmps relay: host={} addr={} loopback={}",
            pin.server_name, pin.addr, port
        );
        let task = handle.spawn(run(listener, pin, config, deadline));
        Ok(Self { port, task })
    }

    pub fn port(&self) -> u16 {
        self.port
    }
}

impl Drop for TlsForwardRelay {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[derive(Debug)]
pub enum RelayError {
    ServerName(String),
    Dial(io::Error),
    Handshake(io::Error),
    Timeout(&'static str),
}

impl RelayError {
    pub fn step(&self) -> &'static str {
        match self {
            Self::ServerName(_) => "server_name",
            Self::Dial(_) => "dial",
            Self::Handshake(_) => "handshake",
            Self::Timeout(step) => step,
        }
    }
}

impl std::fmt::Display for RelayError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ServerName(name) => write!(f, "invalid tls server name {name}"),
            Self::Dial(e) => write!(f, "dial failed: {e}"),
            Self::Handshake(e) => write!(f, "tls handshake failed: {e}"),
            Self::Timeout(step) => write!(f, "{step} timed out"),
        }
    }
}

impl std::error::Error for RelayError {}

pub async fn connect_pinned(
    pin: &TlsPin,
    config: Arc<ClientConfig>,
    deadline: Duration,
) -> Result<tokio_rustls::client::TlsStream<TcpStream>, RelayError> {
    let name = ServerName::try_from(pin.server_name.clone())
        .map_err(|_| RelayError::ServerName(pin.server_name.clone()))?;
    let tcp = timeout(deadline, TcpStream::connect(pin.addr))
        .await
        .map_err(|_| RelayError::Timeout("dial"))?
        .map_err(RelayError::Dial)?;
    timeout(deadline, TlsConnector::from(config).connect(name, tcp))
        .await
        .map_err(|_| RelayError::Timeout("handshake"))?
        .map_err(RelayError::Handshake)
}

async fn run(
    listener: std::net::TcpListener,
    pin: TlsPin,
    config: Arc<ClientConfig>,
    deadline: Duration,
) {
    let local = {
        let listener = match TcpListener::from_std(listener) {
            Ok(l) => l,
            Err(e) => {
                warn!(
                    "rtmps relay: step=listen host={} cause={}",
                    pin.server_name, e
                );
                return;
            }
        };
        match timeout(deadline, listener.accept()).await {
            Ok(Ok((stream, _))) => stream,
            Ok(Err(e)) => {
                warn!(
                    "rtmps relay: step=accept host={} cause={}",
                    pin.server_name, e
                );
                return;
            }
            Err(_) => {
                warn!(
                    "rtmps relay: step=accept host={} cause=no connection within {:?}",
                    pin.server_name, deadline
                );
                return;
            }
        }
    };
    let mut local = local;
    let mut remote = match connect_pinned(&pin, config, deadline).await {
        Ok(s) => s,
        Err(e) => {
            warn!(
                "rtmps relay: step={} host={} addr={} cause={}",
                e.step(),
                pin.server_name,
                pin.addr,
                e
            );
            return;
        }
    };
    if let Err(e) = tokio::io::copy_bidirectional(&mut local, &mut remote).await {
        warn!(
            "rtmps relay: step=copy host={} cause={}",
            pin.server_name, e
        );
    }
}

pub fn default_client_config() -> Result<Arc<ClientConfig>, String> {
    static CONFIG: OnceLock<Result<Arc<ClientConfig>, String>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let mut roots = rustls::RootCertStore::empty();
            let loaded = rustls_native_certs::load_native_certs();
            let (added, _) = roots.add_parsable_certificates(loaded.certs);
            if added == 0 {
                return Err(format!(
                    "no native root certificates loaded ({} errors)",
                    loaded.errors.len()
                ));
            }
            Ok(Arc::new(client_config_with_roots(roots)))
        })
        .clone()
}

pub fn client_config_with_roots(roots: rustls::RootCertStore) -> ClientConfig {
    ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .expect("ring provider supports the default protocol versions")
        .with_root_certificates(roots)
        .with_no_client_auth()
}
