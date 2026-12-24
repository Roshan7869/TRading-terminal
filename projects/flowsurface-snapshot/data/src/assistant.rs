//! Research assistant: finds passages in the user's own files and, when a key
//! is set, asks Claude to answer from them with citations.
//!
//! The assistant can only read. It is given no tools, so it cannot place,
//! change or cancel an order.

pub mod claude;
pub mod knowledge;
