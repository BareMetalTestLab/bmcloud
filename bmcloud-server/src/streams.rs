use crate::auth::{AuthUser, unix_now};
use crate::device_ws::encode;
use crate::errors::AppError;
use crate::pb::{self, ServerMessage};
use crate::state::AppState;

use axum::{
    Json,
    body::Bytes,
    extract::ws::{Message, WebSocket, WebSocketUpgrade},
    extract::{Path, Query, State},
    http::StatusCode,
    response::Response,
};

use rusqlite::params;

use serde::{Deserialize, Serialize};

use std::time::Duration;

use tokio::time::{Instant, sleep};

/// How many most recent history chunks to keep in the database (a buffer, not an archive).
const STREAM_HISTORY_CHUNKS: i64 = 256;

/// How often the consumer socket is pinged so intermediaries keep it alive.
const CONSUMER_PING: Duration = Duration::from_secs(20);

#[derive(Debug, Deserialize)]
pub struct OpenStreamRequest {
    pub periph: String,
    /// Port speed for serial peripherities; rides the StreamOpen config.
    pub baud: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct OpenStreamResponse {
    pub stream_id: i64,
    pub periph: String,
}

#[derive(Debug, Deserialize)]
pub struct StreamCursorQuery {
    pub cursor: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct StreamChunkResponse {
    pub seq: i64,
    /// Hex: JSON cannot carry raw bytes.
    pub data: String,
}

#[derive(Debug, Serialize)]
pub struct StreamReadResponse {
    pub cursor: i64,
    pub chunks: Vec<StreamChunkResponse>,
}

pub async fn stream_open(
    State(state): State<AppState>,
    Path(device_id): Path<i64>,
    user: AuthUser,
    Json(payload): Json<OpenStreamRequest>,
) -> Result<(StatusCode, Json<OpenStreamResponse>), AppError> {
    let peripheral = payload.periph.trim().to_string();
    if peripheral.is_empty() {
        return Err(AppError::InvalidPeripheralName);
    }
    if payload.baud.is_some_and(|baud| baud <= 0) {
        return Err(AppError::InvalidBaud);
    }

    let db = state.db.lock().unwrap();

    // does the device belong to this user? otherwise 404 (same as flash)
    let owner: i64 = db
        .query_row(
            "SELECT user_id FROM devices WHERE id = ?1",
            params![device_id],
            |row| row.get(0),
        )
        .map_err(|_| AppError::NotFound)?;
    if owner != user.id {
        return Err(AppError::NotFound);
    }

    // one open session per device peripheral — that is the lease
    let holder = match db.query_row(
        "SELECT id FROM streams
             WHERE device_id = ?1 AND peripheral = ?2 AND closed_at IS NULL",
        params![device_id, peripheral],
        |row| row.get::<_, i64>(0),
    ) {
        Ok(id) => Some(id),
        Err(rusqlite::Error::QueryReturnedNoRows) => None,
        Err(e) => return Err(e.into()),
    };
    if let Some(stream_id) = holder {
        let live = state.stream_has_subscribers(stream_id);
        return Err(AppError::StreamBusy { stream_id, live });
    }

    db.execute(
        "INSERT INTO streams (device_id, peripheral, baud, created_at) VALUES (?1, ?2, ?3, ?4)",
        params![device_id, peripheral, payload.baud, unix_now()],
    )?;
    let stream_id = db.last_insert_rowid();

    // Configure the peripheral over the device channel; offline — the backlog
    // re-opens the stream on reconnect.
    let frame = encode(stream_open_message(stream_id, &peripheral, payload.baud));
    let _pushed = state.ws_send(device_id, frame);

    Ok((
        StatusCode::CREATED,
        Json(OpenStreamResponse {
            stream_id,
            periph: peripheral,
        }),
    ))
}

pub async fn stream_close(
    State(state): State<AppState>,
    Path(stream_id): Path<i64>,
    user: AuthUser,
) -> Result<StatusCode, AppError> {
    close_stream(&state, stream_id, user.id)?;
    Ok(StatusCode::NO_CONTENT)
}

/// Close the row, tell the stand while it is online, wake the subscribers;
/// `Err(NotFound)` = unknown, foreign or already closed.
fn close_stream(state: &AppState, stream_id: i64, user_id: i64) -> Result<(), AppError> {
    let db = state.db.lock().unwrap();
    let device_id = select_open_stream_device(&db, stream_id, user_id)?;
    db.execute(
        "UPDATE streams SET closed_at = ?2 WHERE id = ?1",
        params![stream_id, unix_now()],
    )?;
    let _pushed = state.ws_send(device_id, encode(stream_close_message(stream_id)));
    state.stream_notify(stream_id); // the next read tells the subscribers it is over
    Ok(())
}

/// Consumer write: the body rides the device channel as a StreamData frame.
/// A live socket is required — buffering writes for a missing stand would
/// delay them unboundedly, so they fail fast instead.
pub async fn stream_write(
    State(state): State<AppState>,
    Path(stream_id): Path<i64>,
    user: AuthUser,
    body: Bytes,
) -> Result<StatusCode, AppError> {
    let db = state.db.lock().unwrap();
    let device_id = select_open_stream_device(&db, stream_id, user.id)?;
    if body.is_empty() {
        return Ok(StatusCode::NO_CONTENT);
    }
    drop(db);

    let frame = encode(stream_data_message(stream_id, &body));
    if !state.ws_send(device_id, frame) {
        return Err(AppError::DeviceOffline);
    }

    Ok(StatusCode::NO_CONTENT)
}

/// The device_id of an open stream owned by the user; 404 otherwise.
fn select_open_stream_device(
    db: &rusqlite::Connection,
    stream_id: i64,
    user_id: i64,
) -> Result<i64, AppError> {
    match db.query_row(
        "SELECT s.device_id FROM streams s JOIN devices d ON d.id = s.device_id
         WHERE s.id = ?1 AND s.closed_at IS NULL AND d.user_id = ?2",
        params![stream_id, user_id],
        |row| row.get(0),
    ) {
        Ok(device_id) => Ok(device_id),
        Err(rusqlite::Error::QueryReturnedNoRows) => Err(AppError::NotFound),
        Err(e) => Err(e.into()),
    }
}

/// Consumer read: chunks with seq > cursor; the response carries the new cursor.
/// cursor is the last consumed seq; a new consumer starts without it
/// (reads from the very first chunk, seq numbering starts at zero).
pub async fn stream_read(
    State(state): State<AppState>,
    Path(stream_id): Path<i64>,
    user: AuthUser,
    Query(query): Query<StreamCursorQuery>,
) -> Result<Json<StreamReadResponse>, AppError> {
    let cursor = query.cursor.unwrap_or(-1);

    let db = state.db.lock().unwrap();

    select_open_stream_device(&db, stream_id, user.id)?;

    let mut stmt = db.prepare(
        "SELECT seq, data FROM stream_chunks WHERE stream_id = ?1 AND seq > ?2 ORDER BY seq",
    )?;
    let chunks = stmt
        .query_map(params![stream_id, cursor], |row| {
            Ok(StreamChunkResponse {
                seq: row.get(0)?,
                data: hex(&row.get::<_, Vec<u8>>(1)?),
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;

    let cursor = chunks.last().map_or(cursor, |chunk| chunk.seq);

    Ok(Json(StreamReadResponse { cursor, chunks }))
}

// ------------------------------------------------------------ consumer WS face

/// The consumer face of a stream: chunks go out as JSON text frames the moment
/// they land, writes come back as `{"data": hex}`. The subscription is the
/// lease — the last subscriber detaching closes the stream.
pub async fn stream_ws_connect(
    State(state): State<AppState>,
    ws: WebSocketUpgrade,
    Path(stream_id): Path<i64>,
    user: AuthUser,
) -> Result<Response, AppError> {
    {
        let db = state.db.lock().unwrap();
        select_open_stream_device(&db, stream_id, user.id)?;
    }
    Ok(ws.on_upgrade(move |socket| stream_socket(state, stream_id, user.id, socket)))
}

async fn stream_socket(state: AppState, stream_id: i64, user_id: i64, mut socket: WebSocket) {
    let notify = state.stream_subscribe(stream_id);
    let mut cursor: i64 = -1; // the kept buffer goes out first, then only new chunks
    let ping = sleep(CONSUMER_PING);
    tokio::pin!(ping);

    // replay the buffer before waiting — a subscriber never misses what landed earlier
    if push_new_chunks(&state, stream_id, &mut cursor, &mut socket).await == SocketFlow::Gone {
        state.stream_unsubscribe(stream_id, &notify);
        return;
    }

    loop {
        tokio::select! {
            _ = &mut ping => {
                ping.as_mut().reset(Instant::now() + CONSUMER_PING);
                if socket.send(Message::Ping(Bytes::new())).await.is_err() {
                    break;
                }
            }
            _ = notify.notified() => {
                match push_new_chunks(&state, stream_id, &mut cursor, &mut socket).await {
                    SocketFlow::Open => {}
                    SocketFlow::Closed => {
                        let _ = socket.send(error_frame("stream closed")).await;
                        break;
                    }
                    SocketFlow::Gone => break,
                }
            }
            incoming = socket.recv() => {
                let Some(Ok(msg)) = incoming else { break };
                match msg {
                    Message::Text(text) => match consumer_write(&state, stream_id, user_id, &text) {
                        ConsumerWrite::Sent => {}
                        ConsumerWrite::Offline => {
                            let _ = socket.send(error_frame("device offline or not keeping up")).await;
                        }
                        ConsumerWrite::Closed => {
                            let _ = socket.send(error_frame("stream closed")).await;
                            break;
                        }
                        ConsumerWrite::Bad => {
                            let _ = socket.send(error_frame("unrecognized message")).await;
                        }
                    },
                    // the browser stack answers pings by itself
                    Message::Ping(_) | Message::Pong(_) => {}
                    Message::Close(_) => break,
                    Message::Binary(_) => {
                        let _ = socket.send(error_frame("text frames expected")).await;
                    }
                }
            }
        }
    }

    // The lease ends with the last subscriber; REST-closed meanwhile — a no-op.
    if state.stream_unsubscribe(stream_id, &notify) {
        let _ = close_stream(&state, stream_id, user_id);
    }
}

#[derive(PartialEq)]
enum SocketFlow {
    Open,
    Closed,
    Gone,
}

/// Chunks past the cursor as one JSON frame — the same shape the REST read returns.
async fn push_new_chunks(
    state: &AppState,
    stream_id: i64,
    cursor: &mut i64,
    socket: &mut WebSocket,
) -> SocketFlow {
    let chunks = match read_new_chunks(state, stream_id, *cursor) {
        Ok(Some(chunks)) => chunks,
        Ok(None) => return SocketFlow::Closed,
        Err(e) => {
            eprintln!("stream ws: chunk read failed: {e}");
            return SocketFlow::Open; // transient — the next notify retries
        }
    };
    *cursor = chunks.last().map_or(*cursor, |chunk| chunk.seq);
    if chunks.is_empty() {
        return SocketFlow::Open; // nothing new — no empty frames on the wire
    }
    let frame = serde_json::to_string(&StreamReadResponse {
        cursor: *cursor,
        chunks,
    })
    .expect("json of plain data cannot fail");
    if socket.send(Message::Text(frame.into())).await.is_err() {
        return SocketFlow::Gone;
    }
    SocketFlow::Open
}

/// `Ok(None)` = the stream row is closed or gone; ownership was checked at upgrade.
fn read_new_chunks(
    state: &AppState,
    stream_id: i64,
    cursor: i64,
) -> rusqlite::Result<Option<Vec<StreamChunkResponse>>> {
    let db = state.db.lock().unwrap();
    let open: i64 = db.query_row(
        "SELECT COUNT(*) FROM streams WHERE id = ?1 AND closed_at IS NULL",
        params![stream_id],
        |row| row.get(0),
    )?;
    if open == 0 {
        return Ok(None);
    }
    let mut stmt = db.prepare(
        "SELECT seq, data FROM stream_chunks WHERE stream_id = ?1 AND seq > ?2 ORDER BY seq",
    )?;
    let chunks = stmt
        .query_map(params![stream_id, cursor], |row| {
            Ok(StreamChunkResponse {
                seq: row.get(0)?,
                data: hex(&row.get::<_, Vec<u8>>(1)?),
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Some(chunks))
}

enum ConsumerWrite {
    Sent,
    Offline,
    Closed,
    Bad,
}

fn consumer_write(state: &AppState, stream_id: i64, user_id: i64, text: &str) -> ConsumerWrite {
    #[derive(Deserialize)]
    struct WriteFrame {
        data: String,
    }
    let Ok(frame) = serde_json::from_str::<WriteFrame>(text) else {
        return ConsumerWrite::Bad;
    };
    let Ok(data) = hex_decode(&frame.data) else {
        return ConsumerWrite::Bad;
    };
    if data.is_empty() {
        return ConsumerWrite::Sent;
    }
    let device_id = {
        let db = state.db.lock().unwrap();
        match select_open_stream_device(&db, stream_id, user_id) {
            Ok(device_id) => device_id,
            Err(_) => return ConsumerWrite::Closed,
        }
    };
    if !state.ws_send(device_id, encode(stream_data_message(stream_id, &data))) {
        return ConsumerWrite::Offline;
    }
    ConsumerWrite::Sent
}

fn error_frame(text: &str) -> Message {
    Message::Text(serde_json::json!({ "error": text }).to_string().into())
}

/// Stand payload for an open stream: appended to the chunk history with a seq.
/// `Ok(false)` = unknown, closed or a foreign device's stream.
pub fn apply_stream_data(
    state: &AppState,
    device_id: i64,
    stream_id: u32,
    data: &[u8],
) -> rusqlite::Result<bool> {
    if data.is_empty() {
        return Ok(true);
    }
    let db = state.db.lock().unwrap();
    let tx = db.unchecked_transaction()?;

    let seq: i64 = match tx.query_row(
        "SELECT next_seq FROM streams WHERE id = ?1 AND device_id = ?2 AND closed_at IS NULL",
        params![stream_id as i64, device_id],
        |row| row.get(0),
    ) {
        Ok(seq) => seq,
        Err(rusqlite::Error::QueryReturnedNoRows) => return Ok(false),
        Err(e) => return Err(e),
    };
    tx.execute(
        "INSERT INTO stream_chunks (stream_id, seq, data, created_at) VALUES (?1, ?2, ?3, ?4)",
        params![stream_id as i64, seq, data, unix_now()],
    )?;
    tx.execute(
        "UPDATE streams SET next_seq = ?2 WHERE id = ?1",
        params![stream_id as i64, seq + 1],
    )?;
    // trim the history right away so reads don't bloat the database
    tx.execute(
        "DELETE FROM stream_chunks WHERE stream_id = ?1 AND seq <= ?2 - ?3",
        params![stream_id as i64, seq, STREAM_HISTORY_CHUNKS - 1],
    )?;
    tx.commit()?;
    state.stream_notify(stream_id as i64); // push to the live consumer sockets
    Ok(true)
}

/// `StreamOpen` pushes for the device's open streams — the reconnect backlog;
/// the stand treats a repeated open as a reconfigure.
pub fn open_stream_pushes(state: &AppState, device_id: i64) -> rusqlite::Result<Vec<Message>> {
    let db = state.db.lock().unwrap();
    let mut stmt = db.prepare(
        "SELECT id, peripheral, baud FROM streams
         WHERE device_id = ?1 AND closed_at IS NULL
         ORDER BY id",
    )?;
    stmt.query_map(params![device_id], |row| {
        let stream_id: i64 = row.get(0)?;
        let peripheral: String = row.get(1)?;
        let baud: Option<i64> = row.get(2)?;
        Ok(encode(stream_open_message(stream_id, &peripheral, baud)))
    })?
    .collect()
}

fn stream_open_message(stream_id: i64, peripheral: &str, baud: Option<i64>) -> ServerMessage {
    ServerMessage {
        msg: Some(pb::server_message::Msg::StreamOpen(pb::StreamOpen {
            stream_id: stream_id as u32,
            peripheral: peripheral.to_string(),
            config: baud
                .map(|baud| pb::stream_open::Config::Uart(pb::UartConfig { baud: baud as u32 })),
        })),
    }
}

fn stream_close_message(stream_id: i64) -> ServerMessage {
    ServerMessage {
        msg: Some(pb::server_message::Msg::StreamClose(pb::StreamClose {
            stream_id: stream_id as u32,
        })),
    }
}

fn stream_data_message(stream_id: i64, data: &[u8]) -> ServerMessage {
    ServerMessage {
        msg: Some(pb::server_message::Msg::StreamData(pb::StreamData {
            stream_id: stream_id as u32,
            timestamp_us: 0, // the pin stamp is the stand's; writes carry none
            payload: Some(pb::stream_data::Payload::Data(data.to_vec())),
        })),
    }
}

fn hex(data: &[u8]) -> String {
    use std::fmt::Write as _;

    let mut out = String::with_capacity(data.len() * 2);
    for byte in data {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Consumer WS writes arrive hex-encoded, matching the read frames.
fn hex_decode(hex: &str) -> Result<Vec<u8>, String> {
    let bytes = hex.as_bytes();
    if !bytes.len().is_multiple_of(2) {
        return Err("odd-length hex".into());
    }
    fn nibble(c: u8) -> Result<u8, String> {
        match c {
            b'0'..=b'9' => Ok(c - b'0'),
            b'a'..=b'f' => Ok(c - b'a' + 10),
            b'A'..=b'F' => Ok(c - b'A' + 10),
            _ => Err(format!("invalid hex digit '{}'", c as char)),
        }
    }
    bytes
        .chunks(2)
        .map(|pair| Ok(nibble(pair[0])? << 4 | nibble(pair[1])?))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;
    use crate::state::Outbound;

    use tokio::sync::mpsc;

    fn user(id: i64) -> AuthUser {
        AuthUser {
            id,
            email: "a@mail.ru".to_string(),
        }
    }

    fn setup() -> AppState {
        let state = AppState::new(db::init_memory().unwrap());
        {
            let conn = state.db.lock().unwrap();
            conn.execute(
                "INSERT INTO users (email, password_hash) VALUES ('a@mail.ru', 'x'), ('b@mail.ru', 'x')",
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

    async fn open(state: &AppState, periph: &str) -> i64 {
        open_with(state, periph, None).await
    }

    async fn open_with(state: &AppState, periph: &str, baud: Option<i64>) -> i64 {
        stream_open(
            State(state.clone()),
            Path(1),
            user(1),
            Json(OpenStreamRequest {
                periph: periph.to_string(),
                baud,
            }),
        )
        .await
        .unwrap()
        .1
        .stream_id
    }

    /// A live fake socket of device 1: pushes land in the returned queue.
    fn live_socket(state: &AppState) -> mpsc::Receiver<Outbound> {
        let (tx, rx) = mpsc::channel(4);
        state.ws_connect(1, unix_now(), tx);
        rx
    }

    fn decode_frame(frame: Message) -> ServerMessage {
        use prost::Message as _;
        let Message::Binary(bytes) = frame else {
            panic!("expected a binary frame");
        };
        ServerMessage::decode(bytes.as_ref()).unwrap()
    }

    fn next_push(rx: &mut mpsc::Receiver<Outbound>) -> ServerMessage {
        let Outbound::Frame(frame) = rx.try_recv().unwrap() else {
            panic!("expected a plain frame push");
        };
        decode_frame(frame)
    }

    #[test]
    fn hex_decode_roundtrips_the_read_frames() {
        assert_eq!(hex_decode(&hex(b"BOOT\n")).unwrap(), b"BOOT\n");
        assert!(hex_decode("4g").is_err());
        assert!(hex_decode("4").is_err());
    }

    #[tokio::test]
    async fn second_open_of_same_peripheral_conflicts() {
        let state = setup();
        let sid = open(&state, "uart0").await;

        // no subscriber attached — the holder is reported orphaned (takeoverable)
        let err = stream_open(
            State(state.clone()),
            Path(1),
            user(1),
            Json(OpenStreamRequest {
                periph: "uart0".to_string(),
                baud: None,
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            err,
            AppError::StreamBusy {
                stream_id: sid,
                live: false
            }
        );

        // a live consumer socket makes the holder untakeoverable
        let _sub = state.stream_subscribe(sid);
        let err = stream_open(
            State(state.clone()),
            Path(1),
            user(1),
            Json(OpenStreamRequest {
                periph: "uart0".to_string(),
                baud: None,
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            err,
            AppError::StreamBusy {
                stream_id: sid,
                live: true
            }
        );

        // a different peripheral of the same device opens freely
        open(&state, "can0").await;
    }

    #[tokio::test]
    async fn stranger_and_foreign_device_get_not_found() {
        let state = setup();

        // someone else's device
        let err = stream_open(
            State(state.clone()),
            Path(1),
            user(2),
            Json(OpenStreamRequest {
                periph: "uart0".to_string(),
                baud: None,
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(err, AppError::NotFound);

        // someone else's stream
        let sid = open(&state, "uart0").await;
        let err = stream_write(State(state), Path(sid), user(2), Bytes::from_static(b"x"))
            .await
            .unwrap_err();
        assert_eq!(err, AppError::NotFound);
    }

    #[tokio::test]
    async fn open_pushes_stream_open_with_the_config() {
        let state = setup();
        let mut rx = live_socket(&state);

        let sid = open_with(&state, "uart0", Some(115200)).await;

        match next_push(&mut rx).msg {
            Some(pb::server_message::Msg::StreamOpen(open)) => {
                assert_eq!(open.stream_id, sid as u32);
                assert_eq!(open.peripheral, "uart0");
                assert_eq!(
                    open.config,
                    Some(pb::stream_open::Config::Uart(pb::UartConfig {
                        baud: 115200
                    }))
                );
            }
            other => panic!("expected a stream open, got {other:?}"),
        }
        assert!(rx.try_recv().is_err()); // nothing else in the queue
    }

    #[tokio::test]
    async fn open_without_a_socket_leaves_the_backlog() {
        let state = setup();
        open(&state, "uart0").await; // no live socket — no push, no error

        let pushes = open_stream_pushes(&state, 1).unwrap();
        assert_eq!(pushes.len(), 1); // it waits for the reconnect instead
        match decode_frame(pushes[0].clone()).msg {
            Some(pb::server_message::Msg::StreamOpen(open)) => {
                assert_eq!(open.peripheral, "uart0")
            }
            other => panic!("expected a stream open, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn close_pushes_stream_close() {
        let state = setup();
        let mut rx = live_socket(&state);
        let sid = open(&state, "uart0").await;
        let _ = rx.try_recv(); // the StreamOpen push is not this test's business

        stream_close(State(state), Path(sid), user(1))
            .await
            .unwrap();

        match next_push(&mut rx).msg {
            Some(pb::server_message::Msg::StreamClose(close)) => {
                assert_eq!(close.stream_id, sid as u32)
            }
            other => panic!("expected a stream close, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn backlog_lists_open_streams_only() {
        let state = setup();
        open(&state, "uart0").await;
        let sid = open(&state, "can0").await;
        stream_close(State(state.clone()), Path(sid), user(1))
            .await
            .unwrap();

        let pushes = open_stream_pushes(&state, 1).unwrap();
        assert_eq!(pushes.len(), 1);
        match decode_frame(pushes[0].clone()).msg {
            Some(pb::server_message::Msg::StreamOpen(open)) => {
                assert_eq!(open.peripheral, "uart0")
            }
            other => panic!("expected a stream open, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn write_reaches_the_live_socket() {
        let state = setup();
        let sid = open(&state, "uart0").await;
        let mut rx = live_socket(&state);
        let _ = rx.try_recv(); // skip the StreamOpen push

        for body in [&b"AT+V"[..], &b"ERSION\n"[..]] {
            stream_write(
                State(state.clone()),
                Path(sid),
                user(1),
                Bytes::from_static(body),
            )
            .await
            .unwrap();
            match next_push(&mut rx).msg {
                Some(pb::server_message::Msg::StreamData(data)) => {
                    assert_eq!(data.stream_id, sid as u32);
                    match data.payload {
                        Some(pb::stream_data::Payload::Data(bytes)) => {
                            assert_eq!(&bytes[..], body)
                        }
                        other => panic!("expected byte data, got {other:?}"),
                    }
                }
                other => panic!("expected stream data, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn write_without_a_live_socket_is_rejected() {
        let state = setup();
        let sid = open(&state, "uart0").await;

        let err = stream_write(
            State(state.clone()),
            Path(sid),
            user(1),
            Bytes::from_static(b"x"),
        )
        .await
        .unwrap_err();
        assert_eq!(err, AppError::DeviceOffline);

        // an empty write is a no-op even offline
        stream_write(State(state), Path(sid), user(1), Bytes::new())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn stand_data_appends_with_seq_and_user_reads_with_cursor() {
        let state = setup();
        let sid = open(&state, "uart0").await;

        assert!(apply_stream_data(&state, 1, sid as u32, b"BOOT\n").unwrap());
        assert!(apply_stream_data(&state, 1, sid as u32, b"OK\n").unwrap());

        let first = stream_read(
            State(state.clone()),
            Path(sid),
            user(1),
            Query(StreamCursorQuery { cursor: None }),
        )
        .await
        .unwrap()
        .0;
        assert_eq!(first.chunks.len(), 2);
        assert_eq!(first.chunks[0].data, "424f4f540a"); // "BOOT\n"
        assert_eq!(first.cursor, 1);

        let second = stream_read(
            State(state),
            Path(sid),
            user(1),
            Query(StreamCursorQuery {
                cursor: Some(first.cursor),
            }),
        )
        .await
        .unwrap()
        .0;
        assert!(second.chunks.is_empty());
        assert_eq!(second.cursor, first.cursor);
    }

    #[tokio::test]
    async fn stand_data_for_foreign_or_unknown_streams_is_rejected() {
        let state = setup();
        let sid = open(&state, "uart0").await;

        // a different stand cannot write into someone else's stream
        assert!(!apply_stream_data(&state, 2, sid as u32, b"x").unwrap());
        assert!(!apply_stream_data(&state, 1, 999, b"x").unwrap());

        // empty payloads are a silent no-op
        assert!(apply_stream_data(&state, 1, sid as u32, b"").unwrap());

        let read = stream_read(
            State(state),
            Path(sid),
            user(1),
            Query(StreamCursorQuery { cursor: None }),
        )
        .await
        .unwrap()
        .0;
        assert!(read.chunks.is_empty());
    }

    #[tokio::test]
    async fn closed_stream_rejects_everyone() {
        let state = setup();
        let sid = open(&state, "uart0").await;

        stream_close(State(state.clone()), Path(sid), user(1))
            .await
            .unwrap();

        assert!(!apply_stream_data(&state, 1, sid as u32, b"x").unwrap());
        assert_eq!(
            stream_write(
                State(state.clone()),
                Path(sid),
                user(1),
                Bytes::from_static(b"x")
            )
            .await
            .unwrap_err(),
            AppError::NotFound
        );
        assert_eq!(
            stream_read(
                State(state),
                Path(sid),
                user(1),
                Query(StreamCursorQuery { cursor: None }),
            )
            .await
            .unwrap_err(),
            AppError::NotFound
        );
    }

    #[tokio::test]
    async fn baud_is_stored_and_validated() {
        let state = setup();
        let sid = open_with(&state, "uart0", Some(115200)).await;
        let baud: i64 = {
            let conn = state.db.lock().unwrap();
            conn.query_row(
                "SELECT baud FROM streams WHERE id = ?1",
                params![sid],
                |row| row.get(0),
            )
            .unwrap()
        };
        assert_eq!(baud, 115200);

        // no baud given — stays NULL
        let sid = open(&state, "can0").await;
        let baud: Option<i64> = {
            let conn = state.db.lock().unwrap();
            conn.query_row(
                "SELECT baud FROM streams WHERE id = ?1",
                params![sid],
                |row| row.get(0),
            )
            .unwrap()
        };
        assert_eq!(baud, None);

        // non-positive baud is rejected
        let err = stream_open(
            State(state),
            Path(1),
            user(1),
            Json(OpenStreamRequest {
                periph: "rs232_0".to_string(),
                baud: Some(0),
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(err, AppError::InvalidBaud);
    }
}
