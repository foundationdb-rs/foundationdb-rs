use std::io;

use super::pack::parse_code;
use super::{
    MAX_TUPLE_DEPTH, PackError, PackResult, TupleDepth, TuplePack, TupleUnpack, VersionstampOffset,
};

/// The type code of a custom tuple type.
pub trait CustomTupleType {
    /// The type code, in the range the specification reserves for user types, `0x40..=0x4f`.
    ///
    /// Building code that packs or unpacks a [`Custom`] value with a code outside that range
    /// fails. `cargo check` alone does not report it.
    const CODE: u8;
}

/// The packing side of a custom tuple type.
pub trait CustomTuplePack: CustomTupleType {
    /// Writes the payload, without the type code: [`Custom`] writes it first.
    ///
    /// The payload must carry its own framing, because [`CustomTupleUnpack::unpack_payload`]
    /// has to find its end.
    ///
    /// Return the size or offset of the whole payload: add up what the [`TuplePack`] values
    /// written as part of it return, and count the bytes written directly, such as a length
    /// prefix. [`Custom`] counts the type code.
    ///
    /// Pass `tuple_depth` as is to those values. A payload is always encoded as if it was in a
    /// nested tuple, so that a value has the same bytes wherever it is: nulls are escaped and
    /// tuples framed, even when the [`Custom`] value is packed on its own.
    fn pack_payload<W: io::Write>(
        &self,
        w: &mut W,
        tuple_depth: TupleDepth,
    ) -> io::Result<VersionstampOffset>;
}

/// The unpacking side of a custom tuple type.
pub trait CustomTupleUnpack<'de>: CustomTupleType + Sized {
    /// Reads the payload that follows the type code, and returns the rest of the input.
    ///
    /// Pass `tuple_depth` as is to any [`TupleUnpack`] value read as part of the payload. It
    /// also bounds the recursion of a type containing itself, see [`MAX_TUPLE_DEPTH`].
    fn unpack_payload(input: &'de [u8], tuple_depth: TupleDepth) -> PackResult<(&'de [u8], Self)>;
}

/// A value packed under one of the type codes reserved for user types, `0x40..=0x4f`.
///
/// Other bindings do not know these types, and another application can use the same code for
/// another type. The specification asks software shipped to others to keep such data in a
/// directory of the directory layer, opened with a specific layer name.
///
/// Keys sort by the type code, then by the bytes of the payload. This matches the [`Ord`] of
/// `T` only if the payload is written in an order-preserving encoding, like the one of the
/// tuple layer. Little-endian integers, for example, do not sort by value.
///
/// [`Element`](crate::Element) does not support custom types: unpacking one returns
/// [`PackError::BadCode`].
///
/// ```
/// use foundationdb_tuple::*;
/// use std::borrow::Cow;
///
/// #[derive(Debug, PartialEq)]
/// struct Tag<'a>(Cow<'a, str>);
///
/// impl CustomTupleType for Tag<'_> {
///     const CODE: u8 = 0x40;
/// }
///
/// impl CustomTuplePack for Tag<'_> {
///     fn pack_payload<W: std::io::Write>(
///         &self,
///         w: &mut W,
///         tuple_depth: TupleDepth,
///     ) -> std::io::Result<VersionstampOffset> {
///         self.0.pack(w, tuple_depth)
///     }
/// }
///
/// impl<'de> CustomTupleUnpack<'de> for Tag<'de> {
///     fn unpack_payload(
///         input: &'de [u8],
///         tuple_depth: TupleDepth,
///     ) -> PackResult<(&'de [u8], Self)> {
///         let (input, tag) = Cow::unpack(input, tuple_depth)?;
///         Ok((input, Tag(tag)))
///     }
/// }
///
/// let key = pack(&("user", Custom(Tag("admin".into())), 42));
/// let (_, tag, _): (String, Custom<Tag>, i64) = unpack(&key)?;
/// assert_eq!(tag.0, Tag("admin".into()));
/// # Ok::<(), PackError>(())
/// ```
#[derive(Debug, Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Custom<T>(pub T);

/// The type code of `T`. Evaluated in a const block, it fails the build when out of range.
///
/// Packing:
///
/// ```compile_fail,E0080
/// use foundationdb_tuple::*;
///
/// struct OutOfRange;
///
/// impl CustomTupleType for OutOfRange {
///     const CODE: u8 = 0x50;
/// }
///
/// impl CustomTuplePack for OutOfRange {
///     fn pack_payload<W: std::io::Write>(
///         &self,
///         _w: &mut W,
///         _tuple_depth: TupleDepth,
///     ) -> std::io::Result<VersionstampOffset> {
///         Ok(VersionstampOffset::None { size: 0 })
///     }
/// }
///
/// pack(&Custom(OutOfRange));
/// ```
///
/// Unpacking:
///
/// ```compile_fail,E0080
/// use foundationdb_tuple::*;
///
/// struct OutOfRange;
///
/// impl CustomTupleType for OutOfRange {
///     const CODE: u8 = 0x3f;
/// }
///
/// impl<'de> CustomTupleUnpack<'de> for OutOfRange {
///     fn unpack_payload(
///         input: &'de [u8],
///         _tuple_depth: TupleDepth,
///     ) -> PackResult<(&'de [u8], Self)> {
///         Ok((input, OutOfRange))
///     }
/// }
///
/// unpack::<Custom<OutOfRange>>(&[0x3f]).unwrap();
/// ```
const fn custom_code<T: CustomTupleType>() -> u8 {
    assert!(matches!(T::CODE, 0x40..=0x4f));
    T::CODE
}

/// The depth handed to the payload of a custom value found at `tuple_depth`.
///
/// It is at least 2, the depth at which nulls are escaped and tuples framed, so that a value
/// has the same encoding wherever it is. It also grows with each level, which bounds the
/// recursion of a type containing itself.
fn payload_depth(tuple_depth: TupleDepth) -> TupleDepth {
    TupleDepth(tuple_depth.0.max(1)).increment()
}

impl<T: CustomTuplePack> TuplePack for Custom<T> {
    fn pack<W: io::Write>(
        &self,
        w: &mut W,
        tuple_depth: TupleDepth,
    ) -> io::Result<VersionstampOffset> {
        w.write_all(&[const { custom_code::<T>() }])?;
        let mut offset = VersionstampOffset::None { size: 1 };
        offset += self.0.pack_payload(w, payload_depth(tuple_depth))?;
        Ok(offset)
    }
}

impl<'de, T: CustomTupleUnpack<'de>> TupleUnpack<'de> for Custom<T> {
    fn unpack(input: &'de [u8], tuple_depth: TupleDepth) -> PackResult<(&'de [u8], Self)> {
        if tuple_depth.depth() > MAX_TUPLE_DEPTH {
            return Err(PackError::NestingTooDeep);
        }
        let input = parse_code(input, const { custom_code::<T>() })?;
        let (input, value) = T::unpack_payload(input, payload_depth(tuple_depth))?;
        Ok((input, Custom(value)))
    }
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use proptest::prelude::*;

    use super::*;
    use crate::{Element, Versionstamp, pack, pack_with_versionstamp, unpack};

    /// Sorts by `id`, then by `tag`. The null and the borrowed string both depend on framing.
    #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
    struct Entry<'a> {
        id: i64,
        tag: Option<Cow<'a, str>>,
    }

    impl CustomTupleType for Entry<'_> {
        const CODE: u8 = 0x40;
    }

    impl CustomTuplePack for Entry<'_> {
        fn pack_payload<W: io::Write>(
            &self,
            w: &mut W,
            tuple_depth: TupleDepth,
        ) -> io::Result<VersionstampOffset> {
            let mut offset = self.id.pack(w, tuple_depth)?;
            offset += self.tag.pack(w, tuple_depth)?;
            Ok(offset)
        }
    }

    impl<'de> CustomTupleUnpack<'de> for Entry<'de> {
        fn unpack_payload(
            input: &'de [u8],
            tuple_depth: TupleDepth,
        ) -> PackResult<(&'de [u8], Self)> {
            let (input, id) = i64::unpack(input, tuple_depth)?;
            let (input, tag) = Option::unpack(input, tuple_depth)?;
            Ok((input, Entry { id, tag }))
        }
    }

    /// A payload that is any other tuple value, under the last code of the range.
    #[derive(Debug, PartialEq)]
    struct Wrap<T>(T);

    impl<T> CustomTupleType for Wrap<T> {
        const CODE: u8 = 0x4f;
    }

    impl<T: TuplePack> CustomTuplePack for Wrap<T> {
        fn pack_payload<W: io::Write>(
            &self,
            w: &mut W,
            tuple_depth: TupleDepth,
        ) -> io::Result<VersionstampOffset> {
            self.0.pack(w, tuple_depth)
        }
    }

    impl<'de, T: TupleUnpack<'de>> CustomTupleUnpack<'de> for Wrap<T> {
        fn unpack_payload(
            input: &'de [u8],
            tuple_depth: TupleDepth,
        ) -> PackResult<(&'de [u8], Self)> {
            let (input, value) = T::unpack(input, tuple_depth)?;
            Ok((input, Wrap(value)))
        }
    }

    /// A type containing itself, with no tuple in between.
    struct Chain(Option<Box<Custom<Chain>>>);

    impl CustomTupleType for Chain {
        const CODE: u8 = 0x41;
    }

    impl<'de> CustomTupleUnpack<'de> for Chain {
        fn unpack_payload(
            input: &'de [u8],
            tuple_depth: TupleDepth,
        ) -> PackResult<(&'de [u8], Self)> {
            if input.first() == Some(&Self::CODE) {
                let (input, next) = Custom::unpack(input, tuple_depth)?;
                Ok((input, Chain(Some(Box::new(next)))))
            } else {
                Ok((input, Chain(None)))
            }
        }
    }

    impl Chain {
        fn len(&self) -> usize {
            self.0.as_ref().map_or(0, |next| 1 + next.0.len())
        }
    }

    fn entry(id: i64, tag: Option<&str>) -> Custom<Entry<'_>> {
        Custom(Entry {
            id,
            tag: tag.map(Cow::Borrowed),
        })
    }

    /// Few distinct values, so that equal prefixes and embedded nulls are common.
    fn any_entry() -> impl Strategy<Value = Custom<Entry<'static>>> {
        let id = prop_oneof![-2..=2i64, any::<i64>()];
        let tag = prop_oneof!["[\\x00\\x01a\u{10ffff}]{0,3}", any::<String>()];
        (id, prop::option::of(tag)).prop_map(|(id, tag)| {
            Custom(Entry {
                id,
                tag: tag.map(Cow::Owned),
            })
        })
    }

    proptest! {
        #[test]
        fn round_trips(value in any_entry(), after in any::<i64>()) {
            let bytes = pack(&value);
            prop_assert_eq!(&unpack::<Custom<Entry>>(&bytes).unwrap(), &value);

            let tuple = (value.clone(), (value, after), after);
            let bytes = pack(&tuple);
            let unpacked: (Custom<Entry>, (Custom<Entry>, i64), i64) = unpack(&bytes).unwrap();
            prop_assert_eq!(unpacked, tuple);
        }

        #[test]
        fn byte_order_is_value_order(
            a in (any_entry(), -1..=1i64),
            b in (any_entry(), -1..=1i64),
        ) {
            prop_assert_eq!(pack(&a.0).cmp(&pack(&b.0)), a.0.cmp(&b.0));
            prop_assert_eq!(pack(&a).cmp(&pack(&b)), a.cmp(&b));
            prop_assert_eq!(pack(&(&a,)).cmp(&pack(&(&b,))), a.cmp(&b));
        }

        /// Cutting an escaped null in half leaves a shorter string, as it does outside of
        /// custom types. Any other cut is an error.
        #[test]
        fn truncated_input(value in any_entry()) {
            let bytes = pack(&value);
            for len in 0..bytes.len() {
                match unpack::<Custom<Entry>>(&bytes[..len]) {
                    Ok(shorter) => prop_assert_eq!(pack(&shorter), &bytes[..len]),
                    Err(err) => prop_assert!(matches!(err, PackError::MissingBytes)),
                }
            }
        }
    }

    #[test]
    fn truncated_input_is_refused() {
        for value in [entry(1, None), entry(-300, Some("tag"))] {
            let bytes = pack(&value);
            for len in 0..bytes.len() {
                assert!(matches!(
                    unpack::<Custom<Entry>>(&bytes[..len]),
                    Err(PackError::MissingBytes)
                ));
            }
        }
    }

    #[test]
    fn encoding() {
        assert_eq!(pack(&entry(1, Some("a"))), b"\x40\x15\x01\x02a\x00");
        assert_eq!(pack(&entry(1, None)), b"\x40\x15\x01\x00\xff");
        assert_eq!(pack(&Custom(Wrap((1, 2)))), b"\x4f\x05\x15\x01\x15\x02\x00");
    }

    #[test]
    fn encoding_does_not_depend_on_position() {
        fn check<T: TuplePack>(value: T) {
            let bytes = pack(&value);
            assert_eq!(pack(&(&value,)), bytes);
            assert_eq!(
                pack(&((&value,),)),
                [&b"\x05"[..], &bytes[..], &b"\x00"[..]].concat()
            );
        }
        check(entry(1, None));
        check(Custom(Wrap(None::<i64>)));
        check(Custom(Wrap((None::<i64>, 1))));
        check(Custom(Wrap(Custom(Wrap(None::<i64>)))));
    }

    #[test]
    fn borrows_from_the_input() {
        let bytes = pack(&entry(1, Some("tag")));
        let Custom(value) = unpack::<Custom<Entry>>(&bytes).unwrap();
        assert!(matches!(value.tag, Some(Cow::Borrowed("tag"))));
    }

    #[test]
    fn wrong_code_is_refused() {
        for found in [0x3f, 0x41, 0x4f, 0x50] {
            let mut bytes = pack(&entry(1, None));
            bytes[0] = found;
            match unpack::<Custom<Entry>>(&bytes) {
                Err(PackError::BadCode {
                    found: f,
                    expected: Some(0x40),
                }) => assert_eq!(f, found),
                result => panic!("unexpected result for {found:#x}: {result:?}"),
            }
        }
    }

    #[test]
    fn trailing_bytes_are_refused() {
        let mut bytes = pack(&entry(1, None));
        bytes.push(0x14);
        assert!(matches!(
            Custom::<Entry>::unpack_root(&bytes),
            Err(PackError::TrailingBytes)
        ));
    }

    #[test]
    fn incomplete_versionstamp_offset() {
        let key = ("k", (1, Custom(Wrap((2, Versionstamp::incomplete(7))))));
        let bytes = pack_with_versionstamp(&key);
        let (packed, offset) = bytes.split_at(bytes.len() - 4);
        let offset = u32::from_le_bytes(offset.try_into().unwrap()) as usize;

        let stamp = [0xab; 10];
        let mut stamped = packed.to_vec();
        stamped[offset..offset + 10].copy_from_slice(&stamp);
        let expected = (
            "k".to_string(),
            (1, Custom(Wrap((2, Versionstamp::complete(stamp, 7))))),
        );
        assert_eq!(
            unpack::<(String, (i64, Custom<Wrap<(i64, Versionstamp)>>))>(&stamped).unwrap(),
            expected
        );
    }

    #[test]
    fn incomplete_versionstamp_offset_after_custom() {
        let bytes = pack_with_versionstamp(&(entry(1, None), Versionstamp::incomplete(0)));
        // Five bytes of custom value, then the type code of the versionstamp.
        assert_eq!(bytes[bytes.len() - 4..], 6u32.to_le_bytes());
    }

    #[test]
    fn recursive_type_is_bounded() {
        let Custom(chain) = unpack::<Custom<Chain>>(&[Chain::CODE; MAX_TUPLE_DEPTH]).unwrap();
        assert_eq!(chain.len(), MAX_TUPLE_DEPTH - 1);
        for len in [MAX_TUPLE_DEPTH + 1, 1_000_000] {
            assert!(matches!(
                unpack::<Custom<Chain>>(&vec![Chain::CODE; len]),
                Err(PackError::NestingTooDeep)
            ));
        }
    }

    /// Decoding custom types into an [`Element`] is not supported.
    #[test]
    fn element_refuses_custom_codes() {
        for code in 0x40..=0x4f {
            for bytes in [vec![code, 0x14], vec![0x05, code, 0x14, 0x00]] {
                assert!(matches!(
                    unpack::<Element>(&bytes),
                    Err(PackError::BadCode { found, expected: None }) if found == code
                ));
            }
        }
    }
}
