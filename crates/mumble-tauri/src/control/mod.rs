//! Control channel for the Steam Deck plugin. NDJSON on the app's Unix
//! action socket, next to the legacy bare-word actions. Only Linux starts it;
//! it compiles on every Unix so its tests run on macOS too.
#![cfg_attr(
    not(target_os = "linux"),
    allow(dead_code, reason = "only Linux starts the control channel; tests run on every Unix")
)]

pub(crate) mod protocol;
pub(crate) mod server;
pub(crate) mod app;
