use governor::{DefaultKeyedRateLimiter, Quota, RateLimiter};
use nostr_sdk::{Client, Event, RelayUrl};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::{info, warn};

type LaneKey = (RelayUrl, String);

#[derive(Default)]
struct Lane {
    pending: VecDeque<Event>,
    wake: Arc<Notify>,
}

#[derive(Clone)]
pub struct EventQueue {
    client: Client,
    lanes: Arc<Mutex<HashMap<LaneKey, Lane>>>,
    tasks: TaskTracker,
    closing: CancellationToken,
    replacements: Option<Arc<DefaultKeyedRateLimiter<LaneKey>>>,
    send_timeout: Duration,
}

impl EventQueue {
    pub const REPLACE_INTERVAL: Duration = Duration::from_secs(15);
    pub const SEND_TIMEOUT: Duration = Duration::from_secs(10);

    pub fn new(client: Client) -> Self {
        Self::with_timing(client, Self::REPLACE_INTERVAL, Self::SEND_TIMEOUT)
    }

    pub fn with_timing(client: Client, replace_interval: Duration, send_timeout: Duration) -> Self {
        Self {
            client,
            lanes: Default::default(),
            tasks: TaskTracker::new(),
            closing: CancellationToken::new(),
            replacements: Quota::with_period(replace_interval)
                .map(|quota| Arc::new(RateLimiter::keyed(quota))),
            send_timeout,
        }
    }

    pub fn client(&self) -> &Client {
        &self.client
    }

    pub async fn publish(&self, stream: &str, event: Event) {
        let relays = self.client.relays().await;
        let mut lanes = self.lanes();
        for (url, relay) in relays {
            if !relay.flags().has_write() {
                continue;
            }
            let key = (url, stream.to_string());
            let running = lanes.contains_key(&key);
            let lane = lanes.entry(key.clone()).or_default();
            if let Some(coordinate) = event.coordinate() {
                lane.pending
                    .retain(|old| old.coordinate().as_ref() != Some(&coordinate));
            }
            lane.pending.push_back(event.clone());
            lane.wake.notify_one();
            if !running {
                let wake = lane.wake.clone();
                self.tasks.spawn(self.clone().run(key, wake));
            }
        }
    }

    pub async fn close(&self) {
        self.closing.cancel();
        self.tasks.close();
        if tokio::time::timeout(self.send_timeout, self.tasks.wait())
            .await
            .is_err()
        {
            warn!(
                "Gave up on unsent events after {:?}, {} relay queue(s) left",
                self.send_timeout,
                self.tasks.len()
            );
        }
    }

    fn lanes(&self) -> MutexGuard<'_, HashMap<LaneKey, Lane>> {
        self.lanes.lock().unwrap_or_else(|e| e.into_inner())
    }

    async fn run(self, key: LaneKey, wake: Arc<Notify>) {
        loop {
            let replaceable = {
                let mut lanes = self.lanes();
                match lanes.get(&key).and_then(|lane| lane.pending.front()) {
                    Some(head) => head.coordinate().is_some(),
                    None => {
                        lanes.remove(&key);
                        break;
                    }
                }
            };
            if replaceable && let Some(limiter) = &self.replacements {
                tokio::select! {
                    _ = limiter.until_key_ready(&key) => {}
                    _ = self.closing.cancelled() => {}
                    _ = wake.notified() => continue,
                }
            }
            let event = self
                .lanes()
                .get_mut(&key)
                .and_then(|lane| lane.pending.pop_front());
            match event {
                Some(event) if event.is_expired() => {
                    warn!("Dropped expired event {} for {}", event.id, key.0)
                }
                Some(event) => self.send(&key.0, &event).await,
                None => {}
            }
        }
        if let Some(limiter) = &self.replacements {
            limiter.retain_recent();
        }
    }

    async fn send(&self, url: &RelayUrl, event: &Event) {
        let started = Instant::now();
        let send = self.client.send_event_to([url.clone()], event);
        let error = match tokio::time::timeout(self.send_timeout, send).await {
            Ok(Ok(output)) if output.success.contains(url) => {
                info!(
                    "Relay {url} accepted event {} in {:?}",
                    event.id,
                    started.elapsed()
                );
                return;
            }
            Ok(Ok(output)) => output.failed.get(url).cloned().unwrap_or_default(),
            Ok(Err(e)) => e.to_string(),
            Err(_) => "timeout".to_string(),
        };
        warn!(
            "Relay {url} did not accept event {} after {:?}: {error}",
            event.id,
            started.elapsed()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_relay::TestRelay;
    use nostr_sdk::{ClientBuilder, EventBuilder, Keys, Kind, Tag};

    async fn queue(relays: &[&TestRelay], replace_interval: Duration) -> EventQueue {
        let client = ClientBuilder::new().build();
        for relay in relays {
            client.add_relay(&relay.url).await.unwrap();
        }
        client.connect().await;
        client.wait_for_connection(Duration::from_secs(5)).await;
        EventQueue::with_timing(client, replace_interval, Duration::from_millis(300))
    }

    fn live(keys: &Keys, content: &str) -> Event {
        EventBuilder::new(Kind::LiveEvent, content)
            .tag(Tag::identifier("s"))
            .sign_with_keys(keys)
            .unwrap()
    }

    fn note(keys: &Keys, content: &str) -> Event {
        EventBuilder::new(Kind::TextNote, content)
            .sign_with_keys(keys)
            .unwrap()
    }

    fn contents(events: Vec<Event>) -> Vec<String> {
        events.into_iter().map(|e| e.content).collect()
    }

    #[tokio::test]
    async fn silent_relay_delays_neither_the_caller_nor_other_relays() {
        let (silent, healthy) = (TestRelay::silent().await, TestRelay::answering().await);
        let queue = queue(&[&silent, &healthy], Duration::ZERO).await;
        let keys = Keys::generate();
        let started = Instant::now();
        queue.publish("s", note(&keys, "a")).await;
        queue.publish("s", note(&keys, "b")).await;
        assert!(started.elapsed() < Duration::from_millis(100));
        assert_eq!(contents(healthy.wait_for(2).await), ["a", "b"]);
        assert!(started.elapsed() < Duration::from_millis(300));
        assert_eq!(contents(silent.wait_for(2).await), ["a", "b"]);
    }

    #[tokio::test]
    async fn repeated_updates_of_a_stream_send_only_the_latest_per_interval() {
        let relay = TestRelay::answering().await;
        let queue = queue(&[&relay], Duration::from_millis(500)).await;
        let keys = Keys::generate();
        let started = Instant::now();
        queue.publish("s", live(&keys, "start")).await;
        relay.wait_for(1).await;
        for content in ["end", "start again", "end again"] {
            queue.publish("s", live(&keys, content)).await;
        }
        assert_eq!(contents(relay.wait_for(2).await), ["start", "end again"]);
        assert!(started.elapsed() >= Duration::from_millis(500));
    }

    #[tokio::test]
    async fn close_sends_what_is_still_waiting() {
        let relay = TestRelay::answering().await;
        let queue = queue(&[&relay], Duration::from_secs(600)).await;
        let keys = Keys::generate();
        queue.publish("s", live(&keys, "start")).await;
        relay.wait_for(1).await;
        queue.publish("s", live(&keys, "end")).await;
        queue.close().await;
        assert_eq!(contents(relay.received()), ["start", "end"]);
    }
}
