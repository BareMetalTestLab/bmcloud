use std::collections::HashMap;

use crate::auth::{AuthDevice, AuthUser, extract_bearer_token, unix_now};
use crate::errors::AppError;
use crate::state::AppState;

use axum::{
    Json,
    extract::{FromRequestParts, Path, State},
    http::request::Parts,
    http::{HeaderMap, StatusCode},
};

use rusqlite::params;

use serde::{Deserialize, Serialize};

use uuid::Uuid;

#[derive(Debug, Deserialize)]
pub struct CreateDeviceRequest {
    pub name: String,
}

#[derive(Debug, Serialize)]
pub struct CreateDeviceResponse {
    device: DeviceResponse,
    token: String,
}

#[derive(Debug, Serialize)]
pub struct DeviceResponse {
    id: i64,
    name: String,
    /// Liveness = a live WSS socket (kept warm by WS pings).
    state: String,
    peripherals: Vec<String>,
    /// Unix secs when the live WSS socket connected, null when there is none.
    ws_connected_since: Option<i64>,
    /// Unix secs when the socket dropped; null while online or never seen.
    last_seen: Option<i64>,
}

fn liveness(connected_since: Option<i64>) -> String {
    if connected_since.is_some() {
        "online".to_string()
    } else {
        "offline".to_string()
    }
}

impl FromRequestParts<AppState> for AuthDevice {
    type Rejection = AppError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let device = current_device(state, &parts.headers)?;
        Ok(device)
    }
}

fn current_device(state: &AppState, headers: &HeaderMap) -> Result<AuthDevice, AppError> {
    let db = state.db.lock().unwrap();

    let token = extract_bearer_token(headers)?;

    match db.query_row(
        "SELECT id, name FROM devices WHERE token = ?1",
        params![token],
        |row| {
            Ok(AuthDevice {
                id: row.get(0)?,
                name: row.get(1)?,
            })
        },
    ) {
        Ok(device) => Ok(device),
        Err(rusqlite::Error::QueryReturnedNoRows) => Err(AppError::Unauthorized),
        Err(e) => Err(e.into()),
    }
}

pub async fn device_create(
    State(state): State<AppState>,
    user: AuthUser,
    Json(payload): Json<CreateDeviceRequest>,
) -> Result<(StatusCode, Json<CreateDeviceResponse>), AppError> {
    let name = payload.name.trim().to_string();
    if name.is_empty() {
        return Err(AppError::InvalidDeviceName);
    }

    let token = Uuid::new_v4().to_string();

    let db = state.db.lock().unwrap();
    let now = unix_now();

    // Same name = same stand: rotate the token instead of duplicating the row
    // (a re-registered stand must not fork its history).
    let existing = match db.query_row(
        "SELECT id FROM devices WHERE user_id = ?1 AND name = ?2",
        params![user.id, &name],
        |row| row.get::<_, i64>(0),
    ) {
        Ok(id) => Some(id),
        Err(rusqlite::Error::QueryReturnedNoRows) => None,
        Err(e) => return Err(e.into()),
    };
    if let Some(id) = existing {
        db.execute(
            "UPDATE devices SET token = ?1 WHERE id = ?2",
            params![token, id],
        )?;
        return Ok((
            StatusCode::OK,
            Json(CreateDeviceResponse {
                device: DeviceResponse {
                    id,
                    name,
                    state: liveness(state.ws_connected_since(id)),
                    peripherals: Vec::new(),
                    ws_connected_since: state.ws_connected_since(id),
                    last_seen: state.ws_last_seen(id),
                },
                token,
            }),
        ));
    }

    db.execute(
        "INSERT INTO devices (user_id, name, token, created_at) VALUES (?1, ?2, ?3, ?4)",
        params![user.id, name, token, now],
    )?;

    Ok((
        StatusCode::CREATED,
        Json(CreateDeviceResponse {
            device: DeviceResponse {
                id: db.last_insert_rowid(),
                name,
                state: "offline".to_string(),
                peripherals: Vec::new(),
                ws_connected_since: None,
                last_seen: None,
            },
            token,
        }),
    ))
}

pub async fn device_list(
    State(state): State<AppState>,
    user: AuthUser,
) -> Result<Json<Vec<DeviceResponse>>, AppError> {
    let db = state.db.lock().unwrap();

    // peripheral capabilities reported by the device over the WSS channel
    let mut peripheral_stmt = db.prepare(
        "SELECT p.device_id, p.name
              FROM device_peripherals p
              JOIN devices d ON d.id = p.device_id
              WHERE d.user_id = ?1
              ORDER BY p.device_id, p.name",
    )?;
    let mut by_device: HashMap<i64, Vec<String>> = HashMap::new();
    let rows = peripheral_stmt.query_map(params![user.id], |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
    })?;
    for row in rows {
        let (device_id, name) = row?;
        by_device.entry(device_id).or_default().push(name);
    }

    let mut stmt = db.prepare("SELECT id, name FROM devices WHERE user_id = ?1 ORDER BY id")?;

    let devices = stmt
        .query_map(params![user.id], |row| {
            let id = row.get(0)?;
            let name = row.get(1)?;
            Ok(DeviceResponse {
                id,
                name,
                state: liveness(state.ws_connected_since(id)),
                peripherals: by_device.remove(&id).unwrap_or_default(),
                ws_connected_since: state.ws_connected_since(id),
                last_seen: state.ws_last_seen(id),
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;

    Ok(Json(devices))
}

pub async fn device_get_state(
    State(state): State<AppState>,
    Path(device_id): Path<i64>,
    user: AuthUser,
) -> Result<Json<DeviceResponse>, AppError> {
    let db = state.db.lock().unwrap();

    let name = match db.query_row(
        "SELECT name FROM devices WHERE id = ?1 AND user_id = ?2",
        params![device_id, user.id],
        |row| row.get::<_, String>(0),
    ) {
        Ok(name) => name,
        Err(rusqlite::Error::QueryReturnedNoRows) => return Err(AppError::NotFound),
        Err(e) => return Err(e.into()),
    };

    let mut stmt =
        db.prepare("SELECT name FROM device_peripherals WHERE device_id = ?1 ORDER BY name")?;
    let peripherals = stmt
        .query_map(params![device_id], |row| row.get(0))?
        .collect::<Result<Vec<_>, _>>()?;

    Ok(Json(DeviceResponse {
        id: device_id,
        name,
        state: liveness(state.ws_connected_since(device_id)),
        peripherals,
        ws_connected_since: state.ws_connected_since(device_id),
        last_seen: state.ws_last_seen(device_id),
    }))
}

pub async fn device_rename(
    State(state): State<AppState>,
    Path(device_id): Path<i64>,
    user: AuthUser,
    Json(payload): Json<CreateDeviceRequest>,
) -> Result<StatusCode, AppError> {
    let new_name = payload.name.trim().to_string();
    if new_name.is_empty() {
        return Err(AppError::InvalidDeviceName);
    }

    let db = state.db.lock().unwrap();

    let renamed = db.execute(
        "UPDATE devices 
        SET name = ?1
        WHERE id = ?2 AND user_id = ?3",
        params![new_name, device_id, user.id],
    )?;

    if renamed == 0 {
        return Err(AppError::NotFound);
    }

    Ok(StatusCode::NO_CONTENT)
}

pub async fn device_delete(
    State(state): State<AppState>,
    Path(device_id): Path<i64>,
    user: AuthUser,
) -> Result<StatusCode, AppError> {
    let db = state.db.lock().unwrap();

    let deleted = db.execute(
        "DELETE FROM devices WHERE id = ?1 AND user_id = ?2",
        params![device_id, user.id],
    )?;

    if deleted == 0 {
        return Err(AppError::NotFound);
    }
    state.ws_forget(device_id);

    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;

    fn auth_user() -> AuthUser {
        AuthUser {
            id: 1,
            email: "a@mail.ru".to_string(),
        }
    }

    fn state_with_device() -> AppState {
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

    // Liveness is the live socket: no socket — offline, socket — online.
    #[tokio::test]
    async fn state_follows_the_live_socket() {
        let state = state_with_device();

        let devices = device_list(State(state.clone()), auth_user())
            .await
            .unwrap();
        assert_eq!(devices.0[0].state, "offline");
        assert_eq!(devices.0[0].ws_connected_since, None);

        let (tx, _rx) = tokio::sync::mpsc::channel::<crate::state::Outbound>(1);
        let handle = state.ws_connect(1, unix_now(), tx);
        let devices = device_list(State(state.clone()), auth_user())
            .await
            .unwrap();
        assert_eq!(devices.0[0].state, "online");
        assert!(devices.0[0].ws_connected_since.is_some());

        let one = device_get_state(State(state.clone()), Path(1), auth_user())
            .await
            .unwrap();
        assert_eq!(one.0.state, "online");

        state.ws_disconnect(1, handle);
        let devices = device_list(State(state), auth_user()).await.unwrap();
        assert_eq!(devices.0[0].state, "offline");
        assert_eq!(devices.0[0].ws_connected_since, None);
        assert!(devices.0[0].last_seen.is_some()); // when it was last online
    }

    // A re-registered stand keeps its row: same name rotates the token.
    #[tokio::test]
    async fn create_with_same_name_rekeys_instead_of_duplicating() {
        let state = state_with_device();

        let first = device_create(
            State(state.clone()),
            auth_user(),
            Json(CreateDeviceRequest {
                name: "dev".to_string(),
            }),
        )
        .await
        .unwrap();
        assert_eq!(first.0, StatusCode::OK);
        assert_eq!(first.1.device.id, 1);
        assert_ne!(first.1.token, "tok");

        let devices = device_list(State(state.clone()), auth_user())
            .await
            .unwrap();
        assert_eq!(devices.0.len(), 1);

        let second = device_create(
            State(state.clone()),
            auth_user(),
            Json(CreateDeviceRequest {
                name: "dev".to_string(),
            }),
        )
        .await
        .unwrap();
        assert_eq!(second.1.device.id, 1);
        assert_ne!(second.1.token, first.1.token);
    }

    #[tokio::test]
    async fn create_inserts_a_new_row_for_a_new_name() {
        let state = state_with_device();

        let made = device_create(
            State(state.clone()),
            auth_user(),
            Json(CreateDeviceRequest {
                name: "other".to_string(),
            }),
        )
        .await
        .unwrap();
        assert_eq!(made.0, StatusCode::CREATED);
        assert_eq!(made.1.device.id, 2);

        let devices = device_list(State(state), auth_user()).await.unwrap();
        assert_eq!(devices.0.len(), 2);
    }
}
