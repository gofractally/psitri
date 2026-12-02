//! The engines behind the public interface (C++ `psitri/engines/`). An engine
//! is a compile-time choice; there is no run-time registry.
//!
//! * [`big`]: the Large Engine, `psitri::big_engine` (`sal_art_ref`).
//!
//! The Small Engine (`psitri/engines/small.hpp`, `start_ref`) is not ported.
pub mod big;
mod owned_session;
