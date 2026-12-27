//! Wall time of actual jobs, including overlapping work. These counters
//! deliberately do not attribute shared allocators to individual models.
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Instant;
#[derive(Default)]
pub struct Activity {
    pub recognition: Counter,
    pub indexing: Counter,
    pub thumbs: Counter,
    pub text: Counter,
    pub search: Counter,
}
#[derive(Default)]
pub struct Counter {
    active: AtomicU64,
    completed: AtomicU64,
    last_ms: AtomicU64,
    total_ms: AtomicU64,
}
pub struct Span<'a>(&'a Counter, Instant);
impl Counter {
    pub fn start(&self) -> Span<'_> {
        self.active.fetch_add(1, Relaxed);
        Span(self, Instant::now())
    }
    fn snapshot(&self) -> serde_json::Value {
        serde_json::json!({"active":self.active.load(Relaxed),"completed":self.completed.load(Relaxed),
            "last_ms":self.last_ms.load(Relaxed),"total_ms":self.total_ms.load(Relaxed)})
    }
}
impl Drop for Span<'_> {
    fn drop(&mut self) {
        let ms = self.1.elapsed().as_millis() as u64;
        self.0.completed.fetch_add(1, Relaxed);
        self.0.last_ms.store(ms, Relaxed);
        self.0.total_ms.fetch_add(ms, Relaxed);
        self.0.active.fetch_sub(1, Relaxed);
    }
}
impl Activity {
    pub fn snapshot(&self) -> serde_json::Value {
        serde_json::json!({"recognition":self.recognition.snapshot(),"indexing":self.indexing.snapshot(),
            "thumbs":self.thumbs.snapshot(),"text":self.text.snapshot(),"search":self.search.snapshot()})
    }
}
