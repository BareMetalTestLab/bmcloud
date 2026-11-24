// Job delivery over the device WSS channel — push, backlog, JobReport — through a real socket.

use bmcloud_server::pb::{self, DeviceMessage, ServerMessage};
use bmcloud_server::state::AppState;

use axum::body::Bytes;
use axum::http::StatusCode;

use futures_util::{SinkExt, StreamExt};

use prost::Message as _;

use serde_json::json;

use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

type Stand = WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn spawn_app() -> (String, String) {
    spawn_app_with_idle(std::time::Duration::from_secs(30)).await
}

async fn spawn_app_with_idle(idle: std::time::Duration) -> (String, String) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let conn = bmcloud_server::db::init_memory().unwrap();
    let app = bmcloud_server::router(AppState::new_with_ws_idle_timeout(conn, idle));

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    (format!("http://{addr}"), format!("ws://{addr}/device/ws"))
}

async fn register_login_device(client: &reqwest::Client, base: &str) -> (String, String) {
    let response = client
        .post(format!("{base}/register"))
        .json(&json!({ "email": "anna@mail.ru", "password": "SuperSecret1!" }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);

    let response = client
        .post(format!("{base}/login"))
        .json(&json!({ "email": "anna@mail.ru", "password": "SuperSecret1!" }))
        .send()
        .await
        .unwrap();
    let session = response.json::<serde_json::Value>().await.unwrap()["token"]
        .as_str()
        .unwrap()
        .to_string();

    let response = client
        .post(format!("{base}/devices"))
        .header("Authorization", format!("Bearer {session}"))
        .json(&json!({ "name": "esp32-stand" }))
        .send()
        .await
        .unwrap();
    let body = response.json::<serde_json::Value>().await.unwrap();
    let device_token = body["token"].as_str().unwrap().to_string();
    (session, device_token)
}

async fn connect_stand(ws_url: &str, device_token: &str) -> Stand {
    let mut request = ws_url.into_client_request().unwrap();
    request.headers_mut().insert(
        "Authorization",
        format!("Bearer {device_token}").parse().unwrap(),
    );
    let (stream, _) = tokio_tungstenite::connect_async(request).await.unwrap();
    stream
}

async fn upload_firmware(
    client: &reqwest::Client,
    base: &str,
    session: &str,
    device_id: i64,
    body: Vec<u8>,
) -> serde_json::Value {
    let response = client
        .post(format!("{base}/device/{device_id}/flash?name=app.bin"))
        .header("Content-Type", "application/octet-stream")
        .header("Authorization", format!("Bearer {session}"))
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    response.json().await.unwrap()
}

async fn next_server_message(stand: &mut Stand) -> ServerMessage {
    loop {
        let frame = stand.next().await.expect("socket closed").unwrap();
        if let WsMessage::Binary(bytes) = frame {
            return ServerMessage::decode(bytes).unwrap();
        }
        // control frames are skipped
    }
}

async fn send_report(stand: &mut Stand, job_id: u64, status: pb::job_report::Status) {
    let mut buf = Vec::new();
    DeviceMessage {
        msg: Some(pb::device_message::Msg::JobReport(pb::JobReport {
            job_id,
            status: status as i32,
            error: String::new(),
        })),
    }
    .encode(&mut buf)
    .unwrap();
    stand.send(WsMessage::Binary(buf.into())).await.unwrap();
}

#[tokio::test]
async fn job_is_pushed_reported_and_backlogged_over_ws() {
    let (base, ws_url) = spawn_app().await;
    let client = reqwest::Client::new();
    let (session, device_token) = register_login_device(&client, &base).await;

    let devices: serde_json::Value = client
        .get(format!("{base}/devices"))
        .header("Authorization", format!("Bearer {session}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let device_id = devices[0]["id"].as_i64().unwrap();

    // 1. The stand connects and gets its job pushed the moment the owner
    //    uploads firmware — no polling involved.
    let mut stand = connect_stand(&ws_url, &device_token).await;
    let firmware: Vec<u8> = (0..2048).map(|i| (i % 251) as u8).collect();
    let flash = upload_firmware(&client, &base, &session, device_id, firmware.clone()).await;
    let job_id = flash["job_id"].as_i64().unwrap() as u64;

    let pushed = next_server_message(&mut stand).await;
    match pushed.msg {
        Some(pb::server_message::Msg::Job(job)) => {
            assert_eq!(job.job_id, job_id);
            let fw = job.firmware.unwrap();
            assert_eq!(
                fw.firmware_id,
                flash["firmware_id"].as_i64().unwrap() as u64
            );
            assert_eq!(fw.size, 2048);
            use sha2::Digest as _;
            assert_eq!(&fw.sha256[..], &sha2::Sha256::digest(&firmware)[..]);
        }
        other => panic!("expected a job push, got {other:?}"),
    }

    // 2. FLASHING claims it, DONE finishes it — both acked.
    send_report(&mut stand, job_id, pb::job_report::Status::JobFlashing).await;
    match next_server_message(&mut stand).await.msg {
        Some(pb::server_message::Msg::Ack(ack)) => assert_eq!(ack.for_kind, "job_report"),
        other => panic!("expected an ack, got {other:?}"),
    }
    send_report(&mut stand, job_id, pb::job_report::Status::JobDone).await;
    match next_server_message(&mut stand).await.msg {
        Some(pb::server_message::Msg::Ack(ack)) => assert_eq!(ack.for_kind, "job_report"),
        other => panic!("expected an ack, got {other:?}"),
    }

    let jobs: serde_json::Value = client
        .get(format!("{base}/jobs"))
        .header("Authorization", format!("Bearer {session}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(jobs[0]["status"], "done");

    // 3. A job queued while the stand was away rides the reconnect backlog.
    stand.close(None).await.unwrap();
    let flash2 = upload_firmware(&client, &base, &session, device_id, vec![1, 2, 3]).await;
    let job2_id = flash2["job_id"].as_i64().unwrap() as u64;

    let mut stand = connect_stand(&ws_url, &device_token).await;
    match next_server_message(&mut stand).await.msg {
        Some(pb::server_message::Msg::Job(job)) => assert_eq!(job.job_id, job2_id),
        other => panic!("expected the backlog push, got {other:?}"),
    }
    send_report(&mut stand, job2_id, pb::job_report::Status::JobDone).await;
    let _ = next_server_message(&mut stand).await; // ack
}

#[tokio::test]
async fn ws_ping_is_answered_by_the_library_and_the_socket_survives() {
    let (base, ws_url) = spawn_app().await;
    let client = reqwest::Client::new();
    let (_session, device_token) = register_login_device(&client, &base).await;
    let mut stand = connect_stand(&ws_url, &device_token).await;

    // The app never answers pings itself — tungstenite must do it.
    stand
        .send(WsMessage::Ping(Bytes::from_static(&[1, 2, 3])))
        .await
        .unwrap();
    let pong = tokio::time::timeout(std::time::Duration::from_secs(3), stand.next())
        .await
        .expect("no pong within 3 s");
    match pong.unwrap().unwrap() {
        WsMessage::Pong(payload) => assert_eq!(&payload[..], &[1, 2, 3]),
        other => panic!("expected a pong, got {other:?}"),
    }

    // Control frames must not break the protobuf exchange.
    let mut buf = Vec::new();
    DeviceMessage {
        msg: Some(pb::device_message::Msg::Capabilities(pb::Capabilities {
            protocol_version: 1,
            firmware_version: "test".into(),
            peripherals: vec!["uart0".into()],
        })),
    }
    .encode(&mut buf)
    .unwrap();
    stand.send(WsMessage::Binary(buf.into())).await.unwrap();
    match next_server_message(&mut stand).await.msg {
        Some(pb::server_message::Msg::Ack(ack)) => assert_eq!(ack.for_kind, "capabilities"),
        other => panic!("expected an ack, got {other:?}"),
    }
}

#[tokio::test]
async fn silent_stand_is_disconnected_after_the_idle_timeout() {
    let (base, ws_url) = spawn_app_with_idle(std::time::Duration::from_millis(300)).await;
    let client = reqwest::Client::new();
    let (session, device_token) = register_login_device(&client, &base).await;
    let mut stand = connect_stand(&ws_url, &device_token).await;

    let devices: serde_json::Value = client
        .get(format!("{base}/devices"))
        .header("Authorization", format!("Bearer {session}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(devices[0]["state"], "online");

    // Silence: no pings — the server hangs up and the device goes offline.
    let closed = tokio::time::timeout(std::time::Duration::from_secs(2), stand.next())
        .await
        .expect("idle timeout did not close the socket");
    assert!(closed.is_none() || closed.unwrap().is_err());

    let devices: serde_json::Value = client
        .get(format!("{base}/devices"))
        .header("Authorization", format!("Bearer {session}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(devices[0]["state"], "offline");
}
