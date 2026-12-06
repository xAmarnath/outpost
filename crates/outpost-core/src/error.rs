use thiserror::Error;

#[derive(Debug, Error)]
pub enum Error {
    #[error("{0}")]
    InvalidInput(String),
    #[error("{0}")]
    Conflict(String),
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    TooLarge(String),
    #[error("{0}")]
    Unsupported(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error("{0}")]
    Internal(String),
}

impl Error {
    pub fn status_code(&self) -> u16 {
        match self {
            Self::InvalidInput(_) | Self::Json(_) => 400,
            Self::Conflict(_) => 409,
            Self::NotFound(_) => 404,
            Self::TooLarge(_) => 413,
            Self::Unsupported(_) => 415,
            Self::Io(e) if e.kind() == std::io::ErrorKind::NotFound => 404,
            Self::Io(e) if e.kind() == std::io::ErrorKind::AlreadyExists => 409,
            Self::Io(e) if e.kind() == std::io::ErrorKind::PermissionDenied => 403,
            Self::Io(_) | Self::Internal(_) => 500,
        }
    }
}
