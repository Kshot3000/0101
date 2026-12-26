//! Keeps the mining hash ready for the keys in use.

use std::{
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    thread,
};

use zero1_consensus::headers::KeyedPow;
use zero1_core::{hash::Hash256, pow::PowHasher};
use zero1_randomx::Verifier;

/// A mining hash that can get a key ready ahead of time.
pub trait Pow: KeyedPow + Send + Sync + 'static {
    /// Returns at once. The work goes on in the background.
    fn prepare(self: Arc<Self>, _key: Hash256) {}
}

/// How many keys to keep. Each takes 256 MB. Two are in use around the time
/// when the key changes.
const KEPT: usize = 2;

/// The real mining hash.
#[derive(Default)]
pub struct MiningKeys {
    /// The one used last comes last.
    ready: Mutex<Vec<(Hash256, Arc<Verifier>)>>,
    /// Held while a key is made ready, so that this never happens twice at once.
    making: Mutex<()>,
}

impl MiningKeys {
    fn ready(&self) -> MutexGuard<'_, Vec<(Hash256, Arc<Verifier>)>> {
        self.ready.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn find(&self, key: &Hash256) -> Option<Arc<Verifier>> {
        let mut ready = self.ready();
        let place = ready.iter().position(|(other, _)| other == key)?;
        let entry = ready.remove(place);
        let verifier = entry.1.clone();
        ready.push(entry);
        Some(verifier)
    }

    fn get(&self, key: &Hash256) -> Arc<Verifier> {
        if let Some(verifier) = self.find(key) {
            return verifier;
        }
        let _making = self.making.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(verifier) = self.find(key) {
            return verifier;
        }
        // Room is made first, so that there are never more than `KEPT`.
        {
            let mut ready = self.ready();
            let surplus = (ready.len() + 1).saturating_sub(KEPT);
            ready.drain(..surplus);
        }
        // A node that cannot check blocks must not go on.
        let verifier = Verifier::new(key)
            .unwrap_or_else(|error| panic!("the mining hash cannot be checked: {error}"));
        let verifier = Arc::new(verifier);
        self.ready().push((*key, verifier.clone()));
        verifier
    }
}

impl KeyedPow for MiningKeys {
    fn pow_hash(&self, key: &Hash256, header: &[u8]) -> Hash256 {
        self.get(key).pow_hash(header)
    }
}

impl Pow for MiningKeys {
    fn prepare(self: Arc<Self>, key: Hash256) {
        if !self.ready().iter().any(|(other, _)| *other == key) {
            thread::spawn(move || self.get(&key));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_keys_used_last() {
        let keys = Arc::new(MiningKeys::default());
        let key = |number| Hash256([number; 32]);
        let first = keys.pow_hash(&key(1), b"header");
        assert_ne!(keys.pow_hash(&key(2), b"header"), first);
        assert_eq!(keys.pow_hash(&key(1), b"header"), first);
        keys.clone().prepare(key(1));
        keys.pow_hash(&key(3), b"header");
        let ready: Vec<_> = keys.ready().iter().map(|(key, _)| *key).collect();
        assert_eq!(ready, [key(1), key(3)]);
        assert_eq!(keys.pow_hash(&key(1), b"header"), first);
    }
}
