use crate::auth::{AuthDevice, unix_now};
use crate::firmwares;
use crate::pb::{self, Ack, DeviceMessage, Error, ServerMessage};
use crate::state::AppState;

use axum::{
    body::Bytes,
    extract::State,
    extract::ws::{Message, WebSocket, WebSocketUpgrade},
    response::Response,
};

use prost::Message as _;

use rusqlite::params;

use tokio::sync::mpsc;

/// Bounded push queue; full = the push is dropped, the job waits for reconnect.
const WS_PUSH_QUEUE: usize = 32;

pub async fn device_ws_connect(
    State(state): State<AppState>,
    ws: WebSocketUpgrade,
    device: AuthDevice,
) -> Response {
    ws.on_upgrade(move |socket| device_socket(state, device, socket))
}

async fn device_socket(state: AppState, device: AuthDevice, mut socket: WebSocket) {
    let (tx, mut rx) = mpsc::channel::<Message>(WS_PUSH_QUEUE);
    // The live socket is the truth for monitoring; the 30 s offline rule is the fallback.
    let handle = state.ws_connect(device.id, unix_now(), tx.clone());
    enqueue_pending_jobs(&state, device.id, &tx);
    // Dropped here: rx closes once a newer socket replaces this one, ending this loop.
    drop(tx);

    loop {
        tokio::select! {
            // Server-initiated pushes (jobs now, stream commands later).
            frame = rx.recv() => {
                let Some(frame) = frame else { break };
                if socket.send(frame).await.is_err() {
                    break;
                }
            }
            // Device frames — one binary frame in, one out.
            incoming = socket.recv() => {
                let Some(Ok(msg)) = incoming else { break };
                // Pings are answered by tungstenite itself; pongs are not ours to handle.
                if matches!(msg, Message::Ping(_) | Message::Pong(_)) {
                    continue;
                }
                // Tech debt (stage 1): blocking DB lock in async context — fix before stream frames ride this socket.
                let Some(reply) = handle_message(&state, &device, msg) else {
                    break;
                };
                if socket.send(reply).await.is_err() {
                    break;
                }
            }
        }
    }
    state.ws_disconnect(device.id, handle);
}

/// Pending jobs go out right after (re)connect; at-least-once, the stand dedupes by job_id.
fn enqueue_pending_jobs(state: &AppState, device_id: i64, tx: &mpsc::Sender<Message>) {
    match firmwares::pending_job_frames(state, device_id) {
        Ok(frames) => {
            for frame in frames {
                if tx.try_send(frame).is_err() {
                    break; // queue full — the rest stays pending
                }
            }
        }
        Err(e) => eprintln!("device ws: pending jobs lookup failed: {e}"),
    }
}

/// One binary protobuf frame in — one out (DeviceMessage → ServerMessage).
fn handle_message(state: &AppState, device: &AuthDevice, msg: Message) -> Option<Message> {
    let bytes = match msg {
        Message::Binary(bytes) => bytes,
        Message::Close(_) | Message::Ping(_) | Message::Pong(_) => return None,
        _ => return Some(encode(error("binary frames expected"))),
    };

    let incoming = match DeviceMessage::decode(bytes.as_ref()) {
        Ok(msg) => msg,
        Err(_) => return Some(encode(error("unrecognized message"))),
    };

    let out = match incoming.msg {
        Some(pb::device_message::Msg::Capabilities(caps)) => {
            if let Err(e) = store_peripherals(state, device.id, &caps.peripherals) {
                eprintln!("device ws: capabilities store failed: {e}");
                error("internal error")
            } else {
                touch_heartbeat(state, device.id, None);
                ack("capabilities")
            }
        }
        Some(pb::device_message::Msg::Heartbeat(beat)) => {
            touch_heartbeat(state, device.id, heartbeat_state(beat.state()));
            ack("heartbeat")
        }
        Some(pb::device_message::Msg::JobReport(report)) => match report.status() {
            pb::job_report::Status::JobUnspecified => error("unknown job status"),
            status => {
                match firmwares::apply_job_report(
                    state,
                    device.id,
                    report.job_id,
                    status,
                    &report.error,
                ) {
                    Ok(true) => {
                        // A report is a live frame — refreshes the 30 s timer.
                        touch_heartbeat(state, device.id, None);
                        ack("job_report")
                    }
                    Ok(false) => error("job not found or already finished"),
                    Err(e) => {
                        eprintln!("device ws: job report failed: {e}");
                        error("internal error")
                    }
                }
            }
        },
        _ => error("unrecognized message"),
    };

    Some(encode(out))
}

fn heartbeat_state(state: pb::heartbeat::State) -> Option<&'static str> {
    match state {
        pb::heartbeat::State::Online => Some("online"),
        pb::heartbeat::State::Busy => Some("busy"),
        pb::heartbeat::State::Error => Some("error"),
        _ => None,
    }
}

fn ack(for_kind: &str) -> ServerMessage {
    ServerMessage {
        msg: Some(pb::server_message::Msg::Ack(Ack {
            for_kind: for_kind.to_string(),
        })),
    }
}

fn error(text: &str) -> ServerMessage {
    ServerMessage {
        msg: Some(pb::server_message::Msg::Error(Error {
            text: text.to_string(),
        })),
    }
}

/// Encode a server envelope as one WSS binary frame.
pub fn encode(msg: ServerMessage) -> Message {
    let mut buf = Vec::new();
    msg.encode(&mut buf).expect("prost encode cannot fail");
    Message::Binary(Bytes::from(buf))
}

/// A fresh capabilities message replaces the whole peripheral list.
fn store_peripherals(
    state: &AppState,
    device_id: i64,
    peripherals: &[String],
) -> rusqlite::Result<()> {
    let db = state.db.lock().unwrap();
    let tx = db.unchecked_transaction()?;

    tx.execute(
        "DELETE FROM device_peripherals WHERE device_id = ?1",
        params![device_id],
    )?;
    for name in peripherals {
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        tx.execute(
            "INSERT OR IGNORE INTO device_peripherals (device_id, name) VALUES (?1, ?2)",
            params![device_id, name],
        )?;
    }
    tx.commit()
}

/// Any live message proves the device is there; an unknown state only refreshes updated_at.
fn touch_heartbeat(state: &AppState, device_id: i64, new_state: Option<&str>) {
    let db = state.db.lock().unwrap();
    let result = match new_state {
        Some(new_state) => db.execute(
            "INSERT INTO device_state (device_id, state, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(device_id) DO UPDATE
             SET state = excluded.state, updated_at = excluded.updated_at",
            params![device_id, new_state, unix_now()],
        ),
        None => db.execute(
            "INSERT INTO device_state (device_id, state, updated_at) VALUES (?1, 'online', ?2)
             ON CONFLICT(device_id) DO UPDATE SET updated_at = excluded.updated_at",
            params![device_id, unix_now()],
        ),
    };
    if let Err(e) = result {
        eprintln!("device ws: heartbeat failed: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::AuthUser;
    use crate::db;

    use axum::extract::Path;

    fn user(id: i64) -> AuthUser {
        AuthUser {
            id,
            email: "a@mail.ru".to_string(),
        }
    }

    fn device() -> AuthDevice {
        AuthDevice {
            id: 1,
            name: "dev".to_string(),
        }
    }

    fn setup() -> AppState {
        let state = AppState::new(db::init_memory().unwrap());
        {
            let conn = state.db.lock().unwrap();
            conn.execute(
                "INSERT INTO users (email, password_hash) VALUES ('a@mail.ru', 'x')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO devices (user_id, name, token, created_at) VALUES (1, 'dev', 'tok', 1)",
                [],
            )
            .unwrap();
        }
        state
    }

    fn frame(msg: DeviceMessage) -> Message {
        let mut buf = Vec::new();
        msg.encode(&mut buf).expect("prost encode cannot fail");
        Message::Binary(Bytes::from(buf))
    }

    fn decode_reply(reply: Message) -> ServerMessage {
        let Message::Binary(bytes) = reply else {
            panic!("expected a binary frame");
        };
        ServerMessage::decode(bytes.as_ref()).unwrap()
    }

    fn capabilities(peripherals: &[&str]) -> DeviceMessage {
        DeviceMessage {
            msg: Some(pb::device_message::Msg::Capabilities(pb::Capabilities {
                protocol_version: 1,
                firmware_version: "test".to_string(),
                peripherals: peripherals.iter().map(|s| s.to_string()).collect(),
            })),
        }
    }

    async fn stored_peripherals(state: &AppState) -> serde_json::Value {
        // DeviceResponse fields are private across modules — go through serde
        serde_json::to_value(
            &crate::devices::device_get_state(State(state.clone()), Path(1), user(1))
                .await
                .unwrap()
                .0,
        )
        .unwrap()["peripherals"]
            .clone()
    }

    #[tokio::test]
    async fn capabilities_stores_trimmed_and_deduped() {
        let state = setup();
        let out = decode_reply(
            handle_message(
                &state,
                &device(),
                frame(capabilities(&["uart0", "can0", " uart0 ", ""])),
            )
            .unwrap(),
        );
        match out.msg {
            Some(pb::server_message::Msg::Ack(ack)) => {
                assert_eq!(ack.for_kind, "capabilities")
            }
            other => panic!("expected an ack, got {other:?}"),
        }
        assert_eq!(
            stored_peripherals(&state).await,
            serde_json::json!(["can0", "uart0"])
        );
    }

    #[tokio::test]
    async fn new_capabilities_replace_the_list() {
        let state = setup();
        handle_message(&state, &device(), frame(capabilities(&["uart0", "can0"]))).unwrap();
        handle_message(&state, &device(), frame(capabilities(&["rs232_0"]))).unwrap();

        assert_eq!(
            stored_peripherals(&state).await,
            serde_json::json!(["rs232_0"])
        );
    }

    #[tokio::test]
    async fn heartbeat_carries_state() {
        let state = setup();
        {
            let conn = state.db.lock().unwrap();
            conn.execute(
                "INSERT INTO device_state (device_id, state, updated_at) VALUES (1, 'busy', ?1)",
                params![unix_now() - 20],
            )
            .unwrap();
        }

        let out = decode_reply(
            handle_message(
                &state,
                &device(),
                frame(DeviceMessage {
                    msg: Some(pb::device_message::Msg::Heartbeat(pb::Heartbeat {
                        state: pb::heartbeat::State::Error as i32,
                    })),
                }),
            )
            .unwrap(),
        );
        match out.msg {
            Some(pb::server_message::Msg::Ack(ack)) => assert_eq!(ack.for_kind, "heartbeat"),
            other => panic!("expected an ack, got {other:?}"),
        }

        let conn = state.db.lock().unwrap();
        let (state_str, updated_at): (String, i64) = conn
            .query_row(
                "SELECT state, updated_at FROM device_state WHERE device_id = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(state_str, "error");
        assert!(updated_at > unix_now() - 5);
    }

    #[test]
    fn heartbeat_without_state_only_refreshes() {
        let state = setup();
        {
            let conn = state.db.lock().unwrap();
            conn.execute(
                "INSERT INTO device_state (device_id, state, updated_at) VALUES (1, 'busy', ?1)",
                params![unix_now() - 20],
            )
            .unwrap();
        }

        handle_message(
            &state,
            &device(),
            frame(DeviceMessage {
                msg: Some(pb::device_message::Msg::Heartbeat(pb::Heartbeat {
                    state: pb::heartbeat::State::Unspecified as i32,
                })),
            }),
        )
        .unwrap();

        let conn = state.db.lock().unwrap();
        let (state_str, updated_at): (String, i64) = conn
            .query_row(
                "SELECT state, updated_at FROM device_state WHERE device_id = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(state_str, "busy");
        assert!(updated_at > unix_now() - 5);
    }

    #[test]
    fn ping_and_pong_frames_are_control_frames() {
        let state = setup();
        assert!(
            handle_message(
                &state,
                &device(),
                Message::Ping(Bytes::from_static(b"keepalive")),
            )
            .is_none()
        );
        assert!(handle_message(&state, &device(), Message::Pong(Bytes::new())).is_none());
    }

    #[test]
    fn undecodable_bytes_get_an_error_reply() {
        let state = setup();
        let out = decode_reply(
            handle_message(
                &state,
                &device(),
                Message::Binary(Bytes::from_static(&[1, 2, 3])),
            )
            .unwrap(),
        );
        match out.msg {
            Some(pb::server_message::Msg::Error(e)) => assert!(!e.text.is_empty()),
            other => panic!("expected an error, got {other:?}"),
        }
    }

    #[test]
    fn text_frame_gets_an_error_reply() {
        let state = setup();
        let out =
            decode_reply(handle_message(&state, &device(), Message::Text("hello".into())).unwrap());
        match out.msg {
            Some(pb::server_message::Msg::Error(e)) => {
                assert_eq!(e.text, "binary frames expected")
            }
            other => panic!("expected an error, got {other:?}"),
        }
    }

    // ------------------------------------------------------- job reports

    fn seed_firmware(conn: &rusqlite::Connection) {
        conn.execute(
            "INSERT INTO firmwares (user_id, name, size, data, created_at)
             VALUES (1, 'fw.bin', 1, X'01', 1)",
            [],
        )
        .unwrap();
    }

    fn seed_job(conn: &rusqlite::Connection, status: &str) {
        conn.execute(
            "INSERT INTO flash_jobs (device_id, firmware_id, status, created_at, updated_at)
             VALUES (1, 1, ?1, 1, 1)",
            params![status],
        )
        .unwrap();
    }

    fn job_report(job_id: u64, status: pb::job_report::Status, error: &str) -> Message {
        frame(DeviceMessage {
            msg: Some(pb::device_message::Msg::JobReport(pb::JobReport {
                job_id,
                status: status as i32,
                error: error.to_string(),
            })),
        })
    }

    fn job_status(conn: &rusqlite::Connection) -> (String, Option<String>) {
        conn.query_row(
            "SELECT status, error FROM flash_jobs WHERE id = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
    }

    fn expect_ack(out: ServerMessage, for_kind: &str) {
        match out.msg {
            Some(pb::server_message::Msg::Ack(ack)) => assert_eq!(ack.for_kind, for_kind),
            other => panic!("expected an ack, got {other:?}"),
        }
    }

    fn expect_error(out: ServerMessage) {
        match out.msg {
            Some(pb::server_message::Msg::Error(e)) => assert!(!e.text.is_empty()),
            other => panic!("expected an error, got {other:?}"),
        }
    }

    #[test]
    fn flashing_report_claims_a_pending_job_and_pings() {
        let state = setup();
        {
            let conn = state.db.lock().unwrap();
            seed_firmware(&conn);
            seed_job(&conn, "pending");
        }

        let out = decode_reply(
            handle_message(
                &state,
                &device(),
                job_report(1, pb::job_report::Status::JobFlashing, ""),
            )
            .unwrap(),
        );
        expect_ack(out, "job_report");

        let conn = state.db.lock().unwrap();
        assert_eq!(job_status(&conn).0, "flashing");
        // the report is a live frame: the 30 s timer got refreshed
        let updated_at: i64 = conn
            .query_row(
                "SELECT updated_at FROM device_state WHERE device_id = 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(updated_at > unix_now() - 5);
    }

    #[test]
    fn done_report_finishes_without_the_flashing_step() {
        let state = setup();
        {
            let conn = state.db.lock().unwrap();
            seed_firmware(&conn);
            seed_job(&conn, "pending");
        }

        let out = decode_reply(
            handle_message(
                &state,
                &device(),
                job_report(1, pb::job_report::Status::JobDone, ""),
            )
            .unwrap(),
        );
        expect_ack(out, "job_report");
        assert_eq!(job_status(&state.db.lock().unwrap()), ("done".into(), None));
    }

    #[test]
    fn failed_report_stores_the_error() {
        let state = setup();
        {
            let conn = state.db.lock().unwrap();
            seed_firmware(&conn);
            seed_job(&conn, "flashing");
        }

        let out = decode_reply(
            handle_message(
                &state,
                &device(),
                job_report(1, pb::job_report::Status::JobFailed, "flash write timeout"),
            )
            .unwrap(),
        );
        expect_ack(out, "job_report");
        assert_eq!(
            job_status(&state.db.lock().unwrap()),
            ("failed".into(), Some("flash write timeout".into()))
        );
    }

    #[test]
    fn report_for_unknown_or_foreign_job_is_rejected() {
        let state = setup();
        {
            let conn = state.db.lock().unwrap();
            seed_firmware(&conn);
            seed_job(&conn, "flashing");
        }

        let out = decode_reply(
            handle_message(
                &state,
                &device(),
                job_report(999, pb::job_report::Status::JobDone, ""),
            )
            .unwrap(),
        );
        expect_error(out);
        assert_eq!(job_status(&state.db.lock().unwrap()).0, "flashing");
    }

    #[test]
    fn report_after_finish_is_rejected() {
        let state = setup();
        {
            let conn = state.db.lock().unwrap();
            seed_firmware(&conn);
            seed_job(&conn, "done");
        }

        let out = decode_reply(
            handle_message(
                &state,
                &device(),
                job_report(1, pb::job_report::Status::JobDone, ""),
            )
            .unwrap(),
        );
        expect_error(out);
        assert_eq!(job_status(&state.db.lock().unwrap()).0, "done");
    }

    #[test]
    fn unspecified_report_status_is_rejected() {
        let state = setup();
        {
            let conn = state.db.lock().unwrap();
            seed_firmware(&conn);
            seed_job(&conn, "pending");
        }

        let out = decode_reply(
            handle_message(
                &state,
                &device(),
                job_report(1, pb::job_report::Status::JobUnspecified, ""),
            )
            .unwrap(),
        );
        expect_error(out);
        assert_eq!(job_status(&state.db.lock().unwrap()).0, "pending");
    }

    // --------------------------------------------------- the push backlog

    #[test]
    fn backlog_pushes_pending_jobs_oldest_first() {
        let state = setup();
        {
            let conn = state.db.lock().unwrap();
            seed_firmware(&conn);
            seed_job(&conn, "pending"); // id 1
            seed_job(&conn, "flashing"); // id 2: claimed, not the backlog's business
            seed_job(&conn, "pending"); // id 3
        }

        let (tx, mut rx) = mpsc::channel(WS_PUSH_QUEUE);
        enqueue_pending_jobs(&state, 1, &tx);

        use sha2::Digest as _;
        let digest = sha2::Sha256::digest([1u8]);
        for expected in [1u64, 3] {
            let Message::Binary(bytes) = rx.try_recv().unwrap() else {
                panic!("expected a binary frame");
            };
            match ServerMessage::decode(bytes.as_ref()).unwrap().msg {
                Some(pb::server_message::Msg::Job(job)) => {
                    assert_eq!(job.job_id, expected);
                    let firmware = job.firmware.unwrap();
                    assert_eq!(firmware.firmware_id, 1);
                    assert_eq!(firmware.size, 1);
                    assert_eq!(&firmware.sha256[..], &digest[..]);
                }
                other => panic!("expected a job push, got {other:?}"),
            }
        }
        assert!(rx.try_recv().is_err()); // nothing else in the queue
    }
}
