//! The [Tables design recipe](https://apple.github.io/foundationdb/tables.html):
//! a sparse two-dimensional table with labeled rows and columns, where one
//! cell, a whole row or a whole column can each be read efficiently.
//!
//! Each cell is stored twice, once in row order and once in column order, as
//! in the official Python recipe (all keys tuple-encoded):
//!
//! - `subspace / "R" / row / column = (value,)`
//! - `subspace / "C" / column / row = (value,)`
//!
//! An unset cell takes no space, so a table can have many rows and columns.
//! Reading a row is one range read of the row index, reading a column one range
//! read of the column index.
//!
//! The Python recipe's `set_row` clears the old row in the row index only, so
//! the column index keeps entries for the cells the new row leaves out: a
//! column read still finds them. Here `set_row` (and `set_column`) first read
//! the cells being replaced and clear their entries in both indexes, so the
//! two indexes always hold the same cells.

use foundationdb::tuple::{Subspace, TuplePack, TupleUnpack};
use foundationdb::{Database, FdbBindingError, RangeOption, Transaction};
use futures::TryStreamExt;

/// A table stored in its own subspace.
struct Table {
    subspace: Subspace,
    row_index: Subspace,
    col_index: Subspace,
}

impl Table {
    fn new(subspace: Subspace) -> Self {
        Self {
            row_index: subspace.subspace(&"R"),
            col_index: subspace.subspace(&"C"),
            subspace,
        }
    }

    /// Set one cell, in both indexes.
    fn set_cell<R: TuplePack, C: TuplePack, V: TuplePack>(
        &self,
        trx: &Transaction,
        row: &R,
        column: &C,
        value: &V,
    ) {
        let value = (value,).pack_to_vec();
        trx.set(&self.row_index.subspace(row).pack(column), &value);
        trx.set(&self.col_index.subspace(column).pack(row), &value);
    }

    /// Clear one cell, in both indexes.
    fn clear_cell<R: TuplePack, C: TuplePack>(&self, trx: &Transaction, row: &R, column: &C) {
        trx.clear(&self.row_index.subspace(row).pack(column));
        trx.clear(&self.col_index.subspace(column).pack(row));
    }

    /// The value of one cell, or `None` if it is unset.
    async fn get_cell<R, C, V>(
        &self,
        trx: &Transaction,
        row: &R,
        column: &C,
    ) -> Result<Option<V>, FdbBindingError>
    where
        R: TuplePack,
        C: TuplePack,
        V: for<'de> TupleUnpack<'de>,
    {
        match trx
            .get(&self.row_index.subspace(row).pack(column), false)
            .await?
        {
            None => Ok(None),
            Some(bytes) => Ok(Some(unpack_value(&bytes)?)),
        }
    }

    /// The set cells of `row`, as `(column, value)` in column order.
    async fn get_row<R, C, V>(
        &self,
        trx: &Transaction,
        row: &R,
    ) -> Result<Vec<(C, V)>, FdbBindingError>
    where
        R: TuplePack,
        C: for<'de> TupleUnpack<'de>,
        V: for<'de> TupleUnpack<'de>,
    {
        read_line(trx, &self.row_index.subspace(row)).await
    }

    /// The set cells of `column`, as `(row, value)` in row order.
    async fn get_column<C, R, V>(
        &self,
        trx: &Transaction,
        column: &C,
    ) -> Result<Vec<(R, V)>, FdbBindingError>
    where
        C: TuplePack,
        R: for<'de> TupleUnpack<'de>,
        V: for<'de> TupleUnpack<'de>,
    {
        read_line(trx, &self.col_index.subspace(column)).await
    }

    /// Clear every cell of `row`, in both indexes. Reads the row to find the
    /// column entries to clear.
    async fn clear_row<R: TuplePack>(
        &self,
        trx: &Transaction,
        row: &R,
    ) -> Result<(), FdbBindingError> {
        clear_line(trx, &self.row_index.subspace(row), &self.col_index, row).await
    }

    /// Clear every cell of `column`, in both indexes.
    async fn clear_column<C: TuplePack>(
        &self,
        trx: &Transaction,
        column: &C,
    ) -> Result<(), FdbBindingError> {
        clear_line(
            trx,
            &self.col_index.subspace(column),
            &self.row_index,
            column,
        )
        .await
    }

    /// Replace `row` with `cells`: the cells of the old row that `cells` leaves
    /// out are cleared, in both indexes.
    async fn set_row<R, C, V>(
        &self,
        trx: &Transaction,
        row: &R,
        cells: &[(C, V)],
    ) -> Result<(), FdbBindingError>
    where
        R: TuplePack,
        C: TuplePack,
        V: TuplePack,
    {
        self.clear_row(trx, row).await?;
        for (column, value) in cells {
            self.set_cell(trx, row, column, value);
        }
        Ok(())
    }

    /// Replace `column` with `cells`: the cells of the old column that `cells`
    /// leaves out are cleared, in both indexes.
    async fn set_column<C, R, V>(
        &self,
        trx: &Transaction,
        column: &C,
        cells: &[(R, V)],
    ) -> Result<(), FdbBindingError>
    where
        C: TuplePack,
        R: TuplePack,
        V: TuplePack,
    {
        self.clear_column(trx, column).await?;
        for (row, value) in cells {
            self.set_cell(trx, row, column, value);
        }
        Ok(())
    }
}

/// Decode a cell value, stored as the one-element tuple `(value,)`.
fn unpack_value<V: for<'de> TupleUnpack<'de>>(bytes: &[u8]) -> Result<V, FdbBindingError> {
    let (value,) =
        foundationdb::tuple::unpack::<(V,)>(bytes).map_err(FdbBindingError::PackError)?;
    Ok(value)
}

/// Read one row (or column) of an index: the labels after `line` with their
/// values.
async fn read_line<L, V>(trx: &Transaction, line: &Subspace) -> Result<Vec<(L, V)>, FdbBindingError>
where
    L: for<'de> TupleUnpack<'de>,
    V: for<'de> TupleUnpack<'de>,
{
    let kvs: Vec<_> = trx
        .get_ranges_keyvalues(RangeOption::from(line.range()), false)
        .try_collect()
        .await?;
    kvs.iter()
        .map(|kv| {
            let label = line
                .unpack::<L>(kv.key())
                .map_err(FdbBindingError::PackError)?;
            Ok((label, unpack_value(kv.value())?))
        })
        .collect()
}

/// Clear one row (or column) of an index, `line`, and its entries in the
/// other index, `other`, where `label` is the row (or column) itself.
///
/// The labels are not decoded: a tuple packs as the concatenation of its
/// elements, so the key `line / x` ends with the packed `x`, and the matching
/// entry `other / x / label` is `other`'s prefix, that packed `x`, then the
/// packed `label`. This works whatever the types of the labels.
async fn clear_line<L: TuplePack>(
    trx: &Transaction,
    line: &Subspace,
    other: &Subspace,
    label: &L,
) -> Result<(), FdbBindingError> {
    let label = label.pack_to_vec();
    let kvs: Vec<_> = trx
        .get_ranges_keyvalues(RangeOption::from(line.range()), false)
        .try_collect()
        .await?;
    for kv in &kvs {
        let packed_x = &kv.key()[line.bytes().len()..];
        trx.clear(&[other.bytes(), packed_x, &label].concat());
    }
    trx.clear_subspace_range(line);
    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), FdbBindingError> {
    foundationdb::boot().expect("failed to initialize FoundationDB");
    let db = Database::new(None)?;

    // Scores of players (rows) in games (columns).
    let scores = Table::new(Subspace::all().subspace(&"tables-example"));
    let scores = &scores;

    db.run(|trx, _maybe_committed| async move {
        trx.clear_subspace_range(&scores.subspace);
        scores.set_cell(&trx, &"alice", &"chess", &1200i64);
        scores.set_cell(&trx, &"alice", &"go", &900i64);
        scores.set_cell(&trx, &"bob", &"chess", &1350i64);
        scores.set_cell(&trx, &"carol", &"poker", &40i64);
        Ok::<_, FdbBindingError>(())
    })
    .await?;

    let (cell, missing, alice, chess) = db
        .run(|trx, _maybe_committed| async move {
            Ok::<_, FdbBindingError>((
                scores.get_cell::<_, _, i64>(&trx, &"bob", &"chess").await?,
                scores.get_cell::<_, _, i64>(&trx, &"bob", &"go").await?,
                scores.get_row::<_, String, i64>(&trx, &"alice").await?,
                scores.get_column::<_, String, i64>(&trx, &"chess").await?,
            ))
        })
        .await?;
    println!("bob at chess: {cell:?}, bob at go: {missing:?}");
    println!("alice: {alice:?}");
    println!("chess: {chess:?}");
    assert_eq!(cell, Some(1350));
    assert_eq!(missing, None);
    assert_eq!(
        alice,
        vec![("chess".to_string(), 1200), ("go".to_string(), 900)]
    );
    assert_eq!(
        chess,
        vec![("alice".to_string(), 1200), ("bob".to_string(), 1350)]
    );

    // Replace alice's row: she drops chess and starts poker. Her chess cell is
    // gone from the chess column too, not only from her row.
    let (alice, chess, poker) = db
        .run(|trx, _maybe_committed| async move {
            scores
                .set_row(&trx, &"alice", &[("go", 950i64), ("poker", 15i64)])
                .await?;
            Ok::<_, FdbBindingError>((
                scores.get_row::<_, String, i64>(&trx, &"alice").await?,
                scores.get_column::<_, String, i64>(&trx, &"chess").await?,
                scores.get_column::<_, String, i64>(&trx, &"poker").await?,
            ))
        })
        .await?;
    println!("alice after set_row: {alice:?}");
    println!("chess after set_row: {chess:?}");
    assert_eq!(
        alice,
        vec![("go".to_string(), 950), ("poker".to_string(), 15)]
    );
    assert_eq!(chess, vec![("bob".to_string(), 1350)]);
    assert_eq!(
        poker,
        vec![("alice".to_string(), 15), ("carol".to_string(), 40)]
    );

    // Replace the poker column, then clear one cell and a whole column.
    let (poker, carol, bob, go) = db
        .run(|trx, _maybe_committed| async move {
            scores
                .set_column(&trx, &"poker", &[("dave", 70i64)])
                .await?;
            scores.clear_cell(&trx, &"bob", &"chess");
            scores.clear_column(&trx, &"go").await?;
            Ok::<_, FdbBindingError>((
                scores.get_column::<_, String, i64>(&trx, &"poker").await?,
                scores.get_row::<_, String, i64>(&trx, &"carol").await?,
                scores.get_row::<_, String, i64>(&trx, &"bob").await?,
                scores.get_column::<_, String, i64>(&trx, &"go").await?,
            ))
        })
        .await?;
    assert_eq!(poker, vec![("dave".to_string(), 70)]);
    assert_eq!(carol, vec![]);
    assert_eq!(bob, vec![]);
    assert_eq!(go, vec![]);

    // Both indexes now hold the same single cell: dave at poker.
    let rows = db
        .run(|trx, _maybe_committed| async move {
            Ok::<_, FdbBindingError>((
                scores.get_row::<_, String, i64>(&trx, &"alice").await?,
                scores.get_row::<_, String, i64>(&trx, &"dave").await?,
            ))
        })
        .await?;
    println!("alice and dave at the end: {rows:?}");
    assert_eq!(rows, (vec![], vec![("poker".to_string(), 70)]));

    Ok(())
}
