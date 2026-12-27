//! The [Priority Queues design recipe](https://apple.github.io/foundationdb/priority-queues.html):
//! a queue shared by many clients, whose items are peeked or popped from
//! either end: the smallest priority (`End::Min`) or the largest (`End::Max`).
//!
//! Each item is one FoundationDB key, `subspace / priority / count / random`
//! (tuple-encoded), whose FoundationDB value is the item. This is the layout
//! of the official Python recipe.
//!
//! - `priority` comes first, so the item of smallest priority is the first key
//!   of the subspace and the item of largest priority the last one: peeking or
//!   popping is a range read with a limit of one, reversed for the maximum.
//! - `count` keeps the items of one priority in push order. It is the last
//!   count used for that priority plus one, found with a *snapshot* read: a
//!   push adds no read conflict, so concurrent pushes never abort each other.
//! - Two concurrent pushes of the same priority can read the same last count.
//!   The 20 random bytes keep their keys distinct, ordered randomly.
//!
//! Within one priority, the `Min` end is the oldest item and the `Max` end the
//! newest, since both take an end of the same key order.
//!
//! Pops read the end of the queue without snapshot, so two concurrent pops of
//! the same end conflict and one of them retries: each item is popped once.
//! The recipe page sketches a staging extension for heavily contended pops,
//! which this example leaves out.

use std::sync::atomic::{AtomicUsize, Ordering};

use foundationdb::tuple::Subspace;
use foundationdb::{Database, FdbBindingError, RangeOption, Transaction};

/// Bytes of randomness in each key, as in the Python recipe.
const RANDOM_BYTES: usize = 20;

/// A priority queue stored in its own subspace.
struct PriorityQueue {
    subspace: Subspace,
}

/// Which end of the queue to peek or pop.
#[derive(Clone, Copy)]
enum End {
    Min,
    Max,
}

impl PriorityQueue {
    fn new(subspace: Subspace) -> Self {
        Self { subspace }
    }

    /// Add `value` with `priority`, after the items of that priority already
    /// there. Reads only with snapshot, so it never conflicts with other pushes.
    async fn push(
        &self,
        trx: &Transaction,
        priority: i64,
        value: &[u8],
    ) -> Result<(), FdbBindingError> {
        let count = self.next_count(trx, priority).await?;
        let random: [u8; RANDOM_BYTES] = rand::random();
        let key = self.subspace.pack(&(priority, count, random.to_vec()));
        trx.set(&key, value);
        Ok(())
    }

    /// One more than the last count used for `priority`, or 0 if it has no
    /// item, read with snapshot.
    async fn next_count(&self, trx: &Transaction, priority: i64) -> Result<i64, FdbBindingError> {
        let priority_subspace = self.subspace.subspace(&priority);
        let last = trx
            .get_range(&last_key_in(&priority_subspace), 1, true)
            .await?;
        match last.first() {
            None => Ok(0),
            Some(kv) => {
                let (count, _random) = priority_subspace
                    .unpack::<(i64, Vec<u8>)>(kv.key())
                    .map_err(FdbBindingError::PackError)?;
                Ok(count + 1)
            }
        }
    }

    /// The item at `end` with its priority, without removing it.
    async fn peek(
        &self,
        trx: &Transaction,
        end: End,
    ) -> Result<Option<(i64, Vec<u8>)>, FdbBindingError> {
        Ok(self.read_end(trx, end).await?.map(|(_, item)| item))
    }

    /// Remove and return the item at `end` with its priority.
    async fn pop(
        &self,
        trx: &Transaction,
        end: End,
    ) -> Result<Option<(i64, Vec<u8>)>, FdbBindingError> {
        Ok(self.read_end(trx, end).await?.map(|(key, item)| {
            trx.clear(&key);
            item
        }))
    }

    /// The key and item at `end` of the queue, read without snapshot so that
    /// a pop conflicts with any other change of that end.
    async fn read_end(
        &self,
        trx: &Transaction,
        end: End,
    ) -> Result<Option<(Vec<u8>, (i64, Vec<u8>))>, FdbBindingError> {
        let range = match end {
            End::Min => first_key_in(&self.subspace),
            End::Max => last_key_in(&self.subspace),
        };
        let kvs = trx.get_range(&range, 1, false).await?;
        let Some(kv) = kvs.first() else {
            return Ok(None);
        };
        let (priority, _count, _random) = self
            .subspace
            .unpack::<(i64, i64, Vec<u8>)>(kv.key())
            .map_err(FdbBindingError::PackError)?;
        Ok(Some((kv.key().to_vec(), (priority, kv.value().to_vec()))))
    }
}

/// A range read of the first key of `subspace`.
fn first_key_in(subspace: &Subspace) -> RangeOption<'static> {
    RangeOption {
        limit: Some(1),
        ..RangeOption::from(subspace.range())
    }
}

/// A range read of the last key of `subspace`.
fn last_key_in(subspace: &Subspace) -> RangeOption<'static> {
    RangeOption {
        limit: Some(1),
        reverse: true,
        ..RangeOption::from(subspace.range())
    }
}

/// Decode the items returned by the example for printing and assertions.
fn as_text(item: Option<(i64, Vec<u8>)>) -> Option<(i64, String)> {
    item.map(|(priority, value)| (priority, String::from_utf8(value).expect("UTF-8 item")))
}

#[tokio::main]
async fn main() -> Result<(), FdbBindingError> {
    foundationdb::boot().expect("failed to initialize FoundationDB");
    let db = Database::new(None)?;

    let queue = PriorityQueue::new(Subspace::all().subspace(&"priority-queue-example"));
    let queue = &queue;

    db.run(|trx, _maybe_committed| async move {
        trx.clear_subspace_range(&queue.subspace);
        Ok::<_, FdbBindingError>(())
    })
    .await?;

    // Items pushed out of order come out by priority, the oldest first within
    // one priority when popping the minimum.
    db.run(|trx, _maybe_committed| async move {
        for (priority, value) in [(1, "a1"), (5, "b"), (2, "c"), (1, "a2"), (4, "d"), (3, "e")] {
            queue.push(&trx, priority, value.as_bytes()).await?;
        }
        Ok::<_, FdbBindingError>(())
    })
    .await?;

    let (min, max) = db
        .run(|trx, _maybe_committed| async move {
            Ok::<_, FdbBindingError>((
                queue.peek(&trx, End::Min).await?,
                queue.peek(&trx, End::Max).await?,
            ))
        })
        .await?;
    println!(
        "peek min: {:?}, peek max: {:?}",
        as_text(min.clone()),
        as_text(max.clone())
    );
    assert_eq!(as_text(min), Some((1, "a1".to_string())));
    assert_eq!(as_text(max), Some((5, "b".to_string())));

    let mut popped = Vec::new();
    while let Some(item) = db
        .run(|trx, _maybe_committed| async move { queue.pop(&trx, End::Min).await })
        .await?
    {
        popped.push(as_text(Some(item)).unwrap());
    }
    println!("popped in min order: {popped:?}");
    let expected: Vec<(i64, String)> =
        [(1, "a1"), (1, "a2"), (2, "c"), (3, "e"), (4, "d"), (5, "b")]
            .into_iter()
            .map(|(priority, value)| (priority, value.to_string()))
            .collect();
    assert_eq!(popped, expected);

    // Concurrent pushes of one priority, each in its own transaction, all
    // commit: they read the last count with snapshot, so none of them retries.
    let pushers = 20;
    let attempts = AtomicUsize::new(0);
    let attempts = &attempts;
    futures::future::try_join_all((0..pushers).map(|i| {
        db.run(move |trx, _maybe_committed| async move {
            attempts.fetch_add(1, Ordering::Relaxed);
            queue.push(&trx, 7, format!("job-{i}").as_bytes()).await
        })
    }))
    .await?;
    let attempts = attempts.load(Ordering::Relaxed);
    println!("{pushers} concurrent pushes took {attempts} attempts");
    assert_eq!(attempts, pushers);

    // Concurrent pops do conflict on the end they read, so some of them retry,
    // but each item is popped exactly once.
    let pop_attempts = AtomicUsize::new(0);
    let pop_attempts = &pop_attempts;
    let mut jobs: Vec<String> = futures::future::try_join_all((0..pushers).map(|_| {
        db.run(move |trx, _maybe_committed| async move {
            pop_attempts.fetch_add(1, Ordering::Relaxed);
            queue.pop(&trx, End::Max).await
        })
    }))
    .await?
    .into_iter()
    .map(|item| as_text(item).expect("one item per pop").1)
    .collect();
    jobs.sort();
    let mut expected: Vec<String> = (0..pushers).map(|i| format!("job-{i}")).collect();
    expected.sort();
    assert_eq!(jobs, expected);
    println!(
        "{pushers} concurrent pops took every job exactly once, in {} attempts",
        pop_attempts.load(Ordering::Relaxed)
    );

    let empty = db
        .run(|trx, _maybe_committed| async move { queue.peek(&trx, End::Min).await })
        .await?;
    assert_eq!(empty, None);

    Ok(())
}
