// Copyright 2026 foundationdb-rs developers, https://github.com/foundationdb-rs/foundationdb-rs/graphs/contributors
//
// Licensed under the Apache License, Version 2.0, <LICENSE-APACHE or
// http://apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. This file may not be
// copied, modified, or distributed except according to those terms.

//! A finding of the adversarial review of the cursor workload: tokens must be
//! canonical. It needs no cluster.

use foundationdb::cursor::Continuation;

/// Regression: the tuple layer decodes integers that are not minimally
/// encoded, so `DefaultCodec` accepted several tokens for one continuation. A
/// token compared, deduplicated, cached or signed as bytes must be the
/// identity of its position.
#[test]
fn a_continuation_has_one_token() {
    // (version 1, tag 0): `15 01 14`.
    let canonical = Continuation::Start.to_bytes();
    assert_eq!(canonical, [0x15, 0x01, 0x14]);
    for token in [
        // The tag 0 as a one-byte integer instead of the zero type code.
        vec![0x15, 0x01, 0x15, 0x00],
        // The version 1 as a two-byte integer.
        vec![0x16, 0x00, 0x01, 0x14],
    ] {
        match Continuation::from_bytes(&token) {
            Err(_) => {}
            Ok(decoded) => assert_eq!(
                decoded.to_bytes(),
                token,
                "the token {token:02x?} decodes to {decoded:?}, whose token is {canonical:02x?}"
            ),
        }
    }
}
