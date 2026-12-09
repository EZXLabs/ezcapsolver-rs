//! The browser of step 1 and the Turnstile version of step 10, asked for once.
//!
//! Every step is billed, and both answers hold until the service retires
//! them, so the client keeps them, shared with its clones, and asks again only
//! when a step reports one retired.

use std::{future::Future, sync::Arc};

use tokio::sync::Mutex;

use super::CloudflareBrowser;
use crate::Result;

/// What steps 1 and 10 named, kept for the life of one client and its clones.
#[derive(Default)]
pub(crate) struct CloudflareVersions {
    /// The browser to present, from step 1.
    pub(super) browser: Cached<CloudflareBrowser>,
    /// The Turnstile version (`now_version`) standalone widgets load, from
    /// step 10.
    pub(super) turnstile_version: Cached<String>,
}

/// One answer of the service, fetched on first use and kept until a step
/// reports it retired.
pub(super) struct Cached<T> {
    /// The answer; empty before the first fetch, after a failed one, and
    /// after a discard.
    slot: Mutex<Option<Arc<T>>>,
}

impl<T> Default for Cached<T> {
    fn default() -> Self {
        Self {
            slot: Mutex::new(None),
        }
    }
}

impl<T> Cached<T> {
    /// The kept answer, or the one `fetch` returns when there is none.
    ///
    /// The lock is held while `fetch` runs, so callers arriving meanwhile wait
    /// for its answer instead of paying for one of their own. A failed fetch
    /// keeps nothing, and the next caller fetches again.
    pub(super) async fn get_or_fetch(
        &self,
        fetch: impl Future<Output = Result<T>>,
    ) -> Result<Arc<T>> {
        let mut slot = self.slot.lock().await;
        if let Some(value) = slot.as_ref() {
            return Ok(Arc::clone(value));
        }
        let value = Arc::new(fetch.await?);
        *slot = Some(Arc::clone(&value));
        Ok(value)
    }

    /// Drops `retired`, which a step reported no longer supported.
    ///
    /// The next [`Self::get_or_fetch`] fetches a replacement. A replacement
    /// another run already fetched is kept, so runs that ran into the same
    /// retired answer together pay for one new one.
    pub(super) async fn discard(&self, retired: &Arc<T>) {
        let mut slot = self.slot.lock().await;
        if slot
            .as_ref()
            .is_some_and(|value| Arc::ptr_eq(value, retired))
        {
            *slot = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::Error;

    /// A fetch that counts its runs and yields once before answering, so a
    /// concurrent caller gets to run while it is pending.
    async fn counted(fetches: &AtomicUsize, answer: &str) -> Result<String> {
        fetches.fetch_add(1, Ordering::SeqCst);
        tokio::task::yield_now().await;
        Ok(answer.to_owned())
    }

    /// A fetch that fails.
    async fn failing() -> Result<String> {
        Err(Error::Cloudflare("the service is down".to_owned()))
    }

    #[tokio::test]
    async fn concurrent_first_callers_share_one_fetch() -> Result<()> {
        let cached = Cached::default();
        let fetches = AtomicUsize::new(0);

        let (first, second) = tokio::join!(
            cached.get_or_fetch(counted(&fetches, "v1")),
            cached.get_or_fetch(counted(&fetches, "v2")),
        );
        let (first, second) = (first?, second?);
        assert_eq!(*first, "v1");
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(fetches.load(Ordering::SeqCst), 1);
        Ok(())
    }

    #[tokio::test]
    async fn a_failed_fetch_keeps_nothing() -> Result<()> {
        let cached = Cached::default();

        assert!(cached.get_or_fetch(failing()).await.is_err());
        assert_eq!(
            *cached.get_or_fetch(async { Ok("v1".to_owned()) }).await?,
            "v1"
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_discarded_answer_is_fetched_again_once() -> Result<()> {
        let cached = Cached::default();
        let fetches = AtomicUsize::new(0);
        let retired = cached.get_or_fetch(counted(&fetches, "v1")).await?;

        cached.discard(&retired).await;
        let replacement = cached.get_or_fetch(counted(&fetches, "v2")).await?;
        // A second run that met the retired answer too keeps the replacement.
        cached.discard(&retired).await;
        let later = cached.get_or_fetch(counted(&fetches, "v3")).await?;
        assert_eq!(*replacement, "v2");
        assert!(Arc::ptr_eq(&replacement, &later));
        assert_eq!(fetches.load(Ordering::SeqCst), 2);
        Ok(())
    }
}
