use bmcloud_server::pb::{self, DeviceMessage, ServerMessage};

use futures_util::{SinkExt, StreamExt};

use prost::Message as _;

use serde_json::json;

use sha2::{Digest, Sha256};

use tokio::time::{Duration, interval, sleep};

use tokio_tungstenite::MaybeTlsStream;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

use std::collections::HashMap;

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
        assert!(
            resp.status() == 200 || resp.status() == 201,
            "create device {i} failed"
        );
        let body: serde_json::Value = resp.json().await.unwrap();
        tokens.push(body["token"].as_str().unwrap().to_string());
    }
    println!("создано устройств: {}", tokens.len());

    // 3. Each device is a WSS stand with its own socket
    for (i, token) in tokens.into_iter().enumerate() {
        tokio::spawn(async move {
            loop {
                if let Err(e) = stand(i, &token).await {
                    eprintln!("esp32-sim-{:02}: {e}, reconnect in 3 s", i + 1);
                    sleep(Duration::from_secs(3)).await;
                }
            }
        });
    }

    println!("farm is running: {COUNT} stands on WSS, ping every 5 s");
    println!("open http://localhost:3000 and login {EMAIL} / {PASSWORD}");
    println!("Ctrl+C - to stop");
    tokio::signal::ctrl_c().await.unwrap();
    println!("farm has been stopped");
}

async fn stand(i: usize, token: &str) -> Result<(), String> {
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

    let mut ticker = interval(Duration::from_secs(5));
    ticker.tick().await; // the first tick fires immediately
    // The last pushed job: (id, firmware, self-update flag), collected from transfer chunks.
    let mut job: Option<(u64, pb::Firmware, bool)> = None;
    let mut receiving: Vec<u8> = Vec::new();
    let mut transfer_id: u32 = 0;
    // Open streams: stream_id → peripheral.
    let mut streams: HashMap<u32, String> = HashMap::new();
    loop {
        tokio::select! {
            _ = ticker.tick() => {
                // Liveness: a WS ping; tungstenite on the server answers by itself.
                socket
                    .send(WsMessage::Ping(Vec::new().into()))
                    .await
                    .map_err(|e| e.to_string())?;
                // Fake DUT output: a line per open stream every tick, esp-log style.
                for (&sid, periph) in &streams {
                    let line = format!("\x1b[0;36mesp32-sim-{:02} {periph}: tick\x1b[0m\n", i + 1);
                    send(&mut socket, stream_data(sid, line.into_bytes())).await?;
                }
            }
            frame = socket.next() => {
                let bytes = match frame {
                    Some(Ok(WsMessage::Binary(bytes))) => bytes,
                    Some(Ok(_)) => continue,
                    Some(Err(e)) => return Err(e.to_string()),
                    None => return Err("socket closed".into()),
                };
                match ServerMessage::decode(bytes.as_ref()).ok().and_then(|m| m.msg) {
                    Some(pb::server_message::Msg::Job(push)) => {
                        job = push.firmware.map(|fw| (push.job_id, fw, push.self_update));
                    }
                    Some(pb::server_message::Msg::TransferBegin(t)) => {
                        receiving.clear(); // a new Begin always resets
                        receiving.reserve(t.total_size as usize);
                        transfer_id = t.transfer_id;
                    }
                    Some(pb::server_message::Msg::TransferChunk(c)) => {
                        if c.transfer_id == transfer_id {
                            receiving.extend_from_slice(&c.data);
                            send(&mut socket, DeviceMessage {
                                msg: Some(pb::device_message::Msg::TransferAck(pb::TransferAck {
                                    transfer_id,
                                    received_bytes: receiving.len() as u64,
                                })),
                            })
                            .await?;
                        }
                    }
                    Some(pb::server_message::Msg::TransferEnd(e)) => {
                        if e.transfer_id == transfer_id
                            && let Some((job_id, fw, is_self)) = job.take()
                        {
                            flash(i, &mut socket, job_id, &fw, &receiving, is_self).await?;
                        }
                    }
                    Some(pb::server_message::Msg::StreamOpen(open)) => {
                        println!(
                            "esp32-sim-{:02}: stream {} open on {}",
                            i + 1,
                            open.stream_id,
                            open.peripheral
                        );
                        streams.insert(open.stream_id, open.peripheral.clone());
                    }
                    Some(pb::server_message::Msg::StreamClose(close)) => {
                        if streams.remove(&close.stream_id).is_some() {
                            println!("esp32-sim-{:02}: stream {} closed", i + 1, close.stream_id);
                        }
                    }
                    Some(pb::server_message::Msg::StreamData(data)) => {
                        if let Some(pb::stream_data::Payload::Data(bytes)) = &data.payload
                            && streams.contains_key(&data.stream_id)
                        {
                            println!(
                                "esp32-sim-{:02}: stream {} ← {} bytes: {:?}",
                                i + 1,
                                data.stream_id,
                                bytes.len(),
                                String::from_utf8_lossy(bytes)
                            );
                            // Answer the version query, echo everything else.
                            let reply: Vec<u8> = if String::from_utf8_lossy(bytes).trim() == "version" {
                                format!("version=sim-{}\n", i + 1).into_bytes()
                            } else {
                                bytes.clone()
                            };
                            send(&mut socket, stream_data(data.stream_id, reply)).await?;
                        }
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
    job_id: u64,
    firmware: &pb::Firmware,
    bytes: &[u8],
    is_self: bool,
) -> Result<(), String> {
    let verified =
        bytes.len() as u64 == firmware.size && Sha256::digest(bytes)[..] == firmware.sha256[..];
    let result = if verified {
        report(socket, job_id, pb::job_report::Status::JobFlashing, "").await?;
        sleep(Duration::from_secs(1)).await; // pretend to flash
        let target = if is_self { "itself" } else { "the DUT" };
        println!(
            "esp32-sim-{:02}: job {} flashed {} ({} bytes)",
            i + 1,
            job_id,
            target,
            bytes.len()
        );
        (pb::job_report::Status::JobDone, String::new())
    } else {
        (
            pb::job_report::Status::JobFailed,
            "size or sha256 mismatch".into(),
        )
    };
    report(socket, job_id, result.0, &result.1).await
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

fn stream_data(stream_id: u32, data: Vec<u8>) -> DeviceMessage {
    let timestamp_us = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0);
    DeviceMessage {
        msg: Some(pb::device_message::Msg::StreamData(pb::StreamData {
            stream_id,
            timestamp_us,
            payload: Some(pb::stream_data::Payload::Data(data)),
        })),
    }
}
