use axum::extract::ws::Message;
use rusqlite::Connection;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Notify, mpsc};

/// What may be queued for the socket loop to send.
#[derive(Debug)]
pub enum Outbound {
    Frame(Message),
    /// A Job push followed by its firmware transfer on the same socket.
    Job {
        frame: Message,
        firmware: Arc<Vec<u8>>,
    },
}

/// Live socket entry: the handle guards against a zombie drop, `outbound` is the push queue.
#[derive(Debug)]
pub struct WsSocket {
    pub connected_at: i64,
    handle: u64,
    outbound: mpsc::Sender<Outbound>,
}

static WS_HANDLE_SEQ: AtomicU64 = AtomicU64::new(1);

/// How long a socket may stay silent before the server hangs up — liveness is
/// proven only by incoming frames (WS pings from the stand), never by pushes.
pub const WS_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone)]
pub struct AppState {
    pub db: Arc<Mutex<Connection>>,
    /// Device ids with a live WSS socket right now — the liveness truth
    /// (no entry = offline).
    ws_devices: Arc<Mutex<HashMap<i64, WsSocket>>>,
    /// When a device's socket last dropped (in-memory: a restart forgets it).
    ws_last_seen: Arc<Mutex<HashMap<i64, i64>>>,
    /// Live consumer subscriptions per stream, woken on every appended chunk
    /// and on close — the push behind the consumer WS face.
    stream_subs: Arc<Mutex<HashMap<i64, Vec<Arc<Notify>>>>>,
    /// Overridden with a tiny value by tests of the idle rule.
    pub ws_idle_timeout: Duration,
}

impl AppState {
    pub fn new(conn: Connection) -> Self {
        Self::new_with_ws_idle_timeout(conn, WS_IDLE_TIMEOUT)
    }

    pub fn new_with_ws_idle_timeout(conn: Connection, ws_idle_timeout: Duration) -> Self {
        AppState {
            db: Arc::new(Mutex::new(conn)),
            ws_devices: Arc::new(Mutex::new(HashMap::new())),
            ws_last_seen: Arc::new(Mutex::new(HashMap::new())),
            stream_subs: Arc::new(Mutex::new(HashMap::new())),
            ws_idle_timeout,
        }
    }

    /// Called on WSS upgrade; returns the handle for the matching disconnect.
    /// A reconnect replaces the entry (one entry per device, last wins).
    pub fn ws_connect(
        &self,
        device_id: i64,
        connected_at: i64,
        outbound: mpsc::Sender<Outbound>,
    ) -> u64 {
        let handle = WS_HANDLE_SEQ.fetch_add(1, Ordering::Relaxed);
        self.ws_devices.lock().unwrap().insert(
            device_id,
            WsSocket {
                connected_at,
                handle,
                outbound,
            },
        );
        handle
    }

    /// Called when the socket loop ends; a stale handle (this socket was
    /// replaced by a newer one) leaves the maps alone.
    pub fn ws_disconnect(&self, device_id: i64, handle: u64) {
        let mut sockets = self.ws_devices.lock().unwrap();
        if sockets
            .get(&device_id)
            .is_some_and(|socket| socket.handle == handle)
        {
            sockets.remove(&device_id);
            self.ws_last_seen
                .lock()
                .unwrap()
                .insert(device_id, crate::auth::unix_now());
        }
    }

    /// Drop every trace of the device (on delete); the dropped sender ends its live socket loop.
    pub fn ws_forget(&self, device_id: i64) {
        self.ws_devices.lock().unwrap().remove(&device_id);
        self.ws_last_seen.lock().unwrap().remove(&device_id);
    }

    /// When the device's live socket connected, if there is one.
    pub fn ws_connected_since(&self, device_id: i64) -> Option<i64> {
        self.ws_devices
            .lock()
            .unwrap()
            .get(&device_id)
            .map(|socket| socket.connected_at)
    }

    /// When the device's socket dropped; None while online or never seen.
    pub fn ws_last_seen(&self, device_id: i64) -> Option<i64> {
        if self.ws_connected_since(device_id).is_some() {
            return None;
        }
        self.ws_last_seen.lock().unwrap().get(&device_id).copied()
    }

    /// Attach a consumer to a stream; `stream_unsubscribe` detaches it.
    pub fn stream_subscribe(&self, stream_id: i64) -> Arc<Notify> {
        let notify = Arc::new(Notify::new());
        self.stream_subs
            .lock()
            .unwrap()
            .entry(stream_id)
            .or_default()
            .push(notify.clone());
        notify
    }

    /// Detach a consumer; `true` when it was the last subscriber of the stream.
    pub fn stream_unsubscribe(&self, stream_id: i64, notify: &Arc<Notify>) -> bool {
        let mut subs = self.stream_subs.lock().unwrap();
        let last = subs.get_mut(&stream_id).is_some_and(|list| {
            list.retain(|n| !Arc::ptr_eq(n, notify));
            list.is_empty()
        });
        if last {
            subs.remove(&stream_id);
        }
        last
    }

    /// Whether any consumer socket is attached to the stream right now.
    pub fn stream_has_subscribers(&self, stream_id: i64) -> bool {
        self.stream_subs
            .lock()
            .unwrap()
            .get(&stream_id)
            .is_some_and(|list| !list.is_empty())
    }

    /// Wake every live subscriber of the stream.
    pub fn stream_notify(&self, stream_id: i64) {
        if let Some(list) = self.stream_subs.lock().unwrap().get(&stream_id) {
            for notify in list {
                notify.notify_one();
            }
        }
    }

    /// False = no socket or its queue is full; the caller keeps the state (a job stays pending).
    pub fn ws_send(&self, device_id: i64, msg: Message) -> bool {
        self.ws_send_outbound(device_id, Outbound::Frame(msg))
    }

    /// Queue a Job push; the socket loop streams the firmware after sending it.
    pub fn ws_send_job(&self, device_id: i64, frame: Message, firmware: Arc<Vec<u8>>) -> bool {
        self.ws_send_outbound(device_id, Outbound::Job { frame, firmware })
    }

    fn ws_send_outbound(&self, device_id: i64, out: Outbound) -> bool {
        self.ws_devices
            .lock()
            .unwrap()
            .get(&device_id)
            .is_some_and(|socket| socket.outbound.try_send(out).is_ok())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Bytes;

    fn socket() -> (mpsc::Sender<Outbound>, mpsc::Receiver<Outbound>) {
        mpsc::channel(2)
    }

    #[test]
    fn connect_and_disconnect_the_same_socket() {
        let state = AppState::new(rusqlite::Connection::open_in_memory().unwrap());
        let (tx, _rx) = socket();
        assert_eq!(state.ws_connected_since(1), None);
        assert_eq!(state.ws_last_seen(1), None); // never connected

        let handle = state.ws_connect(1, 100, tx);
        assert_eq!(state.ws_connected_since(1), Some(100));
        assert_eq!(state.ws_last_seen(1), None); // online — no "last seen"

        state.ws_disconnect(1, handle);
        assert_eq!(state.ws_connected_since(1), None);
        assert!(state.ws_last_seen(1).is_some());
    }

    #[test]
    fn reconnect_replaces_and_old_drop_does_not_clear_the_new_socket() {
        let state = AppState::new(rusqlite::Connection::open_in_memory().unwrap());
        let (tx_old, _rx_old) = socket();
        let (tx_new, _rx_new) = socket();
        let old = state.ws_connect(1, 100, tx_old);
        let new = state.ws_connect(1, 200, tx_new);
        assert_eq!(state.ws_connected_since(1), Some(200)); // last wins

        state.ws_disconnect(1, old); // the zombie socket finally drops
        assert_eq!(state.ws_connected_since(1), Some(200));
        assert_eq!(state.ws_last_seen(1), None); // still online via the new socket

        state.ws_disconnect(1, new);
        assert_eq!(state.ws_connected_since(1), None);
        assert!(state.ws_last_seen(1).is_some());
    }

    #[test]
    fn disconnect_of_an_unknown_device_is_a_noop() {
        let state = AppState::new(rusqlite::Connection::open_in_memory().unwrap());
        let (tx, _rx) = socket();
        state.ws_connect(1, 100, tx);
        state.ws_disconnect(99, 1); // wrong id, valid handle shape
        assert_eq!(state.ws_connected_since(1), Some(100));
        assert_eq!(state.ws_last_seen(1), None);
    }

    #[test]
    fn forget_erases_the_last_seen_trace() {
        let state = AppState::new(rusqlite::Connection::open_in_memory().unwrap());
        let (tx, _rx) = socket();
        let handle = state.ws_connect(1, 100, tx);
        state.ws_disconnect(1, handle);
        assert!(state.ws_last_seen(1).is_some());

        state.ws_forget(1);
        assert_eq!(state.ws_last_seen(1), None);
    }

    #[test]
    fn ws_send_reaches_only_the_live_socket() {
        let state = AppState::new(rusqlite::Connection::open_in_memory().unwrap());
        let (tx, mut rx) = socket();
        let handle = state.ws_connect(1, 100, tx);

        assert!(state.ws_send(1, Message::Binary(Bytes::from_static(&[7]))));
        match rx.try_recv() {
            Ok(Outbound::Frame(Message::Binary(bytes))) => assert_eq!(&bytes[..], &[7]),
            other => panic!("expected one frame, got {other:?}"),
        }

        state.ws_disconnect(1, handle);
        assert!(!state.ws_send(1, Message::Binary(Bytes::new()))); // gone
        assert!(!state.ws_send(99, Message::Binary(Bytes::new()))); // never was
    }

    #[test]
    fn full_queue_rejects_the_push() {
        let state = AppState::new(rusqlite::Connection::open_in_memory().unwrap());
        let (tx, _rx) = mpsc::channel::<Outbound>(1);
        state.ws_connect(1, 100, tx);

        assert!(state.ws_send(1, Message::Binary(Bytes::new())));
        assert!(!state.ws_send(1, Message::Binary(Bytes::new()))); // queue full
    }

    #[tokio::test]
    async fn subscribers_are_woken_and_the_last_detach_is_reported() {
        let state = AppState::new(rusqlite::Connection::open_in_memory().unwrap());
        let a = state.stream_subscribe(1);
        let b = state.stream_subscribe(1);

        let waited = tokio::time::timeout(std::time::Duration::from_millis(100), a.notified());
        state.stream_notify(1);
        assert!(waited.await.is_ok());

        assert!(!state.stream_unsubscribe(1, &a)); // b is still subscribed
        state.stream_notify(1); // the remaining one stays reachable
        assert!(state.stream_unsubscribe(1, &b)); // the last one ends the set
        state.stream_notify(1); // nobody left — a no-op
    }

    #[test]
    fn job_push_carries_the_firmware_blob() {
        let state = AppState::new(rusqlite::Connection::open_in_memory().unwrap());
        let (tx, mut rx) = socket();
        state.ws_connect(1, 100, tx);

        let firmware = Arc::new(vec![1, 2, 3]);
        assert!(state.ws_send_job(1, Message::Binary(Bytes::new()), firmware));
        match rx.try_recv() {
            Ok(Outbound::Job { firmware, .. }) => assert_eq!(&firmware[..], &[1, 2, 3]),
            other => panic!("expected a job push, got {other:?}"),
        }
    }
}
