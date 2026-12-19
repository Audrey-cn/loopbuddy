use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::Serialize;
use std::path::PathBuf;
use thiserror::Error;

use crate::config::Variant;

/// Unified error type for `loopbuddy-core`.
#[derive(Debug, Error)]
pub enum BridgeError {
    #[error("WorkBuddy ({variant}) auth file not found at {path}")]
    AuthNotFound { path: PathBuf, variant: Variant },

    #[error("invalid WorkBuddy auth data: {0}")]
    AuthInvalid(String),

    #[error("failed to decrypt WorkBuddy at-rest credential: {0}")]
    Crypto(String),

    #[error("configuration error: {0}")]
    Config(String),

    #[error("invalid request: {0}")]
    BadRequest(String),

    #[error("unauthorized: {0}")]
    Unauthorized(String),

    #[error("forbidden: {0}")]
    Forbidden(String),

    #[error("upstream HTTP error ({status}): {message}")]
    Upstream { status: u16, message: String },

    #[error("network request failed: {0}")]
    Http(#[from] reqwest::Error),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("JSON serialization/deserialization error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("server error: {0}")]
    Server(String),
}

pub type Result<T> = std::result::Result<T, BridgeError>;

/// OpenAI-compatible JSON error envelope returned by the local HTTP server.
#[derive(Debug, Serialize)]
pub struct OpenAiErrorResponse {
    pub error: OpenAiErrorDetail,
}

#[derive(Debug, Serialize)]
pub struct OpenAiErrorDetail {
    pub message: String,
    #[serde(rename = "type")]
    pub error_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

impl BridgeError {
    pub fn status_code(&self) -> StatusCode {
        match self {
            Self::Unauthorized(_) => StatusCode::UNAUTHORIZED,
            Self::Forbidden(_) => StatusCode::FORBIDDEN,
            Self::BadRequest(_) => StatusCode::BAD_REQUEST,
            Self::AuthNotFound { .. } | Self::AuthInvalid(_) | Self::Crypto(_) => {
                StatusCode::SERVICE_UNAVAILABLE
            }
            Self::Upstream { status, .. } => {
                StatusCode::from_u16(*status).unwrap_or(StatusCode::BAD_GATEWAY)
            }
            Self::Http(_) => StatusCode::BAD_GATEWAY,
            Self::Config(_) | Self::Io(_) | Self::Json(_) | Self::Server(_) => {
                StatusCode::INTERNAL_SERVER_ERROR
            }
        }
    }

    pub fn error_type(&self) -> &'static str {
        match self {
            Self::Unauthorized(_) => "authentication_error",
            Self::Forbidden(_) => "permission_error",
            Self::BadRequest(_) => "invalid_request_error",
            Self::AuthNotFound { .. } | Self::AuthInvalid(_) | Self::Crypto(_) => {
                "workbuddy_auth_error"
            }
            Self::Upstream { .. } | Self::Http(_) => "upstream_error",
            Self::Config(_) | Self::Io(_) | Self::Json(_) | Self::Server(_) => "server_error",
        }
    }

    pub fn error_code(&self) -> Option<&'static str> {
        match self {
            Self::Unauthorized(_) => Some("invalid_api_key"),
            Self::Forbidden(_) => Some("forbidden_origin_or_host"),
            Self::AuthNotFound { .. } => Some("workbuddy_auth_not_found"),
            Self::AuthInvalid(_) => Some("workbuddy_auth_invalid"),
            Self::Crypto(_) => Some("workbuddy_crypto_error"),
            _ => None,
        }
    }
}

impl IntoResponse for BridgeError {
    fn into_response(self) -> Response {
        let status = self.status_code();
        let body = OpenAiErrorResponse {
            error: OpenAiErrorDetail {
                message: self.to_string(),
                error_type: self.error_type().to_string(),
                code: self.error_code().map(str::to_string),
            },
        };
        (status, Json(body)).into_response()
    }
}
