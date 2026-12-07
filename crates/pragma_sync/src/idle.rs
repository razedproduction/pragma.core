use crossbeam_utils::CachePadded;

use crate::primitives::{AtomicU64, Ordering};

/// Bits per mask word.
const WORD_BITS: usize = 64;

/// A lock-free set of sleeping pool workers: one bit per worker index (DECISIONS #49).
///
/// A worker announces sleep with [`insert`](Self::insert) (`fetch_or`) and leaves the set with
/// [`remove`](Self::remove) (`fetch_and`); a pusher claims one sleeper with [`pop`](Self::pop),
/// whose `fetch_and` decides which of several concurrent pushers gets a given worker. Up to 64
/// workers fit in one word; larger pools use one cache-padded word per 64 workers.
///
/// Every RMW is `SeqCst`, so the set takes part in the pool's "no lost wakeups" protocol:
/// the sleeper inserts itself, issues a `SeqCst` fence and rechecks the queues; the pusher
/// publishes a task, issues a `SeqCst` fence and checks the set (loom model in `tests/loom.rs`).
///
/// Indices outside the capacity are ignored: `insert` does nothing and `pop` never returns them.
#[derive(Debug)]
pub struct IdleSet {
    words: Box<[CachePadded<AtomicU64>]>,
}

impl IdleSet {
    /// An empty set for indices `0..capacity`.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        let words = capacity.div_ceil(WORD_BITS).max(1);
        Self {
            words: (0..words)
                .map(|_| CachePadded::new(AtomicU64::new(0)))
                .collect(),
        }
    }

    /// The word holding `index` and the bit of `index` in it.
    fn locate(&self, index: usize) -> Option<(&AtomicU64, u64)> {
        let word = self.words.get(index / WORD_BITS)?;
        let bit = 1_u64 << (index % WORD_BITS);
        Some((word, bit))
    }

    /// Adds `index` to the set (the worker is about to sleep).
    pub fn insert(&self, index: usize) {
        if let Some((word, bit)) = self.locate(index) {
            word.fetch_or(bit, Ordering::SeqCst);
        }
    }

    /// Removes `index` from the set; `true` if it was there (nobody claimed it with `pop`).
    pub fn remove(&self, index: usize) -> bool {
        self.locate(index)
            .is_some_and(|(word, bit)| word.fetch_and(!bit, Ordering::SeqCst) & bit != 0)
    }

    /// Claims one member and removes it from the set: the lowest index, so in a steady state the
    /// same few workers keep getting woken while the rest stay asleep. Two concurrent `pop`s never
    /// return the same index.
    ///
    /// The lowest index says nothing about where the worker runs: a topology-aware wakeup (a
    /// sleeper sharing a cache with the pusher) would have to search the set by core, not take
    /// the lowest bit.
    pub fn pop(&self) -> Option<usize> {
        for (w, word) in self.words.iter().enumerate() {
            let mut current = word.load(Ordering::SeqCst);
            while current != 0 {
                let bit = current & current.wrapping_neg();
                let previous = word.fetch_and(!bit, Ordering::SeqCst);
                if previous & bit != 0 {
                    let offset = usize::try_from(bit.trailing_zeros()).unwrap_or(0);
                    return Some(w.saturating_mul(WORD_BITS).saturating_add(offset));
                }
                // Someone else claimed (or the worker removed) this bit: retry with what is left.
                current = previous & !bit;
            }
        }
        None
    }

    /// Empties the set (every worker is about to be woken anyway).
    pub fn clear(&self) {
        for word in &*self.words {
            word.store(0, Ordering::SeqCst);
        }
    }

    /// Whether no worker is in the set (`SeqCst` loads: the pusher's side of the protocol).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.words.iter().all(|w| w.load(Ordering::SeqCst) == 0)
    }

    /// Like [`is_empty`](Self::is_empty) with `Relaxed` loads: a hint for callers that may miss a
    /// worker that is just falling asleep (it wakes on the next push or its park timeout).
    #[must_use]
    pub fn is_empty_relaxed(&self) -> bool {
        self.words.iter().all(|w| w.load(Ordering::Relaxed) == 0)
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::sync::{Arc, Mutex};

    #[test]
    fn insert_remove_pop() {
        let set = IdleSet::new(3);
        assert!(set.is_empty());
        set.insert(2);
        set.insert(0);
        assert!(!set.is_empty());
        assert!(!set.is_empty_relaxed());
        assert_eq!(set.pop(), Some(0));
        assert!(set.remove(2));
        assert!(!set.remove(2));
        assert_eq!(set.pop(), None);
        assert!(set.is_empty());
    }

    #[test]
    fn indices_beyond_capacity_are_ignored() {
        let set = IdleSet::new(1);
        set.insert(64);
        assert!(set.is_empty());
        assert!(!set.remove(64));
    }

    #[test]
    fn several_words() {
        let set = IdleSet::new(200);
        for i in [199, 64, 63, 0, 130] {
            set.insert(i);
        }
        let mut popped = Vec::new();
        while let Some(i) = set.pop() {
            popped.push(i);
        }
        assert_eq!(popped, [0, 63, 64, 130, 199]);
        set.insert(5);
        set.insert(150);
        set.clear();
        assert!(set.is_empty());
    }

    #[test]
    fn concurrent_pops_claim_each_member_once() {
        for _ in 0..50 {
            let set = Arc::new(IdleSet::new(128));
            for i in 0..128 {
                set.insert(i);
            }
            let claimed = Arc::new(Mutex::new(Vec::new()));
            let threads: Vec<_> = (0..4)
                .map(|_| {
                    let (set, claimed) = (Arc::clone(&set), Arc::clone(&claimed));
                    std::thread::spawn(move || {
                        while let Some(i) = set.pop() {
                            claimed.lock().unwrap().push(i);
                        }
                    })
                })
                .collect();
            for t in threads {
                t.join().unwrap();
            }
            let claimed = claimed.lock().unwrap();
            let unique: HashSet<_> = claimed.iter().copied().collect();
            assert_eq!(claimed.len(), 128);
            assert_eq!(unique.len(), 128);
        }
    }
}
