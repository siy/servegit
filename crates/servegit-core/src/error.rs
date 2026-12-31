use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    InvalidInput,
    Unauthenticated,
    Forbidden,
    NotFound,
    RequestTimeout,
    Conflict,
    IdempotencyKeyConflict,
    IdempotencyInProgress,
    QuotaExceeded,
    GitError,
    Internal,
}

impl ErrorCode {
    pub fn http_status(self) -> u16 {
        match self {
            Self::InvalidInput => 400,
            Self::Unauthenticated => 401,
            Self::Forbidden => 403,
            Self::NotFound => 404,
            Self::RequestTimeout => 408,
            Self::Conflict | Self::IdempotencyKeyConflict | Self::IdempotencyInProgress => 409,
            Self::QuotaExceeded => 429,
            Self::GitError | Self::Internal => 500,
        }
    }

    /// Deterministic CLI exit codes for agent/script consumers.
    pub fn cli_exit_code(self) -> i32 {
        match self {
            Self::InvalidInput => 2,
            Self::Unauthenticated | Self::Forbidden => 3,
            Self::NotFound => 4,
            Self::Conflict | Self::IdempotencyKeyConflict | Self::IdempotencyInProgress => 5,
            Self::QuotaExceeded => 6,
            Self::RequestTimeout | Self::GitError | Self::Internal => 1,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiErrorBody {
    pub code: ErrorCode,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiErrorEnvelope {
    pub error: ApiErrorBody,
}

impl ApiErrorEnvelope {
    pub fn new(code: ErrorCode, message: impl Into<String>, details: Option<Value>) -> Self {
        Self {
            error: ApiErrorBody {
                code,
                message: message.into(),
                details,
            },
        }
    }
}
