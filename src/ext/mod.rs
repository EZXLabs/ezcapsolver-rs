//! Extensions built on top of the task types.
//!
//! The clients map one call to one task. An extension runs a whole workflow
//! around one or more task types instead — fetching pages, calling several
//! steps, and submitting the answer — so the caller only supplies the inputs a
//! person would. Workflow methods end in `_workflow` and are added to the
//! clients; their inputs and results live here.
//!
//! Each extension sits behind a feature of its own, since a workflow usually
//! needs dependencies the task API does not:
//!
//! | Feature | Workflow |
//! | --- | --- |
//! | `dd` | [`AsyncEzCapSolverClient::solve_data_dome_workflow`] |
//! | `cf` | [`AsyncEzCapSolverClient::solve_cloudflare_challenge_workflow`], [`AsyncEzCapSolverClient::solve_cloudflare_turnstile_workflow`] |
//!
//! The Cloudflare workflows send through an lkrequest session you build.
//! [`lkrequest`] is re-exported here, so the session comes from the same
//! version the workflows take.
//!
//! Extensions are new, and their API may still change.
//!
//! [`AsyncEzCapSolverClient::solve_data_dome_workflow`]: crate::AsyncEzCapSolverClient::solve_data_dome_workflow
//! [`AsyncEzCapSolverClient::solve_cloudflare_challenge_workflow`]: crate::AsyncEzCapSolverClient::solve_cloudflare_challenge_workflow
//! [`AsyncEzCapSolverClient::solve_cloudflare_turnstile_workflow`]: crate::AsyncEzCapSolverClient::solve_cloudflare_turnstile_workflow

#[cfg(feature = "cf")]
mod cloudflare;
#[cfg(feature = "dd")]
mod datadome;

#[cfg(feature = "cf")]
pub(crate) use cloudflare::CloudflareVersions;
#[cfg(feature = "cf")]
#[cfg_attr(docsrs, doc(cfg(feature = "cf")))]
pub use cloudflare::{
    CloudflareBrowser, CloudflareClearance, CloudflareOutcome, CloudflareTurnstileToken,
};
#[cfg(feature = "dd")]
#[cfg_attr(docsrs, doc(cfg(feature = "dd")))]
pub use datadome::{DataDomeChallenge, DataDomeChallengeBuilder, DataDomeCookie, DataDomeOutcome};
#[cfg(feature = "cf")]
#[cfg_attr(docsrs, doc(cfg(feature = "cf")))]
pub use lkrequest;
