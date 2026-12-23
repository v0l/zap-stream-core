use std::cell::Cell;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvError, SendError, SyncSender, TrySendError, sync_channel};
use sysinfo::System;
use tracing::warn;

pub(crate) trait QueueItem {
    fn droppable_bytes(&self) -> Option<u64>;
}

pub(crate) fn host_free_memory() -> u64 {
    let mut sys = System::new();
    sys.refresh_memory();
    let host = sys.available_memory();
    if sys.total_memory() == 0 {
        return host;
    }
    match sys.cgroup_limits() {
        Some(c) => host.min(c.total_memory.saturating_sub(c.rss)),
        None => host,
    }
}

pub(crate) struct WorkSender<T> {
    tx: SyncSender<T>,
    queued_bytes: Arc<AtomicU64>,
    free_memory: Box<dyn Fn() -> u64 + Send>,
    drop_when_behind: bool,
    dropped: Cell<u64>,
    offered: Cell<usize>,
    depth: usize,
    label: String,
}

pub(crate) struct WorkReceiver<T> {
    rx: Receiver<T>,
    queued_bytes: Arc<AtomicU64>,
}

pub(crate) fn work_queue<T: QueueItem>(
    depth: usize,
    label: String,
    drop_when_behind: bool,
    free_memory: impl Fn() -> u64 + Send + 'static,
) -> (WorkSender<T>, WorkReceiver<T>) {
    let (tx, rx) = sync_channel(depth);
    let queued_bytes = Arc::new(AtomicU64::new(0));
    (
        WorkSender {
            tx,
            queued_bytes: queued_bytes.clone(),
            free_memory: Box::new(free_memory),
            drop_when_behind,
            dropped: Cell::new(0),
            offered: Cell::new(0),
            depth,
            label,
        },
        WorkReceiver { rx, queued_bytes },
    )
}

impl<T: QueueItem> WorkSender<T> {
    pub fn send(&self, item: T) -> Result<(), SendError<T>> {
        let droppable = item.droppable_bytes().filter(|_| self.drop_when_behind);
        let bytes = item.droppable_bytes().unwrap_or(0);
        let queued = self.queued_bytes.load(Ordering::SeqCst);

        if droppable.is_some() {
            if self.offered.get() == self.depth {
                self.report_dropped();
                self.offered.set(0);
            }
            self.offered.set(self.offered.get() + 1);
            if queued > 0 && queued.saturating_add(bytes) > (self.free_memory)() {
                self.dropped.set(self.dropped.get() + 1);
                return Ok(());
            }
        }

        self.queued_bytes.fetch_add(bytes, Ordering::SeqCst);
        let sent = if droppable.is_some() {
            match self.tx.try_send(item) {
                Ok(()) => Ok(()),
                Err(TrySendError::Full(_)) => {
                    self.queued_bytes.fetch_sub(bytes, Ordering::SeqCst);
                    self.dropped.set(self.dropped.get() + 1);
                    return Ok(());
                }
                Err(TrySendError::Disconnected(item)) => Err(SendError(item)),
            }
        } else {
            self.tx.send(item)
        };
        if sent.is_err() {
            self.queued_bytes.fetch_sub(bytes, Ordering::SeqCst);
        }
        sent
    }
}

impl<T> WorkSender<T> {
    fn report_dropped(&self) {
        let dropped = self.dropped.replace(0);
        if dropped > 0 {
            warn!(
                "{}: worker is behind, dropped {} video frames (queued {} bytes, host free {} bytes, depth {} frames)",
                self.label,
                dropped,
                self.queued_bytes.load(Ordering::SeqCst),
                (self.free_memory)(),
                self.depth
            );
        }
    }
}

impl<T> Drop for WorkSender<T> {
    fn drop(&mut self) {
        self.report_dropped();
    }
}

impl<T: QueueItem> WorkReceiver<T> {
    pub fn recv(&self) -> Result<T, RecvError> {
        let item = self.rx.recv()?;
        let bytes = item.droppable_bytes().unwrap_or(0);
        self.queued_bytes.fetch_sub(bytes, Ordering::SeqCst);
        Ok(item)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;
    use std::time::Duration;

    #[derive(Debug)]
    enum Item {
        Frame(u64),
        Control,
    }

    impl QueueItem for Item {
        fn droppable_bytes(&self) -> Option<u64> {
            match self {
                Item::Frame(b) => Some(*b),
                Item::Control => None,
            }
        }
    }

    const FRAME: u64 = 1000;

    fn send_without_consumer(
        depth: usize,
        free: u64,
        frames: usize,
    ) -> (WorkSender<Item>, WorkReceiver<Item>) {
        let (tx, rx) = work_queue(depth, "test".to_string(), true, move || free);
        let (done_tx, done_rx) = channel();
        std::thread::spawn(move || {
            for _ in 0..frames {
                tx.send(Item::Frame(FRAME)).unwrap();
            }
            done_tx.send(tx).unwrap();
        });
        let tx = done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("producer blocked behind a slow consumer");
        (tx, rx)
    }

    fn queued(tx: &WorkSender<Item>) -> u64 {
        tx.queued_bytes.load(Ordering::SeqCst)
    }

    fn deliver_all(drop_when_behind: bool, item: fn() -> Item) -> usize {
        let (tx, rx) = work_queue(2, "test".to_string(), drop_when_behind, || 0);
        let producer = std::thread::spawn(move || {
            for _ in 0..10 {
                tx.send(item()).unwrap();
            }
        });
        let mut got = 0;
        while rx.recv().is_ok() {
            got += 1;
        }
        producer.join().unwrap();
        got
    }

    #[test]
    fn slow_consumer_never_holds_more_than_the_host_has_free() {
        let (tx, _rx) = send_without_consumer(120, 4 * FRAME, 100);
        assert_eq!(queued(&tx), 4 * FRAME);
        assert_eq!(tx.dropped.get(), 96);
    }

    #[test]
    fn slow_consumer_never_holds_more_than_the_queue_depth() {
        let (tx, _rx) = send_without_consumer(8, u64::MAX, 100);
        assert_eq!(queued(&tx), 8 * FRAME);
        assert_eq!(tx.dropped.get(), 92);
    }

    #[test]
    fn a_host_with_nothing_free_still_passes_one_frame() {
        let (tx, rx) = send_without_consumer(8, 0, 10);
        assert_eq!(queued(&tx), FRAME);
        rx.recv().unwrap();
        tx.send(Item::Frame(FRAME)).unwrap();
        assert_eq!(queued(&tx), FRAME);
    }

    #[test]
    fn items_that_cannot_be_dropped_are_all_delivered() {
        assert_eq!(deliver_all(true, || Item::Control), 10);
    }

    #[test]
    fn offline_input_keeps_every_frame() {
        assert_eq!(deliver_all(false, || Item::Frame(FRAME)), 10);
    }

    #[derive(Clone, Default)]
    struct Log(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for Log {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn drops_are_summarised_once_per_queue_depth() {
        let log = Log::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            let (tx, _rx) = work_queue(2, "var a".to_string(), true, || u64::MAX);
            for _ in 0..7 {
                tx.send(Item::Frame(FRAME)).unwrap();
            }
        });
        let text = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
        let counts: Vec<_> = text
            .lines()
            .filter_map(|l| l.split_once("var a: worker is behind, dropped "))
            .map(|(_, rest)| rest.split(' ').next().unwrap())
            .collect();
        assert_eq!(counts, ["2", "2", "1"], "{text}");
    }

    #[test]
    fn host_reports_free_memory() {
        assert!(host_free_memory() > 0);
    }
}
