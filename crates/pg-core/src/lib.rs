//! Shared types and pure logic for poolgate.
//!
//! Nothing here does IO or reads a clock: callers pass `now`. Two time units are
//! used and the field name says which: `*_at` and `now` are unix seconds, `*_ms`
//! is unix milliseconds.

pub mod api;
pub mod body;
pub mod glob;
pub mod keys;
pub mod model;
pub mod pool;
pub mod quota;
pub mod refusal;
pub mod spend;
pub mod sse;

pub use model::*;
