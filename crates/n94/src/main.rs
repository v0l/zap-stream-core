use anyhow::{Result, bail};
use async_trait::async_trait;
use chrono::Utc;
use clap::Parser;
use nostr_sdk::{Client, EventBuilder, Filter, Keys, Kind, NostrSigner, Tag, TagKind, Url};
use rustls::crypto::CryptoProvider;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;
use tracing::{error, info};
use zap_stream_core::egress::{EgressSegment, EgressType};
use zap_stream_core::endpoint::{
    EndpointConfigEngine, EndpointConfigurator, VariantType, parse_capabilities,
};
use zap_stream_core::ingress::{ConnectionInfo, IngressInfo};
use zap_stream_core::listen::ListenerEndpoint;
use zap_stream_core::overseer::{ConnectResult, Overseer, StatsType};
use zap_stream_core::pipeline::{PipelineConfig, PipelinePlugin, try_create_listener};
use zap_stream_core_nostr::n94::{N94Publisher, N94Segment, N94StreamInfo};
use zap_stream_core_nostr::queue::EventQueue;

#[derive(Parser, Debug)]
struct Args {
    /// Private key to publish nostr events
    #[clap(short, long)]
    pub nsec: String,

    /// Blossom server to publish to, defaults to users own blossom server list
    #[clap(short, long)]
    pub blossom: Vec<String>,

    /// Maximum number of blossom servers to use concurrently
    #[clap(long, default_value = "3")]
    pub max_blossom_servers: usize,

    /// Segment length in seconds
    #[clap(long, default_value = "6.0")]
    pub segment_length: f32,

    /// Nostr relay to publish events to
    #[clap(
        short,
        long,
        default_values_t = ["wss://relay.damus.io".to_string(),"wss://relay.primal.net".to_string(),"wss://nos.lol".to_string()]
    )]
    pub relay: Vec<String>,

    /// One or more listen endpoints, supported protocols: srt, rtmp, test-pattern
    #[clap(short, long, default_values_t = ["rtmp://localhost:1935".to_string()])]
    pub listen: Vec<String>,

    /// Directory to store temporary files
    #[clap(long)]
    pub data_dir: Option<String>,

    /// Bridge proxy to use when publishing backwards compatible NIP-53 stream event
    #[clap(long)]
    pub n94_bridge: Option<String>,

    /// Capability configuration
    #[clap(
        long,
        default_values_t = ["variant:1080:6000000".to_string(),"variant:720:4000000".to_string(),"variant:480:2000000".to_string(),"variant:240:1000000".to_string()]
    )]
    pub capability: Vec<String>,

    /// Stream title
    #[clap(short, long)]
    pub title: String,

    /// Long summary line
    #[clap(long)]
    pub summary: Option<String>,

    /// Stream image
    #[clap(long)]
    pub image: Option<String>,

    /// Stream goal
    #[clap(long)]
    pub goal: Option<String>,

    /// Hashtag to add to stream
    #[clap(long)]
    pub hashtag: Vec<String>,
}

pub fn setup_crypto_provider() {
    // install a default provider
    if CryptoProvider::get_default().is_none() {
        #[cfg(all(feature = "tls-aws-lc-rs", not(feature = "tls-ring")))]
        rustls::crypto::aws_lc_rs::default_provider()
            .install_default()
            .expect("Failed to install aws-lc-rs as the default crypto provider");
        #[cfg(all(feature = "tls-ring", not(feature = "tls-aws-lc-rs")))]
        rustls::crypto::ring::default_provider()
            .install_default()
            .expect("Failed to install ring as the default crypto provider");
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt().init();
    setup_crypto_provider();

    info!("Starting N94 Broadcaster!");
    let mut args = Args::parse();

    // connect nostr relays
    let client = Client::builder().signer(Keys::parse(&args.nsec)?).build();
    for r in &args.relay {
        client.add_relay(r).await?;
    }
    client.connect().await;

    let data_dir = args.data_dir.unwrap_or("./out".to_string());

    let caps = args
        .capability
        .iter()
        .flat_map(|c| parse_capabilities(&Some(c.clone())))
        .collect();

    // load blossom server list if none specified
    if args.blossom.is_empty() {
        info!("Loading blossom server list...");
        let pubkey = client.signer().await?.get_public_key().await?;
        let server_list = client
            .fetch_events(
                Filter::new().kind(Kind::Custom(10063)).author(pubkey),
                Duration::from_secs(5),
            )
            .await?;

        if let Some(server_list) = server_list.into_iter().next() {
            let blossom_list: Vec<String> = server_list
                .tags
                .filter(TagKind::Server)
                .filter_map(|t| Url::parse(&t.as_slice()[1]).ok())
                .map(|t| t.to_string())
                .collect();
            args.blossom = blossom_list;
        }
    }

    if args.blossom.is_empty() {
        error!("No blossom servers found, please specify blossom servers manually!");
        return Ok(());
    }
    info!("Nostr relays:");
    for s in &args.relay {
        info!("  - {}", s);
    }
    info!("Blossom servers:");
    for s in &args.blossom {
        info!("  - {}", s);
    }

    let stream_info = N94StreamInfo {
        id: "".to_string(), // This will be set later in start_stream
        title: Some(args.title),
        summary: args.summary,
        image: args.image,
        tags: args.hashtag,
        starts: 0,
        ends: None,
        relays: args.relay,
        variants: vec![],
        goal: args.goal,
        pinned: None,
        status: "live".to_string(),
    };

    // setup overseer
    let events = EventQueue::new(client);
    let overseer = Arc::new(N94Overseer::new(
        events.clone(),
        args.blossom,
        args.max_blossom_servers,
        args.segment_length,
        stream_info,
        caps,
        args.n94_bridge,
    ));

    // setup termination handler
    let shutdown = CancellationToken::new();

    let shutdown_sig = shutdown.clone();
    ctrlc::set_handler(move || {
        info!("Shutdown requested!");
        shutdown_sig.cancel();
    })
    .expect("Error setting Ctrl-C handler");

    // Create ingress listeners
    let mut tasks = vec![];
    for e in args.listen {
        match try_create_listener(
            &e,
            &data_dir,
            overseer.clone(),
            overseer.clone(),
            shutdown.clone(),
        ) {
            Ok(l) => tasks.push(l),
            Err(e) => error!("{}", e),
        }
    }

    // Join tasks and get errors
    for handle in tasks {
        if let Err(e) = handle.await? {
            error!("{e}");
        }
    }
    info!("Server closed");
    events.close().await;
    Ok(())
}

#[derive(Clone)]
struct N94Overseer {
    stream_info: Arc<RwLock<N94StreamInfo>>,
    publisher: N94Publisher,
    events: EventQueue,
    capabilities: Vec<VariantType>,
    segment_length: f32,
    bridge_url: Option<String>,
    client: Client,
}

impl N94Overseer {
    pub fn new(
        events: EventQueue,
        blossom: Vec<String>,
        max_blossom_servers: usize,
        segment_length: f32,
        stream_info: N94StreamInfo,
        capabilities: Vec<VariantType>,
        bridge_url: Option<String>,
    ) -> Self {
        Self {
            publisher: N94Publisher::new(
                events.clone(),
                &blossom,
                max_blossom_servers,
                segment_length,
            ),
            stream_info: Arc::new(RwLock::new(stream_info)),
            capabilities,
            segment_length,
            bridge_url,
            client: events.client().clone(),
            events,
        }
    }

    /// Publish NIP-53 bridge event for backwards compatibility
    async fn publish_nip53_bridge_event(
        &self,
        stream: &N94StreamInfo,
        bridge_url: &str,
    ) -> Result<()> {
        let mut tags = vec![];

        // Add d tag with stream id
        tags.push(Tag::parse(["d", &stream.id])?);
        tags.push(Tag::parse(["status", &stream.status])?);

        if let Some(t) = &stream.title {
            tags.push(Tag::title(t));
        }
        if let Some(s) = &stream.summary {
            tags.push(Tag::parse(["summary", s])?);
        }
        if let Some(i) = &stream.image {
            tags.push(Tag::parse(["image", i])?);
        }
        for t in &stream.tags {
            tags.push(Tag::hashtag(t));
        }
        tags.push(Tag::parse(["starts", stream.starts.to_string().as_str()])?);
        if let Some(e) = &stream.ends {
            tags.push(Tag::parse(["ends", e.to_string().as_str()])?);
        }

        // Only add streaming URL for live streams
        if stream.status == "live" {
            let bridge = Url::parse(bridge_url)?;
            let bridge_stream_url = bridge.join(&format!("/{}.m3u8", stream.id))?;
            tags.push(Tag::parse(["streaming", bridge_stream_url.as_str()])?);
        }

        let ev = EventBuilder::new(Kind::LiveEvent, "").tags(tags);
        let ev = self.client.sign_event_builder(ev).await?;
        self.events.publish(&stream.id, ev.clone()).await;

        info!(
            "Queued NIP-53 bridge event {} with status '{}'",
            ev.id, stream.status
        );

        Ok(())
    }
}

#[async_trait::async_trait]
impl Overseer for N94Overseer {
    async fn check_streams(&self) -> Result<()> {
        Ok(())
    }

    async fn connect(&self, _connection_info: &ConnectionInfo) -> Result<ConnectResult> {
        Ok(ConnectResult::Allow {
            enable_stream_dump: false,
            stream_id_override: None,
        })
    }

    async fn start_stream(
        &self,
        _connection: &ConnectionInfo,
        stream_info: &IngressInfo,
    ) -> Result<PipelineConfig> {
        let egress = vec![];
        let cfg = EndpointConfigEngine::get_variants_from_endpoint(
            stream_info,
            &self.capabilities,
            &egress,
        )?;

        if cfg.video_src.is_none() || cfg.variants.is_empty() {
            bail!("No video src found");
        }

        // set stream start time to now and configure variants
        let n94_stream_info = {
            let mut info = self.stream_info.write().await;
            info.starts = Utc::now().timestamp() as _;
            info.status = "live".to_string();
            info.variants = vec![]; // TODO: fix this
            info.clone()
        };

        if let Some(bridge_url) = &self.bridge_url {
            self.publish_nip53_bridge_event(&n94_stream_info, bridge_url)
                .await?;
        }
        self.publisher.on_start(n94_stream_info).await?;

        Ok(PipelineConfig {
            egress: cfg.get_egress_configs(),
            variants: cfg.variants,
            ingress_info: stream_info.clone(),
            video_src: cfg.video_src.unwrap().index,
            audio_src: cfg.audio_src.map(|s| s.index),
            plugins: Vec::new(),
        })
    }

    async fn on_segments(
        &self,
        _pipeline_id: &uuid::Uuid,
        added: &Vec<EgressSegment>,
        deleted: &Vec<EgressSegment>,
    ) -> Result<()> {
        self.publisher
            .on_new_segment(added.iter().map(into_n94_segment).collect())
            .await?;
        self.publisher
            .on_deleted_segment(deleted.iter().map(into_n94_segment).collect())
            .await?;
        Ok(())
    }

    async fn on_thumbnail(
        &self,
        _pipeline_id: &uuid::Uuid,
        _width: usize,
        _height: usize,
        _path: &PathBuf,
    ) -> Result<()> {
        // TODO: upload to blossom?
        Ok(())
    }

    async fn on_end(&self, _pipeline_id: &uuid::Uuid) -> Result<()> {
        if let Some(bridge_url) = &self.bridge_url {
            let mut info = self.stream_info.write().await;
            info.ends = Some(Utc::now().timestamp() as _);
            info.status = "ended".to_string();
            self.publish_nip53_bridge_event(&info, bridge_url).await?;
        }
        self.publisher.on_end().await?;
        Ok(())
    }

    async fn on_update(&self, _pipeline_id: &uuid::Uuid) -> Result<()> {
        // nothing to do
        Ok(())
    }

    async fn on_stats(&self, _pipeline_id: &uuid::Uuid, stats: StatsType) -> Result<()> {
        // nothing to do
        info!("Received stats: {:?}", stats);
        Ok(())
    }

}

#[async_trait]
impl EndpointConfigurator for N94Overseer {
    async fn get_capabilities(&self, conn: &ConnectionInfo) -> Result<Vec<VariantType>> {
        todo!()
    }

    async fn get_ingress(&self) -> Result<Vec<ListenerEndpoint>> {
        todo!()
    }

    async fn get_egress(&self, _conn: &ConnectionInfo) -> Result<Vec<EgressType>> {
        todo!()
    }

    #[cfg(feature = "moq")]
    async fn get_moq_origin(
        &self,
    ) -> Result<zap_stream_core::hang::moq_lite::OriginProducer> {
        anyhow::bail!("MoQ is not supported by the n94 broadcaster")
    }
}

fn into_n94_segment(seg: &EgressSegment) -> N94Segment {
    N94Segment {
        variant: seg.variant.to_string(),
        idx: seg.idx,
        duration: seg.duration,
        path: seg.path.clone(),
        sha256: seg.sha256,
    }
}
