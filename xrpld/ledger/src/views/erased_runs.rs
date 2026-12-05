//! rippled 7b22c26670 `erasedRuns_`: a memo of contiguous runs of erased
//! base keys used by the state tables' `succ`.
//!
//! Without it, a transaction (or an open ledger) that walks a directory it
//! is deleting from, for example a payment consuming a deep order book, asks
//! the base for every erased key again on each `succ`, which is quadratic.
//! `runs[a] = b` means every key of the base from `a` through `b` is erased in
//! the owning table. The facts depend only on the base, which does not change
//! under the table, and on erasures, so they stay valid until an erased key
//! is brought back (`clear` on that path).
//!
//! The memo is behind a mutex because `succ` takes `&self` and views are
//! `Sync`: a published open view is read by several threads at once.

use std::collections::BTreeMap;
use std::sync::Mutex;

use basics::base_uint::Uint256;

use crate::read_view::ViewError;

#[derive(Default)]
pub(crate) struct ErasedRuns {
    runs: Mutex<BTreeMap<Uint256, Uint256>>,
}

impl ErasedRuns {
    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<Uint256, Uint256>> {
        // The map holds plain keys: a panic while it was locked cannot leave
        // it half-written in a way that matters, so recover the guard.
        self.runs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Forget every run. Call when an erased key is re-inserted.
    pub(crate) fn clear(&self) {
        self.lock().clear();
    }

    /// The first base successor of `key` (bounded by `last`, as the base
    /// applies it) that `is_erased` does not report as erased, skipping
    /// memoized runs and recording the run this walk proved.
    pub(crate) fn skip_erased_base(
        &self,
        key: Uint256,
        last: Option<Uint256>,
        mut base_succ: impl FnMut(Uint256, Option<Uint256>) -> Result<Option<Uint256>, ViewError>,
        is_erased: impl Fn(&Uint256) -> bool,
    ) -> Result<Option<Uint256>, ViewError> {
        let mut next = Some(key);
        let mut first_erased = None;
        let mut last_erased = None;
        let mut memo_jumped = false;
        while let Some(current) = next {
            next = base_succ(current, last)?;
            let Some(candidate) = next else {
                break;
            };
            if !is_erased(&candidate) {
                break;
            }
            first_erased.get_or_insert(candidate);
            last_erased = Some(candidate);
            let run_end = self.lock().get(&candidate).copied();
            if let Some(run_end) = run_end {
                next = Some(run_end);
                last_erased = Some(run_end);
                memo_jumped = true;
            }
        }

        // Debug self-check, as in rippled: a jump must agree with the plain
        // one-at-a-time walk, so a stale memo fails here.
        if cfg!(debug_assertions) && memo_jumped {
            let mut verify = Some(key);
            while let Some(current) = verify {
                verify = base_succ(current, last)?;
                match verify {
                    Some(candidate) if is_erased(&candidate) => {}
                    _ => break,
                }
            }
            debug_assert_eq!(verify, next, "erased-run memo matches the plain walk");
        }

        if let (Some(first), Some(last)) = (first_erased, last_erased)
            && first != last
        {
            self.lock().insert(first, last);
        }
        Ok(next)
    }
}

impl Clone for ErasedRuns {
    fn clone(&self) -> Self {
        Self {
            runs: Mutex::new(self.lock().clone()),
        }
    }
}

impl std::fmt::Debug for ErasedRuns {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ErasedRuns")
            .field("runs", &self.lock().len())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::collections::BTreeSet;

    use basics::base_uint::Uint256;

    use super::ErasedRuns;

    fn base_succ(
        base: &BTreeSet<Uint256>,
        calls: &Cell<usize>,
    ) -> impl FnMut(Uint256, Option<Uint256>) -> Result<Option<Uint256>, crate::read_view::ViewError>
    {
        move |key, last| {
            calls.set(calls.get() + 1);
            Ok(base
                .range((std::ops::Bound::Excluded(key), std::ops::Bound::Unbounded))
                .next()
                .copied()
                .filter(|next| last.is_none_or(|last| *next < last)))
        }
    }

    /// rippled SuccMemo_test: the memoized walk returns the same key as the
    /// plain walk, repeated walks over a long erased run stay linear, and a
    /// cleared memo walks again.
    #[test]
    fn memoized_walk_matches_plain_walk_and_skips_known_runs() {
        let base = (1..=1_000u64)
            .map(Uint256::from_u64)
            .collect::<BTreeSet<_>>();
        let erased = (1..=999u64).map(Uint256::from_u64).collect::<BTreeSet<_>>();
        let memo = ErasedRuns::default();
        let calls = Cell::new(0);
        let is_erased = |key: &Uint256| erased.contains(key);

        let first = memo
            .skip_erased_base(Uint256::zero(), None, base_succ(&base, &calls), is_erased)
            .expect("walk");
        assert_eq!(first, Some(Uint256::from_u64(1_000)));
        let plain_calls = calls.get();
        assert_eq!(plain_calls, 1_000);

        calls.set(0);
        let second = memo
            .skip_erased_base(Uint256::zero(), None, base_succ(&base, &calls), is_erased)
            .expect("walk");
        assert_eq!(second, first);
        // One call to reach the run, one past it; debug builds also run the
        // plain self-check walk.
        let expected = if cfg!(debug_assertions) {
            2 + plain_calls
        } else {
            2
        };
        assert_eq!(calls.get(), expected);

        // A bound inside the run is still honoured.
        let bounded = memo
            .skip_erased_base(
                Uint256::zero(),
                Some(Uint256::from_u64(500)),
                base_succ(&base, &calls),
                is_erased,
            )
            .expect("walk");
        assert_eq!(bounded, None);

        // Re-inserting an erased key invalidates the memo.
        memo.clear();
        let mut erased = erased.clone();
        erased.remove(&Uint256::from_u64(400));
        let after = memo
            .skip_erased_base(Uint256::zero(), None, base_succ(&base, &calls), |key| {
                erased.contains(key)
            })
            .expect("walk");
        assert_eq!(after, Some(Uint256::from_u64(400)));
    }
}
