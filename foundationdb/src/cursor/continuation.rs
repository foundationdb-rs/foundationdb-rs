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
/// [`At`](Self::At); a combinator that carries one position per child (a
/// concatenation, a merge, a nested loop) produces [`Nested`](Self::Nested),
/// with [`nest`](Self::nest) and [`unnest`](Self::unnest). Turn it into a token with a [`ContinuationCodec`].
#[derive(Clone, PartialEq, Eq, Hash, Default)]
pub enum Continuation {
    /// Nothing consumed yet.
    #[default]
    Start,
    /// Resume right after this key position. For a key-value cursor, the last
    /// key it returned, without its [stripped prefix](super::KeyValueCursorBuilder::strip_prefix)
    /// if any (the subspace of [`KeyValueCursor::builder`](super::KeyValueCursor::builder)),
    /// so a token does not leak it.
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
    #[must_use]
    pub fn is_end(&self) -> bool {
        matches!(self, Continuation::End)
    }

    /// `true` for [`Continuation::Start`].
    #[must_use]
    pub fn is_start(&self) -> bool {
        matches!(self, Continuation::Start)
    }

    /// The key position of an [`At`](Self::At), `None` otherwise.
    #[must_use]
    pub fn position(&self) -> Option<&[u8]> {
        match self {
            Continuation::At(bytes) => Some(bytes),
            _ => None,
        }
    }

    /// Encodes with the [`DefaultCodec`].
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        DefaultCodec.encode(self)
    }

    /// Decodes bytes written by [`to_bytes`](Self::to_bytes), with the
    /// [`DefaultCodec`].
    ///
    /// # Errors
    ///
    /// When the bytes are not a token of the [`DefaultCodec`].
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, ContinuationError> {
        DefaultCodec.decode(bytes)
    }

    /// The continuation of a combinator from those of its children, in the
    /// order of its children. Read it back with [`unnest`](Self::unnest).
    #[must_use]
    pub fn nest(children: &[&Continuation]) -> Continuation {
        Continuation::Nested(children.iter().map(|c| (*c).clone()).collect())
    }

    /// The `N` children continuations of a combinator continuation, see
    /// [`unnest`](Self::unnest).
    ///
    /// # Errors
    ///
    /// When `self` is not [`Start`](Self::Start), [`End`](Self::End) or
    /// `N` nested continuations.
    pub fn unnest_array<const N: usize>(&self) -> Result<[Continuation; N], ContinuationError> {
        let children = self.unnest(N)?;
        Ok(children
            .try_into()
            .unwrap_or_else(|_| unreachable!("unnest returns the expected count")))
    }

    /// The `expected` children continuations of a combinator continuation.
    ///
    /// [`Start`](Self::Start) and [`End`](Self::End) unpack to as many starts
    /// or ends: a combinator built from either builds every child from it.
    ///
    /// # Errors
    ///
    /// When `self` is a key position, or nests another number of children.
    pub fn unnest(&self, expected: usize) -> Result<Vec<Continuation>, ContinuationError> {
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
    ///
    /// # Errors
    ///
    /// When `token` was not written by this codec, or was altered.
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
/// A token is one flat tuple: the version, then the nodes of the tree in
/// prefix order. A node is `0` for [`Start`](Continuation::Start), `1` then the
/// position as a byte string for [`At`](Continuation::At), `2` for
/// [`End`](Continuation::End), and `3` then the number of children for
/// [`Nested`](Continuation::Nested), its children following. The tuple stays
/// flat however deep the combinators nest, so every token it writes can be
/// read back, and any tuple decoder can read a token. The version leaves room
/// for another layout later.
///
/// Decoding refuses a tree deeper than [`MAX_DEPTH`](Self::MAX_DEPTH) levels,
/// so a hostile token cannot exhaust the stack, and any token that is not
/// exactly what [`encode`](ContinuationCodec::encode) writes: a continuation
/// has one token.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DefaultCodec;

impl DefaultCodec {
    /// The deepest tree [`decode`](ContinuationCodec::decode) accepts, far
    /// deeper than any composition of cursors.
    pub const MAX_DEPTH: usize = 1024;
    /// The version, first element of every token.
    const FORMAT_VERSION: i64 = 1;
    const TAG_START: i64 = 0;
    const TAG_AT: i64 = 1;
    const TAG_END: i64 = 2;
    const TAG_NESTED: i64 = 3;

    fn write<'a>(continuation: &'a Continuation, out: &mut Vec<Element<'a>>) {
        // Iterative, in prefix order.
        let mut todo = vec![continuation];
        while let Some(node) = todo.pop() {
            match node {
                Continuation::Start => out.push(Element::Int(Self::TAG_START)),
                Continuation::End => out.push(Element::Int(Self::TAG_END)),
                Continuation::At(position) => {
                    out.push(Element::Int(Self::TAG_AT));
                    out.push(Element::Bytes(Bytes::from(position.as_slice())));
                }
                Continuation::Nested(children) => {
                    out.push(Element::Int(Self::TAG_NESTED));
                    out.push(Element::Int(
                        i64::try_from(children.len()).unwrap_or(i64::MAX),
                    ));
                    todo.extend(children.iter().rev());
                }
            }
        }
    }

    fn read(elements: &[Element]) -> Result<Continuation, ContinuationError> {
        let malformed = || ContinuationError::new("malformed continuation");
        // Nested nodes being filled: their children so far, and how many
        // they still miss.
        let mut open: Vec<(Vec<Continuation>, usize)> = Vec::new();
        let mut elements = elements.iter();
        loop {
            let tag = elements.next().ok_or_else(malformed)?.as_i64();
            let mut node = match tag {
                Some(Self::TAG_START) => Continuation::Start,
                Some(Self::TAG_END) => Continuation::End,
                Some(Self::TAG_AT) => Continuation::At(
                    elements
                        .next()
                        .and_then(Element::as_bytes)
                        .ok_or_else(malformed)?
                        .to_vec(),
                ),
                Some(Self::TAG_NESTED) => {
                    let count = elements
                        .next()
                        .and_then(Element::as_i64)
                        .and_then(|count| usize::try_from(count).ok())
                        .ok_or_else(malformed)?;
                    if count > 0 {
                        if open.len() >= Self::MAX_DEPTH {
                            return Err(ContinuationError::new(format!(
                                "continuation deeper than {} levels",
                                Self::MAX_DEPTH
                            )));
                        }
                        // Every child takes at least one element.
                        if count > elements.len() {
                            return Err(malformed());
                        }
                        // No `with_capacity(count)`: a hostile token can claim
                        // that many children again at every level.
                        open.push((Vec::new(), count));
                        continue;
                    }
                    Continuation::Nested(Vec::new())
                }
                _ => return Err(malformed()),
            };
            // Close every nested node this one completes.
            loop {
                match open.last_mut() {
                    None => {
                        return match elements.next() {
                            None => Ok(node),
                            Some(_) => Err(malformed()),
                        };
                    }
                    Some((children, missing)) => {
                        children.push(node);
                        *missing -= 1;
                        if *missing > 0 {
                            break;
                        }
                        let (children, _) = open.pop().expect("not empty");
                        node = Continuation::Nested(children);
                    }
                }
            }
        }
    }
}

impl ContinuationCodec for DefaultCodec {
    type Error = ContinuationError;

    fn encode(&self, continuation: &Continuation) -> Vec<u8> {
        let mut elements = vec![Element::Int(Self::FORMAT_VERSION)];
        Self::write(continuation, &mut elements);
        foundationdb_tuple::pack(&Element::Tuple(elements))
    }

    fn decode(&self, token: &[u8]) -> Result<Continuation, ContinuationError> {
        let elements: Vec<Element> = foundationdb_tuple::unpack(token)
            .map_err(|e| ContinuationError::new(format!("malformed continuation: {e}")))?;
        let (version, nodes) = elements
            .split_first()
            .ok_or_else(|| ContinuationError::new("empty continuation"))?;
        match version.as_i64() {
            Some(Self::FORMAT_VERSION) => {
                let continuation = Self::read(nodes)?;
                // One token per continuation: the tuple layer also reads
                // integers that are not minimally encoded, and a token
                // compared, cached or signed as bytes must be the identity
                // of its position.
                if self.encode(&continuation) != token {
                    return Err(ContinuationError::new("non-canonical continuation"));
                }
                Ok(continuation)
            }
            Some(version) => Err(ContinuationError::new(format!(
                "unsupported continuation format version {version}"
            ))),
            None => Err(ContinuationError::new("malformed continuation")),
        }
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
        FdbBindingError::ContinuationError(e)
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
        let (version, tag, position): (i64, i64, Vec<u8>) =
            foundationdb_tuple::unpack(&token).unwrap();
        assert_eq!((version, tag, position), (1, 1, b"abc".to_vec()));
        assert_eq!(
            token,
            foundationdb_tuple::pack(&(1i64, 1i64, Bytes::from(&b"abc"[..])))
        );
        // Nested nodes stay flat: (version, 3, 2, 0, 2).
        let token = Continuation::Nested(vec![Continuation::Start, Continuation::End]).to_bytes();
        assert_eq!(
            token,
            foundationdb_tuple::pack(&(1i64, 3i64, 2i64, 0i64, 2i64))
        );
    }

    #[test]
    fn deep_trees_round_trip() {
        let mut c = Continuation::At(vec![7]);
        for depth in 1..=DefaultCodec::MAX_DEPTH {
            c = Continuation::Nested(vec![Continuation::Start, c]);
            if depth % 100 == 0 || depth == DefaultCodec::MAX_DEPTH {
                assert_eq!(
                    Continuation::from_bytes(&c.to_bytes()).unwrap(),
                    c,
                    "{depth}"
                );
            }
        }
        let deeper = Continuation::Nested(vec![c]);
        assert!(Continuation::from_bytes(&deeper.to_bytes()).is_err());
    }

    #[test]
    fn rejects_garbage() {
        assert!(Continuation::from_bytes(&[]).is_err());
        assert!(Continuation::from_bytes(b"garbage").is_err());
        let rejects = |token: Vec<u8>| assert!(Continuation::from_bytes(&token).is_err());
        rejects(foundationdb_tuple::pack(&(1i64,)));
        rejects(foundationdb_tuple::pack(&(2i64, 0i64)));
        rejects(foundationdb_tuple::pack(&(1i64, 9i64)));
        rejects(foundationdb_tuple::pack(&(1i64, 1i64)));
        rejects(foundationdb_tuple::pack(&(1i64, 0i64, 0i64)));
        rejects(foundationdb_tuple::pack(&(1i64, 3i64, 2i64, 0i64)));
        rejects(foundationdb_tuple::pack(&(1i64, 3i64, -1i64)));
        rejects(foundationdb_tuple::pack(&(1i64, (0i64,))));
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
                    out.extend(u32::try_from(k.len()).expect("short key").to_be_bytes());
                    out.extend(k);
                }
                Continuation::Nested(children) => {
                    out.push(b'N');
                    out.extend(
                        u32::try_from(children.len())
                            .expect("few children")
                            .to_be_bytes(),
                    );
                    for child in children {
                        Self::write(child, out);
                    }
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
