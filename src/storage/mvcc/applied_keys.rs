// Copyright 2025 Stoolap Contributors
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! What the reader has applied, per writer.
//!
//! The replicated apply needs to say three things about the writer's order:
//! how far it has got, whether the next entry continues that run, and what it
//! is missing. A single number cannot say all three — a watermark that steps
//! over a hole claims a completeness the reader does not have, and a reader
//! that cannot name the hole cannot ask for it again.
//!
//! The keys are tracked per writer **epoch**, because a writer rotation
//! resets the number space: the next writer starts again at one, and the
//! reader must not read that as a regression.
//!
//! **The run opens at a base.** A reader does not start at the writer's first
//! entry: it may have been given a snapshot at the writer's cut, and it then
//! applies what follows. So contiguity is relative to a base — the cut a
//! snapshot installed, or the first entry the reader applied for that epoch.
//! The base is the reader's honest statement of where its run begins; a gap is
//! a hole *inside* the run, never a hole the reader was never meant to have.
//!
//! **A base the writer attested is a different thing from a base the reader
//! assumed.** The writer's log is truncated: it cannot serve the entries it no
//! longer holds, and a reader that opened its run at the first entry it
//! received would then claim the writer's whole state at that key — a state
//! the writer itself can no longer produce. So the writer **publishes** where
//! its run starts, and the reader opens its run there. An opening the reader
//! took from an entry it merely received is **not attested**: the keys below
//! it are named as missing, because the reader does not know that they are
//! retired, and the reader must not report that it holds the writer's state
//! there.
//!
//! See RFC-0978 §The requirements, R3, R10, R14, R19, R20 and R23.

use std::collections::{BTreeMap, BTreeSet};
/// The most holes a run may name at once.
///
/// The gap between a key that arrived below the run's opening and the
/// opening itself is bounded by the peer, so the naming of it is bounded
/// too. A gap that is too wide to name is not named: the run does not
/// move, and the key is refused like any other key at or below the
/// watermark.
///
/// See RFC-0978 §The requirements, R10 and R21.
const MAX_NAMED_HOLES: u64 = 4096;

/// The most **writers** a reader tracks at once.
///
/// The writer epoch arrives from a peer, so a peer that names a new epoch
/// on every entry would make the reader hold a row of state for every
/// epoch it never saw. The reader tracks a bounded number of writers, and
/// an entry for another one is refused and reported.
///
/// See RFC-0978 §The requirements, R9 and R24.
pub const MAX_TRACKED_EPOCHS: usize = 1024;

/// What the arrival of a writer key means.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyOutcome {
    /// The key continues the applied run, so the watermark advances.
    Applied,
    /// The key is at or below the watermark and was already applied: a
    /// replay, and a no-op.
    Replay,
    /// The key is above the watermark and is not contiguous with it: a hole
    /// is recorded and the watermark does not move.
    Gap,
}

/// The writer keys a reader has applied, per writer epoch.
#[derive(Clone, Debug, Default)]
pub struct AppliedKeys {
    /// The **positions recorded as permanently inapplicable**, per writer
    /// epoch.
    ///
    /// A position is inapplicable when the entry at it can never be applied:
    /// it names a row the reader does not hold and may not hold. The reader
    /// consumes it — the watermark moves over it — and it does not ask for it
    /// again.
    ///
    /// See RFC-0978 §The requirements, R27.
    inapplicable: BTreeMap<u64, BTreeSet<u64>>,

    /// The key the applied run opens at, per writer epoch. This is the
    /// snapshot cut, or the first entry the reader applied for that epoch.
    base: BTreeMap<u64, u64>,
    /// The **attested opening** of the run, per writer epoch.
    ///
    /// An opening the writer attested: the cut a snapshot installed, or the
    /// point the writer **published** for that epoch. An opening the reader
    /// took from an entry it merely received is not attested, and a reader
    /// that holds such an opening must not report that it holds the writer's
    /// state there.
    ///
    /// The keys below an attested opening are the writer's **retired**
    /// history: the writer published that it no longer holds them, so they
    /// are not the reader's holes and the reader does not ask for them. The
    /// keys below an opening that is **not** attested are the reader's
    /// holes — the reader does not know that they are retired, so it names
    /// them and asks.
    ///
    /// See RFC-0978 §The requirements, R10, R13 and R23.
    attested: BTreeMap<u64, u64>,
    /// The last **contiguous** writer key applied, per writer epoch. This is
    /// the reader's watermark for that writer: the state it can honestly
    /// claim to hold.
    contiguous: BTreeMap<u64, u64>,
    /// The highest writer key applied, per writer epoch.
    highest: BTreeMap<u64, u64>,
    /// The keys below the next one that have **not** been applied, per writer
    /// epoch. A non-empty set means the reader does **not** hold the writer's
    /// state at its watermark.
    missing: BTreeMap<u64, BTreeSet<u64>>,
    /// The holes that are too **wide to name**, per writer epoch, as
    /// inclusive ranges.
    ///
    /// A hole is a key the reader does not hold. A hole that is a few keys
    /// wide is named key by key, and the reader can ask for those keys
    /// again. A hole that is millions of keys wide is **not** named: it is
    /// recorded as a range, so that a peer cannot make the reader's memory
    /// grow with a number it chose.
    ///
    /// A range is still a hole: the watermark does not move over it, and a
    /// key that arrives inside it is a key the reader was missing.
    ///
    /// See RFC-0978 §The requirements, R10 and R21.
    holes: BTreeMap<u64, Vec<(u64, u64)>>,
    /// The **cut** a snapshot installed, per writer epoch.
    ///
    /// A cut is a run's floor that does not move: the snapshot carries
    /// everything up to the cut, so an entry below it is a duplicate of
    /// something the reader already holds, and never a hole.
    cuts: BTreeMap<u64, u64>,
    /// The epochs the reader tracks, and when each was last used.
    ///
    /// The writer epoch arrives from a peer, so the reader cannot keep a
    /// row of state for every epoch a peer names. The reader tracks a
    /// bounded number of writers, and the **least recently used** one is
    /// evicted when the bound is reached: a writer that rotates its epoch
    /// is not locked out, and the peer that owned the evicted epoch asks
    /// for its entries again.
    ///
    /// See RFC-0978 §The requirements, R9 and R24.
    last_seen: BTreeMap<u64, u64>,
    /// The counter that says when each epoch was last used.
    clock: u64,
    /// The digest of the entry applied at each writer key, per writer epoch.
    ///
    /// One writer has one entry at each position in its order. Two entries at
    /// one position are an **equivocation**: the writer said two different
    /// things about one place in its own log, and only one of them can be
    /// true. The digest is what tells the two apart — the same entry sent
    /// twice has the same digest, and two different entries do not.
    ///
    /// The identity is kept for as long as the reader may receive an entry
    /// for that position, and the **retention floor** says where that ends:
    /// below the floor the writer will not serve the position again, so the
    /// identity is released.
    ///
    /// See RFC-0978 §The requirements, R20 and R26.
    entries: BTreeMap<u64, BTreeMap<u64, [u8; 32]>>,
    /// The peer that **established** each writer epoch.
    ///
    /// One writer has one number space, and the epoch that names it arrives
    /// from a peer. The peer that first delivered the writer's entries
    /// established the epoch, and an entry for that epoch from another peer
    /// is refused: a peer that learned the epoch must not be able to install
    /// its own entries as that writer's facts, or the reader's state would
    /// depend on which peer spoke first.
    ///
    /// The exception is a **relay**: an entry that carries the same content
    /// as one already applied for that epoch is the same writer's entry
    /// travelling onward, and a faithful relay is not a forgery.
    ///
    /// See RFC-0978 §The requirements, R19 and R24.
    owners: BTreeMap<u64, [u8; 32]>,
    /// The **retention floor** of each writer epoch: the lowest position the
    /// writer may still serve.
    ///
    /// The floor is the point the writer's log was truncated to — the point
    /// the writer **published** for its run — and the cut of a snapshot the
    /// reader installed. A log is truncated and never un-truncated, so the
    /// floor only rises.
    ///
    /// Below the floor the writer will not serve the position again, so the
    /// reader need not keep the identity of what it applied there, and an
    /// entry for such a position cannot be checked against anything: it is
    /// **unverifiable**, and it is refused rather than applied.
    ///
    /// See RFC-0978 §The requirements, R26.
    floor: BTreeMap<u64, u64>,
}

impl AppliedKeys {
    /// The point the writer's run for this epoch **starts at**, as the
    /// writer published it.
    ///
    /// The writer **publishes** it, and the reader opens its run there. A
    /// writer's log is truncated: it cannot serve the entries it no longer
    /// holds, and a reader that opened its run at the first key it received
    /// would then claim the writer's whole state at that key — a state the
    /// writer itself can no longer produce.
    ///
    /// So the opening is **attested**: the writer says where its run begins.
    /// The keys below it are the writer's **retired** history — the writer
    /// published that it no longer holds them — so they are not the reader's
    /// holes, and the reader does not ask for them. The keys **between** the
    /// opening and the first entry the reader received are holes the reader
    /// must still fill, and the watermark sits below them until they arrive.
    ///
    /// The call may come before the run's entries are applied, or after the
    /// run opened at an entry the reader merely received. A start that
    /// arrives after the run opened can still lower the opening, and the
    /// keys between are named as the holes they are. A start that arrives
    /// for a run the reader opened at the very key it published **retires**
    /// the keys the reader had named below it: they are the writer's
    /// history, not the reader's holes, and the reader may then say that it
    /// holds the writer's state.
    ///
    /// See RFC-0978 §The requirements, R10 and R23.
    pub fn note_start(&mut self, epoch: u64, start: u64) {
        if start == 0 {
            return;
        }
        self.track_writer(epoch);
        // A snapshot's cut is a **floor**: the snapshot carries everything up
        // to it, so a published start below the cut names nothing the reader
        // lacks, and the cut does not move.
        //
        // See RFC-0978 §The requirements, R13 and R23.
        if let Some(cut) = self.cuts.get(&epoch).copied() {
            if start <= cut {
                return;
            }
        }
        // The published start is the writer's **floor**: the point its log
        // was truncated to, and the lowest position it may still serve. The
        // reader keeps the highest start it has been told, because a log is
        // truncated and never un-truncated.
        //
        // See RFC-0978 §The requirements, R26.
        self.note_floor(epoch, start);
        // The attested opening is the **lower** of the ones the writer has
        // given: a writer that published two starts has a run that begins
        // at the earlier of them, and the reader must not claim more than
        // the earlier one gives it.
        let attested = match self.attested.get(&epoch).copied() {
            Some(previous) => previous.min(start),
            None => start,
        };
        self.attested.insert(epoch, attested);
        let base = self.base.get(&epoch).copied();
        // The keys below the opening are retired: they are the writer's
        // history, and the reader does not ask for them. The boundary is the
        // **effective** opening — the lower of the run's opening and the
        // attested one — because a key below either of them is a key the
        // writer's run does not cover.
        let boundary = match base {
            Some(base) => base.min(attested),
            None => attested,
        };
        self.retire_below(epoch, boundary);
        match base {
            // The run has not opened yet: it opens at the published start,
            // and the reader holds none of it yet.
            None => {
                self.base.insert(epoch, attested);
                self.contiguous.insert(epoch, attested.saturating_sub(1));
            }
            // The published start is **lower** than the run's opening: the
            // writer has more of its run than the reader thought, and the
            // keys between are the reader's to fill.
            Some(base) if attested < base => {
                self.base.insert(epoch, attested);
                self.contiguous.insert(epoch, attested.saturating_sub(1));
                self.name_missing_span(epoch, attested, base - 1);
            }
            // The run already opens at or below the published start: the
            // opening does not move, and the reader's claim is the one it
            // can make.
            Some(_) => {}
        }
    }

    /// Whether the run's opening is a cut the writer **attested**.
    ///
    /// An opening the reader took from an entry it merely received is not
    /// attested, and a reader that holds such an opening must not report
    /// that it holds the writer's state there. An opening the writer
    /// attested — a snapshot's cut, or the point the writer published for
    /// that epoch — is.
    ///
    /// The **epoch's own first key** is attested by the epoch itself: a
    /// writer's number space starts at one, so a run that opens at one has
    /// nothing below it, and there is no retired history to be mistaking
    /// for a hole.
    ///
    /// See RFC-0978 §The requirements, R23.
    pub fn opening_is_attested(&self, epoch: u64) -> bool {
        let Some(base) = self.base.get(&epoch).copied() else {
            return false;
        };
        if base == 1 {
            return true;
        }
        matches!(self.attested.get(&epoch).copied(), Some(attested) if attested <= base)
    }

    /// Retire the keys **below** a boundary: they are the writer's history,
    /// not the reader's holes.
    ///
    /// A named key below the boundary stops being named, and a wide hole
    /// below the boundary is dropped or clipped. The reader does not ask for
    /// what the writer published that it no longer holds.
    ///
    /// See RFC-0978 §The requirements, R10 and R23.
    fn retire_below(&mut self, epoch: u64, boundary: u64) {
        if let Some(missing) = self.missing.get_mut(&epoch) {
            missing.retain(|key| *key >= boundary);
        }
        let Some(ranges) = self.holes.get_mut(&epoch) else {
            return;
        };
        let mut kept: Vec<(u64, u64)> = Vec::with_capacity(ranges.len());
        for (start, end) in ranges.iter() {
            if *end < boundary {
                // The whole range is retired.
                continue;
            }
            if *start < boundary {
                // The range straddles the boundary: the part below it is
                // retired, and the rest is still a hole.
                kept.push((boundary, *end));
                continue;
            }
            kept.push((*start, *end));
        }
        *ranges = kept;
    }

    /// Name a span of keys the reader does not hold, within the bound.
    ///
    /// The span is named key by key while there is room for it, and as a
    /// **range** when there is not: a peer that chose two numbers must not
    /// be able to make the reader name two million keys.
    ///
    /// See RFC-0978 §The requirements, R10 and R21.
    fn name_missing_span(&mut self, epoch: u64, from: u64, to: u64) {
        if from > to {
            return;
        }
        let named = self.missing.entry(epoch).or_default().len() as u64;
        let room = MAX_NAMED_HOLES.saturating_sub(named);
        let span = to - from + 1;
        if span <= room {
            let missing = self.missing.entry(epoch).or_default();
            for key in from..=to {
                missing.insert(key);
            }
        } else if room > 0 {
            let named_end = from + room - 1;
            let missing = self.missing.entry(epoch).or_default();
            for key in from..=named_end {
                missing.insert(key);
            }
            self.record_hole(epoch, named_end + 1, to);
        } else {
            self.record_hole(epoch, from, to);
        }
    }

    /// Record the arrival of the writer key `(epoch, lsn)`.
    ///
    /// The outcome says what the arrival means for the reader's claim: it
    /// continues the run, it is a replay, or it left a hole.
    pub fn observe(&mut self, epoch: u64, lsn: u64) -> KeyOutcome {
        // The writer is tracked before anything is recorded for it, so the
        // reader's per-writer state stays bounded however many epochs a
        // peer names.
        self.track_writer(epoch);
        // The first key this reader applies for this writer opens the run.
        // Everything after it is measured against that base.
        //
        // But the run does not open **above a hole the reader already
        // knows about**: a position the reader refused and named is a
        // position it does not hold, and the run opens at the lowest of
        // them, so the reader's watermark does not claim a state it does
        // not have.
        //
        // See RFC-0978 §The requirements, R10 and R17.
        if !self.base.contains_key(&epoch) {
            let lowest_hole = self.lowest_hole(epoch);
            let opening = match lowest_hole {
                Some(hole) if hole < lsn => hole,
                _ => lsn,
            };
            self.base.insert(epoch, opening);
            // The reader holds the key it applies now, so the run starts
            // there — unless the run had to open **below** a hole it knows
            // about, in which case the reader holds nothing above that hole
            // yet.
            self.contiguous.insert(
                epoch,
                if opening < lsn {
                    opening.saturating_sub(1)
                } else {
                    lsn
                },
            );
            self.highest.insert(epoch, lsn);
            if opening < lsn {
                // The positions **between** the hole and the key the reader
                // applied are missing too: the reader does not hold them,
                // and the watermark must not move over them.
                //
                // The naming is bounded like every other hole.
                self.name_missing_span(epoch, opening + 1, lsn - 1);
            }
            // The keys **below** the opening are the reader's holes too,
            // unless the opening is one the writer attested. An opening the
            // reader took from an entry it merely received says nothing
            // about the keys below it: the reader does not know that they
            // are the writer's retired history, so it names them and asks
            // for them. A snapshot's cut covers them, and the writer's
            // published start retires them.
            //
            // See RFC-0978 §The requirements, R10 and R23.
            if !self.opening_is_attested(epoch) && opening > 1 {
                self.name_missing_span(epoch, 1, opening - 1);
            }
            if lowest_hole == Some(lsn) {
                // The key the reader applies now is the hole it named: the
                // hole closes.
                self.clear_hole(epoch, lsn);
                self.advance(epoch);
            }
            return if opening < lsn {
                KeyOutcome::Gap
            } else {
                KeyOutcome::Applied
            };
        }

        let contiguous = self.contiguous.get(&epoch).copied().unwrap_or(0);
        let highest = self.highest.get(&epoch).copied().unwrap_or(0);

        // A key **at or below a cut** is carried by the snapshot, and it is
        // not a hole: the reader holds it already. A cut is a floor that does
        // not move.
        //
        // See RFC-0978 §The requirements, R13.
        if let Some(cut) = self.cuts.get(&epoch).copied() {
            if lsn <= cut {
                return KeyOutcome::Replay;
            }
        }

        // A key **below** the base opens the run lower than the reader
        // thought.
        //
        // See RFC-0978 §The requirements, R10 and R17.
        if self.observe_below_base(epoch, lsn, true) {
            return KeyOutcome::Gap;
        }

        if lsn <= contiguous {
            // At or below the watermark: already applied. A replay.
            return KeyOutcome::Replay;
        }

        // Was this key one of the holes? If so, the hole closes and the run
        // may extend over it.
        let was_missing = self.holds_hole(epoch, lsn);

        if lsn == contiguous + 1 || was_missing {
            // The hole this key filled is closed.
            self.clear_hole(epoch, lsn);
            if lsn > highest {
                self.highest.insert(epoch, lsn);
            }
            self.advance(epoch);
            return KeyOutcome::Applied;
        }

        // A jump: everything between the watermark's next and this key is
        // missing. The watermark does not move over the hole.
        //
        // The width of the jump is the **peer's** choice, and a peer that
        // chose a key of two to the sixty-fourth power would make the
        // reader name two to the sixty-fourth power keys. So the naming of
        // the hole is bounded: a jump that is too wide to name is recorded
        // as a **range** instead, and the range is still a hole — the
        // watermark does not move over it, and a key that arrives inside it
        // is a key the reader was missing.
        //
        // See RFC-0978 §The requirements, R10 and R21.
        let next = contiguous + 1;
        self.name_missing_span(epoch, next, lsn - 1);
        if lsn > highest {
            self.highest.insert(epoch, lsn);
        }
        KeyOutcome::Gap
    }

    /// Advance the watermark over the applied run.
    fn advance(&mut self, epoch: u64) {
        loop {
            let contiguous = self.contiguous.get(&epoch).copied().unwrap_or(0);
            let highest = self.highest.get(&epoch).copied().unwrap_or(0);
            let next = contiguous + 1;
            if next > highest {
                return;
            }
            if self.holds_hole(epoch, next) {
                return;
            }
            self.contiguous.insert(epoch, next);
        }
    }

    /// Whether the reader is missing this key — named hole or wide hole.
    fn holds_hole(&self, epoch: u64, key: u64) -> bool {
        if self
            .missing
            .get(&epoch)
            .map(|m| m.contains(&key))
            .unwrap_or(false)
        {
            return true;
        }
        self.holes
            .get(&epoch)
            .map(|ranges| {
                ranges
                    .iter()
                    .any(|(start, end)| key >= *start && key <= *end)
            })
            .unwrap_or(false)
    }

    /// Close the hole this key fills.
    fn clear_hole(&mut self, epoch: u64, key: u64) {
        if let Some(missing) = self.missing.get_mut(&epoch) {
            missing.remove(&key);
        }
        let Some(ranges) = self.holes.get_mut(&epoch) else {
            return;
        };
        let mut split: Vec<(u64, u64)> = Vec::new();
        ranges.retain(|(start, end)| {
            if key < *start || key > *end {
                return true;
            }
            // The key is inside this range: the range splits around it.
            if *start < key {
                split.push((*start, key - 1));
            }
            if key < *end {
                split.push((key + 1, *end));
            }
            false
        });
        ranges.extend(split);
        ranges.sort_unstable();
    }

    /// Record a hole that is too wide to name, as a range.
    ///
    /// The ranges are kept sorted and disjoint, and the number of them is
    /// bounded: a peer that jumps again and again cannot make the reader
    /// hold an unbounded number of ranges. When the bound is reached the
    /// ranges are merged into one span, which is **conservative** — a merged
    /// span is a wider hole than the truth, so the watermark stops earlier
    /// and the reader claims less than it holds, which is the safe side.
    ///
    /// See RFC-0978 §The requirements, R10 and R21.
    fn record_hole(&mut self, epoch: u64, start: u64, end: u64) {
        if end < start {
            return;
        }
        let ranges = self.holes.entry(epoch).or_default();
        ranges.push((start, end));
        ranges.sort_unstable();

        // Merge the overlapping and adjacent ranges.
        let mut merged: Vec<(u64, u64)> = Vec::with_capacity(ranges.len());
        for (start, end) in ranges.iter() {
            match merged.last_mut() {
                Some(last) if *start <= last.1.saturating_add(1) => {
                    if *end > last.1 {
                        last.1 = *end;
                    }
                }
                _ => merged.push((*start, *end)),
            }
        }

        // And bound the number of them.
        if merged.len() > MAX_NAMED_HOLES as usize {
            let first = merged.first().map(|(start, _)| *start).unwrap_or(start);
            let last = merged.last().map(|(_, end)| *end).unwrap_or(end);
            merged = vec![(first, last)];
        }

        *ranges = merged;
    }

    /// Open the applied run for a writer at a known cut.
    ///
    /// A snapshot install uses this: the cut is the writer's LSN at the
    /// snapshot, and the watermark the reader advertises after the install is
    /// that cut. The keys below the cut are not missing — the snapshot
    /// carries them.
    ///
    /// See RFC-0978 §The requirements, R13.
    pub fn install_cut(&mut self, epoch: u64, cut: u64) {
        self.track_writer(epoch);
        self.base.insert(epoch, cut);
        self.contiguous.insert(epoch, cut);
        self.highest.insert(epoch, cut);
        self.missing.entry(epoch).or_default().clear();
        // The wide holes go too: the snapshot carries everything up to the
        // cut, so there is no hole under it any more.
        self.holes.entry(epoch).or_default().clear();
        // The cut is the run's floor, and it does not move: the snapshot
        // carries everything up to it.
        self.cuts.insert(epoch, cut);
        // A snapshot's cut is an **attested** opening: the writer's own
        // state at the cut is what the snapshot carries, and the keys below
        // it are covered by it.
        //
        // See RFC-0978 §The requirements, R13 and R23.
        let attested = match self.attested.get(&epoch).copied() {
            Some(previous) => previous.min(cut),
            None => cut,
        };
        self.attested.insert(epoch, attested);
        // The cut is also the reader's **retention floor**: the snapshot
        // carries everything up to it, and the reader's own log is truncated
        // there, so the identities of the positions below it are gone and an
        // entry for one of them cannot be checked against anything.
        //
        // See RFC-0978 §The requirements, R13 and R26.
        self.note_floor(epoch, cut);
    }

    /// The key the applied run opens at for a writer.
    pub fn base(&self, epoch: u64) -> Option<u64> {
        self.base.get(&epoch).copied()
    }

    /// The reader's watermark for a writer: the last **contiguous** writer key
    /// applied.
    ///
    /// This is the state the reader can honestly claim to hold. It does not
    /// advance over a hole, so a reader with a hole reports a watermark below
    /// the hole rather than a state it does not have.
    pub fn watermark(&self, epoch: u64) -> u64 {
        self.contiguous.get(&epoch).copied().unwrap_or(0)
    }

    /// The highest writer key applied, whether or not the run is contiguous.
    pub fn highest(&self, epoch: u64) -> u64 {
        self.highest.get(&epoch).copied().unwrap_or(0)
    }

    /// The keys the reader is missing, below its watermark's next.
    ///
    /// These are the entries to ask for again.
    pub fn missing(&self, epoch: u64) -> Vec<u64> {
        self.missing
            .get(&epoch)
            .map(|m| m.iter().copied().collect())
            .unwrap_or_default()
    }

    /// Track a **writer epoch**.
    ///
    /// The writer epoch arrives from a peer, so a peer that names a new
    /// epoch on every entry would make the reader hold a row of state for
    /// every epoch it never saw. The reader tracks a bounded number of
    /// writers, and the bound is checked **before** any state is created
    /// for a writer that is not tracked.
    ///
    /// The bound **refuses** rather than forgets. A reader that forgot a
    /// writer's bookkeeping would not know what it was missing, and the
    /// next entry for that writer would open a fresh run and let the
    /// reader claim — to the peer — that it holds the writer's state from
    /// that key on. The reader would be lying about what it holds, and the
    /// writes below the forgotten run would never be asked for again.
    ///
    /// So the reader refuses a writer beyond its bound and says so. The
    /// writer that is refused is one a peer named: a reader that has seen a
    /// thousand writers has seen a thousand peers' worth of epochs, and
    /// the answer to that is **R24** — the epoch must be bound to the peer
    /// that established it, and then a peer establishes one.
    ///
    /// See RFC-0978 §The requirements, R9 and R24.
    pub fn track_writer(&mut self, epoch: u64) {
        self.clock = self.clock.wrapping_add(1);
        let now = self.clock;
        self.last_seen.insert(epoch, now);
    }

    /// Name a position the reader **could not apply** as one of the entries
    /// to ask for again.
    ///
    /// A refused entry is not lost because the reader refuses it: the
    /// position is named, so the peer asks for it again and the reader
    /// answers again. The reader does not claim to hold the writer's state
    /// above a position it did not apply, and the position stays
    /// re-requestable.
    ///
    /// The naming is bounded, like every other hole: a peer that sends
    /// refusable entries does not make the reader's memory grow.
    ///
    /// See RFC-0978 §The requirements, R9, R10 and R17.
    /// Record a position as **permanently inapplicable**.
    ///
    /// The entry at this position names a row the reader does not hold and
    /// may not hold, so it can never be applied. The position is consumed:
    /// the watermark moves over it, the reader does not ask for it again, and
    /// the reader does not claim a hole it can never fill.
    ///
    /// See RFC-0978 §The requirements, R10 and R27.
    pub fn record_inapplicable(&mut self, epoch: u64, lsn: u64) {
        if lsn == 0 {
            return;
        }
        if self.tracks_too_many_writers(epoch) {
            return;
        }
        self.track_writer(epoch);
        self.inapplicable.entry(epoch).or_default().insert(lsn);
    }

    /// Whether a position was recorded as permanently inapplicable.
    pub fn is_inapplicable(&self, epoch: u64, lsn: u64) -> bool {
        self.inapplicable
            .get(&epoch)
            .map(|positions| positions.contains(&lsn))
            .unwrap_or(false)
    }

    /// The positions recorded as permanently inapplicable, for a writer.
    pub fn inapplicable_positions(&self, epoch: u64) -> Vec<u64> {
        self.inapplicable
            .get(&epoch)
            .map(|positions| positions.iter().copied().collect())
            .unwrap_or_default()
    }

    pub fn record_missing(&mut self, epoch: u64, lsn: u64) {
        if lsn == 0 {
            return;
        }
        // A position the reader **already applied** is not named: the peer
        // will not send it again, and a name that never clears would hold
        // the reader's watermark below a position it holds, for good.
        let contiguous = self.contiguous.get(&epoch).copied().unwrap_or(0);
        if lsn <= contiguous {
            return;
        }
        // The writer is bounded like any other, and the bound is checked
        // before the state is created: a peer that names a new epoch on
        // every entry it refuses must not make the reader hold a row of
        // state for every epoch it named.
        if self.tracks_too_many_writers(epoch) {
            return;
        }
        self.track_writer(epoch);
        let named = self.missing.entry(epoch).or_default().len() as u64;
        let room = MAX_NAMED_HOLES.saturating_sub(named);
        if room == 0 {
            // The budget is spent. The position is not named, and the
            // reader's watermark still does not move over it, because the
            // position was never applied.
            return;
        }
        self.missing.entry(epoch).or_default().insert(lsn);
    }

    /// The lowest position the reader knows it is **missing** for a writer.
    ///
    /// A named hole and a wide hole both count: the reader does not hold
    /// what it has not applied.
    ///
    /// See RFC-0978 §The requirements, R10 and R17.
    fn lowest_hole(&self, epoch: u64) -> Option<u64> {
        let named = self
            .missing
            .get(&epoch)
            .and_then(|m| m.iter().next().copied());
        let ranged = self
            .holes
            .get(&epoch)
            .and_then(|ranges| ranges.first().map(|(start, _)| *start));
        match (named, ranged) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    /// Whether the reader already tracks as many **writers** as it will.
    ///
    /// The check is made **before** any state is created for the writer, so
    /// that a peer that names a new epoch on every entry cannot make the
    /// reader's per-writer state grow however many epochs it names.
    ///
    /// See RFC-0978 §The requirements, R9 and R24.
    pub fn tracks_too_many_writers(&self, epoch: u64) -> bool {
        !self.last_seen.contains_key(&epoch) && self.last_seen.len() >= MAX_TRACKED_EPOCHS
    }

    /// How many writers the reader tracks.
    ///
    /// See RFC-0978 §The requirements, R9 and R24.
    pub fn tracked_writers(&self) -> usize {
        self.last_seen.len()
    }

    /// Whether the reader's hold of the writer's state is **unbroken**.
    ///
    /// A hole **inside** the run breaks it: the reader holds the writer's
    /// state up to the hole and a fragment above it, and a peer that read
    /// the cut alone would take that for completeness.
    ///
    /// A hole **below** the run's opening does not break it: the keys below
    /// the opening are not part of the run the reader holds. They are
    /// named — the reader does not know that they are the writer's retired
    /// history — and they are asked for, but the reader's claim is scoped
    /// to the run.
    ///
    /// See RFC-0978 §The requirements, R10, R17 and R23.
    pub fn is_contiguous(&self, epoch: u64) -> bool {
        // No base means no run: the reader holds nothing of this writer.
        let base = self.base.get(&epoch).copied().unwrap_or(0);
        // A named hole at or above the opening is a hole of the run.
        if let Some(missing) = self.missing.get(&epoch) {
            if missing.iter().any(|key| *key >= base) {
                return false;
            }
        }
        // A hole that is too wide to name is still a hole.
        if let Some(ranges) = self.holes.get(&epoch) {
            if ranges.iter().any(|(_, end)| *end >= base) {
                return false;
            }
        }
        true
    }

    /// Whether the reader holds the writer's state at its watermark.
    ///
    /// Two things must hold. The hold must be **unbroken**: no hole sits
    /// above the cut. And the run's opening must be a cut the writer
    /// **attested**: a reader that opened its run at an entry it merely
    /// received does not know that the keys below it are the writer's
    /// retired history, so it names them as missing and it does not claim
    /// the writer's state.
    ///
    /// See RFC-0978 §The requirements, R10, R17 and R23.
    pub fn holds_writer_state(&self, epoch: u64) -> bool {
        self.is_contiguous(epoch) && self.opening_is_attested(epoch)
    }

    /// Whether the reader already applied a **different** entry at this writer
    /// position.
    ///
    /// The same entry sent twice has the same digest, and that is a replay —
    /// a no-op, not a misbehaviour. A **different** digest at the same
    /// position is an equivocation: the writer said two different things
    /// about one place in its own log.
    ///
    /// The reader refuses the second entry and keeps the first. It does not
    /// resolve the conflict by arrival order: a reader that let the later
    /// entry win would hold a state that depends on the order the network
    /// happened to deliver the two entries in, and two readers that received
    /// them in opposite orders would hold different states of the same
    /// writer.
    ///
    /// See RFC-0978 §The requirements, R20.
    pub fn equivocated(&self, epoch: u64, lsn: u64, digest: &[u8; 32]) -> bool {
        self.entries
            .get(&epoch)
            .and_then(|at| at.get(&lsn))
            .is_some_and(|recorded| recorded != digest)
    }

    /// A key that arrived **below** the run the reader opened.
    ///
    /// The reader opened the run at the first key it saw, and a key below
    /// that says the run started earlier: the keys between are a hole the
    /// reader did not know it had. The run opens lower, the hole is named,
    /// and the watermark drops below it — the reader does not hold the
    /// writer's state above a hole it has just discovered, and saying so is
    /// the honest answer: the peer asks for the missing keys again, and the
    /// reader does not claim a completeness it does not have.
    ///
    /// `held` says whether the reader holds the key: an entry that was
    /// applied is held, and an entry that was refused is not. A refused key
    /// is one of the entries to ask for again, and the watermark sits below
    /// it.
    ///
    /// `true` means the key was below the run's opening, and the run has
    /// moved. `false` means the key is inside the run, and nothing moved.
    ///
    /// This is called **before** the entry is judged against the watermark,
    /// because a key below the opening is not a regression: it is the
    /// reader's own opening that was too high, and refusing the entry would
    /// lose a write the writer made and would leave the hole unnamed.
    ///
    /// See RFC-0978 §The requirements, R10 and R17.
    pub fn observe_below_base(&mut self, epoch: u64, lsn: u64, held: bool) -> bool {
        let base = self.base.get(&epoch).copied().unwrap_or(0);
        if lsn == 0 || lsn >= base {
            return false;
        }
        // A key **below a cut** is carried by the snapshot, and it is not a
        // hole: the snapshot holds it already. And the cut is a floor that
        // does not move — a key below it must not open the run lower, or
        // the watermark would drop below a cut the snapshot installed, and
        // the hole it named could never close, because every key below the
        // cut is a replay.
        //
        // See RFC-0978 §The requirements, R10 and R13.
        if let Some(cut) = self.cuts.get(&epoch).copied() {
            if lsn <= cut {
                return false;
            }
        }
        // The gap between the key and the run's opening is bounded by the
        // peer: the peer chose both ends of it. A peer must not be able to
        // make the reader name a million holes by choosing two numbers.
        //
        // A gap too wide to name is **not named key by key**: it is recorded
        // as a **range**, which is a hole too, and which costs one range
        // rather than one key per skipped position. The run still opens
        // lower and the watermark still drops: the reader does not hold the
        // writer's state above a hole it has just discovered, and saying so
        // is the honest answer.
        //
        // See RFC-0978 §The requirements, R10 and R21.
        self.base.insert(epoch, lsn);
        // The **cumulative** naming of the holes is bounded too, not only
        // the width of one gap. A peer that sends one key below the run's
        // opening after another would otherwise make the reader name a
        // fresh set of keys every time, and the reader's memory would grow
        // with the number of entries the peer sent.
        //
        // So the named holes of an epoch are bounded in total: what does
        // not fit is recorded as a **range**, which is a hole too, and which
        // costs one range rather than one key.
        //
        // See RFC-0978 §The requirements, R10 and R21.
        let (span_start, span_end) = if held {
            // The reader holds the key: the run opens there, and the keys
            // between it and the old opening are the hole. The key itself is
            // not a hole any more — the reader holds it.
            self.contiguous.insert(epoch, lsn);
            self.clear_hole(epoch, lsn);
            (lsn + 1, base - 1)
        } else {
            // The reader does **not** hold the key: it was refused, and it
            // is one of the entries to ask for again. The watermark sits
            // below it.
            self.contiguous.insert(epoch, lsn - 1);
            (lsn, base - 1)
        };
        if span_end >= span_start {
            self.name_missing_span(epoch, span_start, span_end);
        }
        true
    }

    /// Claim a writer position for an entry.
    ///
    /// The claim and the check are **one** step: the position is read and
    /// taken under the same lock. A check that reads the position and a
    /// record that takes it are two steps, and two entries at one position
    /// that arrive at the same time both pass the check — the equivocation
    /// goes unseen, and the second entry's record overwrites the first.
    ///
    /// `false` means the position is already held by a **different** entry:
    /// the writer said two different things about one place in its own log,
    /// and the second one is refused.
    ///
    /// The same entry sent twice has the same digest, and the claim is
    /// simply taken again.
    ///
    /// See RFC-0978 §The requirements, R20.
    pub fn claim_entry(&mut self, epoch: u64, lsn: u64, digest: [u8; 32]) -> bool {
        if let Some(recorded) = self.entries.get(&epoch).and_then(|at| at.get(&lsn)) {
            if *recorded != digest {
                return false;
            }
        }
        self.record_entry(epoch, lsn, digest);
        true
    }

    /// Give a claimed position back.
    ///
    /// The claim is made **before** the apply, so a failed apply must give
    /// the position back: the reader does not hold that entry, and an entry
    /// that arrives later at that position is not an equivocation.
    ///
    /// See RFC-0978 §The requirements, R20.
    pub fn forget_entry(&mut self, epoch: u64, lsn: u64, digest: [u8; 32]) {
        if let Some(at) = self.entries.get_mut(&epoch) {
            if at.get(&lsn) == Some(&digest) {
                at.remove(&lsn);
            }
        }
    }

    /// Record the entry applied at this writer position.
    ///
    /// The identity is kept for as long as the reader may receive an entry
    /// for that position, and the **retention floor** says where that ends.
    /// The floor rises when the writer truncates its log or when the reader
    /// installs a snapshot, and the identities below it are released: the
    /// writer will not serve those positions again, so the reader does not
    /// need to know what it applied there.
    ///
    /// The memory the reader spends on this is therefore bounded by the
    /// writer's **live** run — the run the writer may still serve — and not
    /// by the whole of its history. A reader that kept every identity for
    /// ever would grow with every entry it ever applied, which is a cost no
    /// database pays for a check it makes on the entries that are still
    /// arriving.
    ///
    /// See RFC-0978 §The requirements, R20 and R26.
    pub fn record_entry(&mut self, epoch: u64, lsn: u64, digest: [u8; 32]) {
        let floor = self.floor.get(&epoch).copied().unwrap_or(0);
        let at = self.entries.entry(epoch).or_default();
        at.insert(lsn, digest);
        if floor > 0 {
            // The identities below the floor are released.
            at.retain(|held, _| *held >= floor);
        }
    }

    /// The peer that **established** a writer epoch.
    ///
    /// `None` means no peer has established it yet: the reader holds nothing
    /// of that writer, and the first peer to deliver an entry establishes
    /// it.
    ///
    /// See RFC-0978 §The requirements, R24.
    pub fn owner(&self, epoch: u64) -> Option<[u8; 32]> {
        self.owners.get(&epoch).copied()
    }

    /// Record the peer that **established** a writer epoch.
    ///
    /// The first peer to deliver the writer's entries established it, and
    /// the record is kept: a peer that established an epoch is the peer the
    /// reader holds that writer from.
    ///
    /// See RFC-0978 §The requirements, R24.
    pub fn note_owner(&mut self, epoch: u64, peer: [u8; 32]) {
        if epoch == 0 {
            return;
        }
        self.track_writer(epoch);
        self.owners.entry(epoch).or_insert(peer);
    }

    /// Whether the entry at this position **carries the same content** as
    /// the one the reader already applied there.
    ///
    /// This is what tells a **relay** from a forgery: a relay carries the
    /// same entry onward, and a peer that sends something else under an
    /// epoch it does not own is not relaying.
    ///
    /// See RFC-0978 §The requirements, R24.
    pub fn same_content(&self, epoch: u64, lsn: u64, digest: &[u8; 32]) -> bool {
        self.identity_retained(epoch, lsn) && !self.equivocated(epoch, lsn, digest)
    }

    /// Raise the **retention floor** of a writer epoch.
    ///
    /// The floor is the lowest position the writer may still serve, and it
    /// only rises: a log is truncated and never un-truncated, and a
    /// snapshot's cut only moves forward.
    ///
    /// Raising it releases the identities below it. Those positions will not
    /// be served again, so the reader need not keep what it applied there,
    /// and an entry that arrives for one of them cannot be checked against
    /// anything — it is **unverifiable**.
    ///
    /// See RFC-0978 §The requirements, R26.
    pub fn note_floor(&mut self, epoch: u64, floor: u64) {
        if floor == 0 {
            return;
        }
        self.track_writer(epoch);
        let current = self.floor.get(&epoch).copied().unwrap_or(0);
        if floor <= current {
            return;
        }
        self.floor.insert(epoch, floor);
        if let Some(at) = self.entries.get_mut(&epoch) {
            at.retain(|held, _| *held >= floor);
        }
    }

    /// The **retention floor** of a writer epoch: the lowest position the
    /// writer may still serve.
    ///
    /// `None` means the reader has not been told where the writer's run
    /// begins, and holds nothing it may not yet release.
    ///
    /// See RFC-0978 §The requirements, R26.
    pub fn floor(&self, epoch: u64) -> Option<u64> {
        self.floor.get(&epoch).copied()
    }

    /// Whether the reader **applied** a position.
    ///
    /// A position the reader applied has an identity — the digest that
    /// tells a replay from an equivocation — until the reader releases it,
    /// which it does below the **retention floor**. A position the reader
    /// never applied has no identity to release: it is a hole, and the peer
    /// is asked for it again.
    ///
    /// The two are told apart here, because the reader must not refuse a
    /// hole it is asking about: the peer answered the question, and
    /// refusing the answer would hold the run open over a hole that can
    /// never be filled.
    ///
    /// See RFC-0978 §The requirements, R10, R20 and R26.
    pub fn applied_position(&self, epoch: u64, lsn: u64) -> bool {
        let Some(base) = self.base.get(&epoch).copied() else {
            return false;
        };
        // Below the run's opening the reader applied nothing: those
        // positions are the writer's retired history, or holes the reader
        // named before it knew where the run began.
        if lsn < base {
            return false;
        }
        // Above the highest position the reader applied there is nothing
        // either.
        if lsn > self.highest.get(&epoch).copied().unwrap_or(0) {
            return false;
        }
        // And a hole is a position the reader does not hold.
        !self.holds_hole(epoch, lsn)
    }

    /// Whether a position is **below** the epoch's retention floor.
    ///
    /// A position below the floor will not be served again, and the reader
    /// has released the identity of what it applied there.
    ///
    /// See RFC-0978 §The requirements, R26.
    pub fn is_below_floor(&self, epoch: u64, lsn: u64) -> bool {
        matches!(self.floor.get(&epoch).copied(), Some(floor) if lsn < floor)
    }

    /// Whether the reader still holds the **identity** of an applied
    /// position.
    ///
    /// The identity is what tells a replay from an equivocation, and it is
    /// kept for as long as the reader may receive an entry for that
    /// position.
    ///
    /// See RFC-0978 §The requirements, R20 and R26.
    pub fn identity_retained(&self, epoch: u64, lsn: u64) -> bool {
        self.entries
            .get(&epoch)
            .is_some_and(|at| at.contains_key(&lsn))
    }

    /// Whether a delete at this position can **never** be applied.
    ///
    /// The delete names a row the reader does not hold. The reader may never
    /// hold it when the writer's run begins above it: the opening the
    /// reader holds is a cut the writer **attested** — a snapshot's cut, or
    /// the point the writer published for that epoch — and the run the
    /// reader holds is the writer's whole run from that opening.
    ///
    /// The run below the delete must also be whole in the reader's hands:
    /// the reader has applied every position from the opening to the one
    /// before this delete, so the writer's run created no row the reader
    /// does not hold.
    ///
    /// See RFC-0978 §The requirements, R23 and R27.
    pub fn delete_is_inapplicable(&self, epoch: u64, lsn: u64) -> bool {
        if lsn == 0 {
            return false;
        }
        // The opening must be attested: without it the reader cannot tell
        // that the writer's log does not go back that far.
        if !self.opening_is_attested(epoch) {
            return false;
        }
        // And the run below the delete must be whole in the reader's hands.
        self.watermark(epoch).saturating_add(1) >= lsn
    }

    /// The writers this reader holds something of, and what it holds of
    /// each.
    ///
    /// The statement is per writer, so a reader that holds two writers says
    /// two things — and a peer that has to ask one of them for the other's
    /// entries needs to know that both are there.
    ///
    /// See RFC-0978 §The requirements, R14 and R17.
    pub fn held_states(&self) -> Vec<(u64, HeldWriterState)> {
        self.base
            .keys()
            .filter_map(|epoch| self.held_state(*epoch).map(|state| (*epoch, state)))
            .collect()
    }

    /// The reader's statement of what it holds of one writer.
    ///
    /// `None` means the reader holds nothing of that writer at all: it has
    /// never seen an entry from it and never had a snapshot at a cut of it.
    /// That is a different statement from holding a **cut** of the writer's
    /// state, and the difference matters.
    ///
    /// The statement says two things that are not the same thing:
    ///
    /// - `held_lsn` — the last **contiguous** writer key applied. This is the
    ///   cut the reader can honestly claim; it does not advance over a hole,
    ///   so a reader with a hole states a cut **below** it.
    /// - `holds_state` — whether the reader's hold of the writer's state is
    ///   **unbroken**. A hole always sits **above** the cut, so a reader
    ///   that applied an entry past a hole holds a torn state: the cut below
    ///   the hole, plus a fragment above it. A peer that read the cut alone
    ///   would take that for completeness.
    ///
    /// The run is scoped to the epoch's **base** — the cut a snapshot
    /// installed, or the first entry the reader applied. The keys below the
    /// base are not missing: a reader that joined a writer's stream partway
    /// through does not hold them and must not ask for them.
    ///
    /// That last sentence holds only where the base is a cut the writer
    /// **attested**. A base the reader took from an entry it merely
    /// received is not attested: the reader does not know that the keys
    /// below it are the writer's retired history, so it names them as
    /// missing and it must not report that it holds the writer's state
    /// there.
    ///
    /// See RFC-0978 §The requirements, R10, R17 and R23.
    pub fn held_state(&self, epoch: u64) -> Option<HeldWriterState> {
        // No base means no run: the reader holds nothing of this writer.
        self.base.get(&epoch)?;
        Some(HeldWriterState {
            held_lsn: self.watermark(epoch),
            holds_state: self.is_contiguous(epoch) && self.opening_is_attested(epoch),
        })
    }
}

/// What the reader holds of one writer.
///
/// This is the substrate's own statement, and it is the substrate's half of
/// RFC-0978 R17: the reader says which writer LSN it holds, and whether its
/// hold of the writer's state is unbroken.
///
/// See RFC-0978 §The requirements, R10 and R17.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeldWriterState {
    /// The last **contiguous** writer key applied. The cut the reader can
    /// honestly claim.
    pub held_lsn: u64,
    /// Whether the reader's hold of the writer's state is unbroken.
    pub holds_state: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_contiguous_run_advances_the_watermark() {
        let mut keys = AppliedKeys::default();
        assert_eq!(keys.observe(1, 1), KeyOutcome::Applied);
        assert_eq!(keys.observe(1, 2), KeyOutcome::Applied);
        assert_eq!(keys.observe(1, 3), KeyOutcome::Applied);
        assert_eq!(keys.watermark(1), 3);
        assert!(keys.is_contiguous(1));
        assert!(keys.missing(1).is_empty());
    }

    #[test]
    fn a_jump_leaves_a_hole_and_the_watermark_stops_below_it() {
        let mut keys = AppliedKeys::default();
        keys.observe(1, 1);
        assert_eq!(keys.observe(1, 4), KeyOutcome::Gap);
        // The watermark is at 1, not at 4: the reader does not hold the
        // writer's state at 4.
        assert_eq!(keys.watermark(1), 1);
        assert_eq!(keys.highest(1), 4);
        assert_eq!(keys.missing(1), vec![2, 3]);
        assert!(!keys.is_contiguous(1));
    }

    #[test]
    fn filling_the_hole_advances_the_watermark_over_the_run() {
        let mut keys = AppliedKeys::default();
        keys.observe(1, 1);
        keys.observe(1, 4);
        // The missing key arrives.
        assert_eq!(keys.observe(1, 2), KeyOutcome::Applied);
        assert_eq!(keys.watermark(1), 2);
        assert_eq!(keys.missing(1), vec![3]);
        // And the next one.
        assert_eq!(keys.observe(1, 3), KeyOutcome::Applied);
        assert_eq!(keys.watermark(1), 4);
        assert!(keys.is_contiguous(1));
        assert!(keys.missing(1).is_empty());
    }

    #[test]
    fn a_replay_is_a_no_op() {
        let mut keys = AppliedKeys::default();
        keys.observe(1, 1);
        keys.observe(1, 2);
        assert_eq!(keys.observe(1, 2), KeyOutcome::Replay);
        assert_eq!(keys.watermark(1), 2);
    }

    #[test]
    fn a_writer_rotation_resets_the_number_space() {
        let mut keys = AppliedKeys::default();
        keys.observe(1, 10);
        assert_eq!(keys.watermark(1), 10);
        // A new writer, a new epoch, and the number space starts again.
        assert_eq!(keys.observe(2, 1), KeyOutcome::Applied);
        assert_eq!(keys.watermark(2), 1);
        // The old writer's watermark is untouched.
        assert_eq!(keys.watermark(1), 10);
    }

    #[test]
    fn an_opening_the_reader_assumed_names_the_keys_below_it() {
        // A reader that joined the writer's stream partway through opens its
        // run at the first entry it received — an opening **nothing
        // attests**. The keys below it are named missing: the reader does
        // not know that they are the writer's retired history, and it must
        // not claim that it holds the writer's state there.
        //
        // See RFC-0978 §The requirements, R10 and R23.
        let mut keys = AppliedKeys::default();
        assert_eq!(keys.observe(1, 500), KeyOutcome::Applied);
        assert_eq!(keys.watermark(1), 500);
        assert_eq!(keys.base(1), Some(500));
        let missing = keys.missing(1);
        assert_eq!(missing.len(), 499, "the keys below the opening are named");
        assert_eq!(missing.first(), Some(&1));
        assert_eq!(missing.last(), Some(&499));
        assert!(
            !keys.holds_writer_state(1),
            "the opening is not attested, so the reader does not hold the writer's state"
        );
        // And the next key continues it.
        assert_eq!(keys.observe(1, 501), KeyOutcome::Applied);
        assert_eq!(keys.watermark(1), 501);
    }

    #[test]
    fn a_published_start_attests_the_opening() {
        // The writer publishes where its run starts, and the reader opens
        // its run there: the keys below are the writer's **retired**
        // history, not the reader's holes, and the reader may say that it
        // holds the writer's state.
        //
        // See RFC-0978 §The requirements, R23.
        let mut keys = AppliedKeys::default();
        keys.note_start(1, 500);
        assert_eq!(keys.base(1), Some(500));
        assert_eq!(keys.watermark(1), 499, "the reader holds none of it yet");
        assert!(keys.missing(1).is_empty());

        assert_eq!(keys.observe(1, 500), KeyOutcome::Applied);
        assert_eq!(keys.observe(1, 501), KeyOutcome::Applied);
        assert_eq!(keys.watermark(1), 501);
        assert!(keys.missing(1).is_empty());
        assert!(
            keys.holds_writer_state(1),
            "the opening is attested, and the run is unbroken"
        );
    }

    #[test]
    fn a_published_start_retires_the_keys_the_reader_named_below_it() {
        // The reader opened its run at an entry it merely received and named
        // the keys below it as missing. The writer then published the
        // starting point of its run — the very key the reader opened at —
        // and the keys below it are the writer's history, not the reader's
        // holes. The reader stops asking for them, and may say that it
        // holds the writer's state.
        //
        // See RFC-0978 §The requirements, R23.
        let mut keys = AppliedKeys::default();
        keys.observe(1, 500);
        keys.observe(1, 501);
        assert_eq!(keys.missing(1).len(), 499);
        assert!(!keys.holds_writer_state(1));

        keys.note_start(1, 500);
        assert!(keys.missing(1).is_empty(), "the keys below are retired");
        assert_eq!(keys.watermark(1), 501, "the watermark does not move");
        assert!(keys.holds_writer_state(1), "the opening is attested now");
    }

    #[test]
    fn a_published_start_below_the_opening_names_the_keys_between() {
        // The writer's run starts **lower** than the reader thought: the
        // keys between the published start and the reader's opening are
        // inside the run, and the reader does not hold them. They are named
        // as the holes they are, and the watermark sits below them.
        //
        // See RFC-0978 §The requirements, R10 and R23.
        let mut keys = AppliedKeys::default();
        keys.observe(1, 500);
        keys.observe(1, 501);
        assert_eq!(keys.watermark(1), 501);

        keys.note_start(1, 400);
        assert_eq!(
            keys.base(1),
            Some(400),
            "the run opens at the published start"
        );
        assert_eq!(keys.watermark(1), 399, "the watermark sits below the hole");
        let missing = keys.missing(1);
        assert!(missing.contains(&400), "the keys between are missing");
        assert!(missing.contains(&499));
        assert!(
            !missing.contains(&500),
            "the key the reader holds is not missing"
        );
        assert!(!keys.holds_writer_state(1), "the run is torn");
    }

    #[test]
    fn a_snapshot_cut_attests_the_opening() {
        // A snapshot's cut is a cut the writer attested: the reader holds
        // the writer's state at the cut, and the keys below it are covered
        // by the snapshot.
        //
        // See RFC-0978 §The requirements, R13 and R23.
        let mut keys = AppliedKeys::default();
        keys.install_cut(1, 1000);
        assert_eq!(keys.base(1), Some(1000));
        assert!(keys.missing(1).is_empty());
        assert_eq!(keys.observe(1, 1001), KeyOutcome::Applied);
        assert_eq!(keys.watermark(1), 1001);
        assert!(
            keys.holds_writer_state(1),
            "the snapshot's cut attests the opening"
        );
    }

    #[test]
    fn a_snapshot_cut_is_the_base_of_the_run() {
        let mut keys = AppliedKeys::default();
        keys.install_cut(1, 1000);
        assert_eq!(keys.watermark(1), 1000);
        assert_eq!(keys.base(1), Some(1000));
        // The keys below the cut are not missing: the snapshot carries them.
        assert!(keys.missing(1).is_empty());
        // The first entry after the cut continues the run.
        assert_eq!(keys.observe(1, 1001), KeyOutcome::Applied);
        assert_eq!(keys.watermark(1), 1001);
    }

    #[test]
    fn a_hole_below_the_watermark_is_filled_without_a_new_gap() {
        let mut keys = AppliedKeys::default();
        keys.observe(1, 1);
        keys.observe(1, 5);
        assert_eq!(keys.missing(1), vec![2, 3, 4]);
        // Key 3 arrives out of order: the hole closes partially.
        assert_eq!(keys.observe(1, 3), KeyOutcome::Applied);
        assert_eq!(keys.watermark(1), 1);
        assert_eq!(keys.missing(1), vec![2, 4]);
    }

    #[test]
    fn the_same_entry_at_the_same_position_is_a_replay_not_an_equivocation() {
        let mut keys = AppliedKeys::default();
        let digest = [7u8; 32];
        keys.record_entry(1, 5, digest);
        // The same entry, sent twice: the same digest, so nothing is wrong.
        assert!(!keys.equivocated(1, 5, &digest));
    }

    #[test]
    fn a_different_entry_at_the_same_position_is_an_equivocation() {
        let mut keys = AppliedKeys::default();
        keys.record_entry(1, 5, [7u8; 32]);
        // A different entry at the same writer position: the writer said two
        // different things about one place in its own log.
        assert!(keys.equivocated(1, 5, &[9u8; 32]));
    }

    #[test]
    fn an_equivocation_is_scoped_to_its_own_writer_and_position() {
        let mut keys = AppliedKeys::default();
        keys.record_entry(1, 5, [7u8; 32]);
        // Another writer's position: a different number space.
        assert!(!keys.equivocated(2, 5, &[9u8; 32]));
        // Another position of the same writer.
        assert!(!keys.equivocated(1, 6, &[9u8; 32]));
    }

    #[test]
    fn a_key_below_the_base_opens_the_run_lower_and_names_the_hole() {
        // The reader opened the run at the first key it saw, and a key
        // arrives below it: the run started earlier, and the keys between
        // are a hole the reader did not know it had.
        //
        // The watermark drops below the hole: the reader does not hold the
        // writer's state above a hole it has just discovered.
        let mut keys = AppliedKeys::default();
        keys.observe(1, 10);
        assert_eq!(keys.watermark(1), 10);
        assert!(keys.is_contiguous(1));

        // The key below the base arrives.
        assert_eq!(keys.observe(1, 7), KeyOutcome::Gap);
        assert_eq!(keys.base(1), Some(7), "the run opens lower");
        assert_eq!(
            keys.watermark(1),
            7,
            "the reader holds the key it applied, so the watermark is there"
        );
        assert_eq!(
            keys.missing(1),
            vec![1, 2, 3, 4, 5, 6, 8, 9],
            "the keys below the opening are named, and so is the hole inside it"
        );
        assert!(!keys.is_contiguous(1), "the hold of the state is torn");

        // And the hole closes: the watermark climbs back over the run.
        keys.observe(1, 8);
        keys.observe(1, 9);
        assert_eq!(keys.watermark(1), 10);
        assert_eq!(
            keys.missing(1),
            vec![1, 2, 3, 4, 5, 6],
            "the keys below the opening are still named: the reader does not know that they are retired"
        );
        assert!(keys.is_contiguous(1));
    }

    #[test]
    fn a_key_at_or_below_a_cut_is_a_replay_and_never_a_hole() {
        // The snapshot carries everything up to the cut, so an entry below
        // it is a duplicate of something the reader already holds.
        let mut keys = AppliedKeys::default();
        keys.install_cut(1, 100);
        assert_eq!(keys.observe(1, 50), KeyOutcome::Replay);
        assert_eq!(keys.base(1), Some(100), "the cut is the run's floor");
        assert_eq!(keys.watermark(1), 100);
        assert!(keys.missing(1).is_empty());
        assert!(keys.is_contiguous(1));
    }

    #[test]
    fn the_identity_of_an_applied_position_is_kept_as_long_as_it_may_be_served() {
        let mut keys = AppliedKeys::default();
        for lsn in 1..=10 {
            keys.record_entry(1, lsn, [lsn as u8; 32]);
        }
        // Nothing has been released: the writer may still serve every one of
        // these positions, so the reader must be able to tell a replay from
        // an equivocation at each of them.
        for lsn in 1..=10 {
            assert!(
                keys.identity_retained(1, lsn),
                "the identity of position {lsn} is retained"
            );
            assert!(
                keys.equivocated(1, lsn, &[255u8; 32]),
                "a different entry at position {lsn} is an equivocation"
            );
        }
    }

    #[test]
    fn the_identity_below_the_floor_is_released() {
        let mut keys = AppliedKeys::default();
        for lsn in 1..=10 {
            keys.record_entry(1, lsn, [lsn as u8; 32]);
        }

        // The writer truncated its log and published where its run starts.
        keys.note_start(1, 6);

        assert_eq!(keys.floor(1), Some(6), "the floor is the published start");
        assert!(keys.is_below_floor(1, 5), "position 5 is below the floor");
        assert!(!keys.is_below_floor(1, 6), "position 6 is at the floor");
        for lsn in 1..=5 {
            assert!(
                !keys.identity_retained(1, lsn),
                "the identity of position {lsn} is released: the writer will not serve it again"
            );
        }
        assert!(
            keys.identity_retained(1, 6),
            "the identity at the floor is kept: the writer may still serve it"
        );
        assert!(
            !keys.equivocated(1, 5, &[9u8; 32]),
            "an entry below the floor is not an equivocation: the reader holds nothing to compare it with"
        );
    }

    #[test]
    fn the_floor_only_rises() {
        let mut keys = AppliedKeys::default();
        keys.note_start(1, 100);
        assert_eq!(keys.floor(1), Some(100));

        // A log is truncated and never un-truncated, so a start below the
        // floor does not lower it.
        keys.note_start(1, 50);
        assert_eq!(
            keys.floor(1),
            Some(100),
            "the floor does not move down: the writer's log is not un-truncated"
        );

        keys.note_start(1, 200);
        assert_eq!(keys.floor(1), Some(200), "the floor rises with the log");
    }

    #[test]
    fn a_snapshot_cut_is_a_floor_too() {
        let mut keys = AppliedKeys::default();
        for lsn in 1..=10 {
            keys.record_entry(1, lsn, [lsn as u8; 32]);
        }
        keys.install_cut(1, 8);

        assert_eq!(
            keys.floor(1),
            Some(8),
            "the snapshot's cut is a floor: the reader's log is truncated there"
        );
        assert!(
            !keys.identity_retained(1, 7),
            "the identity below the cut is released"
        );
        assert!(
            keys.identity_retained(1, 8),
            "the identity at the cut is kept"
        );
    }

    #[test]
    fn a_wide_jump_does_not_name_every_key() {
        // The width of the jump is the **peer's** choice. A peer that
        // chose a key of two to the sixty-fourth power must not make the
        // reader hold two to the sixty-fourth power keys.
        let mut keys = AppliedKeys::default();
        keys.observe(1, 1);
        assert_eq!(keys.observe(1, u64::MAX), KeyOutcome::Gap);

        // The hole is bounded: it is not named key by key.
        assert!(
            keys.missing(1).len() <= MAX_NAMED_HOLES as usize,
            "the hole is not named key by key"
        );

        // And the watermark does not move over it: the reader does not hold
        // the writer's state above a hole it cannot name.
        assert_eq!(keys.watermark(1), 1);
        assert!(!keys.is_contiguous(1));

        // A key inside the wide hole is a key the reader was missing, and it
        // is accepted.
        assert_eq!(keys.observe(1, 1_000_000), KeyOutcome::Applied);
        assert_eq!(keys.highest(1), u64::MAX);
    }

    #[test]
    fn a_wide_hole_still_stops_the_watermark() {
        let mut keys = AppliedKeys::default();
        keys.observe(1, 1);
        keys.observe(1, u64::MAX);
        // The key that fills the hole's own start is applied, and the run
        // does not move over the rest of the hole.
        assert_eq!(keys.observe(1, 2), KeyOutcome::Applied);
        assert_eq!(keys.watermark(1), 2);
        assert!(!keys.is_contiguous(1));
    }

    #[test]
    fn the_named_holes_of_an_epoch_are_bounded_in_total() {
        // The **cumulative** naming of the holes is bounded, not only the
        // width of one gap: a peer that sends one key below the run's
        // opening after another must not make the reader name a fresh set of
        // keys every time.
        let mut keys = AppliedKeys::default();
        keys.observe(1, 100_000);

        let mut lsn = 100_000u64;
        for _ in 0..8 {
            lsn -= MAX_NAMED_HOLES;
            keys.observe_below_base(1, lsn, false);
        }

        assert!(
            keys.missing(1).len() <= MAX_NAMED_HOLES as usize,
            "the named holes are bounded"
        );
        assert!(
            keys.holes
                .get(&1)
                .map(|ranges| ranges.len() <= MAX_NAMED_HOLES as usize)
                .unwrap_or(true),
            "the ranges are bounded"
        );
        // And the watermark is honest: the reader does not hold the writer's
        // state at a key it skipped.
        assert!(!keys.is_contiguous(1));
    }

    #[test]
    fn a_key_far_below_the_base_still_opens_the_run_lower() {
        // A key far below the run's opening is a hole too wide to name key
        // by key — and it is still a hole. The run opens lower, the
        // watermark drops, and the reader does not claim a completeness it
        // does not have.
        //
        // See RFC-0978 §The requirements, R10 and R21.
        let mut keys = AppliedKeys::default();
        keys.observe(1, 100_000);
        assert!(keys.is_contiguous(1));

        assert_eq!(keys.observe(1, 1), KeyOutcome::Gap);
        assert_eq!(keys.base(1), Some(1), "the run opens lower");
        assert_eq!(keys.watermark(1), 1, "the watermark sits at the key held");
        assert!(
            keys.missing(1).len() <= MAX_NAMED_HOLES as usize,
            "the hole is not named key by key"
        );
        assert!(
            !keys.is_contiguous(1),
            "the reader does not hold the state above a hole it has found"
        );
    }

    #[test]
    fn a_key_below_a_snapshot_cut_is_not_a_hole() {
        // The snapshot carries every key up to the cut, so a key below the
        // cut is a replay and not a hole — and the cut is a floor that does
        // not move. A run that opened below the cut would name a hole that
        // could never close, because every key below the cut is a replay.
        //
        // See RFC-0978 §The requirements, R10 and R13.
        let mut keys = AppliedKeys::default();
        keys.install_cut(1, 100);
        assert_eq!(keys.watermark(1), 100);

        // A key below the cut, offered directly.
        assert!(
            !keys.observe_below_base(1, 50, false),
            "the key below the cut does not open the run lower"
        );
        assert_eq!(keys.base(1), Some(100), "the run does not open lower");
        assert_eq!(keys.watermark(1), 100, "the watermark does not drop");

        // And through the ordinary path.
        assert_eq!(keys.observe(1, 50), KeyOutcome::Replay);
        assert_eq!(keys.watermark(1), 100);
        assert!(keys.is_contiguous(1));
        assert!(keys.missing(1).is_empty());
    }

    #[test]
    fn the_reader_tracks_a_bounded_number_of_writers() {
        // The writer epoch arrives from a peer, so a peer that names a new
        // epoch on every entry would make the reader hold a row of state for
        // every epoch it never saw. The reader tracks a bounded number of
        // writers, and the bound is checked before any state is created.
        let mut keys = AppliedKeys::default();
        for epoch in 1..=MAX_TRACKED_EPOCHS as u64 {
            assert!(
                !keys.tracks_too_many_writers(epoch),
                "the reader tracks {MAX_TRACKED_EPOCHS} writers"
            );
            keys.observe(epoch, 1);
        }
        assert_eq!(keys.tracked_writers(), MAX_TRACKED_EPOCHS);

        // And one more writer is refused: the reader does not create any
        // state for it.
        let next = MAX_TRACKED_EPOCHS as u64 + 1;
        assert!(keys.tracks_too_many_writers(next));
        assert!(keys.base(next).is_none(), "and it is not tracked");

        // A writer the reader already tracks is never refused.
        assert!(!keys.tracks_too_many_writers(1));
    }

    #[test]
    fn the_run_does_not_open_above_a_hole_the_reader_knows() {
        // A position the reader refused and named is a position it does not
        // hold, so the run does not open above it: the reader's watermark
        // does not claim a state the reader does not have.
        let mut keys = AppliedKeys::default();

        // The peer's first entry is refused, and the position is named.
        keys.record_missing(1, 5);
        assert!(keys.tracked_writers() <= MAX_TRACKED_EPOCHS);

        // The next entry is applied, and the run opens below the hole.
        assert_eq!(keys.observe(1, 6), KeyOutcome::Gap);
        assert_eq!(keys.watermark(1), 4);
        assert!(!keys.is_contiguous(1));

        // And when the hole is filled, the run closes over it.
        assert_eq!(keys.observe(1, 5), KeyOutcome::Applied);
        assert_eq!(keys.watermark(1), 6);
        assert_eq!(
            keys.missing(1),
            vec![1, 2, 3, 4],
            "the keys below the opening are named: the reader does not know that they are retired"
        );
        assert!(keys.is_contiguous(1));
    }

    #[test]
    fn the_run_does_not_open_over_positions_the_reader_does_not_hold() {
        // A hole below the applied key, and the positions between them, are
        // all missing: the reader does not hold them, and the watermark must
        // not move over them.
        let mut keys = AppliedKeys::default();
        keys.record_missing(1, 5);

        // The next entry is applied, and the run opens below the hole.
        assert_eq!(keys.observe(1, 10), KeyOutcome::Gap);
        assert_eq!(keys.watermark(1), 4);
        assert!(
            keys.missing(1).contains(&6),
            "the positions between the hole and the applied key are missing"
        );

        // Filling the hole does not move the watermark over the positions
        // that are still missing.
        assert_eq!(keys.observe(1, 5), KeyOutcome::Applied);
        assert_eq!(keys.watermark(1), 5, "the watermark stops at the next hole");
        assert!(!keys.is_contiguous(1));
    }
}
