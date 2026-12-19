// Copyright 2026 foundationdb-rs developers, https://github.com/foundationdb-rs/foundationdb-rs/graphs/contributors
//
// Licensed under the Apache License, Version 2.0, <LICENSE-APACHE or
// http://apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. This file may not be
// copied, modified, or distributed except according to those terms.

//! The chained cursor: each item computed from the previous one.

use std::future::Future;

use super::{Continuation, ContinuationError, Cursor, CursorResult, NoNextReason, reason_of};
use crate::{FdbBindingError, Transaction};

/// A cursor whose next item is computed from the previous one (`ChainedCursor`
/// in the Record Layer).
///
/// The typical use is a skip scan: listing the distinct values of the first
/// element of an index by reading, at each step, the first key after every
/// entry of the previous value, one small read per distinct value instead of a
/// scan of the whole index.
///
/// The generator receives the previous item (`None` for the first step) and
/// returns the next one, or `None` when there is nothing left. The
/// continuation is the last item, encoded by `encode` into a
/// [`Continuation::At`]; `decode` turns it back into an item on resume.
///
/// Like a [`KeyValueCursor`](super::KeyValueCursor), it checks the
/// [`ClientBudget`](crate::ClientBudget) of the transaction before every step
/// except the first one, and stops out-of-band when it is spent.
pub struct Chained<'t, T, G, E> {
    trx: &'t Transaction,
    generator: G,
    encode: E,
    last: Option<T>,
    steps: usize,
    stopped: Option<(NoNextReason, Continuation)>,
}

impl<'t, T, G, E, Fut> Chained<'t, T, G, E>
where
    G: FnMut(Option<T>) -> Fut,
    Fut: Future<Output = Result<Option<T>, FdbBindingError>>,
    E: Fn(&T) -> Vec<u8>,
{
    /// Builds the cursor on `trx`, resuming at `continuation`.
    ///
    /// # Errors
    ///
    /// When `continuation` is not a [`Start`](Continuation::Start),
    /// [`At`](Continuation::At) or [`End`](Continuation::End), or `decode`
    /// refuses its position.
    pub fn new(
        trx: &'t Transaction,
        continuation: &Continuation,
        decode: impl FnOnce(&[u8]) -> Result<T, FdbBindingError>,
        encode: E,
        generator: G,
    ) -> Result<Self, FdbBindingError> {
        let (last, stopped) = match continuation {
            Continuation::Start => (None, None),
            Continuation::End => (
                None,
                Some((NoNextReason::SourceExhausted, Continuation::End)),
            ),
            Continuation::At(position) => (Some(decode(position)?), None),
            Continuation::Nested(_) => {
                return Err(ContinuationError::new(
                    "expected a key position, found a nested continuation",
                )
                .into());
            }
        };
        Ok(Self {
            trx,
            generator,
            encode,
            last,
            steps: 0,
            stopped,
        })
    }

    fn halt(&mut self, reason: NoNextReason) -> CursorResult<T> {
        let continuation = match (&self.last, reason) {
            (_, NoNextReason::SourceExhausted) => Continuation::End,
            (Some(last), _) => Continuation::At((self.encode)(last)),
            (None, _) => Continuation::Start,
        };
        self.stopped = Some((reason, continuation.clone()));
        CursorResult::stop(reason, continuation)
    }
}

impl<T, G, E, Fut> Cursor for Chained<'_, T, G, E>
where
    T: Clone + Send,
    G: FnMut(Option<T>) -> Fut + Send,
    Fut: Future<Output = Result<Option<T>, FdbBindingError>> + Send,
    E: Fn(&T) -> Vec<u8> + Send,
{
    type Item = T;

    async fn next(&mut self) -> Result<CursorResult<T>, FdbBindingError> {
        if let Some((reason, continuation)) = &self.stopped {
            return Ok(CursorResult::stop(*reason, continuation.clone()));
        }
        if self.steps > 0 {
            if let Err(exceeded) = self.trx.check_client_budget_ref() {
                return Ok(self.halt(reason_of(exceeded.kind)));
            }
            // Like a key-value cursor, stop once a limit is reached, not
            // only once it is exceeded: the next step would exceed it.
            let allowance = self.trx.client_read_allowance();
            if allowance
                .keys_values_fetched
                .is_some_and(|(used, max)| used >= max)
            {
                return Ok(self.halt(NoNextReason::ScanLimitReached));
            }
            if allowance.bytes_read.is_some_and(|(used, max)| used >= max) {
                return Ok(self.halt(NoNextReason::ByteLimitReached));
            }
        }
        match (self.generator)(self.last.clone()).await? {
            Some(value) => {
                self.steps += 1;
                let continuation = Continuation::At((self.encode)(&value));
                self.last = Some(value.clone());
                Ok(CursorResult::Next {
                    value,
                    continuation,
                })
            }
            None => Ok(self.halt(NoNextReason::SourceExhausted)),
        }
    }
}
