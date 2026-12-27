//! The [Queues design recipe](https://apple.github.io/foundationdb/queues.html):
//! a first-in-first-out queue shared by many clients acting concurrently.
//!
//! Each item is one FoundationDB key, `subspace / (index, random)`
//! (tuple-encoded), whose value is the item itself. This is the layout of the
//! official Python and Java recipes.
//!
//! - Items are ordered by `index`, an integer one above the last index in use,
//!   so the order of the keys is the FIFO order: the next item to dequeue is
//!   the first key of the subspace, found by a range read with `limit = 1`,
//!   and no head or tail pointer is stored.
//! - `enqueue` reads the last index with a *snapshot* read (`limit = 1`,
//!   reverse), so it adds no read conflict range: concurrent enqueues never
//!   conflict. Two of them may pick the same index; the 20 random bytes after
//!   it keep their keys distinct, and their relative order is random, which is
//!   fine since they were concurrent.
//! - `dequeue` reads the first item with a regular read and clears it, so two
//!   clients can never both dequeue the same item: one of them conflicts and
//!   retries. Under heavy dequeue contention, the recipe's extension stages
//!   dequeue requests to cut these conflicts; this example keeps the basic
//!   pattern.
//!
//! Every method takes a [`Transaction`], so queue operations compose with
//! other reads and writes in one transaction: run them inside [`Database::run`].

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use foundationdb::future::FdbValue;
use foundationdb::tuple::{Bytes, Subspace};
use foundationdb::{Database, FdbBindingError, RangeOption, Transaction};

/// Number of random bytes appended to the index of each item, as in the
/// official recipes.
const RANDOM_BYTES: usize = 20;

/// A FIFO queue of byte strings stored in its own subspace.
struct Queue {
    subspace: Subspace,
}

impl Queue {
    fn new(subspace: Subspace) -> Self {
        Self { subspace }
    }

    /// Remove every item.
    fn clear(&self, trx: &Transaction) {
        trx.clear_subspace_range(&self.subspace);
    }

    /// Add `value` at the back of the queue. Reads only at snapshot
    /// isolation, so it never conflicts with other enqueues.
    async fn enqueue(&self, trx: &Transaction, value: &[u8]) -> Result<(), FdbBindingError> {
        let index = self.last_index(trx).await? + 1;
        let random: [u8; RANDOM_BYTES] = rand::random();
        let key = self.subspace.pack(&(index, Bytes::from(&random[..])));
        trx.set(&key, value);
        Ok(())
    }

    /// Remove and return the item at the front of the queue, or `None` when
    /// the queue is empty.
    async fn dequeue(&self, trx: &Transaction) -> Result<Option<Vec<u8>>, FdbBindingError> {
        Ok(self.first_item(trx).await?.map(|item| {
            trx.clear(item.key());
            item.value().to_vec()
        }))
    }

    /// Return the item at the front of the queue without removing it.
    async fn peek(&self, trx: &Transaction) -> Result<Option<Vec<u8>>, FdbBindingError> {
        Ok(self
            .first_item(trx)
            .await?
            .map(|item| item.value().to_vec()))
    }

    /// The first key-value pair of the subspace, read with a regular read so
    /// that a concurrent dequeue of the same item conflicts.
    async fn first_item(&self, trx: &Transaction) -> Result<Option<FdbValue>, FdbBindingError> {
        let opt = RangeOption {
            limit: Some(1),
            ..RangeOption::from(&self.subspace)
        };
        Ok(trx.get_range(&opt, 1, false).await?.into_iter().next())
    }

    /// The index of the last item, or 0 when the queue is empty. A snapshot
    /// read: enqueues must not conflict with each other.
    async fn last_index(&self, trx: &Transaction) -> Result<i64, FdbBindingError> {
        let opt = RangeOption {
            limit: Some(1),
            reverse: true,
            ..RangeOption::from(&self.subspace)
        };
        match trx.get_range(&opt, 1, true).await?.iter().next() {
            None => Ok(0),
            Some(item) => {
                let (index, _random) = self
                    .subspace
                    .unpack::<(i64, Bytes)>(item.key())
                    .map_err(FdbBindingError::PackError)?;
                Ok(index)
            }
        }
    }
}

const LINE: [&str; 13] = [
    "Alice", "Bob", "Carol", "Dave", "Eve", "Frank", "George", "Harry", "Ian", "Jack", "Liz",
    "Mary", "Nathan",
];

const PRODUCERS: usize = 8;
const ITEMS_PER_PRODUCER: usize = 25;
const CONSUMERS: usize = 4;

async fn enqueue_str(db: &Database, queue: &Queue, value: &str) -> Result<(), FdbBindingError> {
    db.run(|trx, _maybe_committed| async move { queue.enqueue(&trx, value.as_bytes()).await })
        .await
}

async fn dequeue_str(db: &Database, queue: &Queue) -> Result<Option<String>, FdbBindingError> {
    let value = db
        .run(|trx, _maybe_committed| async move { queue.dequeue(&trx).await })
        .await?;
    Ok(value.map(|bytes| String::from_utf8(bytes).expect("the example only enqueues UTF-8")))
}

/// Dequeue until the queue is empty.
async fn drain(db: &Database, queue: &Queue) -> Result<Vec<String>, FdbBindingError> {
    let mut items = Vec::new();
    while let Some(item) = dequeue_str(db, queue).await? {
        items.push(item);
    }
    Ok(items)
}

#[tokio::main]
async fn main() -> Result<(), FdbBindingError> {
    foundationdb::boot().expect("failed to initialize FoundationDB");
    let db = Arc::new(Database::new(None)?);
    let queue = Arc::new(Queue::new(Subspace::all().subspace(&"queue-example")));

    db.run(|trx, _maybe_committed| {
        let queue = queue.clone();
        async move {
            queue.clear(&trx);
            Ok::<_, FdbBindingError>(())
        }
    })
    .await?;

    // Items come out in the order they went in.
    for name in LINE {
        enqueue_str(&db, &queue, name).await?;
    }
    let front = db
        .run(|trx, _maybe_committed| {
            let queue = queue.clone();
            async move { queue.peek(&trx).await }
        })
        .await?;
    assert_eq!(front.as_deref(), Some(&b"Alice"[..]));
    let served = drain(&db, &queue).await?;
    println!("served in order: {served:?}");
    assert_eq!(served, LINE);

    // Interleaved enqueues and dequeues keep the FIFO order: new items always
    // go after the ones still waiting.
    for name in &LINE[..5] {
        enqueue_str(&db, &queue, name).await?;
    }
    let mut served = Vec::new();
    for _ in 0..3 {
        served.extend(dequeue_str(&db, &queue).await?);
    }
    for name in &LINE[5..] {
        enqueue_str(&db, &queue, name).await?;
    }
    served.extend(drain(&db, &queue).await?);
    assert_eq!(served, LINE);

    // Several items can be enqueued in one transaction: the snapshot read of
    // the last index sees the transaction's own writes.
    db.run(|trx, _maybe_committed| {
        let queue = queue.clone();
        async move {
            for name in LINE {
                queue.enqueue(&trx, name.as_bytes()).await?;
            }
            Ok::<_, FdbBindingError>(())
        }
    })
    .await?;
    assert_eq!(drain(&db, &queue).await?, LINE);

    // Concurrent producers: enqueues never conflict, so no attempt is retried,
    // and each producer's items stay in its own order.
    let attempts = Arc::new(AtomicUsize::new(0));
    let producers: Vec<_> = (0..PRODUCERS)
        .map(|producer| {
            let (db, queue, attempts) = (db.clone(), queue.clone(), attempts.clone());
            tokio::spawn(async move {
                for item in 0..ITEMS_PER_PRODUCER {
                    let value = format!("{producer}:{item}");
                    db.run(|trx, _maybe_committed| {
                        attempts.fetch_add(1, Ordering::Relaxed);
                        let (queue, value) = (queue.clone(), value.clone());
                        async move { queue.enqueue(&trx, value.as_bytes()).await }
                    })
                    .await?;
                }
                Ok::<_, FdbBindingError>(())
            })
        })
        .collect();
    for producer in producers {
        producer.await.expect("producer panicked")?;
    }
    let enqueues = PRODUCERS * ITEMS_PER_PRODUCER;
    let retries = attempts.load(Ordering::Relaxed) - enqueues;
    println!("{enqueues} concurrent enqueues, {retries} retries");
    assert_eq!(retries, 0);

    let served = drain(&db, &queue).await?;
    assert_eq!(served.len(), enqueues);
    for producer in 0..PRODUCERS {
        let own: Vec<_> = served
            .iter()
            .filter(|value| value.starts_with(&format!("{producer}:")))
            .cloned()
            .collect();
        let expected: Vec<_> = (0..ITEMS_PER_PRODUCER)
            .map(|item| format!("{producer}:{item}"))
            .collect();
        assert_eq!(own, expected);
    }

    // Concurrent consumers: dequeues of the same front item conflict and
    // retry, but every item is served exactly once.
    for item in 0..enqueues {
        enqueue_str(&db, &queue, &item.to_string()).await?;
    }
    let consumers: Vec<_> = (0..CONSUMERS)
        .map(|_| {
            let (db, queue) = (db.clone(), queue.clone());
            tokio::spawn(async move { drain(&db, &queue).await })
        })
        .collect();
    let mut served = HashSet::new();
    for consumer in consumers {
        for item in consumer.await.expect("consumer panicked")? {
            assert!(served.insert(item), "an item was dequeued twice");
        }
    }
    let expected: HashSet<_> = (0..enqueues).map(|item| item.to_string()).collect();
    assert_eq!(served, expected);
    println!("{CONSUMERS} concurrent consumers served {enqueues} items exactly once");

    Ok(())
}
