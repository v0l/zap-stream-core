use crate::forward_relay::{
    TlsForwardRelay, TlsPin, client_config_with_roots, default_client_config,
};
use ip_network::IpNetwork;
use rustls::{ClientConfig, RootCertStore};
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;
use tokio::runtime::Handle;
use url::{Host, Url};

pub const MAX_TARGET_LEN: usize = 2048;
pub const FFMPEG_PROTOCOL_WHITELIST: &str = "rtmp,rtmps,tcp,tls,crypto";
const RTMP_DEFAULT_PORT: u16 = 1935;
const RTMPS_DEFAULT_PORT: u16 = 443;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinnedTarget {
    pub url: String,
    pub tls: Option<TlsPin>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForwardTargetError {
    Empty,
    TooLong,
    ControlCharacter,
    Malformed,
    SchemeNotAllowed,
    UserInfo,
    MissingHost,
    LocalHostname,
    ForbiddenAddress(IpAddr),
    Unresolvable,
    ResolutionChanged,
    Relay(String),
}

impl ForwardTargetError {
    pub fn reason(&self) -> &'static str {
        match self {
            Self::Empty => "empty",
            Self::TooLong => "too_long",
            Self::ControlCharacter => "control_character",
            Self::Malformed => "malformed",
            Self::SchemeNotAllowed => "scheme_not_allowed",
            Self::UserInfo => "userinfo_not_allowed",
            Self::MissingHost => "missing_host",
            Self::LocalHostname => "local_hostname",
            Self::ForbiddenAddress(_) => "forbidden_address",
            Self::Unresolvable => "unresolvable",
            Self::ResolutionChanged => "resolution_changed",
            Self::Relay(_) => "relay_unavailable",
        }
    }
}

impl fmt::Display for ForwardTargetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => write!(f, "forward target is empty"),
            Self::TooLong => write!(f, "forward target is longer than {MAX_TARGET_LEN} bytes"),
            Self::ControlCharacter => {
                write!(
                    f,
                    "forward target contains whitespace or control characters"
                )
            }
            Self::Malformed => write!(f, "forward target is not a valid url"),
            Self::SchemeNotAllowed => write!(f, "forward target must use rtmp or rtmps"),
            Self::UserInfo => write!(f, "forward target must not contain credentials"),
            Self::MissingHost => write!(f, "forward target has no host"),
            Self::LocalHostname => write!(f, "forward target host is a local name"),
            Self::ForbiddenAddress(ip) => {
                write!(f, "forward target address {ip} is not a public address")
            }
            Self::Unresolvable => write!(f, "forward target host does not resolve"),
            Self::Relay(cause) => write!(f, "forward relay could not start: {cause}"),
            Self::ResolutionChanged => {
                write!(
                    f,
                    "forward target host resolved to different addresses twice"
                )
            }
        }
    }
}

impl std::error::Error for ForwardTargetError {}

pub fn is_public_address(ip: IpAddr) -> bool {
    let ip = match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
        v4 => v4,
    };
    if ip.is_loopback() || ip.is_multicast() || ip.is_unspecified() {
        return false;
    }
    IpNetwork::from(ip).is_global()
}

fn looks_numeric(host: &str) -> bool {
    let last = host.trim_end_matches('.').rsplit('.').next().unwrap_or("");
    last.is_empty()
        || last.chars().all(|c| c.is_ascii_digit())
        || last.to_ascii_lowercase().starts_with("0x")
}

fn is_local_name(host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".internal")
        || host.ends_with(".localdomain")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardTarget {
    url: Url,
}

impl ForwardTarget {
    pub fn parse(raw: &str) -> Result<Self, ForwardTargetError> {
        if raw.is_empty() {
            return Err(ForwardTargetError::Empty);
        }
        if raw.len() > MAX_TARGET_LEN {
            return Err(ForwardTargetError::TooLong);
        }
        if raw.chars().any(|c| c.is_control() || c.is_whitespace()) {
            return Err(ForwardTargetError::ControlCharacter);
        }
        let Some((scheme, rest)) = raw.split_once("://") else {
            return Err(
                if raw.split_once(':').is_some_and(|(s, _)| {
                    !s.eq_ignore_ascii_case("rtmp") && !s.eq_ignore_ascii_case("rtmps")
                }) {
                    ForwardTargetError::SchemeNotAllowed
                } else {
                    ForwardTargetError::Malformed
                },
            );
        };
        if !scheme.eq_ignore_ascii_case("rtmp") && !scheme.eq_ignore_ascii_case("rtmps") {
            return Err(ForwardTargetError::SchemeNotAllowed);
        }
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        if authority.contains('@') || authority.contains('\\') {
            return Err(ForwardTargetError::UserInfo);
        }
        let url = Url::parse(raw).map_err(|_| ForwardTargetError::Malformed)?;
        if !url.username().is_empty() || url.password().is_some() {
            return Err(ForwardTargetError::UserInfo);
        }
        match url.host() {
            None => return Err(ForwardTargetError::MissingHost),
            Some(Host::Domain(d)) => {
                if d.is_empty() {
                    return Err(ForwardTargetError::MissingHost);
                }
                if is_local_name(d) {
                    return Err(ForwardTargetError::LocalHostname);
                }
                if let Ok(ip) = d.parse::<std::net::Ipv4Addr>() {
                    if !is_public_address(IpAddr::V4(ip)) {
                        return Err(ForwardTargetError::ForbiddenAddress(IpAddr::V4(ip)));
                    }
                } else if looks_numeric(d) {
                    return Err(ForwardTargetError::Malformed);
                }
            }
            Some(Host::Ipv4(ip)) => {
                if !is_public_address(IpAddr::V4(ip)) {
                    return Err(ForwardTargetError::ForbiddenAddress(IpAddr::V4(ip)));
                }
            }
            Some(Host::Ipv6(ip)) => {
                if !is_public_address(IpAddr::V6(ip)) {
                    return Err(ForwardTargetError::ForbiddenAddress(IpAddr::V6(ip)));
                }
            }
        }
        Ok(Self { url })
    }

    pub fn as_str(&self) -> &str {
        self.url.as_str()
    }

    pub fn is_tls(&self) -> bool {
        self.url.scheme() == "rtmps"
    }

    pub fn redacted(&self) -> String {
        redact_target(self.url.as_str())
    }

    fn port(&self) -> u16 {
        self.url.port().unwrap_or(if self.is_tls() {
            RTMPS_DEFAULT_PORT
        } else {
            RTMP_DEFAULT_PORT
        })
    }

    pub fn resolve_with<F>(&self, mut resolver: F) -> Result<PinnedTarget, ForwardTargetError>
    where
        F: FnMut(&str, u16) -> std::io::Result<Vec<IpAddr>>,
    {
        let host = match self.url.host() {
            Some(Host::Domain(d)) => d.to_string(),
            Some(Host::Ipv4(ip)) => return self.guard_literal(IpAddr::V4(ip)),
            Some(Host::Ipv6(ip)) => return self.guard_literal(IpAddr::V6(ip)),
            None => return Err(ForwardTargetError::MissingHost),
        };
        let addrs = resolver(&host, self.port()).map_err(|_| ForwardTargetError::Unresolvable)?;
        let Some(first) = addrs.first().copied() else {
            return Err(ForwardTargetError::Unresolvable);
        };
        if let Some(bad) = addrs.iter().find(|a| !is_public_address(**a)) {
            return Err(ForwardTargetError::ForbiddenAddress(*bad));
        }
        let mut pinned = self.url.clone();
        let ok = match first {
            IpAddr::V4(v4) => pinned.set_ip_host(IpAddr::V4(v4)),
            IpAddr::V6(v6) => pinned.set_ip_host(IpAddr::V6(v6)),
        };
        ok.map_err(|_| ForwardTargetError::Malformed)?;
        Ok(PinnedTarget {
            url: pinned.to_string(),
            tls: self.tls_pin(host, first),
        })
    }

    fn tls_pin(&self, server_name: String, ip: IpAddr) -> Option<TlsPin> {
        self.is_tls().then(|| TlsPin {
            server_name,
            addr: SocketAddr::new(ip, self.port()),
        })
    }

    fn guard_literal(&self, ip: IpAddr) -> Result<PinnedTarget, ForwardTargetError> {
        if is_public_address(ip) {
            Ok(PinnedTarget {
                url: self.url.as_str().to_string(),
                tls: self.tls_pin(ip.to_string(), ip),
            })
        } else {
            Err(ForwardTargetError::ForbiddenAddress(ip))
        }
    }

    pub fn resolve(&self) -> Result<PinnedTarget, ForwardTargetError> {
        self.resolve_with(system_resolver)
    }

    pub fn connect_with<F>(
        &self,
        resolver: F,
        handle: &Handle,
        config: Arc<ClientConfig>,
        deadline: Duration,
    ) -> Result<ForwardConnection, ForwardTargetError>
    where
        F: FnMut(&str, u16) -> std::io::Result<Vec<IpAddr>>,
    {
        let pinned = self.resolve_with(resolver)?;
        let Some(pin) = pinned.tls else {
            return Ok(ForwardConnection {
                url: pinned.url,
                relay: None,
            });
        };
        let mut url = Url::parse(&pinned.url).map_err(|_| ForwardTargetError::Malformed)?;
        let relay = TlsForwardRelay::start(handle, pin, config, deadline)
            .map_err(|e| ForwardTargetError::Relay(e.to_string()))?;
        url.set_scheme("rtmp")
            .and_then(|_| url.set_ip_host(IpAddr::V4(Ipv4Addr::LOCALHOST)))
            .and_then(|_| url.set_port(Some(relay.port())))
            .map_err(|_| ForwardTargetError::Malformed)?;
        Ok(ForwardConnection {
            url: url.to_string(),
            relay: Some(relay),
        })
    }

    pub fn connect(
        &self,
        handle: &Handle,
        deadline: Duration,
    ) -> Result<ForwardConnection, ForwardTargetError> {
        let config = if self.is_tls() {
            default_client_config().map_err(ForwardTargetError::Relay)?
        } else {
            Arc::new(client_config_with_roots(RootCertStore::empty()))
        };
        self.connect_with(system_resolver, handle, config, deadline)
    }
}

pub struct ForwardConnection {
    pub url: String,
    relay: Option<TlsForwardRelay>,
}

impl ForwardConnection {
    pub fn relay(&self) -> Option<&TlsForwardRelay> {
        self.relay.as_ref()
    }
}

pub fn redact_target(target: &str) -> String {
    match target.rsplit_once('/') {
        Some((base, _)) => format!("{base}/<stream-key>"),
        None => "<redacted>".to_string(),
    }
}

pub fn validate_target(raw: &str) -> Result<ForwardTarget, ForwardTargetError> {
    ForwardTarget::parse(raw)
}

pub async fn validate_target_resolved(raw: &str) -> Result<ForwardTarget, ForwardTargetError> {
    validate_target_with(raw, Arc::new(system_resolver)).await
}

pub type Resolver = Arc<dyn Fn(&str, u16) -> std::io::Result<Vec<IpAddr>> + Send + Sync>;

pub fn system_resolver(host: &str, port: u16) -> std::io::Result<Vec<IpAddr>> {
    (host, port)
        .to_socket_addrs()
        .map(|it| it.map(|s: SocketAddr| s.ip()).collect())
}

pub async fn validate_target_with(
    raw: &str,
    resolver: Resolver,
) -> Result<ForwardTarget, ForwardTargetError> {
    let target = ForwardTarget::parse(raw)?;
    let probe = target.clone();
    tokio::task::spawn_blocking(move || probe.resolve_with(|h, p| resolver(h, p)))
        .await
        .map_err(|_| ForwardTargetError::Unresolvable)??;
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reason(raw: &str) -> &'static str {
        ForwardTarget::parse(raw).unwrap_err().reason()
    }

    #[test]
    fn refuses_other_protocols() {
        assert_eq!(reason("file:///etc/passwd"), "scheme_not_allowed");
        assert_eq!(
            reason("concat:file:///etc/passwd|rtmp://a.b/c"),
            "scheme_not_allowed"
        );
        assert_eq!(reason("http://169.254.169.254/"), "scheme_not_allowed");
        assert_eq!(reason("tcp://example.com:80"), "scheme_not_allowed");
        assert_eq!(reason("pipe:1"), "scheme_not_allowed");
        assert_eq!(
            reason("subfile,,start,0,end,0,,:/etc/passwd"),
            "scheme_not_allowed"
        );
    }

    #[test]
    fn refuses_internal_addresses() {
        assert_eq!(reason("rtmp://127.0.0.1/live/key"), "forbidden_address");
        assert_eq!(reason("rtmp://10.0.0.5/x/y"), "forbidden_address");
        assert_eq!(reason("rtmps://[::1]/x/y"), "forbidden_address");
        assert_eq!(reason("rtmp://169.254.169.254/x/y"), "forbidden_address");
        assert_eq!(reason("rtmp://192.168.1.1/x/y"), "forbidden_address");
        assert_eq!(reason("rtmp://172.16.0.1/x/y"), "forbidden_address");
        assert_eq!(reason("rtmp://0.0.0.0/x/y"), "forbidden_address");
        assert_eq!(reason("rtmp://224.0.0.1/x/y"), "forbidden_address");
        assert_eq!(reason("rtmp://[fc00::1]/x/y"), "forbidden_address");
        assert_eq!(reason("rtmp://[fe80::1]/x/y"), "forbidden_address");
        assert_eq!(reason("rtmp://[ff02::1]/x/y"), "forbidden_address");
        assert_eq!(reason("rtmp://[::]/x/y"), "forbidden_address");
        assert_eq!(reason("rtmp://[::ffff:10.0.0.1]/x/y"), "forbidden_address");
        assert_eq!(reason("rtmp://2130706433/x/y"), "malformed");
        assert_eq!(reason("rtmp://localhost/x/y"), "local_hostname");
        assert_eq!(reason("rtmp://db.internal/x/y"), "local_hostname");
    }

    #[test]
    fn refuses_malformed_input() {
        assert_eq!(reason(""), "empty");
        assert_eq!(
            reason(&format!("rtmp://a.example/{}", "k".repeat(5 * 1024))),
            "too_long"
        );
        assert_eq!(reason("rtmp://a.example/x/y\nz"), "control_character");
        assert_eq!(reason("rtmp://a.example/x/y\0z"), "control_character");
        assert_eq!(reason("rtmp://user@127.0.0.1/x"), "userinfo_not_allowed");
        assert_eq!(
            reason("rtmp://a.example@127.0.0.1/x"),
            "userinfo_not_allowed"
        );
        assert_eq!(
            reason("rtmp://a.example\\@127.0.0.1/x"),
            "userinfo_not_allowed"
        );
        assert_eq!(reason("rtmp:///x/y"), "missing_host");
    }

    #[test]
    fn accepts_public_targets() {
        assert!(ForwardTarget::parse("rtmp://a.rtmp.youtube.com/live2/key").is_ok());
        assert!(ForwardTarget::parse("rtmps://live.twitch.tv:443/app/key").is_ok());
        assert!(ForwardTarget::parse("rtmp://8.8.8.8/app/key").is_ok());
    }

    #[test]
    fn refuses_name_resolving_to_private_address() {
        let t = ForwardTarget::parse("rtmp://rebind.example/x/y").unwrap();
        let err = t
            .resolve_with(|_, _| Ok(vec!["127.0.0.1".parse().unwrap()]))
            .unwrap_err();
        assert_eq!(err.reason(), "forbidden_address");
        let err = t
            .resolve_with(|_, _| {
                Ok(vec![
                    "8.8.8.8".parse().unwrap(),
                    "10.0.0.1".parse().unwrap(),
                ])
            })
            .unwrap_err();
        assert_eq!(err.reason(), "forbidden_address");
        let err = t.resolve_with(|_, _| Ok(vec![])).unwrap_err();
        assert_eq!(err.reason(), "unresolvable");
    }

    #[test]
    fn rtmps_never_reaches_a_rebound_address() {
        let t = ForwardTarget::parse("rtmps://a.example/x/key").unwrap();
        let mut calls = 0;
        let pinned = t
            .resolve_with(|_, _| {
                calls += 1;
                Ok(vec![
                    if calls < 3 { "8.8.4.4" } else { "127.0.0.1" }
                        .parse()
                        .unwrap(),
                ])
            })
            .unwrap();
        assert_eq!(calls, 1);
        let pin = pinned.tls.unwrap();
        assert_eq!(pin.addr, "8.8.4.4:443".parse().unwrap());
        assert_eq!(pin.server_name, "a.example");
    }

    #[test]
    fn pins_plain_rtmp_to_checked_address() {
        let t = ForwardTarget::parse("rtmp://a.example:1936/x/key").unwrap();
        let pinned = t
            .resolve_with(|_, port| {
                assert_eq!(port, 1936);
                Ok(vec!["8.8.4.4".parse().unwrap()])
            })
            .unwrap();
        assert_eq!(pinned.url, "rtmp://8.8.4.4:1936/x/key");
        assert!(pinned.tls.is_none());
        let t = ForwardTarget::parse("rtmps://a.example/x/key").unwrap();
        let pinned = t
            .resolve_with(|_, _| Ok(vec!["8.8.4.4".parse().unwrap()]))
            .unwrap();
        assert_eq!(pinned.url, "rtmps://8.8.4.4/x/key");
        assert_eq!(pinned.tls.unwrap().server_name, "a.example");
    }

    #[test]
    fn redacts_key() {
        let t = ForwardTarget::parse("rtmp://a.rtmp.youtube.com/live2/secret").unwrap();
        assert_eq!(t.redacted(), "rtmp://a.rtmp.youtube.com/live2/<stream-key>");
        assert!(!redact_target("rtmp://h/app/secret").contains("secret"));
        assert_eq!(redact_target("nonsense"), "<redacted>");
    }

    #[test]
    fn display_names_reason() {
        let e = ForwardTargetError::ForbiddenAddress("10.0.0.1".parse().unwrap());
        assert!(e.to_string().contains("10.0.0.1"));
        assert_eq!(validate_target("").unwrap_err(), ForwardTargetError::Empty);
    }

    #[tokio::test]
    async fn resolved_validation_refuses_literal_loopback() {
        assert!(
            validate_target_resolved("rtmp://127.0.0.1/x")
                .await
                .is_err()
        );
    }
}
