//! The browser side of a Cloudflare run: one cookie-keeping session with a
//! Chrome TLS fingerprint, and the headers each kind of request carries.
//!
//! Cloudflare compares what each request claims against how it is sent, so
//! every header set here is the reference flow's dict for that request, in its
//! order, and the TLS fingerprint follows the Chrome version step 1 names.

use std::{collections::BTreeMap, error::Error as StdError, fmt, time::Duration};

use lkrequest::{ClientPreset, RedirectPolicy, Response, Session, preset, session::RequestBuilder};
use url::Url;

use super::{CloudflareBrowser, address::CHALLENGES_ORIGIN};
use crate::{Error, Result};

/// Time limit of each browser-side request.
const BROWSER_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Where the Chrome version starts in a user agent.
const CHROME_TOKEN: &str = "Chrome/";
/// `Accept-Encoding` Chrome sends.
const ACCEPT_ENCODING: &str = "gzip, deflate, br, zstd";
/// `Accept` of a document navigation and of the final 5-second submission.
const DOCUMENT_ACCEPT: &str = "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,image/apng,*/*;q=0.8,application/signed-exchange;v=b3;q=0.7";
/// `Accept` of loading a Turnstile frame.
const FRAME_ACCEPT: &str = "text/html,application/xhtml+xml,application/xml;q=0.9,image/jxl,image/avif,image/webp,image/apng,*/*;q=0.8,application/signed-exchange;v=b3;q=0.7";
/// `Accept` of the probe image.
const IMAGE_ACCEPT: &str =
    "image/jxl,image/avif,image/webp,image/apng,image/svg+xml,image/*,*/*;q=0.8";
/// Content type of every challenge payload post.
const FLOW_CONTENT_TYPE: &str = "text/plain;charset=UTF-8";
/// Content type of the final 5-second submission.
const FORM_CONTENT_TYPE: &str = "application/x-www-form-urlencoded";
/// `Sec-CH-UA-Platform`, fixed by the reference flow.
const PLATFORM: &str = "\"Windows\"";
/// `Sec-CH-UA-Bitness`, fixed by the reference flow.
const BITNESS: &str = "\"64\"";
/// `Sec-CH-UA-Arch`, fixed by the reference flow.
const ARCH: &str = "\"x86\"";
/// `Sec-CH-UA-Model`, fixed by the reference flow.
const MODEL: &str = "\"\"";
/// `Sec-CH-UA-Mobile`, fixed by the reference flow.
const MOBILE: &str = "?0";
/// What replaces proxy credentials in an error message.
const REDACTED: &str = "[REDACTED]";

/// Request headers, in the order they are sent.
pub(super) type Headers = Vec<(&'static str, String)>;

/// What a browser-side request brought back.
pub(super) struct Reply {
    /// HTTP status code.
    pub(super) status: u16,
    /// Response headers by lowercase name, keeping the first of repeated ones.
    pub(super) headers: BTreeMap<String, String>,
    /// Response body, already decompressed.
    pub(super) body: Vec<u8>,
}

impl Reply {
    /// Copies what the flow reads out of an lkrequest response.
    fn from_response(response: &Response) -> Self {
        let mut headers = BTreeMap::new();
        for (name, value) in response.headers() {
            if let Ok(value) = value.to_str() {
                headers
                    .entry(name.as_str().to_owned())
                    .or_insert_with(|| value.to_owned());
            }
        }
        Self {
            status: response.status().as_u16(),
            headers,
            body: response.bytes().to_vec(),
        }
    }

    /// The body as text, decoded leniently.
    pub(super) fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    /// One response header, by lowercase name.
    pub(super) fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }
}

/// One cookie-keeping session with a Chrome TLS fingerprint, presenting one
/// browser identity.
///
/// Redirects are never followed: the JSD flow has to read the redirect of its
/// script itself, and the final 5-second submission reports one as is.
pub(super) struct Browser {
    session: Session,
    identity: CloudflareBrowser,
    /// The proxy address, kept only to scrub it out of error messages.
    proxy: Option<String>,
}

impl Browser {
    /// Opens the session a run goes through, with the TLS fingerprint of the
    /// Chrome version `identity` names.
    pub(super) fn open(identity: CloudflareBrowser, proxy: Option<&str>) -> Result<Self> {
        let client = lkrequest::Client::builder()
            .preset(tls_preset(&identity)?)
            .total_timeout(BROWSER_REQUEST_TIMEOUT)
            .build();
        let mut session = client.session().redirect_policy(RedirectPolicy::None);
        if let Some(proxy) = proxy {
            session = session.proxy(proxy);
        }
        Ok(Self {
            session: session.build(),
            identity,
            proxy: proxy.map(str::to_owned),
        })
    }

    /// The browser identity every request presents.
    pub(super) fn identity(&self) -> &CloudflareBrowser {
        &self.identity
    }

    /// Sends a GET. The status is not checked; the flow reads it itself.
    pub(super) async fn get(&self, url: &str, headers: Headers) -> Result<Reply> {
        self.send(with_headers(self.session.get(url), headers))
            .await
    }

    /// Sends a POST with a text body. The status is not checked.
    pub(super) async fn post(&self, url: &str, headers: Headers, body: &str) -> Result<Reply> {
        self.send(with_headers(self.session.post(url), headers).body(body.to_owned()))
            .await
    }

    /// The cookies the session holds for `url`, keeping the first of repeated
    /// names.
    pub(super) fn cookies(&self, url: &str) -> BTreeMap<String, String> {
        let mut cookies = BTreeMap::new();
        for (name, value) in self.session.get_cookies(url) {
            cookies.entry(name).or_insert(value);
        }
        cookies
    }

    /// Sends a request and copies its response out.
    ///
    /// A failure is rebuilt with the proxy credentials scrubbed out of its
    /// message and without the original as its source, since printing a
    /// source chain would bring them back.
    async fn send(&self, request: RequestBuilder) -> Result<Reply> {
        match request.send().await {
            Ok(response) => Ok(Reply::from_response(&response)),
            Err(error) => {
                let message = scrub(&describe(&error), self.proxy.as_deref());
                Err(Error::CloudflareBrowserRequest(Box::new(RequestFailure(
                    message,
                ))))
            }
        }
    }
}

/// A browser-side failure, reduced to a scrubbed message.
#[derive(Debug)]
struct RequestFailure(String);

impl fmt::Display for RequestFailure {
    /// Prints the scrubbed message.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl StdError for RequestFailure {}

/// An error and every source below it, as one line.
fn describe(error: &(dyn StdError + 'static)) -> String {
    let mut message = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        message.push_str(": ");
        message.push_str(&cause.to_string());
        source = cause.source();
    }
    message
}

/// Replaces every form the proxy credentials could take in `message`: the
/// whole proxy address, and its password and user-password pair, both as
/// written and percent-decoded.
fn scrub(message: &str, proxy: Option<&str>) -> String {
    let Some(proxy) = proxy else {
        return message.to_owned();
    };
    let mut secrets = vec![proxy.to_owned()];
    if let Ok(url) = Url::parse(proxy)
        && let Some(password) = url.password()
    {
        let pair = format!("{}:{password}", url.username());
        for secret in [pair, password.to_owned()] {
            secrets.push(percent_decode(&secret));
            secrets.push(secret);
        }
    }
    // Longest first, so a whole address is replaced before a piece of it.
    secrets.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
    secrets
        .iter()
        .filter(|secret| !secret.is_empty())
        .fold(message.to_owned(), |scrubbed, secret| {
            scrubbed.replace(secret.as_str(), REDACTED)
        })
}

/// Decodes `%XX` escapes, leaving anything malformed as written.
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let escaped = (bytes[index] == b'%')
            .then(|| bytes.get(index + 1..index + 3))
            .flatten()
            .and_then(|hex| std::str::from_utf8(hex).ok())
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match escaped {
            Some(byte) => {
                decoded.push(byte);
                index += 3;
            }
            None => {
                decoded.push(bytes[index]);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

/// Adds headers to a request and has them sent in the listed order.
///
/// The preset's Chrome header order outranks the order headers are added in,
/// and would move every header it does not know (`cf-chl`, the full client
/// hints) behind the ones it does. Setting the list as the request's own
/// header order keeps the reference flow's order; anything the list leaves
/// out, such as the jar's cookies or an automatic content length, follows it.
fn with_headers(request: RequestBuilder, headers: Headers) -> RequestBuilder {
    let order = headers.iter().map(|(name, _)| *name).collect();
    headers
        .iter()
        .fold(request, |request, (name, value)| {
            request.header(name, value)
        })
        .header_order(order)
}

/// One header, from anything that reads as its value.
fn header(name: &'static str, value: impl Into<String>) -> (&'static str, String) {
    (name, value.into())
}

/// The TLS fingerprint of the Chrome version `identity` names.
///
/// The workflows check it as soon as step 1 answers, so a browser that has
/// none is never kept for later runs.
pub(super) fn tls_preset(identity: &CloudflareBrowser) -> Result<ClientPreset> {
    let major = chrome_major(&identity.user_agent).ok_or_else(|| {
        Error::Cloudflare(format!(
            "step 1 returned a user agent that names no Chrome version: `{}`",
            identity.user_agent
        ))
    })?;
    chrome_preset(major).ok_or_else(|| {
        Error::Cloudflare(format!(
            "no TLS fingerprint for Chrome {major}, which step 1 returned; presets exist for 131, and 144 to 158"
        ))
    })
}

/// The Chrome major version a user agent names.
fn chrome_major(user_agent: &str) -> Option<u16> {
    let start = user_agent.find(CHROME_TOKEN)? + CHROME_TOKEN.len();
    let rest = &user_agent[start..];
    let end = rest
        .find(|character: char| !character.is_ascii_digit())
        .unwrap_or(rest.len());
    rest[..end].parse().ok()
}

/// The lkrequest preset for a Chrome major version, when it has one.
///
/// A copy of the DataDome extension's table, kept separate so the two
/// extensions can change independently.
fn chrome_preset(major: u16) -> Option<ClientPreset> {
    let preset = match major {
        131 => preset::chrome_131(),
        144 => preset::chrome_144(),
        145 => preset::chrome_145(),
        146 => preset::chrome_146(),
        147 => preset::chrome_147(),
        148 => preset::chrome_148(),
        149 => preset::chrome_149(),
        150 => preset::chrome_150(),
        151 => preset::chrome_151(),
        152 => preset::chrome_152(),
        153 => preset::chrome_153(),
        154 => preset::chrome_154(),
        155 => preset::chrome_155(),
        156 => preset::chrome_156(),
        157 => preset::chrome_157(),
        158 => preset::chrome_158(),
        _ => return None,
    };
    Some(preset)
}

/// The header set of every browser-side request, each matching the reference
/// flow function named in its comment.
impl CloudflareBrowser {
    /// The first visit to the target page, a top-level document navigation.
    ///
    /// The reference flow sends no headers of its own here, so these are what
    /// Chrome sends for one.
    pub(super) fn navigation(&self) -> Headers {
        vec![
            header("sec-ch-ua", &self.sec_ch_ua),
            header("sec-ch-ua-mobile", MOBILE),
            header("sec-ch-ua-platform", PLATFORM),
            header("upgrade-insecure-requests", "1"),
            header("user-agent", &self.user_agent),
            header("accept", DOCUMENT_ACCEPT),
            header("sec-fetch-site", "none"),
            header("sec-fetch-mode", "navigate"),
            header("sec-fetch-user", "?1"),
            header("sec-fetch-dest", "document"),
            header("accept-encoding", ACCEPT_ENCODING),
            header("accept-language", &self.accept_language),
            header("priority", "u=0, i"),
        ]
    }

    /// Loading the 5-second challenge script (`get_5s_script`).
    pub(super) fn challenge_script(&self, referer: &str) -> Headers {
        vec![
            header(
                "sec-ch-ua-full-version-list",
                &self.sec_ch_ua_full_version_list,
            ),
            header("sec-ch-ua-platform", PLATFORM),
            header("sec-ch-ua", &self.sec_ch_ua),
            header("sec-ch-ua-bitness", BITNESS),
            header("sec-ch-ua-model", MODEL),
            header("sec-ch-ua-mobile", MOBILE),
            header("sec-ch-ua-arch", ARCH),
            header("sec-ch-ua-full-version", &self.sec_ch_ua_full_version),
            header("user-agent", &self.user_agent),
            header(
                "sec-ch-ua-platform-version",
                &self.sec_ch_ua_platform_version,
            ),
            header("accept", "*/*"),
            header("sec-fetch-site", "same-origin"),
            header("sec-fetch-mode", "no-cors"),
            header("sec-fetch-dest", "script"),
            header("referer", referer),
            header("accept-encoding", ACCEPT_ENCODING),
            header("accept-language", &self.accept_language),
        ]
    }

    /// Posting a payload to the 5-second `first_flow_url`
    /// (`get_5s_first_flow`, `post_small_array_payload`).
    pub(super) fn challenge_flow(
        &self,
        body: &str,
        c_h: &str,
        origin: &str,
        referer: &str,
    ) -> Headers {
        vec![
            header("content-length", body.len().to_string()),
            header(
                "sec-ch-ua-full-version-list",
                &self.sec_ch_ua_full_version_list,
            ),
            header("sec-ch-ua-platform", PLATFORM),
            header("sec-ch-ua", &self.sec_ch_ua),
            header("sec-ch-ua-bitness", BITNESS),
            header("cf-chl-ra", "0"),
            header("sec-ch-ua-mobile", MOBILE),
            header("sec-ch-ua-model", MODEL),
            header("sec-ch-ua-arch", ARCH),
            header("sec-ch-ua-full-version", &self.sec_ch_ua_full_version),
            header("user-agent", &self.user_agent),
            header("content-type", FLOW_CONTENT_TYPE),
            header("cf-chl", c_h),
            header(
                "sec-ch-ua-platform-version",
                &self.sec_ch_ua_platform_version,
            ),
            header("accept", "*/*"),
            header("origin", origin),
            header("sec-fetch-site", "same-origin"),
            header("sec-fetch-mode", "cors"),
            header("sec-fetch-dest", "empty"),
            header("referer", referer),
            header("accept-encoding", ACCEPT_ENCODING),
            header("accept-language", &self.accept_language),
            // Where the jar's cookies go: lkrequest merges them into this
            // explicit, empty Cookie header.
            header("cookie", ""),
            header("priority", "u=1, i"),
        ]
    }

    /// Loading a Turnstile frame (`get_turnstile_page`).
    pub(super) fn turnstile_page(&self, referer: &str) -> Headers {
        vec![
            header("sec-ch-ua", &self.sec_ch_ua),
            header("sec-ch-ua-mobile", MOBILE),
            header("sec-ch-ua-platform", PLATFORM),
            header("upgrade-insecure-requests", "1"),
            header("user-agent", &self.user_agent),
            header("accept", FRAME_ACCEPT),
            header("sec-fetch-site", "cross-site"),
            header("sec-fetch-mode", "navigate"),
            header("sec-fetch-user", "?1"),
            header("sec-fetch-dest", "iframe"),
            header("sec-fetch-storage-access", "active"),
            header("referer", referer),
            header("accept-encoding", ACCEPT_ENCODING),
            header("accept-language", &self.accept_language),
            header("priority", "u=0, i"),
        ]
    }

    /// Posting a payload to the Turnstile `second_flow_url`.
    ///
    /// `cookie_slot` adds the empty Cookie header the reference flow sends on
    /// the first flow and click posts (`get_turnstile_first_flow`,
    /// `post_click_array_payload`) but not on the big-array one
    /// (`post_big_array_payload`).
    pub(super) fn turnstile_flow(
        &self,
        body: &str,
        turnstile_ch: &str,
        referer: &str,
        cookie_slot: bool,
    ) -> Headers {
        let mut headers = vec![
            header("content-length", body.len().to_string()),
            header("sec-ch-ua-platform", PLATFORM),
            header("user-agent", &self.user_agent),
            header("sec-ch-ua", &self.sec_ch_ua),
            header("content-type", FLOW_CONTENT_TYPE),
            header("cf-chl", turnstile_ch),
            header("cf-chl-ra", "0"),
            header("sec-ch-ua-mobile", MOBILE),
            header("accept", "*/*"),
            header("origin", CHALLENGES_ORIGIN),
            header("sec-fetch-site", "same-origin"),
            header("sec-fetch-mode", "cors"),
            header("sec-fetch-dest", "empty"),
            header("sec-fetch-storage-access", "active"),
            header("referer", referer),
            header("accept-encoding", ACCEPT_ENCODING),
            header("accept-language", &self.accept_language),
        ];
        if cookie_slot {
            headers.push(header("cookie", ""));
        }
        headers.push(header("priority", "u=1, i"));
        headers
    }

    /// Probing `status_url` (`get_status`).
    pub(super) fn status_probe(&self) -> Headers {
        vec![
            header("cache-control", "max-age=0"),
            header("user-agent", &self.user_agent),
            header("accept", "*/*"),
            header("sec-fetch-site", "same-origin"),
            header("sec-fetch-mode", "cors"),
            header("sec-fetch-dest", "empty"),
            header("accept-encoding", ACCEPT_ENCODING),
            header("accept-language", &self.accept_language),
            header("priority", "u=1, i"),
        ]
    }

    /// Fetching the probe image at `png_url` (`get_png`).
    pub(super) fn image_probe(&self, referer: &str) -> Headers {
        vec![
            header("sec-ch-ua-platform", PLATFORM),
            header("user-agent", &self.user_agent),
            header("sec-ch-ua", &self.sec_ch_ua),
            header("sec-ch-ua-mobile", MOBILE),
            header("accept", IMAGE_ACCEPT),
            header("sec-fetch-site", "same-origin"),
            header("sec-fetch-mode", "no-cors"),
            header("sec-fetch-dest", "image"),
            header("sec-fetch-storage-access", "active"),
            header("referer", referer),
            header("accept-encoding", ACCEPT_ENCODING),
            header("accept-language", &self.accept_language),
            header("priority", "i"),
        ]
    }

    /// Probing `token_url` for its `cf-chl-peek` header (`get_ok_token`).
    pub(super) fn token_probe(&self) -> Headers {
        vec![
            header("pragma", "no-cache"),
            header("cache-control", "no-cache"),
            header("sec-ch-ua-platform", PLATFORM),
            header("user-agent", &self.user_agent),
            header("sec-ch-ua", &self.sec_ch_ua),
            header("sec-ch-ua-mobile", MOBILE),
            header("accept", "*/*"),
            header("origin", CHALLENGES_ORIGIN),
            header("sec-fetch-site", "same-site"),
            header("sec-fetch-mode", "cors"),
            header("sec-fetch-dest", "empty"),
            header("accept-encoding", ACCEPT_ENCODING),
            header("accept-language", &self.accept_language),
            header("priority", "u=1, i"),
        ]
    }

    /// The final 5-second submission, a form posted back to the page
    /// (`send_hash`).
    pub(super) fn challenge_submit(&self, body: &str, origin: &str, referer: &str) -> Headers {
        vec![
            header("content-length", body.len().to_string()),
            header("cache-control", "max-age=0"),
            header("sec-ch-ua", &self.sec_ch_ua),
            header("sec-ch-ua-mobile", MOBILE),
            header("sec-ch-ua-full-version", &self.sec_ch_ua_full_version),
            header("sec-ch-ua-arch", ARCH),
            header("sec-ch-ua-platform", PLATFORM),
            header(
                "sec-ch-ua-platform-version",
                &self.sec_ch_ua_platform_version,
            ),
            header("sec-ch-ua-model", MODEL),
            header("sec-ch-ua-bitness", BITNESS),
            header(
                "sec-ch-ua-full-version-list",
                &self.sec_ch_ua_full_version_list,
            ),
            header("origin", origin),
            header("content-type", FORM_CONTENT_TYPE),
            header("upgrade-insecure-requests", "1"),
            header("user-agent", &self.user_agent),
            header("accept", DOCUMENT_ACCEPT),
            header("sec-fetch-site", "same-origin"),
            header("sec-fetch-mode", "navigate"),
            header("sec-fetch-user", "?1"),
            header("sec-fetch-dest", "document"),
            header("referer", referer),
            header("accept-encoding", ACCEPT_ENCODING),
            header("accept-language", &self.accept_language),
            header("cookie", ""),
            header("priority", "u=0, i"),
        ]
    }

    /// Loading the JSD or precursor script (`scrawl_jsd_page`).
    pub(super) fn jsd_script(&self) -> Headers {
        vec![
            header("sec-ch-ua-platform", PLATFORM),
            header("user-agent", &self.user_agent),
            header("sec-ch-ua", &self.sec_ch_ua),
            header("sec-ch-ua-mobile", MOBILE),
            header("accept", "*/*"),
            header("sec-fetch-site", "same-origin"),
            header("sec-fetch-mode", "no-cors"),
            header("sec-fetch-dest", "script"),
            header("accept-encoding", ACCEPT_ENCODING),
            header("accept-language", &self.accept_language),
        ]
    }

    /// Posting the JSD submission to `finally_url` (`solve_jsd`).
    pub(super) fn jsd_submit(&self, origin: &str) -> Headers {
        vec![
            header("sec-ch-ua-platform", PLATFORM),
            header("user-agent", &self.user_agent),
            header("sec-ch-ua", &self.sec_ch_ua),
            header("content-type", FLOW_CONTENT_TYPE),
            header("sec-ch-ua-mobile", MOBILE),
            header("accept", "*/*"),
            header("origin", origin),
            header("sec-fetch-site", "same-origin"),
            header("sec-fetch-mode", "cors"),
            header("sec-fetch-dest", "empty"),
            header("accept-encoding", ACCEPT_ENCODING),
            header("accept-language", &self.accept_language),
            header("priority", "u=1, i"),
        ]
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Read as _, Write as _},
        net::{TcpListener, TcpStream},
    };

    use super::*;
    use crate::Error;

    const UA_157: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/157.0.0.0 Safari/537.36";

    /// A browser identity as step 1 returns it.
    fn identity(user_agent: &str) -> CloudflareBrowser {
        CloudflareBrowser {
            user_agent: user_agent.to_owned(),
            sec_ch_ua: "\"Chromium\";v=\"157\"".to_owned(),
            sec_ch_ua_full_version: "\"157.0.0.0\"".to_owned(),
            sec_ch_ua_full_version_list: "\"Chromium\";v=\"157.0.0.0\"".to_owned(),
            accept_language: "en-US,en;q=0.9".to_owned(),
            sec_ch_ua_platform_version: "\"15.0.0\"".to_owned(),
        }
    }

    /// The header names, in the order they are sent.
    fn names(headers: &Headers) -> Vec<&'static str> {
        headers.iter().map(|(name, _)| *name).collect()
    }

    /// The value of one header.
    fn value<'a>(headers: &'a Headers, name: &str) -> Option<&'a str> {
        headers
            .iter()
            .find(|(header, _)| *header == name)
            .map(|(_, value)| value.as_str())
    }

    #[test]
    fn chrome_versions_map_to_presets() {
        assert_eq!(chrome_major(UA_157), Some(157));
        assert_eq!(chrome_major("Mozilla/5.0"), None);
        for major in [131, 144, 158] {
            assert!(chrome_preset(major).is_some(), "{major}");
        }
        for major in [143, 159] {
            assert!(chrome_preset(major).is_none(), "{major}");
        }
    }

    #[test]
    fn a_browser_without_a_preset_is_refused() {
        let ua_99 = UA_157.replace("Chrome/157", "Chrome/99");
        let result = Browser::open(identity(&ua_99), None);
        assert!(
            matches!(&result, Err(Error::Cloudflare(message)) if message.contains("99")),
            "{:?}",
            result.err()
        );
    }

    #[test]
    fn each_header_set_matches_the_reference_order() {
        let id = identity(UA_157);
        let site = "https://example.com";
        let page = "https://example.com/";
        let cases: [(&str, Headers, &[&str]); 12] = [
            (
                "navigation",
                id.navigation(),
                &[
                    "sec-ch-ua",
                    "sec-ch-ua-mobile",
                    "sec-ch-ua-platform",
                    "upgrade-insecure-requests",
                    "user-agent",
                    "accept",
                    "sec-fetch-site",
                    "sec-fetch-mode",
                    "sec-fetch-user",
                    "sec-fetch-dest",
                    "accept-encoding",
                    "accept-language",
                    "priority",
                ],
            ),
            (
                "get_5s_script",
                id.challenge_script(page),
                &[
                    "sec-ch-ua-full-version-list",
                    "sec-ch-ua-platform",
                    "sec-ch-ua",
                    "sec-ch-ua-bitness",
                    "sec-ch-ua-model",
                    "sec-ch-ua-mobile",
                    "sec-ch-ua-arch",
                    "sec-ch-ua-full-version",
                    "user-agent",
                    "sec-ch-ua-platform-version",
                    "accept",
                    "sec-fetch-site",
                    "sec-fetch-mode",
                    "sec-fetch-dest",
                    "referer",
                    "accept-encoding",
                    "accept-language",
                ],
            ),
            (
                "get_5s_first_flow / post_small_array_payload",
                id.challenge_flow("body", "ch", site, page),
                &[
                    "content-length",
                    "sec-ch-ua-full-version-list",
                    "sec-ch-ua-platform",
                    "sec-ch-ua",
                    "sec-ch-ua-bitness",
                    "cf-chl-ra",
                    "sec-ch-ua-mobile",
                    "sec-ch-ua-model",
                    "sec-ch-ua-arch",
                    "sec-ch-ua-full-version",
                    "user-agent",
                    "content-type",
                    "cf-chl",
                    "sec-ch-ua-platform-version",
                    "accept",
                    "origin",
                    "sec-fetch-site",
                    "sec-fetch-mode",
                    "sec-fetch-dest",
                    "referer",
                    "accept-encoding",
                    "accept-language",
                    "cookie",
                    "priority",
                ],
            ),
            (
                "get_turnstile_page",
                id.turnstile_page(page),
                &[
                    "sec-ch-ua",
                    "sec-ch-ua-mobile",
                    "sec-ch-ua-platform",
                    "upgrade-insecure-requests",
                    "user-agent",
                    "accept",
                    "sec-fetch-site",
                    "sec-fetch-mode",
                    "sec-fetch-user",
                    "sec-fetch-dest",
                    "sec-fetch-storage-access",
                    "referer",
                    "accept-encoding",
                    "accept-language",
                    "priority",
                ],
            ),
            (
                "get_turnstile_first_flow / post_click_array_payload",
                id.turnstile_flow("body", "ts-ch", page, true),
                &[
                    "content-length",
                    "sec-ch-ua-platform",
                    "user-agent",
                    "sec-ch-ua",
                    "content-type",
                    "cf-chl",
                    "cf-chl-ra",
                    "sec-ch-ua-mobile",
                    "accept",
                    "origin",
                    "sec-fetch-site",
                    "sec-fetch-mode",
                    "sec-fetch-dest",
                    "sec-fetch-storage-access",
                    "referer",
                    "accept-encoding",
                    "accept-language",
                    "cookie",
                    "priority",
                ],
            ),
            (
                "post_big_array_payload",
                id.turnstile_flow("body", "ts-ch", page, false),
                &[
                    "content-length",
                    "sec-ch-ua-platform",
                    "user-agent",
                    "sec-ch-ua",
                    "content-type",
                    "cf-chl",
                    "cf-chl-ra",
                    "sec-ch-ua-mobile",
                    "accept",
                    "origin",
                    "sec-fetch-site",
                    "sec-fetch-mode",
                    "sec-fetch-dest",
                    "sec-fetch-storage-access",
                    "referer",
                    "accept-encoding",
                    "accept-language",
                    "priority",
                ],
            ),
            (
                "get_status",
                id.status_probe(),
                &[
                    "cache-control",
                    "user-agent",
                    "accept",
                    "sec-fetch-site",
                    "sec-fetch-mode",
                    "sec-fetch-dest",
                    "accept-encoding",
                    "accept-language",
                    "priority",
                ],
            ),
            (
                "get_png",
                id.image_probe(page),
                &[
                    "sec-ch-ua-platform",
                    "user-agent",
                    "sec-ch-ua",
                    "sec-ch-ua-mobile",
                    "accept",
                    "sec-fetch-site",
                    "sec-fetch-mode",
                    "sec-fetch-dest",
                    "sec-fetch-storage-access",
                    "referer",
                    "accept-encoding",
                    "accept-language",
                    "priority",
                ],
            ),
            (
                "get_ok_token",
                id.token_probe(),
                &[
                    "pragma",
                    "cache-control",
                    "sec-ch-ua-platform",
                    "user-agent",
                    "sec-ch-ua",
                    "sec-ch-ua-mobile",
                    "accept",
                    "origin",
                    "sec-fetch-site",
                    "sec-fetch-mode",
                    "sec-fetch-dest",
                    "accept-encoding",
                    "accept-language",
                    "priority",
                ],
            ),
            (
                "send_hash",
                id.challenge_submit("md=1", site, page),
                &[
                    "content-length",
                    "cache-control",
                    "sec-ch-ua",
                    "sec-ch-ua-mobile",
                    "sec-ch-ua-full-version",
                    "sec-ch-ua-arch",
                    "sec-ch-ua-platform",
                    "sec-ch-ua-platform-version",
                    "sec-ch-ua-model",
                    "sec-ch-ua-bitness",
                    "sec-ch-ua-full-version-list",
                    "origin",
                    "content-type",
                    "upgrade-insecure-requests",
                    "user-agent",
                    "accept",
                    "sec-fetch-site",
                    "sec-fetch-mode",
                    "sec-fetch-user",
                    "sec-fetch-dest",
                    "referer",
                    "accept-encoding",
                    "accept-language",
                    "cookie",
                    "priority",
                ],
            ),
            (
                "scrawl_jsd_page",
                id.jsd_script(),
                &[
                    "sec-ch-ua-platform",
                    "user-agent",
                    "sec-ch-ua",
                    "sec-ch-ua-mobile",
                    "accept",
                    "sec-fetch-site",
                    "sec-fetch-mode",
                    "sec-fetch-dest",
                    "accept-encoding",
                    "accept-language",
                ],
            ),
            (
                "solve_jsd",
                id.jsd_submit(site),
                &[
                    "sec-ch-ua-platform",
                    "user-agent",
                    "sec-ch-ua",
                    "content-type",
                    "sec-ch-ua-mobile",
                    "accept",
                    "origin",
                    "sec-fetch-site",
                    "sec-fetch-mode",
                    "sec-fetch-dest",
                    "accept-encoding",
                    "accept-language",
                    "priority",
                ],
            ),
        ];
        for (reference, headers, want) in cases {
            assert_eq!(names(&headers), want, "{reference}");
        }
    }

    #[test]
    fn flow_posts_carry_the_challenge_header_and_body_length() {
        let id = identity(UA_157);
        let flow = id.challenge_flow("abc", "ch", "https://example.com", "https://example.com/");
        assert_eq!(value(&flow, "content-length"), Some("3"));
        assert_eq!(value(&flow, "cf-chl"), Some("ch"));
        assert_eq!(value(&flow, "cookie"), Some(""));
        assert_eq!(value(&flow, "origin"), Some("https://example.com"));
        assert_eq!(value(&flow, "referer"), Some("https://example.com/"));
        assert_eq!(
            value(&flow, "sec-ch-ua-full-version-list"),
            Some(id.sec_ch_ua_full_version_list.as_str())
        );

        // The length counts bytes, as the reference flow's encoded body does.
        let multibyte = id.challenge_flow("é", "ch", "https://example.com", "https://example.com/");
        assert_eq!(value(&multibyte, "content-length"), Some("2"));

        let big_array = id.turnstile_flow("abcd", "ts-ch", "https://example.com/", false);
        assert_eq!(value(&big_array, "cookie"), None);
        assert_eq!(value(&big_array, "cf-chl"), Some("ts-ch"));
        assert_eq!(
            value(&big_array, "origin"),
            Some("https://challenges.cloudflare.com")
        );
        assert_eq!(value(&big_array, "user-agent"), Some(UA_157));
    }

    #[test]
    fn scrubbing_removes_every_form_of_the_proxy_credentials() {
        let proxy = "http://user:s%40cret@proxy.example.com:8080";
        let message = format!(
            "connect via {proxy} failed; tried user:s@cret, user:s%40cret, s@cret and s%40cret"
        );
        let scrubbed = scrub(&message, Some(proxy));
        for leaked in ["s@cret", "s%40cret", proxy] {
            assert!(!scrubbed.contains(leaked), "{leaked} leaked: {scrubbed}");
        }
        assert!(scrubbed.contains(REDACTED), "{scrubbed}");
        assert_eq!(scrub("plain failure", None), "plain failure");
    }

    #[tokio::test]
    async fn a_failed_request_never_shows_the_proxy_password() -> crate::Result<()> {
        // A port that was free a moment ago, so nothing answers on it.
        let port = TcpListener::bind("127.0.0.1:0")
            .and_then(|listener| listener.local_addr())
            .map(|address| address.port())
            .unwrap_or(9);
        let proxy = format!("http://user:secret@127.0.0.1:{port}");
        let browser = Browser::open(identity(UA_157), Some(&proxy))?;

        let error = match browser
            .get(&format!("http://127.0.0.1:{port}/"), Vec::new())
            .await
        {
            Ok(_) => panic!("a request through a closed proxy port succeeded"),
            Err(error) => error,
        };
        assert!(
            matches!(error, Error::CloudflareBrowserRequest(_)),
            "{error:?}"
        );

        let mut chain = format!("{error} {error:?}");
        let mut source = error.source();
        while let Some(cause) = source {
            chain.push_str(&format!(" {cause} {cause:?}"));
            source = cause.source();
        }
        assert!(!chain.contains("secret"), "{chain}");
        Ok(())
    }

    /// Starts a local server that answers each request with the head it
    /// received, and returns the address to send to.
    fn echo_server() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind the echo server");
        let port = listener.local_addr().expect("echo server address").port();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                echo(stream);
            }
        });
        format!("http://127.0.0.1:{port}/")
    }

    /// Answers one request with its head as the body, and sets a cookie so
    /// the jar has one to send afterwards.
    fn echo(mut stream: TcpStream) {
        let mut received = Vec::new();
        let mut chunk = [0_u8; 8192];
        let head_end = loop {
            if let Some(end) = received.windows(4).position(|window| window == b"\r\n\r\n") {
                break end;
            }
            match stream.read(&mut chunk) {
                Ok(0) | Err(_) => return,
                Ok(read) => received.extend_from_slice(&chunk[..read]),
            }
        };
        let head = String::from_utf8_lossy(&received[..head_end]).into_owned();
        // Read the whole body first: closing with unread bytes resets the
        // connection before the client sees the answer.
        let mut unread = content_length(&head).saturating_sub(received.len() - head_end - 4);
        while unread > 0 {
            match stream.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(read) => unread = unread.saturating_sub(read),
            }
        }
        let answer = format!(
            "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nset-cookie: echo=1; Path=/\r\nconnection: close\r\n\r\n{head}",
            head.len()
        );
        let _ = stream.write_all(answer.as_bytes());
    }

    /// The `Content-Length` a request head announces, zero when it has none.
    fn content_length(head: &str) -> usize {
        head.lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
            .and_then(|(_, value)| value.trim().parse().ok())
            .unwrap_or(0)
    }

    /// The header names an echoed request arrived with, in arrival order.
    fn arrived(reply: &Reply) -> Vec<String> {
        reply
            .text()
            .lines()
            .skip(1)
            .filter_map(|line| line.split_once(':'))
            .map(|(name, _)| name.to_ascii_lowercase())
            .collect()
    }

    #[tokio::test]
    async fn headers_leave_in_the_listed_order() -> crate::Result<()> {
        let url = echo_server();
        let browser = Browser::open(identity(UA_157), None)?;
        // Puts a cookie in the jar, so the cookie slots are filled.
        browser.get(&url, Vec::new()).await?;

        let (site, page) = ("https://example.com", "https://example.com/");
        let id = identity(UA_157);
        let cases: [(&str, Headers, Option<&str>); 12] = [
            ("navigation", id.navigation(), None),
            ("get_5s_script", id.challenge_script(page), None),
            (
                "get_5s_first_flow / post_small_array_payload",
                id.challenge_flow("body", "ch", site, page),
                Some("body"),
            ),
            ("get_turnstile_page", id.turnstile_page(page), None),
            (
                "get_turnstile_first_flow / post_click_array_payload",
                id.turnstile_flow("body", "ts-ch", page, true),
                Some("body"),
            ),
            (
                "post_big_array_payload",
                id.turnstile_flow("body", "ts-ch", page, false),
                Some("body"),
            ),
            ("get_status", id.status_probe(), None),
            ("get_png", id.image_probe(page), None),
            ("get_ok_token", id.token_probe(), None),
            (
                "send_hash",
                id.challenge_submit("md=1", site, page),
                Some("md=1"),
            ),
            ("scrawl_jsd_page", id.jsd_script(), None),
            ("solve_jsd", id.jsd_submit(site), Some("payload")),
        ];
        for (label, headers, body) in cases {
            let listed = names(&headers);
            let reply = match body {
                Some(body) => browser.post(&url, headers, body).await?,
                None => browser.get(&url, headers).await?,
            };
            let arrived = arrived(&reply);
            // What the list leaves out (host, the jar's cookie, an automatic
            // content length) follows it.
            let head: Vec<&str> = arrived
                .iter()
                .take(listed.len())
                .map(String::as_str)
                .collect();
            assert_eq!(head, listed, "{label} arrived as {arrived:?}");
        }
        Ok(())
    }
}
