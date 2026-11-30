//! Cairnstack: a git-compatible version control system with no dependencies.
#![forbid(unsafe_code)]

pub mod cmd;
pub mod config;
pub mod date;
pub mod diff;
pub mod error;
pub mod fsx;
pub mod hash;
pub mod index;
pub mod merge;
pub mod net;
pub mod object;
pub mod objects;
pub mod odb;
pub mod refs;
pub mod reftable;
pub mod regex;
pub mod repo;
pub mod rev;
pub mod walk;
pub mod wt;
pub mod zlib;
