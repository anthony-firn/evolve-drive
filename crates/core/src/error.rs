use std::fmt;

/// One error type for the whole core. The message never contains key material.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error(pub String);

pub type Result<T> = std::result::Result<T, Error>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Error {}

pub fn err<T>(msg: &str) -> Result<T> {
    Err(Error(msg.to_string()))
}
impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        Error(format!("json: {e}"))
    }
}
impl From<loro::LoroError> for Error {
    fn from(e: loro::LoroError) -> Self {
        Error(format!("crdt: {e}"))
    }
}
