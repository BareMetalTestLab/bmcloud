use crate::auth::{AuthDevice, AuthUser, unix_now};
use crate::errors::AppError;
use crate::state::AppState;

use axum::{
    Json,
    body::Bytes,
    extract::{Path, Query, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};

use rusqlite::params;

use serde::{Deserialize, Serialize};

/// How many most recent history chunks to keep in the database (a buffer, not an archive).
const STREAM_HISTORY_CHUNKS: i64 = 256;

#[derive(Debug, Deserialize)]
pub struct OpenStreamRequest {
    pub periph: String,
    /// Port speed for serial peripheries; the stand applies it once it can
    /// receive commands (WSS era). Absent until then.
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
    let busy = db.query_row(
        "SELECT COUNT(*) FROM streams
             WHERE device_id = ?1 AND peripheral = ?2 AND closed_at IS NULL",
        params![device_id, peripheral],
        |row| row.get::<_, i64>(0),
    )? > 0;
    if busy {
        return Err(AppError::StreamBusy);
    }

    db.execute(
        "INSERT INTO streams (device_id, peripheral, baud, created_at) VALUES (?1, ?2, ?3, ?4)",
        params![device_id, peripheral, payload.baud, unix_now()],
    )?;

    Ok((
        StatusCode::CREATED,
        Json(OpenStreamResponse {
            stream_id: db.last_insert_rowid(),
            periph: peripheral,
        }),
    ))
}

pub async fn stream_close(
    State(state): State<AppState>,
    Path(stream_id): Path<i64>,
    user: AuthUser,
) -> Result<StatusCode, AppError> {
    let db = state.db.lock().unwrap();

    let closed = db.execute(
        "UPDATE streams SET closed_at = ?3
         WHERE id = ?1 AND closed_at IS NULL
           AND device_id IN (SELECT id FROM devices WHERE user_id = ?2)",
        params![stream_id, user.id, unix_now()],
    )?;

    if closed == 0 {
        return Err(AppError::NotFound);
    }

    Ok(StatusCode::NO_CONTENT)
}

/// Consumer write: bytes accumulate in out_pending, and the device picks them up
/// all at once via GET /device/stream/{id}/data.
pub async fn stream_write(
    State(state): State<AppState>,
    Path(stream_id): Path<i64>,
    user: AuthUser,
    body: Bytes,
) -> Result<StatusCode, AppError> {
    let db = state.db.lock().unwrap();

    // stream is open and belongs to this user? otherwise 404
    let owned = db.query_row(
        "SELECT COUNT(*) FROM streams s JOIN devices d ON d.id = s.device_id
             WHERE s.id = ?1 AND s.closed_at IS NULL AND d.user_id = ?2",
        params![stream_id, user.id],
        |row| row.get::<_, i64>(0),
    )? > 0;
    if !owned {
        return Err(AppError::NotFound);
    }

    if !body.is_empty() {
        // || in SQLite always yields TEXT, so concatenate the bytes here instead:
        // the handler holds the DB mutex for the whole operation, so there is no race
        let pending: Vec<u8> = db
            .query_row(
                "SELECT out_pending FROM streams WHERE id = ?1",
                params![stream_id],
                |row| row.get(0),
            )
            .map_err(|_| AppError::NotFound)?;
        let mut merged = pending;
        merged.extend_from_slice(&body);
        db.execute(
            "UPDATE streams SET out_pending = ?2 WHERE id = ?1",
            params![stream_id, merged],
        )?;
    }

    Ok(StatusCode::NO_CONTENT)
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

    let owned = db.query_row(
        "SELECT COUNT(*) FROM streams s JOIN devices d ON d.id = s.device_id
             WHERE s.id = ?1 AND s.closed_at IS NULL AND d.user_id = ?2",
        params![stream_id, user.id],
        |row| row.get::<_, i64>(0),
    )? > 0;
    if !owned {
        return Err(AppError::NotFound);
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

    let cursor = chunks.last().map_or(cursor, |chunk| chunk.seq);

    Ok(Json(StreamReadResponse { cursor, chunks }))
}

/// Data from the device (what the DUT printed / sent): appended to history with a seq.
pub async fn device_stream_in(
    State(state): State<AppState>,
    Path(stream_id): Path<i64>,
    device: AuthDevice,
    body: Bytes,
) -> Result<StatusCode, AppError> {
    let db = state.db.lock().unwrap();

    // stream is mine and open? otherwise 404
    let mine = db.query_row(
        "SELECT COUNT(*) FROM streams WHERE id = ?1 AND device_id = ?2 AND closed_at IS NULL",
        params![stream_id, device.id],
        |row| row.get::<_, i64>(0),
    )? > 0;
    if !mine {
        return Err(AppError::NotFound);
    }

    if body.is_empty() {
        return Ok(StatusCode::NO_CONTENT);
    }

    let tx = db.unchecked_transaction()?;
    let seq: i64 = tx.query_row(
        "SELECT next_seq FROM streams WHERE id = ?1",
        params![stream_id],
        |row| row.get(0),
    )?;
    tx.execute(
        "INSERT INTO stream_chunks (stream_id, seq, data, created_at) VALUES (?1, ?2, ?3, ?4)",
        params![stream_id, seq, &body[..], unix_now()],
    )?;
    tx.execute(
        "UPDATE streams SET next_seq = ?2 WHERE id = ?1",
        params![stream_id, seq + 1],
    )?;
    // trim the history right away so polling doesn't bloat the database:
    tx.execute(
        "DELETE FROM stream_chunks WHERE stream_id = ?1 AND seq <= ?2 - ?3",
        params![stream_id, seq, STREAM_HISTORY_CHUNKS - 1],
    )?;
    tx.commit()?;
    Ok(StatusCode::NO_CONTENT)
}

/// Device picks up consumer writes: returns and clears out_pending.
/// Empty: 204, otherwise 200 with octet-stream.
pub async fn device_stream_out(
    State(state): State<AppState>,
    Path(stream_id): Path<i64>,
    device: AuthDevice,
) -> Result<Response, AppError> {
    let db = state.db.lock().unwrap();

    let tx = db.unchecked_transaction()?;

    let pending: Vec<u8> = match tx.query_row(
        "SELECT out_pending FROM streams WHERE id = ?1 AND device_id = ?2 AND closed_at IS NULL",
        params![stream_id, device.id],
        |row| row.get(0),
    ) {
        Ok(pending) => pending,
        Err(rusqlite::Error::QueryReturnedNoRows) => return Err(AppError::NotFound),
        Err(e) => {
            eprintln!("stream out pending read failed: {e}");
            return Err(AppError::Database);
        }
    };

    if pending.is_empty() {
        tx.commit()?;
        return Ok(StatusCode::NO_CONTENT.into_response());
    }

    tx.execute(
        "UPDATE streams SET out_pending = X'' WHERE id = ?1",
        params![stream_id],
    )?;
    tx.commit()?;

    Ok((
        [(header::CONTENT_TYPE, "application/octet-stream")],
        pending,
    )
        .into_response())
}

fn hex(data: &[u8]) -> String {
    use std::fmt::Write as _;

    let mut out = String::with_capacity(data.len() * 2);
    for byte in data {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::{AuthDevice, AuthUser};
    use crate::db;

    fn user(id: i64) -> AuthUser {
        AuthUser {
            id,
            email: "a@mail.ru".to_string(),
        }
    }

    fn device(id: i64) -> AuthDevice {
        AuthDevice {
            id,
            name: "dev".to_string(),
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

    #[tokio::test]
    async fn second_open_of_same_peripheral_conflicts() {
        let state = setup();
        open(&state, "uart0").await;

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
        assert_eq!(err, AppError::StreamBusy);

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
    async fn device_in_then_user_reads_with_cursor() {
        let state = setup();
        let sid = open(&state, "uart0").await;

        device_stream_in(
            State(state.clone()),
            Path(sid),
            device(1),
            Bytes::from_static(b"BOOT\n"),
        )
        .await
        .unwrap();
        device_stream_in(
            State(state.clone()),
            Path(sid),
            device(1),
            Bytes::from_static(b"OK\n"),
        )
        .await
        .unwrap();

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
    async fn user_write_then_device_takes_all() {
        let state = setup();
        let sid = open(&state, "uart0").await;

        stream_write(
            State(state.clone()),
            Path(sid),
            user(1),
            Bytes::from_static(b"AT+V"),
        )
        .await
        .unwrap();
        stream_write(
            State(state.clone()),
            Path(sid),
            user(1),
            Bytes::from_static(b"ERSION\n"),
        )
        .await
        .unwrap();

        // the writes were concatenated and handed over in one piece
        let resp = device_stream_out(State(state.clone()), Path(sid), device(1))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 1024).await.unwrap();
        assert_eq!(&body[..], b"AT+VERSION\n");

        // second pickup gets nothing
        let resp = device_stream_out(State(state), Path(sid), device(1))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn closed_stream_rejects_everyone() {
        let state = setup();
        let sid = open(&state, "uart0").await;

        stream_close(State(state.clone()), Path(sid), user(1))
            .await
            .unwrap();

        assert_eq!(
            device_stream_in(
                State(state.clone()),
                Path(sid),
                device(1),
                Bytes::from_static(b"x")
            )
            .await
            .unwrap_err(),
            AppError::NotFound
        );
        assert_eq!(
            device_stream_out(State(state.clone()), Path(sid), device(1))
                .await
                .unwrap_err(),
            AppError::NotFound
        );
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
