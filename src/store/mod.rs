//! The page store: first pages of profiles, kept in Postgres and served
//! from it.

mod flight;
mod heard;
mod hot;
mod judge;
pub mod keys;
mod name;
mod pack;
mod pages;

pub use pack::Page;
pub use pages::{
   Answer,
   Audit,
   FIRST_PAGE_FOR,
   FirstPage,
   GoodFor,
   KeptAnswer,
   LATER_PAGE_FOR,
   LIVE_EVENT_FOR,
   PageStore,
   SEARCH_FIRST_FOR,
   StoredPage,
   database_url,
   posted,
};
