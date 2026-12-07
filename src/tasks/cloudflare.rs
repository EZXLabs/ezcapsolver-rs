use std::{collections::BTreeMap, fmt};

use serde::Serialize;
use serde_json::Value;

use super::ExtraFields;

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
