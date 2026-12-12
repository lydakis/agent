//! A checkpoint keeps these entries oldest first. Replaying a start
//! updates the entry in place. Only a new key can evict another.
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::{BTreeMap, HashMap};
use std::hash::Hash;

pub(super) const LIMIT: usize = 4096;

#[derive(Clone)]
pub(super) struct Pending<K, V> {
    entries: HashMap<K, (u64, V)>,
    order: BTreeMap<u64, K>,
    next: u64,
}

impl<K, V> Default for Pending<K, V> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            order: BTreeMap::new(),
            next: 0,
        }
    }
}

impl<K: Eq + Hash + Clone, V> Pending<K, V> {
    pub(super) fn contains_key(&self, key: &K) -> bool {
        self.entries.contains_key(key)
    }

    /// Whether this key is new.
    pub(super) fn insert(&mut self, key: K, value: V) -> bool {
        if let Some((_, old)) = self.entries.get_mut(&key) {
            *old = value;
            return false;
        }
        if self.entries.len() == LIMIT {
            let (_, oldest) = self.order.pop_first().unwrap();
            self.entries.remove(&oldest);
        }
        self.order.insert(self.next, key.clone());
        self.entries.insert(key, (self.next, value));
        self.next += 1;
        true
    }

    pub(super) fn get_or_insert_default(&mut self, key: K) -> &mut V
    where
        V: Default,
    {
        if !self.contains_key(&key) {
            self.insert(key.clone(), V::default());
        }
        &mut self.entries.get_mut(&key).unwrap().1
    }

    pub(super) fn remove(&mut self, key: &K) -> Option<V> {
        let (id, value) = self.entries.remove(key)?;
        self.order.remove(&id);
        Some(value)
    }

    pub(super) fn retain(&mut self, mut keep: impl FnMut(&K) -> bool) {
        self.entries.retain(|key, (id, _)| {
            if keep(key) {
                return true;
            }
            self.order.remove(id);
            false
        });
    }
}

impl<K: Serialize + Eq + Hash, V: Serialize> Serialize for Pending<K, V> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.order.values().map(|key| (key, &self.entries[key].1)))
    }
}

impl<'de, K: Deserialize<'de> + Eq + Hash + Clone, V: Deserialize<'de>> Deserialize<'de>
    for Pending<K, V>
{
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut pending = Self::default();
        for (key, value) in Vec::<(K, V)>::deserialize(deserializer)? {
            pending.insert(key, value);
        }
        Ok(pending)
    }
}

/// Approvals are a list of keys, without values.
pub(super) mod approvals {
    use super::*;

    pub fn serialize<S: Serializer, K: Serialize>(
        pending: &Pending<K, ()>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(pending.order.values())
    }

    pub fn deserialize<'de, D: Deserializer<'de>, K: Deserialize<'de> + Eq + Hash + Clone>(
        deserializer: D,
    ) -> Result<Pending<K, ()>, D::Error> {
        let mut pending = Pending::default();
        for key in Vec::<K>::deserialize(deserializer)? {
            pending.insert(key, ());
        }
        Ok(pending)
    }
}

#[cfg(test)]
impl<K, V> Pending<K, V> {
    pub(super) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[cfg(test)]
impl<K: Eq + Hash, V> std::ops::Index<&K> for Pending<K, V> {
    type Output = V;

    fn index(&self, key: &K) -> &V {
        &self.entries[key].1
    }
}
