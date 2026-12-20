//! The commons: one key range that every client writes and scans at the same
//! time (enabled by the `commons` option of the test file).
//!
//! The tables of the rest of the workload have a single writer, so the
//! workload knows exactly what every scan must return. The commons give that
//! up to get real concurrency: other clients insert and clear rows in the
//! range while a scan pages through it, inside their own transactions, and the
//! scanning transaction writes into the range itself (read-your-writes) before
//! it reads. Shard moves and recoveries from the test file land in between.
//!
//! What can still be proven:
//! * the *anchors*, written once by client 0 in `setup()` and never touched
//!   again, come out exactly once each, in order, with their value, from every
//!   scan: a full `ScanState` scan, a concatenation split at an anchor, an
//!   ordered union and an ordered intersection of two overlapping halves;
//! * the keys of a scan are strictly monotonic in the scan direction, across
//!   pages: a resume never goes back nor returns a key twice, whatever was
//!   inserted behind it (the one known exception, an ordered union, is counted
//!   and reported, see `UNION_REEMIT`);
//! * every key is inside the range and well formed.
//!
//! Layout, under `root/("commons",)`: `slot (u16 BE) + b"A"` for an anchor
//! (slots multiple of 4), `slot + b"N" + client + random` for noise, plus the
//! prefix itself (the empty suffix) as an edge key.

use super::*;
use std::sync::atomic::{AtomicU32, Ordering};
use support::strinc;

/// Anchors, at slots `0, 4, 8, ...`.
const ANCHORS: u16 = 48;
/// Noise slots span a bit more than the anchors, the last ones beyond them.
const SLOTS: u16 = ANCHORS * 4 + 8;
const ANCHOR: u8 = b'A';
const NOISE: u8 = b'N';

/// The trace of an ordered union that returned a key behind one it already
/// returned: known behaviour of `Union` across transactions when a child
/// gains a row behind its own position (an open question of the draft).
/// Attempts of a page that still carry its writes; later ones commit read-only.
const INJECT_ATTEMPTS: u32 = 3;
const UNION_REEMIT: &str = "CursorCommonsUnionReemit";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Anchor(u16),
    Noise,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pipeline {
    Leaf,
    Concat,
    Union,
    Intersection,
}

impl CursorWorkload {
    fn commons_prefix(&self) -> Vec<u8> {
        self.root.pack(&("commons",))
    }

    fn commons_span(&self) -> Span {
        let prefix = self.commons_prefix();
        Span {
            end: strinc(&prefix),
            begin: prefix,
        }
    }

    fn slot_key(&self, slot: u16, kind: u8) -> Vec<u8> {
        let mut key = self.commons_prefix();
        key.extend_from_slice(&slot.to_be_bytes());
        key.push(kind);
        key
    }

    fn anchor_key(&self, slot: u16) -> Vec<u8> {
        self.slot_key(slot, ANCHOR)
    }

    /// Every anchor, in key order.
    fn anchor_keys(&self) -> Vec<Vec<u8>> {
        (0..ANCHORS).map(|i| self.anchor_key(i * 4)).collect()
    }

    fn classify(&self, key: &[u8]) -> Option<Kind> {
        let suffix = key.strip_prefix(self.commons_prefix().as_slice())?;
        match suffix {
            [] => Some(Kind::Noise),
            [hi, lo, ANCHOR] => {
                let slot = u16::from_be_bytes([*hi, *lo]);
                (slot % 4 == 0 && slot < ANCHORS * 4).then_some(Kind::Anchor(slot))
            }
            [_, _, NOISE, ..] => Some(Kind::Noise),
            _ => None,
        }
    }

    /// A noise mutation: inserts, clears and clear ranges that never touch an
    /// anchor, at the edges of the range too.
    fn gen_noise(&self) -> Mutation {
        // The table index is meaningless here: noise has no model.
        let slot = match self.rnd(10) {
            0 => 0,
            1 => SLOTS - 1,
            2 => u16::MAX,
            _ => self.rnd(u32::from(SLOTS)) as u16,
        };
        let mut key = self.slot_key(slot, NOISE);
        key.push(self.client_id as u8);
        key.push(self.rnd(4) as u8);
        match self.rnd(10) {
            0..=5 => Mutation::Set(0, key, self.gen_value()),
            6 => Mutation::Set(0, self.commons_prefix(), self.gen_value()),
            7 => Mutation::Clear(0, key),
            8 => Mutation::Clear(0, self.commons_prefix()),
            _ => Mutation::ClearRange(
                0,
                self.slot_key(slot, NOISE),
                self.slot_key(slot, NOISE + 1),
            ),
        }
    }

    pub(crate) async fn commons_setup(&mut self, db: &SimDatabase) {
        if !self.commons || self.client_id != 0 {
            return;
        }
        let anchors: Vec<(Vec<u8>, u16)> = (0..ANCHORS)
            .map(|i| (self.anchor_key(i * 4), i * 4))
            .collect();
        let result = {
            let anchors = &anchors;
            self.shared
                .run(db, |trx, _| async move {
                    for (key, slot) in anchors {
                        trx.set(key, &slot.to_be_bytes());
                    }
                    Ok::<_, FdbBindingError>(())
                })
                .await
        };
        if let Err(error) = result {
            self.error("CursorCommonsSetupFailed", format!("{error:?}"));
        }
    }

    /// Writes noise in its own transaction. Nothing to check: the scans of
    /// the other clients are the ones that must cope with it.
    pub(crate) async fn op_commons_mutate(&mut self, db: &SimDatabase) {
        let mutations: Vec<Mutation> = (0..=self.rnd(6)).map(|_| self.gen_noise()).collect();
        let result = {
            let mutations = &mutations;
            self.shared
                .run(db, |trx, _| async move {
                    apply_noise(&trx, mutations);
                    Ok::<_, FdbBindingError>(())
                })
                .await
        };
        match result {
            Ok(()) => self.bump("commons_mutations"),
            Err(error) => self.run_error("commons_mutate", &error),
        }
    }

    /// Scans the commons across transactions, one page each, with noise
    /// written between the pages (by this client and by the others) and
    /// inside the page transactions themselves.
    pub(crate) async fn op_commons_scan(&mut self, db: &SimDatabase) {
        let pipeline = self.pick(&[
            Pipeline::Leaf,
            Pipeline::Leaf,
            Pipeline::Concat,
            Pipeline::Union,
            Pipeline::Intersection,
        ]);
        let reverse = self.chance(50);
        let span = self.commons_span();
        // Two anchors cut the range: the halves of the merges overlap between
        // them, the concatenation splits at the first one.
        let mut cuts = [
            self.rnd(u32::from(ANCHORS)) as u16 * 4,
            self.rnd(u32::from(ANCHORS)) as u16 * 4,
        ];
        cuts.sort_unstable();
        let low = Span {
            begin: span.begin.clone(),
            end: if pipeline == Pipeline::Concat {
                self.anchor_key(cuts[0])
            } else {
                // The anchor itself belongs to both halves.
                strinc(&self.anchor_key(cuts[1]))
            },
        };
        let high = Span {
            begin: self.anchor_key(cuts[0]),
            end: span.end.clone(),
        };
        let what = match pipeline {
            Pipeline::Leaf => "commons_scan",
            Pipeline::Concat => "commons_concat",
            Pipeline::Union => "commons_union",
            Pipeline::Intersection => "commons_intersection",
        };
        // The anchors the scan owes, in scan order.
        let mut expected: Vec<Vec<u8>> = self
            .anchor_keys()
            .into_iter()
            .filter(|key| match pipeline {
                Pipeline::Intersection => low.contains(key) && high.contains(key),
                _ => true,
            })
            .collect();
        if reverse {
            expected.reverse();
        }

        let plans = self.gen_plans();
        let page_budget = self.gen_page_budget();
        let codec = self.gen_codec();
        let unlimited = PagePlan::unlimited();
        let mut scan = ScanState::range(span.begin.clone(), span.end.clone()).reverse(reverse);
        let mut token = Continuation::Start;
        let mut anchors = Vec::new();
        let mut last: Option<Vec<u8>> = None;
        let mut page_no = 0;
        loop {
            let done = match pipeline {
                Pipeline::Leaf => scan.is_exhausted(),
                _ => token.is_end(),
            };
            if done {
                break;
            }
            let mut plan = if page_no >= page_budget {
                unlimited.clone()
            } else {
                plans[page_no % plans.len()].clone()
            };
            // The commons grow with the noise of every client: read in one
            // transaction, with one row per batch (a tiny target_bytes) under
            // clogging, the range takes longer than the five seconds of a
            // transaction, and the page is retried forever with
            // transaction_too_old (seen on seeds 5014 and 5035). A page
            // always stops on time: this is what the time budget is for.
            //
            // The same goes for a page that writes: the simulator randomizes
            // the knob of how long a write transaction may live, and can lower
            // it near one second. A page that reads for a second and then
            // commits fails with transaction_too_old on every attempt (seed
            // 5043). Its time budget is shorter, and after a few failed
            // attempts it gives up its writes and commits read-only.
            if plan.time.is_none() {
                plan.time = Some(Duration::from_millis(250));
            }
            let plan = &plan;
            // Writes of the page transaction itself, before it reads.
            let inject: Vec<Mutation> = if self.chance(30) {
                (0..=self.rnd(3)).map(|_| self.gen_noise()).collect()
            } else {
                Vec::new()
            };
            let attempts = AtomicU32::new(0);
            let result = {
                let (shared, clock, scan, token, inject, attempts) =
                    (&self.shared, &self.clock, &scan, &token, &inject, &attempts);
                let (span, low, high) = (&span, &low, &high);
                shared
                    .run(db, |trx, _| async move {
                        trx.set_client_budget(plan.budget(clock));
                        if attempts.fetch_add(1, Ordering::Relaxed) < INJECT_ATTEMPTS {
                            apply_noise(&trx, inject);
                        }
                        let trx = &*trx;
                        let merge_key = |kv: &FdbValue| MergeKey {
                            suffix: kv.key().to_vec(),
                            reverse,
                        };
                        let (drained, page) = match pipeline {
                            Pipeline::Leaf => {
                                let start = scan.continuation();
                                let mut cursor = scan.cursor_with(trx, plan.options())?;
                                let drained =
                                    drain(&mut cursor, start, plan.cap, shared, what).await?;
                                check_kv_page(shared, what, span, start, &drained, &cursor, plan);
                                check_budget(
                                    shared,
                                    what,
                                    plan,
                                    drained.items.len(),
                                    drained.stop,
                                    &PageReads::plain_leaf(trx),
                                );
                                let page = cursor.into_page();
                                check_page(shared, what, &page, &drained);
                                (drained, Some(page))
                            }
                            Pipeline::Concat => {
                                let (first, second) =
                                    if reverse { (high, low) } else { (low, high) };
                                let mut cursor = Concat::new(
                                    token,
                                    |c| leaf(trx, first, reverse, c, plan),
                                    |c| leaf(trx, second, reverse, c, plan),
                                )?
                                .limit_rows(plan.wrap_limit);
                                (
                                    drain(&mut cursor, token, plan.cap, shared, what).await?,
                                    None,
                                )
                            }
                            Pipeline::Union | Pipeline::Intersection => {
                                let halves = [low, high];
                                let make = |i: usize, c: &Continuation| {
                                    leaf(trx, halves[i], reverse, c, plan)
                                };
                                let drained = if pipeline == Pipeline::Union {
                                    let mut cursor = Union::new(token, 2, make, merge_key)?
                                        .limit_rows(plan.wrap_limit);
                                    drain(&mut cursor, token, plan.cap, shared, what).await?
                                } else {
                                    let mut cursor = Intersection::new(token, 2, make, merge_key)?
                                        .limit_rows(plan.wrap_limit);
                                    drain(&mut cursor, token, plan.cap, shared, what).await?
                                };
                                (drained, None)
                            }
                        };
                        let rows: Vec<(Vec<u8>, Vec<u8>)> = drained
                            .items
                            .iter()
                            .map(|(kv, _)| (kv.key().to_vec(), kv.value().to_vec()))
                            .collect();
                        Ok::<_, FdbBindingError>((rows, drained.stop, drained.continuation, page))
                    })
                    .await
            };
            let (rows, stop, continuation, page) = match result {
                Ok(result) => result,
                Err(error) => {
                    // Abandoned: nothing is owed for an unfinished scan.
                    self.run_error(what, &error);
                    return;
                }
            };
            self.bump("commons_pages");
            self.bump(reason_counter(stop));
            if page_no > 0 {
                self.bump("commons_resumes");
            }
            // A merge may consume rows without returning any (an intersection
            // skipping what does not match): progress is then its continuation
            // moving. A page that neither returns nor moves would loop forever.
            let moved = match pipeline {
                Pipeline::Leaf => false,
                _ => continuation != token,
            };
            if rows.is_empty() && moved {
                self.bump("commons_pages_moved_without_item");
            }
            if rows.is_empty() && !moved && stop != Some(NoNextReason::SourceExhausted) {
                self.error(
                    "CursorCommonsNoProgress",
                    format!("{what}: page {page_no} stopped by {stop:?} without an item"),
                );
                return;
            }
            for (key, value) in &rows {
                if !span.contains(key) {
                    self.error("CursorCommonsOutOfRange", format!("{what}: {}", hex(key)));
                    return;
                }
                match self.classify(key) {
                    None => {
                        self.error("CursorCommonsMalformedKey", format!("{what}: {}", hex(key)));
                        return;
                    }
                    Some(Kind::Anchor(slot)) => {
                        if value.as_slice() != slot.to_be_bytes() {
                            self.error(
                                "CursorCommonsAnchorValue",
                                format!("{what}: anchor {slot} holds {}", hex(value)),
                            );
                        }
                        anchors.push(key.clone());
                    }
                    Some(Kind::Noise) => self.bump("commons_noise_seen"),
                }
                if let Some(previous) = &last {
                    let ordered = if reverse {
                        key < previous
                    } else {
                        key > previous
                    };
                    if !ordered {
                        if pipeline == Pipeline::Union
                            && matches!(self.classify(key), Some(Kind::Noise))
                        {
                            self.bump("commons_union_reemits");
                            self.context.trace(
                                Severity::Warn,
                                UNION_REEMIT,
                                details![
                                    "Layer" => "Rust",
                                    "Client" => self.client_id,
                                    "Key" => hex(key),
                                    "After" => hex(previous),
                                ],
                            );
                        } else {
                            self.error(
                                "CursorCommonsNotMonotonic",
                                format!(
                                    "{what} reverse {reverse} page {page_no}: {} after {}",
                                    hex(key),
                                    hex(previous)
                                ),
                            );
                            return;
                        }
                    }
                }
                last = Some(key.clone());
            }
            match page {
                Some(page) => {
                    if let Err(error) = scan.advance(page.clone()) {
                        self.error(
                            "CursorPageRefused",
                            format!("{what}: {error:?}: {page:?} on {scan:?}"),
                        );
                        return;
                    }
                }
                None => token = continuation,
            }
            // The token leaves the process and comes back.
            if self.chance(30) {
                let current = match pipeline {
                    Pipeline::Leaf => scan.continuation().clone(),
                    _ => token.clone(),
                };
                match codec.decode(&codec.encode(&current)) {
                    Ok(decoded) if decoded == current => match pipeline {
                        Pipeline::Leaf => {
                            scan = ScanState::range(span.begin.clone(), span.end.clone())
                                .reverse(reverse)
                                .with_continuation(decoded);
                        }
                        _ => token = decoded,
                    },
                    other => {
                        self.error(
                            "CursorCommonsTokenMismatch",
                            format!("{current:?} gave {other:?}"),
                        );
                        return;
                    }
                }
            }
            // The other clients write on their own; this one too, sometimes.
            if self.chance(40) {
                self.op_commons_mutate(db).await;
            }
            page_no += 1;
        }
        if anchors != expected {
            self.error(
                "CursorCommonsAnchorsMismatch",
                format!(
                    "{what} reverse {reverse} cuts {cuts:?}: got {} expected {}",
                    hex_list(&anchors),
                    hex_list(&expected)
                ),
            );
            return;
        }
        self.bump("commons_scans_completed");
        self.bump(match pipeline {
            Pipeline::Leaf => "commons_leaf_scans",
            Pipeline::Concat => "commons_concat_scans",
            Pipeline::Union => "commons_union_scans",
            Pipeline::Intersection => "commons_intersection_scans",
        });
    }

    /// Client 0, in `check()`: the anchors are all there with their value, and
    /// nothing malformed was written.
    pub(crate) async fn check_commons(&mut self, db: &SimDatabase) {
        if !self.commons || self.client_id != 0 {
            return;
        }
        let span = self.commons_span();
        let result = {
            let span = &span;
            self.shared
                .run(db, |trx, _| async move { read_span(&trx, span).await })
                .await
        };
        let rows = match result {
            Ok(rows) => rows,
            Err(error) => {
                self.error("CursorCommonsCheckReadFailed", format!("{error:?}"));
                return;
            }
        };
        let mut anchors = Vec::new();
        for (key, value) in &rows {
            match self.classify(key) {
                Some(Kind::Anchor(slot)) => {
                    if value.as_slice() != slot.to_be_bytes() {
                        self.error("CursorCommonsAnchorValue", format!("check: anchor {slot}"));
                    }
                    anchors.push(key.clone());
                }
                Some(Kind::Noise) => {}
                None => self.error("CursorCommonsMalformedKey", format!("check: {}", hex(key))),
            }
        }
        if anchors != self.anchor_keys() {
            self.error("CursorCommonsAnchorsLost", hex_list(&anchors));
        }
    }
}

fn apply_noise(trx: &Transaction, mutations: &[Mutation]) {
    for mutation in mutations {
        match mutation {
            Mutation::Set(_, key, value) => trx.set(key, value),
            Mutation::Clear(_, key) => trx.clear(key),
            Mutation::ClearRange(_, begin, end) => trx.clear_range(begin, end),
        }
    }
}
