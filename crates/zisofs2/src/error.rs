//! Error type. The two failure classes of the specification are kept apart.

use std::fmt;
use std::io;

/// Result type of this crate.
pub type Result<T> = std::result::Result<T, Error>;

/// What went wrong.
#[derive(Debug)]
pub enum Error {
    /// The underlying storage reported an error.
    Io(io::Error),
    /// "The file is not a zisofs2 file for this reader", tests `[N1]` to `[N8]`
    /// of section "Requirements to Readers". Inside an ISO 9660 filesystem such
    /// a file is presented as it is recorded.
    NotZisofs {
        /// Number of the test in the specification, e.g. `"N7"`.
        rule: &'static str,
        /// Explanation for humans.
        msg: String,
    },
    /// "The zisofs2 file is damaged", tests `[D1]` to `[D10]`. Reading fails.
    Damaged {
        /// Number of the test, e.g. `"D6/P1"`.
        rule: &'static str,
        /// Explanation for humans.
        msg: String,
    },
    /// The ISO 9660 filesystem structure is not usable.
    Iso(String),
    /// The request cannot be fulfilled within the rules of the format,
    /// or names something this implementation does not offer.
    Unsupported(String),
}

impl Error {
    pub(crate) fn damaged(rule: &'static str, msg: impl Into<String>) -> Self {
        Error::Damaged {
            rule,
            msg: msg.into(),
        }
    }

    pub(crate) fn not_zisofs(rule: &'static str, msg: impl Into<String>) -> Self {
        Error::NotZisofs {
            rule,
            msg: msg.into(),
        }
    }

    /// The test number of the specification, if the error belongs to one.
    pub fn rule(&self) -> Option<&'static str> {
        match self {
            Error::NotZisofs { rule, .. } | Error::Damaged { rule, .. } => Some(rule),
            _ => None,
        }
    }

    /// True if the error is of class "damaged".
    pub fn is_damaged(&self) -> bool {
        matches!(self, Error::Damaged { .. })
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "I/O error: {e}"),
            Error::NotZisofs { rule, msg } => {
                write!(f, "not a readable zisofs2 file [{rule}]: {msg}")
            }
            Error::Damaged { rule, msg } => write!(f, "damaged zisofs2 file [{rule}]: {msg}"),
            Error::Iso(msg) => write!(f, "ISO 9660 filesystem: {msg}"),
            Error::Unsupported(msg) => write!(f, "{msg}"),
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

impl From<Error> for io::Error {
    fn from(e: Error) -> Self {
        match e {
            Error::Io(e) => e,
            other => io::Error::new(io::ErrorKind::InvalidData, other.to_string()),
        }
    }
}
