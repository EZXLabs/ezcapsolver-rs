//! The Cloudflare challenge and Turnstile challenge workflows.
//!
//! The workflow submodule drives both flows through the caller's session. The
//! others hold everything that only reads or builds text — addresses, the
//! challenge page and the script literals in it, and the headers of every
//! browser-side request — so each one can be tested without a server.

use std::collections::BTreeMap;

mod address;
mod browser;
mod literal;
mod options;
mod page;
mod versions;
mod workflow;

pub(crate) use versions::CloudflareVersions;

/// How a challenge run ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloudflareOutcome {
    /// The page carries no challenge, so no step ran.
    NotTriggered,
    /// The challenge was cleared.
    Passed(CloudflareClearance),
}

/// What clearing a Cloudflare challenge leaves behind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloudflareClearance {
    /// Cookies the session holds for the page, `cf_clearance` among them; the
    /// session keeps them too. When a name appears more than once, the first
    /// one is kept.
    pub cookies: BTreeMap<String, String>,
    /// Body of the response to the final submission of a challenge page.
    ///
    /// Empty for a JSD challenge, and when that submission answered with a
    /// redirect.
    pub body: String,
    /// The browser the run presented itself as.
    ///
    /// The cookies are tied to it: send these headers, with a matching TLS
    /// fingerprint and from the same IP, on every request that carries them.
    pub browser: CloudflareBrowser,
}

/// A Turnstile token, and the browser it was produced for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloudflareTurnstileToken {
    /// Token to submit with the protected form.
    pub token: String,
    /// The browser the run presented itself as; submit the token with these
    /// headers.
    pub browser: CloudflareBrowser,
}

/// A browser identity the service supports, as step 1 returns it.
///
/// The workflows send these headers on every request through your session,
/// whose TLS fingerprint should be that of the same Chrome version. Send them
/// when you fetch the page too.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloudflareBrowser {
    /// `User-Agent` header.
    pub user_agent: String,
    /// `Sec-CH-UA` header.
    pub sec_ch_ua: String,
    /// `Sec-CH-UA-Full-Version` header.
    pub sec_ch_ua_full_version: String,
    /// `Sec-CH-UA-Full-Version-List` header.
    pub sec_ch_ua_full_version_list: String,
    /// `Accept-Language` header.
    pub accept_language: String,
    /// `Sec-CH-UA-Platform-Version` header.
    pub sec_ch_ua_platform_version: String,
}
