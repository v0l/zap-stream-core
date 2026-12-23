use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use rustls::{RootCertStore, ServerConfig};
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;
use zap_stream_core::forward_relay::{
    RelayError, TlsForwardRelay, TlsPin, client_config_with_roots, connect_pinned,
};
use zap_stream_core::forward_target::ForwardTarget;

const NAME: &str = "relay.test";
const DEADLINE: Duration = Duration::from_secs(5);

struct RequireSni {
    expected: &'static str,
    key: Arc<CertifiedKey>,
}

impl std::fmt::Debug for RequireSni {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "RequireSni({})", self.expected)
    }
}

impl ResolvesServerCert for RequireSni {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        (hello.server_name() == Some(self.expected)).then(|| self.key.clone())
    }
}

struct Issued {
    der: CertificateDer<'static>,
    key: Arc<CertifiedKey>,
}

fn issue(name: &str) -> Issued {
    let cert = rcgen::generate_simple_self_signed(vec![name.to_string()]).unwrap();
    let der = cert.cert.der().clone();
    let key_der = PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der());
    let signing = rustls::crypto::ring::default_provider()
        .key_provider
        .load_private_key(key_der.into())
        .unwrap();
    Issued {
        der: der.clone(),
        key: Arc::new(CertifiedKey::new(vec![der], signing)),
    }
}

fn client_config(trusted: &Issued) -> Arc<rustls::ClientConfig> {
    let mut roots = RootCertStore::empty();
    roots.add(trusted.der.clone()).unwrap();
    Arc::new(client_config_with_roots(roots))
}

async fn tls_echo_server(cert_for: &str) -> (Issued, SocketAddr) {
    let issued = issue(cert_for);
    let resolver = RequireSni {
        expected: NAME,
        key: issued.key.clone(),
    };
    let config =
        ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(resolver));
    let acceptor = TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(tcp).await else {
                    return;
                };
                let mut buf = [0u8; 64];
                while let Ok(n) = tls.read(&mut buf).await {
                    if n == 0 {
                        return;
                    }
                    let upper = buf[..n].to_ascii_uppercase();
                    if tls.write_all(&upper).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    (issued, addr)
}

fn pin(server_name: &str, addr: SocketAddr) -> TlsPin {
    TlsPin {
        server_name: server_name.to_string(),
        addr,
    }
}

#[tokio::test]
async fn relay_reaches_a_server_that_requires_the_original_name_as_sni() {
    let (issued, addr) = tls_echo_server(NAME).await;
    let relay = TlsForwardRelay::start(
        &tokio::runtime::Handle::current(),
        pin(NAME, addr),
        client_config(&issued),
        DEADLINE,
    )
    .unwrap();
    let mut local = TcpStream::connect((Ipv4Addr::LOCALHOST, relay.port()))
        .await
        .unwrap();
    local.write_all(b"ping").await.unwrap();
    let mut reply = [0u8; 4];
    tokio::time::timeout(DEADLINE, local.read_exact(&mut reply))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&reply, b"PING");
}

#[tokio::test]
async fn handshake_without_the_server_name_is_rejected() {
    let (issued, addr) = tls_echo_server(NAME).await;
    let err = connect_pinned(&pin("127.0.0.1", addr), client_config(&issued), DEADLINE)
        .await
        .err()
        .unwrap();
    assert!(matches!(err, RelayError::Handshake(_)), "{err}");
    assert_eq!(err.step(), "handshake");
}

#[tokio::test]
async fn certificate_for_another_name_fails_with_a_named_error() {
    let (issued, addr) = tls_echo_server("other.test").await;
    let err = connect_pinned(&pin(NAME, addr), client_config(&issued), DEADLINE)
        .await
        .err()
        .unwrap();
    assert!(matches!(err, RelayError::Handshake(_)));
    assert!(err.to_string().contains("not valid for name"), "{err}");
}

#[tokio::test]
async fn loopback_listener_accepts_one_connection_only() {
    let (issued, addr) = tls_echo_server(NAME).await;
    let relay = TlsForwardRelay::start(
        &tokio::runtime::Handle::current(),
        pin(NAME, addr),
        client_config(&issued),
        DEADLINE,
    )
    .unwrap();
    let port = relay.port();
    let _first = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
        .await
        .unwrap();
    let mut refused = false;
    for _ in 0..50 {
        if TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .await
            .is_err()
        {
            refused = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    assert!(refused, "a second connection was accepted");
}

#[tokio::test]
async fn dropping_the_relay_frees_the_loopback_port() {
    let (issued, addr) = tls_echo_server(NAME).await;
    let relay = TlsForwardRelay::start(
        &tokio::runtime::Handle::current(),
        pin(NAME, addr),
        client_config(&issued),
        DEADLINE,
    )
    .unwrap();
    let port = relay.port();
    drop(relay);
    let mut freed = false;
    for _ in 0..50 {
        if std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_ok() {
            freed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    assert!(freed, "loopback port still held after drop");
}

#[tokio::test]
async fn rtmps_target_gives_ffmpeg_plain_rtmp_on_loopback() {
    let (issued, _) = tls_echo_server(NAME).await;
    let target = ForwardTarget::parse("rtmps://relay.test/live/key").unwrap();
    let mut lookups = 0;
    let connection = target
        .connect_with(
            |_, _| {
                lookups += 1;
                Ok(vec!["8.8.4.4".parse().unwrap()])
            },
            &tokio::runtime::Handle::current(),
            client_config(&issued),
            DEADLINE,
        )
        .unwrap();
    assert_eq!(lookups, 1);
    let relay = connection.relay().unwrap();
    assert_eq!(
        connection.url,
        format!("rtmp://127.0.0.1:{}/live/key", relay.port())
    );
}

#[tokio::test]
async fn plain_rtmp_target_has_no_relay() {
    let (issued, _) = tls_echo_server(NAME).await;
    let target = ForwardTarget::parse("rtmp://relay.test:1936/live/key").unwrap();
    let connection = target
        .connect_with(
            |_, _| Ok(vec!["8.8.4.4".parse().unwrap()]),
            &tokio::runtime::Handle::current(),
            client_config(&issued),
            DEADLINE,
        )
        .unwrap();
    assert!(connection.relay().is_none());
    assert_eq!(connection.url, "rtmp://8.8.4.4:1936/live/key");
}

#[tokio::test]
async fn rebound_name_is_never_dialled_a_second_time() {
    let (issued, _) = tls_echo_server(NAME).await;
    let target = ForwardTarget::parse("rtmps://relay.test/live/key").unwrap();
    let mut lookups = 0;
    let _connection = target
        .connect_with(
            |_, _| {
                lookups += 1;
                Ok(vec![
                    if lookups < 3 { "8.8.4.4" } else { "127.0.0.1" }
                        .parse()
                        .unwrap(),
                ])
            },
            &tokio::runtime::Handle::current(),
            client_config(&issued),
            DEADLINE,
        )
        .unwrap();
    assert_eq!(lookups, 1);
}
