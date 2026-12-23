use serde::{Deserialize, Serialize};
use zap_stream::payments::PaymentBackend;
use zap_stream_api_common::TwitchConfig;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    /// List of listen endpoints
    /// List of listen endpoints
    ///
    /// - srt://localhost:3333
    /// - tcp://localhost:3334
    /// - rtmp://localhost:1935
    pub endpoints: Vec<String>,

    /// Public facing hostname that maps to [endpoints]
    pub endpoints_public_hostname: String,

    /// Where to store output (static files)
    pub output_dir: String,

    /// Public facing URL that maps to [output_dir]
    pub public_url: String,

    /// Ignore the url check inNIP-98
    pub ignore_auth_url: Option<bool>,

    /// Binding address for http server serving files from [output_dir]
    pub listen_http: String,

    /// Admin pubkey
    pub admin_pubkey: Option<String>,

    /// Overseer service see [Overseer] for more info
    pub overseer: OverseerConfig,

    /// Redis config for horizonal-scaling
    pub redis: Option<RedisConfig>,

    #[cfg(feature = "moq")]
    /// MoQ server config
    pub moq: Option<moq_native::ServerConfig>,

    /// Twitch API configuration
    pub twitch: Option<TwitchConfig>,

    /// MusicBrainz api for track id matching
    pub music_brainz: Option<MusicBrainzConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct OverseerConfig {
    /// MySQL connection string
    pub database: String,
    /// Backend payment target
    pub payments: PaymentBackend,
    #[serde(default)]
    pub zaps: Option<PaymentBackend>,
    /// Relays to publish events to
    pub relays: Vec<String>,
    /// Nsec to sign nostr events
    pub nsec: String,
    #[serde(default)]
    /// Blossom servers
    pub blossom: Vec<String>,
    /// Segment length for HLS egress
    pub segment_length: Option<f32>,
    /// Low balance notification threshold in sats
    pub low_balance_threshold: Option<u64>,
    /// Advertise this server on nostr for others to use (NIP-89)
    pub advertise: Option<AdvertiseConfig>,
    /// Client URL for alt tag (e.g. "https://zap.stream")
    #[serde(default)]
    pub client_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdvertiseConfig {
    /// Metadata name
    pub name: Option<String>,
    /// Metadata about
    pub about: Option<String>,
    /// Metadata picture
    pub picture: Option<String>,
    /// Optional override for the 'd' tag
    pub id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RedisConfig {
    pub url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MusicBrainzConfig {
    pub client_id: String,
    pub client_secret: String,
}
