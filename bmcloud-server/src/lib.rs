pub mod auth;
pub mod db;
pub mod device_ws;
pub mod devices;
pub mod errors;
pub mod firmwares;
pub mod state;
pub mod streams;
pub mod users;

/// Device-channel protobuf types, generated at build time from
/// ../bmcloud-proto/proto/bmcloud/ (device.proto + streams.proto) — the
/// single contract shared with the stand firmware (nanopb).
pub mod pb {
    include!(concat!(env!("OUT_DIR"), "/bmcloud.rs"));
}

use axum::{
    Router,
    extract::DefaultBodyLimit,
    http::header,
    response::IntoResponse,
    routing::{delete, get, post},
};

use devices::{device_create, device_delete, device_get_state, device_list, device_rename};

use firmwares::{delete_job, list_jobs, upload_firmware_and_create_job};

use streams::{stream_close, stream_open, stream_read, stream_write, stream_ws_connect};

use device_ws::device_ws_connect;

use users::{api_token_create, login, logout, me, register};

use state::AppState;
use tower_http::services::ServeDir;

/// The bmc verb library, served from the cloud itself so a user's CI needs
/// no bmcloud checkout: `curl -fsSL $BMCLOUD_URL/bmc.sh` and source it.
/// Embedded at compile time — the client always matches this server's API.
async fn bmc_lib() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/x-shellscript; charset=utf-8")],
        include_str!("../../bmc/lib.sh"),
    )
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/register", post(register))
        .route("/login", post(login))
        .route("/logout", post(logout))
        .route("/me", get(me))
        .route("/api-token", post(api_token_create))
        .route("/jobs", get(list_jobs))
        .route("/job/{id}", delete(delete_job))
        .route("/devices", get(device_list).post(device_create))
        .route("/device/{id}", delete(device_delete).patch(device_rename))
        .route("/device/{id}/state", get(device_get_state))
        .route("/device/{id}/flash", post(upload_firmware_and_create_job))
        .route("/device/ws", get(device_ws_connect))
        .route("/devices/{id}/streams", post(stream_open))
        .route("/streams/{id}", delete(stream_close))
        .route("/streams/{id}/data", get(stream_read).post(stream_write))
        .route("/streams/{id}/ws", get(stream_ws_connect))
        .route("/bmc.sh", get(bmc_lib))
        .fallback_service(ServeDir::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/static"
        )))
        .layer(DefaultBodyLimit::max(8 * 1024 * 1024))
        .with_state(state)
}
