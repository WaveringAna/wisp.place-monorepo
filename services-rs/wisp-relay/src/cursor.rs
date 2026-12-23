//! Ordered accounting of relay sequences.
//!
//! A sequence becomes the cursor only once every operation it carried, and
//! every sequence before it, has completed.

use std::collections::VecDeque;

use crate::seek::{STAMPS, departure_time};

/// The largest integer a JavaScript number, and so a stored cursor, can hold.
const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;

pub fn is_valid_seq(seq: u64) -> bool {
    seq <= MAX_SAFE_INTEGER
}

/// A hold on a sequence, good for each of its operations. Holds from before a
/// reset are inert.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reservation(u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Admission {
    Reserved(Reservation),
    /// Invalid, duplicate or rewound: nothing to do.
    Ignored,
    /// The bounded queue has no room; ask again once a sequence completes.
    Full,
}

#[derive(Debug)]
struct Group {
    seq: u64,
    time_ms: Option<i64>,
    remaining: u32,
    failed: bool,
}

/// Tracks received sequences in arrival order.
///
/// The operations of one commit share a sequence and one queue slot. The newest
/// sequence stays open, and so is replayed by a reconnect, until the next one
/// or the end of the source seals it; an open one never becomes the cursor.
#[derive(Debug)]
pub struct CursorTracker {
    max_pending: usize,
    pending: VecDeque<Group>,
    /// Id of `pending[0]`. Ids keep counting across resets.
    first_id: u64,
    open: bool,
    cursor: Option<u64>,
    /// Times of the last [`STAMPS`] completed sequences that had one.
    stamps: VecDeque<i64>,
}

impl CursorTracker {
    pub fn new(max_pending: usize) -> Self {
        Self {
            max_pending: max_pending.max(1),
            pending: VecDeque::new(),
            first_id: 0,
            open: false,
            cursor: None,
            stamps: VecDeque::with_capacity(STAMPS),
        }
    }

    /// The cursor to persist or reconnect from. While the first sequence is
    /// unfinished it is the one before it, so that sequence is replayed.
    pub fn resumable_cursor(&self) -> Option<u64> {
        self.cursor
            .or_else(|| self.pending.front()?.seq.checked_sub(1))
    }

    /// Relay time at [`Self::resumable_cursor`], in epoch milliseconds, once
    /// enough sequences completed to tell it from a wrong clock.
    pub fn resumable_time_ms(&self) -> Option<i64> {
        departure_time(self.stamps.iter().copied())
    }

    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    /// Accept a sequence with this many operations to complete, all at once: a
    /// seal between two of them would let the cursor pass the second.
    pub fn admit(&mut self, seq: u64, time_ms: Option<i64>, operations: u32) -> Admission {
        if !is_valid_seq(seq) || self.is_stale(seq) {
            return Admission::Ignored;
        }
        if self.open
            && let Some(newest) = self.pending.back_mut()
            && newest.seq == seq
        {
            newest.remaining += operations;
            return Admission::Reserved(self.newest_id());
        }

        // Seal before looking at capacity: with room for one sequence, a
        // completed one must make way for the next.
        self.seal();
        if self.pending.len() >= self.max_pending {
            return Admission::Full;
        }
        self.pending.push_back(Group {
            seq,
            time_ms,
            remaining: operations,
            failed: false,
        });
        self.open = true;
        Admission::Reserved(self.newest_id())
    }

    pub fn complete(&mut self, reservation: Reservation) {
        if let Some(group) = self.group(reservation) {
            group.remaining -= 1;
            self.advance();
        }
    }

    /// Hold the cursor before this sequence until a reset replays it.
    pub fn fail(&mut self, reservation: Reservation) {
        if let Some(group) = self.group(reservation) {
            group.remaining -= 1;
            group.failed = true;
        }
    }

    /// Declare the newest sequence complete in itself: no more operations.
    pub fn seal(&mut self) {
        self.open = false;
        self.advance();
    }

    /// Forget everything and continue from a known safe cursor, possibly of
    /// another relay.
    pub fn reset(&mut self, cursor: Option<u64>) {
        self.stamps.clear();
        self.resume(cursor);
    }

    /// Forget pending work, for the same relay to replay it.
    pub fn rewind(&mut self) {
        self.resume(self.resumable_cursor());
    }

    fn resume(&mut self, cursor: Option<u64>) {
        self.first_id += self.pending.len() as u64;
        self.pending.clear();
        self.open = false;
        self.cursor = cursor.filter(|seq| is_valid_seq(*seq));
    }

    fn is_stale(&self, seq: u64) -> bool {
        if self.cursor.is_some_and(|cursor| seq <= cursor) {
            return true;
        }
        self.pending
            .back()
            .is_some_and(|newest| seq < newest.seq || (seq == newest.seq && !self.open))
    }

    fn newest_id(&self) -> Reservation {
        Reservation(self.first_id + self.pending.len() as u64 - 1)
    }

    fn group(&mut self, reservation: Reservation) -> Option<&mut Group> {
        let index = reservation.0.checked_sub(self.first_id)?;
        self.pending
            .get_mut(index as usize)
            .filter(|group| !group.failed && group.remaining > 0)
    }

    fn advance(&mut self) {
        while let Some(first) = self.pending.front() {
            let open = self.open && self.pending.len() == 1;
            if open || first.failed || first.remaining > 0 {
                break;
            }
            self.cursor = Some(first.seq);
            if let Some(time_ms) = first.time_ms {
                if self.stamps.len() == STAMPS {
                    self.stamps.pop_front();
                }
                self.stamps.push_back(time_ms);
            }
            self.pending.pop_front();
            self.first_id += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reserve(tracker: &mut CursorTracker, seq: u64, time_ms: Option<i64>) -> Reservation {
        match tracker.admit(seq, time_ms, 1) {
            Admission::Reserved(reservation) => reservation,
            other => panic!("{seq} was not admitted: {other:?}"),
        }
    }

    fn from(cursor: u64, max: usize) -> CursorTracker {
        let mut tracker = CursorTracker::new(max);
        tracker.reset(Some(cursor));
        tracker
    }

    #[test]
    fn later_work_does_not_pass_an_earlier_slow_sequence() {
        let mut tracker = CursorTracker::new(10);
        let slow = reserve(&mut tracker, 41, None);
        let fast = reserve(&mut tracker, 42, None);
        tracker.complete(fast);
        assert_eq!(tracker.cursor, None);
        assert_eq!(tracker.resumable_cursor(), Some(40));

        tracker.complete(slow);
        // 42 is still open: another operation of the same commit may follow.
        assert_eq!(tracker.cursor, Some(41));
        tracker.seal();
        assert_eq!(tracker.cursor, Some(42));
    }

    #[test]
    fn only_the_completed_prefix_is_resumable() {
        let mut tracker = from(500, 10);
        let completed = reserve(&mut tracker, 501, None);
        let failed = reserve(&mut tracker, 502, None);
        tracker.complete(completed);
        tracker.fail(failed);
        tracker.seal();
        assert_eq!(tracker.resumable_cursor(), Some(501));
        assert_eq!(tracker.pending_count(), 1);

        tracker.rewind();
        let replayed = reserve(&mut tracker, 502, None);
        tracker.complete(failed);
        tracker.seal();
        assert_eq!(tracker.cursor, Some(501), "a stale hold must be inert");
        tracker.complete(replayed);
        assert_eq!(tracker.cursor, Some(502));
    }

    #[test]
    fn a_sequence_waits_for_all_its_operations() {
        let mut tracker = CursorTracker::new(1);
        let Admission::Reserved(commit) = tracker.admit(100, None, 2) else {
            panic!("not admitted");
        };
        assert_eq!(tracker.pending_count(), 1);
        tracker.complete(commit);
        assert_eq!(tracker.admit(101, None, 1), Admission::Full);
        tracker.complete(commit);
        reserve(&mut tracker, 101, None);
        assert_eq!(tracker.cursor, Some(100));
    }

    #[test]
    fn a_sequence_without_operations_completes_with_the_next() {
        let mut tracker = CursorTracker::new(1);
        assert!(matches!(tracker.admit(5, None, 0), Admission::Reserved(_)));
        assert_eq!(tracker.resumable_cursor(), Some(4));
        assert!(matches!(tracker.admit(6, None, 0), Admission::Reserved(_)));
        assert_eq!(tracker.resumable_cursor(), Some(5));
    }

    #[test]
    fn a_failed_operation_fails_its_whole_sequence() {
        let mut tracker = CursorTracker::new(4);
        let first = reserve(&mut tracker, 100, None);
        let second = reserve(&mut tracker, 100, None);
        tracker.fail(first);
        tracker.complete(second);
        tracker.seal();
        assert_eq!(tracker.cursor, None);
        assert_eq!(tracker.resumable_cursor(), Some(99));
    }

    #[test]
    fn rejects_invalid_duplicate_and_rewound_sequences() {
        let mut tracker = from(50, 2);
        for seq in [MAX_SAFE_INTEGER + 1, 50, 49] {
            assert_eq!(tracker.admit(seq, None, 1), Admission::Ignored);
        }
        let next = reserve(&mut tracker, 51, None);
        tracker.complete(next);
        tracker.seal();
        assert_eq!(tracker.cursor, Some(51));
        assert_eq!(tracker.admit(51, None, 1), Admission::Ignored);
    }

    #[test]
    fn a_sealed_unfinished_sequence_is_not_extended() {
        let mut tracker = CursorTracker::new(4);
        let held = reserve(&mut tracker, 7, None);
        tracker.seal();
        assert_eq!(tracker.admit(7, None, 1), Admission::Ignored);
        tracker.complete(held);
        assert_eq!(tracker.cursor, Some(7));
    }

    #[test]
    fn sequence_zero_has_no_cursor_before_it() {
        let mut tracker = CursorTracker::new(4);
        reserve(&mut tracker, 0, None);
        assert_eq!(tracker.resumable_cursor(), None);
    }

    fn pass(tracker: &mut CursorTracker, seq: u64, time_ms: Option<i64>) {
        let reservation = reserve(tracker, seq, time_ms);
        tracker.complete(reservation);
        tracker.seal();
    }

    #[test]
    fn the_relay_time_comes_from_distinct_completed_sequences() {
        let mut tracker = CursorTracker::new(10);
        for seq in 1..=7 {
            pass(&mut tracker, seq, Some(seq as i64 * 1_000));
        }
        pass(&mut tracker, 8, None);
        reserve(&mut tracker, 9, Some(9_000));
        assert_eq!(tracker.resumable_time_ms(), None, "9 is unfinished");

        tracker.rewind();
        for seq in 1..=8 {
            assert_eq!(tracker.admit(seq, Some(0), 0), Admission::Ignored);
        }
        assert_eq!(tracker.resumable_time_ms(), None, "replays add nothing");
        pass(&mut tracker, 9, Some(9_000));
        assert_eq!(tracker.resumable_time_ms(), Some(2_000));
        pass(&mut tracker, 10, Some(10_000));
        assert_eq!(tracker.resumable_time_ms(), Some(3_000));
        tracker.rewind();
        assert_eq!(tracker.resumable_time_ms(), Some(3_000));

        tracker.reset(Some(50));
        assert_eq!(tracker.resumable_time_ms(), None, "another relay's time");
    }

    #[test]
    fn wrong_clocks_do_not_move_the_relay_time_forward() {
        let time_after = |times: [i64; STAMPS]| {
            let mut tracker = CursorTracker::new(10);
            for (seq, time_ms) in (1..).zip(times) {
                pass(&mut tracker, seq, Some(time_ms));
            }
            tracker.resumable_time_ms()
        };
        const FAST: i64 = 7_200_000;
        let six_fast = [1_000, 1_001, FAST, FAST, FAST, FAST, FAST, FAST];
        assert_eq!(time_after(six_fast), Some(1_001));
        // Nor does one old stamp cause a long replay.
        let one_old = [FAST, FAST, FAST, 0, FAST, FAST, FAST, FAST];
        assert_eq!(time_after(one_old), Some(FAST));
    }
}
