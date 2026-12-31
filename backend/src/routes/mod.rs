//! The HTTP handlers, one module per responsibility. `build_router` in
//! main.rs gives each its path.

pub(crate) mod auth;
pub(crate) mod commands;
pub(crate) mod param_encoding;
pub(crate) mod params;
pub(crate) mod prefs;
pub(crate) mod storage;
pub(crate) mod structs;
pub(crate) mod system;
pub(crate) mod targets;
pub(crate) mod telemetry;
