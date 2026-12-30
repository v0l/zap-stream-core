use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::TcpListener;

pub const SPEC_INVOICE: &str = "lnbc25m1pvjluezpp5qqqsyqcyq5rqwzqfqqqsyqcyq5rqwzqfqqqsyqcyq5rqwzqfqypqdq5vdhkven9v5sxyetpdeessp5zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zygs9q5sqqqqqqqqqqqqqqqpqsq67gye39hfg3zd8rgc80k32tvy9xk2xunwm5lzexnvpx6fd77en8qaq424dxgt56cag2dpt359k3ssyhetktkpqh24jqnjyw6uqd08sgptq44qu";
pub const SPEC_AMOUNT_MSATS: u64 = 2_500_000_000;
pub const SPEC_PAYMENT_HASH: &str =
    "0001020304050607080900010203040506070809000102030405060708090102";

#[derive(Default)]
pub struct FakeState {
    pub create_failures: u32,
    pub create_delay: Option<Duration>,
    pub attempt_fails: bool,
    pub payments: HashMap<String, Value>,
    pub by_key: HashMap<String, String>,
    pub create_bodies: Vec<Value>,
    pub create_keys: Vec<String>,
    pub create_calls: u32,
    pub auth_headers: Vec<String>,
    pub get_calls: u32,
}

#[derive(Clone, Default)]
pub struct Fake(pub Arc<Mutex<FakeState>>);

impl Fake {
    pub fn set_status(&self, id: &str, status: &str) {
        let mut s = self.0.lock().unwrap();
        s.payments.get_mut(id).unwrap()["status"] = json!(status);
    }

    pub fn only_payment_id(&self) -> String {
        let s = self.0.lock().unwrap();
        assert_eq!(s.payments.len(), 1);
        s.payments.keys().next().unwrap().clone()
    }

    pub async fn serve(&self) -> String {
        let app = Router::new()
            .route("/v1/payments", post(create))
            .route("/v1/payments/{id}", get(read))
            .route("/v1/payments/{id}/attempts", post(attempt))
            .with_state(self.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr: SocketAddr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    }
}

type Reply = (StatusCode, Json<Value>);

pub struct TestDb(zap_stream_test_db::TestDb);

impl std::ops::Deref for TestDb {
    type Target = zap_stream_test_db::TestDb;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl TestDb {
    pub async fn new() -> Self {
        let test = Self(zap_stream_test_db::TestDb::new().await);
        test.db().migrate().await.unwrap();
        test
    }

    pub fn db(&self) -> zap_stream_db::ZapStreamDb {
        zap_stream_db::ZapStreamDb::from_pool(self.pool.clone())
    }

    pub async fn balance(&self, pubkey: &[u8; 32]) -> i64 {
        sqlx::query_scalar("select balance from user where pubkey = ?")
            .bind(pubkey.as_slice())
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    pub async fn count(&self, table: &str) -> i64 {
        sqlx::query_scalar(&format!("select count(*) from {table}"))
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    pub async fn age_payments(&self, secs: i64) {
        sqlx::query(
            "update payment set created = date_sub(current_timestamp(), interval ? second), expires = date_add(current_timestamp(), interval 1 hour)",
        )
        .bind(secs)
        .execute(&self.pool)
        .await
        .unwrap();
    }
}

async fn create(State(f): State<Fake>, headers: HeaderMap, Json(body): Json<Value>) -> Reply {
    let delay = {
        let mut s = f.0.lock().unwrap();
        s.create_calls += 1;
        s.auth_headers.push(
            headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_string(),
        );
        s.create_delay
    };
    if let Some(d) = delay {
        tokio::time::sleep(d).await;
    }
    let mut s = f.0.lock().unwrap();
    if s.create_failures > 0 {
        s.create_failures -= 1;
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "boom"})),
        );
    }
    let key = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    s.create_keys.push(key.clone());
    if let Some(id) = s.by_key.get(&key) {
        return (StatusCode::OK, Json(s.payments[id].clone()));
    }
    let id = format!("{:032x}", s.payments.len() + 1);
    let p = json!({
        "id": id,
        "status": "pending",
        "pay_url": format!("https://gw.test/pay/{id}"),
        "attempts": [],
    });
    s.create_bodies.push(body);
    s.by_key.insert(key, id.clone());
    s.payments.insert(id, p.clone());
    (StatusCode::CREATED, Json(p))
}

async fn attempt(State(f): State<Fake>, Path(id): Path<String>, Json(body): Json<Value>) -> Reply {
    let mut s = f.0.lock().unwrap();
    if s.attempt_fails {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "no wallet"})),
        );
    }
    assert_eq!(body["method"], "lightning");
    let Some(p) = s.payments.get_mut(&id) else {
        return (StatusCode::NOT_FOUND, Json(json!({"error": "not found"})));
    };
    p["attempts"] = json!([{"status": "pending", "details": {"bolt11": SPEC_INVOICE}}]);
    (StatusCode::OK, Json(p.clone()))
}

async fn read(State(f): State<Fake>, Path(id): Path<String>) -> Reply {
    let mut s = f.0.lock().unwrap();
    s.get_calls += 1;
    match s.payments.get(&id) {
        Some(p) => (StatusCode::OK, Json(p.clone())),
        None => (StatusCode::NOT_FOUND, Json(json!({"error": "not found"}))),
    }
}
