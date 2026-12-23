mod common;

use axum::body::Body;
use axum::http::Request;
use common::{Fake, SPEC_AMOUNT_MSATS, SPEC_PAYMENT_HASH, TestDb};
use serde_json::{Value, json};
use std::time::Duration;
use tower::ServiceExt;
use zap_stream::api_base::ApiBase;
use zap_stream::gateway::{GatewayConfig, GatewayService, Secret, sign_webhook};
use zap_stream::http::GatewayRouter;
use zap_stream::payments::{PaymentBackends, TopupSource};

const SECRET: &str = "whsec_test";
const PUBKEY: [u8; 32] = [7; 32];

struct Env {
    db: TestDb,
    fake: Fake,
    svc: GatewayService,
}

async fn env_with(timeout_secs: u64) -> Env {
    let fake = Fake::default();
    let url = fake.serve().await;
    let db = TestDb::new().await;
    let cfg = GatewayConfig {
        url,
        api_key: Secret::new("pgw_test_key"),
        webhook_secret: Secret::new(SECRET),
        poll_after_secs: 120,
        timeout_secs,
    };
    let svc = GatewayService::new(&cfg, db.db()).unwrap();
    Env { db, fake, svc }
}

async fn env() -> Env {
    env_with(5).await
}

fn event(id: &str, kind: &str, gateway_id: &str) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "id": id,
        "type": kind,
        "created": 1,
        "data": {"payment": {"id": gateway_id, "status": "paid"}, "detail": {}}
    }))
    .unwrap()
}

fn header(body: &[u8], ts: i64) -> String {
    format!("t={ts},v1={}", sign_webhook(SECRET, ts, body))
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

async fn deliver(env: &Env, id: &str, kind: &str, gw: &str) -> u16 {
    let body = event(id, kind, gw);
    env.svc
        .handle_webhook(Some(&header(&body, now())), Some(id), &body, now())
        .await
}

async fn topup(env: &Env) -> String {
    let t = env.svc.topup(&PUBKEY, SPEC_AMOUNT_MSATS).await.unwrap();
    assert_eq!(hex::encode(&t.payment_hash), SPEC_PAYMENT_HASH);
    env.fake.only_payment_id()
}

#[tokio::test]
async fn topup_creates_gateway_payment_and_row() {
    let e = env().await;
    let t = e.svc.topup(&PUBKEY, SPEC_AMOUNT_MSATS).await.unwrap();
    assert!(t.invoice.starts_with("lnbc"));
    assert!(t.pay_url.starts_with("https://gw.test/pay/"));
    {
        let s = e.fake.0.lock().unwrap();
        let body = &s.create_bodies[0];
        assert_eq!(body["amount"], SPEC_AMOUNT_MSATS);
        assert_eq!(body["currency"], "BTC");
        assert_eq!(body["customer_ref"], hex::encode(PUBKEY));
        assert_eq!(body["reference"], s.create_keys[0]);
        assert_eq!(s.auth_headers[0], "Bearer pgw_test_key");
    }
    assert_eq!(e.db.count("payment").await, 1);
    assert_eq!(e.db.count("gateway_payment").await, 1);
    assert_eq!(e.db.balance(&PUBKEY).await, 0);
}

#[tokio::test]
async fn topup_retries_a_500_with_the_same_idempotency_key() {
    let e = env().await;
    e.fake.0.lock().unwrap().create_failures = 1;
    e.svc.topup(&PUBKEY, SPEC_AMOUNT_MSATS).await.unwrap();
    let s = e.fake.0.lock().unwrap();
    assert_eq!(s.create_calls, 2);
    assert_eq!(s.payments.len(), 1);
}

#[tokio::test]
async fn topup_persistent_500_leaves_no_row() {
    let e = env().await;
    e.fake.0.lock().unwrap().create_failures = 10;
    let err = e.svc.topup(&PUBKEY, SPEC_AMOUNT_MSATS).await.unwrap_err();
    assert!(err.to_string().contains("500"), "{err}");
    assert_eq!(e.db.count("payment").await, 0);
    assert_eq!(e.db.count("gateway_payment").await, 0);
}

#[tokio::test]
async fn topup_timeout_is_a_clear_error_and_leaves_no_row() {
    let e = env_with(1).await;
    e.fake.0.lock().unwrap().create_delay = Some(Duration::from_secs(3));
    let err = e.svc.topup(&PUBKEY, SPEC_AMOUNT_MSATS).await.unwrap_err();
    assert!(err.to_string().contains("timeout"), "{err}");
    assert_eq!(e.db.count("payment").await, 0);
}

#[tokio::test]
async fn topup_attempt_failure_leaves_no_row() {
    let e = env().await;
    e.fake.0.lock().unwrap().attempt_fails = true;
    assert!(e.svc.topup(&PUBKEY, SPEC_AMOUNT_MSATS).await.is_err());
    assert_eq!(e.db.count("payment").await, 0);
    assert_eq!(e.db.count("gateway_payment").await, 0);
}

#[tokio::test]
async fn topup_refuses_an_invoice_with_another_amount() {
    let e = env().await;
    assert!(e.svc.topup(&PUBKEY, 1_000_000).await.is_err());
    assert_eq!(e.db.count("payment").await, 0);
}

#[tokio::test]
async fn paid_event_credits_once_and_marks_row_paid() {
    let e = env().await;
    let gw = topup(&e).await;
    assert_eq!(deliver(&e, "evt_1", "payment.paid", &gw).await, 200);
    assert_eq!(e.db.balance(&PUBKEY).await, SPEC_AMOUNT_MSATS as i64);
    let paid: bool = sqlx::query_scalar("select is_paid from payment")
        .fetch_one(&e.db.pool)
        .await
        .unwrap();
    assert!(paid);
}

#[tokio::test]
async fn duplicate_delivery_credits_once() {
    let e = env().await;
    let gw = topup(&e).await;
    assert_eq!(deliver(&e, "evt_1", "payment.paid", &gw).await, 200);
    assert_eq!(deliver(&e, "evt_1", "payment.paid", &gw).await, 200);
    assert_eq!(e.db.balance(&PUBKEY).await, SPEC_AMOUNT_MSATS as i64);
    assert_eq!(e.db.count("gateway_event").await, 1);
}

#[tokio::test]
async fn paid_event_for_a_completed_payment_is_a_no_op() {
    let e = env().await;
    let gw = topup(&e).await;
    assert_eq!(deliver(&e, "evt_1", "payment.paid", &gw).await, 200);
    assert_eq!(deliver(&e, "evt_2", "payment.paid", &gw).await, 200);
    assert_eq!(e.db.balance(&PUBKEY).await, SPEC_AMOUNT_MSATS as i64);
}

#[tokio::test]
async fn bad_signature_is_401_with_no_state_change() {
    let e = env().await;
    let gw = topup(&e).await;
    let body = event("evt_1", "payment.paid", &gw);
    let bad = format!("t={},v1={}", now(), "00".repeat(32));
    let code = e
        .svc
        .handle_webhook(Some(&bad), Some("evt_1"), &body, now())
        .await;
    assert_eq!(code, 401);
    let code = e
        .svc
        .handle_webhook(None, Some("evt_1"), &body, now())
        .await;
    assert_eq!(code, 401);
    assert_eq!(e.db.balance(&PUBKEY).await, 0);
    assert_eq!(e.db.count("gateway_event").await, 0);
}

#[tokio::test]
async fn signature_over_a_different_body_is_rejected() {
    let e = env().await;
    let gw = topup(&e).await;
    let body = event("evt_1", "payment.paid", &gw);
    let other = event("evt_1", "payment.paid", "ffff");
    let code = e
        .svc
        .handle_webhook(Some(&header(&other, now())), Some("evt_1"), &body, now())
        .await;
    assert_eq!(code, 401);
    assert_eq!(e.db.balance(&PUBKEY).await, 0);
}

#[tokio::test]
async fn old_timestamp_is_a_replay_and_rejected() {
    let e = env().await;
    let gw = topup(&e).await;
    let body = event("evt_1", "payment.paid", &gw);
    let old = now() - 301;
    let code = e
        .svc
        .handle_webhook(Some(&header(&body, old)), Some("evt_1"), &body, now())
        .await;
    assert_eq!(code, 401);
    assert_eq!(e.db.balance(&PUBKEY).await, 0);
    assert_eq!(e.db.count("gateway_event").await, 0);
}

#[tokio::test]
async fn unknown_payment_id_changes_nothing() {
    let e = env().await;
    topup(&e).await;
    assert_eq!(deliver(&e, "evt_1", "payment.paid", "nope").await, 200);
    assert_eq!(e.db.balance(&PUBKEY).await, 0);
    assert_eq!(e.db.count("gateway_event").await, 0);
}

#[tokio::test]
async fn event_id_header_must_match_the_body() {
    let e = env().await;
    let gw = topup(&e).await;
    let body = event("evt_1", "payment.paid", &gw);
    let code = e
        .svc
        .handle_webhook(Some(&header(&body, now())), Some("evt_other"), &body, now())
        .await;
    assert_eq!(code, 400);
    assert_eq!(e.db.balance(&PUBKEY).await, 0);
}

#[tokio::test]
async fn malformed_body_is_400() {
    let e = env().await;
    let body = b"not json".to_vec();
    let code = e
        .svc
        .handle_webhook(Some(&header(&body, now())), Some("x"), &body, now())
        .await;
    assert_eq!(code, 400);
}

#[tokio::test]
async fn other_event_types_are_acknowledged_without_effect() {
    let e = env().await;
    let gw = topup(&e).await;
    assert_eq!(deliver(&e, "evt_1", "attempt.failed", &gw).await, 200);
    assert_eq!(e.db.balance(&PUBKEY).await, 0);
}

#[tokio::test]
async fn expired_event_marks_the_row_and_never_credits() {
    let e = env().await;
    let gw = topup(&e).await;
    assert_eq!(deliver(&e, "evt_1", "payment.expired", &gw).await, 200);
    let status: String = sqlx::query_scalar("select status from gateway_payment")
        .fetch_one(&e.db.pool)
        .await
        .unwrap();
    assert_eq!(status, "expired");
    assert_eq!(e.db.balance(&PUBKEY).await, 0);
}

#[tokio::test]
async fn failure_before_commit_leaves_the_event_retryable() {
    let e = env().await;
    let gw = topup(&e).await;
    sqlx::query("rename table gateway_event to gateway_event_hidden")
        .execute(&e.db.pool)
        .await
        .unwrap();
    assert_eq!(deliver(&e, "evt_1", "payment.paid", &gw).await, 500);
    assert_eq!(e.db.balance(&PUBKEY).await, 0);
    sqlx::query("rename table gateway_event_hidden to gateway_event")
        .execute(&e.db.pool)
        .await
        .unwrap();
    assert_eq!(deliver(&e, "evt_1", "payment.paid", &gw).await, 200);
    assert_eq!(e.db.balance(&PUBKEY).await, SPEC_AMOUNT_MSATS as i64);
}

#[tokio::test]
async fn poller_credits_a_paid_payment_whose_webhook_was_lost() {
    let e = env().await;
    let gw = topup(&e).await;
    e.db.age_payments(600).await;
    e.fake.set_status(&gw, "paid");
    assert_eq!(e.svc.poll_once().await.unwrap(), 1);
    assert_eq!(e.db.balance(&PUBKEY).await, SPEC_AMOUNT_MSATS as i64);
    assert_eq!(e.svc.poll_once().await.unwrap(), 0);
    assert_eq!(deliver(&e, "evt_late", "payment.paid", &gw).await, 200);
    assert_eq!(e.db.balance(&PUBKEY).await, SPEC_AMOUNT_MSATS as i64);
}

#[tokio::test]
async fn poller_leaves_young_and_still_pending_payments_alone() {
    let e = env().await;
    let gw = topup(&e).await;
    e.fake.set_status(&gw, "paid");
    assert_eq!(e.svc.poll_once().await.unwrap(), 0);
    assert_eq!(e.fake.0.lock().unwrap().get_calls, 0);
    e.fake.set_status(&gw, "pending");
    e.db.age_payments(600).await;
    assert_eq!(e.svc.poll_once().await.unwrap(), 0);
    assert_eq!(e.db.balance(&PUBKEY).await, 0);
}

#[tokio::test]
async fn poller_marks_expired_and_survives_a_gateway_error() {
    let e = env().await;
    let gw = topup(&e).await;
    e.db.age_payments(600).await;
    e.fake.0.lock().unwrap().payments.clear();
    assert_eq!(e.svc.poll_once().await.unwrap(), 0);
    let mut p = json!({"id": gw, "status": "expired", "attempts": []});
    p["pay_url"] = Value::Null;
    e.fake.0.lock().unwrap().payments.insert(gw.clone(), p);
    assert_eq!(e.svc.poll_once().await.unwrap(), 1);
    assert_eq!(e.db.balance(&PUBKEY).await, 0);
}

#[tokio::test]
async fn webhook_route_answers_401_for_a_bad_signature_and_200_for_a_good_one() {
    let e = env().await;
    let gw = topup(&e).await;
    let router = GatewayRouter::router(std::sync::Arc::new(e.svc.clone()));
    let body = event("evt_1", "payment.paid", &gw);
    let req = |sig: String| {
        Request::post("/api/v1/gateway/webhook")
            .header("x-gateway-signature", sig)
            .header("x-gateway-event-id", "evt_1")
            .body(Body::from(body.clone()))
            .unwrap()
    };
    let r = router
        .clone()
        .oneshot(req(format!("t={},v1=00", now())))
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    assert_eq!(e.db.balance(&PUBKEY).await, 0);
    let r = router.oneshot(req(header(&body, now()))).await.unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(e.db.balance(&PUBKEY).await, SPEC_AMOUNT_MSATS as i64);
}

#[tokio::test]
async fn api_topup_adds_pay_url_and_refuses_zap_requests() {
    let e = env().await;
    let backends = PaymentBackends {
        topups: TopupSource::Gateway(std::sync::Arc::new(e.svc.clone())),
        zaps: None,
        gateway: Some(std::sync::Arc::new(e.svc.clone())),
    };
    let api = ApiBase::new(e.db.db(), nostr_sdk::ClientBuilder::new().build(), backends);
    let r = api.topup(PUBKEY, SPEC_AMOUNT_MSATS, None).await.unwrap();
    let v = serde_json::to_value(&r).unwrap();
    assert!(v["pr"].as_str().unwrap().starts_with("lnbc"));
    assert!(
        v["pay_url"]
            .as_str()
            .unwrap()
            .starts_with("https://gw.test/")
    );
    assert!(!api.zaps_enabled());
    let err = api
        .topup(PUBKEY, SPEC_AMOUNT_MSATS, Some("{}".into()))
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), zap_stream::payments::ZAPS_UNAVAILABLE);
    let err = api
        .zap_invoice(PUBKEY, SPEC_AMOUNT_MSATS, Some("{}".into()))
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), zap_stream::payments::ZAPS_UNAVAILABLE);
}
