use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};

use serde::Serialize;

#[derive(Debug, PartialEq)]
pub enum AppError {
    NotFound,
    InvalidEmail,
    EmailTaken,
    WeakPassword,
    PasswordNoDigit,
    PasswordNoLetter,
    PasswordNoUpperCase,
    PasswordNoLowerCase,
    PasswordNoPunctuation,
    PasswordHasNonAscii,
    InvalidCredentials,
    Unauthorized,
    Database,
    InvalidDeviceName,
    InvalidFirmwareName,
    InvalidPeripheralName,
    InvalidBaud,
    StreamBusy { stream_id: i64, live: bool },
    DeviceOffline,
}

#[derive(Debug, Serialize)]
pub struct ErrorResponse {
    pub error: String,
}

impl From<rusqlite::Error> for AppError {
    fn from(e: rusqlite::Error) -> Self {
        eprintln!("database error: {e}");
        AppError::Database
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        // The busy 409 carries the holder: an orphaned row (live = false)
        // can be taken over — closed and opened again by the owner.
        if let AppError::StreamBusy { stream_id, live } = self {
            return (
                StatusCode::CONFLICT,
                Json(serde_json::json!({
                    "error": "stream already open for this peripheral",
                    "stream_id": stream_id,
                    "live": live,
                })),
            )
                .into_response();
        }

        let (status, message) = match self {
            AppError::NotFound => (StatusCode::NOT_FOUND, "not found"),
            AppError::InvalidEmail => (StatusCode::BAD_REQUEST, "invalid email"),
            AppError::EmailTaken => (StatusCode::CONFLICT, "email is already taken"),
            AppError::WeakPassword => (
                StatusCode::BAD_REQUEST,
                "password must be at least 8 characters",
            ),
            AppError::PasswordNoDigit => (StatusCode::BAD_REQUEST, "password must contain a digit"),
            AppError::PasswordNoLetter => {
                (StatusCode::BAD_REQUEST, "password must contain a letter")
            }
            AppError::PasswordNoUpperCase => (
                StatusCode::BAD_REQUEST,
                "password must contain an uppercase letter",
            ),
            AppError::PasswordNoLowerCase => (
                StatusCode::BAD_REQUEST,
                "password must contain a lowercase letter",
            ),
            AppError::PasswordNoPunctuation => (
                StatusCode::BAD_REQUEST,
                "password must contain a punctuation",
            ),
            AppError::PasswordHasNonAscii => (
                StatusCode::BAD_REQUEST,
                "password must contain only ASCII characters",
            ),
            AppError::InvalidCredentials => (StatusCode::UNAUTHORIZED, "invalid email or password"),
            AppError::Unauthorized => (StatusCode::UNAUTHORIZED, "missing or invalid token"),
            AppError::Database => (StatusCode::INTERNAL_SERVER_ERROR, "internal server error"),
            AppError::InvalidDeviceName => (StatusCode::BAD_REQUEST, "invalid device name"),
            AppError::InvalidFirmwareName => (StatusCode::BAD_REQUEST, "invalid firmware name"),
            AppError::InvalidPeripheralName => (StatusCode::BAD_REQUEST, "invalid peripheral name"),
            AppError::InvalidBaud => (StatusCode::BAD_REQUEST, "invalid baud"),
            AppError::DeviceOffline => (StatusCode::CONFLICT, "device offline or not keeping up"),
            AppError::StreamBusy { .. } => unreachable!("answered with its own body above"),
        };

        (
            status,
            Json(ErrorResponse {
                error: message.to_string(),
            }),
        )
            .into_response()
    }
}
