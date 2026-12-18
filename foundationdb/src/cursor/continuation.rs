// Copyright 2026 foundationdb-rs developers, https://github.com/foundationdb-rs/foundationdb-rs/graphs/contributors
//
// Licensed under the Apache License, Version 2.0, <LICENSE-APACHE or
// http://apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. This file may not be
// copied, modified, or distributed except according to those terms.

//! Continuations: where a cursor resumes, and how that is persisted.
//!
//! Like serde separates a data model from its formats, a [`Continuation`] is a
//! structured value (a tree whose leaves are key positions) and turning it
//! into bytes is the job of a [`ContinuationCodec`]. Cursors only build and read
//! the tree; [`DefaultCodec`] is used by [`Continuation::to_bytes`] and
//! [`Continuation::from_bytes`], and any other codec can be plugged in where a
//! token is written or read: a protobuf layout, a URL-safe text encoding, a
//! wrapper that signs the token or binds it to a query.

use std::fmt;

use foundationdb_tuple::{Bytes, Element};

use crate::FdbBindingError;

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
/// The value is structured: a [`KeyValueCursor`](super::KeyValueCursor) produces
/// [`At`](Self::At), the combinators that carry one position per child
/// ([`FlatMap`](super::FlatMap), [`Concat`](super::Concat),
/// [`Union`](super::Union), [`Intersection`](super::Intersection)) produce
/// [`Nested`](Self::Nested). Turn it into a token with a [`ContinuationCodec`].
#[derive(Clone, PartialEq, Eq, Hash, Default)]
pub enum Continuation {
    /// Nothing consumed yet.
    #[default]
    Start,
    /// Resume right after this key position. For a key-value cursor, the last
    /// key it returned *without* the prefix both range bounds share (typically
    /// the subspace), so a token does not leak it.
    At(Vec<u8>),
    /// One continuation per child of a combinator, in the order of its
    /// children.
    Nested(Vec<Continuation>),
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
            Continuation::Nested(children) => f.debug_tuple("Nested").field(children).finish(),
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

    /// The key position of an [`At`](Self::At), `None` otherwise.
    pub fn position(&self) -> Option<&[u8]> {
        match self {
            Continuation::At(bytes) => Some(bytes),
            _ => None,
        }
    }

    /// Encodes with the [`DefaultCodec`].
    pub fn to_bytes(&self) -> Vec<u8> {
        DefaultCodec.encode(self)
    }

    /// Decodes bytes written by [`to_bytes`](Self::to_bytes), with the
    /// [`DefaultCodec`].
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, ContinuationError> {
        DefaultCodec.decode(bytes)
    }

    /// The continuation of a combinator from those of its children.
    pub(crate) fn nest(children: &[&Continuation]) -> Continuation {
        Continuation::Nested(children.iter().map(|c| (*c).clone()).collect())
    }

    /// The `expected` children continuations of a combinator continuation.
    ///
    /// [`Start`](Self::Start) and [`End`](Self::End) unpack to as many starts
    /// or ends.
    pub(crate) fn unnest(&self, expected: usize) -> Result<Vec<Continuation>, ContinuationError> {
        match self {
            Continuation::Start => Ok(vec![Continuation::Start; expected]),
            Continuation::End => Ok(vec![Continuation::End; expected]),
            Continuation::Nested(children) if children.len() == expected => Ok(children.clone()),
            Continuation::Nested(children) => Err(ContinuationError::new(format!(
                "expected {expected} nested continuations, found {}",
                children.len()
            ))),
            Continuation::At(_) => Err(ContinuationError::new(
                "expected a nested continuation, found a key position",
            )),
        }
    }
}

/// Turns a [`Continuation`] into a token and back.
///
/// Implement it to choose the format of the tokens you persist or hand to
/// clients. The cursors never encode anything themselves, so a codec only
/// matters where a token leaves or enters your code: decode it before building
/// the cursor, encode the continuation of the last result or of a
/// [`Page`](super::Page).
///
/// Wrapping [`DefaultCodec`] is the usual way to add something around it, for
/// instance to bind a token to the query that produced it, which the Record
/// Layer core does not check:
///
/// ```
/// use foundationdb::cursor::{Continuation, ContinuationCodec, ContinuationError, DefaultCodec};
///
/// /// Refuses tokens produced by another query.
/// struct QueryBound {
///     query_id: u64,
/// }
///
/// impl ContinuationCodec for QueryBound {
///     type Error = ContinuationError;
///
///     fn encode(&self, continuation: &Continuation) -> Vec<u8> {
///         let mut token = self.query_id.to_be_bytes().to_vec();
///         token.extend(DefaultCodec.encode(continuation));
///         token
///     }
///
///     fn decode(&self, token: &[u8]) -> Result<Continuation, ContinuationError> {
///         match token.split_at_checked(8) {
///             Some((id, rest)) if id == self.query_id.to_be_bytes() => DefaultCodec.decode(rest),
///             _ => Err(ContinuationError::new("token of another query")),
///         }
///     }
/// }
///
/// let codec = QueryBound { query_id: 42 };
/// let token = codec.encode(&Continuation::At(b"key".to_vec()));
/// assert_eq!(codec.decode(&token).unwrap(), Continuation::At(b"key".to_vec()));
/// assert!(QueryBound { query_id: 7 }.decode(&token).is_err());
/// ```
pub trait ContinuationCodec {
    /// Why a token could not be decoded.
    type Error: std::error::Error + Send + Sync + 'static;

    /// Encodes a continuation into a token.
    fn encode(&self, continuation: &Continuation) -> Vec<u8>;

    /// Decodes a token written by [`encode`](Self::encode).
    fn decode(&self, token: &[u8]) -> Result<Continuation, Self::Error>;
}

impl<C: ContinuationCodec + ?Sized> ContinuationCodec for &C {
    type Error = C::Error;

    fn encode(&self, continuation: &Continuation) -> Vec<u8> {
        (**self).encode(continuation)
    }

    fn decode(&self, token: &[u8]) -> Result<Continuation, Self::Error> {
        (**self).decode(token)
    }
}

/// The codec of [`Continuation::to_bytes`]: the continuation packed with the
/// tuple layer.
///
/// A token is the tuple `(version, node)`, where a node is itself a tuple:
/// `(0,)` for [`Start`](Continuation::Start), `(1, position)` for
/// [`At`](Continuation::At) (the position as a byte string), `(2,)` for
/// [`End`](Continuation::End), and `(3, (child, ...))` for
/// [`Nested`](Continuation::Nested). Any tuple decoder can read a token, and
/// the version leaves room for another layout later.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DefaultCodec;

impl DefaultCodec {
    /// The version, first element of every token.
    const FORMAT_VERSION: i64 = 1;
    const TAG_START: i64 = 0;
    const TAG_AT: i64 = 1;
    const TAG_END: i64 = 2;
    const TAG_NESTED: i64 = 3;

    fn to_element(continuation: &Continuation) -> Element<'_> {
        let fields = match continuation {
            Continuation::Start => vec![Element::Int(Self::TAG_START)],
            Continuation::End => vec![Element::Int(Self::TAG_END)],
            Continuation::At(position) => vec![
                Element::Int(Self::TAG_AT),
                Element::Bytes(Bytes::from(position.as_slice())),
            ],
            Continuation::Nested(children) => vec![
                Element::Int(Self::TAG_NESTED),
                Element::Tuple(children.iter().map(Self::to_element).collect()),
            ],
        };
        Element::Tuple(fields)
    }

    fn from_element(element: &Element) -> Result<Continuation, ContinuationError> {
        let malformed = || ContinuationError::new("malformed continuation");
        let fields = element.as_tuple().ok_or_else(malformed)?;
        let (tag, payload) = fields.split_first().ok_or_else(malformed)?;
        match (tag.as_i64(), payload) {
            (Some(Self::TAG_START), []) => Ok(Continuation::Start),
            (Some(Self::TAG_END), []) => Ok(Continuation::End),
            (Some(Self::TAG_AT), [position]) => Ok(Continuation::At(
                position.as_bytes().ok_or_else(malformed)?.to_vec(),
            )),
            (Some(Self::TAG_NESTED), [children]) => children
                .as_tuple()
                .ok_or_else(malformed)?
                .iter()
                .map(Self::from_element)
                .collect::<Result<_, _>>()
                .map(Continuation::Nested),
            _ => Err(malformed()),
        }
    }
}

impl ContinuationCodec for DefaultCodec {
    type Error = ContinuationError;

    fn encode(&self, continuation: &Continuation) -> Vec<u8> {
        foundationdb_tuple::pack(&(Self::FORMAT_VERSION, Self::to_element(continuation)))
    }

    fn decode(&self, token: &[u8]) -> Result<Continuation, ContinuationError> {
        let (version, node): (i64, Element) = foundationdb_tuple::unpack(token)
            .map_err(|e| ContinuationError::new(format!("malformed continuation: {e}")))?;
        if version != Self::FORMAT_VERSION {
            return Err(ContinuationError::new(format!(
                "unsupported continuation format version {version}"
            )));
        }
        Self::from_element(&node)
    }
}

/// A continuation could not be decoded or does not belong to this cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContinuationError {
    message: String,
}

impl ContinuationError {
    /// An error with this message, for the [`ContinuationCodec`]s of
    /// applications.
    pub fn new(message: impl Into<String>) -> Self {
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

    fn tree() -> Continuation {
        Continuation::Nested(vec![
            Continuation::At(vec![0, 0xff, 0]),
            Continuation::End,
            Continuation::Nested(vec![Continuation::Start, Continuation::At(vec![])]),
        ])
    }

    #[test]
    fn round_trips() {
        for c in [
            Continuation::Start,
            Continuation::End,
            Continuation::At(vec![]),
            Continuation::At(vec![0, 1, 0xff]),
            Continuation::Nested(vec![]),
            tree(),
        ] {
            assert_eq!(Continuation::from_bytes(&c.to_bytes()).unwrap(), c);
        }
    }

    #[test]
    fn tokens_are_tuples() {
        let token = Continuation::At(b"abc".to_vec()).to_bytes();
        let (version, (tag, position)): (i64, (i64, Vec<u8>)) =
            foundationdb_tuple::unpack(&token).unwrap();
        assert_eq!((version, tag, position), (1, 1, b"abc".to_vec()));
        assert_eq!(
            token,
            foundationdb_tuple::pack(&(1i64, (1i64, Bytes::from(&b"abc"[..]))))
        );
    }

    #[test]
    fn rejects_garbage() {
        assert!(Continuation::from_bytes(&[]).is_err());
        assert!(Continuation::from_bytes(b"garbage").is_err());
        assert!(Continuation::from_bytes(&foundationdb_tuple::pack(&(1i64,))).is_err());
        assert!(Continuation::from_bytes(&foundationdb_tuple::pack(&(2i64, (0i64,)))).is_err());
        assert!(Continuation::from_bytes(&foundationdb_tuple::pack(&(1i64, (9i64,)))).is_err());
        assert!(Continuation::from_bytes(&foundationdb_tuple::pack(&(1i64, (1i64,)))).is_err());
    }

    #[test]
    fn unnests_children() {
        let a = Continuation::At(vec![1]);
        let nested = Continuation::nest(&[&a, &Continuation::End]);
        assert_eq!(nested.unnest(2).unwrap(), vec![a, Continuation::End]);
        assert!(nested.unnest(3).is_err());
        assert!(Continuation::At(vec![1]).unnest(2).is_err());
        assert_eq!(
            Continuation::Start.unnest(2).unwrap(),
            vec![Continuation::Start, Continuation::Start]
        );
    }

    /// A codec that knows nothing of the default format: length-prefixed
    /// nodes. The structure is all it needs.
    struct LengthPrefixed;

    impl LengthPrefixed {
        fn write(c: &Continuation, out: &mut Vec<u8>) {
            match c {
                Continuation::Start => out.push(b'S'),
                Continuation::End => out.push(b'E'),
                Continuation::At(k) => {
                    out.push(b'A');
                    out.extend((k.len() as u32).to_be_bytes());
                    out.extend(k);
                }
                Continuation::Nested(children) => {
                    out.push(b'N');
                    out.extend((children.len() as u32).to_be_bytes());
                    children.iter().for_each(|child| Self::write(child, out));
                }
            }
        }

        fn read(input: &mut &[u8]) -> Option<Continuation> {
            let (&tag, rest) = input.split_first()?;
            *input = rest;
            let mut len = || {
                let (n, rest) = input.split_at_checked(4)?;
                *input = rest;
                Some(u32::from_be_bytes(n.try_into().ok()?) as usize)
            };
            Some(match tag {
                b'S' => Continuation::Start,
                b'E' => Continuation::End,
                b'A' => {
                    let n = len()?;
                    let (k, rest) = input.split_at_checked(n)?;
                    *input = rest;
                    Continuation::At(k.to_vec())
                }
                b'N' => {
                    let n = len()?;
                    Continuation::Nested((0..n).map(|_| Self::read(input)).collect::<Option<_>>()?)
                }
                _ => return None,
            })
        }
    }

    impl ContinuationCodec for LengthPrefixed {
        type Error = ContinuationError;

        fn encode(&self, c: &Continuation) -> Vec<u8> {
            let mut out = Vec::new();
            Self::write(c, &mut out);
            out
        }

        fn decode(&self, mut token: &[u8]) -> Result<Continuation, ContinuationError> {
            Self::read(&mut token)
                .filter(|_| token.is_empty())
                .ok_or_else(|| ContinuationError::new("bad token"))
        }
    }

    #[test]
    fn a_custom_codec_sees_the_structure() {
        let codec = LengthPrefixed;
        assert_eq!(codec.decode(&codec.encode(&tree())).unwrap(), tree());
        let by_ref = &codec;
        assert_eq!(
            ContinuationCodec::decode(&by_ref, &ContinuationCodec::encode(&by_ref, &tree()))
                .unwrap(),
            tree()
        );
    }
}
