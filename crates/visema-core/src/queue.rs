//! Unified FIFO queue for GIF + audio events with cooldown.
//!
//! The queue worker dequeues items, broadcasts them via WebSocket, and waits
//! for completion (ack from the overlay or timeout) before starting cooldown.
//!
//! Differences from the Python original:
//! - No fire-and-forget `asyncio.create_task` inside a sync function: the
//!   broadcast is awaited directly.
//! - No module-level singleton or global ack callback: the ack signals are
//!   owned by the queue and the overlay server holds references to them.
//! - The worker is driven by `tokio::sync::Notify` instead of polling the
//!   queue every second.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{Mutex, Notify};

/// A single media item waiting in the queue.
#[derive(Debug, Clone)]
pub enum MediaItem {
    Gif {
        url: String,
        duration_secs: u64,
        user: String,
    },
    Audio {
        src: String,
        volume: f64,
        user: String,
    },
}

impl MediaItem {
    pub fn kind(&self) -> &'static str {
        match self {
            MediaItem::Gif { .. } => "gif",
            MediaItem::Audio { .. } => "audio",
        }
    }

    /// The JSON payload broadcast to the overlay (wire format identical to
    /// the Python original).
    pub fn to_payload(&self) -> serde_json::Value {
        match self {
            MediaItem::Gif {
                url,
                duration_secs,
                user,
            } => serde_json::json!({
                "type": "gif",
                "url": url,
                "duration": duration_secs,
                "user": user,
            }),
            MediaItem::Audio { src, volume, user } => serde_json::json!({
                "type": "audio",
                "src": src,
                "volume": volume,
                "user": user,
            }),
        }
    }
}

/// Broadcasts a payload to the overlay. Implemented by the WebSocket
/// manager; a fake can be injected in tests.
#[async_trait::async_trait]
pub trait Broadcast: Send + Sync {
    async fn send(&self, payload: serde_json::Value);
}

/// A completion signal with generation tracking.
///
/// The Python original clears its `asyncio.Event` before broadcasting so an
/// ack arriving early is not lost. `Notify` cannot be cleared, so this type
/// tracks a monotonic counter instead: [`arm`](Self::arm) takes a baseline
/// generation and [`wait_since`](Self::wait_since) only returns when a
/// signal is observed *after* that baseline — an ack belonging to the
/// previous item cannot unblock the current one.
#[derive(Clone)]
pub struct AckSignal {
    counter: Arc<AtomicU64>,
    notify: Arc<Notify>,
}

impl AckSignal {
    pub fn new() -> Self {
        Self {
            counter: Arc::new(AtomicU64::new(0)),
            notify: Arc::new(Notify::new()),
        }
    }

    /// Returns the baseline generation to wait past. Call this *before*
    /// broadcasting the item.
    pub fn arm(&self) -> u64 {
        self.counter.load(Ordering::SeqCst)
    }

    /// Signals completion (an ack from the overlay).
    pub fn signal(&self) {
        self.counter.fetch_add(1, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    /// Waits until a signal arrives after `baseline`, or the timeout expires.
    /// Returns `true` if a completion signal was observed.
    pub async fn wait_since(&self, baseline: u64, timeout: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if self.counter.load(Ordering::SeqCst) > baseline {
                return true;
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return false;
            }
            let remaining = deadline - now;
            tokio::select! {
                _ = self.notify.notified() => continue,
                _ = tokio::time::sleep(remaining) => return false,
            }
        }
    }
}

impl Default for AckSignal {
    fn default() -> Self {
        Self::new()
    }
}

/// Async FIFO queue for media events (GIF + audio).
pub struct MediaQueue {
    max_size: usize,
    cooldown: Duration,
    items: Arc<Mutex<VecDeque<MediaItem>>>,
    item_notify: Arc<Notify>,
    running: Arc<AtomicBool>,
    audio_ack: AckSignal,
    gif_ack: AckSignal,
    broadcast: Arc<dyn Broadcast>,
}

impl MediaQueue {
    /// Creates a queue. The ack signals are shared with the overlay server
    /// (which forwards the overlay's ack messages to them), so they are
    /// injected here rather than created internally.
    pub fn new(
        max_size: usize,
        cooldown: Duration,
        broadcast: Arc<dyn Broadcast>,
        audio_ack: AckSignal,
        gif_ack: AckSignal,
    ) -> Self {
        Self {
            max_size,
            cooldown,
            items: Arc::new(Mutex::new(VecDeque::new())),
            item_notify: Arc::new(Notify::new()),
            running: Arc::new(AtomicBool::new(false)),
            audio_ack,
            gif_ack,
            broadcast,
        }
    }

    /// Adds an item to the queue. Returns `false` if the queue is full.
    pub async fn enqueue(&self, item: MediaItem) -> bool {
        let kind = item.kind();
        let mut guard = self.items.lock().await;
        if guard.len() >= self.max_size {
            tracing::warn!("Queue full, rejecting {kind}");
            return false;
        }
        guard.push_back(item);
        let size = guard.len();
        drop(guard);
        tracing::info!("Enqueued {kind} (queue: {size}/{})", self.max_size);
        self.item_notify.notify_waiters();
        true
    }

    pub async fn len(&self) -> usize {
        self.items.lock().await.len()
    }

    pub async fn is_empty(&self) -> bool {
        self.items.lock().await.is_empty()
    }

    pub fn max_size(&self) -> usize {
        self.max_size
    }

    pub async fn is_full(&self) -> bool {
        self.items.lock().await.len() >= self.max_size
    }

    /// Removes all pending items. Returns the number of items cleared.
    pub async fn clear(&self) -> usize {
        let mut guard = self.items.lock().await;
        let count = guard.len();
        guard.clear();
        if count > 0 {
            tracing::info!("Cleared {} items from queue", count);
        }
        count
    }

    /// The ack signal the overlay sends when audio playback finishes.
    pub fn audio_ack(&self) -> &AckSignal {
        &self.audio_ack
    }

    /// The ack signal the overlay sends when the GIF has been removed.
    pub fn gif_ack(&self) -> &AckSignal {
        &self.gif_ack
    }

    pub fn running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    /// Runs the queue worker loop: dequeue → broadcast → wait for completion
    /// → cooldown. Spawn this as a task; call [`stop`](Self::stop) or cancel
    /// the task to end it.
    pub async fn run(&self) {
        self.running.store(true, Ordering::SeqCst);
        tracing::info!(
            "Queue worker started (max_size={}, cooldown={}s)",
            self.max_size,
            self.cooldown.as_secs()
        );
        while self.running.load(Ordering::SeqCst) {
            let Some(item) = self.next_item().await else {
                break;
            };
            self.process_item(&item).await;
        }
        tracing::info!("Queue worker stopped");
    }

    /// Waits for the next item, or `None` when the worker should stop.
    async fn next_item(&self) -> Option<MediaItem> {
        loop {
            let mut guard = self.items.lock().await;
            if let Some(item) = guard.pop_front() {
                return Some(item);
            }
            drop(guard);
            if !self.running.load(Ordering::SeqCst) {
                return None;
            }
            tokio::select! {
                _ = self.item_notify.notified() => continue,
                _ = tokio::time::sleep(Duration::from_secs(1)) => continue,
            }
        }
    }

    async fn process_item(&self, item: &MediaItem) {
        tracing::info!("Processing {} item", item.kind());

        // Arm the completion signal BEFORE broadcasting so any ack that
        // arrives early is not lost.
        let (ack, baseline) = match item {
            MediaItem::Audio { .. } => (&self.audio_ack, self.audio_ack.arm()),
            MediaItem::Gif { .. } => (&self.gif_ack, self.gif_ack.arm()),
        };

        let payload = item.to_payload();
        self.broadcast.send(payload).await;

        // Wait for completion (ack from the overlay or timeout).
        let timeout = match item {
            MediaItem::Audio { .. } => Duration::from_secs(30),
            MediaItem::Gif { duration_secs, .. } => Duration::from_secs(duration_secs + 1),
        };
        if !ack.wait_since(baseline, timeout).await {
            tracing::warn!(
                "{} completion timeout ({}s), continuing",
                item.kind(),
                timeout.as_secs()
            );
        }

        if self.cooldown > Duration::ZERO {
            tracing::debug!("Cooldown {}s before next item", self.cooldown.as_secs());
            tokio::time::sleep(self.cooldown).await;
        }
    }

    /// Signals the worker to stop (it exits within ~1s).
    pub fn stop(&self) {
        self.running.store(false, Ordering::SeqCst);
        self.item_notify.notify_waiters();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Records every payload sent through it.
    #[derive(Default)]
    struct FakeBroadcast {
        sent: tokio::sync::Mutex<Vec<serde_json::Value>>,
    }

    #[async_trait::async_trait]
    impl Broadcast for FakeBroadcast {
        async fn send(&self, payload: serde_json::Value) {
            self.sent.lock().await.push(payload);
        }
    }

    fn gif(url: &str) -> MediaItem {
        MediaItem::Gif {
            url: url.to_string(),
            duration_secs: 1,
            user: "viewer".into(),
        }
    }

    fn audio(src: &str) -> MediaItem {
        MediaItem::Audio {
            src: src.to_string(),
            volume: 1.0,
            user: "viewer".into(),
        }
    }

    /// Test queue with a 10ms cooldown and fresh ack signals.
    fn test_queue(max_size: usize, broadcast: Arc<FakeBroadcast>) -> MediaQueue {
        MediaQueue::new(
            max_size,
            Duration::from_millis(10),
            broadcast,
            AckSignal::new(),
            AckSignal::new(),
        )
    }

    #[tokio::test]
    async fn initial_state() {
        let q = test_queue(3, Arc::new(FakeBroadcast::default()));
        assert_eq!(q.len().await, 0);
        assert!(!q.is_full().await);
    }

    #[tokio::test]
    async fn enqueue_multiple_until_full() {
        let q = test_queue(3, Arc::new(FakeBroadcast::default()));
        assert!(q.enqueue(gif("a")).await);
        assert!(q.enqueue(audio("/sounds/b.mp3")).await);
        assert!(q.enqueue(gif("c")).await);
        assert!(q.is_full().await);
        assert!(!q.enqueue(gif("d")).await);
        assert_eq!(q.len().await, 3);
    }

    #[tokio::test]
    async fn clear_queue() {
        let q = test_queue(5, Arc::new(FakeBroadcast::default()));
        q.enqueue(gif("a")).await;
        q.enqueue(audio("/sounds/b.mp3")).await;
        assert_eq!(q.len().await, 2);
        assert_eq!(q.clear().await, 2);
        assert_eq!(q.len().await, 0);
        assert!(!q.is_full().await);
        assert_eq!(q.clear().await, 0);
    }

    #[tokio::test]
    async fn worker_processes_items_in_fifo_order() {
        let broadcast = Arc::new(FakeBroadcast::default());
        let q = Arc::new(test_queue(5, Arc::clone(&broadcast)));
        q.enqueue(gif("https://i.giphy.com/media/first.gif")).await;
        q.enqueue(audio("/sounds/bruh.mp3")).await;

        let q_task = Arc::clone(&q);
        let task = tokio::spawn(async move { q_task.run().await });

        // The audio item has no real overlay ack in the test, so signal it
        // ourselves once it has been broadcast.
        tokio::time::sleep(Duration::from_millis(100)).await;
        q.audio_ack().signal();

        // GIF wait is 2s (duration 1 + 1) + 10ms cooldown.
        tokio::time::sleep(Duration::from_millis(2500)).await;
        q.stop();
        task.await.unwrap();

        let sent = broadcast.sent.lock().await;
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0]["type"], "gif");
        assert_eq!(sent[0]["url"], "https://i.giphy.com/media/first.gif");
        assert_eq!(sent[1]["type"], "audio");
        assert_eq!(sent[1]["src"], "/sounds/bruh.mp3");
    }

    #[tokio::test]
    async fn audio_ack_unblocks_worker() {
        let broadcast = Arc::new(FakeBroadcast::default());
        let q = Arc::new(test_queue(5, Arc::clone(&broadcast)));
        q.enqueue(audio("/sounds/test.mp3")).await;
        let q_task = Arc::clone(&q);
        let task = tokio::spawn(async move { q_task.run().await });

        // Wait for the item to be broadcast.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(broadcast.sent.lock().await.len(), 1);

        // Without an ack the worker would wait 30s; with the ack it moves on
        // almost immediately. Enqueue a second item and check it is
        // broadcast quickly after the ack.
        q.enqueue(gif("https://i.giphy.com/media/second.gif")).await;
        q.audio_ack().signal();
        tokio::time::sleep(Duration::from_millis(2500)).await;

        q.stop();
        task.await.unwrap();
        assert_eq!(broadcast.sent.lock().await.len(), 2);
    }

    #[tokio::test]
    async fn stale_ack_does_not_unblock_next_item() {
        // An ack that arrives for the *previous* item (i.e. before the
        // baseline is armed for the next one) must not complete the next item.
        let signal = AckSignal::new();
        signal.signal(); // stale ack from the previous item
        let baseline = signal.arm();
        let start = std::time::Instant::now();
        let completed = signal
            .wait_since(baseline, Duration::from_millis(100))
            .await;
        assert!(!completed);
        assert!(start.elapsed() >= Duration::from_millis(90));
    }

    #[tokio::test]
    async fn fresh_ack_completes_wait() {
        let signal = AckSignal::new();
        let baseline = signal.arm();
        let signaller = signal.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            signaller.signal();
        });
        let completed = signal.wait_since(baseline, Duration::from_secs(5)).await;
        assert!(completed);
    }
}
