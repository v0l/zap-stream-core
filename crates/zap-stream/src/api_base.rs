use crate::payments::{PaymentBackends, TopupSource};
use crate::user_history_to_api_model;
use anyhow::Result;
use anyhow::{bail, ensure};
use chrono::{DateTime, Utc};
use nostr_sdk::Client;
use nostr_sdk::prelude::{EventDeletionRequest, NostrWalletConnectUri};
use nwc::NostrWalletConnect;
use payments_rs::lightning::{AddInvoiceRequest, LightningNode};
use std::collections::HashMap;
use std::sync::Arc;
use tracing::{info, warn};
use uuid::Uuid;
use zap_stream_api_common::{
    CreateStreamKeyRequest, CreateStreamKeyResponse, HistoryEntry, HistoryResponse, Nip98Auth,
    PatchAccount, PatchEvent, StreamKey, TopupResponse,
};
use zap_stream_core::forward_target::{
    Resolver, redact_target, system_resolver, validate_target_with,
};
use zap_stream_db::{UserStream, UserStreamState, ZapStreamDb};

/// Convert a list of tags into a comma-separated CSV string.
/// Filters out empty/whitespace-only tags, and returns None if no tags remain.
pub(crate) fn tags_to_csv(tags: Vec<String>) -> Option<String> {
    let filtered: Vec<String> = tags
        .into_iter()
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .collect();
    if filtered.is_empty() {
        None
    } else {
        Some(filtered.join(","))
    }
}

/// Whether a request asks for its stream to be published as planned (NIP-53 `status`)
pub fn is_planned(status: &Option<String>) -> Result<bool> {
    match status.as_deref() {
        None => Ok(false),
        Some("planned") => Ok(true),
        Some(s) => bail!("Unsupported status: {}", s),
    }
}

fn apply_stream_patch(stream: &mut UserStream, patch: PatchEvent) -> Result<bool> {
    // Don't allow modifications of ended streams, except on a stream key: going
    // live on the key reuses the stream, so this prepares its next broadcast
    if stream.state == UserStreamState::Ended && stream.stream_key_id.is_none() {
        bail!("Cannot modify ended stream");
    }

    // Update stream with patch data
    if let Some(title) = patch.title {
        stream.title = Some(title);
    }
    if let Some(summary) = patch.summary {
        stream.summary = Some(summary);
    }
    if let Some(image) = patch.image {
        stream.image = Some(image);
    }
    if let Some(tags) = patch.tags {
        stream.tags = tags_to_csv(tags);
    }
    if let Some(content_warning) = patch.content_warning {
        stream.content_warning = Some(content_warning);
    }
    if let Some(goal) = patch.goal {
        stream.goal = Some(goal);
    }
    if let Some(pinned) = patch.pinned {
        stream.pinned = Some(pinned);
    }

    let planned = is_planned(&patch.status)?;
    if planned {
        if stream.state == UserStreamState::Live {
            bail!("Cannot plan a live stream");
        }
        if stream.state == UserStreamState::Ended {
            // as going live does, drop the end of its last broadcast
            stream.ends = None;
        }
        stream.state = UserStreamState::Planned;
        if let Some(starts) = patch.starts {
            stream.starts = starts;
        }
        if patch.ends.is_some() {
            stream.ends = patch.ends;
        }
    }

    // Publish a stream being planned, and keep a published live or planned one current
    Ok(planned
        || stream.state == UserStreamState::Live
        || (stream.state == UserStreamState::Planned && stream.event.is_some()))
}

/// Basic API implementation which covers the simple database updates
#[derive(Clone)]
pub struct ApiBase {
    db: ZapStreamDb,
    client: Client,
    backends: PaymentBackends,
    forward_resolver: Resolver,
}

impl ApiBase {
    pub fn new(db: ZapStreamDb, client: Client, backends: PaymentBackends) -> Self {
        Self {
            db,
            client,
            backends,
            forward_resolver: Arc::new(system_resolver),
        }
    }

    pub fn with_forward_resolver(mut self, resolver: Resolver) -> Self {
        self.forward_resolver = resolver;
        self
    }

    pub async fn create_forward(&self, pubkey: [u8; 32], name: &str, target: &str) -> Result<u64> {
        let uid = self.db.upsert_user(&pubkey).await?;
        let target = validate_target_with(target, self.forward_resolver.clone())
            .await
            .map_err(|e| {
                warn!(
                    "Rejected forward target {}: {}",
                    redact_target(target),
                    e.reason()
                );
                anyhow::anyhow!("Invalid forward target: {} ({})", e, e.reason())
            })?;
        self.db
            .create_forward(uid, name, target.as_str(), None)
            .await
    }

    pub async fn update_forward(
        &self,
        pubkey: [u8; 32],
        forward_id: u64,
        disabled: bool,
    ) -> Result<()> {
        let uid = self.db.upsert_user(&pubkey).await?;
        if !disabled
            && let Some(fwd) = self.db.get_user_forward(forward_id).await?
            && fwd.user_id == uid
        {
            validate_target_with(&fwd.target, self.forward_resolver.clone())
                .await
                .map_err(|e| {
                    warn!("Rejected enabling forward {}: {}", forward_id, e.reason());
                    anyhow::anyhow!("Invalid forward target: {} ({})", e, e.reason())
                })?;
        }
        self.db
            .update_forward_disabled(uid, forward_id, disabled)
            .await
    }

    pub async fn update_account(&self, auth: Nip98Auth, patch_account: PatchAccount) -> Result<()> {
        let uid = self.db.upsert_user(&auth.pubkey).await?;

        if let Some(accept_tos) = patch_account.accept_tos
            && accept_tos
        {
            let user = self.db.get_user(uid).await?;
            if user.tos_accepted.is_none() {
                self.db.accept_tos(uid).await?;
            }
        }

        if let Some(url) = patch_account.nwc
            && patch_account.remove_nwc.is_none()
        {
            // test connection
            let parsed = NostrWalletConnectUri::parse(&url)?;
            let nwc = NostrWalletConnect::new(parsed);
            let info = nwc.get_info().await?;
            if !info.methods.contains(&nwc::prelude::Method::PayInvoice) {
                bail!("NWC connection does not allow paying invoices!");
            }
            self.db.update_user_nwc(uid, Some(&url)).await?;
        }

        if let Some(x) = patch_account.remove_nwc
            && x
        {
            self.db.update_user_nwc(uid, None).await?;
        }

        Ok(())
    }

    /// Returns true when the stream's nostr event should be published
    pub async fn update_event(&self, auth: Nip98Auth, patch: PatchEvent) -> Result<bool> {
        let uid = self.db.upsert_user(&auth.pubkey).await?;
        let mut publish = false;

        if patch.id.as_ref().map(|i| !i.is_empty()).unwrap_or(false) {
            // Update specific stream
            let stream_uuid = Uuid::parse_str(patch.id.as_ref().unwrap())?;
            let mut stream = self.db.get_stream(&stream_uuid).await?;

            // Verify user owns this stream
            if stream.user_id != uid {
                bail!("Unauthorized: Stream belongs to different user");
            }

            publish = apply_stream_patch(&mut stream, patch)?;
            self.db.update_stream(&stream).await?;
        } else {
            // Update user default stream info
            self.db
                .update_user_defaults(
                    uid,
                    patch.title.as_deref(),
                    patch.summary.as_deref(),
                    patch.image.as_deref(),
                    patch
                        .tags
                        .as_ref()
                        .and_then(|t| tags_to_csv(t.clone()))
                        .as_deref(),
                    patch.content_warning.as_deref(),
                    patch.goal.as_deref(),
                )
                .await?;
        }
        Ok(publish)
    }

    pub async fn delete_event(&self, auth: Nip98Auth, stream_id: Uuid) -> Result<()> {
        let uid = self.db.upsert_user(&auth.pubkey).await?;
        let stream = self.db.get_stream(&stream_id).await?;

        // Verify the user owns this stream OR is an admin
        let is_admin = self.db.is_admin(uid).await?;
        if stream.user_id != uid && !is_admin {
            bail!("Access denied: You can only delete your own streams");
        }

        // Publish Nostr deletion request event if the stream has an associated event
        if let Some(event_json) = &stream.event
            && let Ok(stream_event) = serde_json::from_str::<nostr_sdk::Event>(event_json)
        {
            let deletion_event = nostr_sdk::EventBuilder::delete(
                EventDeletionRequest::new()
                    .id(stream_event.id)
                    .coordinate(stream_event.coordinate().unwrap().into_owned()),
            );

            if let Err(e) = self.client.send_event_builder(deletion_event).await {
                warn!(
                    "Failed to publish deletion event for stream {}: {}",
                    stream_id, e
                );
            } else {
                info!("Published deletion request event for stream {}", stream_id);
            }
        }

        // Log admin action if this is an admin deleting someone else's stream
        if is_admin && stream.user_id != uid {
            let message = format!(
                "Admin deleted stream {} belonging to user {}",
                stream_id, stream.user_id
            );
            let metadata = serde_json::json!({
                "target_stream_id": stream_id,
                "target_user_id": stream.user_id,
                "stream_title": stream.title
            });
            self.db
                .log_admin_action(
                    uid,
                    "delete_stream",
                    Some("stream"),
                    Some(&stream_id.to_string()),
                    &message,
                    Some(&metadata.to_string()),
                )
                .await?;
        }

        Ok(())
    }

    pub async fn get_balance_history(
        &self,
        auth: Nip98Auth,
        page: u32,
        page_size: u32,
    ) -> Result<HistoryResponse> {
        let uid = self.db.upsert_user(&auth.pubkey).await?;
        let offset = page * page_size;
        let history_entries = self
            .db
            .get_unified_user_history(uid, offset as _, page_size as _)
            .await?;

        let items: Vec<HistoryEntry> = history_entries
            .into_iter()
            .map(user_history_to_api_model)
            .collect();

        Ok(HistoryResponse {
            items,
            page: page as i32,
            page_size: page_size as i32,
        })
    }

    /// Get the stored nostr event of the stream bound to each of a user's stream keys,
    /// by stream id
    pub async fn get_stream_key_events(
        &self,
        uid: u64,
    ) -> Result<HashMap<String, nostr_sdk::Event>> {
        Ok(self
            .db
            .get_user_keyed_streams(uid)
            .await?
            .into_iter()
            .filter_map(|s| {
                let ev = serde_json::from_str::<nostr_sdk::Event>(s.event.as_ref()?).ok()?;
                Some((s.id, ev))
            })
            .collect())
    }

    pub async fn get_stream_keys(&self, auth: Nip98Auth) -> Result<Vec<StreamKey>> {
        let uid = self.db.upsert_user(&auth.pubkey).await?;
        let keys = self.db.get_user_stream_keys(uid).await?;
        let mut events = self.get_stream_key_events(uid).await?;

        Ok(keys
            .into_iter()
            .map(|k| StreamKey {
                id: k.id,
                key: k.key,
                created: k.created.timestamp(),
                expires: k.expires.map(|e| e.timestamp()),
                stream: events.remove(&k.stream_id),
                stream_id: k.stream_id,
            })
            .collect())
    }

    /// Also returns the stream id when the new stream should be published as planned
    pub async fn create_stream_key(
        &self,
        auth: Nip98Auth,
        req: CreateStreamKeyRequest,
    ) -> Result<(CreateStreamKeyResponse, Option<Uuid>)> {
        let planned = is_planned(&req.status)?;
        let uid = self.db.upsert_user(&auth.pubkey).await?;
        let new_key = Uuid::new_v4().to_string();
        let stream_id = Uuid::new_v4();
        let mut new_stream = zap_stream_db::UserStream {
            id: stream_id.to_string(),
            user_id: uid,
            starts: req.starts.unwrap_or_else(Utc::now),
            ends: req.ends,
            state: UserStreamState::Planned,
            title: req.event.title,
            summary: req.event.summary,
            image: req.event.image,
            tags: req.event.tags.and_then(tags_to_csv),
            content_warning: req.event.content_warning,
            goal: req.event.goal,
            ..Default::default()
        };

        // Create the stream record with the stream_key_id set
        self.db.insert_stream(&new_stream).await?;

        // Create the stream key record and get its ID
        let key_id = self
            .db
            .create_stream_key(uid, &new_key, None, req.expires, &stream_id.to_string())
            .await?;

        // set the stream key id on the stream event
        new_stream.stream_key_id = Some(key_id);
        self.db.update_stream(&new_stream).await?;

        // For now, return minimal response - event building would require nostr integration
        Ok((
            CreateStreamKeyResponse {
                key: new_key,
                event: None, // TODO: Build proper nostr event like C# version
            },
            planned.then_some(stream_id),
        ))
    }

    pub async fn topup(
        &self,
        pubkey: [u8; 32],
        amount_msats: u64,
        zap: Option<String>,
    ) -> Result<TopupResponse> {
        if let TopupSource::Gateway(gw) = &self.backends.topups {
            ensure!(zap.is_none(), "{}", crate::payments::ZAPS_UNAVAILABLE);
            let t = gw.topup(&pubkey, amount_msats).await?;
            return Ok(TopupResponse {
                pr: t.invoice,
                pay_url: Some(t.pay_url).filter(|u| !u.is_empty()),
            });
        }
        let node = self.node_for(zap.is_some())?;
        self.node_topup(node, pubkey, amount_msats, zap).await
    }

    pub async fn zap_invoice(
        &self,
        pubkey: [u8; 32],
        amount_msats: u64,
        zap: Option<String>,
    ) -> Result<TopupResponse> {
        let node = self
            .backends
            .zaps
            .clone()
            .ok_or_else(|| anyhow::anyhow!(crate::payments::ZAPS_UNAVAILABLE))?;
        self.node_topup(node, pubkey, amount_msats, zap).await
    }

    pub fn zaps_enabled(&self) -> bool {
        self.backends.zaps.is_some()
    }

    fn node_for(&self, _zap: bool) -> Result<Arc<dyn LightningNode>> {
        match &self.backends.topups {
            TopupSource::Node(n) => Ok(n.clone()),
            TopupSource::Gateway(_) => bail!(crate::payments::ZAPS_UNAVAILABLE),
        }
    }

    async fn node_topup(
        &self,
        node: Arc<dyn LightningNode>,
        pubkey: [u8; 32],
        amount_msats: u64,
        zap: Option<String>,
    ) -> Result<TopupResponse> {
        let uid = self.db.upsert_user(&pubkey).await?;

        let response = node
            .add_invoice(AddInvoiceRequest {
                amount: amount_msats as _,
                memo: Some(format!("zap.stream topup for user {}", hex::encode(pubkey))),
                expire: None,
            })
            .await?;

        let pr = response.pr();
        let r_hash = hex::decode(response.payment_hash())?;
        // Create payment entry for this topup invoice
        self.db
            .create_payment(
                &r_hash,
                uid,
                Some(&response.pr()),
                amount_msats as _,
                zap_stream_db::PaymentType::TopUp,
                0,
                response
                    .parsed_invoice
                    .expires_at()
                    .and_then(|e| DateTime::from_timestamp(e.as_secs() as _, 0))
                    .unwrap_or_else(|| Utc::now() + chrono::Duration::hours(1)),
                zap,
                response.external_id,
            )
            .await?;

        Ok(TopupResponse { pr, pay_url: None })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn patch(json: serde_json::Value) -> PatchEvent {
        serde_json::from_value(json).unwrap()
    }

    fn stream(state: UserStreamState) -> UserStream {
        UserStream {
            id: Uuid::new_v4().to_string(),
            state,
            starts: Utc::now(),
            ..Default::default()
        }
    }

    #[test]
    fn is_planned_accepts_only_planned() {
        assert!(!is_planned(&None).unwrap());
        assert!(is_planned(&Some("planned".into())).unwrap());
        assert!(is_planned(&Some("live".into())).is_err());
        assert!(is_planned(&Some("ended".into())).is_err());
    }

    #[test]
    fn patch_rejects_ended_stream_without_key() {
        let mut s = stream(UserStreamState::Ended);
        assert!(apply_stream_patch(&mut s, patch(serde_json::json!({"title": "t"}))).is_err());
    }

    #[test]
    fn patch_plans_ended_keyed_stream() {
        let mut s = stream(UserStreamState::Ended);
        s.stream_key_id = Some(1);
        s.ends = Some(Utc::now());
        let starts = Utc::now() + chrono::Duration::hours(2);
        let publish = apply_stream_patch(
            &mut s,
            patch(serde_json::json!({"status": "planned", "starts": starts})),
        )
        .unwrap();
        assert!(publish);
        assert_eq!(s.state, UserStreamState::Planned);
        assert_eq!(s.starts.timestamp(), starts.timestamp());
        assert!(s.ends.is_none());
    }

    #[test]
    fn patch_edit_on_ended_keyed_stream_does_not_publish() {
        let mut s = stream(UserStreamState::Ended);
        s.stream_key_id = Some(1);
        let publish =
            apply_stream_patch(&mut s, patch(serde_json::json!({"title": "next"}))).unwrap();
        assert!(!publish);
        assert_eq!(s.state, UserStreamState::Ended);
        assert_eq!(s.title.as_deref(), Some("next"));
    }

    #[test]
    fn patch_rejects_planning_live_stream() {
        let mut s = stream(UserStreamState::Live);
        assert!(
            apply_stream_patch(&mut s, patch(serde_json::json!({"status": "planned"}))).is_err()
        );
    }

    #[test]
    fn patch_rejects_unknown_status() {
        let mut s = stream(UserStreamState::Planned);
        assert!(apply_stream_patch(&mut s, patch(serde_json::json!({"status": "live"}))).is_err());
    }

    #[test]
    fn patch_ignores_schedule_without_planned_status() {
        let mut s = stream(UserStreamState::Planned);
        let before = s.starts;
        let publish = apply_stream_patch(
            &mut s,
            patch(serde_json::json!({"starts": Utc::now() + chrono::Duration::days(1)})),
        )
        .unwrap();
        assert!(!publish);
        assert_eq!(s.starts, before);
    }

    #[test]
    fn patch_publishes_live_and_published_planned_streams() {
        let mut live = stream(UserStreamState::Live);
        assert!(apply_stream_patch(&mut live, patch(serde_json::json!({"title": "a"}))).unwrap());

        let mut planned = stream(UserStreamState::Planned);
        assert!(
            !apply_stream_patch(&mut planned, patch(serde_json::json!({"title": "b"}))).unwrap()
        );
        planned.event = Some("{}".into());
        assert!(
            apply_stream_patch(&mut planned, patch(serde_json::json!({"title": "c"}))).unwrap()
        );
    }

    #[test]
    fn patch_sets_and_clears_pinned() {
        let mut s = stream(UserStreamState::Live);
        apply_stream_patch(&mut s, patch(serde_json::json!({"pinned": "abc"}))).unwrap();
        assert_eq!(s.pinned.as_deref(), Some("abc"));
        apply_stream_patch(&mut s, patch(serde_json::json!({"title": "x"}))).unwrap();
        assert_eq!(s.pinned.as_deref(), Some("abc"));
        apply_stream_patch(&mut s, patch(serde_json::json!({"pinned": ""}))).unwrap();
        assert_eq!(s.pinned.as_deref(), Some(""));
    }
}
