use std::fmt;

/// Everything that can go wrong while probing or decoding.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The container or codec has no native support (VP9, AV1, ...).
    #[error("unsupported: {0}")]
    Unsupported(String),
    /// Damaged, truncated or nonsensical data.
    #[error("invalid data: {0}")]
    Invalid(String),
    /// The decoder panicked; the panic was contained.
    #[error("decoder panicked: {0}")]
    Panic(String),
    /// Decoding worked but no usable picture came out.
    #[error("no frame decoded")]
    NoFrame,
    #[error("cancelled")]
    Cancelled,
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

impl Error {
    pub(crate) fn invalid(msg: impl fmt::Display) -> Self {
        Self::Invalid(msg.to_string())
    }
    pub(crate) fn unsupported(msg: impl fmt::Display) -> Self {
        Self::Unsupported(msg.to_string())
    }
    /// No native decoder or reader for this input.
    pub fn is_unsupported(&self) -> bool {
        matches!(self, Self::Unsupported(_))
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// Run `f`, turning a panic into [`Error::Panic`]. Every call into a
/// decoder goes through this, so a bad bitstream can never take a
/// recording or the GUI down with it.
pub(crate) fn guard<T>(f: impl FnOnce() -> Result<T>) -> Result<T> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(r) => r,
        Err(payload) => {
            let msg = payload
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "unknown panic".into());
            tracing::warn!(target: "sm_decode", "decoder panic contained: {msg}");
            Err(Error::Panic(msg))
        }
    }
}
