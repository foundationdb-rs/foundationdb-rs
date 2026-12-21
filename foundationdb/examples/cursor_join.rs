//! A cursor of your own: the join of two indexes, written with the public
//! tools of `foundationdb::cursor` and paged across transactions with
//! [`ScanState`].
//!
//! The data model:
//!
//! * `users/(id) = name`,
//! * `by_city/(city, id) = ""` and `by_decade/(decade, id) = ""`: two indexes,
//!   each ordered by `id` within one value.
//!
//! The query "users of Paris in their thirties" joins the two index ranges on
//! the id. The crate ships no join: it is a query-plan operator, so this
//! example writes one, [`IndexJoin`], following the contract of the module
//! docs:
//!
//! * the stop sticks and carries `End` only when exhausted: [`StickyStop`];
//! * the continuation nests the position of each index, the last entry
//!   consumed from it: [`Continuation::nest`] and
//!   [`Continuation::unnest_array`], where `Start` and `End` fan out to both;
//! * when an index stops before its end (here, on the key-value budget), the
//!   join stops with the weaker reason ([`NoNextReason::weakest`]) and that
//!   index resumes where it stopped, which can be past its last entry
//!   consumed.
//!
//! The leaves are [`KeyValueCursor`]s, so the join inherits their budget
//! checks and their free first item: every page makes progress. The scan runs
//! twice, with a budget of 20 key-values per transaction and in one go, and
//! checks that both give the same users.

use foundationdb::cursor::*;
use foundationdb::future::FdbValue;
use foundationdb::tuple::Subspace;
use foundationdb::*;

/// The ids present in both indexes, in id order. Each index must return its
/// entries ordered by the id, which `id_of` reads from an entry.
struct IndexJoin<A: Cursor, B: Cursor, F> {
    left: Side<A>,
    right: Side<B>,
    id_of: F,
    stopped: StickyStop,
}

/// One index of the join: its cursor, the entry it is on, and where it
/// resumes.
struct Side<C: Cursor> {
    cursor: C,
    head: Option<CursorResult<C::Item>>,
    /// The continuation of the last entry consumed, or of the stop when the
    /// index moved without handing out an entry.
    consumed: Continuation,
}

impl<C: Cursor + Send> Side<C> {
    async fn fill(&mut self) -> Result<(), FdbBindingError> {
        if self.head.is_none() {
            let head = self.cursor.next().await?;
            if let CursorResult::Stop {
                reason,
                continuation,
            } = &head
                && !reason.is_source_exhausted()
            {
                self.consumed = continuation.clone();
            }
            self.head = Some(head);
        }
        Ok(())
    }

    fn stop_reason(&self) -> Option<NoNextReason> {
        self.head.as_ref().and_then(CursorResult::reason)
    }

    fn consume(&mut self) {
        if let Some(CursorResult::Next { continuation, .. }) = self.head.take() {
            self.consumed = continuation;
        }
    }
}

impl<A, B, F> IndexJoin<A, B, F>
where
    A: Cursor,
    B: Cursor,
{
    /// The join resuming at `continuation`; `left` and `right` build each
    /// index cursor from its own continuation.
    fn new(
        continuation: &Continuation,
        left: impl FnOnce(&Continuation) -> Result<A, FdbBindingError>,
        right: impl FnOnce(&Continuation) -> Result<B, FdbBindingError>,
        id_of: F,
    ) -> Result<Self, FdbBindingError> {
        let [l, r] = continuation.unnest_array::<2>()?;
        Ok(Self {
            left: Side {
                cursor: left(&l)?,
                head: None,
                consumed: l,
            },
            right: Side {
                cursor: right(&r)?,
                head: None,
                consumed: r,
            },
            id_of,
            stopped: StickyStop::exhausted_if(continuation.is_end()),
        })
    }

    fn continuation(&self) -> Continuation {
        Continuation::nest(&[&self.left.consumed, &self.right.consumed])
    }
}

impl<A, B, F> Cursor for IndexJoin<A, B, F>
where
    A: Cursor + Send,
    B: Cursor<Item = A::Item> + Send,
    A::Item: Send,
    F: Fn(&A::Item) -> Result<i64, FdbBindingError> + Send,
{
    type Item = i64;

    async fn next(&mut self) -> Result<CursorResult<i64>, FdbBindingError> {
        if let Some(stop) = self.stopped.replay() {
            return Ok(stop);
        }
        loop {
            self.left.fill().await?;
            self.right.fill().await?;
            let reason = match (self.left.stop_reason(), self.right.stop_reason()) {
                // Nothing more can match once one index is exhausted.
                (Some(NoNextReason::SourceExhausted), _)
                | (_, Some(NoNextReason::SourceExhausted)) => Some(NoNextReason::SourceExhausted),
                (Some(l), Some(r)) => Some(l.weakest(r)),
                (l, r) => l.or(r),
            };
            if let Some(reason) = reason {
                let continuation = self.continuation();
                return Ok(self.stopped.stop(reason, continuation));
            }
            let (
                Some(CursorResult::Next { value: l, .. }),
                Some(CursorResult::Next { value: r, .. }),
            ) = (&self.left.head, &self.right.head)
            else {
                unreachable!("both indexes have an entry")
            };
            let (l, r) = ((self.id_of)(l)?, (self.id_of)(r)?);
            match l.cmp(&r) {
                // The index behind skips its entry: it cannot match.
                std::cmp::Ordering::Less => self.left.consume(),
                std::cmp::Ordering::Greater => self.right.consume(),
                std::cmp::Ordering::Equal => {
                    self.left.consume();
                    self.right.consume();
                    return Ok(CursorResult::Next {
                        value: l,
                        continuation: self.continuation(),
                    });
                }
            }
        }
    }
}

struct Model {
    root: Subspace,
    users: Subspace,
    by_city: Subspace,
    by_decade: Subspace,
}

const CITIES: [&str; 3] = ["Paris", "Lyon", "Nantes"];

async fn setup(db: &Database, m: &Model) -> Result<(), FdbBindingError> {
    db.run(|trx, _| async move {
        let (begin, end) = m.root.range();
        trx.clear_range(&begin, &end);
        for id in 0..60i64 {
            let city = CITIES[(id % 3) as usize];
            let decade = 2 + (id * 7) % 40 / 10;
            trx.set(&m.users.pack(&(id,)), format!("user {id}").as_bytes());
            trx.set(&m.by_city.pack(&(city, id)), b"");
            trx.set(&m.by_decade.pack(&(decade, id)), b"");
        }
        Ok::<_, FdbBindingError>(())
    })
    .await
}

/// Users of Paris in their thirties, one page per transaction, each with at
/// most `max_kv` key-values read when it is `Some`.
async fn query(db: &Database, m: &Model, max_kv: Option<u64>) -> Result<Vec<i64>, FdbBindingError> {
    let paris = m.by_city.subspace(&("Paris",));
    let thirties = m.by_decade.subspace(&(3,));
    let budget = ClientBudget {
        max_keys_values_fetched: max_kv,
        ..ClientBudget::default()
    };

    let mut scan = ScanState::from_start();
    let mut ids = Vec::new();
    while !scan.is_exhausted() {
        let (page, found) = db
            .run(|trx, _| {
                let (scan, budget, paris, thirties) = (&scan, &budget, &paris, &thirties);
                async move {
                    trx.set_client_budget(budget.clone());
                    let trx = &*trx;
                    let index = |subspace: &Subspace, c: &Continuation| {
                        Ok(KeyValueCursor::builder(subspace)
                            .continuation(c.clone())
                            .snapshot(true)
                            .build(trx)?)
                    };
                    let join = IndexJoin::new(
                        scan.continuation(),
                        |c| index(paris, c),
                        |c| index(thirties, c),
                        // Both index ranges are `(value, id)`: the id is last.
                        |entry: &FdbValue| {
                            paris
                                .unpack::<(i64,)>(entry.key())
                                .or_else(|_| thirties.unpack::<(i64,)>(entry.key()))
                                .map(|(id,)| id)
                                .map_err(FdbBindingError::PackError)
                        },
                    )?;
                    let mut cursor = scan.track(join);
                    let mut found = Vec::new();
                    while let Some(id) = cursor.try_next().await? {
                        let name = trx.get(&m.users.pack(&(id,)), true).await?;
                        found.push((id, name.map(|v| String::from_utf8_lossy(&v).into_owned())));
                    }
                    Ok::<_, FdbBindingError>((cursor.into_page(), found))
                }
            })
            .await?;
        if max_kv.is_some() {
            println!(
                "  {found:?}, stopped by {:?}, token of {} bytes",
                page.reason(),
                page.continuation().to_bytes().len()
            );
        }
        ids.extend(found.into_iter().map(|(id, _)| id));
        scan.advance(page)?;
    }
    Ok(ids)
}

async fn run_example() -> Result<(), FdbBindingError> {
    let db = Database::default()?;
    let root = Subspace::from("cursor_join_example");
    let m = Model {
        users: root.subspace(&("users",)),
        by_city: root.subspace(&("by_city",)),
        by_decade: root.subspace(&("by_decade",)),
        root,
    };
    setup(&db, &m).await?;

    println!("Users of Paris in their thirties, 20 key-values per transaction:");
    let paged = query(&db, &m, Some(20)).await?;
    let one_go = query(&db, &m, None).await?;
    assert_eq!(paged, one_go, "the pages put together are the one pass");
    println!("Same {} users in one transaction: {one_go:?}", one_go.len());

    db.run(|trx, _| {
        let root = &m.root;
        async move {
            let (begin, end) = root.range();
            trx.clear_range(&begin, &end);
            Ok::<_, FdbBindingError>(())
        }
    })
    .await?;
    Ok(())
}

#[tokio::main]
async fn main() {
    foundationdb::boot().expect("failed to initialize FoundationDB");
    if let Err(e) = run_example().await {
        eprintln!("Error: {e:?}");
        std::process::exit(1);
    }
}
