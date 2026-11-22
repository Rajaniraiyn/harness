//! A map on two parallel `Vec`s, for the Winsock stack's small tables
//! (QUIC streams, HTTP/3 requests, origins). A lookup scans the keys, which
//! sit apart from the values (a `u64` key: 8 bytes per entry scanned), so no
//! hashing, no `RandomState` seed, and one small generic in place of
//! hashbrown's per-type tables: 16 KB less code in the Winsock build.

use std::mem;

/// Unique keys; removal swaps the last entry in, so order is not kept.
#[derive(Debug)]
pub(crate) struct VecMap<K, V> {
    keys: Vec<K>,
    vals: Vec<V>,
}

impl<K, V> Default for VecMap<K, V> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K, V> VecMap<K, V> {
    pub(crate) const fn new() -> Self {
        Self {
            keys: Vec::new(),
            vals: Vec::new(),
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.keys.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    pub(crate) fn keys(&self) -> impl Iterator<Item = &K> {
        self.keys.iter()
    }

    #[cfg(test)]
    pub(crate) fn values(&self) -> impl Iterator<Item = &V> {
        self.vals.iter()
    }

    #[cfg(test)]
    pub(crate) fn values_mut(&mut self) -> impl Iterator<Item = &mut V> {
        self.vals.iter_mut()
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        self.keys.iter().zip(&self.vals)
    }

    pub(crate) fn iter_mut(&mut self) -> impl Iterator<Item = (&K, &mut V)> {
        self.keys.iter().zip(&mut self.vals)
    }

    pub(crate) fn retain(&mut self, mut keep: impl FnMut(&K, &mut V) -> bool) {
        let mut i = 0;
        while i < self.keys.len() {
            if keep(&self.keys[i], &mut self.vals[i]) {
                i += 1;
            } else {
                self.keys.swap_remove(i);
                self.vals.swap_remove(i);
            }
        }
    }
}

impl<K: PartialEq, V> VecMap<K, V> {
    fn find(&self, k: &K) -> Option<usize> {
        self.keys.iter().position(|key| key == k)
    }

    pub(crate) fn get(&self, k: &K) -> Option<&V> {
        self.find(k).map(|i| &self.vals[i])
    }

    pub(crate) fn get_mut(&mut self, k: &K) -> Option<&mut V> {
        self.find(k).map(|i| &mut self.vals[i])
    }

    pub(crate) fn contains_key(&self, k: &K) -> bool {
        self.find(k).is_some()
    }

    /// Insert or replace; the replaced value is returned.
    pub(crate) fn insert(&mut self, k: K, v: V) -> Option<V> {
        if let Some(i) = self.find(&k) {
            return Some(mem::replace(&mut self.vals[i], v));
        }
        self.keys.push(k);
        self.vals.push(v);
        None
    }

    /// Insert a key known to be absent (a fresh id): no scan.
    pub(crate) fn insert_new(&mut self, k: K, v: V) {
        debug_assert!(!self.contains_key(&k), "insert_new on a present key");
        self.keys.push(k);
        self.vals.push(v);
    }

    pub(crate) fn remove(&mut self, k: &K) -> Option<V> {
        let i = self.find(k)?;
        self.keys.swap_remove(i);
        Some(self.vals.swap_remove(i))
    }
}

impl<'a, K, V> IntoIterator for &'a VecMap<K, V> {
    type Item = (&'a K, &'a V);
    type IntoIter = std::iter::Zip<std::slice::Iter<'a, K>, std::slice::Iter<'a, V>>;

    fn into_iter(self) -> Self::IntoIter {
        self.keys.iter().zip(&self.vals)
    }
}

#[cfg(test)]
mod tests {
    use super::VecMap;

    #[test]
    fn insert_get_remove_retain() {
        let mut m = VecMap::new();
        assert_eq!(m.insert(4u64, "a"), None);
        assert_eq!(m.insert(8, "b"), None);
        assert_eq!(m.insert(4, "c"), Some("a"), "replaced");
        assert_eq!((m.len(), m.get(&4), m.get(&8)), (2, Some(&"c"), Some(&"b")));
        assert_eq!(m.remove(&4), Some("c"));
        assert_eq!(m.remove(&4), None);
        assert!(m.contains_key(&8) && !m.contains_key(&4));
        m.insert(12, "d");
        m.retain(|&k, _| k != 8);
        assert_eq!(m.iter().collect::<Vec<_>>(), [(&12, &"d")]);
        assert!(!m.is_empty());
    }
}
