//! Simultaneous editing (`sync`): the numbers the server lends this editor for what it makes —
//! entity handles, the numbers of generated names (`*U…` blocks, `*A…` groups) and constraint
//! ids. Two editors never get the same number, so two things made at once on two editors never
//! clash; without a lease every editor would count up from the same drawing and pick the same.
//!
//! The lease is shared by every copy of the drawing (undo steps, a command's starting drawing,
//! the views kept for the server): going back to an older copy never gives out a number again,
//! which could already be on its way to the others. Comparing two drawings ignores it.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};

/// Leased numbers are below this (the server lends 32-bit ids). When the lease runs out, a
/// number is made here instead and the command that took it is refused ([`IdLease::take_overrun`]).
pub const LEASE_LIMIT: u64 = 1 << 32;

#[derive(Debug, Default)]
struct State {
    /// Ranges not yet given out, `(next, end)` with `end` excluded, in the order they came.
    ranges: VecDeque<(u64, u64)>,
    /// Every range lent, `(from, end)`: the numbers that are this editor's.
    lent: Vec<(u64, u64)>,
    /// A number was made outside the lease since the last [`IdLease::take_overrun`].
    overrun: bool,
    /// The next number made outside the lease.
    spare: u64,
    /// Numbers made outside the lease since the last [`IdLease::take_short`]: how many more a
    /// refused command needed.
    short: u64,
}

/// The lease of one editor; off (`None`) when the drawing is not edited together.
#[derive(Clone, Debug, Default)]
pub struct IdLease(Option<Arc<Mutex<State>>>);

/// Every drawing compares equal whatever its lease: it is not part of the drawing.
impl PartialEq for IdLease {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl IdLease {
    /// A lease with nothing in it yet.
    pub fn on() -> IdLease {
        IdLease(Some(Arc::new(Mutex::new(State { spare: LEASE_LIMIT, ..State::default() }))))
    }

    pub fn is_on(&self) -> bool {
        self.0.is_some()
    }

    fn state(&self) -> Option<MutexGuard<'_, State>> {
        // A poisoned lock only means a panic while it was held; the ranges are still whole.
        self.0.as_ref().map(|m| m.lock().unwrap_or_else(std::sync::PoisonError::into_inner))
    }

    /// Adds `count` numbers from `from` (as the server lent them). Numbers at or above
    /// [`LEASE_LIMIT`], and 0, are left out.
    pub fn add(&self, from: u64, count: u64) {
        let Some(mut s) = self.state() else { return };
        let from = from.max(1);
        let end = from.saturating_add(count).min(LEASE_LIMIT);
        if from < end {
            s.ranges.push_back((from, end));
            s.lent.push((from, end));
        }
    }

    /// How many numbers are left.
    pub fn left(&self) -> u64 {
        self.state().map_or(0, |s| s.ranges.iter().map(|(a, b)| b - a).sum())
    }

    /// The number [`IdLease::take`] gives next, without taking it.
    pub fn peek(&self) -> Option<u64> {
        self.state()?.ranges.iter().find(|(a, b)| a < b).map(|(a, _)| *a)
    }

    /// Whether `n` is this editor's: lent to it, or made outside the lease here.
    pub fn is_mine(&self, n: u64) -> bool {
        self.state().is_some_and(|s| n >= LEASE_LIMIT || s.lent.iter().any(|(a, b)| (*a..*b).contains(&n)))
    }

    /// Whether `n` may still be given out here.
    pub fn holds(&self, n: u64) -> bool {
        self.state().is_some_and(|s| n >= s.spare || s.ranges.iter().any(|(a, b)| (*a..*b).contains(&n)))
    }

    /// The next leased number, if any is left.
    pub fn take(&self) -> Option<u64> {
        let mut s = self.state()?;
        while let Some((next, end)) = s.ranges.front_mut() {
            if *next < *end {
                let n = *next;
                *next += 1;
                return Some(n);
            }
            s.ranges.pop_front();
        }
        None
    }

    /// The next leased number, or — with the lease used up — a number above [`LEASE_LIMIT`] that
    /// marks the lease overrun. `None` when the lease is off.
    pub fn take_or_spare(&self) -> Option<u64> {
        if let Some(n) = self.take() {
            return Some(n);
        }
        let mut s = self.state()?;
        s.overrun = true;
        s.short = s.short.saturating_add(1);
        let n = s.spare;
        s.spare = n.saturating_add(1);
        Some(n)
    }

    /// Whether a number was made outside the lease since the last call (the command that made it
    /// has to be undone: its number may be another editor's).
    pub fn take_overrun(&self) -> bool {
        self.state().is_some_and(|mut s| std::mem::take(&mut s.overrun))
    }

    /// How many numbers were made outside the lease since the last call: the lease to ask for
    /// has to hold at least that many more.
    pub fn take_short(&self) -> u64 {
        self.state().map_or(0, |mut s| std::mem::take(&mut s.short))
    }

    /// Whether a number was made outside the lease and not yet taken by [`IdLease::take_overrun`].
    pub fn overrun(&self) -> bool {
        self.state().is_some_and(|s| s.overrun)
    }
}
