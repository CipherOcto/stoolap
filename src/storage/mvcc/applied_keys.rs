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
//! See RFC-0978 §The requirements, R3, R10, R14, R19 and R20.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};

/// How many applied entry digests the reader keeps per writer epoch.
///
/// The window is bounded on purpose. The reader remembers the entries it
/// applied **recently**, and a divergent entry that arrives long after the
/// window has moved on is not a divergence the reader can still see: it is
/// reported by the ordering rule instead. An unbounded window would grow the
/// reader's memory with every entry it ever applied, which is a cost no
/// database pays for a check it makes on the entries that are still arriving.
///
/// See RFC-0978 §The requirements, R20.
pub const APPLIED_ENTRY_DIGEST_WINDOW: usize = 64;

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
    /// The key the applied run opens at, per writer epoch. This is the
    /// snapshot cut, or the first entry the reader applied for that epoch.
    base: BTreeMap<u64, u64>,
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
    /// The digest of the entry applied at each writer key, per writer epoch.
    ///
    /// One writer has one entry at each position in its order. Two entries at
    /// one position are an **equivocation**: the writer said two different
    /// things about one place in its own log, and only one of them can be
    /// true. The digest is what tells the two apart — the same entry sent
    /// twice has the same digest, and two different entries do not.
    ///
    /// The window is bounded: see [`APPLIED_ENTRY_DIGEST_WINDOW`].
    ///
    /// See RFC-0978 §The requirements, R20.
    entries: BTreeMap<u64, BTreeMap<u64, [u8; 32]>>,
}

impl AppliedKeys {
    /// Record the arrival of the writer key `(epoch, lsn)`.
    ///
    /// The outcome says what the arrival means for the reader's claim: it
    /// continues the run, it is a replay, or it left a hole.
    pub fn observe(&mut self, epoch: u64, lsn: u64) -> KeyOutcome {
        // The first key this reader applies for this writer opens the run.
        // Everything after it is measured against that base.
        if let Entry::Vacant(base) = self.base.entry(epoch) {
            base.insert(lsn);
            self.contiguous.insert(epoch, lsn);
            self.highest.insert(epoch, lsn);
            return KeyOutcome::Applied;
        }

        let contiguous = self.contiguous.get(&epoch).copied().unwrap_or(0);
        let highest = self.highest.get(&epoch).copied().unwrap_or(0);

        if lsn <= contiguous {
            // At or below the watermark: already applied. A replay.
            return KeyOutcome::Replay;
        }

        // Was this key one of the holes? If so, the hole closes and the run
        // may extend over it.
        let was_missing = self
            .missing
            .get(&epoch)
            .map(|m| m.contains(&lsn))
            .unwrap_or(false);

        if lsn == contiguous + 1 || was_missing {
            // The hole this key filled is closed.
            if let Some(missing) = self.missing.get_mut(&epoch) {
                missing.remove(&lsn);
            }
            if lsn > highest {
                self.highest.insert(epoch, lsn);
            }
            self.advance(epoch);
            return KeyOutcome::Applied;
        }

        // A jump: everything between the watermark's next and this key is
        // missing. The watermark does not move over the hole.
        let next = contiguous + 1;
        let missing = self.missing.entry(epoch).or_default();
        for key in next..lsn {
            missing.insert(key);
        }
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
            let missing = self.missing.get(&epoch);
            if missing.map(|m| m.contains(&next)).unwrap_or(false) {
                return;
            }
            self.contiguous.insert(epoch, next);
        }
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
        self.base.insert(epoch, cut);
        self.contiguous.insert(epoch, cut);
        self.highest.insert(epoch, cut);
        self.missing.entry(epoch).or_default().clear();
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

    /// Whether the reader holds the writer's state at its watermark.
    pub fn is_contiguous(&self, epoch: u64) -> bool {
        self.missing
            .get(&epoch)
            .map(|m| m.is_empty())
            .unwrap_or(true)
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

    /// Record the entry applied at this writer position.
    ///
    /// The window is trimmed to the most recent keys, so the memory the
    /// reader spends on this is bounded no matter how many entries it
    /// applies.
    ///
    /// See RFC-0978 §The requirements, R20.
    pub fn record_entry(&mut self, epoch: u64, lsn: u64, digest: [u8; 32]) {
        let at = self.entries.entry(epoch).or_default();
        at.insert(lsn, digest);
        while at.len() > APPLIED_ENTRY_DIGEST_WINDOW {
            let Some(oldest) = at.keys().next().copied() else {
                break;
            };
            at.remove(&oldest);
        }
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
    /// See RFC-0978 §The requirements, R10 and R17.
    pub fn held_state(&self, epoch: u64) -> Option<HeldWriterState> {
        // No base means no run: the reader holds nothing of this writer.
        self.base.get(&epoch)?;
        Some(HeldWriterState {
            held_lsn: self.watermark(epoch),
            holds_state: self.is_contiguous(epoch),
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
    fn the_run_opens_at_the_first_applied_key() {
        // A reader that joined the writer's stream partway through does not
        // hold the keys below its first entry, and must not claim to be
        // missing them: the run opens there.
        let mut keys = AppliedKeys::default();
        assert_eq!(keys.observe(1, 500), KeyOutcome::Applied);
        assert_eq!(keys.watermark(1), 500);
        assert_eq!(keys.base(1), Some(500));
        assert!(keys.missing(1).is_empty());
        // And the next key continues it.
        assert_eq!(keys.observe(1, 501), KeyOutcome::Applied);
        assert_eq!(keys.watermark(1), 501);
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
    fn the_digest_window_is_bounded_and_keeps_the_newest() {
        let mut keys = AppliedKeys::default();
        for lsn in 1..=(APPLIED_ENTRY_DIGEST_WINDOW as u64 + 10) {
            keys.record_entry(1, lsn, [lsn as u8; 32]);
        }
        // The window moved on: the oldest positions are forgotten.
        assert!(!keys.equivocated(1, 1, &[9u8; 32]));
        // The newest ones are still remembered.
        let newest = APPLIED_ENTRY_DIGEST_WINDOW as u64 + 10;
        assert!(keys.equivocated(1, newest, &[9u8; 32]));
    }
}
