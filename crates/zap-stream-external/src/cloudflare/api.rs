use crate::cloudflare::{
    CloudflareClient, CloudflareToken, LiveInput, LiveInputOutput, LiveInputWebhookData,
    VideoAssetWebhook, WebhookPayload, WebhookResult,
};
use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::any;
use chrono::{DateTime, Utc};
use nostr_sdk::prelude::Coordinate;
use nostr_sdk::{Client, Event, JsonUtil, Kind, PublicKey, Tag, ToBech32};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::select;
use tokio::sync::{Mutex, RwLock};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::log::error;
use tracing::{info, warn};
use url::Url;
use uuid::Uuid;
use zap_stream::api_base::{ApiBase, is_planned};
use zap_stream::nostr::N53Publisher;
use zap_stream::payments::PaymentBackends;
use zap_stream::stream_manager::StreamManager;
use zap_stream_api_common::*;
use zap_stream_core::forward_target::ForwardTarget;
use zap_stream_core::ingress::ConnectionInfo;
use zap_stream_db::{
    IngestEndpoint, StreamKeyType, User, UserStream, UserStreamForward, UserStreamState,
    ZapStreamDb,
};

/// Sentinel error: no live streams found for a user during stream-end processing.
/// Used for downcast-based matching instead of string comparison.
#[derive(Debug)]
struct NoLiveStreams {
    user_id: u64,
    stream_key_id: Option<u64>,
}

impl std::fmt::Display for NoLiveStreams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "No live streams found for user {} (stream_key_id: {:?})",
            self.user_id, self.stream_key_id
        )
    }
}

impl std::error::Error for NoLiveStreams {}

fn select_ingest_endpoint<'a>(
    endpoints: &'a [IngestEndpoint],
    ingest_id: Option<u64>,
    app_name: &str,
) -> Result<&'a IngestEndpoint> {
    if endpoints.is_empty() {
        bail!("No endpoints found, please configure endpoints first!");
    }
    if let Some(id) = ingest_id {
        let Some(endpoint) = endpoints.iter().find(|endpoint| endpoint.id == id) else {
            bail!("Ingest endpoint not found for user");
        };
        return Ok(endpoint);
    }
    if let Some(selected) = endpoints
        .iter()
        .find(|endpoint| endpoint.name.eq_ignore_ascii_case(app_name))
    {
        return Ok(selected);
    }
    let default = endpoints
        .iter()
        .min_by_key(|endpoint| endpoint.cost)
        .unwrap();
    Ok(default)
}

fn apply_custom_ingest_domain(base_url: &str, custom_domain: Option<&str>) -> String {
    let Some(domain) = custom_domain else {
        return base_url.to_string();
    };
    if domain.is_empty() || domain == "localhost" {
        return base_url.to_string();
    }
    if let Ok(mut url) = Url::parse(base_url) {
        if url.set_host(Some(domain)).is_ok() {
            return url.to_string();
        }
    }
    base_url.to_string()
}

fn build_account_endpoints(
    input: &LiveInput,
    ingest: &IngestEndpoint,
    custom_domain: Option<&str>,
) -> Vec<Endpoint> {
    let cost = EndpointCost {
        unit: "min".to_string(),
        rate: ingest.cost as f32 / 1000.0,
    };

    let mut endpoints = vec![Endpoint {
        name: format!("RTMPS-{}", ingest.name),
        url: apply_custom_ingest_domain(&input.rtmps.url, custom_domain),
        key: input.rtmps.stream_key.clone(),
        capabilities: vec![],
        cost,
    }];

    // TODO: Re-enable SRT endpoint when app-side SRT support is ready
    // if let Some(srt) = &input.srt {
    //     endpoints.push(Endpoint {
    //         name: format!("SRT-{}", ingest.name),
    //         url: apply_custom_ingest_domain(&srt.url, custom_domain),
    //         key: format!("streamid={}&passphrase={}", srt.stream_id, srt.passphrase),
    //         capabilities: vec![],
    //         cost: EndpointCost {
    //             unit: "min".to_string(),
    //             rate: ingest.cost as f32 / 1000.0,
    //         },
    //     });
    // }

    endpoints
}

fn build_stream_key(row: &zap_stream_db::UserStreamKey, key: String) -> StreamKey {
    StreamKey {
        id: row.id,
        key,
        created: row.created.timestamp(),
        expires: row.expires.map(|e| e.timestamp()),
        stream_id: row.stream_id.clone(),
        stream: None,
    }
}

fn apply_video_asset_to_stream(stream: &mut UserStream, asset: &VideoAssetWebhook) -> bool {
    let mut changed = false;
    if stream.external_video_id.as_deref() != Some(asset.uid.as_str()) {
        stream.external_video_id = Some(asset.uid.clone());
        changed = true;
    }
    if stream.thumb.as_deref() != Some(asset.thumbnail.as_str()) {
        stream.thumb = Some(asset.thumbnail.clone());
        changed = true;
    }
    changed
}

/// Slugify a string for use as a download filename.
/// Keeps alphanumeric, hyphens, and underscores; replaces spaces with hyphens;
/// collapses consecutive hyphens; truncates to 120 characters.
fn slugify_title(title: &str) -> String {
    let slug: String = title
        .to_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let collapsed = slug
        .split('-')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    if collapsed.len() > 120 {
        collapsed[..120].trim_end_matches('-').to_string()
    } else {
        collapsed
    }
}

/// Build the deterministic MP4 download URL from a video asset webhook.
/// Returns None if the recording exceeds 4 hours (Cloudflare limit for MP4 downloads).
/// When a stream title is provided, appends `?filename=<slugified-title>` so the
/// downloaded file has a meaningful name instead of `default.mp4`.
fn get_download_url(asset: &VideoAssetWebhook, title: Option<&str>) -> Option<String> {
    const MAX_DOWNLOAD_DURATION_SECS: f32 = 4.0 * 60.0 * 60.0; // 4 hours
    if asset.duration > MAX_DOWNLOAD_DURATION_SECS {
        return None;
    }
    // Extract the host from the HLS playback URL (e.g. customer-<hash>.cloudflarestream.com)
    // and construct the download path from the asset UID directly.
    let hls_url = Url::parse(&asset.playback.hls).ok()?;
    let host = hls_url.host_str()?;
    let scheme = hls_url.scheme();
    let mut url = Url::parse(&format!(
        "{}://{}/{}/downloads/default.mp4",
        scheme, host, asset.uid
    ))
    .ok()?;
    if let Some(t) = title {
        let slug = slugify_title(t);
        if !slug.is_empty() {
            url.query_pairs_mut().append_pair("filename", &slug);
        }
    }
    Some(url.to_string())
}

#[derive(Clone, Debug)]
struct ViewerCountCache {
    count: u32,
    timestamp: Instant,
}

#[derive(Clone, Debug)]
struct ViewerCountState {
    last_published_count: u32,
    last_update_time: chrono::DateTime<chrono::Utc>,
}

#[derive(Clone, Debug)]
struct ViewerCountTracker {
    cache: Arc<RwLock<HashMap<String, ViewerCountCache>>>,
    cache_duration: Duration,
}

impl ViewerCountTracker {
    fn new(cache_duration: Duration) -> Self {
        Self {
            cache: Arc::new(RwLock::new(HashMap::new())),
            cache_duration,
        }
    }

    async fn remove(&self, stream_id: &str) {
        self.cache.write().await.remove(stream_id);
    }

    async fn get_viewer_count(&self, stream_id: &str, hls_url: &str) -> u32 {
        {
            let cache = self.cache.read().await;
            if let Some(cached) = cache.get(stream_id) {
                if cached.timestamp.elapsed() < self.cache_duration {
                    return cached.count;
                }
            }
        }

        let viewer_url = hls_url.replace("/manifest/video.m3u8", "/views");
        let response = match reqwest::get(&viewer_url).await {
            Ok(resp) => resp,
            Err(e) => {
                warn!("Failed to fetch viewer count from Cloudflare: {}", e);
                return 0;
            }
        };

        let json: serde_json::Value = match response.json().await {
            Ok(j) => j,
            Err(e) => {
                warn!("Failed to parse viewer count JSON: {}", e);
                return 0;
            }
        };

        let count = json["liveViewers"].as_u64().unwrap_or(0) as u32;
        info!(
            "Cloudflare API call: viewer count for stream {}: {}",
            stream_id, count
        );
        let mut cache = self.cache.write().await;
        cache.insert(
            stream_id.to_string(),
            ViewerCountCache {
                count,
                timestamp: Instant::now(),
            },
        );
        count
    }
}

/// Returns `true` if a duplicate `live_input.connected` webhook should be skipped
/// because an active stream already exists for this Cloudflare input.
/// Cloudflare delivers webhooks at-least-once, so duplicates are expected.
fn should_skip_duplicate_webhook(mapped_stream: Option<&UserStream>) -> bool {
    matches!(mapped_stream, Some(s) if s.state == UserStreamState::Live)
}

/// Split a forward target (`rtmp://host/app/key`) into the output url and stream key
fn split_forward_target(target: &str) -> Result<(String, String)> {
    let mut url: Url = target.parse()?;
    let tmp_path = url.path().to_string();
    let Some((path, key)) = tmp_path.rsplit_once("/") else {
        bail!("Invalid stream url");
    };
    if key.is_empty() {
        bail!("Invalid stream url");
    }
    url.set_path(path);
    Ok((url.to_string(), key.to_string()))
}

/// Output changes that make a live input carry exactly the user's enabled forwards
#[derive(Debug, Default, PartialEq)]
struct ForwardOutputPlan {
    /// (url, stream key) of outputs to create
    create: Vec<(String, String)>,
    /// uids of outputs to delete
    delete: Vec<String>,
}

fn plan_forward_outputs(
    forwards: &[UserStreamForward],
    outputs: &[LiveInputOutput],
) -> ForwardOutputPlan {
    let mut wanted: Vec<(String, String)> = forwards
        .iter()
        .filter(|f| !f.disabled)
        .filter(|f| match ForwardTarget::parse(&f.target) {
            Ok(_) => true,
            Err(e) => {
                warn!("Skipping forward {}: {} ({})", f.id, e, e.reason());
                false
            }
        })
        .filter_map(|f| match split_forward_target(&f.target) {
            Ok(t) => Some(t),
            Err(e) => {
                warn!("Skipping forward {}: {}", f.id, e);
                None
            }
        })
        .collect();
    let mut plan = ForwardOutputPlan::default();
    for output in outputs {
        let matched = if output.enabled {
            wanted
                .iter()
                .position(|(url, key)| *url == output.url && *key == output.stream_key)
        } else {
            None
        };
        match matched {
            Some(i) => {
                wanted.remove(i);
            }
            None => plan.delete.push(output.uid.clone()),
        }
    }
    plan.create = wanted;
    plan
}

#[derive(Clone)]
pub struct CfApiWrapper {
    /// Cloudflare API client
    client: CloudflareClient,
    /// Nostr client
    nostr_client: Client,
    /// Internal shared api implementation
    api_base: ApiBase,
    /// Database instance
    db: ZapStreamDb,
    /// Cache of live input data by input uid
    live_input_cache: Arc<RwLock<HashMap<String, LiveInput>>>,
    /// Map input uid to stream id with TTL
    input_stream_map: Arc<RwLock<HashMap<String, (String, Instant)>>>,
    /// Terms of Service URL to return in account info
    tos_url: Option<String>,
    /// Client URL for "Watch live on" alt tag
    client_url: String,
    /// Simple mutex to prevent concurrent calls to create live endpoint
    create_input_lock: Arc<Mutex<()>>,
    /// Public hostname which points to our HTTP server
    public_url: String,
    /// Details of the registered webhook
    webhook_details: Arc<RwLock<Option<WebhookResult>>>,
    /// Stream manager tracking active streams
    stream_manager: StreamManager,
    /// Publisher util for nostr events
    n53: N53Publisher,
    /// Viewer count cache with 30-second TTL
    viewer_count_tracker: ViewerCountTracker,
    /// Track viewer count states for change detection
    viewer_count_states: Arc<RwLock<HashMap<String, ViewerCountState>>>,
    /// Minimum update interval in minutes (matches core behavior)
    min_update_minutes: i64,
    /// Custom ingest domain (if configured)
    custom_ingest_domain: Option<String>,
    /// Cached signer public key (static for lifetime of process)
    signer_pubkey: PublicKey,
}

impl CfApiWrapper {
    pub const WEBHOOK_API_PATH: &'static str = "/api/v1/webhook/cloudflare";

    /// Time window (seconds) within which a reconnecting streamer resumes
    /// the previous stream instead of starting a new one.
    /// Matches upstream ZapStreamOverseer::RECONNECT_WINDOW_SECONDS.
    const RECONNECT_WINDOW_SECONDS: u64 = 120;

    pub async fn new(
        token: CloudflareToken,
        db: ZapStreamDb,
        client: Client,
        lightning: PaymentBackends,
        stream_manager: StreamManager,
        public_url: String,
        endpoints_public_hostname: Option<String>,
        tos_url: Option<String>,
        client_url: Option<String>,
    ) -> Result<Self> {
        let signer_pubkey = client.signer().await?.get_public_key().await?;
        Ok(Self {
            client: CloudflareClient::new(token),
            nostr_client: client.clone(),
            api_base: ApiBase::new(db.clone(), client.clone(), lightning),
            db,
            live_input_cache: Default::default(),
            input_stream_map: Default::default(),
            tos_url,
            client_url: resolve_client_url(client_url.as_deref()),
            create_input_lock: Default::default(),
            public_url,
            webhook_details: Default::default(),
            n53: N53Publisher::new(stream_manager.clone(), client.clone()),
            stream_manager,
            viewer_count_tracker: ViewerCountTracker::new(Duration::from_secs(30)),
            viewer_count_states: Default::default(),
            min_update_minutes: 5,
            custom_ingest_domain: endpoints_public_hostname,
            signer_pubkey,
        })
    }

    fn input_map_ttl() -> Duration {
        Duration::from_secs(120)
    }

    async fn register_input_mapping(&self, input_uid: &str, stream_id: &str) {
        let mut map = self.input_stream_map.write().await;
        map.insert(
            input_uid.to_string(),
            (stream_id.to_string(), Instant::now()),
        );
    }

    async fn remove_input_mapping(&self, input_uid: &str) {
        let mut map = self.input_stream_map.write().await;
        map.remove(input_uid);
    }

    /// Identify the user and optional stream_key_id from a Cloudflare Live Input.
    /// Returns (User, None) for primary key streams, (User, Some(key_id)) for custom key streams.
    async fn resolve_user_and_key(&self, input: &LiveInput) -> Result<(User, Option<u64>)> {
        // Path 1: user.external_id match -> primary key
        if let Some(user) = self.db.get_user_by_external_id(&input.uid).await? {
            return Ok((user, None));
        }

        // Path 2: custom key by external_id (returns full UserStreamKey with .id)
        if let Some(key_row) = self
            .db
            .get_user_stream_key_by_external_id(&input.uid)
            .await?
        {
            let user = self.db.get_user(key_row.user_id).await?;
            return Ok((user, Some(key_row.id)));
        }

        // Path 3: fallback to find_user_stream_key (matches user.stream_key or user_stream_key.key)
        match self.db.find_user_stream_key(&input.uid).await? {
            Some(StreamKeyType::Primary(id)) => {
                let user = self.db.get_user(id).await?;
                Ok((user, None))
            }
            Some(StreamKeyType::FixedEventKey { id, stream_id }) => {
                let user = self.db.get_user(id).await?;
                // find_user_stream_key doesn't return the key row ID, so look it up
                let keys = self.db.get_user_stream_keys(id).await?;
                let key_row = keys
                    .iter()
                    .find(|k| k.stream_id == stream_id)
                    .ok_or_else(|| {
                        anyhow!("Stream key row not found for stream_id {}", stream_id)
                    })?;
                Ok((user, Some(key_row.id)))
            }
            None => bail!("No user found with external_id {}", input.uid),
        }
    }

    /// Resolve the stream to use when a user goes live.
    ///
    /// - **Custom keys**: always reuse the same stream row (UserStreamKey.stream_id),
    ///   matching upstream behavior. The d-tag is the show's persistent identity.
    /// - **Primary keys**: reconnect grace window (120s) resumes a recently-ended stream;
    ///   otherwise creates a new stream with metadata from user defaults.
    async fn resolve_or_create_stream(
        &self,
        user: &User,
        input: &LiveInput,
        stream_key_id: Option<u64>,
    ) -> Result<UserStream> {
        let conn = ConnectionInfo {
            id: Uuid::new_v4(),
            endpoint: "RTMPS".to_string(),
            ip_addr: "".to_string(),
            app_name: "cloudflare".to_string(),
            key: input.rtmps.stream_key.clone(),
        };
        let endpoint = self.detect_endpoint(&conn, user.ingest_id).await?;

        // Custom keys: always reuse the original stream row
        if let Some(key_id) = stream_key_id {
            let keys = self.db.get_user_stream_keys(user.id).await?;
            let key_row = keys
                .iter()
                .find(|k| k.id == key_id)
                .ok_or_else(|| anyhow!("Stream key row not found for id {}", key_id))?;
            let stream_uuid = Uuid::parse_str(&key_row.stream_id)
                .map_err(|e| anyhow!("Invalid stream key UUID {}: {}", key_row.stream_id, e))?;
            let mut stream = self.db.get_stream(&stream_uuid).await?;

            info!(
                "Resuming fixed stream {} for custom key {} (user {})",
                stream.id, key_id, user.id
            );
            // A new broadcast on a reused stream: it starts now (NIP-53), and so does
            // its duration, which billing measures from `starts`
            if stream.state != UserStreamState::Live {
                stream.starts = Utc::now();
                stream.duration = 0.0;
            }
            stream.state = UserStreamState::Live;
            stream.endpoint_id = Some(endpoint.id);
            stream.ends = None;
            stream.external_input_id = Some(input.uid.clone());
            self.db.update_stream(&stream).await?;
            if stream.duration == 0.0 {
                let stream_uuid = Uuid::parse_str(&stream.id)?;
                self.db.reset_stream_billing(&stream_uuid).await?;
            }
            self.register_input_mapping(&input.uid, &stream.id).await;
            return Ok(stream);
        }

        // Primary keys: reject if already live, check for reconnect grace window
        let prev_streams = self.db.get_user_prev_streams(user.id).await?;

        if prev_streams.live_primary_count > 0 {
            return Err(anyhow!(
                "Primary key is already in use for user {}",
                user.id
            ));
        }

        let has_recent_stream = prev_streams
            .last_ended
            .map(|e| {
                Utc::now().timestamp().abs_diff(e.timestamp()) < Self::RECONNECT_WINDOW_SECONDS
            })
            .unwrap_or(false);

        if has_recent_stream {
            let prev_id = prev_streams
                .last_stream_id
                .ok_or_else(|| anyhow!("Expected previous stream id not found"))?;
            let stream_uuid = Uuid::parse_str(&prev_id)
                .map_err(|e| anyhow!("Invalid previous stream UUID {}: {}", prev_id, e))?;
            let mut stream = self.db.get_stream(&stream_uuid).await?;

            info!(
                "Resuming previous stream {} for user {} (within {}s grace window)",
                stream.id,
                user.id,
                Self::RECONNECT_WINDOW_SECONDS
            );
            stream.state = UserStreamState::Live;
            stream.endpoint_id = Some(endpoint.id);
            stream.ends = None;
            stream.external_input_id = Some(input.uid.clone());
            self.db.update_stream(&stream).await?;
            self.register_input_mapping(&input.uid, &stream.id).await;
            return Ok(stream);
        }

        // No grace window match: create new stream with user defaults
        let new_id = Uuid::new_v4();
        info!(
            "Creating new stream {} for user {} (primary key)",
            new_id, user.id
        );
        let new_stream = UserStream {
            id: new_id.to_string(),
            user_id: user.id,
            starts: Utc::now(),
            state: UserStreamState::Live,
            endpoint_id: Some(endpoint.id),
            title: user.title.clone(),
            summary: user.summary.clone(),
            image: user.image.clone(),
            content_warning: user.content_warning.clone(),
            goal: user.goal.clone(),
            tags: user.tags.clone(),
            stream_key_id: None,
            external_input_id: Some(input.uid.clone()),
            ..Default::default()
        };
        self.db.insert_stream(&new_stream).await?;
        self.register_input_mapping(&input.uid, &new_stream.id)
            .await;

        Ok(new_stream)
    }

    async fn get_mapped_stream(&self, input_uid: &str) -> Result<Option<UserStream>> {
        let stream_uuid = {
            let mut map = self.input_stream_map.write().await;
            let now = Instant::now();
            let ttl = Self::input_map_ttl();
            map.retain(|_, (_, created)| now.duration_since(*created) <= ttl);
            let Some((stream_id, _)) = map.get(input_uid).cloned() else {
                return Ok(None);
            };
            match Uuid::parse_str(&stream_id) {
                Ok(id) => id,
                Err(_) => {
                    map.remove(input_uid);
                    return Ok(None);
                }
            }
        }; // write lock dropped

        let stream = self.db.try_get_stream(&stream_uuid).await?;

        if stream.is_none() {
            self.input_stream_map.write().await.remove(input_uid);
        }

        Ok(stream)
    }

    async fn create_user_live_input(&self, user: &User) -> Result<LiveInput> {
        let _g = self.create_input_lock.lock().await;
        let pk = PublicKey::from_slice(&user.pubkey)?;
        let live_input_name = pk.to_bech32()?;
        let response = self.client.create_live_input(&live_input_name).await?;
        if response.success {
            let response = response.result;
            self.db
                .update_user_external_id(user.id, &response.uid)
                .await?;
            self.live_input_cache
                .write()
                .await
                .insert(response.uid.clone(), response.clone());

            Ok(response)
        } else {
            bail!("Failed to create live input {:?}", response.errors.first());
        }
    }

    async fn fetch_user_live_input(&self, user: &User) -> Result<LiveInput> {
        let external_id = user.external_id.as_ref().unwrap_or(&user.stream_key);
        let response = self.client.get_live_input(external_id).await?;
        if response.success {
            self.live_input_cache
                .write()
                .await
                .insert(response.result.uid.clone(), response.result.clone());
            Ok(response.result)
        } else {
            bail!(
                "Failed to fetch live input, error {:?}",
                response.errors.first()
            );
        }
    }

    async fn get_user_live_input(&self, user: &User) -> Result<LiveInput> {
        let external_id = user.external_id.as_ref().unwrap_or(&user.stream_key);
        let cache = self.live_input_cache.read().await;
        if let Some(input) = cache.get(external_id) {
            return Ok(input.clone());
        }
        drop(cache);

        // try to load from API next
        // to maintain compat with the backend PR fallback to the stream key if not set
        if let Ok(i) = self.fetch_user_live_input(user).await {
            return Ok(i);
        }

        info!(
            "Creating input for user {}={}",
            user.id,
            hex::encode(&user.pubkey)
        );
        self.create_user_live_input(user).await
    }

    async fn get_user_live_input_by_input_id(&self, input_id: &str) -> Result<LiveInput> {
        let cache = self.live_input_cache.read().await;
        if let Some(input) = cache.get(input_id) {
            return Ok(input.clone());
        }
        drop(cache);

        // Check primary user external_id first, then fall back to custom key external_id
        let user = if let Some(user) = self.db.get_user_by_external_id(input_id).await? {
            user
        } else if let Some(key) = self.db.get_user_stream_key_by_external_id(input_id).await? {
            self.db.get_user(key.user_id).await?
        } else {
            bail!("No user or stream key found with external_id {}", input_id);
        };

        // try to load from API next
        if let Ok(response) = self.client.get_live_input(input_id).await {
            if response.success {
                self.live_input_cache
                    .write()
                    .await
                    .insert(response.result.uid.clone(), response.result.clone());
                return Ok(response.result);
            }
        }

        warn!("Creating input for non-new user {}", user.id);
        self.create_user_live_input(&user).await
    }

    pub fn check_streams(self, token: CancellationToken) -> JoinHandle<Result<()>> {
        tokio::spawn(async move {
            let mut timer = tokio::time::interval(Duration::from_secs(30));
            loop {
                select! {
                    _ = token.cancelled() => {
                        info!("CF check_streams shutdown");
                        return Ok(());
                    },
                    _ = timer.tick() => {
                       let live_streams = match self.db.list_live_streams().await {
                            Ok(s) => s,
                            Err(e) => {
                                warn!("Poller: failed to list live streams: {}, will retry next tick", e);
                                continue;
                            }
                        };
                        info!("Checking {} live streams..", live_streams.len());
                        for live_stream in live_streams {
                            let user = match self.db.get_user(live_stream.user_id).await {
                                Ok(u) => u,
                                Err(e) => {
                                    warn!("Poller: failed to fetch user {} for stream {}: {}", live_stream.user_id, live_stream.id, e);
                                    continue;
                                }
                            };
                            let input = if let Some(key_id) = live_stream.stream_key_id {
                                // Custom key (show) — look up the key's Cloudflare input
                                let key = match self.db.get_user_stream_key_by_id(key_id).await {
                                    Ok(k) => k,
                                    Err(e) => {
                                        warn!("Failed to fetch stream key {} for stream {}: {}", key_id, live_stream.id, e);
                                        continue;
                                    }
                                };
                                let external_id = match key.external_id.as_ref() {
                                    Some(id) => id,
                                    None => {
                                        warn!("Stream key {} has no external_id, skipping poll for stream {}", key_id, live_stream.id);
                                        continue;
                                    }
                                };
                                let response = match self.client.get_live_input(external_id).await {
                                    Ok(r) => r,
                                    Err(e) => {
                                        warn!("Poller: failed to fetch live input for stream key {}: {}", key_id, e);
                                        continue;
                                    }
                                };
                                if response.success {
                                    response.result
                                } else {
                                    warn!("Failed to fetch live input for stream key {}: {:?}", key_id, response.errors.first());
                                    continue;
                                }
                            } else {
                                // Default key — existing behavior
                                match self.fetch_user_live_input(&user).await {
                                    Ok(r) => r,
                                    Err(e) => {
                                        warn!("Failed to fetch live input for user {}: {}", live_stream.user_id, e);
                                        continue;
                                    }
                                }
                            };
                            if !input.status.as_ref().map(|s| s.is_connected()).unwrap_or(false) {
                                warn!("Database sync issue, live stream {} is supposed to be live but cloudflare input {} shows the status {:?}", live_stream.id, input.uid, input.status);
                                if let Err(e) = self.publish_stream_end(input).await {
                                    warn!("Failed to publish live input for user {}", e);
                                }
                            } else {
                                // Charge for time streamed since the last poll. Do this before
                                // anything else so a stream that has run out of funds is cut off
                                // promptly rather than after another publish cycle.
                                match self.bill_stream(&live_stream, &user).await {
                                    Ok(true) => {
                                        info!("Balance ran out for stream {}, ending stream", live_stream.id);
                                        if let Err(e) = self.publish_stream_end(input).await {
                                            warn!("Failed to end out-of-balance stream {}: {}", live_stream.id, e);
                                        }
                                        continue;
                                    }
                                    Ok(false) => {}
                                    Err(e) => {
                                        // Don't cut off a stream because billing failed; log and
                                        // retry next tick. Unbilled time is recovered then, since
                                        // billable_duration is derived from stream.duration.
                                        warn!("Poller: failed to bill stream {}: {}", live_stream.id, e);
                                    }
                                }
                                if let Err(e) = self.ensure_tracking_live(&input, &user, &live_stream).await {
                                    warn!("Poller: failed to ensure tracking for stream {}: {}", live_stream.id, e);
                                    continue;
                                }
                                let hls_url = match self.get_streaming_url(&live_stream, &input) {
                                    Ok(url) => url,
                                    Err(e) => {
                                        warn!("Poller: failed to get streaming URL for stream {}: {}", live_stream.id, e);
                                        continue;
                                    }
                                };
                                if let Some(hls_url) = hls_url {
                                    let viewer_count = self
                                        .viewer_count_tracker
                                        .get_viewer_count(&live_stream.id, &hls_url)
                                        .await;
                                    // Feed viewer count into stream manager so stream_to_event picks it up
                                    self.stream_manager
                                        .set_viewer_count(&live_stream.id, viewer_count as usize)
                                        .await;
                                    if self
                                        .should_publish_viewer_count(&live_stream.id, viewer_count)
                                        .await
                                    {
                                        match self
                                            .publish_stream_event(&live_stream, &user)
                                            .await
                                        {
                                            Ok(event) => {
                                                let mut updated_stream = live_stream.clone();
                                                updated_stream.event = Some(event.as_json());
                                                if let Err(e) = self.db.update_stream(&updated_stream).await {
                                                    warn!("Poller: failed to save viewer count update for stream {}: {}", live_stream.id, e);
                                                }
                                            }
                                            Err(e) => {
                                                warn!(
                                                    "Failed to publish viewer count update for stream {}: {}",
                                                    live_stream.id, e
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        })
    }

    /// Create a router to handle api requests internally
    pub fn make_router(&self) -> Router {
        Router::new()
            .route(
                Self::WEBHOOK_API_PATH,
                any(
                    async move |headers: HeaderMap, State(this): State<Self>, body: Bytes| {
                        info!(
                            "Got webhook payload: {:?}",
                            str::from_utf8(&body).unwrap_or(&format!("{:?}", body))
                        );
                        if str::from_utf8(&body)
                            .map(|s| s.contains("test message"))
                            .unwrap_or(false)
                        {
                            info!("Webhook test successful!");
                            return Ok(());
                        }
                        // todo: verify sig
                        if headers.get("Webhook-Signature").is_none() {
                            warn!("Webhook signature header missing");
                            //return Err(StatusCode::BAD_REQUEST);
                        }
                        if let Err(e) = this.handle_webhook(body).await {
                            error!("Error handling webhook: {}", e);
                            return Err(StatusCode::INTERNAL_SERVER_ERROR);
                        }
                        Ok(())
                    },
                ),
            )
            .with_state(self.clone())
    }

    async fn handle_webhook(&self, payload: Bytes) -> Result<()> {
        let payload = serde_json::from_slice(&payload)?;
        match payload {
            WebhookPayload::LiveInput(i) => {
                info!(
                    "Received Cloudflare webhook event: {} for input_id: {}",
                    i.data.event_type, i.data.input_id
                );

                // Map Cloudflare event types to our generic events
                match i.data.event_type.as_str() {
                    "live_input.connected" => {
                        let input = self
                            .get_user_live_input_by_input_id(&i.data.input_id)
                            .await?;
                        self.publish_stream_start(input).await?;
                    }
                    "live_input.disconnected" => {
                        let input = self
                            .get_user_live_input_by_input_id(&i.data.input_id)
                            .await?;
                        match self.publish_stream_end(input).await {
                            Ok(()) => {}
                            Err(e) if e.downcast_ref::<NoLiveStreams>().is_some() => {
                                info!(
                                    "Disconnect webhook received but stream already ended (likely ended by poller): {}",
                                    e
                                );
                            }
                            Err(e) => return Err(e),
                        }
                    }
                    t => {
                        warn!("Unknown Cloudflare event type: {}", t);
                    }
                };
            }
            WebhookPayload::VideoAsset(v) => {
                // Only process if the video is ready
                if v.status.state == "ready" {
                    info!(
                        "Cloudflare Video Asset ready for input_uid {}, recording: {} thumbnail: {}",
                        v.live_input, v.playback.hls, v.thumbnail
                    );
                    // Look up the stream that was produced by this CF Live Input.
                    // external_input_id is set at stream start, so this is a direct match.
                    let Some(mut stream) = self
                        .db
                        .get_stream_by_external_input_id(&v.live_input)
                        .await?
                    else {
                        warn!(
                            "No stream found for input {}, skipping Video Asset update",
                            v.live_input
                        );
                        return Ok(());
                    };
                    let user = self.db.get_user(stream.user_id).await?;
                    let download_url = get_download_url(&v, stream.title.as_deref());
                    if let Some(ref url) = download_url {
                        let mut enabled = false;
                        for attempt in 1..=3 {
                            match self.client.create_download(&v.uid).await {
                                Ok(resp) => {
                                    let status = &resp.result.default.status;
                                    info!(
                                        "create_download for video {} (attempt {}/3): CF status={}, percentComplete={}",
                                        v.uid,
                                        attempt,
                                        status,
                                        resp.result.default.percent_complete
                                    );
                                    if status == "ready" || status == "inprogress" {
                                        info!("Enabled MP4 download for video {}: {}", v.uid, url);
                                        enabled = true;
                                        break;
                                    }
                                }
                                Err(e) => {
                                    warn!(
                                        "create_download failed for {} (attempt {}/3): {}",
                                        v.uid, attempt, e
                                    );
                                }
                            }
                            // On failure or bad status, delete the broken asset before retrying
                            if attempt < 3 {
                                info!("Deleting broken download asset for {} before retry", v.uid);
                                if let Err(e) = self.client.delete_download(&v.uid).await {
                                    warn!("delete_download failed for {}: {}", v.uid, e);
                                }
                                tokio::time::sleep(std::time::Duration::from_secs(10)).await;
                            }
                        }
                        if !enabled {
                            warn!("Giving up on MP4 download for {} after 3 attempts", v.uid);
                        }
                    }
                    // A stream planned again has moved on from this recording
                    if stream.state != UserStreamState::Planned
                        && apply_video_asset_to_stream(&mut stream, &v)
                    {
                        let event = self
                            .publish_stream_event_with_download(
                                &stream,
                                &user,
                                download_url.as_deref(),
                            )
                            .await?;
                        stream.event = Some(event.as_json());
                        self.db.update_stream(&stream).await?;
                    }
                } else {
                    info!(
                        "Video Asset not ready yet (state: {}), ignoring",
                        v.status.state
                    );
                }
            }
            v => warn!("Unknown Webhook payload: {:?}", v),
        }
        Ok(())
    }

    async fn detect_endpoint(
        &self,
        connection: &ConnectionInfo,
        ingest_id: Option<u64>,
    ) -> Result<IngestEndpoint> {
        // TODO: allow user to select their default endpoint

        let endpoints = self.db.get_ingest_endpoints().await?;
        let selected = select_ingest_endpoint(&endpoints, ingest_id, &connection.app_name)?;
        Ok(selected.clone())
    }

    async fn publish_stream_start(&self, input: LiveInput) -> Result<()> {
        // Dedup guard: skip duplicate live_input.connected webhooks (CF delivers at-least-once)
        let mapped = self.get_mapped_stream(&input.uid).await?;
        if should_skip_duplicate_webhook(mapped.as_ref()) {
            info!(
                "Skipping duplicate live_input.connected webhook for input {}: stream {} is already Live",
                input.uid,
                mapped.unwrap().id
            );
            return Ok(());
        }

        let (user, stream_key_id) = self.resolve_user_and_key(&input).await?;
        let mut stream = self
            .resolve_or_create_stream(&user, &input, stream_key_id)
            .await?;

        // Publish the "live" event to Nostr. If publish fails, roll back the DB
        // row so we don't leave an orphaned Live stream with no Nostr event.
        match self.publish_stream_event(&stream, &user).await {
            Ok(stream_event) => {
                stream.event = Some(stream_event.as_json());
                self.db.update_stream(&stream).await?;
                if let Err(e) = self.sync_forward_outputs(user.id, &input.uid).await {
                    warn!(
                        "Failed to sync forwards for stream {} on input {}: {}",
                        stream.id, input.uid, e
                    );
                }
            }
            Err(e) => {
                warn!(
                    "Failed to publish stream start for stream {}, rolling back: {}",
                    stream.id, e
                );
                stream.state = UserStreamState::Ended;
                stream.ends = Some(Utc::now());
                self.db.update_stream(&stream).await?;
                self.remove_input_mapping(&input.uid).await;
                return Err(e);
            }
        }
        Ok(())
    }

    /// Make the input that just went live carry the user's enabled forwards,
    /// as the core overseer adds a forwarder egress per forward at stream start
    async fn sync_forward_outputs(&self, user_id: u64, input_uid: &str) -> Result<()> {
        let forwards = self.db.get_user_forwards(user_id).await?;
        let outputs = self.client.get_live_input_outputs(input_uid).await?;
        if !outputs.success {
            bail!("Failed to list outputs {:?}", outputs.errors.first());
        }
        let plan = plan_forward_outputs(&forwards, &outputs.result);
        for output_uid in plan.delete {
            if let Err(e) = self
                .client
                .delete_live_input_output(input_uid, &output_uid)
                .await
            {
                warn!(
                    "Failed to delete output {} on input {}: {}",
                    output_uid, input_uid, e
                );
            }
        }
        for (url, key) in plan.create {
            match self
                .client
                .create_live_input_output(input_uid, &url, &key)
                .await
            {
                Ok(r) if r.success => {}
                Ok(r) => warn!(
                    "Failed to create output on input {}: {:?}",
                    input_uid,
                    r.errors.first()
                ),
                Err(e) => warn!("Failed to create output on input {}: {}", input_uid, e),
            }
        }
        Ok(())
    }

    async fn ensure_tracking_live(
        &self,
        input: &LiveInput,
        user: &User,
        stream: &UserStream,
    ) -> Result<()> {
        let conn = ConnectionInfo {
            id: stream.id.parse()?,
            endpoint: "RTMPS".to_string(),
            ip_addr: "".to_string(),
            app_name: "cloudflare".to_string(),
            key: input.rtmps.stream_key.clone(),
        };
        let streaming = self.get_streaming_url(stream, input)?;
        self.stream_manager
            .add_active_stream(
                &hex::encode(&user.pubkey),
                user.id,
                0.0,   // FPS is never known
                "0x0", // Resolution is never known
                &conn,
                streaming.map(|s| vec![s]).unwrap_or_default(),
                stream.title.as_ref().map(|s| s.as_str()),
            )
            .await;
        Ok(())
    }

    async fn publish_stream_end(&self, input: LiveInput) -> Result<()> {
        let (user, stream_key_id) = self.resolve_user_and_key(&input).await?;

        // Find the live stream matching this key type
        let streams = self.db.get_user_live_streams(user.id).await?;
        let mut stream = streams
            .into_iter()
            .find(|s| s.stream_key_id == stream_key_id)
            .ok_or(NoLiveStreams {
                user_id: user.id,
                stream_key_id,
            })?;

        // Publish the "ended" event to Nostr before mutating any local state.
        // If publish fails, DB still says Live and the poller will retry next cycle.
        stream.state = UserStreamState::Ended;
        stream.ends = Some(Utc::now());
        let event = self.publish_stream_event(&stream, &user).await?;
        stream.event = Some(event.as_json());
        self.db.update_stream(&stream).await?;

        // Event published and DB updated — now clean up local state
        self.stream_manager.remove_active_stream(&stream.id).await;
        zap_stream_core::metrics::remove_playback_rate(&stream.id);

        info!("Stream ended {}", stream.id);
        self.remove_input_mapping(&input.uid).await;
        self.viewer_count_states.write().await.remove(&stream.id);
        self.viewer_count_tracker.remove(&stream.id).await;
        Ok(())
    }

    fn map_to_public_url(&self, path: &str) -> Result<Url> {
        let u: Url = self.public_url.parse()?;
        Ok(u.join(path)?)
    }

    pub fn get_streaming_url(
        &self,
        stream: &UserStream,
        input: &LiveInput,
    ) -> Result<Option<String>> {
        // replace the webrtc url path with the hls/video path
        // for some reason the hls path is not included in the live input details, and we
        // don't have another way to get the hostname part without replacing it with a fixed value
        let mut base_url: Url = input
            .webrtc_playback
            .as_ref()
            .context("webrtc url is missing")?
            .url
            .parse()?;
        match stream.state {
            UserStreamState::Live => {
                base_url.set_path(&format!("{}/manifest/video.m3u8", input.uid));
                return Ok(Some(base_url.to_string()));
            }
            UserStreamState::Ended => {
                // external_video_id is the Cloudflare video/recording UID
                if let Some(r) = &stream.external_video_id {
                    base_url.set_path(&format!("{}/manifest/video.m3u8", r));
                    return Ok(Some(base_url.to_string()));
                }
            }
            _ => {}
        }
        Ok(None)
    }

    async fn publish_stream_event_full(
        &self,
        stream: &UserStream,
        user: &User,
        download_url: Option<&str>,
    ) -> Result<Event> {
        let mut extra_tags = vec![
            Tag::parse(["p", hex::encode(&user.pubkey).as_str(), "", "host"])?,
            Tag::parse(["service", self.map_to_public_url("api/v1")?.as_str()])?,
        ];
        // A planned stream has no URL yet, and looking up the live input creates one if missing
        if stream.state != UserStreamState::Planned {
            // A stream records the input it went live on, which may be a custom key's
            let input = match &stream.external_input_id {
                Some(input_id) => self.get_user_live_input_by_input_id(input_id).await?,
                None => self.get_user_live_input(user).await?,
            };
            match (&stream.state, self.get_streaming_url(&stream, &input)?) {
                (&UserStreamState::Live, Some(u)) => {
                    extra_tags.push(Tag::parse(["streaming", u.as_str()])?)
                }
                (&UserStreamState::Ended, Some(u)) => {
                    extra_tags.push(Tag::parse(["recording", u.as_str()])?)
                }
                _ => {}
            }
        }
        if let Some(url) = download_url {
            extra_tags.push(Tag::parse(["download", url])?);
        }
        let alt_text = build_alt_text(&self.signer_pubkey, stream, &self.client_url)?;
        let ev = self
            .n53
            .stream_to_event(stream, extra_tags, Some(alt_text))
            .await?;
        self.n53.publish(&ev).await?;
        info!("Published stream event {}", ev.id.to_hex());
        Ok(ev)
    }

    pub async fn publish_stream_event(&self, stream: &UserStream, user: &User) -> Result<Event> {
        self.publish_stream_event_full(stream, user, None).await
    }

    async fn publish_stream_event_with_download(
        &self,
        stream: &UserStream,
        user: &User,
        download_url: Option<&str>,
    ) -> Result<Event> {
        self.publish_stream_event_full(stream, user, download_url)
            .await
    }

    /// Meter and charge a live stream for the time elapsed since it was last billed.
    ///
    /// Returns `true` if the user has run out of balance and the stream should be
    /// terminated. Streams on a zero-cost endpoint are always free and never cut off.
    async fn bill_stream(&self, stream: &UserStream, user: &User) -> Result<bool> {
        let endpoint_id = match stream.endpoint_id {
            Some(id) => id,
            None => {
                // Pre-existing streams may have no endpoint recorded; nothing to price
                // against, so leave them free rather than guessing a rate.
                warn!("Stream {} has no endpoint_id, skipping billing", stream.id);
                return Ok(false);
            }
        };
        let endpoint = self.db.get_ingest_endpoint(endpoint_id).await?;
        if endpoint.cost == 0 {
            return Ok(false);
        }

        let billable = billable_duration(stream, Utc::now(), MAX_BILLABLE_CATCHUP_SECS);
        if billable <= 0.0 {
            return Ok(false);
        }
        let cost = cost_for_duration(endpoint.cost, billable);

        let stream_uuid: Uuid = stream.id.parse()?;
        let balance = self
            .db
            .tick_stream(&stream_uuid, stream.user_id, billable, cost)
            .await?;

        info!(
            "Billed stream {} for {:.1}s ({} msats), user {} balance now {}",
            stream.id, billable, cost, user.id, balance
        );
        Ok(balance <= 0)
    }

    /// Re-publish the Nostr event for a stream after its metadata changed.
    async fn republish_stream_event(&self, stream_id: &Uuid) -> Result<()> {
        let mut stream = self.db.get_stream(stream_id).await?;
        let user = self.db.get_user(stream.user_id).await?;
        let event = self.publish_stream_event(&stream, &user).await?;
        stream.event = Some(event.as_json());
        self.db.update_stream(&stream).await?;
        Ok(())
    }

    async fn should_publish_viewer_count(&self, stream_id: &str, count: u32) -> bool {
        let mut states = self.viewer_count_states.write().await;
        let now = Utc::now();
        let min_update = chrono::Duration::minutes(self.min_update_minutes);
        match states.get_mut(stream_id) {
            Some(state) => {
                if count == state.last_published_count {
                    return false;
                }
                if now - state.last_update_time < min_update {
                    return false;
                }
                state.last_published_count = count;
                state.last_update_time = now;
                true
            }
            None => {
                states.insert(
                    stream_id.to_string(),
                    ViewerCountState {
                        last_published_count: count,
                        last_update_time: now,
                    },
                );
                true
            }
        }
    }

    /// Register the webhook handler if it's not already set
    pub async fn setup_webhook(&self) -> Result<()> {
        let mut url = Url::parse(&self.public_url)?;
        url.set_path(Self::WEBHOOK_API_PATH);

        // Check if webhook is already registered; treat errors (e.g. 404 on
        // fresh accounts with no webhook) as "not registered" and proceed to
        // create one.
        if let Ok(webhooks) = self.client.get_webhooks().await {
            if webhooks.success {
                if let Some(w) = webhooks.result {
                    if w.notification_url == url.as_str() {
                        info!("Stream webhook already registered: {}", url);
                        self.webhook_details.write().await.replace(w);
                        return Ok(());
                    }
                }
            }
        }

        let wh = self.client.create_webhook(url.to_string().as_str()).await?;
        info!("Stream webhook updated: {}", wh.result.notification_url);
        self.webhook_details.write().await.replace(wh.result);
        Ok(())
    }

    /// Ensure a Cloudflare Alerting notification policy exists for stream live
    /// input events (connected/disconnected). This is a separate system from the
    /// Stream webhook registered by `setup_webhook()`.
    pub async fn setup_notification_policy(&self) -> Result<()> {
        let mut url = Url::parse(&self.public_url)?;
        url.set_path(Self::WEBHOOK_API_PATH);
        let webhook_url = url.to_string();

        // Step 1: Find or create an alerting webhook destination matching our URL
        let destination_id =
            if let Ok(destinations) = self.client.get_alerting_webhook_destinations().await {
                if let Some(dest) = destinations
                    .result
                    .iter()
                    .find(|d| d.url.as_deref() == Some(&webhook_url))
                {
                    info!(
                        "Notification destination already registered: {}",
                        webhook_url
                    );
                    dest.id.clone()
                } else {
                    let dest = self
                        .client
                        .create_alerting_webhook_destination("ZS Core Webhook", &webhook_url)
                        .await?;
                    info!("Notification destination created: {}", webhook_url);
                    dest.result.id
                }
            } else {
                let dest = self
                    .client
                    .create_alerting_webhook_destination("ZS Core Webhook", &webhook_url)
                    .await?;
                info!("Notification destination created: {}", webhook_url);
                dest.result.id
            };

        // Step 2: Find or create a notification policy for stream_live_notifications
        // If a policy exists, update it to use our destination (handles switching
        // between environments). If not, create one.
        if let Ok(policies) = self.client.get_alerting_policies().await {
            if let Some(policy) = policies
                .result
                .iter()
                .find(|p| p.alert_type.as_deref() == Some("stream_live_notifications"))
            {
                // Update the existing policy to point to our destination
                self.client
                    .update_alerting_notification_policy(&policy.id, &destination_id)
                    .await?;
                info!("Notification policy updated: {}", webhook_url);
                return Ok(());
            }
        }

        self.client
            .create_alerting_notification_policy("Stream Live Notifications", &destination_id)
            .await?;
        info!("Notification policy created: {}", webhook_url);
        Ok(())
    }
}

#[async_trait]
impl ZapStreamApi for CfApiWrapper {
    async fn get_account(&self, auth: Nip98Auth) -> Result<AccountInfo> {
        let uid = self.db.upsert_user(&auth.pubkey).await?;
        let user = self.db.get_user(uid).await?;
        let input = self.get_user_live_input(&user).await?;

        // Get user forwards
        let forwards = self.db.get_user_forwards(uid).await?;
        let ingests = self.db.get_ingest_endpoints().await?;
        let ingest_endpoint = select_ingest_endpoint(&ingests, user.ingest_id, "")?;
        let endpoints = build_account_endpoints(
            &input,
            ingest_endpoint,
            self.custom_ingest_domain.as_deref(),
        );

        Ok(AccountInfo {
            endpoints,
            balance: user.balance / 1000,
            tos: AccountTos {
                accepted: user.tos_accepted.is_some(),
                link: resolve_tos_url(self.tos_url.as_deref()),
            },
            forwards: forwards
                .into_iter()
                .map(|f| ForwardDest {
                    id: f.id,
                    name: f.name,
                    disabled: f.disabled,
                })
                .collect(),
            details: Some(PatchEventDetails {
                title: user.title,
                summary: user.summary,
                image: user.image,
                tags: user
                    .tags
                    .map(|t| t.split(',').map(|s| s.to_string()).collect()),
                content_warning: user.content_warning,
                goal: user.goal,
            }),
            has_nwc: user.nwc.is_some(),
        })
    }

    async fn update_account(&self, auth: Nip98Auth, patch_account: PatchAccount) -> Result<()> {
        self.api_base.update_account(auth, patch_account).await
    }

    async fn update_event(&self, auth: Nip98Auth, patch: PatchEvent) -> Result<()> {
        // Republish the kind 30311 event immediately so metadata edits appear on
        // Nostr right away. Without this the change only lands on the next poller
        // publish (viewer-count driven), which can take several minutes or never.
        if self.api_base.update_event(auth, patch.clone()).await?
            && let Some(id) = patch.id
            && let Ok(uuid) = id.parse::<Uuid>()
            && let Err(e) = self.republish_stream_event(&uuid).await
        {
            warn!("Failed to republish nostr event for stream {}: {}", uuid, e);
        }
        Ok(())
    }

    async fn delete_event(&self, auth: Nip98Auth, stream_id: Uuid) -> Result<()> {
        self.api_base.delete_event(auth, stream_id).await
    }

    async fn create_forward(
        &self,
        auth: Nip98Auth,
        req: ForwardRequest,
    ) -> Result<ForwardResponse> {
        // outputs need the stream key split off the url, reject targets without one
        split_forward_target(&req.target)?;
        // outputs are attached to whichever input goes live, see sync_forward_outputs
        let fwd_id = self
            .api_base
            .create_forward(auth.pubkey, &req.name, &req.target)
            .await?;
        Ok(ForwardResponse { id: fwd_id })
    }

    async fn delete_forward(&self, auth: Nip98Auth, forward_id: u64) -> Result<()> {
        let uid = self.db.upsert_user(&auth.pubkey).await?;
        let Some(fwd) = self.db.get_user_forward(forward_id).await? else {
            bail!("Forward not found");
        };
        if fwd.user_id != uid {
            bail!("Forward not found");
        }
        self.db.delete_forward(uid, forward_id).await?;
        Ok(())
    }

    async fn update_forward(
        &self,
        auth: Nip98Auth,
        id: u64,
        req: UpdateForwardRequest,
    ) -> Result<ForwardResponse> {
        let uid = self.db.upsert_user(&auth.pubkey).await?;
        let Some(fwd) = self.db.get_user_forward(id).await? else {
            bail!("Forward not found");
        };
        if fwd.user_id != uid {
            bail!("Forward not found");
        }
        self.api_base
            .update_forward(auth.pubkey, id, req.disabled)
            .await?;
        Ok(ForwardResponse { id })
    }

    async fn get_balance_history(
        &self,
        auth: Nip98Auth,
        page: u32,
        page_size: u32,
    ) -> Result<HistoryResponse> {
        self.api_base
            .get_balance_history(auth, page, page_size)
            .await
    }

    async fn get_stream_keys(&self, auth: Nip98Auth) -> Result<Vec<StreamKey>> {
        let uid = self.db.upsert_user(&auth.pubkey).await?;
        let keys = self.db.get_user_stream_keys(uid).await?;
        let mut out = Vec::with_capacity(keys.len());
        for key in keys {
            let Some(external_id) = key.external_id.as_deref() else {
                out.push(build_stream_key(&key, key.key.clone()));
                continue;
            };
            match self.client.get_live_input(external_id).await {
                Ok(response) => {
                    out.push(build_stream_key(&key, response.result.rtmps.stream_key));
                }
                Err(e) => {
                    warn!(
                        "Failed to fetch live input for key {} (external_id={}): {}",
                        key.id, external_id, e
                    );
                    out.push(build_stream_key(&key, key.key.clone()));
                }
            }
        }
        let mut events = self.api_base.get_stream_key_events(uid).await?;
        for key in out.iter_mut() {
            key.stream = events.remove(&key.stream_id);
        }
        Ok(out)
    }

    async fn create_stream_key(
        &self,
        auth: Nip98Auth,
        req: CreateStreamKeyRequest,
    ) -> Result<CreateStreamKeyResponse> {
        let planned = is_planned(&req.status)?;
        let uid = self.db.upsert_user(&auth.pubkey).await?;
        let stream_id = Uuid::new_v4();
        let pk = PublicKey::from_slice(&auth.pubkey)?;
        let live_input_name = format!("{}-{}", pk.to_bech32()?, stream_id);
        let response = self.client.create_live_input(&live_input_name).await?;
        let input = response.result;
        // If DB writes below fail, this CF Live Input becomes a "ghost" — it exists
        // on Cloudflare but has no DB reference. This is intentional: ghost inputs are
        // harmless (no quota cost, no billing), and deleting CF inputs risks breaking
        // active stream key references that cannot be recovered.

        let mut new_stream = zap_stream_db::UserStream {
            id: stream_id.to_string(),
            user_id: uid,
            starts: req.starts.unwrap_or_else(Utc::now),
            ends: req.ends,
            state: zap_stream_db::UserStreamState::Planned,
            title: req.event.title,
            summary: req.event.summary,
            image: req.event.image,
            tags: req.event.tags.map(|t| t.join(",")),
            content_warning: req.event.content_warning,
            goal: req.event.goal,
            ..Default::default()
        };

        self.db.insert_stream(&new_stream).await?;

        let key_id = self
            .db
            .create_stream_key(
                uid,
                &input.rtmps.stream_key,
                Some(&input.uid),
                req.expires,
                &stream_id.to_string(),
            )
            .await?;

        new_stream.stream_key_id = Some(key_id);
        self.db.update_stream(&new_stream).await?;

        let mut event = None;
        if planned {
            match self.republish_stream_event(&stream_id).await {
                Ok(()) => event = self.db.get_stream(&stream_id).await?.event,
                Err(e) => warn!(
                    "Failed to publish nostr event for stream {}: {}",
                    stream_id, e
                ),
            }
        }

        Ok(CreateStreamKeyResponse {
            key: input.rtmps.stream_key,
            event,
        })
    }

    async fn delete_stream_key(&self, _auth: Nip98Auth, _key_id: u64) -> Result<()> {
        bail!("Not supported");
    }

    async fn topup(
        &self,
        pubkey: [u8; 32],
        amount: u64,
        zap: Option<String>,
    ) -> Result<TopupResponse> {
        self.api_base.topup(pubkey, amount, zap).await
    }

    async fn search_games(&self, _q: String) -> Result<Vec<GameInfo>> {
        todo!()
    }

    async fn get_game(&self, _id: String) -> Result<GameInfo> {
        todo!()
    }
}

/// Upper bound on how much un-billed time a single poll tick may charge for.
///
/// Billable time is derived from wall-clock elapsed minus already-billed duration, so a
/// service restart, a long GC pause, or a stream that predates billing would otherwise
/// produce one huge retroactive charge. Clamping to a few poll intervals means missed
/// ticks are still recovered, but the worst case is bounded.
const MAX_BILLABLE_CATCHUP_SECS: f32 = 120.0;

/// Seconds of stream time that have not yet been billed.
///
/// Derived from the DB (`starts` vs accumulated `duration`) rather than in-memory state so
/// that it survives restarts and never double-charges: `tick_stream` advances `duration` by
/// exactly what was billed.
fn billable_duration(stream: &UserStream, now: DateTime<Utc>, max_catchup: f32) -> f32 {
    let elapsed = (now - stream.starts).num_milliseconds() as f32 / 1000.0;
    let unbilled = elapsed - stream.duration;
    unbilled.clamp(0.0, max_catchup)
}

/// Cost in msats for `duration_secs` at `cost_per_minute` msats/min.
fn cost_for_duration(cost_per_minute: u64, duration_secs: f32) -> i64 {
    let cost = (cost_per_minute as f64 * (duration_secs as f64 / 60.0)).round();
    if cost.is_finite() && cost > 0.0 {
        cost as i64
    } else {
        0
    }
}

fn resolve_tos_url(tos_url: Option<&str>) -> String {
    match tos_url {
        Some(url) if !url.trim().is_empty() => url.to_string(),
        _ => "https://zap.stream/tos".to_string(),
    }
}

fn resolve_client_url(client_url: Option<&str>) -> String {
    match client_url {
        Some(url) if !url.trim().is_empty() => url.trim_end_matches('/').to_string(),
        _ => "https://zap.stream".to_string(),
    }
}

fn build_alt_text(pubkey: &PublicKey, stream: &UserStream, client_url: &str) -> Result<String> {
    let coord = Coordinate::new(Kind::LiveEvent, *pubkey).identifier(&stream.id);
    Ok(format!(
        "Watch live on {}/{}",
        client_url,
        nostr_sdk::nips::nip19::Nip19Coordinate {
            coordinate: coord,
            relays: vec![]
        }
        .to_bech32()?
    ))
}

#[cfg(test)]
mod tests {
    use super::{
        ForwardOutputPlan, ViewerCountTracker, apply_custom_ingest_domain,
        apply_video_asset_to_stream, billable_duration, build_account_endpoints, build_alt_text,
        build_stream_key, cost_for_duration, get_download_url, plan_forward_outputs,
        resolve_client_url, resolve_tos_url, select_ingest_endpoint, should_skip_duplicate_webhook,
        slugify_title, split_forward_target,
    };
    use crate::cloudflare::LiveInputOutput;
    use crate::cloudflare::{
        LiveInput, Playback, RtmpsEndpoint, SrtEndpoint, VideoAssetStatus, VideoAssetWebhook,
    };
    use chrono::Utc;
    use mockito::Server;
    use nostr_sdk::Keys;
    use std::time::Duration;
    use zap_stream_db::IngestEndpoint;
    use zap_stream_db::UserStream;
    use zap_stream_db::UserStreamForward;
    use zap_stream_db::UserStreamKey;
    use zap_stream_db::UserStreamState;

    fn sample_ingests() -> Vec<IngestEndpoint> {
        vec![
            IngestEndpoint {
                id: 1,
                name: "Good".to_string(),
                cost: 2500,
                capabilities: Some("variant:2160:20000000,variant:1440:12000000".to_string()),
            },
            IngestEndpoint {
                id: 2,
                name: "Basic".to_string(),
                cost: 0,
                capabilities: Some("variant:source".to_string()),
            },
        ]
    }

    fn sample_input() -> LiveInput {
        LiveInput {
            uid: "input-uid".to_string(),
            rtmps: RtmpsEndpoint {
                url: "rtmps://live.cloudflare.com:443/live/".to_string(),
                stream_key: "stream-key".to_string(),
            },
            rtmps_playback: None,
            srt: None,
            srt_playback: None,
            webrtc: None,
            webrtc_playback: None,
            status: None,
            created: "2025-01-01T00:00:00Z".to_string(),
            modified: None,
            meta: None,
            recording: None,
            delete_recording_after_days: None,
        }
    }

    fn sample_stream() -> UserStream {
        UserStream {
            id: "stream-id".to_string(),
            user_id: 1,
            starts: chrono::Utc::now(),
            ends: None,
            state: UserStreamState::Planned,
            title: None,
            summary: None,
            image: None,
            thumb: None,
            tags: None,
            content_warning: None,
            goal: None,
            pinned: None,
            cost: 0,
            duration: 0.0,
            fee: None,
            event: None,
            endpoint_id: None,
            node_name: None,
            stream_key_id: None,
            external_video_id: None,
            external_input_id: None,
        }
    }

    #[test]
    fn select_ingest_endpoint_prefers_ingest_id_then_app_name() {
        let endpoints = sample_ingests();
        let matched = select_ingest_endpoint(&endpoints, Some(2), "basic").unwrap();
        assert_eq!(matched.id, 2);

        let fallback = select_ingest_endpoint(&endpoints, None, "cloudflare").unwrap();
        assert_eq!(fallback.id, 2);
    }

    #[test]
    fn build_account_endpoints_uses_ingest_cost() {
        let ingest = sample_ingests().into_iter().find(|e| e.id == 2).unwrap();
        let endpoints = build_account_endpoints(&sample_input(), &ingest, None);

        assert_eq!(endpoints.len(), 1);
        assert_eq!(endpoints[0].name, "RTMPS-Basic");
        assert_eq!(endpoints[0].cost.rate, 0.0);
        assert_eq!(endpoints[0].key, "stream-key");
    }

    #[test]
    fn build_account_endpoints_applies_custom_ingest_domain() {
        let ingest = sample_ingests().into_iter().find(|e| e.id == 2).unwrap();
        let endpoints = build_account_endpoints(&sample_input(), &ingest, Some("custom.domain"));

        assert_eq!(endpoints[0].url, "rtmps://custom.domain:443/live/");
    }

    #[test]
    fn build_account_endpoints_ignores_srt_when_disabled() {
        let ingest = sample_ingests().into_iter().find(|e| e.id == 2).unwrap();
        let mut input = sample_input();
        input.srt = Some(SrtEndpoint {
            url: "srt://live.cloudflare.com:778".to_string(),
            stream_id: "test-stream-id".to_string(),
            passphrase: "test-passphrase".to_string(),
        });

        let endpoints = build_account_endpoints(&input, &ingest, None);

        // SRT endpoint is currently disabled (commented out in build_account_endpoints)
        assert_eq!(endpoints.len(), 1);
        assert_eq!(endpoints[0].name, "RTMPS-Basic");
    }

    #[test]
    fn build_account_endpoints_omits_srt_when_absent() {
        let ingest = sample_ingests().into_iter().find(|e| e.id == 2).unwrap();
        let endpoints = build_account_endpoints(&sample_input(), &ingest, None);

        assert_eq!(endpoints.len(), 1);
        assert_eq!(endpoints[0].name, "RTMPS-Basic");
    }

    #[test]
    fn build_account_endpoints_applies_custom_domain_to_rtmps() {
        let ingest = sample_ingests().into_iter().find(|e| e.id == 2).unwrap();
        let mut input = sample_input();
        input.srt = Some(SrtEndpoint {
            url: "srt://live.cloudflare.com:778".to_string(),
            stream_id: "test-stream-id".to_string(),
            passphrase: "test-passphrase".to_string(),
        });

        let endpoints = build_account_endpoints(&input, &ingest, Some("custom.domain"));

        // SRT endpoint is currently disabled, only RTMPS with custom domain
        assert_eq!(endpoints.len(), 1);
        assert_eq!(endpoints[0].url, "rtmps://custom.domain:443/live/");
    }

    #[test]
    fn build_stream_key_uses_provided_value() {
        let created = Utc::now();
        let expires = created + chrono::Duration::hours(1);
        let row = UserStreamKey {
            id: 10,
            user_id: 1,
            key: "input-uid".to_string(),
            external_id: Some("cf-uid".to_string()),
            created,
            expires: Some(expires),
            stream_id: "stream-id".to_string(),
        };
        let mapped = build_stream_key(&row, "stream-key".to_string());

        assert_eq!(mapped.id, 10);
        assert_eq!(mapped.key, "stream-key");
        assert_eq!(mapped.created, created.timestamp());
        assert_eq!(mapped.expires, Some(expires.timestamp()));
        assert_eq!(mapped.stream_id, "stream-id");
    }

    #[test]
    fn apply_custom_ingest_domain_ignores_empty_or_localhost() {
        let input = sample_input();
        assert_eq!(
            apply_custom_ingest_domain(&input.rtmps.url, None),
            "rtmps://live.cloudflare.com:443/live/"
        );
        assert_eq!(
            apply_custom_ingest_domain(&input.rtmps.url, Some("")),
            "rtmps://live.cloudflare.com:443/live/"
        );
        assert_eq!(
            apply_custom_ingest_domain(&input.rtmps.url, Some("localhost")),
            "rtmps://live.cloudflare.com:443/live/"
        );
    }

    #[test]
    fn resolve_tos_url_prefers_configured_value() {
        assert_eq!(
            resolve_tos_url(Some("https://tos.example")),
            "https://tos.example"
        );
        assert_eq!(resolve_tos_url(None), "https://zap.stream/tos");
    }

    #[test]
    fn resolve_client_url_prefers_configured_value() {
        assert_eq!(
            resolve_client_url(Some("https://client.example")),
            "https://client.example"
        );
        assert_eq!(
            resolve_client_url(Some("https://client.example/")),
            "https://client.example"
        );
        assert_eq!(resolve_client_url(None), "https://zap.stream");
    }

    #[test]
    fn build_alt_text_uses_configured_client_url() {
        let keys = Keys::generate();
        let alt_text = build_alt_text(
            &keys.public_key(),
            &sample_stream(),
            "https://client.example",
        )
        .unwrap();

        assert!(alt_text.starts_with("Watch live on https://client.example/"));
    }

    #[test]
    fn apply_video_asset_to_stream_updates_fields() {
        let mut stream = UserStream::default();
        let asset = VideoAssetWebhook {
            uid: "video-uid".to_string(),
            thumbnail: "https://example.com/thumb.jpg".to_string(),
            duration: 12.0,
            playback: Playback {
                hls: "https://example.com/video.m3u8".to_string(),
                dash: "https://example.com/video.mpd".to_string(),
            },
            live_input: "input-uid".to_string(),
            status: VideoAssetStatus {
                state: "ready".to_string(),
            },
        };

        let changed = apply_video_asset_to_stream(&mut stream, &asset);
        assert!(changed);
        assert_eq!(stream.external_video_id.as_deref(), Some("video-uid"));
        assert_eq!(
            stream.thumb.as_deref(),
            Some("https://example.com/thumb.jpg")
        );
    }

    #[test]
    fn apply_video_asset_to_stream_is_idempotent() {
        let mut stream = UserStream {
            external_video_id: Some("video-uid".to_string()),
            thumb: Some("https://example.com/thumb.jpg".to_string()),
            ..Default::default()
        };
        let asset = VideoAssetWebhook {
            uid: "video-uid".to_string(),
            thumbnail: "https://example.com/thumb.jpg".to_string(),
            duration: 12.0,
            playback: Playback {
                hls: "https://example.com/video.m3u8".to_string(),
                dash: "https://example.com/video.mpd".to_string(),
            },
            live_input: "input-uid".to_string(),
            status: VideoAssetStatus {
                state: "ready".to_string(),
            },
        };

        let changed = apply_video_asset_to_stream(&mut stream, &asset);
        assert!(!changed);
    }

    #[test]
    fn apply_video_asset_to_stream_updates_only_external_video_id() {
        let mut stream = UserStream {
            external_video_id: Some("old-uid".to_string()),
            thumb: Some("https://example.com/thumb.jpg".to_string()),
            ..Default::default()
        };
        let asset = VideoAssetWebhook {
            uid: "video-uid".to_string(),
            thumbnail: "https://example.com/thumb.jpg".to_string(),
            duration: 12.0,
            playback: Playback {
                hls: "https://example.com/video.m3u8".to_string(),
                dash: "https://example.com/video.mpd".to_string(),
            },
            live_input: "input-uid".to_string(),
            status: VideoAssetStatus {
                state: "ready".to_string(),
            },
        };

        let changed = apply_video_asset_to_stream(&mut stream, &asset);
        assert!(changed);
        assert_eq!(stream.external_video_id.as_deref(), Some("video-uid"));
        assert_eq!(
            stream.thumb.as_deref(),
            Some("https://example.com/thumb.jpg")
        );
    }

    #[test]
    fn apply_video_asset_to_stream_updates_only_thumb() {
        let mut stream = UserStream {
            external_video_id: Some("video-uid".to_string()),
            thumb: Some("https://example.com/old.jpg".to_string()),
            ..Default::default()
        };
        let asset = VideoAssetWebhook {
            uid: "video-uid".to_string(),
            thumbnail: "https://example.com/thumb.jpg".to_string(),
            duration: 12.0,
            playback: Playback {
                hls: "https://example.com/video.m3u8".to_string(),
                dash: "https://example.com/video.mpd".to_string(),
            },
            live_input: "input-uid".to_string(),
            status: VideoAssetStatus {
                state: "ready".to_string(),
            },
        };

        let changed = apply_video_asset_to_stream(&mut stream, &asset);
        assert!(changed);
        assert_eq!(stream.external_video_id.as_deref(), Some("video-uid"));
        assert_eq!(
            stream.thumb.as_deref(),
            Some("https://example.com/thumb.jpg")
        );
    }

    #[test]
    fn get_download_url_constructs_mp4_path() {
        let asset = VideoAssetWebhook {
            uid: "video-uid-abc".to_string(),
            thumbnail: "https://example.com/thumb.jpg".to_string(),
            duration: 600.0, // 10 minutes
            playback: Playback {
                hls: "https://customer-test.cloudflarestream.com/video-uid-abc/manifest/video.m3u8"
                    .to_string(),
                dash: "https://customer-test.cloudflarestream.com/video-uid-abc/manifest/video.mpd"
                    .to_string(),
            },
            live_input: "input-uid".to_string(),
            status: VideoAssetStatus {
                state: "ready".to_string(),
            },
        };

        let url = get_download_url(&asset, None);
        assert_eq!(
            url,
            Some(
                "https://customer-test.cloudflarestream.com/video-uid-abc/downloads/default.mp4"
                    .to_string()
            )
        );
    }

    #[test]
    fn get_download_url_with_title_appends_filename() {
        let asset = VideoAssetWebhook {
            uid: "video-uid-abc".to_string(),
            thumbnail: "https://example.com/thumb.jpg".to_string(),
            duration: 600.0,
            playback: Playback {
                hls: "https://customer-test.cloudflarestream.com/video-uid-abc/manifest/video.m3u8"
                    .to_string(),
                dash: "https://customer-test.cloudflarestream.com/video-uid-abc/manifest/video.mpd"
                    .to_string(),
            },
            live_input: "input-uid".to_string(),
            status: VideoAssetStatus {
                state: "ready".to_string(),
            },
        };

        let url = get_download_url(&asset, Some("My Cool Stream!"));
        assert_eq!(
            url,
            Some("https://customer-test.cloudflarestream.com/video-uid-abc/downloads/default.mp4?filename=my-cool-stream".to_string())
        );
    }

    #[test]
    fn get_download_url_skips_recordings_over_4_hours() {
        let asset = VideoAssetWebhook {
            uid: "video-uid-long".to_string(),
            thumbnail: "https://example.com/thumb.jpg".to_string(),
            duration: 14401.0, // just over 4 hours
            playback: Playback {
                hls:
                    "https://customer-test.cloudflarestream.com/video-uid-long/manifest/video.m3u8"
                        .to_string(),
                dash:
                    "https://customer-test.cloudflarestream.com/video-uid-long/manifest/video.mpd"
                        .to_string(),
            },
            live_input: "input-uid".to_string(),
            status: VideoAssetStatus {
                state: "ready".to_string(),
            },
        };

        let url = get_download_url(&asset, None);
        assert_eq!(url, None);
    }

    #[test]
    fn get_download_url_allows_exactly_4_hours() {
        let asset = VideoAssetWebhook {
            uid: "video-uid-exact".to_string(),
            thumbnail: "https://example.com/thumb.jpg".to_string(),
            duration: 14400.0, // exactly 4 hours
            playback: Playback {
                hls:
                    "https://customer-test.cloudflarestream.com/video-uid-exact/manifest/video.m3u8"
                        .to_string(),
                dash:
                    "https://customer-test.cloudflarestream.com/video-uid-exact/manifest/video.mpd"
                        .to_string(),
            },
            live_input: "input-uid".to_string(),
            status: VideoAssetStatus {
                state: "ready".to_string(),
            },
        };

        let url = get_download_url(&asset, Some("Exactly 4h Stream"));
        assert_eq!(
            url,
            Some("https://customer-test.cloudflarestream.com/video-uid-exact/downloads/default.mp4?filename=exactly-4h-stream".to_string())
        );
    }

    #[test]
    fn slugify_title_handles_special_characters() {
        assert_eq!(slugify_title("Hello World!"), "hello-world");
        assert_eq!(slugify_title("My  Stream -- Live"), "my-stream-live");
        assert_eq!(slugify_title("test"), "test");
        assert_eq!(slugify_title(""), "");
        assert_eq!(slugify_title("café & más"), "caf-m-s");
        assert_eq!(slugify_title("under_score test"), "under_score-test");
    }

    #[tokio::test]
    async fn viewer_count_cache() {
        let mut server = Server::new_async().await;
        let views_path = "/stream-uid/views";
        let mock = server
            .mock("GET", views_path)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"liveViewers": 12}"#)
            .expect(1)
            .create_async()
            .await;
        let hls_url = format!("{}/stream-uid/manifest/video.m3u8", server.url());
        let tracker = ViewerCountTracker::new(Duration::from_secs(30));

        let first = tracker.get_viewer_count("stream-1", &hls_url).await;
        let second = tracker.get_viewer_count("stream-1", &hls_url).await;

        assert!(first > 0);
        assert_eq!(first, second);
        mock.assert_async().await;
    }

    #[test]
    fn billable_duration_charges_only_unbilled_time() {
        let mut stream = sample_stream();
        let now = Utc::now();
        stream.starts = now - chrono::Duration::seconds(90);
        stream.duration = 60.0;
        // 90s elapsed, 60s already billed -> 30s outstanding
        assert!((billable_duration(&stream, now, 120.0) - 30.0).abs() < 0.1);
    }

    #[test]
    fn billable_duration_is_clamped_for_long_gaps() {
        let mut stream = sample_stream();
        let now = Utc::now();
        // Stream predates billing entirely: 10h elapsed, nothing billed
        stream.starts = now - chrono::Duration::hours(10);
        stream.duration = 0.0;
        assert_eq!(billable_duration(&stream, now, 120.0), 120.0);
    }

    #[test]
    fn billable_duration_never_negative_when_over_billed() {
        let mut stream = sample_stream();
        let now = Utc::now();
        stream.starts = now - chrono::Duration::seconds(30);
        stream.duration = 100.0;
        assert_eq!(billable_duration(&stream, now, 120.0), 0.0);
    }

    #[test]
    fn cost_for_duration_matches_rate_per_minute() {
        // 1 sat/min == 1000 msats/min, billed for exactly one minute
        assert_eq!(cost_for_duration(1000, 60.0), 1000);
        // A 30s poll tick costs half a minute
        assert_eq!(cost_for_duration(1000, 30.0), 500);
    }

    #[test]
    fn cost_for_duration_is_zero_for_free_or_empty() {
        assert_eq!(cost_for_duration(0, 60.0), 0);
        assert_eq!(cost_for_duration(1000, 0.0), 0);
        assert_eq!(cost_for_duration(1000, f32::NAN), 0);
    }

    #[test]
    fn skip_duplicate_when_stream_is_live() {
        let stream = UserStream {
            state: UserStreamState::Live,
            ..sample_stream()
        };
        assert!(should_skip_duplicate_webhook(Some(&stream)));
    }

    #[test]
    fn allow_webhook_when_no_mapped_stream() {
        assert!(!should_skip_duplicate_webhook(None));
    }

    #[test]
    fn allow_webhook_when_mapped_stream_ended() {
        let stream = UserStream {
            state: UserStreamState::Ended,
            ..sample_stream()
        };
        assert!(!should_skip_duplicate_webhook(Some(&stream)));
    }

    #[test]
    fn allow_webhook_when_mapped_stream_planned() {
        let stream = UserStream {
            state: UserStreamState::Planned,
            ..sample_stream()
        };
        assert!(!should_skip_duplicate_webhook(Some(&stream)));
    }

    fn forward(id: u64, target: &str, disabled: bool) -> UserStreamForward {
        UserStreamForward {
            id,
            user_id: 1,
            name: format!("fwd-{}", id),
            target: target.to_string(),
            disabled,
            external_id: None,
        }
    }

    fn output(uid: &str, url: &str, key: &str, enabled: bool) -> LiveInputOutput {
        LiveInputOutput {
            enabled,
            stream_key: key.to_string(),
            uid: uid.to_string(),
            url: url.to_string(),
        }
    }

    #[test]
    fn split_forward_target_separates_stream_key() {
        let (url, key) =
            split_forward_target("rtmps://a.rtmps.youtube.com:443/live2/abcd-1234").unwrap();
        assert_eq!(url, "rtmps://a.rtmps.youtube.com:443/live2");
        assert_eq!(key, "abcd-1234");
    }

    #[test]
    fn split_forward_target_rejects_missing_path() {
        assert!(split_forward_target("rtmp://host").is_err());
        assert!(split_forward_target("not a url").is_err());
    }

    #[test]
    fn split_forward_target_rejects_empty_stream_key() {
        assert!(split_forward_target("rtmp://host/app/").is_err());
        assert!(split_forward_target("rtmp://host/").is_err());
    }

    #[test]
    fn plan_creates_enabled_forwards_on_empty_input() {
        let forwards = vec![
            forward(1, "rtmp://yt.example/live2/key1", false),
            forward(2, "rtmp://tw.example/app/key2", true),
        ];
        let plan = plan_forward_outputs(&forwards, &[]);
        assert_eq!(
            plan,
            ForwardOutputPlan {
                create: vec![("rtmp://yt.example/live2".to_string(), "key1".to_string())],
                delete: vec![],
            }
        );
    }

    #[test]
    fn plan_keeps_matching_outputs_and_deletes_the_rest() {
        let forwards = vec![
            forward(1, "rtmp://yt.example/live2/key1", false),
            forward(2, "rtmp://tw.example/app/key2", false),
        ];
        let outputs = vec![
            output("o1", "rtmp://yt.example/live2", "key1", true),
            output("o2", "rtmp://old.example/app", "gone", true),
        ];
        let plan = plan_forward_outputs(&forwards, &outputs);
        assert_eq!(
            plan,
            ForwardOutputPlan {
                create: vec![("rtmp://tw.example/app".to_string(), "key2".to_string())],
                delete: vec!["o2".to_string()],
            }
        );
    }

    #[test]
    fn plan_deletes_outputs_of_disabled_forwards() {
        let forwards = vec![forward(1, "rtmp://yt.example/live2/key1", true)];
        let outputs = vec![output("o1", "rtmp://yt.example/live2", "key1", true)];
        let plan = plan_forward_outputs(&forwards, &outputs);
        assert_eq!(plan.create, Vec::<(String, String)>::new());
        assert_eq!(plan.delete, vec!["o1".to_string()]);
    }

    #[test]
    fn plan_replaces_disabled_output_of_enabled_forward() {
        let forwards = vec![forward(1, "rtmp://yt.example/live2/key1", false)];
        let outputs = vec![output("o1", "rtmp://yt.example/live2", "key1", false)];
        let plan = plan_forward_outputs(&forwards, &outputs);
        assert_eq!(
            plan,
            ForwardOutputPlan {
                create: vec![("rtmp://yt.example/live2".to_string(), "key1".to_string())],
                delete: vec!["o1".to_string()],
            }
        );
    }

    #[test]
    fn plan_is_a_no_op_when_input_is_in_sync() {
        let forwards = vec![forward(1, "rtmp://yt.example/live2/key1", false)];
        let outputs = vec![output("o1", "rtmp://yt.example/live2", "key1", true)];
        assert_eq!(
            plan_forward_outputs(&forwards, &outputs),
            ForwardOutputPlan::default()
        );
    }

    #[test]
    fn plan_skips_forwards_core_would_skip() {
        let forwards = vec![
            forward(1, "rtmp://127.0.0.1/app/key1", false),
            forward(2, "rtmp://localhost/app/key2", false),
            forward(3, "http://yt.example/live2/key3", false),
        ];
        assert_eq!(
            plan_forward_outputs(&forwards, &[]),
            ForwardOutputPlan::default()
        );
    }

    #[test]
    fn plan_skips_forwards_with_invalid_targets() {
        let forwards = vec![forward(1, "rtmp://host", false)];
        assert_eq!(
            plan_forward_outputs(&forwards, &[]),
            ForwardOutputPlan::default()
        );
    }
}
