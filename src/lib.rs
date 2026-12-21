//! claude-subscription-proxy v2: the library behind the binary.
//! The integration tests in `tests/` use this library.
//!
//! Rust concept: the module tree. A module is part of the build only when a
//! file declares it here. `pub` makes a module visible to the other crates
//! and to the tests.

pub mod anthropic;
pub mod auth;
pub mod cli;
pub mod config;
pub mod credentials;
pub mod error;
pub mod matching;
pub mod memory;
pub mod relay;
pub mod routes;
pub mod session;
pub mod shim;
pub mod transcript;
