use std::{collections::BTreeMap, fmt};

use serde::Serialize;
use serde_json::Value;

use super::ExtraFields;

/// Step number for a [`CloudflareTask`] request.
///
/// Steps travel on the wire as JSON integers (`1` through `11`). Using a
/// transparent newtype keeps named constants for every documented step while
/// still allowing future step numbers without waiting for an SDK release:
/// `CloudflareStep::from(12)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct CloudflareStep(u8);

impl CloudflareStep {
    /// Step 1: fetch the browser User-Agent and Client Hints accepted by the
    /// service.
    ///
    /// Send these headers on every request to the protected site. The service
    /// retires versions over time: when step 2 or 11 fails with the error code
    /// `Cloudflare_UA_NOT_SUPPORTED`, run this step again and restart the flow
    /// with what it returns.
    pub const UA_VERSION: Self = Self(1);
    /// Step 2: parse the challenge script and generate the first flow payload.
    pub const FIRST_SCRIPT: Self = Self(2);
    /// Step 3: parse the challenge first flow response and obtain the
    /// Turnstile frame URL.
    ///
    /// An empty `turnPageUrl` means the page embeds no Turnstile: go straight
    /// to step 8.
    pub const FIRST_FLOW: Self = Self(3);
    /// Step 4: parse the Turnstile page and generate its first flow payload
    /// (shared by the challenge and Turnstile challenge flows).
    pub const TURNSTILE_SCRIPT: Self = Self(4);
    /// Step 5: parse the Turnstile first flow response and obtain probe URLs.
    pub const TURNSTILE_FIRST_FLOW: Self = Self(5);
    /// Step 6: build the big-array payload from the probe responses.
    pub const BIG_ARRAY_PAYLOAD: Self = Self(6);
    /// Step 7: build the follow-up click payload when the big-array response
    /// requires interaction.
    ///
    /// Run it when that response is at least 12 000 characters long, waiting
    /// about a second first, and send the reply to its payload on to step 8 in
    /// place of the big-array one. A shorter response goes straight to step 8.
    pub const CLICK_PAYLOAD: Self = Self(7);
    /// Step 8: build the small-array payload (challenge flow) or extract the
    /// final Turnstile token (Turnstile challenge flow).
    ///
    /// Tell it whether step 7 ran with [`CloudflareTask::is_click`]. A
    /// challenge page without a Turnstile sends only the payloads of steps 2
    /// and 3.
    pub const SMALL_FLOW: Self = Self(8);
    /// Step 9: build the final form-encoded submission body for the challenge
    /// flow.
    pub const FINAL_SUBMIT: Self = Self(9);
    /// Step 10: fetch the current Turnstile path version (`now_version`).
    ///
    /// Standalone Turnstile builds its page URL from it; see
    /// [`CloudflareTask::first_flow_data_5s_turn_page_url`]. When step 4 of that
    /// flow fails with the error code `Cloudflare_TURNSTILE_VERSION_NOT_SUPPORTED`,
    /// run this step again and rebuild the URL.
    pub const TURNSTILE_VERSION: Self = Self(10);
    /// Step 11: build the JSD / precursor submission URL and payload.
    pub const JSD: Self = Self(11);

    /// Returns the underlying numeric step identifier.
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        self.0
    }
}

/// Step 1, which every flow runs first. Only struct-literal construction falls
/// back to it; the [`CloudflareTask`] builder makes the step explicit.
impl Default for CloudflareStep {
    fn default() -> Self {
        Self::UA_VERSION
    }
}

/// Wraps a raw step number, including one this release does not name.
impl From<u8> for CloudflareStep {
    fn from(step: u8) -> Self {
        Self(step)
    }
}

/// Parsed challenge page metadata passed as `main_body`.
///
/// Sent in steps 2, 3, 4 (challenge mode), and 9 of [`CloudflareTask`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, bon::Builder)]
#[builder(on(String, into))]
pub struct CloudflareMainBody {
    /// Base64-encoded compact JSON of `window._cf_chl_opt`.
    pub payload: String,
    /// Challenge script path extracted from the homepage.
    pub url: String,
    /// `cH` value from `window._cf_chl_opt`.
    #[serde(rename = "cH")]
    pub c_h: String,
    /// `cUPMDTk` value from `window._cf_chl_opt`.
    #[serde(rename = "cUPMDTk")]
    pub c_upmd_tk: String,
    /// Page origin concatenated with the `history.replaceState` path.
    #[serde(rename = "concat_historyReplaceState")]
    pub concat_history_replace_state: String,
}

/// Step-4 Turnstile script response forwarded back as `turnstile_script`.
///
/// Sent in steps 5 and 7 of [`CloudflareTask`]. Can be extracted directly from
/// a step-4 [`CloudflareSolution`](crate::CloudflareSolution) via
/// [`CloudflareSolution::to_turnstile_script`](crate::CloudflareSolution::to_turnstile_script).
#[derive(Debug, Clone, PartialEq, Default, Serialize, bon::Builder)]
#[builder(on(String, into))]
pub struct CloudflareTurnstileScript {
    /// Opaque state `payload` returned by step 4.
    pub payload: Value,
    /// URL for posting the Turnstile flow payloads.
    pub second_flow_url: String,
    /// `cf-chl` header value for Turnstile flow requests.
    #[serde(rename = "TurnstilecH")]
    pub turnstile_ch: String,
    /// Encoded payload produced by step 4.
    #[serde(rename = "encodePayload")]
    pub encode_payload: String,
}

/// Parsed JSD / precursor page parameters passed as `jsd_page` in step 11.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, bon::Builder)]
#[builder(on(String, into))]
pub struct CloudflareJsdPage {
    /// `r` value from `window.__CF$cv$params`.
    pub params_r: String,
    /// `t` value from `window.__CF$cv$params`, empty string when absent.
    #[builder(default)]
    pub params_t: String,
    /// Whether `window.__CF$cv$params` contains an `api` property.
    #[builder(default)]
    pub params_api: bool,
    /// Base64-encoded body of the redirected `main.js` script.
    pub script_text: String,
}

/// Cloudflare proxyless multi-step challenge task (`CloudFlareTaskProxyless`).
///
/// The service never visits the protected site. Each step answers with what to
/// request next, your own client sends that request, and its reply goes into a
/// following step. Send those requests with the headers step 1 returns, from a
/// client whose TLS fingerprint matches that browser.
///
/// This single task type serves three challenge flows and two metadata queries,
/// selected by [`Self::step`] (and the populated optional fields on steps 4 and
/// 8):
///
/// - **Metadata**: [`CloudflareStep::UA_VERSION`] (step 1) fetches the
///   supported browser UA and Client Hints; [`CloudflareStep::TURNSTILE_VERSION`]
///   (step 10) fetches the Turnstile path version.
/// - **Challenge page**: steps 2, 3, then 4, 5, 6 and optional 7 when step 3
///   names a Turnstile page, then 8 and 9.
/// - **Standalone Turnstile challenge**: steps 4, 5, 6, optional 7, 8 (step 4
///   sends both `action` and `cdata`, an empty string for one the widget does
///   not set, instead of `first_flow_data_5s_payload` and `main_body`; step 8
///   omits `first_flow_data_5s_payload` and `script_5s_payload`).
/// - **JSD / precursor**: [`CloudflareStep::JSD`] (step 11).
///
/// Unset optional fields are omitted from the serialized JSON so shared steps
/// keep their exact wire shape.
///
/// Post the `encodePayload` of steps 2, 4, 6 and 7, and of step 8 on a
/// challenge page, as the bytes its base64 stands for, with the content type
/// `application/octet-stream`. Step 9's form and step 11's submission go as
/// text.
#[derive(Debug, Clone, PartialEq, Serialize, Default, bon::Builder)]
#[builder(on(String, into))]
#[serde(remote = "Self")]
pub struct CloudflareTask {
    /// Challenge workflow step number (`1` through `11`).
    ///
    /// The builder requires it: each step expects its own fields, so none of
    /// them is a safe fallback for a forgotten setter.
    pub step: CloudflareStep,
    /// Target page URL, with `/` as its path when it has none:
    /// `https://example.com/`, not `https://example.com` (steps 2, 3, 4, 5, 11).
    #[serde(rename = "websiteURL", skip_serializing_if = "Option::is_none")]
    pub website_url: Option<String>,
    /// Browser `Sec-CH-UA-Full-Version` header from step 1 (steps 2, 11).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sec_ch_ua_full_version: Option<String>,
    /// Base64-encoded challenge script fetched from the challenge page (step 2).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_script_text: Option<String>,
    /// Parsed challenge page metadata (steps 2, 3, 4 in challenge mode, 9).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub main_body: Option<CloudflareMainBody>,
    /// Raw response body from posting the step-2 payload to `first_flow_url` (step 3).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_flow_5s: Option<String>,
    /// Opaque state `payload` returned by step 2 (steps 3, 8 in challenge mode, 9).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub script_5s_payload: Option<Value>,
    /// `first_flow_url` returned by step 2 (step 3).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub script_5s_first_flow_url: Option<String>,
    /// Base64-encoded Turnstile iframe or page HTML (step 4).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turnstile_page: Option<String>,
    /// Opaque state `payload` returned by step 3 (steps 4 and 8 in challenge mode).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_flow_data_5s_payload: Option<Value>,
    /// Turnstile page URL (steps 4, 5, 7).
    ///
    /// The challenge flow takes `turnPageUrl` from step 3. A standalone
    /// Turnstile challenge builds it from step 10's `now_version`, five random
    /// characters from `[a-z0-9]` and the widget's site key:
    ///
    /// `https://challenges.cloudflare.com/cdn-cgi/challenge-platform/h/{now_version}/turnstile/f/av0/rch/{random}/{site_key}/light/fbE/new/normal?lang=auto`
    #[serde(
        rename = "first_flow_data_5s_turnPageUrl",
        skip_serializing_if = "Option::is_none"
    )]
    pub first_flow_data_5s_turn_page_url: Option<String>,
    /// Turnstile `action` parameter (step 4 in standalone Turnstile mode).
    ///
    /// Standalone Turnstile sends it together with [`Self::cdata`], as an empty
    /// string when the widget sets none. The challenge flow sends neither.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    /// Turnstile `cdata` parameter (step 4 in standalone Turnstile mode).
    ///
    /// Sent together with [`Self::action`], as an empty string when the widget
    /// sets none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cdata: Option<String>,
    /// Raw response body from posting the step-4 payload to `second_flow_url` (step 5).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turnstile_first_flow: Option<String>,
    /// Full step-4 response forwarded back (steps 5, 7).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turnstile_script: Option<CloudflareTurnstileScript>,
    /// Opaque state `payload` returned by step 5 (step 6).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turnstile_first_flow_data_payload: Option<Value>,
    /// Base64-encoded PNG bytes fetched from `png_url` (step 6).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub png_base64: Option<String>,
    /// The `desc` of that image's `Server-Timing` response header, or empty
    /// string when it has none (step 6).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_timing_desc: Option<String>,
    /// `cf-chl-peek` response header from `token_url`, or empty string when absent (step 6).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ok_token: Option<String>,
    /// `cf-chl-request-receipt` response header from `status_url`, or empty string when absent (step 6).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// Opaque state `payload` returned by step 4 (steps 6, 8).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turnstile_script_payload: Option<Value>,
    /// Raw response body from posting the step-6 big-array payload (step 7).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub big_array_response: Option<String>,
    /// Opaque state `payload` returned by step 6 (steps 7, 8).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub big_array_payload: Option<Value>,
    /// Raw response body from the big-array request, or the click request when step 7 ran (step 8).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub small_flow: Option<String>,
    /// Whether step 7 ran, that is whether [`Self::small_flow`] is the reply
    /// to the click payload (step 8).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_click: Option<bool>,
    /// Raw response body from posting the step-8 small-array payload to `first_flow_url` (step 9).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub small_array_response: Option<String>,
    /// Parsed JSD / precursor page parameters and redirected script (step 11).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub jsd_page: Option<CloudflareJsdPage>,
    /// Whether the page loaded `/scripts/precursor` instead of `/scripts/jsd` (step 11).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_precursor: Option<bool>,
    /// Additional worker parameters.
    #[serde(skip)]
    #[builder(default)]
    pub extra: ExtraFields,
}

impl CloudflareTask {
    /// Builds a step-1 request to fetch the supported browser UA and Client
    /// Hints.
    #[must_use]
    pub fn ua_version() -> Self {
        Self {
            step: CloudflareStep::UA_VERSION,
            ..Self::default()
        }
    }

    /// Builds a step-10 request to fetch the current Turnstile path version.
    #[must_use]
    pub fn turnstile_version() -> Self {
        Self {
            step: CloudflareStep::TURNSTILE_VERSION,
            ..Self::default()
        }
    }
}

/// Cloudflare five-second challenge task.
#[derive(Clone, Serialize, Default, bon::Builder)]
#[builder(on(String, into))]
#[serde(remote = "Self", rename_all = "camelCase")]
pub struct Cloudflare5sTask {
    /// URL protected by the challenge.
    #[serde(rename = "websiteURL")]
    pub website_url: String,
    /// Proxy used by the challenge worker. Required for this type, unlike most
    /// others.
    ///
    /// Format is `protocol://username:password@host:port` with protocol one of
    /// `http`, `https` or `socks5`. Both credentials are required — the service
    /// rejects an unauthenticated proxy — and the host may not be a private
    /// address.
    pub proxy: String,
    /// Optional challenge request data.
    #[serde(rename = "rqData", skip_serializing_if = "Option::is_none")]
    pub rq_data: Option<BTreeMap<String, Value>>,
    /// Additional worker parameters.
    #[serde(skip)]
    #[builder(default)]
    pub extra: ExtraFields,
}

/// Hides the proxy, whose URL usually carries a username and password.
impl fmt::Debug for Cloudflare5sTask {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Destructured in full, so a field added to the model cannot silently
        // drop out of this output.
        let Self {
            website_url,
            proxy,
            rq_data,
            extra,
        } = self;
        formatter
            .debug_struct("Cloudflare5sTask")
            .field("website_url", website_url)
            .field("proxy", &super::redacted_proxy(proxy))
            .field("rq_data", rq_data)
            .field("extra", extra)
            .finish()
    }
}

/// Cloudflare Turnstile task.
#[derive(Clone, Serialize, Default, bon::Builder)]
#[builder(on(String, into))]
#[serde(remote = "Self", rename_all = "camelCase")]
pub struct CloudflareTurnstileTask {
    /// URL containing the Turnstile widget.
    #[serde(rename = "websiteURL")]
    pub website_url: String,
    /// Turnstile site key.
    pub website_key: String,
    /// Optional worker proxy.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proxy: Option<String>,
    /// Optional Turnstile metadata.
    #[serde(rename = "rqData", skip_serializing_if = "Option::is_none")]
    pub rq_data: Option<BTreeMap<String, Value>>,
    /// Additional worker parameters.
    #[serde(skip)]
    #[builder(default)]
    pub extra: ExtraFields,
}

/// Hides the proxy, whose URL usually carries a username and password.
impl fmt::Debug for CloudflareTurnstileTask {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Destructured in full, so a field added to the model cannot silently
        // drop out of this output.
        let Self {
            website_url,
            website_key,
            proxy,
            rq_data,
            extra,
        } = self;
        formatter
            .debug_struct("CloudflareTurnstileTask")
            .field("website_url", website_url)
            .field("website_key", website_key)
            .field("proxy", &proxy.as_ref().map(|_| "[REDACTED]"))
            .field("rq_data", rq_data)
            .field("extra", extra)
            .finish()
    }
}
