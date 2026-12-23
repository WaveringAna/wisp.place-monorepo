//! Pure wisp.place logic, free of I/O so it can be tested exhaustively.
//! Network and filesystem effects live in the CLI and services. Functions here take
//! data (or small fetch callbacks) and return data.

pub mod address;
pub mod blob;
pub mod cas;
pub mod constants;
pub mod convert;
pub mod html;
pub mod identity;
pub mod ignore;
mod mime_table;
pub mod pages;
pub mod path;
pub mod record;
pub mod redirects;
pub mod scopes;
pub mod split;
pub mod subfs;
pub mod tree;
