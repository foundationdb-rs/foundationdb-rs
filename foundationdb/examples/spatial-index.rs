//! The [Spatial Indexing design recipe](https://apple.github.io/foundationdb/spatial-indexing.html):
//! labelled points in the plane, found by axis-aligned rectangle.
//!
//! A point `(x, y)` is stored under its position `z` on a
//! [Z-order curve](https://en.wikipedia.org/wiki/Z-order_curve): the bits of
//! `x` and `y` interleaved, `x` in the even bits and `y` in the odd ones
//! ([`xy_to_z`], and [`z_to_xy`] back). Points close in the plane are mostly
//! close on the curve, and a rectangle lies between the `z` of its low corner
//! and the `z` of its high corner, so a range read over `z` finds every point
//! in it.
//!
//! Two subspaces index each label, the layout of the official Java recipe
//! (`MicroSpatial.java`):
//!
//! - `subspace / "Z" / z / label = ''` finds labels by position,
//! - `subspace / "L" / label / z = ''` finds the position of a label.
//!
//! [`SpatialIndex::set_location`] reads the old position and rewrites both
//! entries in one transaction, so a label is never at two places.
//!
//! Coordinates are `u32`, so `z` uses all 64 bits of a `u64`. Tuple integers
//! sort numerically, so the keys of `Z` sort in `z` order.

use foundationdb::tuple::Subspace;
use foundationdb::{Database, FdbBindingError, KeySelector, RangeOption, Transaction};
use futures::TryStreamExt;

/// A point of the plane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Point {
    x: u32,
    y: u32,
}

/// Every even bit of `z`: the bits of `x`.
const X_BITS: u64 = 0x5555_5555_5555_5555;
/// Every odd bit of `z`: the bits of `y`.
const Y_BITS: u64 = 0xAAAA_AAAA_AAAA_AAAA;

/// How many keys a rectangle query reads at once.
const PAGE: usize = 64;

/// The position of `p` on the Z-order curve: bit `i` of `x` becomes bit
/// `2i` of `z`, bit `i` of `y` becomes bit `2i + 1`.
fn xy_to_z(p: Point) -> u64 {
    spread(p.x) | (spread(p.y) << 1)
}

/// The point at position `z` on the Z-order curve: the inverse of [`xy_to_z`].
fn z_to_xy(z: u64) -> Point {
    Point {
        x: gather(z),
        y: gather(z >> 1),
    }
}

/// The 32 bits of `v` moved to the even bits of a `u64`.
fn spread(v: u32) -> u64 {
    let mut x = u64::from(v);
    x = (x | (x << 16)) & 0x0000_FFFF_0000_FFFF;
    x = (x | (x << 8)) & 0x00FF_00FF_00FF_00FF;
    x = (x | (x << 4)) & 0x0F0F_0F0F_0F0F_0F0F;
    x = (x | (x << 2)) & 0x3333_3333_3333_3333;
    (x | (x << 1)) & X_BITS
}

/// The even bits of `z` packed into 32 bits: the inverse of [`spread`].
fn gather(z: u64) -> u32 {
    let mut x = z & X_BITS;
    x = (x | (x >> 1)) & 0x3333_3333_3333_3333;
    x = (x | (x >> 2)) & 0x0F0F_0F0F_0F0F_0F0F;
    x = (x | (x >> 4)) & 0x00FF_00FF_00FF_00FF;
    x = (x | (x >> 8)) & 0x0000_FFFF_0000_FFFF;
    x = (x | (x >> 16)) & 0x0000_0000_FFFF_FFFF;
    x as u32
}

/// The smallest position above `z` whose point is inside the rectangle from
/// `z_to_xy(zmin)` to `z_to_xy(zmax)`, or `None` when there is none. `zmin`
/// and `zmax` must be the low and high corners.
///
/// This is BIGMIN, from Tropf and Herzog, "Multidimensional Range Search in
/// Dynamically Balanced Trees" (1981): walk the bits from the top, narrowing
/// the rectangle to the half that `z` is in, and remember the low corner of
/// the other half each time it lies above `z`.
fn next_inside(z: u64, zmin: u64, zmax: u64) -> Option<u64> {
    let (mut lo, mut hi) = (zmin, zmax);
    let mut best = None;
    for bit in (0..64).rev() {
        let mask = 1u64 << bit;
        match (z & mask != 0, lo & mask != 0, hi & mask != 0) {
            // The rectangle spans both halves and `z` is in the low one: the
            // high half starts above `z`, so it is a candidate; keep looking
            // in the low half.
            (false, false, true) => {
                best = Some(load_ones(lo, bit));
                hi = load_zeros(hi, bit);
            }
            // The whole rectangle is above `z`: its low corner is the answer.
            (false, true, _) => return Some(lo),
            // The whole rectangle is below `z`: the last candidate, if any.
            (true, _, false) => return best,
            // `z` is in the high half: continue there.
            (true, false, true) => lo = load_ones(lo, bit),
            // Both bounds agree with `z` on this bit.
            _ => {}
        }
    }
    // `z` is inside the rectangle: the next point inside is the last candidate.
    best
}

/// The bits below `bit` that belong to the same coordinate as `bit`.
fn lower_same(bit: u32) -> u64 {
    let same = if bit % 2 == 0 { X_BITS } else { Y_BITS };
    ((1u64 << bit) - 1) & same
}

/// `z` with `bit` set and the lower bits of its coordinate cleared: the low
/// corner of the upper half.
fn load_ones(z: u64, bit: u32) -> u64 {
    (z | (1u64 << bit)) & !lower_same(bit)
}

/// `z` with `bit` cleared and the lower bits of its coordinate set: the high
/// corner of the lower half.
fn load_zeros(z: u64, bit: u32) -> u64 {
    (z & !(1u64 << bit)) | lower_same(bit)
}

/// A spatial index stored in its own subspace, which it owns.
struct SpatialIndex {
    z_label: Subspace,
    label_z: Subspace,
}

impl SpatialIndex {
    fn new(subspace: &Subspace) -> Self {
        Self {
            z_label: subspace.subspace(&"Z"),
            label_z: subspace.subspace(&"L"),
        }
    }

    /// The positions stored for `label`: one when the index is consistent.
    async fn positions(&self, trx: &Transaction, label: &str) -> Result<Vec<u64>, FdbBindingError> {
        let label_subspace = self.label_z.subspace(&label);
        let kvs: Vec<_> = trx
            .get_ranges_keyvalues(RangeOption::from(label_subspace.range()), false)
            .try_collect()
            .await?;
        kvs.iter()
            .map(|kv| {
                label_subspace
                    .unpack::<u64>(kv.key())
                    .map_err(FdbBindingError::PackError)
            })
            .collect()
    }

    /// Put `label` at `p`, moving it when it was elsewhere.
    async fn set_location(
        &self,
        trx: &Transaction,
        label: &str,
        p: Point,
    ) -> Result<(), FdbBindingError> {
        self.remove(trx, label).await?;
        let z = xy_to_z(p);
        trx.set(&self.label_z.pack(&(label, z)), &[]);
        trx.set(&self.z_label.pack(&(z, label)), &[]);
        Ok(())
    }

    /// Where `label` is, or `None` when it is not in the index.
    async fn location(
        &self,
        trx: &Transaction,
        label: &str,
    ) -> Result<Option<Point>, FdbBindingError> {
        Ok(self
            .positions(trx, label)
            .await?
            .first()
            .map(|&z| z_to_xy(z)))
    }

    /// Take `label` out of the index. Nothing happens when it is not there.
    async fn remove(&self, trx: &Transaction, label: &str) -> Result<(), FdbBindingError> {
        for z in self.positions(trx, label).await? {
            trx.clear(&self.z_label.pack(&(z, label)));
        }
        trx.clear_subspace_range(&self.label_z.subspace(&label));
        Ok(())
    }

    /// The labels inside the rectangle with corners `a` and `b`, edges
    /// included, in `z` order (labels at the same point in label order).
    ///
    /// The stretch of the curve between the corners also leaves the rectangle
    /// and comes back. The read goes along it a page at a time; at the first
    /// key outside, it jumps to the next position back inside
    /// ([`next_inside`]), so it skips the stretches outside instead of reading
    /// them.
    async fn in_rect(
        &self,
        trx: &Transaction,
        a: Point,
        b: Point,
    ) -> Result<Vec<(String, Point)>, FdbBindingError> {
        let lo = Point {
            x: a.x.min(b.x),
            y: a.y.min(b.y),
        };
        let hi = Point {
            x: a.x.max(b.x),
            y: a.y.max(b.y),
        };
        let (zmin, zmax) = (xy_to_z(lo), xy_to_z(hi));
        let inside = |p: Point| (lo.x..=hi.x).contains(&p.x) && (lo.y..=hi.y).contains(&p.y);

        let (_, end) = self.z_label.subspace(&zmax).range();
        let mut from = KeySelector::first_greater_or_equal(self.z_label.pack(&zmin));
        let mut found = Vec::new();
        loop {
            let opt = RangeOption {
                limit: Some(PAGE),
                ..RangeOption::from((from, KeySelector::first_greater_or_equal(end.clone())))
            };
            let page = trx.get_range(&opt, 1, false).await?;
            let mut jump = None;
            for kv in page.iter() {
                let (z, label): (u64, String) = self
                    .z_label
                    .unpack(kv.key())
                    .map_err(FdbBindingError::PackError)?;
                let p = z_to_xy(z);
                if !inside(p) {
                    jump = Some(next_inside(z, zmin, zmax));
                    break;
                }
                found.push((label, p));
            }
            from = match jump {
                Some(Some(z)) => KeySelector::first_greater_or_equal(self.z_label.pack(&z)),
                // Left the rectangle with nothing inside further along.
                Some(None) => return Ok(found),
                None => match page.last() {
                    Some(last) if page.more() => {
                        KeySelector::first_greater_than(last.key().to_vec())
                    }
                    _ => return Ok(found),
                },
            };
        }
    }
}

/// A small deterministic generator for the self-check (xorshift64).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

#[tokio::main]
async fn main() -> Result<(), FdbBindingError> {
    // The curve: bits interleave, and decoding inverts encoding.
    assert_eq!(xy_to_z(Point { x: 0b11, y: 0b00 }), 0b0101);
    assert_eq!(xy_to_z(Point { x: 0b00, y: 0b11 }), 0b1010);
    let far = Point {
        x: u32::MAX,
        y: 0x8000_0001,
    };
    assert_eq!(z_to_xy(xy_to_z(far)), far);

    // `next_inside` against a scan of every position of a 16 x 16 grid.
    let (lo, hi) = (Point { x: 3, y: 5 }, Point { x: 10, y: 9 });
    let (zmin, zmax) = (xy_to_z(lo), xy_to_z(hi));
    for z in 0..256u64 {
        let expected = (z + 1..=zmax).find(|&c| {
            let p = z_to_xy(c);
            (lo.x..=hi.x).contains(&p.x) && (lo.y..=hi.y).contains(&p.y)
        });
        assert_eq!(next_inside(z, zmin, zmax), expected, "z = {z}");
    }

    foundationdb::boot().expect("failed to initialize FoundationDB");
    let db = Database::new(None)?;

    let subspace = Subspace::all().subspace(&"spatial-index-example");
    let index = SpatialIndex::new(&subspace);
    let (subspace, index) = (&subspace, &index);

    db.run(|trx, _maybe_committed| async move {
        trx.clear_subspace_range(subspace);
        index
            .set_location(&trx, "cafe", Point { x: 2, y: 3 })
            .await?;
        index
            .set_location(&trx, "museum", Point { x: 7, y: 1 })
            .await?;
        index
            .set_location(&trx, "park", Point { x: 4, y: 6 })
            .await?;
        index
            .set_location(&trx, "station", Point { x: 12, y: 12 })
            .await?;
        Ok::<_, FdbBindingError>(())
    })
    .await?;

    let rect =
        |a, b| db.run(move |trx, _maybe_committed| async move { index.in_rect(&trx, a, b).await });
    let names = |found: Vec<(String, Point)>| -> Vec<String> {
        let mut names: Vec<_> = found.into_iter().map(|(label, _)| label).collect();
        names.sort();
        names
    };

    let around = rect(Point { x: 0, y: 0 }, Point { x: 7, y: 6 }).await?;
    println!("in (0, 0)..(7, 6): {around:?}");
    assert_eq!(names(around), ["cafe", "museum", "park"]);

    // Moving a label rewrites both entries: the old position no longer finds it.
    db.run(|trx, _maybe_committed| async move {
        index
            .set_location(&trx, "park", Point { x: 11, y: 13 })
            .await
    })
    .await?;
    let park = db
        .run(|trx, _maybe_committed| async move { index.location(&trx, "park").await })
        .await?;
    assert_eq!(park, Some(Point { x: 11, y: 13 }));
    let around = rect(Point { x: 7, y: 6 }, Point { x: 0, y: 0 }).await?;
    assert_eq!(names(around), ["cafe", "museum"]);
    let corner = rect(Point { x: 10, y: 10 }, Point { x: 15, y: 15 }).await?;
    assert_eq!(names(corner), ["park", "station"]);

    db.run(|trx, _maybe_committed| async move { index.remove(&trx, "station").await })
        .await?;
    let corner = rect(Point { x: 10, y: 10 }, Point { x: 15, y: 15 }).await?;
    assert_eq!(names(corner), ["park"]);

    // Self-check: random points, some with coordinates above `i32::MAX` so
    // that `z` uses the top bit, and random rectangles, compared with a scan
    // of every point.
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let coordinate = |rng: &mut Rng| {
        let v = rng.next();
        if v % 4 == 0 {
            u32::MAX - (v >> 40) as u32 % 1000
        } else {
            (v >> 40) as u32 % 1000
        }
    };
    let points: Vec<(String, Point)> = (0..500)
        .map(|i| {
            let p = Point {
                x: coordinate(&mut rng),
                y: coordinate(&mut rng),
            };
            (format!("p{i:03}"), p)
        })
        .collect();
    let points = &points;
    db.run(|trx, _maybe_committed| async move {
        trx.clear_subspace_range(subspace);
        for (label, p) in points {
            index.set_location(&trx, label, *p).await?;
        }
        Ok::<_, FdbBindingError>(())
    })
    .await?;
    for _ in 0..50 {
        let a = Point {
            x: coordinate(&mut rng),
            y: coordinate(&mut rng),
        };
        let b = Point {
            x: coordinate(&mut rng),
            y: coordinate(&mut rng),
        };
        let (x, y) = (a.x.min(b.x)..=a.x.max(b.x), a.y.min(b.y)..=a.y.max(b.y));
        let mut expected: Vec<_> = points
            .iter()
            .filter(|(_, p)| x.contains(&p.x) && y.contains(&p.y))
            .cloned()
            .collect();
        expected.sort_by_key(|(label, p)| (xy_to_z(*p), label.clone()));
        assert_eq!(rect(a, b).await?, expected, "rectangle {a:?} {b:?}");
    }
    println!("50 random rectangles over 500 points match a full scan");

    db.run(|trx, _maybe_committed| async move {
        trx.clear_subspace_range(subspace);
        Ok::<_, FdbBindingError>(())
    })
    .await?;
    Ok(())
}
