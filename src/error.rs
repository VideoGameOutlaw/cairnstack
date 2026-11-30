//! The single error type used across the crate.

use std::fmt;

/// An error carries a message and the process exit code the CLI should use.
#[derive(Debug, Clone)]
pub struct Error {
    pub msg: String,
    pub code: i32,
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub fn new(msg: impl Into<String>) -> Error {
        Error { msg: msg.into(), code: 128 }
    }
    /// An error that only sets the exit status (message already printed, or none).
    pub fn exit(code: i32) -> Error {
        Error { msg: String::new(), code }
    }
    pub fn with_code(code: i32, msg: impl Into<String>) -> Error {
        Error { msg: msg.into(), code }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.msg)
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Error {
        Error::new(e.to_string())
    }
}

/// Return early with a formatted error.
#[macro_export]
macro_rules! bail {
    ($($t:tt)*) => { return Err($crate::error::Error::new(format!($($t)*))) };
}

/// Build a formatted error value.
#[macro_export]
macro_rules! err {
    ($($t:tt)*) => { $crate::error::Error::new(format!($($t)*)) };
}
