use std::collections::HashMap;
use std::sync::Arc;

/// Fixed-size blocks of a remote file kept in memory, least recently used dropped first.
///
/// Not synchronised: the owner (the HTTP source) keeps it under its own lock.
pub struct BlockCache {
    block: usize,
    cap: usize,
    used: usize,
    tick: u64,
    blocks: HashMap<u64, Entry>,
}

struct Entry {
    data: Arc<[u8]>,
    used_at: u64,
}

impl BlockCache {
    /// `block` bytes per block, at most `cap` bytes held.
    pub fn new(block: usize, cap: usize) -> BlockCache {
        BlockCache {
            block,
            cap: cap.max(block * 4),
            used: 0,
            tick: 0,
            blocks: HashMap::new(),
        }
    }

    pub fn block_size(&self) -> usize {
        self.block
    }
    pub fn used(&self) -> usize {
        self.used
    }

    /// Index of the block holding byte `off`.
    pub fn index(&self, off: u64) -> u64 {
        off / self.block as u64
    }

    pub fn has(&self, idx: u64) -> bool {
        self.blocks.contains_key(&idx)
    }

    /// Copies bytes at `off` into `out` from one cached block; returns how many (0 on a miss).
    pub fn read(&mut self, off: u64, out: &mut [u8]) -> usize {
        let idx = self.index(off);
        self.tick += 1;
        let tick = self.tick;
        let Some(e) = self.blocks.get_mut(&idx) else {
            return 0;
        };
        e.used_at = tick;
        let start = (off - idx * self.block as u64) as usize;
        if start >= e.data.len() {
            return 0;
        }
        let n = out.len().min(e.data.len() - start);
        out[..n].copy_from_slice(&e.data[start..start + n]);
        n
    }

    /// Stores a block. A short block is only valid as the file's last one.
    /// `keep` is a block index that must survive eviction (the one being read now).
    pub fn put(&mut self, idx: u64, data: Arc<[u8]>, keep: u64) {
        self.tick += 1;
        if let Some(old) = self.blocks.insert(
            idx,
            Entry {
                data: data.clone(),
                used_at: self.tick,
            },
        ) {
            self.used -= old.data.len();
        }
        self.used += data.len();
        while self.used > self.cap {
            let victim = self
                .blocks
                .iter()
                .filter(|(k, _)| **k != idx && **k != keep)
                .min_by_key(|(_, e)| e.used_at)
                .map(|(k, _)| *k);
            let Some(v) = victim else { break };
            let e = self.blocks.remove(&v).unwrap();
            self.used -= e.data.len();
        }
    }

    pub fn clear(&mut self) {
        self.blocks.clear();
        self.used = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evicts_least_recent_but_keeps_pinned() {
        let mut c = BlockCache::new(4, 16);
        for i in 0..4 {
            c.put(i, Arc::from(vec![i as u8; 4]), 0);
        }
        let mut b = [0u8; 2];
        assert_eq!(c.read(1 * 4 + 2, &mut b), 2);
        c.put(4, Arc::from(vec![4u8; 4]), 0); // over capacity: block 2 is oldest unpinned
        assert!(c.has(0) && c.has(1) && !c.has(2) && c.has(3) && c.has(4));
        assert_eq!(c.used(), 16);
    }
}
