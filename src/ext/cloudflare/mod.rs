//! The Cloudflare challenge and Turnstile workflows.
//!
//! The workflow submodule drives both flows through the network. The others
//! hold everything that only reads or builds text — addresses, the challenge
//! page and the script literals in it, and the headers of every browser-side
//! request — so each one can be tested without a server.

use std::{collections::BTreeMap, fmt};

mod address;
mod browser;
mod literal;
mod page;
mod versions;
mod workflow;

pub(crate) use versions::CloudflareVersions;

/// A page that may sit behind a Cloudflare challenge, and how to reach it.
///
/// The browser identity is not chosen here: the client asks the service which
/// User-Agent and Client Hints it supports, presents that browser on every
/// run, and hands it back in [`CloudflareClearance::browser`].
#[derive(Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct CloudflareChallenge {
    /// Page on the protected site.
    ///
    /// It is fetched first, and the flow only continues when it carries a
    /// 5-second or JSD challenge.
    pub target_url: String,
    /// Proxy for every browser-side request, such as `http://user:pass@host:port`.
    ///
    /// Unset means a direct connection. Calls to the EzCaptchaSolver API do not
    /// use it; they follow [`ClientConfig::proxy`](crate::ClientConfig::proxy).
    pub proxy: Option<String>,
}

/// A standalone Turnstile widget to get a token for.
///
/// Like [`CloudflareChallenge`], the browser identity comes from the service
/// and is handed back in [`CloudflareTurnstileToken::browser`].
#[derive(Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct CloudflareTurnstile {
    /// Page the widget sits on.
    pub website_url: String,
    /// The widget's site key, its `data-sitekey`.
    pub website_key: String,
    /// The widget's `action`; an empty string when it sets none.
    #[builder(default)]
    pub action: String,
    /// The widget's `cdata`; an empty string when it sets none.
    #[builder(default)]
    pub cdata: String,
    /// Proxy for every browser-side request, such as `http://user:pass@host:port`.
    ///
    /// Unset means a direct connection. Calls to the EzCaptchaSolver API do not
    /// use it; they follow [`ClientConfig::proxy`](crate::ClientConfig::proxy).
    pub proxy: Option<String>,
}

/// How a challenge run ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloudflareOutcome {
    /// The page came back without a 5-second or JSD challenge, so nothing was
    /// solved.
    NotTriggered,
    /// The challenge was cleared.
    Passed(CloudflareClearance),
}

/// What clearing a Cloudflare challenge leaves behind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloudflareClearance {
    /// Cookies the browser holds for the target page, `cf_clearance` among
    /// them. When a name appears more than once, the first one is kept.
    pub cookies: BTreeMap<String, String>,
    /// Body of the response to the final submission of a 5-second challenge.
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

/// What `Debug` shows in place of a proxy: whether one is set, never the
/// credentials its URL carries.
fn redacted(proxy: Option<&String>) -> Option<&'static str> {
    proxy.map(|_| "[REDACTED]")
}

/// Keeps proxy credentials out of logs, the way `ClientConfig` does.
impl fmt::Debug for CloudflareChallenge {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Destructured so a new field cannot be added without deciding how it
        // is printed.
        let Self { target_url, proxy } = self;
        formatter
            .debug_struct("CloudflareChallenge")
            .field("target_url", target_url)
            .field("proxy", &redacted(proxy.as_ref()))
            .finish()
    }
}

/// Keeps proxy credentials out of logs, the way `ClientConfig` does.
impl fmt::Debug for CloudflareTurnstile {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            website_url,
            website_key,
            action,
            cdata,
            proxy,
        } = self;
        formatter
            .debug_struct("CloudflareTurnstile")
            .field("website_url", website_url)
            .field("website_key", website_key)
            .field("action", action)
            .field("cdata", cdata)
            .field("proxy", &redacted(proxy.as_ref()))
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROXY: &str = "http://user:secret@proxy.example.com:8080";

    #[test]
    fn the_turnstile_builder_fills_empty_action_and_cdata() {
        let turnstile = CloudflareTurnstile::builder()
            .website_url("https://example.com/login")
            .website_key("0x4AAA")
            .build();
        assert_eq!(turnstile.action, "");
        assert_eq!(turnstile.cdata, "");
        assert_eq!(turnstile.proxy, None);
    }

    #[test]
    fn debug_output_redacts_the_proxy() {
        let challenge = CloudflareChallenge::builder()
            .target_url("https://example.com")
            .proxy(PROXY)
            .build();
        let turnstile = CloudflareTurnstile::builder()
            .website_url("https://example.com/login")
            .website_key("0x4AAA")
            .proxy(PROXY)
            .build();
        let rendered = [
            format!("{challenge:?}"),
            format!("{challenge:#?}"),
            format!("{turnstile:?}"),
            format!("{turnstile:#?}"),
        ];
        for text in rendered {
            assert!(
                !text.contains("secret") && !text.contains("proxy.example.com"),
                "the proxy leaked: {text}"
            );
            assert!(text.contains("[REDACTED]"), "want a redacted proxy: {text}");
        }
    }
}
