use bmcloud_server::pb::{self, DeviceMessage, ServerMessage};

use futures_util::{SinkExt, StreamExt};

use prost::Message as _;

use rand::{RngExt, rng};

use serde_json::json;

use sha2::{Digest, Sha256};

use tokio::time::{Duration, interval, sleep};

use tokio_tungstenite::MaybeTlsStream;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

const EMAIL: &str = "farmer@bmcloud.local";
const PASSWORD: &str = "Farmer1!x";
const COUNT: usize = 10;

fn base() -> String {
    std::env::var("BMCLOUD_URL").unwrap_or_else(|_| "http://localhost:80".into())
}

type Socket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

#[tokio::main]
async fn main() {
    let client = reqwest::Client::new();

    // 1. User with farm: 409 = "already exist" - it's not error
    let resp = client
        .post(format!("{}/register", base()))
        .json(&json!({ "email": EMAIL, "password": PASSWORD }))
        .send()
        .await
        .unwrap();
    match resp.status() {
        reqwest::StatusCode::CREATED | reqwest::StatusCode::CONFLICT => {}
        status => panic!("register failed: {status}"),
    }

    let resp = client
        .post(format!("{}/login", base()))
        .json(&json!({ "email": EMAIL, "password": PASSWORD }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    let session = body["token"].as_str().unwrap().to_string();

    // 2. Create the devices and take its tokens
    let mut tokens = Vec::new();
    for i in 1..=COUNT {
        let resp = client
            .post(format!("{}/devices", base()))
            .header("Authorization", format!("Bearer {session}"))
            .json(&json!({ "name": format!("esp32-sim-{i:02}") }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201, "create device {i} failed");
        let body: serde_json::Value = resp.json().await.unwrap();
        tokens.push(body["token"].as_str().unwrap().to_string());
    }
    println!("создано устройств: {}", tokens.len());

    // 3. Each device is a WSS stand with its own socket
    for (i, token) in tokens.into_iter().enumerate() {
        let client = client.clone();
        tokio::spawn(async move {
            loop {
                if let Err(e) = stand(i, &client, &token).await {
                    eprintln!("esp32-sim-{:02}: {e}, reconnect in 3 s", i + 1);
                    sleep(Duration::from_secs(3)).await;
                }
            }
        });
    }

    println!("farm is running: {COUNT} stands on WSS, heartbeat every 5 s");
    println!("open http://localhost:3000 and login {EMAIL} / {PASSWORD}");
    println!("Ctrl+C - to stop");
    tokio::signal::ctrl_c().await.unwrap();
    println!("farm has been stopped");
}

async fn stand(i: usize, client: &reqwest::Client, token: &str) -> Result<(), String> {
    let mut request = format!("{}/device/ws", base().replacen("http", "ws", 1))
        .into_client_request()
        .map_err(|e| e.to_string())?;
    request
        .headers_mut()
        .insert("Authorization", format!("Bearer {token}").parse().unwrap());
    let (mut socket, _) = tokio_tungstenite::connect_async(request)
        .await
        .map_err(|e| e.to_string())?;

    send(
        &mut socket,
        DeviceMessage {
            msg: Some(pb::device_message::Msg::Capabilities(pb::Capabilities {
                protocol_version: 1,
                firmware_version: format!("sim-{}", i + 1),
                peripherals: vec!["uart0".into(), "rs232_0".into(), "can0".into()],
            })),
        },
    )
    .await?;

    let states = [
        pb::heartbeat::State::Online,
        pb::heartbeat::State::Busy,
        pb::heartbeat::State::Online,
        pb::heartbeat::State::Error,
    ];
    let mut ticker = interval(Duration::from_secs(5));
    ticker.tick().await; // the first tick fires immediately
    loop {
        tokio::select! {
            _ = ticker.tick() => {
                let state = states[rng().random_range(0..states.len())];
                send(&mut socket, DeviceMessage {
                    msg: Some(pb::device_message::Msg::Heartbeat(pb::Heartbeat {
                        state: state as i32,
                    })),
                })
                .await?;
            }
            frame = socket.next() => {
                let bytes = match frame {
                    Some(Ok(WsMessage::Binary(bytes))) => bytes,
                    Some(Ok(_)) => continue,
                    Some(Err(e)) => return Err(e.to_string()),
                    None => return Err("socket closed".into()),
                };
                match ServerMessage::decode(bytes.as_ref()).ok().and_then(|m| m.msg) {
                    Some(pb::server_message::Msg::Job(job)) => {
                        flash(i, &mut socket, client, token, job).await?
                    }
                    Some(pb::server_message::Msg::Error(e)) => {
                        eprintln!("esp32-sim-{:02}: server error: {}", i + 1, e.text)
                    }
                    _ => {}
                }
            }
        }
    }
}

async fn flash(
    i: usize,
    socket: &mut Socket,
    client: &reqwest::Client,
    token: &str,
    job: pb::Job,
) -> Result<(), String> {
    let Some(firmware) = job.firmware else {
        return Ok(()); // a job without firmware is not flashable
    };
    report(socket, job.job_id, pb::job_report::Status::JobFlashing, "").await?;

    // The firmware download is the last REST piece on the device leg.
    let result = match download(client, token, firmware.firmware_id).await {
        Ok(bytes)
            if bytes.len() as u64 == firmware.size
                && Sha256::digest(&bytes)[..] == firmware.sha256[..] =>
        {
            sleep(Duration::from_secs(1)).await; // pretend to flash
            println!(
                "esp32-sim-{:02}: job {} flashed ({} bytes)",
                i + 1,
                job.job_id,
                bytes.len()
            );
            (pb::job_report::Status::JobDone, String::new())
        }
        Ok(_) => (
            pb::job_report::Status::JobFailed,
            "size or sha256 mismatch".into(),
        ),
        Err(e) => (pb::job_report::Status::JobFailed, e),
    };
    report(socket, job.job_id, result.0, &result.1).await
}

async fn download(
    client: &reqwest::Client,
    token: &str,
    firmware_id: u64,
) -> Result<axum::body::Bytes, String> {
    let resp = client
        .get(format!("{}/device/firmware/{firmware_id}", base()))
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("firmware download: {}", resp.status()));
    }
    resp.bytes().await.map_err(|e| e.to_string())
}

async fn report(
    socket: &mut Socket,
    job_id: u64,
    status: pb::job_report::Status,
    error: &str,
) -> Result<(), String> {
    send(
        socket,
        DeviceMessage {
            msg: Some(pb::device_message::Msg::JobReport(pb::JobReport {
                job_id,
                status: status as i32,
                error: error.to_string(),
            })),
        },
    )
    .await
}

async fn send(socket: &mut Socket, msg: DeviceMessage) -> Result<(), String> {
    let mut buf = Vec::new();
    msg.encode(&mut buf).unwrap();
    socket
        .send(WsMessage::Binary(buf.into()))
        .await
        .map_err(|e| e.to_string())
}
