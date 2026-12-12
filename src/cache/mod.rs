//! Persistent disk/database helpers: sharded Postgres user-id directory and
//! local transcoded GIF disk cache.
//!
//! Page caching lives in [`crate::store`] (PostgreSQL `first_pages` and
//! `answers`).

pub mod gif_cache;
pub mod ids;

pub use gif_cache::GifCache;
