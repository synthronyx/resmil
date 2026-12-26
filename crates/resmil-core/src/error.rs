use thiserror::Error;

#[derive(Error, Debug)]
pub enum ResmilError {
    #[error("Platform not supported (Linux only)")]
    PlatformNotSupported,

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("SVG Parsing error: {0}")]
    ParseError(String),

    #[error("GPU error: {0}")]
    GpuError(String),

    #[error("FFmpeg error: {0}")]
    FfmpegError(String),

    #[error("No Hardware Acceleration Available")]
    NoHardwareAccel,

    #[error("Feature not enabled: {0}")]
    FeatureNotEnabled(String),

    #[error("Unknown error: {0}")]
    Other(String),
}

// Implement conversion for other error types if needed or stick to `from`
impl From<Box<dyn std::error::Error>> for ResmilError {
    fn from(e: Box<dyn std::error::Error>) -> Self {
        ResmilError::Other(e.to_string())
    }
}

impl From<String> for ResmilError {
    fn from(e: String) -> Self {
        ResmilError::Other(e)
    }
}

pub type Result<T> = std::result::Result<T, ResmilError>;
