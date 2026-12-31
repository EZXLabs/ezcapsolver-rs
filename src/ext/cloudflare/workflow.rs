//! The Cloudflare workflows, following the reference flow `CloudFlare.py`
//! (v0.2).
//!
//! The reference flow is one class in one file. This module is the same flow
//! as functions, under the same names and in the same order, so a new
//! reference version can be compared with it section by section. What the SDK
//! adds stands where the reference flow sets up its instance, after the
//! response structs:
//!
//! - [`BrowserSession`] sends every browser-side request through the caller's
//!   session, with the headers in exactly their order. Its `identity` holds
//!   what the reference flow keeps in `self.user_agent` and the other header
//!   fields.
//! - [`CloudflareVersions`] keeps what steps 1 and 10 named for the life of a
//!   client and its clones; the reference flow asks for both when it is built.
//! - [`post_to_ez`] runs a step through the client, and [`required`] checks
//!   that its answer holds a field the next step needs.
//! - [`is_site_path`] keeps the addresses a challenge page names on the page's
//!   site, and [`scrawl_jsd_page`] follows its redirect only within the site;
//!   the reference flow requests them wherever they point.
//!
//! The client methods are the entry points. Python's `urllib.parse`, `json5`
//! and `json.dumps`, which the reference flow calls, are the `urllib` and
//! `options` modules. `README.md` in this directory describes the flows, and
//! where they differ from the reference flow on purpose.

use std::{
    collections::{BTreeMap, hash_map::RandomState},
    hash::{BuildHasher, Hasher},
    io,
    sync::{Arc, LazyLock},
    time::Duration,
};

use base64::{
    Engine as _, alphabet,
    engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig, STANDARD},
};
use indexmap::IndexMap;
use lkrequest::{Response, Session, session::RequestBuilder};
use regex::Regex;
use serde_json::Value;
use tokio::{
    sync::Mutex,
    time::{Instant, sleep},
};
use tracing::{debug, info, warn};
use zstd::stream::raw::{Decoder, InBuffer, Operation, OutBuffer};

use super::{
    CloudflareBrowser, CloudflareClearance, CloudflareOutcome, CloudflareTurnstileToken,
    options::{self, OptionValue},
    urllib,
};
use crate::{
    AsyncEzCapSolverClient, CloudflareJsdPage, CloudflareMainBody, CloudflareSolution,
    CloudflareStep, CloudflareTask, CloudflareTurnstileScript, Error, Result,
};

/// The assignment of the challenge page's options object.
static OPTIONS_START: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"window\s*\.\s*_cf_chl_opt\s*=\s*"));
/// A single- or double-quoted JavaScript string literal, escapes and line
/// continuations included.
const JS_STRING: &str =
    r#"'(?:\\(?:\r\n|[\s\S])|[^'\\\r\n])*'|"(?:\\(?:\r\n|[\s\S])|[^"\\\r\n])*""#;
/// The challenge script address the page loads, as `.src = '...'`.
static SCRIPT_URL: LazyLock<Regex> =
    LazyLock::new(|| pattern(&format!(r"\.\s*src\s*=\s*({JS_STRING})")));
/// The path the page rewrites its address to while the challenge runs.
static HISTORY: LazyLock<Regex> = LazyLock::new(|| {
    pattern(&format!(
        r"\bhistory\s*\.\s*replaceState\s*\(\s*null\s*,\s*null\s*,\s*({JS_STRING})"
    ))
});

/// What follows a value that is only part of a larger expression: comments
/// and whitespace, then an operator, a member access, a call, or `in` /
/// `instanceof`. Anchored, as the reference flow's `match` is.
static EXPRESSION_SUFFIX: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"^(?:\s|//[^\r\n]*|/\*[\s\S]*?\*/)*(?:[.(\[?:,+*/%<>=!&|^\x60-]|\b(?:in|instanceof)\b)",
    )
});
/// Options a challenge page must carry, each as a non-empty string. `mdrd` may
/// be left out, but must be a string when it is there.
const REQUIRED_OPTIONS: [&str; 10] = [
    "cvId", "cZone", "cType", "cRay", "cH", "cUPMDTk", "cFPWv", "cITimeS", "fa", "md",
];

/// The challenge token inside `cUPMDTk`.
static CHALLENGE_TOKEN: LazyLock<Regex> = LazyLock::new(|| pattern(r"__cf_chl_tk=[^\s&]*"));
/// The call a precursor challenge page computes some options with. Anchored,
/// as the reference flow's `match` at a position is.
static PRECURSOR_BTOA: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"^btoa\s*\(\s*String\s*\(\s*(\d+)\s*\)\s*\)"));
/// The `desc` parameter of a `Server-Timing` header.
static SERVER_TIMING_DESC: LazyLock<Regex> =
    LazyLock::new(|| pattern(r#"(?i)(?:^|;)[ \t]*desc[ \t]*=[ \t]*"([^"]*)""#));
/// A letter, as Python's `str.isalpha()` reads one.
static LETTER: LazyLock<Regex> = LazyLock::new(|| pattern(r"^\p{L}$"));
/// A letter or a number, as Python's `str.isalnum()` reads one.
static LETTER_OR_NUMBER: LazyLock<Regex> = LazyLock::new(|| pattern(r"^[\p{L}\p{N}]$"));

/// Compiles one of the patterns above, reading `\s` as Python does.
///
/// Python's `\s` also takes the separators U+001C to U+001F, which the regex
/// crate's does not.
#[expect(
    clippy::expect_used,
    reason = "the patterns are literals in this module, and compiling a wrong one fails every run at once"
)]
fn pattern(source: &str) -> Regex {
    Regex::new(&source.replace(r"\s", r"[\s\x1C-\x1F]"))
        .expect("Cloudflare page patterns are valid")
}

/// Replaces each `btoa(String(<digits>))` outside strings and comments by its
/// result (`_replace_precursor_btoa`).
///
/// A precursor challenge page computes some options with that call, which a
/// static reader cannot run. Each call becomes the JSON string it evaluates
/// to, the base64 of the digits, so the options read as before. Strings and
/// comments are copied unchanged, and a number beyond
/// `Number.MAX_SAFE_INTEGER` is left as it is. Unlike Python, so is a number
/// written in digits other than ASCII ones.
fn replace_precursor_btoa(source: &str) -> String {
    let mut output = String::with_capacity(source.len());
    let mut index = 0;
    let mut previous: Option<char> = None;
    while let Some(character) = source[index..].chars().next() {
        // A string literal: copy it through its closing quote, escapes included.
        if character == '\'' || character == '"' {
            let quote = character;
            output.push(character);
            index += character.len_utf8();
            let mut last = character;
            let mut escaped = false;
            while let Some(current) = source[index..].chars().next() {
                output.push(current);
                index += current.len_utf8();
                last = current;
                if escaped {
                    escaped = false;
                    continue;
                }
                if current == '\\' {
                    escaped = true;
                    continue;
                }
                if current == quote {
                    break;
                }
            }
            previous = Some(last);
            continue;
        }
        // A line comment: copy it through the end of its line.
        if source[index..].starts_with("//") {
            let Some(line_end) = source[index..].find('\n') else {
                output.push_str(&source[index..]);
                break;
            };
            output.push_str(&source[index..=index + line_end]);
            index += line_end + 1;
            previous = Some('\n');
            continue;
        }
        // A block comment: copy it through its closing "*/".
        if source[index..].starts_with("/*") {
            let Some(comment_end) = source[index + 2..].find("*/") else {
                output.push_str(&source[index..]);
                break;
            };
            let end = index + 2 + comment_end + 2;
            output.push_str(&source[index..end]);
            index = end;
            previous = Some('/');
            continue;
        }
        // The call can only start where an identifier does. Python reads the
        // character before the first one as "", which counts as "_$".
        let starts_identifier = is_letter(character) || character == '_' || character == '$';
        let after_identifier = previous
            .is_none_or(|previous| is_letter_or_number(previous) || "_$".contains(previous));
        if starts_identifier
            && !after_identifier
            && let Some(call) = PRECURSOR_BTOA.captures(&source[index..])
            && let (Some(whole), Some(digits)) = (call.get(0), call.get(1))
            // Number.MAX_SAFE_INTEGER, the largest integer JavaScript holds exactly.
            && let Some(timestamp) = digits
                .as_str()
                .parse::<u64>()
                .ok()
                .filter(|timestamp| *timestamp <= 9_007_199_254_740_991)
        {
            output.push('"');
            output.push_str(&STANDARD.encode(timestamp.to_string()));
            output.push('"');
            index += whole.end();
            previous = Some(')');
            continue;
        }
        output.push(character);
        index += character.len_utf8();
        previous = Some(character);
    }
    output
}

/// Whether `character` is a letter, as Python's `str.isalpha()` reads one.
fn is_letter(character: char) -> bool {
    LETTER.is_match(character.encode_utf8(&mut [0; 4]))
}

/// Whether `character` is a letter or a number, as Python's `str.isalnum()`
/// reads one.
fn is_letter_or_number(character: char) -> bool {
    LETTER_OR_NUMBER.is_match(character.encode_utf8(&mut [0; 4]))
}

// ChallengeResponse is CloudflareMainBody in the task model: steps 2, 3, 4 and
// 9 take it.

/// What step 2 returns.
struct FirstScriptResponse {
    /// The `payload` of step 2, for steps 3, 8 and 9.
    payload: Value,
    /// Where the page's flow payloads are posted.
    first_flow_url: String,
    /// The first payload to post there.
    encode_payload: String,
}

/// What step 3 returns.
struct FirstFlowResponse {
    /// The `payload` of step 3, for steps 4 and 8.
    payload: Value,
    /// The Turnstile page the challenge page embeds; empty when it embeds
    /// none.
    turn_page_url: String,
}

// TurnstileScriptResponse is CloudflareTurnstileScript in the task model:
// steps 5 and 7 take it.

/// What step 5 returns: its payload, and the three addresses to probe.
struct TurnstileFirstFlowResponse {
    /// The `payload` of step 5, for step 6.
    payload: Value,
    /// Where the token probe goes.
    token_url: String,
    /// Where the status probe goes.
    status_url: String,
    /// Where the probe image is.
    png_url: String,
}

/// What the image probe found (`get_png`).
struct PngResponse {
    /// The image, base64-encoded.
    png_base64: String,
    /// The `desc` of the image's `Server-Timing` header; empty when it has
    /// none.
    server_timing_desc: String,
}

/// What step 6 returns.
struct BigArrayPayloadResponse {
    /// The `payload` of step 6, for steps 7 and 8.
    payload: Value,
    /// The big-array payload to post.
    encode_payload: String,
}

// EncodedPayloadResponse is the String of its encodePayload, as steps 7, 8 and
// 9 return it. JsdPageResponse is CloudflareJsdPage in the task model: step 11
// takes it.

/// What step 11 returns.
struct JsdPayloadResponse {
    /// Where to post the submission.
    finally_url: String,
    /// The submission.
    encode_payload: String,
}

// The reference flow's CloudFlare instance holds the client key and the API
// address (the client here), what steps 1 and 10 named (CloudflareVersions)
// and the header fields every request sends (the identity of BrowserSession).

/// What steps 1 and 10 named, kept for the life of one client and its clones.
///
/// Every step is billed, and both answers hold until the service retires
/// them, so the client asks again only when a step reports one retired.
#[derive(Default)]
pub(crate) struct CloudflareVersions {
    /// The browser to present, from step 1.
    browser: Cached<CloudflareBrowser>,
    /// The Turnstile version (`now_version`) standalone widgets load, from
    /// step 10.
    turnstile_version: Cached<String>,
}

/// One answer of the service, fetched on first use and kept until a step
/// reports it retired.
struct Cached<T> {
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
    async fn get_or_fetch(&self, fetch: impl Future<Output = Result<T>>) -> Result<Arc<T>> {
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
    /// retired answer together pay for one new one. The answer is compared by
    /// the `Arc` it was handed out in, not by value, so an equal answer
    /// another run has just fetched is kept too.
    async fn discard(&self, retired: &Arc<T>) {
        let mut slot = self.slot.lock().await;
        if slot
            .as_ref()
            .is_some_and(|value| Arc::ptr_eq(value, retired))
        {
            *slot = None;
        }
    }
}

/// Request headers, in the order they are sent.
type Headers = Vec<(&'static str, String)>;

/// A header dict of the reference flow, written as it is there:
/// `headers! { "name": value, ... }`, each value anything that displays.
macro_rules! headers {
    ($($name:literal: $value:expr),* $(,)?) => {
        vec![$(($name, ::std::string::ToString::to_string(&$value))),*]
    };
}

/// The caller's session, and the browser identity every request presents.
///
/// The session stays the caller's: a run only sends through it, so the
/// cookies Cloudflare issues land in it.
struct BrowserSession<'a> {
    /// The caller's session.
    session: &'a Session,
    /// The browser every request presents, in the `Arc` it is kept in, so a
    /// run that finds it retired drops exactly the one it used.
    identity: Arc<CloudflareBrowser>,
}

impl BrowserSession<'_> {
    /// Sends a GET with `headers`, in their order. The status is not checked.
    async fn get(&self, url: &str, headers: Headers) -> Result<Response> {
        send("GET", url, self.session.get(url), headers).await
    }

    /// Sends a POST of `body` with `headers`, in their order. The status is
    /// not checked.
    async fn post(&self, url: &str, headers: Headers, body: Vec<u8>) -> Result<Response> {
        send("POST", url, self.session.post(url).body(body), headers).await
    }

    /// The cookies the session holds for `url`; the first of a name wins.
    fn cookies(&self, url: &str) -> BTreeMap<String, String> {
        let mut cookies = BTreeMap::new();
        for (name, value) in self.session.get_cookies(url) {
            cookies.entry(name).or_insert(value);
        }
        cookies
    }
}

/// Sends a request with its headers in exactly the given order, within 30
/// seconds.
///
/// A Chrome preset has a header order of its own, which moves every header it
/// does not know (`cf-chl`, the full client hints) behind the ones it does,
/// so each request passes its own order; anything the list leaves out, such as
/// the jar's cookies, follows it. A transport failure is returned as
/// [`Error::CloudflareBrowserRequest`], with the lkrequest error as its
/// source.
async fn send(
    method: &'static str,
    url: &str,
    request: RequestBuilder,
    headers: Headers,
) -> Result<Response> {
    let order = headers.iter().map(|(name, _)| *name).collect();
    let request = headers
        .iter()
        .fold(request, |request, (name, value)| {
            request.header(name, value)
        })
        .header_order(order);
    request
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .map_err(|source| {
            Error::CloudflareBrowserRequest(Box::new(RequestFailure {
                method,
                url: url.to_owned(),
                source,
            }))
        })
}

/// A browser-side request that failed: which one, and the lkrequest error as
/// its source.
#[derive(Debug, thiserror::Error)]
#[error("{method} {url}: {source}")]
struct RequestFailure {
    /// The request method.
    method: &'static str,
    /// The address requested.
    url: String,
    /// What lkrequest reported.
    source: lkrequest::error::Error,
}

/// A response with the status 0, which the reference flow reads as a failed
/// proxy.
///
/// lkrequest reports a failed proxy as an error instead, so the checks for it
/// stay only to follow the reference flow.
#[derive(Debug, thiserror::Error)]
#[error("{method} {url}: proxy error (status 0)")]
struct ProxyFailure {
    /// The request method.
    method: &'static str,
    /// The address requested.
    url: String,
}

/// The error of a request answered with the status 0.
fn proxy_error(method: &'static str, url: &str) -> Error {
    Error::CloudflareBrowserRequest(Box::new(ProxyFailure {
        method,
        url: url.to_owned(),
    }))
}

/// The body as text, decoded leniently as UTF-8 (`response.text()`).
fn text(response: &Response) -> String {
    String::from_utf8_lossy(response.bytes()).into_owned()
}

/// One response header, by name (`response.headers.get(name)`): the first of
/// repeated ones, and an empty string for a value that is not visible ASCII,
/// as lkrequest's Python binding reads it.
fn header(response: &Response, name: &str) -> Option<String> {
    response
        .headers()
        .get(name)
        .map(|value| value.to_str().unwrap_or_default().to_owned())
}

impl AsyncEzCapSolverClient {
    /// Returns the browser the Cloudflare workflows present, asking step 1 the
    /// first time.
    ///
    /// Step 1 runs once per client, clones included; later calls return the
    /// same browser until a workflow reports it retired. Fetch the page with
    /// these headers, through a session whose TLS fingerprint is that of the
    /// same Chrome version.
    ///
    /// # Errors
    ///
    /// - [`Error::Cloudflare`] when step 1 answers without a field of the
    ///   browser; nothing is kept, so the next call asks again.
    /// - Any error of the API call, as from
    ///   [`Self::sync_solve_cloudflare_task_proxyless`].
    pub async fn cloudflare_browser(&self) -> Result<CloudflareBrowser> {
        let browser = self.kept_cloudflare_browser().await?;
        Ok(CloudflareBrowser::clone(&browser))
    }

    /// The kept browser, running step 1 when there is none yet.
    ///
    /// It comes in the `Arc` it is kept in, so a run that finds it retired
    /// drops exactly the one it used.
    async fn kept_cloudflare_browser(&self) -> Result<Arc<CloudflareBrowser>> {
        self.cloudflare
            .browser
            .get_or_fetch(get_support_ua_version(self))
            .await
    }

    /// The kept Turnstile version, running step 10 when there is none yet.
    async fn kept_turnstile_version(&self) -> Result<Arc<String>> {
        self.cloudflare
            .turnstile_version
            .get_or_fetch(get_support_version(self))
            .await
    }

    /// Drops the browser a step refused, and asks step 1 for a new one at
    /// once (`self.get_support_ua_version()`).
    ///
    /// The session belongs to the caller, so the run itself is not retried:
    /// the caller builds a session for the new browser, which the next
    /// [`Self::cloudflare_browser`] returns without another step 1.
    async fn renew_cloudflare_browser(&self, retired: &Arc<CloudflareBrowser>) -> Result<()> {
        self.cloudflare.browser.discard(retired).await;
        warn!(
            user_agent = %retired.user_agent,
            "the service no longer supports the cloudflare browser; asking step 1 for a new one"
        );
        self.kept_cloudflare_browser().await.map(drop)
    }

    /// Drops the Turnstile version step 4 refused, and asks step 10 for a new
    /// one at once (`self.get_support_version()`).
    ///
    /// The run is not retried; the next one loads the widget at the new
    /// version.
    async fn renew_turnstile_version(&self, retired: &Arc<String>) -> Result<()> {
        self.cloudflare.turnstile_version.discard(retired).await;
        warn!(
            now_version = %retired,
            "the service no longer supports the Turnstile version; asking step 10 for a new one"
        );
        self.kept_turnstile_version().await.map(drop)
    }
}

/// Step 1: the browser identity the service supports
/// (`get_support_ua_version`).
async fn get_support_ua_version(client: &AsyncEzCapSolverClient) -> Result<CloudflareBrowser> {
    let ua_solution = post_to_ez(client, &CloudflareTask::ua_version()).await?;
    let browser = CloudflareBrowser {
        user_agent: required(ua_solution.user_agent, 1, "user_agent")?,
        sec_ch_ua: required(ua_solution.sec_ch_ua, 1, "sec_ch_ua")?,
        sec_ch_ua_full_version: required(
            ua_solution.sec_ch_ua_full_version,
            1,
            "sec_ch_ua_full_version",
        )?,
        sec_ch_ua_full_version_list: required(
            ua_solution.sec_ch_ua_full_version_list,
            1,
            "sec_ch_ua_full_version_list",
        )?,
        accept_language: required(ua_solution.accept_language, 1, "accept_language")?,
        sec_ch_ua_platform_version: required(
            ua_solution.sec_ch_ua_platform_version,
            1,
            "sec_ch_ua_platform_version",
        )?,
    };
    info!(
        user_agent = %browser.user_agent,
        "cloudflare step 1 named the browser to present; later runs reuse it"
    );
    Ok(browser)
}

/// Step 10: the Turnstile version the service supports
/// (`get_support_version`).
async fn get_support_version(client: &AsyncEzCapSolverClient) -> Result<String> {
    let version_solution = post_to_ez(client, &CloudflareTask::turnstile_version()).await?;
    let now_version = required(version_solution.now_version, 10, "now_version")?;
    info!(
        now_version = %now_version,
        "cloudflare step 10 named the Turnstile version; later runs reuse it"
    );
    Ok(now_version)
}

/// Runs one step and returns its answer (`post_to_ez`).
///
/// A failed step is logged with its number, because the error does not say
/// which step it came from, and then returned as it is.
async fn post_to_ez(
    client: &AsyncEzCapSolverClient,
    task: &CloudflareTask,
) -> Result<CloudflareSolution> {
    let step = task.step.as_u8();
    debug!(step, "running a cloudflare step");
    let solved = client
        .sync_solve_cloudflare_task_proxyless(task)
        .await
        .inspect_err(|error| warn!(step, %error, "cloudflare step failed"))?;
    Ok(solved.solution)
}

/// A field of a step's answer that the flow needs.
///
/// `field` is the field's name on the wire, which the error names when the
/// step left it out.
fn required<T>(value: Option<T>, step: u8, field: &str) -> Result<T> {
    value.ok_or_else(|| Error::Cloudflare(format!("step {step} returned no `{field}`")))
}

/// Whether `error` is the service refusing a step with error code `code`.
fn has_error_code(error: &Error, code: &str) -> bool {
    matches!(error, Error::EzError(error) if error.error_code.as_deref() == Some(code))
}

/// The error about a page the flow cannot read.
fn page_error(detail: &str) -> Error {
    Error::Cloudflare(format!("challenge page: {detail}"))
}

/// Whether an address a challenge page names is a path on the page's own site.
///
/// The flow appends both addresses to the site as text, so each must start
/// with a single `/`. Anything else moves the address off the site: `@host`
/// turns the site into userinfo, `.suffix` or `suffix` extends its host, and
/// `:port` changes its port. A leading `//` or `/\` would name another host to
/// any URL resolver, such as a browser's, and so would one hidden behind a tab
/// or a newline, which URL parsers drop.
fn is_site_path(address: &str) -> bool {
    address.starts_with('/')
        && !address.starts_with("//")
        && !address.starts_with("/\\")
        && !address.contains(['\t', '\n', '\r'])
}

/// Reads a challenge page into the `main_body` the steps take
/// (`scrape_5s_first_page`).
///
/// Every rule follows the reference flow, so the same pages pass and fail.
/// The page assigns its options as a JavaScript object literal, which is read
/// as the reference flow's `json5` reads it, stopping where the object ends.
/// `domain_full` is the page address; the history path is appended to its
/// origin.
fn scrape_5s_first_page(html: &str, domain_full: &str) -> Result<CloudflareMainBody> {
    if !html.contains("cf_chl_rt_tk") {
        return Err(page_error("no 5-second challenge found"));
    }
    let options_match = OPTIONS_START
        .find(html)
        .ok_or_else(|| page_error("`window._cf_chl_opt` not found"))?;
    let rest = &html[options_match.end()..];
    let script = replace_precursor_btoa(
        rest.split_once("</script>")
            .map_or(rest, |(script, _)| script),
    );
    let options_end = options::object_end(&script)
        .ok_or_else(|| page_error("`window._cf_chl_opt` is not a closed object"))?;
    let options: IndexMap<String, OptionValue> =
        json5::from_str(&script[..options_end]).map_err(|error| {
            page_error(&format!(
                "`window._cf_chl_opt` is not a static object: {error}"
            ))
        })?;
    if EXPRESSION_SUFFIX.is_match(&script[options_end..]) {
        return Err(page_error(
            "`window._cf_chl_opt` is part of an expression, not a static object",
        ));
    }
    for key in REQUIRED_OPTIONS {
        required_option(&options, key)?;
    }
    if options
        .get("mdrd")
        .is_some_and(|mdrd| !matches!(mdrd, OptionValue::String(_)))
    {
        return Err(page_error("option `mdrd` is not a string"));
    }

    // The first string literal `pattern` captures after the options object.
    // The search starts at `options_end` inside the whole script rather than
    // in a slice, so a word boundary there still sees the text before it.
    // The address must be a path on the page's own site; see `is_site_path`.
    let read_address = |pattern: &Regex, what: &str| -> Result<String> {
        let address_match = pattern
            .captures_at(&script, options_end)
            .and_then(|captures| captures.get(1))
            .ok_or_else(|| page_error(&format!("{what} not found")))?;
        let address = options::decode_string(address_match.as_str())
            .map_err(|error| page_error(&format!("{what} cannot be read: {error}")))?;
        if address.is_empty() {
            return Err(page_error(&format!("{what} is empty")));
        }
        if !is_site_path(&address) {
            return Err(page_error(&format!("{what} is not a path on the site")));
        }
        Ok(address)
    };
    let script_url = read_address(&SCRIPT_URL, "challenge script address")?;
    let history_path = read_address(&HISTORY, "history path")?;
    let token = history_path
        .split_once("cf_chl_rt_tk=")
        .map(|(_, tail)| tail.split(['&', '#']).next().unwrap_or_default());
    if token.is_none_or(str::is_empty) {
        return Err(page_error("the history path has no `cf_chl_rt_tk` token"));
    }

    // The page's scheme://host[:port], serialised the way a browser does: the
    // host IDNA-encoded, an IPv6 host in brackets, the scheme's default port
    // left out.
    let unusable = || {
        page_error(&format!(
            "the page address `{domain_full}` is not a usable URL"
        ))
    };
    let invalid = |error: String| {
        page_error(&format!(
            "the page address `{domain_full}` is not a valid URL: {error}"
        ))
    };
    let page_url = urllib::urlsplit(domain_full, "").map_err(invalid)?;
    let default_port = match page_url.scheme.as_str() {
        "http" | "ws" => 80,
        "https" | "wss" => 443,
        "ftp" => 21,
        _ => return Err(unusable()),
    };
    let hostname = page_url.hostname().ok_or_else(unusable)?;
    let mut host = urllib::idna_encode(&hostname).map_err(invalid)?;
    // Python's str.isspace() for ASCII, U+001C to U+001F included.
    if host.chars().any(|character| {
        matches!(character, '\t'..='\r' | '\x1c'..='\x1f' | ' ') || "\\%#/?".contains(character)
    }) {
        return Err(page_error(&format!(
            "the page address `{domain_full}` has an invalid host"
        )));
    }
    if host.contains(':') {
        host = format!("[{host}]");
    }
    let port = page_url.port().map_err(invalid)?;
    let port_suffix = match port {
        Some(port) if port != default_port => format!(":{port}"),
        _ => String::new(),
    };
    let origin = format!("{}://{host}{port_suffix}", page_url.scheme);

    let payload_json = options::compact(&options).map_err(|error| {
        page_error(&format!(
            "`window._cf_chl_opt` cannot be re-encoded: {error}"
        ))
    })?;
    Ok(CloudflareMainBody {
        payload: STANDARD.encode(payload_json),
        url: script_url,
        c_h: required_option(&options, "cH")?.to_owned(),
        c_upmd_tk: required_option(&options, "cUPMDTk")?.to_owned(),
        concat_history_replace_state: origin + &history_path,
    })
}

/// The value of an option the page must carry as a non-empty string.
fn required_option<'a>(options: &'a IndexMap<String, OptionValue>, key: &str) -> Result<&'a str> {
    match options.get(key) {
        Some(OptionValue::String(value)) if !value.is_empty() => Ok(value),
        _ => Err(page_error(&format!(
            "option `{key}` is missing or is not a non-empty string"
        ))),
    }
}

/// Reads the page's parameters and loads its script (`scrawl_jsd_page`).
///
/// The parameters are read by fixed markers rather than a parser, as the
/// reference flow does, so the same pages pass and fail. `main.js` answers
/// with a redirect to the script itself, which is followed when it stays on
/// the page's site. `domain` is the page's `scheme://netloc`.
async fn scrawl_jsd_page(
    session: &BrowserSession<'_>,
    page_html: &str,
    domain: &str,
    is_precursor: bool,
) -> Result<CloudflareJsdPage> {
    let missing = || page_error("JSD page: the `__CF$cv$params` assignment is missing");
    let r_missing = || page_error("JSD page: `r` is missing or empty");
    let t_unquoted = || page_error("JSD page: `t` must be a quoted string");
    let (_, params_source) = page_html
        .split_once("window.__CF$cv$params={")
        .ok_or_else(missing)?;
    let (params_object, _) = params_source.split_once('}').ok_or_else(missing)?;
    let (params_r, _) = params_object
        .strip_prefix("r:'")
        .and_then(|rest| rest.split_once('\''))
        .ok_or_else(r_missing)?;
    if params_r.is_empty() {
        return Err(r_missing());
    }
    let params_t = match params_object.split_once(",t:") {
        None => "",
        Some((_, t_source)) => {
            t_source
                .strip_prefix('\'')
                .and_then(|quoted| quoted.split_once('\''))
                .ok_or_else(t_unquoted)?
                .0
        }
    };
    let params_api = params_object.contains(",api:");

    let script_kind = if is_precursor { "precursor" } else { "jsd" };
    let mut main_js_url = urllib::urljoin(
        domain,
        &format!("/cdn-cgi/challenge-platform/scripts/{script_kind}/main.js"),
    )
    .map_err(|error| Error::Cloudflare(format!("the {script_kind} script address: {error}")))?;
    main_js_url.push('?');
    main_js_url.push_str(&urllib::urlencode(&[("ray", params_r)]));
    let identity = &session.identity;
    let headers = headers! {
        "sec-ch-ua-platform": "\"Windows\"",
        "user-agent": identity.user_agent,
        "sec-ch-ua": identity.sec_ch_ua,
        "sec-ch-ua-mobile": "?0",
        "accept": "*/*",
        "sec-fetch-site": "same-origin",
        "sec-fetch-mode": "no-cors",
        "sec-fetch-dest": "script",
        "accept-encoding": "gzip, deflate, br, zstd",
        "accept-language": identity.accept_language,
    };

    // Loads one of the two scripts with `headers`. A status of 0 means the
    // proxy failed, which ends the run.
    let get_script_response = async |request_url: &str| -> Result<Response> {
        let script_response = session.get(request_url, headers.clone()).await?;
        if script_response.status().as_u16() == 0 {
            debug!(url = %request_url, body = %text(&script_response), "the proxy failed");
            return Err(proxy_error("GET", request_url));
        }
        Ok(script_response)
    };

    let response = get_script_response(&main_js_url).await?;
    if response.status().as_u16() != 302 {
        return Err(Error::Cloudflare(format!(
            "the {script_kind} script answered {} instead of a redirect",
            response.status().as_u16()
        )));
    }

    let location = header(&response, "location")
        .filter(|location| !location.is_empty())
        .ok_or_else(|| {
            Error::Cloudflare(format!("the {script_kind} script redirect has no location"))
        })?;
    let redirect_url = urllib::urljoin(&main_js_url, &location).map_err(|error| {
        Error::Cloudflare(format!(
            "the {script_kind} script redirect `{location}` is not a valid URL: {error}"
        ))
    })?;
    // Follow only a redirect that stays on the page's site: one anywhere else
    // could aim the session at any host, internal ones included, and hand what
    // answers to step 11. Comparing text needs no second URL parser to agree
    // with lkrequest's: whatever authority a parser reads, it ends no later
    // than the slash after `domain`, which both addresses share.
    if !redirect_url.starts_with(&format!("{domain}/")) {
        return Err(Error::Cloudflare(format!(
            "the {script_kind} script redirects off the site's origin"
        )));
    }
    let redirected_response = get_script_response(&redirect_url).await?;
    Ok(CloudflareJsdPage {
        params_r: params_r.to_owned(),
        params_t: params_t.to_owned(),
        params_api,
        script_text: STANDARD.encode(text(&redirected_response)),
    })
}

/// The per-load segment of a Turnstile page address
/// (`GenTurnstileRandomValue`): five characters drawn from `[a-z0-9]`.
fn gen_turnstile_random_value() -> String {
    let alphabet = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let mut bits = random_bits();
    (0..5)
        .map(|_| {
            let index = (bits % alphabet.len() as u64) as usize;
            bits /= alphabet.len() as u64;
            char::from(alphabet[index])
        })
        .collect()
}

/// Python's `random.randint(low, high)`: an integer from `low` to `high`,
/// both included.
fn randint(low: u64, high: u64) -> u64 {
    low + random_bits() % (high - low + 1)
}

/// 64 random bits.
///
/// They come from a freshly keyed SipHash, which the standard library seeds
/// randomly, so no random-number crate is needed for the few draws a run
/// makes.
fn random_bits() -> u64 {
    RandomState::new().build_hasher().finish()
}

/// Gives an address `/` as its path when it has none (`fix_url_path`).
///
/// `https://example.com` becomes `https://example.com/`, and
/// `https://example.com?a=1` becomes `https://example.com/?a=1`.
fn fix_url_path(url: &str) -> String {
    let Some(protocol_end) = url.find("://") else {
        return url.to_owned();
    };
    let authority_start = protocol_end + 3;
    // The authority ends at the first "/", "?" or "#" after it, or with the
    // address.
    let authority_end = url[authority_start..]
        .find(['/', '?', '#'])
        .map_or(url.len(), |position| authority_start + position);
    if authority_end > authority_start && !url[authority_end..].starts_with('/') {
        return format!("{}/{}", &url[..authority_end], &url[authority_end..]);
    }
    url.to_owned()
}

impl AsyncEzCapSolverClient {
    /// Clears the Cloudflare challenge on a page you fetched, through your
    /// session.
    ///
    /// Prepare the session and the page first:
    ///
    /// 1. [`Self::cloudflare_browser`] names the browser to present.
    /// 2. Build `session` from your own lkrequest client, with the TLS
    ///    fingerprint of that browser's Chrome version, through your proxy and
    ///    with redirects off ([`RedirectPolicy::None`]): the flows read some of
    ///    them themselves.
    /// 3. Fetch the page through `session`, sending that browser's headers.
    ///
    /// A page without a challenge returns [`CloudflareOutcome::NotTriggered`]
    /// at once. A challenge page runs steps 2 to 9, fetching and posting what
    /// each step names, then submits the final form back to the page; when
    /// the page answers that with a precursor challenge, the steps run once
    /// more on it. A JSD or precursor challenge loads its script, runs step 11
    /// and posts what it returns. Every request goes through `session`, so the
    /// cookies Cloudflare issues land in it: keep using it for the site.
    ///
    /// Every step is a `CloudFlareTaskProxyless` task on the synchronous
    /// endpoint, so a run costs 7 or 8 tasks for a challenge page (step 7
    /// runs only when Cloudflare asks for a click), 4 when the page embeds no
    /// Turnstile, twice that for a precursor challenge, or 1 for a JSD
    /// challenge. Step 2 or 11 answering `Cloudflare_UA_NOT_SUPPORTED` means
    /// the service has retired the browser: step 1 is asked for a new one at
    /// once, the error is returned, and [`Self::cloudflare_browser`] returns
    /// the new browser. Build a session for it, fetch the page again and call
    /// this again.
    ///
    /// # Errors
    ///
    /// - [`Error::Cloudflare`] when the flow cannot go on: an unusable
    ///   `website_url`, a page or a step answer missing what the next step
    ///   needs, a page or script redirect pointing off the site, or a
    ///   submission Cloudflare did not accept.
    /// - [`Error::CloudflareBrowserRequest`] when a request through `session`
    ///   fails.
    /// - Any error of the API calls, as from
    ///   [`Self::sync_solve_cloudflare_task_proxyless`]; a retired browser
    ///   comes back as [`Error::EzError`] with code
    ///   `Cloudflare_UA_NOT_SUPPORTED`.
    ///
    /// [`RedirectPolicy::None`]: lkrequest::RedirectPolicy::None
    pub async fn solve_cloudflare_challenge(
        &self,
        session: &Session,
        website_url: &str,
        html: &str,
    ) -> Result<CloudflareOutcome> {
        let domain_full = fix_url_path(website_url);
        let website_parts = urllib::urlsplit(&domain_full, "").map_err(|error| {
            Error::Cloudflare(format!(
                "website_url `{website_url}` is not a valid URL: {error}"
            ))
        })?;
        let domain = format!("{}://{}", website_parts.scheme, website_parts.netloc);

        if !html.contains("cf_chl_rt_tk") && !html.contains("__CF$cv$params=") {
            info!("cloudflare did not challenge the page");
            return Ok(CloudflareOutcome::NotTriggered);
        }
        let browser = BrowserSession {
            session,
            identity: self.kept_cloudflare_browser().await?,
        };
        let clearance = if html.contains("cf_chl_rt_tk") {
            solve_normal_challenge(self, &browser, html, &domain_full, &domain).await?
        } else {
            solve_jsd(self, &browser, html, &domain_full, &domain).await?
        };
        info!(
            cookies = clearance.cookies.len(),
            "cloudflare challenge passed"
        );
        Ok(CloudflareOutcome::Passed(clearance))
    }
}

/// Clears a JSD or precursor page (`solve_jsd`).
///
/// In order:
///
/// 1. Read `window.__CF$cv$params` from the page and load its script
///    (`scrawl_jsd_page`).
/// 2. Step 11 reads the script and returns the submission and where to post
///    it.
/// 3. Post the submission. A 200 means the session now holds the clearance
///    cookies.
///
/// When step 11 refuses the browser, step 1 is asked for a new one before the
/// error is returned, as the reference flow does.
async fn solve_jsd(
    client: &AsyncEzCapSolverClient,
    session: &BrowserSession<'_>,
    page: &str,
    domain_full: &str,
    domain: &str,
) -> Result<CloudflareClearance> {
    let is_precursor = page.contains("/scripts/precursor");
    let jsd_page = scrawl_jsd_page(session, page, domain, is_precursor).await?;

    let jsd_solution = match post_to_ez(
        client,
        &CloudflareTask::builder()
            .step(CloudflareStep::JSD)
            .sec_ch_ua_full_version(&session.identity.sec_ch_ua_full_version)
            .jsd_page(jsd_page)
            .website_url(domain_full)
            .is_precursor(is_precursor)
            .build(),
    )
    .await
    {
        Err(error) if has_error_code(&error, "Cloudflare_UA_NOT_SUPPORTED") => {
            client.renew_cloudflare_browser(&session.identity).await?;
            return Err(error);
        }
        jsd_solution => jsd_solution?,
    };

    let jsd_payload = JsdPayloadResponse {
        finally_url: required(jsd_solution.finally_url, 11, "finally_url")?,
        encode_payload: required(jsd_solution.encode_payload, 11, "encodePayload")?,
    };
    let identity = &session.identity;
    let headers = headers! {
        "sec-ch-ua-platform": "\"Windows\"",
        "user-agent": identity.user_agent,
        "sec-ch-ua": identity.sec_ch_ua,
        "content-type": "text/plain;charset=UTF-8",
        "sec-ch-ua-mobile": "?0",
        "accept": "*/*",
        "origin": domain,
        "sec-fetch-site": "same-origin",
        "sec-fetch-mode": "cors",
        "sec-fetch-dest": "empty",
        "accept-encoding": "gzip, deflate, br, zstd",
        "accept-language": identity.accept_language,
        "priority": "u=1, i",
    };
    let response = session
        .post(
            &jsd_payload.finally_url,
            headers,
            jsd_payload.encode_payload.into_bytes(),
        )
        .await?;
    if response.status().as_u16() != 200 {
        let kind = if is_precursor { "precursor" } else { "jsd" };
        return Err(Error::Cloudflare(format!(
            "the {kind} submission was rejected with status {}",
            response.status().as_u16()
        )));
    }

    Ok(CloudflareClearance {
        cookies: session.cookies(domain_full),
        body: String::new(),
        browser: CloudflareBrowser::clone(identity),
    })
}

/// Loads the challenge script and returns it as base64 (`get_5s_script`).
async fn get_5s_script(
    session: &BrowserSession<'_>,
    script_url: &str,
    referer: &str,
) -> Result<String> {
    let identity = &session.identity;
    let headers = headers! {
        "sec-ch-ua-full-version-list": identity.sec_ch_ua_full_version_list,
        "sec-ch-ua-platform": "\"Windows\"",
        "sec-ch-ua": identity.sec_ch_ua,
        "sec-ch-ua-bitness": "\"64\"",
        "sec-ch-ua-model": "\"\"",
        "sec-ch-ua-mobile": "?0",
        "sec-ch-ua-arch": "\"x86\"",
        "sec-ch-ua-full-version": identity.sec_ch_ua_full_version,
        "user-agent": identity.user_agent,
        "sec-ch-ua-platform-version": identity.sec_ch_ua_platform_version,
        "accept": "*/*",
        "sec-fetch-site": "same-origin",
        "sec-fetch-mode": "no-cors",
        "sec-fetch-dest": "script",
        "referer": referer,
        "accept-encoding": "gzip, deflate, br, zstd",
        "accept-language": identity.accept_language,
    };

    let first_script_response = session.get(script_url, headers).await?;
    Ok(STANDARD.encode(text(&first_script_response)))
}

/// Decodes the base64 of a payload a step returned, as Python's
/// `base64.b64decode(..., validate=True)` does: standard alphabet, exact
/// padding, nothing else in it. Like Python, it does not check the unused
/// bits of the last character.
const PAYLOAD_BASE64: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    GeneralPurposeConfig::new().with_decode_allow_trailing_bits(true),
);

/// Posts step 2's payload and returns the reply (`get_5s_first_flow`).
async fn get_5s_first_flow(
    session: &BrowserSession<'_>,
    first_flow_url: &str,
    encode_payload: &str,
    c_h: &str,
    domain: &str,
    domain_full: &str,
) -> Result<String> {
    // The service returns standard base64; the post carries the bytes it
    // stands for, and content-length counts those bytes.
    let first_flow_request_body = PAYLOAD_BASE64.decode(encode_payload).map_err(|error| {
        Error::Cloudflare(format!("the first flow payload is not base64: {error}"))
    })?;
    let identity = &session.identity;
    let headers = headers! {
        "content-length": first_flow_request_body.len(),
        "sec-ch-ua-full-version-list": identity.sec_ch_ua_full_version_list,
        "sec-ch-ua-platform": "\"Windows\"",
        "sec-ch-ua": identity.sec_ch_ua,
        "sec-ch-ua-bitness": "\"64\"",
        "cf-chl-ra": "0",
        "sec-ch-ua-mobile": "?0",
        "sec-ch-ua-model": "\"\"",
        "sec-ch-ua-arch": "\"x86\"",
        "sec-ch-ua-full-version": identity.sec_ch_ua_full_version,
        "user-agent": identity.user_agent,
        "content-type": "application/octet-stream",
        "cf-chl": c_h,
        "sec-ch-ua-platform-version": identity.sec_ch_ua_platform_version,
        "accept": "*/*",
        "origin": domain,
        "sec-fetch-site": "same-origin",
        "sec-fetch-mode": "cors",
        "sec-fetch-dest": "empty",
        "referer": domain_full,
        "accept-encoding": "gzip, deflate, br, zstd",
        "accept-language": identity.accept_language,
        // Where the jar's cookies go: lkrequest merges them into this
        // explicit, empty Cookie header.
        "cookie": "",
        "priority": "u=1, i",
    };

    let first_flow_response = session
        .post(first_flow_url, headers, first_flow_request_body)
        .await?;
    Ok(text(&first_flow_response))
}

/// Loads a Turnstile page and returns it as base64 (`get_turnstile_page`).
async fn get_turnstile_page(
    session: &BrowserSession<'_>,
    turn_page_url: &str,
    referer: &str,
) -> Result<String> {
    let identity = &session.identity;
    let headers = headers! {
        "sec-ch-ua": identity.sec_ch_ua,
        "sec-ch-ua-mobile": "?0",
        "sec-ch-ua-platform": "\"Windows\"",
        "upgrade-insecure-requests": "1",
        "user-agent": identity.user_agent,
        "accept": "text/html,application/xhtml+xml,application/xml;q=0.9,image/jxl,image/avif,image/webp,image/apng,*/*;q=0.8,application/signed-exchange;v=b3;q=0.7",
        "sec-fetch-site": "cross-site",
        "sec-fetch-mode": "navigate",
        "sec-fetch-user": "?1",
        "sec-fetch-dest": "iframe",
        "sec-fetch-storage-access": "active",
        "referer": referer,
        "accept-encoding": "gzip, deflate, br, zstd",
        "accept-language": identity.accept_language,
        "priority": "u=0, i",
    };

    let turnstile_page_response = session.get(turn_page_url, headers).await?;
    Ok(STANDARD.encode(text(&turnstile_page_response)))
}

/// Posts step 4's payload and returns the reply (`get_turnstile_first_flow`).
async fn get_turnstile_first_flow(
    session: &BrowserSession<'_>,
    second_flow_url: &str,
    encode_payload: &str,
    turnstile_ch: &str,
    refer: &str,
) -> Result<String> {
    // It goes out as the bytes its base64 stands for, as the 5-second first
    // one does.
    let turnstile_flow_request_body = PAYLOAD_BASE64.decode(encode_payload).map_err(|error| {
        Error::Cloudflare(format!(
            "the Turnstile first flow payload is not base64: {error}"
        ))
    })?;
    let identity = &session.identity;
    let headers = headers! {
        "content-length": turnstile_flow_request_body.len(),
        "sec-ch-ua-platform": "\"Windows\"",
        "user-agent": identity.user_agent,
        "sec-ch-ua": identity.sec_ch_ua,
        "content-type": "application/octet-stream",
        "cf-chl": turnstile_ch,
        "cf-chl-ra": "0",
        "sec-ch-ua-mobile": "?0",
        "accept": "*/*",
        "origin": "https://challenges.cloudflare.com",
        "sec-fetch-site": "same-origin",
        "sec-fetch-mode": "cors",
        "sec-fetch-dest": "empty",
        "sec-fetch-storage-access": "active",
        "referer": refer,
        "accept-encoding": "gzip, deflate, br, zstd",
        "accept-language": identity.accept_language,
        "cookie": "",
        "priority": "u=1, i",
    };

    let turnstile_flow_response = session
        .post(second_flow_url, headers, turnstile_flow_request_body)
        .await?;
    Ok(text(&turnstile_flow_response))
}

/// Probes `status_url` and returns its `cf-chl-request-receipt` header
/// (`get_status`).
///
/// The header is empty when absent. A failed request, or a status of 0 (the
/// proxy failed), is sent once more; a second one ends the run.
async fn get_status(session: &BrowserSession<'_>, status_url: &str) -> Result<String> {
    let identity = &session.identity;
    let headers = headers! {
        "cache-control": "max-age=0",
        "user-agent": identity.user_agent,
        "accept": "*/*",
        "sec-fetch-site": "same-origin",
        "sec-fetch-mode": "cors",
        "sec-fetch-dest": "empty",
        "accept-encoding": "gzip, deflate, br, zstd",
        "accept-language": identity.accept_language,
        "priority": "u=1, i",
    };

    for attempt in 0..2 {
        let status_response = match session.get(status_url, headers.clone()).await {
            Ok(status_response) => status_response,
            Err(error) if attempt == 0 => {
                debug!(%error, "retrying a failed cloudflare probe");
                continue;
            }
            Err(error) => return Err(error),
        };
        if status_response.status().as_u16() == 0 {
            debug!(body = %text(&status_response), "the status probe answered status 0");
            continue;
        }
        return Ok(header(&status_response, "cf-chl-request-receipt").unwrap_or_default());
    }
    // Both attempts answered status 0.
    Err(proxy_error("GET", status_url))
}

/// Fetches the probe image, and reads its `Server-Timing` `desc` (`get_png`).
///
/// A failed request is sent once more; a status of 0 is not checked. An empty
/// body, or one that is not a PNG, ends the run.
async fn get_png(
    session: &BrowserSession<'_>,
    png_url: &str,
    referer: &str,
) -> Result<PngResponse> {
    let identity = &session.identity;
    let headers = headers! {
        "sec-ch-ua-platform": "\"Windows\"",
        "user-agent": identity.user_agent,
        "sec-ch-ua": identity.sec_ch_ua,
        "sec-ch-ua-mobile": "?0",
        "accept": "image/jxl,image/avif,image/webp,image/apng,image/svg+xml,image/*,*/*;q=0.8",
        "sec-fetch-site": "same-origin",
        "sec-fetch-mode": "no-cors",
        "sec-fetch-dest": "image",
        "sec-fetch-storage-access": "active",
        "referer": referer,
        "accept-encoding": "gzip, deflate, br, zstd",
        "accept-language": identity.accept_language,
        "priority": "i",
    };

    let mut attempt = 0;
    let png_response = loop {
        match session.get(png_url, headers.clone()).await {
            Ok(png_response) => break png_response,
            Err(error) if attempt == 0 => {
                debug!(%error, "retrying a failed cloudflare probe");
                attempt += 1;
            }
            Err(error) => return Err(error),
        }
    };

    let png_bytes = png_response.bytes();
    if png_bytes.is_empty() {
        return Err(Error::Cloudflare("the probe image is empty".to_owned()));
    }
    let content_type = header(&png_response, "content-type").unwrap_or_default();
    let png_content_type = content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    if png_content_type != "image/png" {
        return Err(Error::Cloudflare(format!(
            "the probe image is `{png_content_type}`, not a PNG"
        )));
    }

    let server_timing = header(&png_response, "server-timing").unwrap_or_default();
    let server_timing_desc = SERVER_TIMING_DESC
        .captures(&server_timing)
        .and_then(|captures| captures.get(1))
        .map_or("", |desc| desc.as_str())
        .to_owned();
    Ok(PngResponse {
        png_base64: STANDARD.encode(png_bytes),
        server_timing_desc,
    })
}

// get_iframe_token is not ported: the reference flow never calls it.

/// Probes `token_url` and returns its `cf-chl-peek` header (`get_ok_token`).
///
/// A failed request or a missing header gives an empty string, and the flow
/// goes on without it.
async fn get_ok_token(session: &BrowserSession<'_>, token_url: &str) -> String {
    let identity = &session.identity;
    let headers = headers! {
        "pragma": "no-cache",
        "cache-control": "no-cache",
        "sec-ch-ua-platform": "\"Windows\"",
        "user-agent": identity.user_agent,
        "sec-ch-ua": identity.sec_ch_ua,
        "sec-ch-ua-mobile": "?0",
        "accept": "*/*",
        "origin": "https://challenges.cloudflare.com",
        "sec-fetch-site": "same-site",
        "sec-fetch-mode": "cors",
        "sec-fetch-dest": "empty",
        "accept-encoding": "gzip, deflate, br, zstd",
        "accept-language": identity.accept_language,
        "priority": "u=1, i",
    };
    let token_response = match session.get(token_url, headers).await {
        Ok(token_response) => token_response,
        Err(error) => {
            debug!(%error, "the token probe failed, going on without its token");
            return String::new();
        }
    };

    match header(&token_response, "cf-chl-peek") {
        Some(peek_token) => peek_token.trim().to_owned(),
        None => {
            debug!(
                status = token_response.status().as_u16(),
                "the token probe has no cf-chl-peek header"
            );
            String::new()
        }
    }
}

/// Posts step 6's payload and returns the reply (`post_big_array_payload`).
///
/// Unlike the other Turnstile posts, this one carries no Cookie header, as in
/// the reference flow.
async fn post_big_array_payload(
    session: &BrowserSession<'_>,
    big_array_url: &str,
    encode_payload: &str,
    turnstile_ch: &str,
    referer: &str,
) -> Result<String> {
    // Base64 is only how the service hands it over; the post carries the
    // bytes.
    let big_array_request_body = PAYLOAD_BASE64.decode(encode_payload).map_err(|error| {
        Error::Cloudflare(format!("the big-array payload is not base64: {error}"))
    })?;
    let identity = &session.identity;
    let headers = headers! {
        "content-length": big_array_request_body.len(),
        "sec-ch-ua-platform": "\"Windows\"",
        "user-agent": identity.user_agent,
        "sec-ch-ua": identity.sec_ch_ua,
        "content-type": "application/octet-stream",
        "cf-chl": turnstile_ch,
        "cf-chl-ra": "0",
        "sec-ch-ua-mobile": "?0",
        "accept": "*/*",
        "origin": "https://challenges.cloudflare.com",
        "sec-fetch-site": "same-origin",
        "sec-fetch-mode": "cors",
        "sec-fetch-dest": "empty",
        "sec-fetch-storage-access": "active",
        "referer": referer,
        "accept-encoding": "gzip, deflate, br, zstd",
        "accept-language": identity.accept_language,
        "priority": "u=1, i",
    };

    let big_array_response = session
        .post(big_array_url, headers, big_array_request_body)
        .await?;
    Ok(text(&big_array_response))
}

/// Posts step 7's payload and returns the reply (`post_click_array_payload`).
async fn post_click_array_payload(
    session: &BrowserSession<'_>,
    click_array_url: &str,
    click_encode_payload: &str,
    turnstile_ch: &str,
    referer: &str,
) -> Result<String> {
    // Step 7 has already encoded it; the post carries the bytes, not the
    // base64 text.
    let click_array_request_body = PAYLOAD_BASE64
        .decode(click_encode_payload)
        .map_err(|error| Error::Cloudflare(format!("the click payload is not base64: {error}")))?;
    let identity = &session.identity;
    let headers = headers! {
        "content-length": click_array_request_body.len(),
        "sec-ch-ua-platform": "\"Windows\"",
        "user-agent": identity.user_agent,
        "sec-ch-ua": identity.sec_ch_ua,
        "content-type": "application/octet-stream",
        "cf-chl": turnstile_ch,
        "cf-chl-ra": "0",
        "sec-ch-ua-mobile": "?0",
        "accept": "*/*",
        "origin": "https://challenges.cloudflare.com",
        "sec-fetch-site": "same-origin",
        "sec-fetch-mode": "cors",
        "sec-fetch-dest": "empty",
        "sec-fetch-storage-access": "active",
        "referer": referer,
        "accept-encoding": "gzip, deflate, br, zstd",
        "accept-language": identity.accept_language,
        "cookie": "",
        "priority": "u=1, i",
    };

    let click_array_response = session
        .post(click_array_url, headers, click_array_request_body)
        .await?;
    Ok(text(&click_array_response))
}

/// Posts step 8's payload and returns the reply (`post_small_array_payload`).
async fn post_small_array_payload(
    session: &BrowserSession<'_>,
    first_flow_url: &str,
    small_encode_payload: &str,
    c_h: &str,
    domain: &str,
    domain_full: &str,
) -> Result<String> {
    // Step 8 has put the final token in and encoded it; the post carries the
    // bytes.
    let small_array_request_body =
        PAYLOAD_BASE64
            .decode(small_encode_payload)
            .map_err(|error| {
                Error::Cloudflare(format!("the small-array payload is not base64: {error}"))
            })?;
    let identity = &session.identity;
    let headers = headers! {
        "content-length": small_array_request_body.len(),
        "sec-ch-ua-full-version-list": identity.sec_ch_ua_full_version_list,
        "sec-ch-ua-platform": "\"Windows\"",
        "sec-ch-ua": identity.sec_ch_ua,
        "sec-ch-ua-bitness": "\"64\"",
        "cf-chl-ra": "0",
        "sec-ch-ua-mobile": "?0",
        "sec-ch-ua-model": "\"\"",
        "sec-ch-ua-arch": "\"x86\"",
        "sec-ch-ua-full-version": identity.sec_ch_ua_full_version,
        "user-agent": identity.user_agent,
        "content-type": "application/octet-stream",
        "cf-chl": c_h,
        "sec-ch-ua-platform-version": identity.sec_ch_ua_platform_version,
        "accept": "*/*",
        "origin": domain,
        "sec-fetch-site": "same-origin",
        "sec-fetch-mode": "cors",
        "sec-fetch-dest": "empty",
        "referer": domain_full,
        "accept-encoding": "gzip, deflate, br, zstd",
        "accept-language": identity.accept_language,
        "cookie": "",
        "priority": "u=1, i",
    };

    let small_array_response = session
        .post(first_flow_url, headers, small_array_request_body)
        .await?;
    Ok(text(&small_array_response))
}

/// What the final form brought back (`send_hash`): the session's cookies for
/// the page, or `None` when the page answered with a precursor challenge, and
/// the response body.
type HashResult = (Option<BTreeMap<String, String>>, String);

/// Posts the final form back to the page (`send_hash`).
///
/// The form goes as a document navigation, with the challenge token of
/// `cUPMDTk` in its referer. Returns the session's cookies for the page and
/// the response body: for a redirect, its headers as a JSON object; for a body
/// that is still zstd, the text it decompresses to. When the page answers with
/// a precursor challenge, the cookies are `None` and the body is that
/// challenge page, for one more round.
async fn send_hash(
    session: &BrowserSession<'_>,
    domain_full: &str,
    send_data: &str,
    domain: &str,
    c_upmd_tk: &str,
) -> Result<HashResult> {
    let challenge_token = CHALLENGE_TOKEN
        .find(c_upmd_tk)
        .ok_or_else(|| page_error("`cUPMDTk` holds no challenge token"))?
        .as_str();
    if challenge_token == "__cf_chl_tk=" {
        return Err(page_error("the challenge token in `cUPMDTk` is empty"));
    }

    let mut referer_parts = urllib::urlsplit(domain_full, "").map_err(|error| {
        Error::Cloudflare(format!(
            "the page address `{domain_full}` is not a valid URL: {error}"
        ))
    })?;
    if referer_parts.path.is_empty() {
        referer_parts.path = "/".to_owned();
    }
    referer_parts.fragment.clear();
    let mut referer = referer_parts.geturl();
    // Joined with "&" once the address holds a "=", and with "?" otherwise.
    referer.push(if referer.contains('=') { '&' } else { '?' });
    referer.push_str(challenge_token);

    let identity = &session.identity;
    let hash_request_body = send_data.as_bytes().to_vec();
    let headers = headers! {
        "content-length": hash_request_body.len(),
        "cache-control": "max-age=0",
        "sec-ch-ua": identity.sec_ch_ua,
        "sec-ch-ua-mobile": "?0",
        "sec-ch-ua-full-version": identity.sec_ch_ua_full_version,
        "sec-ch-ua-arch": "\"x86\"",
        "sec-ch-ua-platform": "\"Windows\"",
        "sec-ch-ua-platform-version": identity.sec_ch_ua_platform_version,
        "sec-ch-ua-model": "\"\"",
        "sec-ch-ua-bitness": "\"64\"",
        "sec-ch-ua-full-version-list": identity.sec_ch_ua_full_version_list,
        "origin": domain,
        "content-type": "application/x-www-form-urlencoded",
        "upgrade-insecure-requests": "1",
        "user-agent": identity.user_agent,
        "accept": "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,image/apng,*/*;q=0.8,application/signed-exchange;v=b3;q=0.7",
        "sec-fetch-site": "same-origin",
        "sec-fetch-mode": "navigate",
        "sec-fetch-user": "?1",
        "sec-fetch-dest": "document",
        "referer": referer,
        "accept-encoding": "gzip, deflate, br, zstd",
        "accept-language": identity.accept_language,
        "cookie": "",
        "priority": "u=0, i",
    };

    let hash_response = session
        .post(domain_full, headers, hash_request_body)
        .await?;

    if hash_response.status().as_u16() == 403 {
        let hash_response_text = text(&hash_response);
        // The challenge page came back: the form was not accepted.
        if hash_response_text.contains("Just a moment...") {
            if hash_response_text.contains("precursor_interstitial") {
                return Ok((None, hash_response_text));
            }
            return Err(Error::Cloudflare(
                "the 5-second challenge was not cleared: the submission came back as the challenge page"
                    .to_owned(),
            ));
        }
    }

    let response_body = if hash_response.status().as_u16() == 302 {
        headers_json(&hash_response)
    } else {
        // lkrequest has already decompressed a body that Content-Encoding
        // declares, so this only decodes one the server compressed with zstd
        // without saying so. Any other body is not zstd, and is read as text.
        match read_zstd_frames(hash_response.bytes()) {
            Err(_) => text(&hash_response),
            Ok(decoded_hash_body) if decoded_hash_body.is_empty() => text(&hash_response),
            Ok(decoded_hash_body) => String::from_utf8(decoded_hash_body).map_err(|error| {
                Error::Cloudflare(format!(
                    "the response to the final form is zstd, but not UTF-8: {error}"
                ))
            })?,
        }
    };

    Ok((Some(session.cookies(domain_full)), response_body))
}

/// The response headers as the reference flow writes them:
/// `json.dumps(response.headers.to_dict(), ensure_ascii=False, separators=(",", ":"))`.
///
/// lkrequest's `to_dict()` names each header once, in lowercase and in the
/// order it first appears, with its last value; a value that is not visible
/// ASCII reads as an empty string.
fn headers_json(response: &Response) -> String {
    let mut headers = IndexMap::new();
    for (name, value) in response.headers() {
        headers.insert(name.as_str(), value.to_str().unwrap_or_default());
    }
    // A map of strings always serializes.
    serde_json::to_string(&headers).unwrap_or_default()
}

/// The body decompressed as the reference flow's
/// `zstandard.ZstdDecompressor().stream_reader(body, read_across_frames=True).read()`
/// does it.
///
/// Frames are decoded one after another. Data that is not zstd fails, and a
/// body that ends inside a frame gives what was decoded up to there.
fn read_zstd_frames(body: &[u8]) -> io::Result<Vec<u8>> {
    let mut decoder = Decoder::new()?;
    let mut input = InBuffer::around(body);
    let mut decoded = Vec::new();
    let mut chunk = vec![0_u8; 128 * 1024];
    loop {
        let mut output = OutBuffer::around(chunk.as_mut_slice());
        decoder.run(&mut input, &mut output)?;
        let written = output.pos();
        decoded.extend_from_slice(&chunk[..written]);
        if input.pos() == body.len() && written < chunk.len() {
            return Ok(decoded);
        }
    }
}

/// Clears a challenge page (`solve_normal_challenge`).
///
/// A round, in order:
///
/// 1. Read `window._cf_chl_opt` and the addresses the page holds
///    (`scrape_5s_first_page`).
/// 2. Load the challenge script; step 2 reads it (`get_5s_script`).
/// 3. Post step 2's payload; step 3 reads the reply (`get_5s_first_flow`).
///    When step 3 names no Turnstile page, step 8 runs on its own. When it
///    names one, steps 4 to 8 work through it as for a standalone Turnstile,
///    with waits before steps 7 and 8 that count from the start of the round.
/// 4. Post step 8's payload; step 9 reads the reply and builds the final form
///    (`post_small_array_payload`).
/// 5. Post the form back to the page (`send_hash`). The session then holds
///    the clearance cookies, unless the page answers with a precursor
///    challenge: then a second round runs on that page, and a second
///    precursor challenge ends the run.
///
/// When step 2 refuses the browser, step 1 is asked for a new one before the
/// error is returned, as the reference flow does.
async fn solve_normal_challenge(
    client: &AsyncEzCapSolverClient,
    session: &BrowserSession<'_>,
    page: &str,
    domain_full: &str,
    domain: &str,
) -> Result<CloudflareClearance> {
    let mut current_page = page.to_owned();
    for challenge_round in 0..2 {
        let total_started = Instant::now();
        let main_body = scrape_5s_first_page(&current_page, domain_full)?;
        let script_url = format!("{domain}{}", main_body.url);

        let first_script_text = get_5s_script(
            session,
            &script_url,
            &main_body.concat_history_replace_state,
        )
        .await?;
        let script_5s_solution = match post_to_ez(
            client,
            &CloudflareTask::builder()
                .step(CloudflareStep::FIRST_SCRIPT)
                .sec_ch_ua_full_version(&session.identity.sec_ch_ua_full_version)
                .website_url(domain_full)
                .first_script_text(first_script_text)
                .main_body(main_body.clone())
                .build(),
        )
        .await
        {
            Err(error) if has_error_code(&error, "Cloudflare_UA_NOT_SUPPORTED") => {
                client.renew_cloudflare_browser(&session.identity).await?;
                return Err(error);
            }
            script_5s_solution => script_5s_solution?,
        };

        let script_5s = FirstScriptResponse {
            payload: required(script_5s_solution.payload, 2, "payload")?,
            first_flow_url: required(script_5s_solution.first_flow_url, 2, "first_flow_url")?,
            encode_payload: required(script_5s_solution.encode_payload, 2, "encodePayload")?,
        };

        let first_flow_5s = get_5s_first_flow(
            session,
            &script_5s.first_flow_url,
            &script_5s.encode_payload,
            &main_body.c_h,
            domain,
            domain_full,
        )
        .await?;

        let first_flow_solution = post_to_ez(
            client,
            &CloudflareTask::builder()
                .step(CloudflareStep::FIRST_FLOW)
                .first_flow_5s(first_flow_5s)
                .website_url(domain_full)
                .script_5s_payload(script_5s.payload.clone())
                .script_5s_first_flow_url(&script_5s.first_flow_url)
                .main_body(main_body.clone())
                .build(),
        )
        .await?;

        let first_flow_data_5s = FirstFlowResponse {
            payload: required(first_flow_solution.payload, 3, "payload")?,
            turn_page_url: required(first_flow_solution.turn_page_url, 3, "turnPageUrl")?,
        };

        let small_encode_payload = if first_flow_data_5s.turn_page_url.is_empty() {
            // The page embeds no Turnstile: step 8 runs on what steps 2 and 3
            // returned.
            let small_encode_payload_solution = post_to_ez(
                client,
                &CloudflareTask::builder()
                    .step(CloudflareStep::SMALL_FLOW)
                    .first_flow_data_5s_payload(first_flow_data_5s.payload.clone())
                    .script_5s_payload(script_5s.payload.clone())
                    .build(),
            )
            .await?;
            required(
                small_encode_payload_solution.encode_payload,
                8,
                "encodePayload",
            )?
        } else {
            let turnstile_page =
                get_turnstile_page(session, &first_flow_data_5s.turn_page_url, domain_full).await?;

            let turnstile_script_solution = post_to_ez(
                client,
                &CloudflareTask::builder()
                    .step(CloudflareStep::TURNSTILE_SCRIPT)
                    .turnstile_page(turnstile_page)
                    .website_url(domain_full)
                    .first_flow_data_5s_payload(first_flow_data_5s.payload.clone())
                    .first_flow_data_5s_turn_page_url(&first_flow_data_5s.turn_page_url)
                    .main_body(main_body.clone())
                    .build(),
            )
            .await?;

            let turnstile_script = CloudflareTurnstileScript {
                payload: required(turnstile_script_solution.payload, 4, "payload")?,
                second_flow_url: required(
                    turnstile_script_solution.second_flow_url,
                    4,
                    "second_flow_url",
                )?,
                turnstile_ch: required(turnstile_script_solution.turnstile_ch, 4, "TurnstilecH")?,
                encode_payload: required(
                    turnstile_script_solution.encode_payload,
                    4,
                    "encodePayload",
                )?,
            };

            let turnstile_first_flow = get_turnstile_first_flow(
                session,
                &turnstile_script.second_flow_url,
                &turnstile_script.encode_payload,
                &turnstile_script.turnstile_ch,
                &first_flow_data_5s.turn_page_url,
            )
            .await?;

            let turnstile_first_flow_solution = post_to_ez(
                client,
                &CloudflareTask::builder()
                    .step(CloudflareStep::TURNSTILE_FIRST_FLOW)
                    .website_url(domain_full)
                    .turnstile_first_flow(turnstile_first_flow)
                    .first_flow_data_5s_turn_page_url(&first_flow_data_5s.turn_page_url)
                    .turnstile_script(turnstile_script.clone())
                    .build(),
            )
            .await?;

            let turnstile_first_flow_data = TurnstileFirstFlowResponse {
                payload: required(turnstile_first_flow_solution.payload, 5, "payload")?,
                token_url: required(turnstile_first_flow_solution.token_url, 5, "token_url")?,
                status_url: required(turnstile_first_flow_solution.status_url, 5, "status_url")?,
                png_url: required(turnstile_first_flow_solution.png_url, 5, "png_url")?,
            };

            let status = get_status(session, &turnstile_first_flow_data.status_url).await?;
            let png_response = get_png(
                session,
                &turnstile_first_flow_data.png_url,
                &first_flow_data_5s.turn_page_url,
            )
            .await?;

            let ok_token = get_ok_token(session, &turnstile_first_flow_data.token_url).await;

            let big_array_payload_solution = post_to_ez(
                client,
                &CloudflareTask::builder()
                    .step(CloudflareStep::BIG_ARRAY_PAYLOAD)
                    .turnstile_first_flow_data_payload(turnstile_first_flow_data.payload)
                    .png_base64(png_response.png_base64)
                    .server_timing_desc(png_response.server_timing_desc)
                    .ok_token(ok_token)
                    .status(status)
                    .turnstile_script_payload(turnstile_script.payload.clone())
                    .build(),
            )
            .await?;

            let big_array_payload = BigArrayPayloadResponse {
                payload: required(big_array_payload_solution.payload, 6, "payload")?,
                encode_payload: required(
                    big_array_payload_solution.encode_payload,
                    6,
                    "encodePayload",
                )?,
            };

            let mut big_array_response = post_big_array_payload(
                session,
                &turnstile_script.second_flow_url,
                &big_array_payload.encode_payload,
                &turnstile_script.turnstile_ch,
                &first_flow_data_5s.turn_page_url,
            )
            .await?;

            // A reply of at least 12000 characters asks for a click (step 7).
            let is_click = big_array_response.chars().count() >= 12000;
            if is_click {
                debug!("the big-array reply asks for a click");
                sleep(Duration::from_millis(randint(900, 1000))).await;
                let click_encode_payload_solution = post_to_ez(
                    client,
                    &CloudflareTask::builder()
                        .step(CloudflareStep::CLICK_PAYLOAD)
                        .big_array_response(big_array_response)
                        .big_array_payload(big_array_payload.payload.clone())
                        .first_flow_data_5s_turn_page_url(&first_flow_data_5s.turn_page_url)
                        .turnstile_script(turnstile_script.clone())
                        .build(),
                )
                .await?;

                let click_encode_payload = required(
                    click_encode_payload_solution.encode_payload,
                    7,
                    "encodePayload",
                )?;

                let click_array_response = post_click_array_payload(
                    session,
                    &turnstile_script.second_flow_url,
                    &click_encode_payload,
                    &turnstile_script.turnstile_ch,
                    &first_flow_data_5s.turn_page_url,
                )
                .await?;

                // The reply to the click payload stands in for the big-array
                // one at step 8.
                big_array_response = click_array_response;
                // Step 8 waits for 4 seconds from the start of the round to
                // have passed.
                let elapsed_ms = total_started.elapsed().as_secs_f64() * 1000.0;
                if elapsed_ms < 4000.0 {
                    sleep(Duration::from_secs_f64((4000.0 - elapsed_ms) / 1000.0)).await;
                }
            } else {
                // Step 8 waits for 3 seconds from the start of the round to
                // have passed, and 30 to 50 milliseconds more.
                let elapsed_ms = total_started.elapsed().as_secs_f64() * 1000.0;
                if elapsed_ms < 3000.0 {
                    sleep(Duration::from_secs_f64((3000.0 - elapsed_ms) / 1000.0)).await;
                }
                sleep(Duration::from_millis(randint(30, 50))).await;
            }

            let small_encode_payload_solution = post_to_ez(
                client,
                &CloudflareTask::builder()
                    .step(CloudflareStep::SMALL_FLOW)
                    .small_flow(big_array_response)
                    .first_flow_data_5s_payload(first_flow_data_5s.payload.clone())
                    .script_5s_payload(script_5s.payload.clone())
                    .turnstile_script_payload(turnstile_script.payload)
                    .big_array_payload(big_array_payload.payload)
                    .is_click(is_click)
                    .build(),
            )
            .await?;

            required(
                small_encode_payload_solution.encode_payload,
                8,
                "encodePayload",
            )?
        };

        let small_array_response = post_small_array_payload(
            session,
            &script_5s.first_flow_url,
            &small_encode_payload,
            &main_body.c_h,
            domain,
            domain_full,
        )
        .await?;

        let send_data_solution = post_to_ez(
            client,
            &CloudflareTask::builder()
                .step(CloudflareStep::FINAL_SUBMIT)
                .small_array_response(small_array_response)
                .script_5s_payload(script_5s.payload)
                .main_body(main_body.clone())
                .build(),
        )
        .await?;

        let send_data = required(send_data_solution.encode_payload, 9, "encodePayload")?;

        let (cookie, response_body) = send_hash(
            session,
            domain_full,
            &send_data,
            domain,
            &main_body.c_upmd_tk,
        )
        .await?;

        if let Some(cookie) = cookie {
            return Ok(CloudflareClearance {
                cookies: cookie,
                body: response_body,
                browser: CloudflareBrowser::clone(&session.identity),
            });
        }
        if !response_body.is_empty() {
            if challenge_round == 0 {
                info!("the challenge page came back as a precursor challenge; solving it too");
                current_page = response_body;
                continue;
            }
            return Err(Error::Cloudflare(
                "the 5-second challenge was not cleared: the precursor challenge came back again"
                    .to_owned(),
            ));
        }
        return Err(Error::Cloudflare(
            "the 5-second challenge was not cleared".to_owned(),
        ));
    }
    Err(Error::Cloudflare(
        "the 5-second challenge was not cleared: the precursor challenge came back again"
            .to_owned(),
    ))
}

impl AsyncEzCapSolverClient {
    /// Gets a token for a standalone Cloudflare Turnstile widget, through your
    /// session.
    ///
    /// Build `session` as for [`Self::solve_cloudflare_challenge`].
    /// Step 10 names the Turnstile version the widget's page address is built
    /// from, and steps 4 to 8 work through the widget, loading and posting
    /// what each one names through `session`. Step 8 returns the token. Pass
    /// an empty `action` or `cdata` when the widget sets none.
    ///
    /// Every step is a `CloudFlareTaskProxyless` task on the synchronous
    /// endpoint, so a run costs 4 tasks, or 5 when Cloudflare asks for a
    /// click. Steps 1 and 10 are asked once per client, clones included, and
    /// their answers kept for later runs. Step 4 answering
    /// `Cloudflare_TURNSTILE_VERSION_NOT_SUPPORTED` means the service has
    /// retired that version: step 10 is asked for a new one at once and the
    /// error is returned; the next run loads the widget at the new version.
    /// Any other error, `Cloudflare_UA_NOT_SUPPORTED` included, is returned
    /// as it is.
    ///
    /// Submit the token with the headers of
    /// [`CloudflareTurnstileToken::browser`].
    ///
    /// # Errors
    ///
    /// - [`Error::Cloudflare`] when the flow cannot go on: a step answer
    ///   missing what the next step needs.
    /// - [`Error::CloudflareBrowserRequest`] when a request through `session`
    ///   fails.
    /// - Any error of the API calls, as from
    ///   [`Self::sync_solve_cloudflare_task_proxyless`].
    pub async fn solve_cloudflare_turnstile_challenge(
        &self,
        session: &Session,
        website_url: &str,
        website_key: &str,
        action: &str,
        cdata: &str,
    ) -> Result<CloudflareTurnstileToken> {
        let browser = BrowserSession {
            session,
            identity: self.kept_cloudflare_browser().await?,
        };
        let version = self.kept_turnstile_version().await?;
        let token = solve_turnstile_challenge(
            self,
            &browser,
            website_url,
            website_key,
            action,
            cdata,
            &version,
        )
        .await?;
        info!("cloudflare turnstile token issued");
        Ok(CloudflareTurnstileToken {
            token,
            browser: CloudflareBrowser::clone(&browser.identity),
        })
    }
}

/// Works through a standalone widget at `now_version` and returns its token
/// (`solve_turnstile_challenge`).
///
/// In order:
///
/// 1. Load the Turnstile page; step 4 reads it (`get_turnstile_page`).
/// 2. Post step 4's payload; step 5 reads the reply and names three probe
///    addresses (`get_turnstile_first_flow`).
/// 3. Probe the three addresses; step 6 builds the big-array payload from what
///    they return (`get_status`, `get_png`, `get_ok_token`).
/// 4. Post the big-array payload (`post_big_array_payload`). A reply of at
///    least 12000 characters asks for a click: a second later, step 7 builds
///    the click payload, and the reply to posting it replaces the first one
///    (`post_click_array_payload`).
/// 5. Step 8 reads the reply and returns the token.
///
/// When step 4 refuses the Turnstile version, step 10 is asked for a new one
/// before the error is returned, as the reference flow does.
async fn solve_turnstile_challenge(
    client: &AsyncEzCapSolverClient,
    session: &BrowserSession<'_>,
    website_url: &str,
    website_key: &str,
    action: &str,
    cdata: &str,
    now_version: &Arc<String>,
) -> Result<String> {
    let domain_full = fix_url_path(website_url);
    let turnstile_random_value = gen_turnstile_random_value();
    let turnstile_url = format!(
        "https://challenges.cloudflare.com/cdn-cgi/challenge-platform/h/{now_version}/turnstile/f/av0/rch/{turnstile_random_value}/{website_key}/light/fbE/new/normal?lang=auto"
    );

    let turnstile_page = get_turnstile_page(session, &turnstile_url, &domain_full).await?;

    let turnstile_script_solution = match post_to_ez(
        client,
        &CloudflareTask::builder()
            .step(CloudflareStep::TURNSTILE_SCRIPT)
            .turnstile_page(turnstile_page)
            .website_url(&domain_full)
            .first_flow_data_5s_turn_page_url(&turnstile_url)
            .action(action)
            .cdata(cdata)
            .build(),
    )
    .await
    {
        Err(error) if has_error_code(&error, "Cloudflare_TURNSTILE_VERSION_NOT_SUPPORTED") => {
            client.renew_turnstile_version(now_version).await?;
            return Err(error);
        }
        turnstile_script_solution => turnstile_script_solution?,
    };

    let turnstile_script = CloudflareTurnstileScript {
        payload: required(turnstile_script_solution.payload, 4, "payload")?,
        second_flow_url: required(
            turnstile_script_solution.second_flow_url,
            4,
            "second_flow_url",
        )?,
        turnstile_ch: required(turnstile_script_solution.turnstile_ch, 4, "TurnstilecH")?,
        encode_payload: required(turnstile_script_solution.encode_payload, 4, "encodePayload")?,
    };

    let turnstile_first_flow = get_turnstile_first_flow(
        session,
        &turnstile_script.second_flow_url,
        &turnstile_script.encode_payload,
        &turnstile_script.turnstile_ch,
        &turnstile_url,
    )
    .await?;

    let turnstile_first_flow_solution = post_to_ez(
        client,
        &CloudflareTask::builder()
            .step(CloudflareStep::TURNSTILE_FIRST_FLOW)
            .website_url(&domain_full)
            .turnstile_first_flow(turnstile_first_flow)
            .first_flow_data_5s_turn_page_url(&turnstile_url)
            .turnstile_script(turnstile_script.clone())
            .build(),
    )
    .await?;

    let turnstile_first_flow_data = TurnstileFirstFlowResponse {
        payload: required(turnstile_first_flow_solution.payload, 5, "payload")?,
        token_url: required(turnstile_first_flow_solution.token_url, 5, "token_url")?,
        status_url: required(turnstile_first_flow_solution.status_url, 5, "status_url")?,
        png_url: required(turnstile_first_flow_solution.png_url, 5, "png_url")?,
    };

    let status = get_status(session, &turnstile_first_flow_data.status_url).await?;
    let png_response = get_png(session, &turnstile_first_flow_data.png_url, &turnstile_url).await?;

    let ok_token = get_ok_token(session, &turnstile_first_flow_data.token_url).await;

    let big_array_payload_solution = post_to_ez(
        client,
        &CloudflareTask::builder()
            .step(CloudflareStep::BIG_ARRAY_PAYLOAD)
            .turnstile_first_flow_data_payload(turnstile_first_flow_data.payload)
            .png_base64(png_response.png_base64)
            .server_timing_desc(png_response.server_timing_desc)
            .ok_token(ok_token)
            .status(status)
            .turnstile_script_payload(turnstile_script.payload.clone())
            .build(),
    )
    .await?;

    let big_array_payload = BigArrayPayloadResponse {
        payload: required(big_array_payload_solution.payload, 6, "payload")?,
        encode_payload: required(
            big_array_payload_solution.encode_payload,
            6,
            "encodePayload",
        )?,
    };

    let mut big_array_response = post_big_array_payload(
        session,
        &turnstile_script.second_flow_url,
        &big_array_payload.encode_payload,
        &turnstile_script.turnstile_ch,
        &turnstile_url,
    )
    .await?;

    // A reply of at least 12000 characters asks for a click (step 7).
    let is_click = big_array_response.chars().count() >= 12000;
    if is_click {
        debug!("the big-array reply asks for a click");
        sleep(Duration::from_secs(1)).await;
        let click_encode_payload_solution = post_to_ez(
            client,
            &CloudflareTask::builder()
                .step(CloudflareStep::CLICK_PAYLOAD)
                .big_array_response(big_array_response)
                .big_array_payload(big_array_payload.payload.clone())
                .first_flow_data_5s_turn_page_url(&turnstile_url)
                .turnstile_script(turnstile_script.clone())
                .build(),
        )
        .await?;

        let click_encode_payload = required(
            click_encode_payload_solution.encode_payload,
            7,
            "encodePayload",
        )?;

        let click_array_response = post_click_array_payload(
            session,
            &turnstile_script.second_flow_url,
            &click_encode_payload,
            &turnstile_script.turnstile_ch,
            &turnstile_url,
        )
        .await?;

        // The reply to the click payload stands in for the big-array one at
        // step 8.
        big_array_response = click_array_response;
    }

    let token_solution = post_to_ez(
        client,
        &CloudflareTask::builder()
            .step(CloudflareStep::SMALL_FLOW)
            .small_flow(big_array_response)
            .turnstile_script_payload(turnstile_script.payload)
            .big_array_payload(big_array_payload.payload)
            .is_click(is_click)
            .build(),
    )
    .await?;

    required(token_solution.encode_payload, 8, "encodePayload")
}
