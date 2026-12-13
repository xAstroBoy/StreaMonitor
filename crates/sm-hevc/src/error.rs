//! Error type.

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// Malformed or out-of-range bitstream data.
    Invalid(&'static str),
    /// A legal feature this decoder does not implement.
    Unsupported(&'static str),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Invalid(m) => write!(f, "invalid HEVC data: {m}"),
            Error::Unsupported(m) => write!(f, "unsupported HEVC feature: {m}"),
        }
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;

#[inline]
pub(crate) fn invalid<T>(m: &'static str) -> Result<T> {
    Err(Error::Invalid(m))
}
