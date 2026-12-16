//! zisofs2: transparent compression of data files in ISO 9660 filesystems.
//!
//! This crate implements `zisofs2_format.txt`, Revision 2.1, and zisofs
//! version 1.

#![warn(missing_docs)]

pub mod codec;
pub mod error;
pub mod format;
pub mod iso;
pub mod reader;
pub mod source;
pub mod writer;

pub use error::{Error, Result};
pub use format::{Algorithm, Header, Params, Version};
pub use reader::{HeaderCheck, Options, Reader, Report};
pub use source::{FileSource, ReadAt};
pub use writer::{compress, saves_blocks, Summary, WriteOptions};
