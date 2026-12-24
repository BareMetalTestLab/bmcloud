use crate::auth::{AuthUser, unix_now};
use crate::device_ws::encode;
use crate::errors::AppError;
use crate::pb::{self, ServerMessage};
use crate::state::{AppState, Outbound};

use axum::{
    Json,
    body::Bytes,
    extract::{Path, Query, State},
    http::StatusCode,
};

use rusqlite::params;

use serde::{Deserialize, Serialize};

use sha2::{Digest, Sha256};

use std::sync::Arc;

/// How long a claimed job may stay in `flashing` without a report before it
/// is considered dead (the device crashed or rebooted mid-flash) and failed.
const FLASH_REPORT_TIMEOUT_SECS: i64 = 10 * 60;

#[derive(Debug, Deserialize)]
pub struct FlashQuery {
    name: String,
    #[serde(default)]
    self_update: bool,
}

#[derive(Debug, Serialize)]
pub struct FlashResponse {
    job_id: i64,
    firmware_id: i64,
    name: String,
    size: i64,
    self_update: bool,
}

#[derive(Debug, Serialize)]
pub struct JobResponse {
    job_id: i64,
    device_id: i64,
    fw_name: String,
    status: String,
    error: Option<String>,
    updated_at: i64,
    self_update: bool,
}

pub async fn upload_firmware_and_create_job(
    State(state): State<AppState>,
    Path(device_id): Path<i64>,
    user: AuthUser,
    Query(query): Query<FlashQuery>,
    body: Bytes,
) -> Result<(StatusCode, Json<FlashResponse>), AppError> {
    let name = query.name.trim().to_string();
    if name.is_empty() || body.is_empty() {
        return Err(AppError::InvalidFirmwareName);
    }

    let db = state.db.lock().unwrap();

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

    let now = unix_now();

    let tx = db.unchecked_transaction()?;
    tx.execute(
        "INSERT INTO firmwares (user_id, name, size, data, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![user.id, name, body.len() as i64, &body[..], now],
    )?;
    let firmware_id = db.last_insert_rowid();
    tx.execute(
        "INSERT INTO flash_jobs (device_id, firmware_id, self_update, status, created_at, updated_at)
         VALUES (?1, ?2, ?3, 'pending', ?4, ?4)",
        params![device_id, firmware_id, query.self_update, now],
    )?;
    let job_id = db.last_insert_rowid();
    tx.commit()?;

    // Push the job + its firmware over the device channel; no socket or a
    // full queue just leaves it pending for the reconnect backlog.
    let frame = encode(job_message(
        job_id,
        firmware_id,
        body.len() as i64,
        &body,
        query.self_update,
    ));
    let _pushed = state.ws_send_job(device_id, frame, Arc::new(body.to_vec()));

    Ok((
        StatusCode::CREATED,
        Json(FlashResponse {
            job_id,
            firmware_id,
            name,
            size: body.len() as i64,
            self_update: query.self_update,
        }),
    ))
}

/// A `Job` push envelope; sha256 is computed here, not stored (≤ 8 MB blobs, rare pushes).
fn job_message(
    job_id: i64,
    firmware_id: i64,
    size: i64,
    data: &[u8],
    self_update: bool,
) -> ServerMessage {
    ServerMessage {
        msg: Some(pb::server_message::Msg::Job(pb::Job {
            job_id: job_id as u64,
            self_update,
            firmware: Some(pb::Firmware {
                firmware_id: firmware_id as u64,
                size: size as u64,
                sha256: Sha256::digest(data).to_vec(),
            }),
        })),
    }
}

/// `Job` pushes (frame + firmware blob) for the device's pending jobs, oldest first — the reconnect backlog.
pub fn pending_job_pushes(state: &AppState, device_id: i64) -> rusqlite::Result<Vec<Outbound>> {
    let db = state.db.lock().unwrap();
    let mut stmt = db.prepare(
        "SELECT j.id, f.id, f.size, f.data, j.self_update
         FROM flash_jobs j
         JOIN firmwares f ON f.id = j.firmware_id
         WHERE j.device_id = ?1 AND j.status = 'pending'
         ORDER BY j.id",
    )?;
    stmt.query_map(params![device_id], |row| {
        let data: Vec<u8> = row.get(3)?;
        let frame = encode(job_message(
            row.get(0)?,
            row.get(1)?,
            row.get(2)?,
            &data,
            row.get(4)?,
        ));
        Ok(Outbound::Job {
            frame,
            firmware: Arc::new(data),
        })
    })?
    .collect()
}

/// FLASHING claims (and re-refreshes), DONE/FAILED finish; `Ok(false)` = unknown, foreign or finished.
pub fn apply_job_report(
    state: &AppState,
    device_id: i64,
    job_id: u64,
    status: pb::job_report::Status,
    error: &str,
) -> rusqlite::Result<bool> {
    let (new_status, error) = match status {
        pb::job_report::Status::JobFlashing => ("flashing", None),
        pb::job_report::Status::JobDone => ("done", None),
        pb::job_report::Status::JobFailed => {
            ("failed", if error.is_empty() { None } else { Some(error) })
        }
        // The socket filters this out before calling; defense in depth.
        pb::job_report::Status::JobUnspecified => return Ok(false),
    };
    let db = state.db.lock().unwrap();
    let updated = db.execute(
        "UPDATE flash_jobs SET status = ?1, error = ?2, updated_at = ?3
         WHERE id = ?4 AND device_id = ?5 AND status IN ('pending','flashing')",
        params![new_status, error, unix_now(), job_id as i64, device_id],
    )?;
    Ok(updated == 1)
}

/// Any status is deletable: a pending job is never pushed (the reconnect
/// backlog reads the table), a report for a deleted job is answered with
/// "job not found" on the device channel.
pub async fn delete_job(
    State(state): State<AppState>,
    Path(job_id): Path<i64>,
    user: AuthUser,
) -> Result<StatusCode, AppError> {
    let db = state.db.lock().unwrap();

    let deleted = db.execute(
        "DELETE FROM flash_jobs WHERE id = ?1
         AND device_id IN (SELECT id FROM devices WHERE user_id = ?2)",
        params![job_id, user.id],
    )?;

    if deleted == 0 {
        return Err(AppError::NotFound);
    }
    Ok(StatusCode::NO_CONTENT)
}

pub async fn list_jobs(
    State(state): State<AppState>,
    user: AuthUser,
) -> Result<Json<Vec<JobResponse>>, AppError> {
    let db = state.db.lock().unwrap();

    // Reap on read: a flashing job whose stand never reported fails here, so the dashboard shows no eternal row.
    db.execute(
        "UPDATE flash_jobs SET status = 'failed', updated_at = ?1,
              error = 'no report from device'
              WHERE status = 'flashing' AND updated_at <= ?1 - ?2
              AND device_id IN (SELECT id FROM devices WHERE user_id = ?3)",
        params![unix_now(), FLASH_REPORT_TIMEOUT_SECS, user.id],
    )?;

    let mut stmt = db.prepare(
        "SELECT j.id, j.device_id, f.name, j.status, j.error, j.updated_at, j.self_update
              FROM flash_jobs j
              JOIN devices d ON d.id = j.device_id
              JOIN firmwares f ON f.id = j.firmware_id
              WHERE d.user_id = ?1
              ORDER BY j.id DESC",
    )?;

    let jobs = stmt
        .query_map(params![user.id], |row| {
            Ok(JobResponse {
                job_id: row.get(0)?,
                device_id: row.get(1)?,
                fw_name: row.get(2)?,
                status: row.get(3)?,
                error: row.get(4)?,
                updated_at: row.get(5)?,
                self_update: row.get(6)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;

    Ok(Json(jobs))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;

    fn user_and_device(conn: &rusqlite::Connection) {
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

    fn silent_device_job(conn: &rusqlite::Connection) {
        user_and_device(conn);
        conn.execute(
            "INSERT INTO firmwares (user_id, name, size, data, created_at)
             VALUES (1, 'fw.bin', 1, X'01', 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO flash_jobs (device_id, firmware_id, status, error, created_at, updated_at)
             VALUES (1, 1, 'flashing', NULL, 1, ?1)",
            params![unix_now() - FLASH_REPORT_TIMEOUT_SECS - 1],
        )
        .unwrap();
    }

    fn owner() -> AuthUser {
        AuthUser {
            id: 1,
            email: "a@mail.ru".to_string(),
        }
    }

    #[tokio::test]
    async fn stale_flashing_job_fails_in_the_user_job_list() {
        let state = AppState::new(db::init_memory().unwrap());
        {
            let conn = state.db.lock().unwrap();
            silent_device_job(&conn);
        }

        let jobs = list_jobs(State(state), owner()).await.unwrap();

        assert_eq!(jobs.0.len(), 1);
        assert_eq!(jobs.0[0].status, "failed");
        assert_eq!(jobs.0[0].error.as_deref(), Some("no report from device"));
        assert!(jobs.0[0].updated_at >= unix_now() - 1); // reaped just now
    }

    #[tokio::test]
    async fn fresh_flashing_job_is_not_reaped() {
        let state = AppState::new(db::init_memory().unwrap());
        {
            let conn = state.db.lock().unwrap();
            silent_device_job(&conn);
            // the same job, but claimed just now - the timeout has not passed
            conn.execute("UPDATE flash_jobs SET updated_at = ?1", params![unix_now()])
                .unwrap();
        }

        let jobs = list_jobs(State(state), owner()).await.unwrap();
        assert_eq!(jobs.0[0].status, "flashing");
    }

    // ---------------------------------------------------- the WSS push era

    async fn upload(state: &AppState, body: &'static [u8], self_update: bool) -> FlashResponse {
        let (_, resp) = upload_firmware_and_create_job(
            State(state.clone()),
            Path(1),
            owner(),
            Query(FlashQuery {
                name: "app.bin".to_string(),
                self_update,
            }),
            Bytes::from_static(body),
        )
        .await
        .unwrap();
        resp.0
    }

    #[tokio::test]
    async fn upload_pushes_the_job_to_a_live_socket() {
        let state = AppState::new(db::init_memory().unwrap());
        {
            let conn = state.db.lock().unwrap();
            user_and_device(&conn);
        }
        let (tx, mut rx) = tokio::sync::mpsc::channel::<crate::state::Outbound>(1);
        state.ws_connect(1, unix_now(), tx);

        let flash = upload(&state, &[1, 2, 3, 4], false).await;

        use crate::state::Outbound;
        use axum::extract::ws::Message;
        use prost::Message as _;
        use sha2::Digest as _;
        let Outbound::Job { frame, firmware } = rx.try_recv().unwrap() else {
            panic!("expected a job push");
        };
        let Message::Binary(bytes) = frame else {
            panic!("expected a binary frame");
        };
        assert_eq!(&firmware[..], &[1, 2, 3, 4]);
        match ServerMessage::decode(bytes.as_ref()).unwrap().msg {
            Some(pb::server_message::Msg::Job(job)) => {
                assert_eq!(job.job_id, flash.job_id as u64);
                assert!(!job.self_update); // a DUT flash by default
                let fw = job.firmware.unwrap();
                assert_eq!(fw.firmware_id, flash.firmware_id as u64);
                assert_eq!(fw.size, 4);
                assert_eq!(&fw.sha256[..], &Sha256::digest([1, 2, 3, 4])[..]);
            }
            other => panic!("expected a job push, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn self_update_job_is_marked_on_the_wire_and_in_the_table() {
        let state = AppState::new(db::init_memory().unwrap());
        {
            let conn = state.db.lock().unwrap();
            user_and_device(&conn);
        }
        let (tx, mut rx) = tokio::sync::mpsc::channel::<crate::state::Outbound>(1);
        state.ws_connect(1, unix_now(), tx);

        let flash = upload(&state, &[7], true).await;
        assert!(flash.self_update);

        use crate::state::Outbound;
        use axum::extract::ws::Message;
        use prost::Message as _;
        let Outbound::Job { frame, .. } = rx.try_recv().unwrap() else {
            panic!("expected a job push");
        };
        let Message::Binary(bytes) = frame else {
            panic!("expected a binary frame");
        };
        match ServerMessage::decode(bytes.as_ref()).unwrap().msg {
            Some(pb::server_message::Msg::Job(job)) => {
                assert_eq!(job.job_id, flash.job_id as u64);
                assert!(job.self_update); // the stand itself is the target
            }
            other => panic!("expected a job push, got {other:?}"),
        }

        {
            let conn = state.db.lock().unwrap();
            let self_flag: bool = conn
                .query_row(
                    "SELECT self_update FROM flash_jobs WHERE id = ?1",
                    params![flash.job_id],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(self_flag);
        }

        let jobs = list_jobs(State(state), owner()).await.unwrap();
        assert!(jobs.0[0].self_update);
    }

    #[tokio::test]
    async fn upload_without_a_socket_leaves_the_job_for_the_backlog() {
        let state = AppState::new(db::init_memory().unwrap());
        {
            let conn = state.db.lock().unwrap();
            user_and_device(&conn);
        }

        let flash = upload(&state, &[9], false).await; // no live socket — no push, no error
        assert_eq!(flash.size, 1);

        let backlog = pending_job_pushes(&state, 1).unwrap();
        assert_eq!(backlog.len(), 1); // it waits for the reconnect instead
    }

    #[tokio::test]
    async fn the_self_flag_survives_the_reconnect_backlog() {
        let state = AppState::new(db::init_memory().unwrap());
        {
            let conn = state.db.lock().unwrap();
            user_and_device(&conn);
        }

        upload(&state, &[9], true).await; // queued while the stand is away

        use crate::state::Outbound;
        use axum::extract::ws::Message;
        use prost::Message as _;
        let Outbound::Job { frame, .. } = pending_job_pushes(&state, 1).unwrap().pop().unwrap()
        else {
            panic!("expected a job push");
        };
        let Message::Binary(bytes) = frame else {
            panic!("expected a binary frame");
        };
        match ServerMessage::decode(bytes.as_ref()).unwrap().msg {
            Some(pb::server_message::Msg::Job(job)) => assert!(job.self_update),
            other => panic!("expected a job push, got {other:?}"),
        }
    }

    #[test]
    fn flashing_report_refreshes_the_flashing_watchdog() {
        let state = AppState::new(db::init_memory().unwrap());
        {
            let conn = state.db.lock().unwrap();
            silent_device_job(&conn);
        }

        assert!(apply_job_report(&state, 1, 1, pb::job_report::Status::JobFlashing, "",).unwrap());

        let conn = state.db.lock().unwrap();
        let (status, updated_at): (String, i64) = conn
            .query_row(
                "SELECT status, updated_at FROM flash_jobs WHERE id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(status, "flashing");
        assert!(updated_at >= unix_now() - 1); // a long flash keeps re-sending FLASHING
    }

    #[test]
    fn failed_report_without_text_stores_no_error() {
        let state = AppState::new(db::init_memory().unwrap());
        {
            let conn = state.db.lock().unwrap();
            silent_device_job(&conn);
        }

        assert!(apply_job_report(&state, 1, 1, pb::job_report::Status::JobFailed, "",).unwrap());

        let conn = state.db.lock().unwrap();
        let (status, error): (String, Option<String>) = conn
            .query_row(
                "SELECT status, error FROM flash_jobs WHERE id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(status, "failed");
        assert_eq!(error, None);
    }

    #[tokio::test]
    async fn owner_deletes_their_job() {
        let state = AppState::new(db::init_memory().unwrap());
        {
            let conn = state.db.lock().unwrap();
            silent_device_job(&conn);
        }

        delete_job(State(state.clone()), Path(1), owner())
            .await
            .unwrap();

        let conn = state.db.lock().unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM flash_jobs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0);
    }

    #[tokio::test]
    async fn foreign_or_unknown_job_is_not_deleted() {
        let state = AppState::new(db::init_memory().unwrap());
        {
            let conn = state.db.lock().unwrap();
            silent_device_job(&conn); // belongs to user 1
        }

        let stranger = AuthUser {
            id: 2,
            email: "b@mail.ru".to_string(),
        };
        assert_eq!(
            delete_job(State(state.clone()), Path(1), stranger)
                .await
                .unwrap_err(),
            AppError::NotFound
        );
        assert_eq!(
            delete_job(State(state.clone()), Path(99), owner())
                .await
                .unwrap_err(),
            AppError::NotFound
        );

        let conn = state.db.lock().unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM flash_jobs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn report_for_a_foreign_device_is_rejected() {
        let state = AppState::new(db::init_memory().unwrap());
        {
            let conn = state.db.lock().unwrap();
            silent_device_job(&conn); // job belongs to device 1
            conn.execute(
                "INSERT INTO devices (user_id, name, token, created_at) VALUES (1, 'other', 'tok2', 1)",
                [],
            )
            .unwrap();
        }

        assert!(
            !apply_job_report(
                &state,
                2, // a different stand cannot finish someone else's job
                1,
                pb::job_report::Status::JobDone,
                "",
            )
            .unwrap()
        );
    }
}
