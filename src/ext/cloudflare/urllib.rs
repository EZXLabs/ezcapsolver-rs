//! What the reference flow takes from Python's `urllib.parse` and its `idna`
//! codec, ported from CPython 3.12 so every address comes out the same.
//!
//! The reference flow builds the page origin, the `websiteURL` it sends, the
//! referer of the final form and the `main.js` addresses with these functions.
//! A WHATWG URL parser, such as the `url` crate, reads some addresses
//! differently: it lowercases a host, drops a default port and resolves `/\`
//! as another host. The functions here keep Python's results instead, errors
//! included, with two exceptions, both listed in `README.md`:
//!
//! - A non-ASCII host label goes through UTS #46 (the `idna` crate) rather
//!   than Python's IDNA 2003 nameprep.
//! - `urlsplit` does not reject a non-ASCII netloc that NFKC normalization
//!   would turn into a `/`, `?`, `#`, `@` or `:`.

use std::net::{Ipv4Addr, Ipv6Addr};

/// Schemes `urljoin` resolves a relative address against (`uses_relative`).
const USES_RELATIVE: [&str; 20] = [
    "", "ftp", "http", "gopher", "nntp", "imap", "wais", "file", "https", "shttp", "mms",
    "prospero", "rtsp", "rtsps", "rtspu", "sftp", "svn", "svn+ssh", "ws", "wss",
];
/// Schemes whose addresses carry a netloc (`uses_netloc`).
const USES_NETLOC: [&str; 27] = [
    "",
    "ftp",
    "http",
    "gopher",
    "nntp",
    "telnet",
    "imap",
    "wais",
    "file",
    "mms",
    "https",
    "shttp",
    "snews",
    "prospero",
    "rtsp",
    "rtsps",
    "rtspu",
    "rsync",
    "svn",
    "svn+ssh",
    "sftp",
    "nfs",
    "git",
    "git+ssh",
    "ws",
    "wss",
    "itms-services",
];
/// Schemes whose last path segment may carry `;params` (`uses_params`).
const USES_PARAMS: [&str; 16] = [
    "", "ftp", "hdl", "prospero", "http", "imap", "https", "shttp", "rtsp", "rtsps", "rtspu",
    "sip", "sips", "mms", "sftp", "tel",
];

/// An address split into its five parts, as `urlsplit` returns it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SplitResult {
    /// The scheme, lowercased; empty when the address has none.
    pub(super) scheme: String,
    /// What follows `//`, up to the path: userinfo, host and port as written.
    pub(super) netloc: String,
    /// The path.
    pub(super) path: String,
    /// The query, without its `?`.
    pub(super) query: String,
    /// The fragment, without its `#`.
    pub(super) fragment: String,
}

impl SplitResult {
    /// The host, lowercased up to an IPv6 zone, or `None` when the netloc has
    /// none (`SplitResult.hostname`).
    pub(super) fn hostname(&self) -> Option<String> {
        let (hostname, _) = self.host_info();
        if hostname.is_empty() {
            return None;
        }
        // A zone of a scoped IPv6 address keeps its case.
        Some(match hostname.split_once('%') {
            Some((address, zone)) => format!("{}%{zone}", address.to_lowercase()),
            None => hostname.to_lowercase(),
        })
    }

    /// The port, or `None` when the netloc names none (`SplitResult.port`).
    pub(super) fn port(&self) -> Result<Option<u16>, String> {
        let (_, port) = self.host_info();
        let Some(port) = port else {
            return Ok(None);
        };
        if port.is_empty() || !port.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(format!(
                "Port could not be cast to integer value as {}",
                python_repr(port)
            ));
        }
        // Python reads any number of digits; more than five past the leading
        // zeros is out of range anyway.
        let digits = port.trim_start_matches('0');
        match digits.parse::<u32>() {
            Ok(value) if digits.len() <= 5 && value <= 65_535 => Ok(u16::try_from(value).ok()),
            _ if digits.is_empty() => Ok(Some(0)),
            _ => Err("Port out of range 0-65535".to_owned()),
        }
    }

    /// The address put back together (`SplitResult.geturl()`).
    pub(super) fn geturl(&self) -> String {
        urlunsplit(
            &self.scheme,
            &self.netloc,
            &self.path,
            &self.query,
            &self.fragment,
        )
    }

    /// The host and the port text of the netloc (`_hostinfo`); the port is
    /// `None` when it is missing or empty.
    fn host_info(&self) -> (&str, Option<&str>) {
        let host_info = self
            .netloc
            .rsplit_once('@')
            .map_or(self.netloc.as_str(), |(_, after)| after);
        let (hostname, port) = match host_info.split_once('[') {
            Some((_, bracketed)) => {
                let (hostname, after) = bracketed.split_once(']').unwrap_or((bracketed, ""));
                (hostname, after.split_once(':').map_or("", |(_, port)| port))
            }
            None => host_info.split_once(':').unwrap_or((host_info, "")),
        };
        (hostname, Some(port).filter(|port| !port.is_empty()))
    }
}

/// Splits an address into its five parts (`urlsplit(url, scheme)`).
///
/// `default_scheme` is the scheme of an address that names none. Fails as
/// Python does on a netloc with unbalanced or invalid brackets.
pub(super) fn urlsplit(url: &str, default_scheme: &str) -> Result<SplitResult, String> {
    // Leading C0 controls and spaces go, and so do tabs and line breaks anywhere.
    let url: String = url
        .trim_start_matches(|character: char| character <= ' ')
        .chars()
        .filter(|character| !matches!(character, '\t' | '\r' | '\n'))
        .collect();
    let mut scheme: String = default_scheme
        .trim_matches(|character: char| character <= ' ')
        .chars()
        .filter(|character| !matches!(character, '\t' | '\r' | '\n'))
        .collect();
    let mut rest = url.as_str();

    if let Some(colon) = rest.find(':')
        && colon > 0
        && rest.starts_with(|character: char| character.is_ascii_alphabetic())
        && rest[..colon]
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || "+-.".contains(character))
    {
        scheme = rest[..colon].to_ascii_lowercase();
        rest = &rest[colon + 1..];
    }

    let mut netloc = "";
    if let Some(after_slashes) = rest.strip_prefix("//") {
        let end = after_slashes
            .find(['/', '?', '#'])
            .unwrap_or(after_slashes.len());
        netloc = &after_slashes[..end];
        rest = &after_slashes[end..];
        if netloc.contains('[') != netloc.contains(']') {
            return Err("Invalid IPv6 URL".to_owned());
        }
        if netloc.contains('[') {
            check_bracketed_netloc(netloc)?;
        }
    }

    let (rest, fragment) = rest.split_once('#').unwrap_or((rest, ""));
    let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
    Ok(SplitResult {
        scheme,
        netloc: netloc.to_owned(),
        path: path.to_owned(),
        query: query.to_owned(),
        fragment: fragment.to_owned(),
    })
}

/// Checks the host inside the brackets of a netloc (`_check_bracketed_netloc`).
fn check_bracketed_netloc(netloc: &str) -> Result<(), String> {
    let host_and_port = netloc.rsplit_once('@').map_or(netloc, |(_, after)| after);
    let hostname = match host_and_port.split_once('[') {
        Some((before, bracketed)) => {
            // Nothing may stand before the bracket, or between it and the port.
            if !before.is_empty() {
                return Err("Invalid IPv6 URL".to_owned());
            }
            let (hostname, port) = bracketed.split_once(']').unwrap_or((bracketed, ""));
            if !port.is_empty() && !port.starts_with(':') {
                return Err("Invalid IPv6 URL".to_owned());
            }
            hostname
        }
        None => host_and_port
            .split_once(':')
            .map_or(host_and_port, |(host, _)| host),
    };
    check_bracketed_host(hostname)
}

/// Checks a bracketed host: an IPvFuture or an IPv6 address
/// (`_check_bracketed_host`).
fn check_bracketed_host(hostname: &str) -> Result<(), String> {
    if let Some(future) = hostname.strip_prefix('v') {
        // \Av[a-fA-F0-9]+\..+\Z, where `.` stops at a line break.
        let valid = future.split_once('.').is_some_and(|(version, address)| {
            !version.is_empty()
                && version.bytes().all(|byte| byte.is_ascii_hexdigit())
                && !address.is_empty()
                && !address.contains('\n')
        });
        return if valid {
            Ok(())
        } else {
            Err("IPvFuture address is invalid".to_owned())
        };
    }
    if hostname.parse::<Ipv4Addr>().is_ok() {
        return Err("An IPv4 address cannot be in brackets".to_owned());
    }
    // Python takes a zone after a `%`, as long as it is not empty and holds
    // no other `%`.
    let address = match hostname.split_once('%') {
        Some((address, zone)) if !zone.is_empty() && !zone.contains('%') => address,
        Some(_) => hostname,
        None => hostname,
    };
    if address.contains('%') || address.parse::<Ipv6Addr>().is_err() {
        return Err(format!(
            "{} does not appear to be an IPv4 or IPv6 address",
            python_repr(hostname)
        ));
    }
    Ok(())
}

/// Puts the five parts of an address back together (`urlunsplit`).
fn urlunsplit(scheme: &str, netloc: &str, path: &str, query: &str, fragment: &str) -> String {
    let mut url = path.to_owned();
    if !netloc.is_empty() {
        if !url.is_empty() && !url.starts_with('/') {
            url.insert(0, '/');
        }
        url = format!("//{netloc}{url}");
    } else if url.starts_with("//")
        || (!scheme.is_empty()
            && USES_NETLOC.contains(&scheme)
            && (url.is_empty() || url.starts_with('/')))
    {
        // Python's two branches here add the same empty netloc.
        url = format!("//{url}");
    }
    if !scheme.is_empty() {
        url = format!("{scheme}:{url}");
    }
    if !query.is_empty() {
        url = format!("{url}?{query}");
    }
    if !fragment.is_empty() {
        url = format!("{url}#{fragment}");
    }
    url
}

/// An address split into six parts, `;params` apart from the path, as
/// `urlparse` returns it.
struct ParseResult {
    /// The five parts of `urlsplit`, the path without its params.
    split: SplitResult,
    /// The params of the last path segment, without their `;`.
    params: String,
}

/// Splits an address into six parts (`urlparse(url, scheme)`).
fn urlparse(url: &str, default_scheme: &str) -> Result<ParseResult, String> {
    let mut split = urlsplit(url, default_scheme)?;
    let mut params = String::new();
    if USES_PARAMS.contains(&split.scheme.as_str()) && split.path.contains(';') {
        // The params start at the first `;` of the last segment.
        let search_from = split.path.rfind('/').unwrap_or(0);
        if let Some(offset) = split.path[search_from..].find(';') {
            let semicolon = search_from + offset;
            params = split.path[semicolon + 1..].to_owned();
            split.path.truncate(semicolon);
        }
    }
    Ok(ParseResult { split, params })
}

/// Puts the six parts of an address back together (`urlunparse`).
fn urlunparse(parts: &ParseResult) -> String {
    let SplitResult {
        scheme,
        netloc,
        path,
        query,
        fragment,
    } = &parts.split;
    let path = if parts.params.is_empty() {
        path.clone()
    } else {
        format!("{path};{}", parts.params)
    };
    urlunsplit(scheme, netloc, &path, query, fragment)
}

/// Resolves `url` against `base`, as a browser would follow a link
/// (`urljoin`).
pub(super) fn urljoin(base: &str, url: &str) -> Result<String, String> {
    if base.is_empty() {
        return Ok(url.to_owned());
    }
    if url.is_empty() {
        return Ok(base.to_owned());
    }
    let base_parts = urlparse(base, "")?;
    let mut parts = urlparse(url, &base_parts.split.scheme)?;
    let scheme = parts.split.scheme.as_str();
    if scheme != base_parts.split.scheme || !USES_RELATIVE.contains(&scheme) {
        return Ok(url.to_owned());
    }
    if USES_NETLOC.contains(&scheme) {
        if !parts.split.netloc.is_empty() {
            return Ok(urlunparse(&parts));
        }
        parts.split.netloc.clone_from(&base_parts.split.netloc);
    }

    if parts.split.path.is_empty() && parts.params.is_empty() {
        parts.split.path.clone_from(&base_parts.split.path);
        parts.params.clone_from(&base_parts.params);
        if parts.split.query.is_empty() {
            parts.split.query.clone_from(&base_parts.split.query);
        }
        return Ok(urlunparse(&parts));
    }

    let mut base_segments: Vec<&str> = base_parts.split.path.split('/').collect();
    // A last segment that is not a directory takes no part in the resolution.
    if base_segments.last().is_some_and(|last| !last.is_empty()) {
        base_segments.pop();
    }
    let segments: Vec<&str> = if parts.split.path.starts_with('/') {
        parts.split.path.split('/').collect()
    } else {
        let mut segments = base_segments;
        segments.extend(parts.split.path.split('/'));
        // Empty segments between the first and the last would double slashes.
        let last = segments.len().saturating_sub(1);
        segments
            .iter()
            .enumerate()
            .filter(|(index, segment)| *index == 0 || *index == last || !segment.is_empty())
            .map(|(_, segment)| *segment)
            .collect()
    };

    let mut resolved: Vec<&str> = Vec::new();
    for segment in &segments {
        match *segment {
            ".." => {
                resolved.pop();
            }
            "." => {}
            segment => resolved.push(segment),
        }
    }
    if segments
        .last()
        .is_some_and(|last| matches!(*last, "." | ".."))
    {
        // A path ending in a dot segment names a directory.
        resolved.push("");
    }
    let path = resolved.join("/");
    parts.split.path = if path.is_empty() {
        "/".to_owned()
    } else {
        path
    };
    Ok(urlunparse(&parts))
}

/// A query string of `pairs` (`urlencode`), each name and value quoted as
/// `quote_plus` does.
pub(super) fn urlencode(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(name, value)| format!("{}={}", quote_plus(name), quote_plus(value)))
        .collect::<Vec<_>>()
        .join("&")
}

/// Percent-encodes the UTF-8 of `text` but for `[A-Za-z0-9_.-~]`, a space
/// becoming `+` (`quote_plus`).
fn quote_plus(text: &str) -> String {
    let mut quoted = String::with_capacity(text.len());
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-' | b'~' => {
                quoted.push(char::from(byte));
            }
            b' ' => quoted.push('+'),
            _ => quoted.push_str(&format!("%{byte:02X}")),
        }
    }
    quoted
}

/// A host name in ASCII, as Python's `host.encode("idna")` writes it.
///
/// An ASCII name is kept as it is, once every label but the last is 1 to 63
/// characters long and the last at most 63. A non-ASCII name is encoded label
/// by label, split at any of the four dots IDNA knows.
pub(super) fn idna_encode(host: &str) -> Result<String, String> {
    if host.is_ascii() {
        let labels: Vec<&str> = host.split('.').collect();
        if let Some((last, others)) = labels.split_last() {
            if others
                .iter()
                .any(|label| label.is_empty() || label.len() >= 64)
            {
                return Err("label empty or too long".to_owned());
            }
            if last.len() >= 64 {
                return Err("label too long".to_owned());
            }
        }
        return Ok(host.to_owned());
    }
    let mut labels: Vec<&str> = host
        .split(['\u{2e}', '\u{3002}', '\u{ff0e}', '\u{ff61}'])
        .collect();
    let trailing_dot = if labels.last().is_some_and(|last| last.is_empty()) {
        labels.pop();
        "."
    } else {
        ""
    };
    let mut encoded = Vec::with_capacity(labels.len());
    for label in labels {
        encoded.push(idna_label(label)?);
    }
    Ok(encoded.join(".") + trailing_dot)
}

/// One label of a non-ASCII host name in ASCII (`ToASCII`): an ASCII label as
/// it is, any other through UTS #46 into its `xn--` form.
fn idna_label(label: &str) -> Result<String, String> {
    let ascii = if label.is_ascii() {
        label.to_owned()
    } else {
        idna::domain_to_ascii(label).map_err(|error| error.to_string())?
    };
    if ascii.is_empty() || ascii.len() >= 64 {
        return Err("label empty or too long".to_owned());
    }
    Ok(ascii)
}

/// `text` as Python's `repr` quotes it, for the messages that quote a value.
fn python_repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut repr = String::from(quote);
    for character in text.chars() {
        match character {
            '\\' => repr.push_str("\\\\"),
            '\n' => repr.push_str("\\n"),
            '\r' => repr.push_str("\\r"),
            '\t' => repr.push_str("\\t"),
            character if character == quote => {
                repr.push('\\');
                repr.push(character);
            }
            character if character.is_control() => {
                repr.push_str(&format!("\\x{:02x}", u32::from(character)));
            }
            character => repr.push(character),
        }
    }
    repr.push(quote);
    repr
}
