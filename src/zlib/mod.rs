//! zlib streams: RFC 1950 framing over RFC 1951 deflate.

pub mod deflate;
pub mod inflate;

pub use deflate::{compress, gzip, raw_deflate};
pub use inflate::{inflate_prefix, inflate_zlib};
