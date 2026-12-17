//! Only disposable cache data belongs here. A bad value and an unreadable
//! PostgreSQL page are different failures: DELETE itself needs a readable
//! heap, index and (for large bodies) TOAST table.

mod blocks;
#[cfg(test)] pub(in crate::cache) mod tests;
mod worker;

pub use blocks::{
   Cache,
   Probe,
   id_block,
};
#[cfg(test)] pub use tests::damaged_body;
pub use worker::{
   Repairs,
   describe,
};
