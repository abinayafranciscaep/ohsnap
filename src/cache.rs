//! A hand-written LRU cache, sharded for concurrency.
//!
//! ## Data structure
//! Classic "hash map + doubly linked list", but the list lives in a `Vec`
//! (a slab) and links are indices instead of pointers. That keeps it in safe
//! Rust with no `Rc<RefCell<..>>`, and nodes are reused via a free list.
//!
//! * `get`: hash lookup O(1), unlink + push to front O(1)
//! * `insert`: O(1) plus evictions from the tail until under budget
//!
//! The budget is in *bytes*, not entries, because chunks vary in size.
//!
//! ## Concurrency
//! A single `Mutex<Lru>` would serialise every reader. [`ShardedLru`] keeps
//! 16 independent LRUs and picks one from the key's first byte. Keys are
//! BLAKE3 hashes, so they spread evenly. Hit and miss counters are atomics
//! so reading them never takes a lock.

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::hash::ChunkId;

const NIL: usize = usize::MAX;

struct Node<K, V> {
    key: K,
    val: V,
    size: usize,
    prev: usize,
    next: usize,
}

pub struct Lru<K, V> {
    map: HashMap<K, usize>,
    nodes: Vec<Option<Node<K, V>>>,
    free: Vec<usize>,
    head: usize, // most recently used
    tail: usize, // least recently used
    used: usize,
    capacity: usize,
}

impl<K: Hash + Eq + Clone, V: Clone> Lru<K, V> {
    pub fn new(capacity_bytes: usize) -> Self {
        Self {
            map: HashMap::new(),
            nodes: Vec::new(),
            free: Vec::new(),
            head: NIL,
            tail: NIL,
            used: 0,
            capacity: capacity_bytes,
        }
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
    pub fn used_bytes(&self) -> usize {
        self.used
    }

    fn node(&mut self, i: usize) -> &mut Node<K, V> {
        self.nodes[i].as_mut().expect("live node")
    }

    fn unlink(&mut self, i: usize) {
        let (prev, next) = {
            let n = self.node(i);
            (n.prev, n.next)
        };
        if prev != NIL {
            self.node(prev).next = next;
        } else {
            self.head = next;
        }
        if next != NIL {
            self.node(next).prev = prev;
        } else {
            self.tail = prev;
        }
    }

    fn push_front(&mut self, i: usize) {
        let old = self.head;
        {
            let n = self.node(i);
            n.prev = NIL;
            n.next = old;
        }
        if old != NIL {
            self.node(old).prev = i;
        }
        self.head = i;
        if self.tail == NIL {
            self.tail = i;
        }
    }

    pub fn get(&mut self, key: &K) -> Option<V> {
        let i = *self.map.get(key)?;
        self.unlink(i);
        self.push_front(i);
        Some(self.node(i).val.clone())
    }

    pub fn insert(&mut self, key: K, val: V, size: usize) {
        if size > self.capacity {
            return; // would evict everything and still not fit
        }
        if let Some(&i) = self.map.get(&key) {
            self.used = self.used - self.node(i).size + size;
            {
                let n = self.node(i);
                n.val = val;
                n.size = size;
            }
            self.unlink(i);
            self.push_front(i);
        } else {
            let node = Node {
                key: key.clone(),
                val,
                size,
                prev: NIL,
                next: NIL,
            };
            let i = match self.free.pop() {
                Some(i) => {
                    self.nodes[i] = Some(node);
                    i
                }
                None => {
                    self.nodes.push(Some(node));
                    self.nodes.len() - 1
                }
            };
            self.map.insert(key, i);
            self.push_front(i);
            self.used += size;
        }
        while self.used > self.capacity && self.tail != NIL {
            self.evict_tail();
        }
    }

    fn evict_tail(&mut self) {
        let i = self.tail;
        self.unlink(i);
        let n = self.nodes[i].take().expect("live node");
        self.map.remove(&n.key);
        self.used -= n.size;
        self.free.push(i);
    }

    pub fn remove(&mut self, key: &K) {
        if let Some(i) = self.map.remove(key) {
            self.unlink(i);
            let n = self.nodes[i].take().expect("live node");
            self.used -= n.size;
            self.free.push(i);
        }
    }

    /// Keys from most- to least-recently used (for tests).
    pub fn keys_mru(&self) -> Vec<K> {
        let mut out = Vec::new();
        let mut i = self.head;
        while i != NIL {
            let n = self.nodes[i].as_ref().unwrap();
            out.push(n.key.clone());
            i = n.next;
        }
        out
    }
}

pub const SHARDS: usize = 16;

/// The chunk cache used by the store.
pub struct ShardedLru {
    shards: Vec<Mutex<Lru<ChunkId, Arc<Vec<u8>>>>>,
    hits: AtomicU64,
    misses: AtomicU64,
}

impl ShardedLru {
    pub fn new(capacity_bytes: usize) -> Self {
        let per = (capacity_bytes / SHARDS).max(1);
        Self {
            shards: (0..SHARDS).map(|_| Mutex::new(Lru::new(per))).collect(),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
        }
    }

    fn shard(&self, id: &ChunkId) -> &Mutex<Lru<ChunkId, Arc<Vec<u8>>>> {
        &self.shards[id.0[0] as usize % SHARDS]
    }

    pub fn get(&self, id: &ChunkId) -> Option<Arc<Vec<u8>>> {
        let r = self.shard(id).lock().unwrap().get(id);
        if r.is_some() {
            self.hits.fetch_add(1, Ordering::Relaxed);
        } else {
            self.misses.fetch_add(1, Ordering::Relaxed);
        }
        r
    }

    pub fn insert(&self, id: ChunkId, data: Arc<Vec<u8>>) {
        let size = data.len();
        self.shard(&id).lock().unwrap().insert(id, data, size);
    }

    pub fn remove(&self, id: &ChunkId) {
        self.shard(id).lock().unwrap().remove(id);
    }

    pub fn hits(&self) -> u64 {
        self.hits.load(Ordering::Relaxed)
    }
    pub fn misses(&self) -> u64 {
        self.misses.load(Ordering::Relaxed)
    }
    pub fn hit_rate(&self) -> f64 {
        let (h, m) = (self.hits() as f64, self.misses() as f64);
        if h + m == 0.0 {
            0.0
        } else {
            h / (h + m)
        }
    }
    pub fn used_bytes(&self) -> usize {
        self.shards
            .iter()
            .map(|s| s.lock().unwrap().used_bytes())
            .sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evicts_least_recently_used() {
        let mut c: Lru<u32, u32> = Lru::new(3);
        c.insert(1, 10, 1);
        c.insert(2, 20, 1);
        c.insert(3, 30, 1);
        assert_eq!(c.get(&1), Some(10)); // 1 is now MRU
        c.insert(4, 40, 1); // evicts 2
        assert_eq!(c.get(&2), None);
        assert_eq!(c.keys_mru(), vec![4, 1, 3]);
    }

    #[test]
    fn byte_budget() {
        let mut c: Lru<u32, ()> = Lru::new(10);
        c.insert(1, (), 6);
        c.insert(2, (), 6); // evicts 1
        assert_eq!(c.len(), 1);
        assert_eq!(c.used_bytes(), 6);
        c.insert(3, (), 11); // too big, ignored
        assert_eq!(c.len(), 1);
    }

    #[test]
    fn update_existing_and_reuse_slots() {
        let mut c: Lru<u32, u32> = Lru::new(100);
        for i in 0..50 {
            c.insert(i % 5, i, 1);
        }
        assert_eq!(c.len(), 5);
        assert_eq!(c.get(&4), Some(49));
        c.remove(&4);
        c.insert(9, 9, 1);
        assert!(c.nodes.len() <= 6);
    }

    #[test]
    fn sharded_counts_hits() {
        let c = ShardedLru::new(1 << 20);
        let id = ChunkId::of(b"x");
        assert!(c.get(&id).is_none());
        c.insert(id, Arc::new(vec![1, 2, 3]));
        assert!(c.get(&id).is_some());
        assert_eq!((c.hits(), c.misses()), (1, 1));
        assert!((c.hit_rate() - 0.5).abs() < 1e-9);
    }
}
