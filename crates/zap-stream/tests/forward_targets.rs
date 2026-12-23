#![allow(dead_code)]
mod common;

use common::TestDb;
use std::net::IpAddr;
use std::sync::Arc;
use zap_stream::api_base::ApiBase;
use zap_stream::gateway::{GatewayConfig, GatewayService, Secret};
use zap_stream::payments::{PaymentBackends, TopupSource};

const PUBKEY: [u8; 32] = [9; 32];

fn api(db: &TestDb) -> ApiBase {
    let cfg = GatewayConfig {
        url: "http://127.0.0.1:1".to_string(),
        api_key: Secret::new("k"),
        webhook_secret: Secret::new("s"),
        poll_after_secs: 120,
        timeout_secs: 1,
    };
    let svc = Arc::new(GatewayService::new(&cfg, db.db()).unwrap());
    let backends = PaymentBackends {
        topups: TopupSource::Gateway(svc),
        zaps: None,
        gateway: None,
    };
    ApiBase::new(db.db(), nostr_sdk::ClientBuilder::new().build(), backends).with_forward_resolver(
        Arc::new(|host: &str, _port: u16| {
            if host == "rebind.example.test" {
                Ok(vec!["127.0.0.1".parse::<IpAddr>().unwrap()])
            } else {
                Ok(vec!["8.8.8.8".parse::<IpAddr>().unwrap()])
            }
        }),
    )
}

fn refused_targets() -> Vec<(&'static str, String)> {
    vec![
        ("file", "file:///etc/passwd".to_string()),
        (
            "concat",
            "concat:file:///etc/passwd|rtmp://a.example/x".to_string(),
        ),
        ("metadata", "http://169.254.169.254/".to_string()),
        ("loopback", "rtmp://127.0.0.1/live/key".to_string()),
        ("private", "rtmp://10.0.0.5/x/y".to_string()),
        ("ipv6 loopback", "rtmps://[::1]/x/y".to_string()),
        ("localhost", "rtmp://localhost/x/y".to_string()),
        ("empty", String::new()),
        ("5kb", format!("rtmp://a.example/{}", "k".repeat(5 * 1024))),
        ("newline", "rtmp://a.example/x/y\nz".to_string()),
        ("nul", "rtmp://a.example/x/y\0z".to_string()),
        ("userinfo", "rtmp://a.example@127.0.0.1/x".to_string()),
        ("rebind", "rtmp://rebind.example.test/x/y".to_string()),
    ]
}

#[tokio::test]
async fn forward_audit_lists_stored_bad_targets_from_the_database() {
    let db = TestDb::new().await;
    let uid = db.db().upsert_user(&PUBKEY).await.unwrap();
    db.db()
        .create_forward(uid, "ok", "rtmp://a.rtmp.youtube.com/live2/key", None)
        .await
        .unwrap();
    assert!(
        zap_stream::forward_audit::audit_database(&db.db())
            .await
            .unwrap()
            .is_empty()
    );
    let bad = db
        .db()
        .create_forward(uid, "bad", "rtmp://10.0.0.5/x/secretkey", None)
        .await
        .unwrap();
    let found = zap_stream::forward_audit::audit_database(&db.db())
        .await
        .unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].id, bad);
    assert_eq!(found[0].reason, "forbidden_address");
    assert!(!found[0].target.contains("secretkey"));
}

#[tokio::test]
async fn create_forward_refuses_every_abuse_target() {
    let db = TestDb::new().await;
    let api = api(&db);
    for (label, target) in refused_targets() {
        let r = api.create_forward(PUBKEY, "f", &target).await;
        assert!(r.is_err(), "{label} was accepted");
    }
    assert_eq!(
        db.count("user_stream_forward").await,
        0,
        "a forward was stored"
    );
}

#[tokio::test]
async fn create_forward_accepts_public_targets() {
    let db = TestDb::new().await;
    let api = api(&db);
    for target in [
        "rtmp://a.rtmp.youtube.com/live2/key",
        "rtmps://live.twitch.tv:443/app/key",
    ] {
        api.create_forward(PUBKEY, "f", target).await.unwrap();
    }
    assert_eq!(db.count("user_stream_forward").await, 2);
}

#[tokio::test]
async fn update_forward_refuses_to_enable_a_stored_bad_target() {
    let db = TestDb::new().await;
    let api = api(&db);
    let uid = db.db().upsert_user(&PUBKEY).await.unwrap();
    for (label, target) in refused_targets() {
        let id = db
            .db()
            .create_forward(uid, "legacy", &target, None)
            .await
            .unwrap();
        db.db()
            .update_forward_disabled(uid, id, true)
            .await
            .unwrap();
        let r = api.update_forward(PUBKEY, id, false).await;
        assert!(r.is_err(), "{label} was enabled");
        let stored = db.db().get_user_forward(id).await.unwrap().unwrap();
        assert!(stored.disabled, "{label} was left enabled");
    }
}
