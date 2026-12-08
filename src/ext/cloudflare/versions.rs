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
    /// The answer; empty before the first fetch and after a failed one.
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
        fill(&mut slot, fetch).await
    }

    /// An answer to use instead of `retired`, which a step reported no longer
    /// supported.
    ///
    /// `fetch` runs only while `retired` is still the kept answer: callers that
    /// ran into it together pay for one replacement, and those after the first
    /// get the replacement it fetched.
    pub(super) async fn replace(
        &self,
        retired: &Arc<T>,
        fetch: impl Future<Output = Result<T>>,
    ) -> Result<Arc<T>> {
        let mut slot = self.slot.lock().await;
        if let Some(value) = slot.as_ref()
            && !Arc::ptr_eq(value, retired)
        {
            return Ok(Arc::clone(value));
        }
        // Dropped first, so a failed fetch leaves the next caller to fetch
        // again instead of reusing what the service retired.
        *slot = None;
        fill(&mut slot, fetch).await
    }
}

/// Runs `fetch` and keeps what it returns in `slot`.
async fn fill<T>(
    slot: &mut Option<Arc<T>>,
    fetch: impl Future<Output = Result<T>>,
) -> Result<Arc<T>> {
    let value = Arc::new(fetch.await?);
    *slot = Some(Arc::clone(&value));
    Ok(value)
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
    async fn a_retired_answer_is_replaced_once() -> Result<()> {
        let cached = Cached::default();
        let fetches = AtomicUsize::new(0);
        let retired = cached.get_or_fetch(counted(&fetches, "v1")).await?;

        let first = cached.replace(&retired, counted(&fetches, "v2")).await?;
        // A second run that met the retired answer too gets the replacement.
        let second = cached.replace(&retired, counted(&fetches, "v3")).await?;
        let later = cached.get_or_fetch(counted(&fetches, "v4")).await?;
        assert_eq!(*first, "v2");
        assert!(Arc::ptr_eq(&first, &second));
        assert!(Arc::ptr_eq(&first, &later));
        assert_eq!(fetches.load(Ordering::SeqCst), 2);
        Ok(())
    }

    #[tokio::test]
    async fn a_failed_replacement_keeps_nothing() -> Result<()> {
        let cached = Cached::default();
        let retired = cached.get_or_fetch(async { Ok("v1".to_owned()) }).await?;

        assert!(cached.replace(&retired, failing()).await.is_err());
        assert_eq!(
            *cached.get_or_fetch(async { Ok("v2".to_owned()) }).await?,
            "v2"
        );
        Ok(())
    }
}
