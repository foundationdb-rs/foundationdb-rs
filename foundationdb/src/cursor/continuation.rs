// Copyright 2026 foundationdb-rs developers, https://github.com/foundationdb-rs/foundationdb-rs/graphs/contributors
//
// Licensed under the Apache License, Version 2.0, <LICENSE-APACHE or
// http://apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. This file may not be
// copied, modified, or distributed except according to those terms.

//! Continuations: where a cursor resumes, and how that is persisted.

use std::fmt;

use foundationdb_tuple::Bytes;

use crate::FdbBindingError;

/// Version byte leading every serialized continuation.
const FORMAT_VERSION: u8 = 1;
const TAG_START: u8 = 0;
const TAG_AT: u8 = 1;
const TAG_END: u8 = 2;

/// Where a cursor resumes.
///
/// A continuation restarts *a new cursor of the same kind, built with the same
/// parameters*, immediately after the item it came with. It is only meaningful
/// for such a cursor: resuming a key-value cursor with the continuation of a
/// cursor over another range, or in the other direction, is a logic error that
/// is only partially detected.
///
/// [`Start`](Self::Start) and [`End`](Self::End) are distinct: the first means
/// "nothing consumed yet", the second "nothing left". A cursor built from
/// [`End`](Self::End) stops at once with
/// [`SourceExhausted`](super::NoNextReason::SourceExhausted).
///
/// Persist it with [`to_bytes`](Self::to_bytes) and read it back with
/// [`from_bytes`](Self::from_bytes). The bytes are opaque: for a key-value
/// cursor they hold the last key *without* the prefix the range bounds share
/// (typically the subspace), so the token does not leak it.
#[derive(Clone, PartialEq, Eq, Hash, Default)]
pub enum Continuation {
    /// Nothing consumed yet.
    #[default]
    Start,
    /// Resume right after the position these opaque bytes describe.
    At(Vec<u8>),
    /// Nothing left: the source is exhausted.
    End,
}

impl fmt::Debug for Continuation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Continuation::Start => write!(f, "Start"),
            Continuation::At(bytes) => {
                write!(f, "At(")?;
                for b in bytes {
                    write!(f, "{b:02x}")?;
                }
                write!(f, ")")
            }
            Continuation::End => write!(f, "End"),
        }
    }
}

impl Continuation {
    /// `true` for [`Continuation::End`].
    pub fn is_end(&self) -> bool {
        matches!(self, Continuation::End)
    }

    /// `true` for [`Continuation::Start`].
    pub fn is_start(&self) -> bool {
        matches!(self, Continuation::Start)
    }

    /// The opaque position, `None` for [`Start`](Self::Start) and
    /// [`End`](Self::End).
    pub fn position(&self) -> Option<&[u8]> {
        match self {
            Continuation::At(bytes) => Some(bytes),
            _ => None,
        }
    }

    /// Serializes the continuation, with a leading format version byte.
    pub fn to_bytes(&self) -> Vec<u8> {
        match self {
            Continuation::Start => vec![FORMAT_VERSION, TAG_START],
            Continuation::End => vec![FORMAT_VERSION, TAG_END],
            Continuation::At(position) => {
                let mut out = Vec::with_capacity(position.len() + 2);
                out.push(FORMAT_VERSION);
                out.push(TAG_AT);
                out.extend_from_slice(position);
                out
            }
        }
    }

    /// Reads back bytes written by [`to_bytes`](Self::to_bytes).
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, ContinuationError> {
        match bytes {
            [FORMAT_VERSION, TAG_START] => Ok(Continuation::Start),
            [FORMAT_VERSION, TAG_END] => Ok(Continuation::End),
            [FORMAT_VERSION, TAG_AT, position @ ..] => Ok(Continuation::At(position.to_vec())),
            [version, ..] if *version != FORMAT_VERSION => Err(ContinuationError::new(format!(
                "unsupported continuation format version {version}"
            ))),
            _ => Err(ContinuationError::new("malformed continuation")),
        }
    }

    /// Packs the continuations of children cursors into one position.
    ///
    /// Used by the combinators that carry one continuation per child: the
    /// children are encoded with the tuple layer, as a tuple of byte strings.
    pub(crate) fn nest(children: &[&Continuation]) -> Continuation {
        let parts: Vec<Bytes<'static>> = children
            .iter()
            .map(|child| Bytes::from(child.to_bytes()))
            .collect();
        Continuation::At(foundationdb_tuple::pack(&parts))
    }

    /// Unpacks the `expected` children continuations of a nested continuation.
    ///
    /// [`Start`](Self::Start) unpacks to `expected` starts.
    pub(crate) fn unnest(&self, expected: usize) -> Result<Vec<Continuation>, ContinuationError> {
        match self {
            Continuation::Start => Ok(vec![Continuation::Start; expected]),
            Continuation::End => Ok(vec![Continuation::End; expected]),
            Continuation::At(position) => {
                let parts: Vec<Bytes> = foundationdb_tuple::unpack(position)
                    .map_err(|e| ContinuationError::new(format!("malformed nesting: {e}")))?;
                if parts.len() != expected {
                    return Err(ContinuationError::new(format!(
                        "expected {expected} nested continuations, found {}",
                        parts.len()
                    )));
                }
                parts
                    .iter()
                    .map(|part| Continuation::from_bytes(part))
                    .collect()
            }
        }
    }
}

/// A continuation could not be decoded or does not belong to this cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContinuationError {
    message: String,
}

impl ContinuationError {
    pub(crate) fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for ContinuationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid continuation: {}", self.message)
    }
}

impl std::error::Error for ContinuationError {}

impl From<ContinuationError> for FdbBindingError {
    fn from(e: ContinuationError) -> Self {
        FdbBindingError::CustomError(Box::new(e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips() {
        for c in [
            Continuation::Start,
            Continuation::End,
            Continuation::At(vec![]),
            Continuation::At(vec![0, 1, 0xff]),
        ] {
            assert_eq!(Continuation::from_bytes(&c.to_bytes()).unwrap(), c);
        }
    }

    #[test]
    fn rejects_garbage() {
        assert!(Continuation::from_bytes(&[]).is_err());
        assert!(Continuation::from_bytes(&[FORMAT_VERSION]).is_err());
        assert!(Continuation::from_bytes(&[FORMAT_VERSION, 9]).is_err());
        assert!(Continuation::from_bytes(&[42, TAG_START]).is_err());
    }

    #[test]
    fn nests_children() {
        let a = Continuation::At(vec![0, 0xff, 0]);
        let b = Continuation::End;
        let c = Continuation::Start;
        let nested = Continuation::nest(&[&a, &b, &c]);
        assert_eq!(nested.unnest(3).unwrap(), vec![a, b, c]);
        assert!(nested.unnest(2).is_err());
        assert_eq!(
            Continuation::Start.unnest(2).unwrap(),
            vec![Continuation::Start, Continuation::Start]
        );
    }
}
