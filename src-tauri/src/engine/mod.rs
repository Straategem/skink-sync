//! Skink Sync engine. Independent of the UI: everything here is plain Rust and unit-tested.

pub mod config;
pub mod filters;
pub mod scan;
pub mod store;
pub mod state;
pub mod sync;
pub mod throttle;
pub mod transfer;
pub mod util;
pub mod verify;
pub mod versions;
mod e2e;
#[cfg(test)]
mod mail_e2e;
