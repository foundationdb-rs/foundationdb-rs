//! The [Segmented Range Reads design recipe](https://apple.github.io/foundationdb/segmented-range-reads.html):
//! walk a range in sub-ranges ("segments") whose size the application picks,
//! instead of letting the streaming mode decide how much each batch holds.
//!
//! Most scans need none of this: [`Transaction::get_ranges_keyvalues`] with a
//! well-chosen [`StreamingMode`] already batches efficiently. Segments help
//! when the data model itself is made of blocks, say blocks of `N` rows, and
//! the application wants to handle `M` blocks at a time, so `N x M` rows per
//! read.
//!
//! - A segment is one [`Transaction::get_range`] call in
//!   [`StreamingMode::Exact`] mode with `limit` set to the segment size: the
//!   whole segment comes back in a single round trip, and `more()` says whether
//!   the range goes on, so the last segment needs no extra empty read.
//! - The next segment starts right after the last key read (before it, when
//!   reading in reverse). That key is all the state there is, so segments can
//!   be read in one transaction or each in its own: a scan too long for the
//!   five second transaction limit resumes in a new transaction from the last
//!   key it saw.
//! - `target_bytes` is an optional soft cap on the bytes of a segment. The
//!   storage server counts each row as its key, its value and 24 bytes of
//!   overhead, and always returns at least one row, so a segment may end up
//!   shorter than `limit` rows.
//! - The recipe's *parallel retrieval* extension cuts the range at the split
//!   points FoundationDB computes from its byte sample
//!   ([`Transaction::get_range_split_points`], FoundationDB 7.0+), then reads
//!   the sub-ranges concurrently, each in its own transaction.

use foundationdb::future::FdbValues;
use foundationdb::options::StreamingMode;
use foundationdb::tuple::Subspace;
use foundationdb::{Database, FdbBindingError, FdbResult, KeySelector, RangeOption, Transaction};
use futures::future::try_join_all;

/// Error code of `unsupported_operation`, returned by functions the loaded
/// `libfdb_c` does not have.
const UNSUPPORTED_OPERATION: i32 = 2108;

/// A row read from the database.
type Row = (Vec<u8>, Vec<u8>);

/// How to cut the range `[begin, end)` into segments.
#[derive(Clone)]
struct SegmentedRange {
    begin: Vec<u8>,
    end: Vec<u8>,
    /// Rows per segment. Must be positive.
    limit: usize,
    /// Soft cap on the bytes of a segment, `0` for none.
    target_bytes: usize,
    /// Read from the end of the range towards its beginning.
    reverse: bool,
    /// Read at snapshot isolation (no read conflict ranges).
    snapshot: bool,
}

/// One segment: its rows, and where the next segment starts.
struct Segment {
    rows: Vec<Row>,
    /// The last key read, to pass to the next [`SegmentedRange::read`], or
    /// `None` when this segment reached the end of the range.
    resume_after: Option<Vec<u8>>,
}

impl SegmentedRange {
    fn new(begin: Vec<u8>, end: Vec<u8>, limit: usize) -> Self {
        assert!(limit > 0, "a segment holds at least one row");
        Self {
            begin,
            end,
            limit,
            target_bytes: 0,
            reverse: false,
            snapshot: false,
        }
    }

    /// Reads the segment that follows the key `after` (`None` for the first
    /// segment) in one round trip.
    async fn read(&self, trx: &Transaction, after: Option<&[u8]>) -> FdbResult<Segment> {
        let (begin, end) = match (after, self.reverse) {
            (None, _) => (
                KeySelector::first_greater_or_equal(self.begin.as_slice()),
                KeySelector::first_greater_or_equal(self.end.as_slice()),
            ),
            // Forward: everything strictly after the last key read.
            (Some(last), false) => (
                KeySelector::first_greater_than(last),
                KeySelector::first_greater_or_equal(self.end.as_slice()),
            ),
            // Reverse: everything strictly before the last key read.
            (Some(last), true) => (
                KeySelector::first_greater_or_equal(self.begin.as_slice()),
                KeySelector::first_greater_or_equal(last),
            ),
        };
        let opt = RangeOption {
            begin,
            end,
            limit: Some(self.limit),
            target_bytes: self.target_bytes,
            mode: StreamingMode::Exact,
            reverse: self.reverse,
            ..RangeOption::default()
        };
        let kvs: FdbValues = trx.get_range(&opt, 1, self.snapshot).await?;
        let rows: Vec<Row> = kvs
            .iter()
            .map(|kv| (kv.key().to_vec(), kv.value().to_vec()))
            .collect();
        let resume_after = match rows.last() {
            Some((key, _)) if kvs.more() => Some(key.clone()),
            _ => None,
        };
        Ok(Segment { rows, resume_after })
    }

    /// Reads every segment of the range in `trx`, in order. This is the
    /// recipe's `get_range_limited`.
    async fn read_all(&self, trx: &Transaction) -> FdbResult<Vec<Vec<Row>>> {
        let mut segments = Vec::new();
        let mut after = None;
        loop {
            let segment = self.read(trx, after.as_deref()).await?;
            if !segment.rows.is_empty() {
                segments.push(segment.rows);
            }
            match segment.resume_after {
                Some(last) => after = Some(last),
                None => return Ok(segments),
            }
        }
    }

    /// Reads every segment, each in its own transaction, so the whole scan is
    /// not bound by the five second transaction limit. The segments do not
    /// see one consistent snapshot of the range: rows written between two
    /// transactions show up in the later segments only.
    async fn read_all_across_transactions(
        &self,
        db: &Database,
    ) -> Result<Vec<Vec<Row>>, FdbBindingError> {
        let mut segments = Vec::new();
        let mut after: Option<Vec<u8>> = None;
        loop {
            let after_ref = after.as_deref();
            let segment = db
                .run(|trx, _maybe_committed| async move {
                    Ok::<_, FdbBindingError>(self.read(&trx, after_ref).await?)
                })
                .await?;
            if !segment.rows.is_empty() {
                segments.push(segment.rows);
            }
            match segment.resume_after {
                Some(last) => after = Some(last),
                None => return Ok(segments),
            }
        }
    }

    /// Cuts the range into sub-ranges of about `chunk_bytes` bytes each, at
    /// the split points of FoundationDB's byte sample. With a `libfdb_c`
    /// older than 7.0, which cannot compute split points, the range is one
    /// sub-range.
    async fn split(&self, trx: &Transaction, chunk_bytes: i64) -> FdbResult<Vec<SegmentedRange>> {
        let points: Vec<Vec<u8>> = match trx
            .get_range_split_points(&self.begin, &self.end, chunk_bytes)
            .await
        {
            Ok(keys) => keys.iter().map(|k| k.key().to_vec()).collect(),
            Err(e) if e.code() == UNSUPPORTED_OPERATION => Vec::new(),
            Err(e) => return Err(e),
        };
        // The split points include the begin and end of the range; make sure
        // the sub-ranges cover exactly [begin, end) whatever comes back.
        let mut bounds = vec![self.begin.clone()];
        bounds.extend(
            points
                .into_iter()
                .filter(|p| *p > self.begin && *p < self.end),
        );
        bounds.push(self.end.clone());
        bounds.dedup();
        Ok(bounds
            .windows(2)
            .map(|w| SegmentedRange {
                begin: w[0].clone(),
                end: w[1].clone(),
                ..self.clone()
            })
            .collect())
    }
}

/// Reads the range in parallel: split it, then read each sub-range in its own
/// transactions, concurrently. The rows come back in key order.
async fn read_parallel(
    db: &Database,
    range: &SegmentedRange,
    chunk_bytes: i64,
) -> Result<(usize, Vec<Row>), FdbBindingError> {
    let parts = db
        .run(|trx, _maybe_committed| async move {
            Ok::<_, FdbBindingError>(range.split(&trx, chunk_bytes).await?)
        })
        .await?;
    let reads = parts
        .iter()
        .map(|part| part.read_all_across_transactions(db));
    let rows = try_join_all(reads)
        .await?
        .into_iter()
        .flatten()
        .flatten()
        .collect();
    Ok((parts.len(), rows))
}

/// Blocks of `ROWS_PER_BLOCK` rows; the application handles `BLOCKS_PER_SEGMENT`
/// blocks at a time.
const BLOCKS: i64 = 40;
const ROWS_PER_BLOCK: i64 = 10;
const BLOCKS_PER_SEGMENT: i64 = 3;

#[tokio::main]
async fn main() -> Result<(), FdbBindingError> {
    foundationdb::boot().expect("failed to initialize FoundationDB");
    let db = Database::new(None)?;

    let space = Subspace::all().subspace(&"segmented-range-reads-example");
    let space = &space;

    // Row (block, item) of every block, a small value each.
    db.run(|trx, _maybe_committed| async move {
        trx.clear_subspace_range(space);
        for block in 0..BLOCKS {
            for item in 0..ROWS_PER_BLOCK {
                trx.set(
                    &space.pack(&(block, item)),
                    format!("value {block}.{item}").as_bytes(),
                );
            }
        }
        Ok::<_, FdbBindingError>(())
    })
    .await?;
    let total = (BLOCKS * ROWS_PER_BLOCK) as usize;

    let (begin, end) = space.range();
    let range = SegmentedRange::new(begin, end, (ROWS_PER_BLOCK * BLOCKS_PER_SEGMENT) as usize);
    let range = &range;

    // Forward, in one transaction: 40 blocks of 10 rows, 3 blocks at a time,
    // so 13 full segments of 30 rows and a last one of 10.
    let segments = db
        .run(|trx, _maybe_committed| async move {
            Ok::<_, FdbBindingError>(range.read_all(&trx).await?)
        })
        .await?;
    let sizes: Vec<usize> = segments.iter().map(Vec::len).collect();
    println!("forward segment sizes: {sizes:?}");
    assert_eq!(sizes.len(), 14);
    assert!(sizes[..13].iter().all(|&n| n == 30));
    assert_eq!(sizes[13], 10);
    let forward: Vec<Row> = segments.into_iter().flatten().collect();
    assert_eq!(forward.len(), total);
    assert!(
        forward.windows(2).all(|w| w[0].0 < w[1].0),
        "rows in key order"
    );
    // Each segment starts on a block boundary.
    let (block, item): (i64, i64) = space
        .unpack(&forward[30].0)
        .map_err(FdbBindingError::PackError)?;
    assert_eq!((block, item), (3, 0));

    // Reverse: the same rows, from the last key to the first.
    let reverse_range = SegmentedRange {
        reverse: true,
        snapshot: true,
        ..range.clone()
    };
    let reverse_range = &reverse_range;
    let reverse: Vec<Row> = db
        .run(|trx, _maybe_committed| async move {
            Ok::<_, FdbBindingError>(reverse_range.read_all(&trx).await?)
        })
        .await?
        .into_iter()
        .flatten()
        .collect();
    let mut expected = forward.clone();
    expected.reverse();
    assert_eq!(reverse, expected);

    // A byte cap smaller than 30 rows makes segments shorter than `limit`.
    let capped_range = SegmentedRange {
        target_bytes: 500,
        ..range.clone()
    };
    let capped = capped_range.read_all_across_transactions(&db).await?;
    let sizes: Vec<usize> = capped.iter().map(Vec::len).collect();
    println!("segment sizes with a 500 byte cap: {sizes:?}");
    assert!(sizes.iter().all(|&n| (1..30).contains(&n)));
    assert_eq!(capped.into_iter().flatten().collect::<Vec<_>>(), forward);

    // Parallel retrieval. A tiny chunk size asks for as many split points as
    // the byte sample knows of; on a small data set that may be none at all.
    let (parts, parallel) = read_parallel(&db, range, 1_000).await?;
    println!(
        "parallel read over {parts} sub-range(s): {} rows",
        parallel.len()
    );
    assert_eq!(parallel, forward);

    db.run(|trx, _maybe_committed| async move {
        trx.clear_subspace_range(space);
        Ok::<_, FdbBindingError>(())
    })
    .await?;
    Ok(())
}
