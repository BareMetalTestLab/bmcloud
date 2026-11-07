use crate::auth::{AuthDevice, unix_now};
use crate::state::AppState;

use axum::{
    extract::State,
    extract::ws::{Message, WebSocket, WebSocketUpgrade},
    response::Response,
};

use rusqlite::params;

use serde::Deserialize;

pub async fn device_ws_connect(
    State(state): State<AppState>,
    ws: WebSocketUpgrade,
    device: AuthDevice,
) -> Response {
    ws.on_upgrade(move |socket| device_socket(state, device, socket))
}

async fn device_socket(state: AppState, device: AuthDevice, mut socket: WebSocket) {
    while let Some(Ok(msg)) = socket.recv().await {
        let Some(reply) = handle_message(&state, &device, msg) else {
            break;
        };
        if socket.send(reply).await.is_err() {
            break;
        }
    }
    // on drop the socket closes; the 30 s offline timeout takes over
}

fn handle_message(state: &AppState, device: &AuthDevice, msg: Message) -> Option<Message> {
    let text = match msg {
        Message::Text(text) => text,
        Message::Close(_) => return None,
        _ => {
            return Some(Message::Text(
                error_message("text messages expected").into(),
            ));
        }
    };

    let reply = match serde_json::from_str::<DeviceWsMessage>(&text) {
        Ok(DeviceWsMessage::Hello { peripherals }) => {
            if let Err(e) = store_peripherals(state, device.id, &peripherals) {
                eprintln!("device ws: capabilities store failed: {e}");
                error_message("internal error")
            } else {
                touch_heartbeat(state, device.id);
                ack_message("hello")
            }
        }
        Ok(DeviceWsMessage::Heartbeat) => {
            touch_heartbeat(state, device.id);
            ack_message("heartbeat")
        }
        Err(_) => error_message("unrecognized message"),
    };
    Some(Message::Text(reply.into()))
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum DeviceWsMessage {
    /// First message after connect: the device reports its peripheral list.
    Hello {
        #[serde(default)]
        peripherals: Vec<String>,
    },
    /// Every ~10 s: proves the connection is alive.
    Heartbeat,
}

fn ack_message(for_kind: &str) -> String {
    serde_json::json!({ "type": "ack", "for": for_kind }).to_string()
}

fn error_message(text: &str) -> String {
    serde_json::json!({ "type": "error", "error": text }).to_string()
}

/// A fresh hello replaces the whole capability list (the device knows what
/// it has better than the server does).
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

/// Same 30 s offline rule as REST polling: any live message proves the
/// device is there. The reported state (busy, error...) is not clobbered —
/// only updated_at moves.
fn touch_heartbeat(state: &AppState, device_id: i64) {
    let db = state.db.lock().unwrap();
    if let Err(e) = db.execute(
        "INSERT INTO device_state (device_id, state, updated_at) VALUES (?1, 'online', ?2)
         ON CONFLICT(device_id) DO UPDATE SET updated_at = excluded.updated_at",
        params![device_id, unix_now()],
    ) {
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

    fn text_of(reply: Message) -> serde_json::Value {
        let Message::Text(text) = reply else {
            panic!("expected a text message");
        };
        serde_json::from_str(&text).unwrap()
    }

    fn ws_text(value: serde_json::Value) -> Message {
        Message::Text(value.to_string().into())
    }

    #[tokio::test]
    async fn hello_stores_capabilities_trimmed_and_deduped() {
        let state = setup();
        let reply = text_of(
            handle_message(
                &state,
                &device(),
                ws_text(serde_json::json!({
                    "type": "hello",
                    "peripherals": ["uart0", "can0", " uart0 ", ""]
                })),
            )
            .unwrap(),
        );
        assert_eq!(reply["type"], "ack");
        assert_eq!(reply["for"], "hello");

        // DeviceResponse fields are private across modules — go through serde
        let dev = serde_json::to_value(
            &crate::devices::device_get_state(State(state), Path(1), user(1))
                .await
                .unwrap()
                .0,
        )
        .unwrap();
        assert_eq!(dev["peripherals"], serde_json::json!(["can0", "uart0"]));
    }

    #[tokio::test]
    async fn new_hello_replaces_capabilities() {
        let state = setup();
        handle_message(
            &state,
            &device(),
            ws_text(serde_json::json!({"type": "hello", "peripherals": ["uart0", "can0"]})),
        )
        .unwrap();
        handle_message(
            &state,
            &device(),
            ws_text(serde_json::json!({"type": "hello", "peripherals": ["rs232_0"]})),
        )
        .unwrap();

        let dev = serde_json::to_value(
            &crate::devices::device_get_state(State(state), Path(1), user(1))
                .await
                .unwrap()
                .0,
        )
        .unwrap();
        assert_eq!(dev["peripherals"], serde_json::json!(["rs232_0"]));
    }

    #[tokio::test]
    async fn heartbeat_bumps_seen_without_changing_state() {
        let state = setup();
        {
            let conn = state.db.lock().unwrap();
            conn.execute(
                "INSERT INTO device_state (device_id, state, updated_at) VALUES (1, 'busy', ?1)",
                params![unix_now() - 20],
            )
            .unwrap();
        }

        let reply = text_of(
            handle_message(
                &state,
                &device(),
                ws_text(serde_json::json!({"type": "heartbeat"})),
            )
            .unwrap(),
        );
        assert_eq!(reply["type"], "ack");
        assert_eq!(reply["for"], "heartbeat");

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
    fn unknown_type_gets_an_error_reply() {
        let state = setup();
        let reply = handle_message(
            &state,
            &device(),
            ws_text(serde_json::json!({"type": "mystery"})),
        )
        .unwrap();
        assert_eq!(text_of(reply)["type"], "error");
    }

    #[test]
    fn binary_message_gets_an_error_reply() {
        let state = setup();
        let reply =
            handle_message(&state, &device(), Message::Binary(vec![1, 2, 3].into())).unwrap();
        assert_eq!(text_of(reply)["type"], "error");
    }
}
