// Copyright 2026 foundationdb-rs developers, https://github.com/foundationdb-rs/foundationdb-rs/graphs/contributors
//
// Licensed under the Apache License, Version 2.0, <LICENSE-APACHE or
// http://apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. This file may not be
// copied, modified, or distributed except according to those terms.

//! The cursor module can be extended from outside the crate: two
//! combinators that carry one position per child, a concatenation and an
//! ordered union, written here with the public API only and checked with
//! `cursor::testing::assert_resumable`.
//!
//! No cluster needed: the leaves are in memory.

use foundationdb::FdbBindingError;
use foundationdb::cursor::testing::{Faults, VecCursor, assert_resumable};
use foundationdb::cursor::{
    Continuation, Cursor, CursorExt, CursorResult, NoNextReason, StickyStop,
};

/// One cursor, then another. The continuation nests both positions; the
/// first one is `End` once it is done.
struct Concat<A, B> {
    first: A,
    second: B,
    first_done: bool,
    stopped: StickyStop,
}

impl<A: Cursor, B: Cursor<Item = A::Item>> Concat<A, B> {
    fn new(
        continuation: &Continuation,
        make_first: impl FnOnce(&Continuation) -> Result<A, FdbBindingError>,
        make_second: impl FnOnce(&Continuation) -> Result<B, FdbBindingError>,
    ) -> Result<Self, FdbBindingError> {
        // `Start` and `End` fan out to every child.
        let [first, second] = continuation.unnest_array::<2>()?;
        Ok(Self {
            first_done: first.is_end(),
            first: make_first(&first)?,
            second: make_second(&second)?,
            stopped: StickyStop::exhausted_if(continuation.is_end()),
        })
    }
}

impl<A, B> Cursor for Concat<A, B>
where
    A: Cursor + Send,
    B: Cursor<Item = A::Item> + Send,
{
    type Item = A::Item;

    async fn next(&mut self) -> Result<CursorResult<A::Item>, FdbBindingError> {
        if let Some(stop) = self.stopped.replay() {
            return Ok(stop);
        }
        if !self.first_done {
            match self.first.next().await? {
                CursorResult::Next {
                    value,
                    continuation,
                } => {
                    return Ok(CursorResult::Next {
                        value,
                        continuation: Continuation::nest(&[&continuation, &Continuation::Start]),
                    });
                }
                CursorResult::Stop {
                    reason: NoNextReason::SourceExhausted,
                    ..
                } => self.first_done = true,
                CursorResult::Stop {
                    reason,
                    continuation,
                } => {
                    return Ok(self.stopped.stop(
                        reason,
                        Continuation::nest(&[&continuation, &Continuation::Start]),
                    ));
                }
            }
        }
        Ok(match self.second.next().await? {
            CursorResult::Next {
                value,
                continuation,
            } => CursorResult::Next {
                value,
                continuation: Continuation::nest(&[&Continuation::End, &continuation]),
            },
            CursorResult::Stop {
                reason,
                continuation,
            } => self.stopped.stop(
                reason,
                Continuation::nest(&[&Continuation::End, &continuation]),
            ),
        })
    }
}

/// The ordered union of children sorted by their items: each item once.
///
/// Each child keeps the continuation of the last item consumed from it, or of
/// its stop when it moved without handing out an item. The union stops with
/// the strongest reason of the children that stopped before the end, so a
/// child out of budget is never reported as a complete page.
struct Union<C: Cursor> {
    children: Vec<Child<C>>,
    stopped: StickyStop,
}

struct Child<C: Cursor> {
    cursor: C,
    head: Option<CursorResult<C::Item>>,
    consumed: Continuation,
}

impl<C> Union<C>
where
    C: Cursor,
    C::Item: Ord,
{
    fn new(
        continuation: &Continuation,
        count: usize,
        mut make: impl FnMut(usize, &Continuation) -> Result<C, FdbBindingError>,
    ) -> Result<Self, FdbBindingError> {
        let children = continuation
            .unnest(count)?
            .into_iter()
            .enumerate()
            .map(|(index, consumed)| {
                Ok(Child {
                    cursor: make(index, &consumed)?,
                    head: None,
                    consumed,
                })
            })
            .collect::<Result<_, FdbBindingError>>()?;
        Ok(Self {
            children,
            stopped: StickyStop::exhausted_if(continuation.is_end()),
        })
    }

    fn continuation(&self) -> Continuation {
        let positions: Vec<&Continuation> = self.children.iter().map(|c| &c.consumed).collect();
        Continuation::nest(&positions)
    }
}

impl<C> Cursor for Union<C>
where
    C: Cursor + Send,
    C::Item: Ord + Send,
{
    type Item = C::Item;

    async fn next(&mut self) -> Result<CursorResult<C::Item>, FdbBindingError> {
        if let Some(stop) = self.stopped.replay() {
            return Ok(stop);
        }
        let mut reason: Option<NoNextReason> = None;
        let mut all_exhausted = true;
        for child in &mut self.children {
            if child.head.is_none() {
                let head = child.cursor.next().await?;
                if let CursorResult::Stop {
                    reason,
                    continuation,
                } = &head
                {
                    // Exhausted: nothing left. Stopped otherwise: resume where
                    // it stopped, which may be past the last item consumed.
                    child.consumed = if reason.is_source_exhausted() {
                        Continuation::End
                    } else {
                        continuation.clone()
                    };
                }
                child.head = Some(head);
            }
            match &child.head {
                Some(CursorResult::Stop { reason: r, .. }) if !r.is_source_exhausted() => {
                    reason = Some(reason.map_or(*r, |s| s.strongest(*r)));
                    all_exhausted = false;
                }
                Some(CursorResult::Next { .. }) => all_exhausted = false,
                _ => {}
            }
        }
        if let Some(reason) = reason.or(all_exhausted.then_some(NoNextReason::SourceExhausted)) {
            let continuation = self.continuation();
            return Ok(self.stopped.stop(reason, continuation));
        }

        // Every child has an item or is exhausted: hand out the smallest item
        // and drop the equal items of the other children.
        let min = self
            .children
            .iter()
            .filter_map(|child| match &child.head {
                Some(CursorResult::Next { value, .. }) => Some(value),
                _ => None,
            })
            .min()
            .expect("a child has an item");
        let take: Vec<bool> = self
            .children
            .iter()
            .map(|child| matches!(&child.head, Some(CursorResult::Next { value, .. }) if value == min))
            .collect();
        let mut out = None;
        for (child, take) in self.children.iter_mut().zip(take) {
            if take
                && let Some(CursorResult::Next {
                    value,
                    continuation,
                }) = child.head.take()
            {
                child.consumed = continuation;
                out.get_or_insert(value);
            }
        }
        Ok(CursorResult::Next {
            value: out.expect("the smallest item was taken"),
            continuation: self.continuation(),
        })
    }
}

fn multiples(of: u32, below: u32) -> Vec<u32> {
    (0..below).filter(|n| n % of == 0).collect()
}

#[tokio::test]
async fn a_concatenation_written_outside_the_crate_is_resumable() {
    assert_resumable(|continuation: &Continuation, faults: Faults| {
        Concat::new(
            continuation,
            |c| Ok(faults.wrap(VecCursor::new(c, vec![1u32, 2, 3, 4])?)),
            |c| Ok(faults.wrap(VecCursor::new(c, vec![10u32, 20, 30])?)),
        )
    })
    .await;
}

#[tokio::test]
async fn an_ordered_union_written_outside_the_crate_is_resumable() {
    assert_resumable(|continuation: &Continuation, faults: Faults| {
        let children = [multiples(2, 30), multiples(3, 30), multiples(5, 30)];
        Union::new(continuation, children.len(), |i, c| {
            Ok(faults.wrap(VecCursor::new(c, children[i].clone())?))
        })
    })
    .await;
}

#[tokio::test]
async fn combinators_written_outside_the_crate_compose_with_the_adapters() {
    assert_resumable(|continuation: &Continuation, faults: Faults| {
        let union = |c: &Continuation| {
            let children = [multiples(2, 40), multiples(7, 40)];
            Union::new(c, children.len(), |i, c| {
                Ok(faults.wrap(VecCursor::new(c, children[i].clone())?))
            })
        };
        Ok(Concat::new(continuation, union, |c| {
            Ok(faults.wrap(VecCursor::new(c, vec![100u32, 101, 102])?))
        })?
        .filter(|n: &u32| n % 4 != 0)
        .map(|n: u32| n * 10))
    })
    .await;
}

/// The harness catches a cursor that breaks the contract: this one forgets
/// its position when it stops out-of-band, so its pages never end.
#[tokio::test]
#[should_panic(expected = "no end after")]
async fn the_harness_catches_a_broken_combinator() {
    struct Forgetful<C>(C);
    impl<C: Cursor + Send> Cursor for Forgetful<C> {
        type Item = C::Item;
        async fn next(&mut self) -> Result<CursorResult<C::Item>, FdbBindingError> {
            Ok(match self.0.next().await? {
                // Resumes from the start after any out-of-band stop.
                CursorResult::Stop { reason, .. } if !reason.is_source_exhausted() => {
                    CursorResult::stop(reason, Continuation::Start)
                }
                other => other,
            })
        }
    }
    assert_resumable(|continuation: &Continuation, faults: Faults| {
        Ok(Forgetful(
            faults.wrap(VecCursor::new(continuation, vec![1u32, 2, 3])?),
        ))
    })
    .await;
}
