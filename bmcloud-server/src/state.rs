use axum::extract::ws::Message;
use rusqlite::Connection;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

/// Live socket entry: the handle guards against a zombie drop, `outbound` is the push queue.
#[derive(Debug)]
pub struct WsSocket {
    pub connected_at: i64,
    handle: u64,
    outbound: mpsc::Sender<Message>,
}

static WS_HANDLE_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Clone)]
pub struct AppState {
    pub db: Arc<Mutex<Connection>>,
    /// Device ids with a live WSS socket right now. The 30 s offline rule in
    /// `devices` is the fallback; this map is the truth of the moment.
    ws_devices: Arc<Mutex<HashMap<i64, WsSocket>>>,
}

impl AppState {
    pub fn new(conn: Connection) -> Self {
        AppState {
            db: Arc::new(Mutex::new(conn)),
            ws_devices: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Called on WSS upgrade; returns the handle for the matching disconnect.
    /// A reconnect replaces the entry (one entry per device, last wins).
    pub fn ws_connect(
        &self,
        device_id: i64,
        connected_at: i64,
        outbound: mpsc::Sender<Message>,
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
    /// replaced by a newer one) leaves the map alone.
    pub fn ws_disconnect(&self, device_id: i64, handle: u64) {
        let mut sockets = self.ws_devices.lock().unwrap();
        if sockets
            .get(&device_id)
            .is_some_and(|socket| socket.handle == handle)
        {
            sockets.remove(&device_id);
        }
    }

    /// When the device's live socket connected, if there is one.
    pub fn ws_connected_since(&self, device_id: i64) -> Option<i64> {
        self.ws_devices
            .lock()
            .unwrap()
            .get(&device_id)
            .map(|socket| socket.connected_at)
    }

    /// False = no socket or its queue is full; the caller keeps the state (a job stays pending).
    pub fn ws_send(&self, device_id: i64, msg: Message) -> bool {
        self.ws_devices
            .lock()
            .unwrap()
            .get(&device_id)
            .is_some_and(|socket| socket.outbound.try_send(msg).is_ok())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Bytes;

    fn socket() -> (mpsc::Sender<Message>, mpsc::Receiver<Message>) {
        mpsc::channel(2)
    }

    #[test]
    fn connect_and_disconnect_the_same_socket() {
        let state = AppState::new(rusqlite::Connection::open_in_memory().unwrap());
        let (tx, _rx) = socket();
        assert_eq!(state.ws_connected_since(1), None);

        let handle = state.ws_connect(1, 100, tx);
        assert_eq!(state.ws_connected_since(1), Some(100));

        state.ws_disconnect(1, handle);
        assert_eq!(state.ws_connected_since(1), None);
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

        state.ws_disconnect(1, new);
        assert_eq!(state.ws_connected_since(1), None);
    }

    #[test]
    fn disconnect_of_an_unknown_device_is_a_noop() {
        let state = AppState::new(rusqlite::Connection::open_in_memory().unwrap());
        let (tx, _rx) = socket();
        state.ws_connect(1, 100, tx);
        state.ws_disconnect(99, 1); // wrong id, valid handle shape
        assert_eq!(state.ws_connected_since(1), Some(100));
    }

    #[test]
    fn ws_send_reaches_only_the_live_socket() {
        let state = AppState::new(rusqlite::Connection::open_in_memory().unwrap());
        let (tx, mut rx) = socket();
        let handle = state.ws_connect(1, 100, tx);

        assert!(state.ws_send(1, Message::Binary(Bytes::from_static(&[7]))));
        match rx.try_recv() {
            Ok(Message::Binary(bytes)) => assert_eq!(&bytes[..], &[7]),
            other => panic!("expected one binary frame, got {other:?}"),
        }

        state.ws_disconnect(1, handle);
        assert!(!state.ws_send(1, Message::Binary(Bytes::new()))); // gone
        assert!(!state.ws_send(99, Message::Binary(Bytes::new()))); // never was
    }

    #[test]
    fn full_queue_rejects_the_push() {
        let state = AppState::new(rusqlite::Connection::open_in_memory().unwrap());
        let (tx, _rx) = mpsc::channel(1);
        state.ws_connect(1, 100, tx);

        assert!(state.ws_send(1, Message::Binary(Bytes::new())));
        assert!(!state.ws_send(1, Message::Binary(Bytes::new()))); // queue full
    }
}
