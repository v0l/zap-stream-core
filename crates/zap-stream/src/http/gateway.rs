use crate::gateway::{GatewayService, WEBHOOK_PATH};
use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use std::sync::Arc;

pub struct GatewayRouter;

impl GatewayRouter {
    pub fn router(service: Arc<GatewayService>) -> Router {
        Router::new()
            .route(WEBHOOK_PATH, post(Self::webhook))
            .with_state(service)
    }

    async fn webhook(
        State(svc): State<Arc<GatewayService>>,
        headers: HeaderMap,
        body: Bytes,
    ) -> StatusCode {
        let header = |n: &str| headers.get(n).and_then(|v| v.to_str().ok());
        let now = chrono::Utc::now().timestamp();
        let code = svc
            .handle_webhook(
                header("x-gateway-signature"),
                header("x-gateway-event-id"),
                &body,
                now,
            )
            .await;
        StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
    }
}
