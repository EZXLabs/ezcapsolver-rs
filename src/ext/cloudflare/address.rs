//! Addresses a Cloudflare run requests or reports.
//!
//! Parsing goes through the WHATWG URL rules browsers use, so the page address
//! and its origin read exactly as Cloudflare's own script sees them. For an
//! ordinary http(s) address this matches the reference flow's hand-written
//! rules; the one visible difference is that a host is lowercased.

use std::{
    collections::hash_map::RandomState,
    hash::{BuildHasher, Hasher},
};

use url::Url;

use crate::{Error, Result};

/// Origin standalone Turnstile pages are served from.
pub(super) const CHALLENGES_ORIGIN: &str = "https://challenges.cloudflare.com";

/// Characters the random segment of a Turnstile page address is drawn from.
const SEGMENT_ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";

/// Length of the random segment of a Turnstile page address.
const SEGMENT_LENGTH: usize = 5;

/// A page address on the protected site, normalized the way a browser would.
#[derive(Debug, Clone)]
pub(super) struct SiteAddress {
    url: Url,
}

impl SiteAddress {
    /// Parses an http or https address, naming `field` in the error.
    pub(super) fn parse(raw: &str, field: &str) -> Result<Self> {
        let invalid = |reason: String| {
            Error::Cloudflare(format!(
                "{field} `{raw}` is not a valid http(s) URL: {reason}"
            ))
        };
        let url = Url::parse(raw).map_err(|error| invalid(error.to_string()))?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(invalid(format!("unsupported scheme `{}`", url.scheme())));
        }
        Ok(Self { url })
    }

    /// The address as sent in `websiteURL`, with `/` as its path when it had
    /// none.
    pub(super) fn website_url(&self) -> &str {
        self.url.as_str()
    }

    /// `scheme://host[:port]`, with the host in ASCII and a default port left
    /// out.
    pub(super) fn origin(&self) -> String {
        self.url.origin().ascii_serialization()
    }

    /// The referer of the final challenge submission: the page address without
    /// its fragment, with the challenge token appended as a query parameter.
    ///
    /// Like the reference flow, it joins with `&` whenever the address already
    /// holds a `=`, and with `?` otherwise.
    pub(super) fn submit_referer(&self, challenge_token: &str) -> String {
        let mut page = self.url.clone();
        page.set_fragment(None);
        let mut referer = String::from(page);
        referer.push(if referer.contains('=') { '&' } else { '?' });
        referer.push_str(challenge_token);
        referer
    }
}

/// The address of a standalone Turnstile page for one widget.
pub(super) fn turnstile_page_url(
    base: &str,
    now_version: &str,
    random: &str,
    site_key: &str,
) -> String {
    format!(
        "{base}/cdn-cgi/challenge-platform/h/{now_version}/turnstile/f/av0/rch/{random}/{site_key}/light/fbE/new/normal?lang=auto"
    )
}

/// Five random characters from `[a-z0-9]`, the per-load segment of a
/// Turnstile page address.
///
/// The bits come from a freshly keyed SipHash, which the standard library
/// seeds randomly, so no random-number crate is needed for five characters.
pub(super) fn random_segment() -> String {
    let mut bits = RandomState::new().build_hasher().finish();
    (0..SEGMENT_LENGTH)
        .map(|_| {
            let index = (bits % SEGMENT_ALPHABET.len() as u64) as usize;
            bits /= SEGMENT_ALPHABET.len() as u64;
            char::from(SEGMENT_ALPHABET[index])
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Error;

    #[test]
    fn a_url_without_a_path_gets_a_slash() -> Result<()> {
        for (raw, want) in [
            ("https://example.com", "https://example.com/"),
            ("https://example.com?x=1", "https://example.com/?x=1"),
            ("https://example.com/a?b=1#f", "https://example.com/a?b=1#f"),
        ] {
            assert_eq!(
                SiteAddress::parse(raw, "target_url")?.website_url(),
                want,
                "{raw}"
            );
        }
        Ok(())
    }

    #[test]
    fn the_origin_follows_the_browser_rules() -> Result<()> {
        for (raw, want) in [
            ("https://example.com:443/x", "https://example.com"),
            ("http://example.com:8080/", "http://example.com:8080"),
            ("https://bücher.example/", "https://xn--bcher-kva.example"),
            ("http://[::1]:8080/", "http://[::1]:8080"),
        ] {
            assert_eq!(
                SiteAddress::parse(raw, "target_url")?.origin(),
                want,
                "{raw}"
            );
        }
        Ok(())
    }

    #[test]
    fn only_http_urls_are_accepted() {
        for raw in ["ftp://example.com/", "not a url"] {
            let result = SiteAddress::parse(raw, "target_url");
            assert!(
                matches!(&result, Err(Error::Cloudflare(message)) if message.contains("target_url")),
                "{raw}: {result:?}"
            );
        }
    }

    #[test]
    fn the_submit_referer_carries_the_challenge_token() -> Result<()> {
        let token = "__cf_chl_tk=tk";
        assert_eq!(
            SiteAddress::parse("https://example.com/login#top", "target_url")?
                .submit_referer(token),
            "https://example.com/login?__cf_chl_tk=tk"
        );
        assert_eq!(
            SiteAddress::parse("https://example.com/?a=1", "target_url")?.submit_referer(token),
            "https://example.com/?a=1&__cf_chl_tk=tk"
        );
        Ok(())
    }

    #[test]
    fn the_turnstile_page_url_matches_the_template() {
        assert_eq!(
            turnstile_page_url(CHALLENGES_ORIGIN, "b", "ab12z", "0x4AAA"),
            "https://challenges.cloudflare.com/cdn-cgi/challenge-platform/h/b/turnstile/f/av0/rch/ab12z/0x4AAA/light/fbE/new/normal?lang=auto"
        );
    }

    #[test]
    fn random_segments_are_five_lowercase_alphanumerics() {
        let segments: Vec<String> = (0..8).map(|_| random_segment()).collect();
        for segment in &segments {
            assert_eq!(segment.len(), 5, "{segment}");
            assert!(
                segment
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit()),
                "{segment}"
            );
        }
        assert!(
            segments.iter().any(|segment| segment != &segments[0]),
            "{segments:?}"
        );
    }
}
