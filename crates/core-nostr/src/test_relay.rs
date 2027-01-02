use axum::Router;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::routing::any;
use nostr_sdk::{ClientMessage, Event, JsonUtil, RelayMessage};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::TcpListener;

#[derive(Clone)]
pub struct TestRelay {
    pub url: String,
    received: Arc<Mutex<Vec<Event>>>,
}

impl TestRelay {
    pub async fn answering() -> Self {
        Self::start(Some(Duration::ZERO)).await
    }

    pub async fn slow(delay: Duration) -> Self {
        Self::start(Some(delay)).await
    }

    pub async fn silent() -> Self {
        Self::start(None).await
    }

    pub fn received(&self) -> Vec<Event> {
        self.received.lock().unwrap().clone()
    }

    pub async fn wait_for(&self, count: usize) -> Vec<Event> {
        let all = async {
            while self.received().len() < count {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), all)
            .await
            .expect("relay did not receive the events");
        self.received()
    }

    async fn start(answer: Option<Duration>) -> Self {
        let received = Arc::new(Mutex::new(Vec::new()));
        let seen = received.clone();
        let app = Router::new().route(
            "/",
            any(move |ws: WebSocketUpgrade| {
                let seen = seen.clone();
                async move { ws.on_upgrade(move |socket| serve(socket, seen, answer)) }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { url, received }
    }
}

async fn serve(mut socket: WebSocket, seen: Arc<Mutex<Vec<Event>>>, answer: Option<Duration>) {
    while let Some(Ok(message)) = socket.recv().await {
        let Message::Text(text) = message else {
            continue;
        };
        let Ok(ClientMessage::Event(event)) = ClientMessage::from_json(text.as_bytes()) else {
            continue;
        };
        let event = event.into_owned();
        let ok = RelayMessage::ok(event.id, true, "").as_json();
        seen.lock().unwrap().push(event);
        let Some(delay) = answer else {
            continue;
        };
        tokio::time::sleep(delay).await;
        if socket.send(Message::Text(ok.into())).await.is_err() {
            break;
        }
    }
}
