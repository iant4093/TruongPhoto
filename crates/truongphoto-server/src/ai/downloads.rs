//! A model owns its partial files and progress record until its task exits.
//! Signalling cancellation alone does not make those files safe to reuse.
use parking_lot::Mutex;
use std::{collections::HashMap, sync::Arc};
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
struct Transfer {
    cancel: CancellationToken,
    finished: CancellationToken,
}

#[derive(Default)]
pub(crate) struct Downloads(Mutex<HashMap<&'static str, Transfer>>);

pub(crate) struct DownloadLease {
    downloads: Arc<Downloads>,
    id: &'static str,
}

impl Drop for DownloadLease {
    fn drop(&mut self) {
        let transfer = self.downloads.0.lock().remove(self.id);
        if let Some(transfer) = transfer {
            transfer.finished.cancel();
        }
    }
}

impl Downloads {
    pub(crate) fn register(
        self: &Arc<Self>,
        id: &'static str,
        cancel: CancellationToken,
    ) -> Option<DownloadLease> {
        let mut active = self.0.lock();
        if active.contains_key(id) {
            return None;
        }
        active.insert(
            id,
            Transfer {
                cancel,
                finished: CancellationToken::new(),
            },
        );
        Some(DownloadLease {
            downloads: self.clone(),
            id,
        })
    }

    pub(crate) fn in_progress(&self) -> bool {
        !self.0.lock().is_empty()
    }

    pub(crate) fn contains(&self, id: &str) -> bool {
        self.0.lock().contains_key(id)
    }

    pub(crate) async fn cancel_and_wait(&self, id: &str) -> bool {
        let transfer = self.0.lock().get(id).cloned();
        let Some(transfer) = transfer else {
            return false;
        };
        transfer.cancel.cancel();
        transfer.finished.cancelled().await;
        true
    }

    pub(crate) fn shutdown(&self) {
        for transfer in self.0.lock().values() {
            transfer.cancel.cancel();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancellation_keeps_the_slot_until_the_writer_finishes() {
        let active = Arc::new(Downloads::default());
        let token = CancellationToken::new();
        let writer = active.register("first", token.clone()).unwrap();
        let other = active.register("second", CancellationToken::new()).unwrap();
        let stopping = active.clone();
        let waiting = tokio::spawn(async move { stopping.cancel_and_wait("first").await });
        token.cancelled().await;
        assert!(!waiting.is_finished());
        assert!(active.in_progress());
        assert!(active.register("first", CancellationToken::new()).is_none());
        drop(writer);
        assert!(waiting.await.unwrap());
        assert!(!active.contains("first"));
        let retry = active.register("first", CancellationToken::new()).unwrap();
        drop(other);
        assert!(!active.cancel_and_wait("second").await);
        assert!(active.contains("first"));
        drop(retry);
        assert!(!active.in_progress());
    }

    #[tokio::test]
    async fn abandoning_a_transfer_still_releases_the_slot() {
        let active = Arc::new(Downloads::default());
        let lease = active.register("model", CancellationToken::new()).unwrap();
        let task = tokio::spawn(async move {
            let _writer = lease;
            std::future::pending::<()>().await;
        });
        task.abort();
        let _ = task.await;
        assert!(!active.contains("model"));
    }
}
