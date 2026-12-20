//! Session runtime shared by dx frontends.
//!
//! Frontends and the CLI reach typed session operations through this crate. It
//! stays independent of terminals and the dx binary.

pub mod swarm;
