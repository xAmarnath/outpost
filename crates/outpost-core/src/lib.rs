//! Shared Outpost contracts. Native interfaces and services use the same validation.
pub mod error;
pub mod fs;
pub mod models;
pub mod pairing;
pub mod revision;
pub mod validation;

pub type Result<T> = std::result::Result<T, error::Error>;
