// Copyright 2024 foundationdb-rs developers
//
// Licensed under the Apache License, Version 2.0, <LICENSE-APACHE or
// http://apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. This file may not be
// copied, modified, or distributed except according to those terms.

//! Error types for the multimap

use crate::tuple::PackError;
use crate::{FdbBindingError, FdbError, RetryableError};
use std::fmt;

/// Multimap specific errors
#[derive(Debug)]
pub enum MultimapError {
    /// Database error
    Fdb(FdbError),
    /// Retry loop error
    Binding(FdbBindingError),
    /// A stored key does not decode as a value of the expected type
    PackError(PackError),
    /// A stored count is not a positive little-endian integer of at most 8 bytes
    InvalidCount(Vec<u8>),
}

impl fmt::Display for MultimapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Fdb(e) => write!(f, "Database error: {e}"),
            Self::Binding(e) => write!(f, "Retry loop error: {e}"),
            Self::PackError(e) => write!(f, "Pack error: {e:?}"),
            Self::InvalidCount(bytes) => write!(f, "Invalid multimap count: {bytes:?}"),
        }
    }
}

impl std::error::Error for MultimapError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Fdb(e) => Some(e),
            Self::Binding(e) => Some(e),
            Self::PackError(e) => Some(e),
            Self::InvalidCount(_) => None,
        }
    }
}

impl From<FdbError> for MultimapError {
    fn from(error: FdbError) -> Self {
        Self::Fdb(error)
    }
}

impl From<FdbBindingError> for MultimapError {
    fn from(error: FdbBindingError) -> Self {
        Self::Binding(error)
    }
}

impl From<PackError> for MultimapError {
    fn from(error: PackError) -> Self {
        Self::PackError(error)
    }
}

/// The `source()` chain exposes the wrapped `FdbError`, so the default
/// `retry_decision` makes this error retry-transparent in `db.run`.
impl RetryableError for MultimapError {}

/// Result type for multimap operations
pub type Result<T> = std::result::Result<T, MultimapError>;
