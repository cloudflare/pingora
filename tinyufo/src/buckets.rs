// Copyright 2026 Cloudflare, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Concurrent storage backend

use super::{Bucket, Key};
use ahash::RandomState;
use crossbeam_skiplist::{map::Entry, SkipMap};
use flurry::HashMap;

/// N-shard skip list. Memory efficient, constant time lookup on average, but a bit slower
/// than hash map
pub struct Compact<T>(Box<[SkipMap<Key, Bucket<T>>]>);

impl<T: Send + 'static> Compact<T> {
    /// Create a new [Compact]
    pub fn new(total_items: usize, items_per_shard: usize) -> Self {
        assert!(items_per_shard > 0);

        let shards = std::cmp::max(total_items / items_per_shard, 1);
        let mut shard_array = vec![];
        for _ in 0..shards {
            shard_array.push(SkipMap::new());
        }
        Self(shard_array.into_boxed_slice())
    }

    pub fn get(&self, key: &Key) -> Option<Entry<'_, Key, Bucket<T>>> {
        let shard = *key as usize % self.0.len();
        self.0[shard].get(key)
    }

    pub fn get_map<V, F: FnOnce(Entry<Key, Bucket<T>>) -> V>(&self, key: &Key, f: F) -> Option<V> {
        let v = self.get(key);
        v.map(f)
    }

    fn insert(&self, key: Key, value: Bucket<T>) -> Option<()> {
        let shard = key as usize % self.0.len();
        let removed = self.0[shard].remove(&key);
        self.0[shard].insert(key, value);
        removed.map(|_| ())
    }

    fn try_insert(&self, key: Key, value: Bucket<T>) -> Result<(), Bucket<T>>
    where
        T: Clone,
    {
        let shard = key as usize % self.0.len();
        let expected_id = value.id;
        let mut pending = Some(value);
        let mut fallback = None;
        let entry = self.0[shard].get_or_insert_with(key, || {
            let bucket = pending.take().expect("value only moved once");
            fallback = Some(Bucket {
                id: bucket.id,
                uses: crate::Uses(bucket.uses.uses().into()),
                queue: crate::Location(bucket.queue.is_main().into()),
                weight: bucket.weight,
                data: bucket.data.clone(),
            });
            bucket
        });
        if entry.value().id == expected_id {
            Ok(())
        } else {
            Err(pending
                .or(fallback)
                .expect("bucket available on insert conflict"))
        }
    }

    fn remove(&self, key: &Key) {
        let shard = *key as usize % self.0.len();
        (&self.0)[shard].remove(key);
    }
}

// Concurrent hash map, fast but use more memory
pub struct Fast<T>(HashMap<Key, Bucket<T>, RandomState>);

impl<T: Send + Sync> Fast<T> {
    pub fn new(total_items: usize) -> Self {
        Self(HashMap::with_capacity_and_hasher(
            total_items,
            RandomState::new(),
        ))
    }

    pub fn get_map<V, F: FnOnce(&Bucket<T>) -> V>(&self, key: &Key, f: F) -> Option<V> {
        let pinned = self.0.pin();
        let v = pinned.get(key);
        v.map(f)
    }

    fn insert(&self, key: Key, value: Bucket<T>) -> Option<()> {
        let pinned = self.0.pin();
        pinned.insert(key, value).map(|_| ())
    }

    fn try_insert(&self, key: Key, value: Bucket<T>) -> Result<(), Bucket<T>> {
        let pinned = self.0.pin();
        match pinned.try_insert(key, value) {
            Ok(_) => Ok(()),
            Err(err) => Err(err.not_inserted),
        }
    }

    fn remove(&self, key: &Key) {
        let pinned = self.0.pin();
        pinned.remove(key);
    }
}

pub enum Buckets<T> {
    Fast(Box<Fast<T>>),
    Compact(Compact<T>),
}

impl<T: Send + Sync + 'static> Buckets<T> {
    pub fn new_fast(items: usize) -> Self {
        Self::Fast(Box::new(Fast::new(items)))
    }

    pub fn new_compact(items: usize, items_per_shard: usize) -> Self {
        Self::Compact(Compact::new(items, items_per_shard))
    }

    pub fn insert(&self, key: Key, value: Bucket<T>) -> Option<()> {
        match self {
            Self::Compact(c) => c.insert(key, value),
            Self::Fast(f) => f.insert(key, value),
        }
    }

    pub fn try_insert(&self, key: Key, value: Bucket<T>) -> Result<(), Bucket<T>>
    where
        T: Clone,
    {
        match self {
            Self::Compact(c) => c.try_insert(key, value),
            Self::Fast(f) => f.try_insert(key, value),
        }
    }

    pub fn remove(&self, key: &Key) {
        match self {
            Self::Compact(c) => c.remove(key),
            Self::Fast(f) => f.remove(key),
        }
    }

    pub fn get_map<V, F: FnOnce(&Bucket<T>) -> V>(&self, key: &Key, f: F) -> Option<V> {
        match self {
            Self::Compact(c) => c.get_map(key, |v| f(v.value())),
            Self::Fast(c) => c.get_map(key, f),
        }
    }

    #[cfg(test)]
    pub fn get_queue(&self, key: &Key) -> Option<bool> {
        self.get_map(key, |v| v.queue.is_main())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_fast() {
        let fast = Buckets::new_fast(10);

        assert!(fast.get_map(&1, |_| ()).is_none());

        let bucket = Bucket {
            id: 0,
            queue: crate::Location::new_small(),
            weight: 1,
            uses: Default::default(),
            data: 1,
        };
        fast.insert(1, bucket);

        assert_eq!(fast.get_map(&1, |v| v.data), Some(1));

        let dup = Bucket {
            id: 1,
            queue: crate::Location::new_small(),
            weight: 1,
            uses: Default::default(),
            data: 2,
        };
        let rejected = fast.try_insert(1, dup).expect_err("existing key must fail");
        assert_eq!(rejected.data, 2);
        assert_eq!(fast.get_map(&1, |v| (v.id, v.data)), Some((0, 1)));

        fast.remove(&1);
        assert!(fast.get_map(&1, |_| ()).is_none());
        assert!(fast.try_insert(1, rejected).is_ok());
        assert_eq!(fast.get_map(&1, |v| (v.id, v.data)), Some((1, 2)));
        fast.remove(&1);
        assert!(fast.get_map(&1, |_| ()).is_none());
    }

    #[test]
    fn test_compact() {
        let compact = Buckets::new_compact(10, 2);

        assert!(compact.get_map(&1, |_| ()).is_none());

        let bucket = Bucket {
            id: 0,
            queue: crate::Location::new_small(),
            weight: 1,
            uses: Default::default(),
            data: 1,
        };
        compact.insert(1, bucket);

        assert_eq!(compact.get_map(&1, |v| v.data), Some(1));

        let dup = Bucket {
            id: 1,
            queue: crate::Location::new_small(),
            weight: 1,
            uses: Default::default(),
            data: 2,
        };
        let rejected = compact
            .try_insert(1, dup)
            .expect_err("existing key must fail");
        assert_eq!(rejected.data, 2);
        assert_eq!(compact.get_map(&1, |v| (v.id, v.data)), Some((0, 1)));

        compact.remove(&1);
        assert!(compact.get_map(&1, |_| ()).is_none());
        assert!(compact.try_insert(1, rejected).is_ok());
        assert_eq!(compact.get_map(&1, |v| (v.id, v.data)), Some((1, 2)));
        compact.remove(&1);
        assert!(compact.get_map(&1, |_| ()).is_none());
    }
}
