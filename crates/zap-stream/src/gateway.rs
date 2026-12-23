use anyhow::{Context, Result, anyhow, bail, ensure};
use chrono::{DateTime, Utc};
use hmac::{Hmac, Mac};
use payments_rs::lightning::AddInvoiceResponse;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Value, json};
use sha2::Sha256;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;
use subtle::ConstantTimeEq;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};
use uuid::Uuid;
use zap_stream_db::{GatewayApplied, GatewayOutcome, Payment, ZapStreamDb};

pub const WEBHOOK_PATH: &str = "/api/v1/gateway/webhook";
pub const REPLAY_WINDOW_SECS: i64 = 300;
const POLL_INTERVAL: Duration = Duration::from_secs(30);
const POLL_BATCH: i64 = 100;
const CREATE_PAYMENT_ATTEMPTS: u32 = 3;

#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn new(v: impl Into<String>) -> Self {
        Self(v.into())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("***")
    }
}

impl Serialize for Secret {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str("***")
    }
}

impl<'de> Deserialize<'de> for Secret {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(Self(String::deserialize(d)?))
    }
}

fn default_poll_after_secs() -> u64 {
    120
}

fn default_timeout_secs() -> u64 {
    15
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct GatewayConfig {
    pub url: String,
    pub api_key: Secret,
    pub webhook_secret: Secret,
    #[serde(default = "default_poll_after_secs")]
    pub poll_after_secs: u64,
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
}

impl GatewayConfig {
    pub fn validate(&self) -> Result<()> {
        let url = url::Url::parse(self.url.trim())
            .map_err(|_| anyhow!("payments.gateway.url is missing or not a valid url"))?;
        ensure!(
            matches!(url.scheme(), "http" | "https"),
            "payments.gateway.url must be http or https"
        );
        ensure!(
            !self.api_key.expose().trim().is_empty(),
            "payments.gateway.api-key is missing"
        );
        ensure!(
            !self.webhook_secret.expose().trim().is_empty(),
            "payments.gateway.webhook-secret is missing"
        );
        ensure!(
            self.poll_after_secs > 0,
            "payments.gateway.poll-after-secs must be above 0"
        );
        ensure!(
            self.timeout_secs > 0,
            "payments.gateway.timeout-secs must be above 0"
        );
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct GatewayAttempt {
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub details: Value,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GatewayPayment {
    pub id: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub pay_url: Option<String>,
    #[serde(default)]
    pub attempts: Vec<GatewayAttempt>,
}

impl GatewayPayment {
    pub fn bolt11(&self) -> Option<&str> {
        self.attempts
            .iter()
            .rev()
            .find_map(|a| a.details.get("bolt11").and_then(Value::as_str))
    }
}

#[derive(Clone)]
pub struct GatewayClient {
    http: reqwest::Client,
    base: String,
    api_key: Secret,
}

impl GatewayClient {
    pub fn new(cfg: &GatewayConfig) -> Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(cfg.timeout_secs))
            .build()?;
        Ok(Self {
            http,
            base: cfg.url.trim().trim_end_matches('/').to_string(),
            api_key: cfg.api_key.clone(),
        })
    }

    async fn read(resp: reqwest::Response) -> Result<GatewayPayment> {
        let status = resp.status();
        if status.is_success() {
            return resp
                .json::<GatewayPayment>()
                .await
                .context("gateway returned an unreadable payment");
        }
        let detail = resp
            .json::<Value>()
            .await
            .ok()
            .and_then(|v| v.get("error").and_then(Value::as_str).map(str::to_owned))
            .unwrap_or_default();
        let detail: String = detail.chars().take(200).collect();
        bail!("gateway returned {status} {detail}")
    }

    fn retryable(e: &anyhow::Error) -> bool {
        let m = e.to_string();
        m.contains("gateway returned 5")
            || m.contains("gateway returned 429")
            || m.contains("gateway request failed")
    }

    pub async fn create_payment(
        &self,
        reference: &str,
        amount_msats: u64,
        customer_ref: &str,
        idempotency_key: &str,
    ) -> Result<GatewayPayment> {
        let body = json!({
            "reference": reference,
            "amount": amount_msats,
            "currency": "BTC",
            "customer_ref": customer_ref,
            "methods": ["lightning"],
        });
        let mut last = anyhow!("gateway request failed");
        for n in 0..CREATE_PAYMENT_ATTEMPTS {
            if n > 0 {
                tokio::time::sleep(Duration::from_millis(200 * n as u64)).await;
            }
            let res = self
                .http
                .post(format!("{}/v1/payments", self.base))
                .bearer_auth(self.api_key.expose())
                .header("Idempotency-Key", idempotency_key)
                .json(&body)
                .send()
                .await;
            let res = match res {
                Ok(r) => Self::read(r).await,
                Err(e) => Err(anyhow!(
                    "gateway request failed: {}",
                    if e.is_timeout() {
                        "timeout"
                    } else {
                        "connection"
                    }
                )),
            };
            match res {
                Ok(p) => return Ok(p),
                Err(e) if Self::retryable(&e) => last = e,
                Err(e) => return Err(e),
            }
        }
        Err(last)
    }

    pub async fn create_attempt(&self, id: &str) -> Result<GatewayPayment> {
        let resp = self
            .http
            .post(format!("{}/v1/payments/{id}/attempts", self.base))
            .bearer_auth(self.api_key.expose())
            .json(&json!({"method": "lightning"}))
            .send()
            .await
            .map_err(|e| {
                anyhow!(
                    "gateway request failed: {}",
                    if e.is_timeout() {
                        "timeout"
                    } else {
                        "connection"
                    }
                )
            })?;
        Self::read(resp).await
    }

    pub async fn get_payment(&self, id: &str) -> Result<GatewayPayment> {
        let resp = self
            .http
            .get(format!("{}/v1/payments/{id}", self.base))
            .bearer_auth(self.api_key.expose())
            .send()
            .await
            .map_err(|e| {
                anyhow!(
                    "gateway request failed: {}",
                    if e.is_timeout() {
                        "timeout"
                    } else {
                        "connection"
                    }
                )
            })?;
        Self::read(resp).await
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignatureError {
    Missing,
    Malformed,
    Mismatch,
    Stale,
}

pub fn sign_webhook(secret: &str, timestamp: i64, body: &[u8]) -> String {
    let mut mac =
        Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("hmac accepts any key length");
    mac.update(format!("{timestamp}.").as_bytes());
    mac.update(body);
    hex::encode(mac.finalize().into_bytes())
}

pub fn verify_webhook(
    secret: &str,
    header: Option<&str>,
    body: &[u8],
    now: i64,
) -> Result<(), SignatureError> {
    let header = header.ok_or(SignatureError::Missing)?;
    let mut timestamp = None;
    let mut sigs = vec![];
    for part in header.split(',') {
        match part.trim().split_once('=') {
            Some(("t", v)) if !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()) => {
                timestamp = v.parse::<i64>().ok();
            }
            Some(("v1", v)) if !v.is_empty() => sigs.push(v),
            _ => {}
        }
    }
    let timestamp = timestamp.ok_or(SignatureError::Malformed)?;
    if sigs.is_empty() {
        return Err(SignatureError::Malformed);
    }
    let expected = sign_webhook(secret, timestamp, body);
    let mut matched = false;
    for s in sigs {
        let ok: bool = s.as_bytes().ct_eq(expected.as_bytes()).into();
        matched |= ok;
    }
    if !matched {
        return Err(SignatureError::Mismatch);
    }
    if (now - timestamp).abs() > REPLAY_WINDOW_SECS {
        return Err(SignatureError::Stale);
    }
    Ok(())
}

#[derive(Debug)]
pub struct GatewayTopup {
    pub payment_hash: Vec<u8>,
    pub invoice: String,
    pub pay_url: String,
}

#[derive(Clone)]
pub struct GatewayService {
    client: GatewayClient,
    db: ZapStreamDb,
    webhook_secret: Secret,
    poll_after_secs: u64,
}

impl GatewayService {
    pub fn new(cfg: &GatewayConfig, db: ZapStreamDb) -> Result<Self> {
        cfg.validate()?;
        Ok(Self {
            client: GatewayClient::new(cfg)?,
            db,
            webhook_secret: cfg.webhook_secret.clone(),
            poll_after_secs: cfg.poll_after_secs,
        })
    }

    pub async fn topup(&self, pubkey: &[u8; 32], amount_msats: u64) -> Result<GatewayTopup> {
        ensure!(amount_msats > 0, "amount must be above 0");
        let uid = self.db.upsert_user(pubkey).await?;
        let reference = Uuid::new_v4().to_string();
        let created = self
            .client
            .create_payment(&reference, amount_msats, &hex::encode(pubkey), &reference)
            .await?;
        let with_attempt = self.client.create_attempt(&created.id).await?;
        let bolt11 = with_attempt
            .bolt11()
            .ok_or_else(|| anyhow!("gateway returned no lightning invoice"))?
            .to_string();
        let parsed = AddInvoiceResponse::from_invoice(&bolt11, None)?;
        if let Some(msats) = parsed.parsed_invoice.amount_milli_satoshis() {
            ensure!(
                msats >= amount_msats && msats < amount_msats + 1000,
                "gateway invoice amount does not match the requested amount"
            );
        }
        let payment_hash = hex::decode(parsed.payment_hash())?;
        let expires = parsed
            .parsed_invoice
            .expires_at()
            .and_then(|e| DateTime::from_timestamp(e.as_secs() as _, 0))
            .unwrap_or_else(|| Utc::now() + chrono::Duration::hours(1));
        self.db
            .create_gateway_payment(
                &payment_hash,
                uid,
                &bolt11,
                amount_msats as i64,
                expires,
                &created.id,
                &reference,
            )
            .await?;
        Ok(GatewayTopup {
            payment_hash,
            invoice: bolt11,
            pay_url: created.pay_url.or(with_attempt.pay_url).unwrap_or_default(),
        })
    }

    pub async fn topup_payment(&self, pubkey: &[u8; 32], amount_msats: u64) -> Result<Payment> {
        let t = self.topup(pubkey, amount_msats).await?;
        self.db
            .get_payment(&t.payment_hash)
            .await?
            .ok_or_else(|| anyhow!("payment row missing"))
    }

    pub async fn handle_webhook(
        &self,
        signature: Option<&str>,
        event_id_header: Option<&str>,
        body: &[u8],
        now: i64,
    ) -> u16 {
        if verify_webhook(self.webhook_secret.expose(), signature, body, now).is_err() {
            return 401;
        }
        let Ok(v) = serde_json::from_slice::<Value>(body) else {
            return 400;
        };
        let (Some(body_id), Some(kind), Some(gateway_id)) = (
            v["id"].as_str(),
            v["type"].as_str(),
            v["data"]["payment"]["id"].as_str(),
        ) else {
            return 400;
        };
        if event_id_header != Some(body_id) {
            return 400;
        }
        let outcome = match kind {
            "payment.paid" => GatewayOutcome::Paid,
            "payment.expired" => GatewayOutcome::Expired,
            "payment.cancelled" => GatewayOutcome::Cancelled,
            _ => return 200,
        };
        match self
            .db
            .apply_gateway_event(body_id, kind, gateway_id, outcome)
            .await
        {
            Ok(GatewayApplied::UnknownPayment) => {
                warn!("Gateway event {} for unknown payment", body_id);
                200
            }
            Ok(GatewayApplied::Credited) => {
                info!("Gateway payment {} credited", gateway_id);
                200
            }
            Ok(_) => 200,
            Err(e) => {
                error!("Failed to apply gateway event {}: {}", body_id, e);
                500
            }
        }
    }

    pub async fn poll_once(&self) -> Result<usize> {
        let ids = self
            .db
            .get_gateway_payment_ids_to_poll(self.poll_after_secs, POLL_BATCH)
            .await?;
        let mut changed = 0;
        for id in ids {
            let p = match self.client.get_payment(&id).await {
                Ok(p) => p,
                Err(e) => {
                    warn!("Gateway poll of {} failed: {}", id, e);
                    continue;
                }
            };
            let outcome = match p.status.as_str() {
                "paid" => GatewayOutcome::Paid,
                "expired" => GatewayOutcome::Expired,
                "cancelled" => GatewayOutcome::Cancelled,
                _ => continue,
            };
            let event_id = format!("poll:{}:{}", id, p.status);
            match self
                .db
                .apply_gateway_event(&event_id, "poll", &id, outcome)
                .await
            {
                Ok(GatewayApplied::Credited | GatewayApplied::Marked) => changed += 1,
                Ok(_) => {}
                Err(e) => error!("Failed to apply polled gateway payment {}: {}", id, e),
            }
        }
        Ok(changed)
    }

    pub fn start_poller(self: Arc<Self>, token: CancellationToken) -> JoinHandle<Result<()>> {
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = token.cancelled() => return Ok(()),
                    _ = tokio::time::sleep(POLL_INTERVAL) => {}
                }
                if let Err(e) = self.poll_once().await {
                    warn!("Gateway poll failed: {}", e);
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> GatewayConfig {
        GatewayConfig {
            url: "https://pay.example.com".into(),
            api_key: Secret::new("pgw_secret_key"),
            webhook_secret: Secret::new("whsec"),
            poll_after_secs: 120,
            timeout_secs: 15,
        }
    }

    #[test]
    fn config_debug_and_serialize_redact_secrets() {
        let c = cfg();
        let d = format!("{:?}", c);
        assert!(!d.contains("pgw_secret_key") && !d.contains("whsec"));
        let s = serde_json::to_string(&c).unwrap();
        assert!(!s.contains("pgw_secret_key") && !s.contains("whsec"));
    }

    #[test]
    fn config_rejects_missing_values() {
        let mut c = cfg();
        c.url = "".into();
        assert!(c.validate().is_err());
        let mut c = cfg();
        c.url = "ftp://x".into();
        assert!(c.validate().is_err());
        let mut c = cfg();
        c.api_key = Secret::new(" ");
        assert!(c.validate().is_err());
        let mut c = cfg();
        c.webhook_secret = Secret::new("");
        assert!(c.validate().is_err());
        let mut c = cfg();
        c.poll_after_secs = 0;
        assert!(c.validate().is_err());
        assert!(cfg().validate().is_ok());
    }

    #[test]
    fn config_defaults_apply() {
        let c: GatewayConfig = serde_json::from_value(
            json!({"url": "https://a.b", "api-key": "k", "webhook-secret": "s"}),
        )
        .unwrap();
        assert_eq!(c.poll_after_secs, 120);
        assert_eq!(c.timeout_secs, 15);
    }

    #[test]
    fn signature_checks() {
        let body = b"{}";
        let sig = sign_webhook("s", 1000, body);
        let header = format!("t=1000,v1={sig}");
        assert_eq!(verify_webhook("s", Some(&header), body, 1000), Ok(()));
        assert_eq!(
            verify_webhook("s", Some(&header), body, 1000 + 301),
            Err(SignatureError::Stale)
        );
        assert_eq!(
            verify_webhook("s", Some(&header), body, 1000 - 301),
            Err(SignatureError::Stale)
        );
        assert_eq!(
            verify_webhook("other", Some(&header), body, 1000),
            Err(SignatureError::Mismatch)
        );
        assert_eq!(
            verify_webhook("s", Some(&header), b"{ }", 1000),
            Err(SignatureError::Mismatch)
        );
        assert_eq!(
            verify_webhook("s", None, body, 1000),
            Err(SignatureError::Missing)
        );
        assert_eq!(
            verify_webhook("s", Some("garbage"), body, 1000),
            Err(SignatureError::Malformed)
        );
    }

    #[test]
    fn bolt11_comes_from_the_last_attempt_with_one() {
        let p: GatewayPayment = serde_json::from_value(json!({
            "id": "a",
            "attempts": [{"details": {}}, {"details": {"bolt11": "lnbc1"}}]
        }))
        .unwrap();
        assert_eq!(p.bolt11(), Some("lnbc1"));
    }
}
