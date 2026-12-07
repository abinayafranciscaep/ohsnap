//! One error type for the whole crate, with a mapping to POSIX errno values
//! so the FUSE layer can answer the kernel correctly.

use std::fmt;
use std::io;

#[derive(Debug)]
pub enum Error {
    /// An operating-system I/O error.
    Io(io::Error),
    /// Data on disk does not match its hash, or a structure failed to decode.
    Corrupt(String),
    NotFound(String),
    AlreadyExists(String),
    NotADirectory(String),
    IsADirectory(String),
    DirectoryNotEmpty(String),
    InvalidArgument(String),
    /// The store's on-disk format can't be used by this operation.
    Format(String),
    /// Another process holds the store lock (it is probably mounted).
    Busy(String),
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    /// The errno the kernel should see for this error.
    pub fn errno(&self) -> i32 {
        match self {
            Error::Io(e) => e.raw_os_error().unwrap_or(5), // EIO
            Error::Corrupt(_) => 5,                        // EIO
            Error::NotFound(_) => 2,                       // ENOENT
            Error::AlreadyExists(_) => 17,                 // EEXIST
            Error::NotADirectory(_) => 20,                 // ENOTDIR
            Error::IsADirectory(_) => 21,                  // EISDIR
            Error::DirectoryNotEmpty(_) => 39,             // ENOTEMPTY (Linux)
            Error::InvalidArgument(_) => 22,               // EINVAL
            Error::Format(_) => 5,
            Error::Busy(_) => 16, // EBUSY
        }
    }

    pub fn corrupt(msg: impl Into<String>) -> Self {
        Error::Corrupt(msg.into())
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "I/O error: {e}"),
            Error::Corrupt(m) => write!(f, "corruption detected: {m}"),
            Error::NotFound(m) => write!(f, "not found: {m}"),
            Error::AlreadyExists(m) => write!(f, "already exists: {m}"),
            Error::NotADirectory(m) => write!(f, "not a directory: {m}"),
            Error::IsADirectory(m) => write!(f, "is a directory: {m}"),
            Error::DirectoryNotEmpty(m) => write!(f, "directory not empty: {m}"),
            Error::InvalidArgument(m) => write!(f, "invalid argument: {m}"),
            Error::Format(m) => write!(f, "format error: {m}"),
            Error::Busy(m) => write!(f, "busy: {m}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}
