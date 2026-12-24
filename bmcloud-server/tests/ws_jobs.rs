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

async fn try_connect(ws_url: &str, token: &str) -> Result<Stand, String> {
    let mut request = ws_url.into_client_request().unwrap();
    request
        .headers_mut()
        .insert("Authorization", format!("Bearer {token}").parse().unwrap());
    tokio_tungstenite::connect_async(request)
        .await
        .map(|(stream, _)| stream)
        .map_err(|e| e.to_string())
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
    self_update: bool,
) -> serde_json::Value {
    let url = format!("{base}/device/{device_id}/flash?name=app.bin");
    let url = if self_update {
        format!("{url}&self_update=true")
    } else {
        url
    };
    let response = client
        .post(url)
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

/// Collects the transfer that follows a Job push: acks every chunk, asserts
/// the chunk order, returns (bytes, sha256 from the Begin frame).
async fn receive_firmware(stand: &mut Stand) -> (Vec<u8>, Vec<u8>) {
    match next_server_message(stand).await.msg {
        Some(pb::server_message::Msg::TransferBegin(t)) => {
            collect_chunks(stand, t.transfer_id, t.sha256, Vec::new()).await
        }
        other => panic!("expected a transfer begin, got {other:?}"),
    }
}

async fn collect_chunks(
    stand: &mut Stand,
    transfer_id: u32,
    sha256: Vec<u8>,
    mut received: Vec<u8>,
) -> (Vec<u8>, Vec<u8>) {
    loop {
        match next_server_message(stand).await.msg {
            Some(pb::server_message::Msg::TransferChunk(c)) => {
                assert_eq!(c.transfer_id, transfer_id);
                assert_eq!(
                    c.offset,
                    received.len() as u64,
                    "chunks must arrive in order"
                );
                received.extend_from_slice(&c.data);
                send_transfer_ack(stand, transfer_id, received.len() as u64).await;
            }
            Some(pb::server_message::Msg::TransferEnd(e)) => {
                assert_eq!(e.transfer_id, transfer_id);
                return (received, sha256);
            }
            other => panic!("expected transfer frames, got {other:?}"),
        }
    }
}

async fn send_transfer_ack(stand: &mut Stand, transfer_id: u32, received_bytes: u64) {
    let mut buf = Vec::new();
    DeviceMessage {
        msg: Some(pb::device_message::Msg::TransferAck(pb::TransferAck {
            transfer_id,
            received_bytes,
        })),
    }
    .encode(&mut buf)
    .unwrap();
    stand.send(WsMessage::Binary(buf.into())).await.unwrap();
}

async fn send_stream_data(stand: &mut Stand, stream_id: u32, data: &[u8]) {
    let mut buf = Vec::new();
    DeviceMessage {
        msg: Some(pb::device_message::Msg::StreamData(pb::StreamData {
            stream_id,
            timestamp_us: 0,
            payload: Some(pb::stream_data::Payload::Data(data.to_vec())),
        })),
    }
    .encode(&mut buf)
    .unwrap();
    stand.send(WsMessage::Binary(buf.into())).await.unwrap();
}

async fn open_stream(
    client: &reqwest::Client,
    base: &str,
    session: &str,
    device_id: i64,
    periph: &str,
    baud: Option<i64>,
) -> i64 {
    let response = client
        .post(format!("{base}/devices/{device_id}/streams"))
        .header("Authorization", format!("Bearer {session}"))
        .json(&json!({ "periph": periph, "baud": baud }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    response.json::<serde_json::Value>().await.unwrap()["stream_id"]
        .as_i64()
        .unwrap()
}

/// The stand's frame is appended asynchronously — poll the read until it lands.
async fn read_chunks(
    client: &reqwest::Client,
    base: &str,
    session: &str,
    stream_id: i64,
) -> serde_json::Value {
    for _ in 0..50 {
        let body: serde_json::Value = client
            .get(format!("{base}/streams/{stream_id}/data"))
            .header("Authorization", format!("Bearer {session}"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if !body["chunks"].as_array().unwrap().is_empty() {
            return body;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("no stream data arrived within 2.5 s");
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
    //    uploads firmware — no polling involved. 300 KB crosses the ack
    //    window, so the tail rides on transfer acks.
    let mut stand = connect_stand(&ws_url, &device_token).await;
    let firmware: Vec<u8> = (0..300 * 1024).map(|i| (i % 251) as u8).collect();
    let flash = upload_firmware(&client, &base, &session, device_id, firmware.clone(), false).await;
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
            assert_eq!(fw.size, 300 * 1024);
            use sha2::Digest as _;
            assert_eq!(&fw.sha256[..], &sha2::Sha256::digest(&firmware)[..]);
        }
        other => panic!("expected a job push, got {other:?}"),
    }

    // 2. The firmware rides the same socket as chunked transfer frames.
    let (bytes, begin_sha) = receive_firmware(&mut stand).await;
    use sha2::Digest as _;
    assert_eq!(bytes, firmware);
    assert_eq!(&begin_sha[..], &sha2::Sha256::digest(&firmware)[..]);

    // 3. FLASHING claims it, DONE finishes it — both acked.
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

    // 4. A job queued while the stand was away rides the reconnect backlog.
    stand.close(None).await.unwrap();
    let flash2 = upload_firmware(&client, &base, &session, device_id, vec![1, 2, 3], false).await;
    let job2_id = flash2["job_id"].as_i64().unwrap() as u64;

    let mut stand = connect_stand(&ws_url, &device_token).await;
    match next_server_message(&mut stand).await.msg {
        Some(pb::server_message::Msg::Job(job)) => assert_eq!(job.job_id, job2_id),
        other => panic!("expected the backlog push, got {other:?}"),
    }
    let (bytes2, _) = receive_firmware(&mut stand).await;
    assert_eq!(bytes2, vec![1, 2, 3]);
    send_report(&mut stand, job2_id, pb::job_report::Status::JobDone).await;
    let _ = next_server_message(&mut stand).await; // ack
}

#[tokio::test]
async fn self_update_job_is_marked_end_to_end() {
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

    let mut stand = connect_stand(&ws_url, &device_token).await;
    let flash = upload_firmware(&client, &base, &session, device_id, vec![5], true).await;
    let job_id = flash["job_id"].as_i64().unwrap() as u64;
    assert_eq!(flash["self_update"], true);

    // the pushed job tells the stand to flash itself
    match next_server_message(&mut stand).await.msg {
        Some(pb::server_message::Msg::Job(job)) => {
            assert_eq!(job.job_id, job_id);
            assert!(job.self_update);
        }
        other => panic!("expected a job push, got {other:?}"),
    }
    let (bytes, _) = receive_firmware(&mut stand).await;
    assert_eq!(bytes, vec![5]);
    send_report(&mut stand, job_id, pb::job_report::Status::JobDone).await;
    let _ = next_server_message(&mut stand).await; // ack

    // and the job list shows the target
    let jobs: serde_json::Value = client
        .get(format!("{base}/jobs"))
        .header("Authorization", format!("Bearer {session}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(jobs[0]["self_update"], true);
}

#[tokio::test]
async fn interrupted_transfer_restarts_from_byte_zero() {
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

    let mut stand = connect_stand(&ws_url, &device_token).await;
    let firmware: Vec<u8> = (0..40 * 1024).map(|i| (i % 199) as u8).collect();
    let flash = upload_firmware(&client, &base, &session, device_id, firmware.clone(), false).await;
    let job_id = flash["job_id"].as_i64().unwrap() as u64;

    match next_server_message(&mut stand).await.msg {
        Some(pb::server_message::Msg::Job(job)) => assert_eq!(job.job_id, job_id),
        other => panic!("expected a job push, got {other:?}"),
    }
    match next_server_message(&mut stand).await.msg {
        Some(pb::server_message::Msg::TransferBegin(t)) => {
            assert_eq!(t.total_size, 40 * 1024)
        }
        other => panic!("expected a transfer begin, got {other:?}"),
    }
    match next_server_message(&mut stand).await.msg {
        // the first chunk arrived; the stand dies without a single ack
        Some(pb::server_message::Msg::TransferChunk(c)) => assert_eq!(c.offset, 0),
        other => panic!("expected the first chunk, got {other:?}"),
    }
    stand.close(None).await.unwrap();

    // No FLASHING was reported → the job is still pending and the whole
    // transfer comes again from byte 0 after the reconnect.
    let mut stand = connect_stand(&ws_url, &device_token).await;
    match next_server_message(&mut stand).await.msg {
        Some(pb::server_message::Msg::Job(job)) => assert_eq!(job.job_id, job_id),
        other => panic!("expected the backlog push, got {other:?}"),
    }
    let (bytes, _) = receive_firmware(&mut stand).await;
    assert_eq!(bytes, firmware);
    send_report(&mut stand, job_id, pb::job_report::Status::JobDone).await;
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

#[tokio::test]
async fn ws_connect_rejects_non_device_tokens() {
    let (base, ws_url) = spawn_app().await;
    let client = reqwest::Client::new();
    let (session, device_token) = register_login_device(&client, &base).await;

    assert!(try_connect(&ws_url, "not-a-real-token").await.is_err());
    assert!(try_connect(&ws_url, &session).await.is_err()); // a session token is not a device token

    // a deleted device's token stops working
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
    client
        .delete(format!("{base}/device/{device_id}"))
        .header("Authorization", format!("Bearer {session}"))
        .send()
        .await
        .unwrap();
    assert!(try_connect(&ws_url, &device_token).await.is_err());
}

#[tokio::test]
async fn streams_ride_the_device_socket() {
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

    let mut stand = connect_stand(&ws_url, &device_token).await;

    // 1. Open: the server configures the peripheral over the socket.
    let sid = open_stream(&client, &base, &session, device_id, "uart0", Some(115200)).await;
    match next_server_message(&mut stand).await.msg {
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

    // 2. Write: bytes toward the DUT as a StreamData frame.
    let response = client
        .post(format!("{base}/streams/{sid}/data"))
        .header("Content-Type", "application/octet-stream")
        .header("Authorization", format!("Bearer {session}"))
        .body("AT+VERSION\n")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    match next_server_message(&mut stand).await.msg {
        Some(pb::server_message::Msg::StreamData(data)) => {
            assert_eq!(data.stream_id, sid as u32);
            match data.payload {
                Some(pb::stream_data::Payload::Data(bytes)) => {
                    assert_eq!(&bytes[..], b"AT+VERSION\n")
                }
                other => panic!("expected byte data, got {other:?}"),
            }
        }
        other => panic!("expected stream data, got {other:?}"),
    }

    // 3. Read: the DUT's answer rides the same socket back into the cursor buffer.
    send_stream_data(&mut stand, sid as u32, b"VERSION=1.2.3\n").await;
    let read = read_chunks(&client, &base, &session, sid).await;
    assert_eq!(read["chunks"][0]["data"], "56455253494f4e3d312e322e330a");
    assert_eq!(read["cursor"], 0);

    // 4. Close: the stand releases the peripheral.
    let response = client
        .delete(format!("{base}/streams/{sid}"))
        .header("Authorization", format!("Bearer {session}"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    match next_server_message(&mut stand).await.msg {
        Some(pb::server_message::Msg::StreamClose(close)) => {
            assert_eq!(close.stream_id, sid as u32)
        }
        other => panic!("expected a stream close, got {other:?}"),
    }

    // 5. A closed stream is gone: write → 404.
    let response = client
        .post(format!("{base}/streams/{sid}/data"))
        .header("Authorization", format!("Bearer {session}"))
        .body("x")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn orphaned_stream_row_is_reported_and_takeoverable() {
    let (base, _ws_url) = spawn_app().await;
    let client = reqwest::Client::new();
    let (session, _device_token) = register_login_device(&client, &base).await;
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

    // opened over REST, never subscribed — an orphaned holder
    let sid = open_stream(&client, &base, &session, device_id, "uart0", None).await;

    let response = client
        .post(format!("{base}/devices/{device_id}/streams"))
        .header("Authorization", format!("Bearer {session}"))
        .json(&json!({ "periph": "uart0" }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(body["error"], "stream already open for this peripheral");
    assert_eq!(body["stream_id"], sid);
    assert_eq!(body["live"], false);

    // the takeover: close the orphan, the peripheral opens again
    let response = client
        .delete(format!("{base}/streams/{sid}"))
        .header("Authorization", format!("Bearer {session}"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let sid2 = open_stream(&client, &base, &session, device_id, "uart0", None).await;
    assert_ne!(sid2, sid);
}

/// Consumer text frames of /streams/{id}/ws, control frames skipped.
async fn next_consumer_frame(ws: &mut Stand) -> serde_json::Value {
    loop {
        let frame = ws.next().await.expect("consumer socket closed").unwrap();
        if let WsMessage::Text(text) = frame {
            return serde_json::from_str(&text).unwrap();
        }
    }
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[tokio::test]
async fn consumer_ws_pushes_writes_and_closes_the_stream() {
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

    let mut stand = connect_stand(&ws_url, &device_token).await;
    let sid = open_stream(&client, &base, &session, device_id, "uart0", None).await;
    match next_server_message(&mut stand).await.msg {
        Some(pb::server_message::Msg::StreamOpen(open)) => {
            assert_eq!(open.stream_id, sid as u32)
        }
        other => panic!("expected a stream open, got {other:?}"),
    }

    let mut request = ws_url
        .replace("/device/ws", &format!("/streams/{sid}/ws"))
        .into_client_request()
        .unwrap();
    request.headers_mut().insert(
        "Authorization",
        format!("Bearer {session}").parse().unwrap(),
    );
    let (mut consumer, _) = tokio_tungstenite::connect_async(request).await.unwrap();

    // The stand's payload is pushed to the consumer the moment it lands.
    send_stream_data(&mut stand, sid as u32, b"BOOT OK\n").await;
    let frame = next_consumer_frame(&mut consumer).await;
    assert_eq!(frame["chunks"][0]["data"], to_hex(b"BOOT OK\n"));
    assert_eq!(frame["cursor"], 0);

    // A consumer write rides to the stand on the same socket.
    consumer
        .send(WsMessage::Text(
            json!({ "data": to_hex(b"AT+VERSION\n") })
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    match next_server_message(&mut stand).await.msg {
        Some(pb::server_message::Msg::StreamData(data)) => match data.payload {
            Some(pb::stream_data::Payload::Data(bytes)) => {
                assert_eq!(&bytes[..], b"AT+VERSION\n")
            }
            other => panic!("expected byte data, got {other:?}"),
        },
        other => panic!("expected stream data, got {other:?}"),
    }

    // The last subscriber detaching closes the stream and frees the peripheral.
    consumer.close(None).await.unwrap();
    match next_server_message(&mut stand).await.msg {
        Some(pb::server_message::Msg::StreamClose(close)) => {
            assert_eq!(close.stream_id, sid as u32)
        }
        other => panic!("expected a stream close, got {other:?}"),
    }

    let response = client
        .get(format!("{base}/streams/{sid}/data"))
        .header("Authorization", format!("Bearer {session}"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let sid2 = open_stream(&client, &base, &session, device_id, "uart0", None).await;
    assert_ne!(sid2, sid); // no zombie busy — the same peripheral opens again
}

#[tokio::test]
async fn writes_fail_and_streams_reopen_across_a_reconnect() {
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

    let mut stand = connect_stand(&ws_url, &device_token).await;
    let sid = open_stream(&client, &base, &session, device_id, "uart0", None).await;
    match next_server_message(&mut stand).await.msg {
        Some(pb::server_message::Msg::StreamOpen(open)) => {
            assert_eq!(open.stream_id, sid as u32);
            assert!(open.config.is_none()); // no baud — no config
        }
        other => panic!("expected a stream open, got {other:?}"),
    }
    stand.close(None).await.unwrap();

    // The stream stays open, but writes need the live socket: 409.
    let response = client
        .post(format!("{base}/streams/{sid}/data"))
        .header("Authorization", format!("Bearer {session}"))
        .body("x")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);

    // Reconnect: the backlog re-opens the stream on the stand.
    let mut stand = connect_stand(&ws_url, &device_token).await;
    match next_server_message(&mut stand).await.msg {
        Some(pb::server_message::Msg::StreamOpen(open)) => {
            assert_eq!(open.stream_id, sid as u32);
            assert_eq!(open.peripheral, "uart0");
        }
        other => panic!("expected the backlog stream open, got {other:?}"),
    }
}
