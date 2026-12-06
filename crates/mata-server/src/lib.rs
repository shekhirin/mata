//! The Mata sync server as a library: the binary (`main.rs`) parses flags and serves
//! [`http::router`]; simulations and tests drive the same router in-process.

pub mod accounts;
pub mod admin;
pub mod backup;
pub mod http;
pub mod platform;
pub mod replay;
pub mod telemetry;
pub mod users;
