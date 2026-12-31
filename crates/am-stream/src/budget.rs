//! Global segment memory cache under one 32 MiB budget shared across all open streams.
//!
//! Follows Tidal 0.3.2's `pcm.rs` policy: the oldest fragment of any stream is evicted
//! first, while the two most recently read streams (playing + preloaded) always protect
//! fragment 0, the fragment currently being read, and the next fragment ahead.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

/// Shared 32 MiB cap across all open streams.
pub const BUDGET: usize = 32 * 1024 * 1024;
/// Number of recent streams whose start, current, and next fragments stay pinned.
const READERS: usize = 2;

struct Entry {
    stream: u64,
    index: usize,
    data: Arc<Vec<u8>>,
}

#[derive(Default)]
struct State {
    next_stream: u64,
    /// Least recently used first.
    entries: VecDeque<Entry>,
    /// Most recent active readers, latest stream last.
    readers: VecDeque<(u64, usize)>,
}

pub struct SegmentBudget {
    budget: usize,
    state: Mutex<State>,
}

impl SegmentBudget {
    pub fn new(budget: usize) -> Arc<Self> {
        Arc::new(Self {
            budget,
            state: Mutex::default(),
        })
    }

    pub fn next_stream_id(&self) -> u64 {
        let mut st = self.state.lock().unwrap();
        st.next_stream += 1;
        st.next_stream
    }

    /// Marks `index` as active for `stream`, protecting segments `0`, `index`, and `index + 1`.
    pub fn reading(&self, stream: u64, index: usize) {
        let mut st = self.state.lock().unwrap();
        st.readers.retain(|(known, _)| *known != stream);
        st.readers.push_back((stream, index));
        if st.readers.len() > READERS {
            st.readers.pop_front();
        }
    }

    pub fn get(&self, stream: u64, index: usize) -> Option<Arc<Vec<u8>>> {
        let mut st = self.state.lock().unwrap();
        let pos = st
            .entries
            .iter()
            .position(|e| (e.stream, e.index) == (stream, index))?;
        let entry = st.entries.remove(pos)?;
        let data = entry.data.clone();
        st.entries.push_back(entry);
        Some(data)
    }

    pub fn contains(&self, stream: u64, index: usize) -> bool {
        self.state
            .lock()
            .unwrap()
            .entries
            .iter()
            .any(|e| (e.stream, e.index) == (stream, index))
    }

    pub fn keep(&self, stream: u64, index: usize, data: Arc<Vec<u8>>) {
        let mut st = self.state.lock().unwrap();
        let State {
            entries, readers, ..
        } = &mut *st;
        entries.retain(|e| (e.stream, e.index) != (stream, index));
        entries.push_back(Entry {
            stream,
            index,
            data,
        });
        let mut held: usize = entries.iter().map(|e| e.data.capacity()).sum();
        entries.retain(|e| {
            let protected = readers.iter().any(|(reader, at)| {
                *reader == e.stream && (e.index == 0 || e.index == *at || e.index == at + 1)
            });
            if held <= self.budget || protected {
                return true;
            }
            held -= e.data.capacity();
            false
        });
    }

    pub fn forget(&self, stream: u64) {
        let mut st = self.state.lock().unwrap();
        st.entries.retain(|e| e.stream != stream);
        st.readers.retain(|(known, _)| *known != stream);
    }

    #[cfg(test)]
    pub fn held(&self) -> usize {
        self.state
            .lock()
            .unwrap()
            .entries
            .iter()
            .map(|e| e.data.capacity())
            .sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(bytes: usize) -> Arc<Vec<u8>> {
        Arc::new(vec![1; bytes])
    }

    fn play(cache: &SegmentBudget, stream: u64, range: std::ops::Range<usize>, bytes: usize) {
        for idx in range {
            cache.reading(stream, idx);
            for wanted in [idx, idx + 1] {
                if cache.get(stream, wanted).is_none() {
                    cache.keep(stream, wanted, chunk(bytes));
                }
            }
        }
    }

    #[test]
    fn long_queue_stays_within_global_budget() {
        let cache = SegmentBudget::new(1000);
        for _ in 0..12 {
            let s = cache.next_stream_id();
            play(&cache, s, 0..40, 100);
            assert!(cache.held() <= 1000);
        }
        assert_eq!(cache.held(), 1000);
    }

    #[test]
    fn preloaded_and_current_keep_their_start_while_third_drops() {
        let cache = SegmentBudget::new(1000);
        let (old, cur, next) = (
            cache.next_stream_id(),
            cache.next_stream_id(),
            cache.next_stream_id(),
        );
        play(&cache, old, 0..40, 100);
        play(&cache, cur, 0..40, 100);
        play(&cache, next, 0..1, 100);
        assert!(cache.contains(cur, 0));
        assert!(cache.contains(next, 0) && cache.contains(next, 1));
        assert!(!cache.contains(old, 0));
        assert_eq!(cache.held(), 1000);
    }

    #[test]
    fn closed_stream_is_evicted_immediately() {
        let cache = SegmentBudget::new(1000);
        let (a, b) = (cache.next_stream_id(), cache.next_stream_id());
        play(&cache, a, 0..2, 100);
        play(&cache, b, 0..1, 100);
        cache.forget(a);
        assert_eq!(cache.held(), 200);
        assert!(cache.contains(b, 0));
    }
}
