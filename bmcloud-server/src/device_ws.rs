use crate::auth::{AuthDevice, unix_now};
use crate::firmwares;
use crate::pb::{self, Ack, DeviceMessage, Error, ServerMessage};
use crate::state::{AppState, Outbound};
use crate::streams;

use axum::{
    body::Bytes,
    extract::State,
    extract::ws::{Message, WebSocket, WebSocketUpgrade},
    response::Response,
};

use prost::Message as _;

use rusqlite::params;

use sha2::{Digest, Sha256};

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering as AtomicOrdering};

use tokio::sync::mpsc;
use tokio::time::{Instant, sleep};

/// Bounded push queue; full = the push is dropped, the job waits for reconnect.
const WS_PUSH_QUEUE: usize = 32;

/// Firmware chunk size and the unacked-chunk window of a transfer.
/// CHUNK mirrors nanopb.options (TransferChunk.data max_size) — the stand's
/// static receive buffer is sized by it.
const CHUNK: usize = 8 * 1024;
const WINDOW_CHUNKS: u64 = 16;

static TRANSFER_SEQ: AtomicU32 = AtomicU32::new(1);

pub async fn device_ws_connect(
    State(state): State<AppState>,
    ws: WebSocketUpgrade,
    device: AuthDevice,
) -> Response {
    ws.on_upgrade(move |socket| device_socket(state, device, socket))
}

async fn device_socket(state: AppState, device: AuthDevice, mut socket: WebSocket) {
    let (tx, mut rx) = mpsc::channel::<Outbound>(WS_PUSH_QUEUE);
    // The live socket is the liveness truth; the idle rule below kills dead ones.
    let handle = state.ws_connect(device.id, unix_now(), tx.clone());
    let mut transfers = Transfers::default();
    enqueue_backlog(&state, device.id, &tx);
    // Dropped here: rx closes once a newer socket replaces this one, ending this loop.
    drop(tx);

    // Reset by incoming frames only: pushes into a dead peer buffer silently.
    let idle = sleep(state.ws_idle_timeout);
    tokio::pin!(idle);

    loop {
        tokio::select! {
            _ = &mut idle => break, // silence — the stand is gone
            // Server-initiated pushes: jobs, stream commands.
            out = rx.recv() => {
                let Some(out) = out else { break };
                match out {
                    Outbound::Frame(frame) => {
                        if socket.send(frame).await.is_err() {
                            break;
                        }
                    }
                    // The transfer follows its Job frame; a dropped socket restarts it from byte 0.
                    Outbound::Job { frame, firmware } => {
                        if socket.send(frame).await.is_err() {
                            break;
                        }
                        transfers.push(firmware);
                    }
                }
                if !transfers.pump(&mut socket).await {
                    break;
                }
            }
            // Device frames — one binary frame in, one out.
            incoming = socket.recv() => {
                let Some(Ok(msg)) = incoming else { break };
                idle.as_mut().reset(Instant::now() + state.ws_idle_timeout);
                // Pings are answered by tungstenite itself; pongs are not ours to handle.
                if matches!(msg, Message::Ping(_) | Message::Pong(_)) {
                    continue;
                }
                // Tech debt (stage 1): blocking DB lock in async context — stream frames ride
                // it now too; fine at terminal scale, must move off before real volumes.
                match handle_message(&state, &device, msg, &mut transfers) {
                    Handled::Close => break,
                    Handled::Silent => {}
                    Handled::Reply(reply) => {
                        if socket.send(reply).await.is_err() {
                            break;
                        }
                    }
                }
                if !transfers.pump(&mut socket).await {
                    break;
                }
            }
        }
    }
    state.ws_disconnect(device.id, handle);
}

/// The reconnect backlog: pending jobs first (at-least-once, the stand
/// dedupes by job_id), then re-opens for every stream still open.
fn enqueue_backlog(state: &AppState, device_id: i64, tx: &mpsc::Sender<Outbound>) {
    let mut backlog = match firmwares::pending_job_pushes(state, device_id) {
        Ok(pushes) => pushes,
        Err(e) => {
            eprintln!("device ws: pending jobs lookup failed: {e}");
            Vec::new()
        }
    };
    match streams::open_stream_pushes(state, device_id) {
        Ok(frames) => backlog.extend(frames.into_iter().map(Outbound::Frame)),
        Err(e) => eprintln!("device ws: open streams lookup failed: {e}"),
    }
    for out in backlog {
        if tx.try_send(out).is_err() {
            break; // queue full — the rest waits for the next reconnect
        }
    }
}

#[derive(Debug)]
enum Handled {
    Reply(Message),
    Silent,
    Close,
}

fn handle_message(
    state: &AppState,
    device: &AuthDevice,
    msg: Message,
    transfers: &mut Transfers,
) -> Handled {
    let bytes = match msg {
        Message::Binary(bytes) => bytes,
        Message::Close(_) | Message::Ping(_) | Message::Pong(_) => return Handled::Close,
        _ => return Handled::Reply(encode(error("binary frames expected"))),
    };

    let incoming = match DeviceMessage::decode(bytes.as_ref()) {
        Ok(msg) => msg,
        Err(_) => return Handled::Reply(encode(error("unrecognized message"))),
    };

    match incoming.msg {
        Some(pb::device_message::Msg::Capabilities(caps)) => {
            if let Err(e) = store_peripherals(state, device.id, &caps.peripherals) {
                eprintln!("device ws: capabilities store failed: {e}");
                Handled::Reply(encode(error("internal error")))
            } else {
                Handled::Reply(encode(ack("capabilities")))
            }
        }
        Some(pb::device_message::Msg::JobReport(report)) => match report.status() {
            pb::job_report::Status::JobUnspecified => {
                Handled::Reply(encode(error("unknown job status")))
            }
            status => {
                let out = match firmwares::apply_job_report(
                    state,
                    device.id,
                    report.job_id,
                    status,
                    &report.error,
                ) {
                    Ok(true) => ack("job_report"),
                    Ok(false) => error("job not found or already finished"),
                    Err(e) => {
                        eprintln!("device ws: job report failed: {e}");
                        error("internal error")
                    }
                };
                Handled::Reply(encode(out))
            }
        },
        // Acks only open the window; a new Begin always resets the receiver.
        Some(pb::device_message::Msg::TransferAck(ack)) => {
            transfers.on_ack(&ack);
            Handled::Silent
        }
        // Byte flows only for now; CAN frames and events arrive at later stages.
        Some(pb::device_message::Msg::StreamData(data)) => match &data.payload {
            Some(pb::stream_data::Payload::Data(bytes)) => {
                match streams::apply_stream_data(state, device.id, data.stream_id, bytes) {
                    Ok(true) => Handled::Silent,
                    Ok(false) => Handled::Reply(encode(error("stream not found"))),
                    Err(e) => {
                        eprintln!("device ws: stream data append failed: {e}");
                        Handled::Reply(encode(error("internal error")))
                    }
                }
            }
            _ => Handled::Reply(encode(error("unsupported stream payload"))),
        },
        _ => Handled::Reply(encode(error("unrecognized message"))),
    }
}

/// Firmware transfers of one socket, one active at a time (front of the queue).
#[derive(Default)]
struct Transfers(VecDeque<Transfer>);

struct Transfer {
    id: u32,
    data: Arc<Vec<u8>>,
    sent: u64,
    acked: u64,
    began: bool,
}

impl Transfers {
    fn push(&mut self, data: Arc<Vec<u8>>) {
        self.0.push_back(Transfer {
            id: TRANSFER_SEQ.fetch_add(1, AtomicOrdering::Relaxed),
            data,
            sent: 0,
            acked: 0,
            began: false,
        });
    }

    fn on_ack(&mut self, ack: &pb::TransferAck) {
        if let Some(t) = self.0.front_mut()
            && t.id == ack.transfer_id
        {
            t.acked = t.acked.max(ack.received_bytes).min(t.data.len() as u64);
        }
    }

    /// Send everything the window allows; false = the socket is gone.
    async fn pump(&mut self, socket: &mut WebSocket) -> bool {
        loop {
            let Some(t) = self.0.front_mut() else {
                return true;
            };
            if !t.began {
                t.began = true;
                let begin = ServerMessage {
                    msg: Some(pb::server_message::Msg::TransferBegin(pb::TransferBegin {
                        transfer_id: t.id,
                        total_size: t.data.len() as u64,
                        sha256: Sha256::digest(&t.data[..]).to_vec(),
                    })),
                };
                if socket.send(encode(begin)).await.is_err() {
                    return false;
                }
            }
            let total = t.data.len() as u64;
            while t.sent < total && t.sent < t.acked + WINDOW_CHUNKS * CHUNK as u64 {
                let start = t.sent as usize;
                let end = (start + CHUNK).min(t.data.len());
                let chunk = ServerMessage {
                    msg: Some(pb::server_message::Msg::TransferChunk(pb::TransferChunk {
                        transfer_id: t.id,
                        offset: start as u64,
                        data: t.data[start..end].to_vec(),
                    })),
                };
                t.sent = end as u64;
                if socket.send(encode(chunk)).await.is_err() {
                    return false;
                }
            }
            if t.sent == total {
                let end = ServerMessage {
                    msg: Some(pb::server_message::Msg::TransferEnd(pb::TransferEnd {
                        transfer_id: t.id,
                    })),
                };
                if socket.send(encode(end)).await.is_err() {
                    return false;
                }
                self.0.pop_front(); // fully sent; acks of the tail need no state
                continue;
            }
            return true; // window full — wait for acks
        }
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

    fn decode_reply(handled: Handled) -> ServerMessage {
        let Handled::Reply(Message::Binary(bytes)) = handled else {
            panic!("expected a reply, got {handled:?}");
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
        let out = decode_reply(handle_message(
            &state,
            &device(),
            frame(capabilities(&["uart0", "can0", " uart0 ", ""])),
            &mut Transfers::default(),
        ));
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
        decode_reply(handle_message(
            &state,
            &device(),
            frame(capabilities(&["uart0", "can0"])),
            &mut Transfers::default(),
        ));
        decode_reply(handle_message(
            &state,
            &device(),
            frame(capabilities(&["rs232_0"])),
            &mut Transfers::default(),
        ));

        assert_eq!(
            stored_peripherals(&state).await,
            serde_json::json!(["rs232_0"])
        );
    }

    #[test]
    fn ping_and_pong_frames_are_control_frames() {
        let state = setup();
        assert!(matches!(
            handle_message(
                &state,
                &device(),
                Message::Ping(Bytes::from_static(b"keepalive")),
                &mut Transfers::default(),
            ),
            Handled::Close
        ));
        assert!(matches!(
            handle_message(
                &state,
                &device(),
                Message::Pong(Bytes::new()),
                &mut Transfers::default()
            ),
            Handled::Close
        ));
    }

    #[test]
    fn undecodable_bytes_get_an_error_reply() {
        let state = setup();
        let out = decode_reply(handle_message(
            &state,
            &device(),
            Message::Binary(Bytes::from_static(&[1, 2, 3])),
            &mut Transfers::default(),
        ));
        match out.msg {
            Some(pb::server_message::Msg::Error(e)) => assert!(!e.text.is_empty()),
            other => panic!("expected an error, got {other:?}"),
        }
    }

    #[test]
    fn text_frame_gets_an_error_reply() {
        let state = setup();
        let out = decode_reply(handle_message(
            &state,
            &device(),
            Message::Text("hello".into()),
            &mut Transfers::default(),
        ));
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
    fn flashing_report_claims_a_pending_job() {
        let state = setup();
        {
            let conn = state.db.lock().unwrap();
            seed_firmware(&conn);
            seed_job(&conn, "pending");
        }

        let out = decode_reply(handle_message(
            &state,
            &device(),
            job_report(1, pb::job_report::Status::JobFlashing, ""),
            &mut Transfers::default(),
        ));
        expect_ack(out, "job_report");
        assert_eq!(job_status(&state.db.lock().unwrap()).0, "flashing");
    }

    #[test]
    fn done_report_finishes_without_the_flashing_step() {
        let state = setup();
        {
            let conn = state.db.lock().unwrap();
            seed_firmware(&conn);
            seed_job(&conn, "pending");
        }

        let out = decode_reply(handle_message(
            &state,
            &device(),
            job_report(1, pb::job_report::Status::JobDone, ""),
            &mut Transfers::default(),
        ));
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

        let out = decode_reply(handle_message(
            &state,
            &device(),
            job_report(1, pb::job_report::Status::JobFailed, "flash write timeout"),
            &mut Transfers::default(),
        ));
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

        let out = decode_reply(handle_message(
            &state,
            &device(),
            job_report(999, pb::job_report::Status::JobDone, ""),
            &mut Transfers::default(),
        ));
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

        let out = decode_reply(handle_message(
            &state,
            &device(),
            job_report(1, pb::job_report::Status::JobDone, ""),
            &mut Transfers::default(),
        ));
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

        let out = decode_reply(handle_message(
            &state,
            &device(),
            job_report(1, pb::job_report::Status::JobUnspecified, ""),
            &mut Transfers::default(),
        ));
        expect_error(out);
        assert_eq!(job_status(&state.db.lock().unwrap()).0, "pending");
    }

    // --------------------------------------------------- the push backlog

    #[test]
    fn backlog_pushes_pending_jobs_then_open_streams() {
        let state = setup();
        {
            let conn = state.db.lock().unwrap();
            seed_firmware(&conn);
            seed_job(&conn, "pending"); // id 1
            seed_job(&conn, "flashing"); // id 2: claimed, not the backlog's business
            seed_job(&conn, "pending"); // id 3
            conn.execute(
                "INSERT INTO streams (device_id, peripheral, baud, created_at)
                 VALUES (1, 'uart0', 115200, 1)",
                [],
            )
            .unwrap();
        }

        let (tx, mut rx) = mpsc::channel(WS_PUSH_QUEUE);
        enqueue_backlog(&state, 1, &tx);

        use sha2::Digest as _;
        let digest = sha2::Sha256::digest([1u8]);
        for expected in [1u64, 3] {
            let Outbound::Job { frame, .. } = rx.try_recv().unwrap() else {
                panic!("expected a job push");
            };
            let Message::Binary(bytes) = frame else {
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

        let Outbound::Frame(Message::Binary(bytes)) = rx.try_recv().unwrap() else {
            panic!("expected a stream open push");
        };
        match ServerMessage::decode(bytes.as_ref()).unwrap().msg {
            Some(pb::server_message::Msg::StreamOpen(open)) => {
                assert_eq!(open.stream_id, 1);
                assert_eq!(open.peripheral, "uart0");
                assert!(matches!(
                    open.config,
                    Some(pb::stream_open::Config::Uart(pb::UartConfig {
                        baud: 115200
                    }))
                ));
            }
            other => panic!("expected a stream open, got {other:?}"),
        }
        assert!(rx.try_recv().is_err()); // nothing else in the queue
    }
}
