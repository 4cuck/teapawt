//! Sharded Postgres user-id directory and cache recovery.
//!
//! Page caching lives in [`crate::store`] (PostgreSQL `first_pages` and
//! `answers`).

pub mod ids;
pub mod repair;
