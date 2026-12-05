//! Validator squelch tracking aligned with `overlay/Squelch.h`.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use protocol::PublicKey;

use crate::slot::{
    Clock, MAX_SQUELCHED_VALIDATORS, MAX_UNSQUELCH_EXPIRE_PEERS, MIN_UNSQUELCH_EXPIRE, SystemClock,
};

/// The outcome of `Squelch::add_squelch` (rippled `AddSquelchResult`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddSquelchResult {
    /// The squelch was stored or refreshed.
    Added,
    /// The duration is outside the allowed range; any squelch was removed.
    InvalidDuration,
    /// `MAX_SQUELCHED_VALIDATORS` are already squelched.
    LimitReached,
}

#[derive(Debug)]
pub struct Squelch {
    clock: Arc<dyn Clock>,
    squelched: HashMap<PublicKey, Duration>,
}

impl Default for Squelch {
    fn default() -> Self {
        Self::new(Arc::new(SystemClock))
    }
}

impl Squelch {
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        Self {
            clock,
            squelched: HashMap::new(),
        }
    }

    /// rippled `Squelch::addSquelch`: refresh a known validator's squelch,
    /// or add one if fewer than `MAX_SQUELCHED_VALIDATORS` are squelched once
    /// the expired ones are swept.
    pub fn add_squelch(
        &mut self,
        validator: PublicKey,
        squelch_duration: Duration,
    ) -> AddSquelchResult {
        if squelch_duration < MIN_UNSQUELCH_EXPIRE || squelch_duration > MAX_UNSQUELCH_EXPIRE_PEERS
        {
            tracing::error!(
                target: "overlay",
                "squelch: invalid squelch duration {}",
                squelch_duration.as_secs()
            );
            // Unsquelch if the duration is invalid.
            self.remove_squelch(validator);
            return AddSquelchResult::InvalidDuration;
        }

        let expire = self.clock.now() + squelch_duration;
        if let Some(existing) = self.squelched.get_mut(&validator) {
            *existing = expire;
            return AddSquelchResult::Added;
        }

        if self.squelched.len() >= MAX_SQUELCHED_VALIDATORS {
            self.expire_squelches();
        }
        if self.squelched.len() >= MAX_SQUELCHED_VALIDATORS {
            tracing::debug!(
                target: "overlay",
                "squelch: too many squelched validators {}",
                self.squelched.len()
            );
            return AddSquelchResult::LimitReached;
        }

        self.squelched.insert(validator, expire);
        AddSquelchResult::Added
    }

    /// rippled `Squelch::expireSquelches`: remove every expired squelch to
    /// make room once the map is full. Squelches are otherwise removed only
    /// when a message from the validator is about to be sent.
    fn expire_squelches(&mut self) {
        let now = self.clock.now();
        self.squelched.retain(|_, expire_at| *expire_at > now);
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.squelched.len()
    }

    pub fn remove_squelch(&mut self, validator: PublicKey) {
        self.squelched.remove(&validator);
    }

    pub fn expire_squelch(&mut self, validator: PublicKey) -> bool {
        let now = self.clock.now();
        match self.squelched.get(&validator).copied() {
            None => true,
            Some(expire_at) if expire_at > now => false,
            Some(_) => {
                self.squelched.remove(&validator);
                true
            }
        }
    }

    pub fn is_squelched(&mut self, validator: PublicKey) -> bool {
        !self.expire_squelch(validator)
    }

    pub fn expiration(&self, validator: PublicKey) -> Option<Duration> {
        self.squelched.get(&validator).copied()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use protocol::{KeyType, SecretKey, derive_public_key};

    use super::{AddSquelchResult, Squelch};
    use crate::slot::{
        MAX_SQUELCHED_VALIDATORS, MAX_UNSQUELCH_EXPIRE_PEERS, MIN_UNSQUELCH_EXPIRE, ManualClock,
    };

    fn validator(index: u32) -> protocol::PublicKey {
        let mut seed = [1u8; 32];
        seed[..4].copy_from_slice(&index.to_be_bytes());
        derive_public_key(KeyType::Ed25519, &SecretKey::from_bytes(seed)).expect("validator key")
    }

    // reduce_relay_test testSquelchLimit / testSquelchExpiredEviction.
    #[test]
    fn squelches_are_capped_at_max_squelched_validators() {
        let clock = Arc::new(ManualClock::new(Duration::from_secs(1_000)));
        let mut squelch = Squelch::new(clock.clone());
        for index in 0..MAX_SQUELCHED_VALIDATORS as u32 {
            assert_eq!(
                squelch.add_squelch(validator(index), MIN_UNSQUELCH_EXPIRE),
                AddSquelchResult::Added
            );
        }
        let extra = validator(MAX_SQUELCHED_VALIDATORS as u32);
        assert_eq!(
            squelch.add_squelch(extra, MIN_UNSQUELCH_EXPIRE),
            AddSquelchResult::LimitReached
        );
        assert!(!squelch.is_squelched(extra));

        // Refreshing a validator already squelched still succeeds at the cap.
        assert_eq!(
            squelch.add_squelch(validator(0), MAX_UNSQUELCH_EXPIRE_PEERS),
            AddSquelchResult::Added
        );
        assert_eq!(squelch.len(), MAX_SQUELCHED_VALIDATORS);

        // Once the others expire, the sweep makes room.
        clock.advance(MIN_UNSQUELCH_EXPIRE + Duration::from_secs(1));
        assert_eq!(
            squelch.add_squelch(extra, MIN_UNSQUELCH_EXPIRE),
            AddSquelchResult::Added
        );
        assert_eq!(squelch.len(), 2, "validator 0 refreshed, extra added");
    }

    #[test]
    fn an_out_of_range_duration_removes_the_squelch() {
        let clock = Arc::new(ManualClock::new(Duration::from_secs(1_000)));
        let mut squelch = Squelch::new(clock);
        let key = validator(7);
        assert_eq!(
            squelch.add_squelch(key, MIN_UNSQUELCH_EXPIRE),
            AddSquelchResult::Added
        );
        assert_eq!(
            squelch.add_squelch(key, MAX_UNSQUELCH_EXPIRE_PEERS + Duration::from_secs(1)),
            AddSquelchResult::InvalidDuration
        );
        assert!(squelch.expiration(key).is_none());
    }

    #[test]
    fn squelch_expires_and_rejects_invalid_durations() {
        let clock = Arc::new(ManualClock::new(Duration::from_secs(1_000)));
        let secret = SecretKey::from_bytes([7u8; 32]);
        let validator =
            derive_public_key(KeyType::Secp256k1, &secret).expect("validator public key");
        let mut squelch = Squelch::new(clock.clone());

        assert_eq!(
            squelch.add_squelch(validator, Duration::from_secs(1)),
            AddSquelchResult::InvalidDuration
        );
        assert!(squelch.expiration(validator).is_none());

        assert_eq!(
            squelch.add_squelch(validator, MIN_UNSQUELCH_EXPIRE),
            AddSquelchResult::Added
        );
        assert!(squelch.is_squelched(validator));

        clock.advance(MAX_UNSQUELCH_EXPIRE_PEERS + Duration::from_secs(1));
        assert!(!squelch.is_squelched(validator));
        assert!(squelch.expiration(validator).is_none());
    }
}
