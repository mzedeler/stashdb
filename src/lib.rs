//! An HTTP data store: `PUT` something to a path and `GET` exactly the same thing back.

pub mod coding;
pub mod condition;
pub mod config;
pub mod digest;
mod disk;
pub mod object;
pub mod raft;
pub mod server;
pub mod snapshot;
pub mod store;
pub mod target;
pub mod upload;
