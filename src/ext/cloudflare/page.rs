//! Telling the Cloudflare challenges apart, and reading what each one needs.
//!
//! Every rule here follows the reference flow (`cf-demo/CloudFlare.py`), whose
//! function names the doc comments cite.

use std::sync::LazyLock;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use indexmap::IndexMap;
use regex::Regex;

use super::literal::{JS_STRING, continues_expression, decode_string, object_end, pattern};
use super::options::{OptionValue, compact};
use crate::{CloudflareMainBody, Error, Result};

/// Text only a challenge page carries.
const CHALLENGE_MARKER: &str = "cf_chl_rt_tk";
/// Text only a JSD or precursor page carries.
const JSD_MARKER: &str = "__CF$cv$params=";
/// What tells a precursor page from a JSD one.
const PRECURSOR_MARKER: &str = "/scripts/precursor";
/// Where the JSD parameters object starts.
const JSD_PARAMS_START: &str = "window.__CF$cv$params={";

/// Options a challenge page must carry, each as a non-empty string.
const REQUIRED_OPTIONS: [&str; 11] = [
    "cvId", "cZone", "cType", "cRay", "cH", "cUPMDTk", "cFPWv", "cITimeS", "fa", "md", "mdrd",
];

/// The assignment of the challenge page's options object.
static OPTIONS_START: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"window\s*\.\s*_cf_chl_opt\s*=\s*"));
/// The challenge script address the page loads, as `.src = '…'`.
static SCRIPT_URL: LazyLock<Regex> =
    LazyLock::new(|| pattern(&format!(r"\.\s*src\s*=\s*({JS_STRING})")));
/// The path the page rewrites its address to while the challenge runs.
static HISTORY: LazyLock<Regex> = LazyLock::new(|| {
    pattern(&format!(
        r"\bhistory\s*\.\s*replaceState\s*\(\s*null\s*,\s*null\s*,\s*({JS_STRING})"
    ))
});
/// The challenge token inside `cUPMDTk`.
static CHALLENGE_TOKEN: LazyLock<Regex> = LazyLock::new(|| pattern(r"__cf_chl_tk=[^\s&]*"));

/// Which Cloudflare challenge a page carries.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum PageKind {
    /// The challenge page (managed).
    Challenge,
    /// The JSD challenge, or its precursor variant.
    Jsd {
        /// Whether the page loads the precursor script instead of the JSD one.
        is_precursor: bool,
    },
    /// No challenge this workflow handles.
    Plain,
}

/// Tells which challenge a page carries, checking the challenge page marker first
/// as `solve_cloudflare_challenge` does.
pub(super) fn classify(page: &str) -> PageKind {
    if page.contains(CHALLENGE_MARKER) {
        PageKind::Challenge
    } else if page.contains(JSD_MARKER) {
        PageKind::Jsd {
            is_precursor: page.contains(PRECURSOR_MARKER),
        }
    } else {
        PageKind::Plain
    }
}

/// Reads a challenge page into the `main_body` the steps take, like
/// `scrape_5s_first_page`.
///
/// `origin` is the page's `scheme://host[:port]`; the history path is
/// appended to it.
pub(super) fn parse_challenge_page(page: &str, origin: &str) -> Result<CloudflareMainBody> {
    if !page.contains(CHALLENGE_MARKER) {
        return Err(page_error("no 5-second challenge found"));
    }
    let start = OPTIONS_START
        .find(page)
        .ok_or_else(|| page_error("`window._cf_chl_opt` not found"))?;
    let rest = &page[start.end()..];
    let script = rest
        .split_once("</script>")
        .map_or(rest, |(script, _)| script);

    let end = object_end(script)
        .ok_or_else(|| page_error("`window._cf_chl_opt` is not a closed object"))?;
    let options: IndexMap<String, OptionValue> =
        json5::from_str(&script[..end]).map_err(|error| {
            page_error(&format!(
                "`window._cf_chl_opt` is not a static object: {error}"
            ))
        })?;
    if continues_expression(&script[end..]) {
        return Err(page_error(
            "`window._cf_chl_opt` is part of an expression, not a static object",
        ));
    }
    for key in REQUIRED_OPTIONS {
        required_option(&options, key)?;
    }

    let url = read_address(&SCRIPT_URL, script, end, "challenge script address")?;
    let history = read_address(&HISTORY, script, end, "history path")?;
    let token = history
        .split_once("cf_chl_rt_tk=")
        .map(|(_, tail)| tail.split(['&', '#']).next().unwrap_or_default());
    if token.is_none_or(str::is_empty) {
        return Err(page_error("the history path has no `cf_chl_rt_tk` token"));
    }

    let json = compact(&options).map_err(|error| {
        page_error(&format!(
            "`window._cf_chl_opt` cannot be re-encoded: {error}"
        ))
    })?;
    Ok(CloudflareMainBody {
        payload: STANDARD.encode(json),
        url,
        c_h: required_option(&options, "cH")?.to_owned(),
        c_upmd_tk: required_option(&options, "cUPMDTk")?.to_owned(),
        concat_history_replace_state: format!("{origin}{history}"),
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

/// Decodes the first string literal `pattern` captures after the options
/// object.
///
/// The search starts at `from` inside the whole script rather than in a slice,
/// so a word boundary at that point sees the text before it, as the reference
/// flow's `search(script, pos)` does. The literal must be a path on the page's
/// own origin; see [`is_site_path`].
fn read_address(pattern: &Regex, script: &str, from: usize, what: &str) -> Result<String> {
    let literal = pattern
        .captures_at(script, from)
        .and_then(|captures| captures.get(1))
        .ok_or_else(|| page_error(&format!("{what} not found")))?;
    let address = decode_string(literal.as_str())?;
    if address.is_empty() {
        return Err(page_error(&format!("{what} is empty")));
    }
    if !is_site_path(&address) {
        return Err(page_error(&format!("{what} is not a path on the site")));
    }
    Ok(address)
}

/// Whether a page literal is a path on the page's own origin.
///
/// Both literals are appended to the origin as text, so they must start with a
/// single `/`. Anything else moves the address off the site: `@host` turns the
/// origin into userinfo, `.suffix` or `suffix` extends its host, and `:port`
/// changes its port. A leading `//` or `/\` would name another host to any URL
/// resolver, such as a browser's.
fn is_site_path(address: &str) -> bool {
    address.starts_with('/') && !address.starts_with("//") && !address.starts_with("/\\")
}

/// The parameters of a JSD or precursor page, from `window.__CF$cv$params`.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct JsdParams {
    /// The `r` value, never empty.
    pub(super) r: String,
    /// The `t` value, empty when the page leaves it out.
    pub(super) t: String,
    /// Whether the object carries an `api` property.
    pub(super) api: bool,
}

/// Reads the JSD parameters exactly as `scrawl_jsd_page` does: by fixed
/// markers rather than a parser, so the same pages pass and fail.
pub(super) fn parse_jsd_params(page: &str) -> Result<JsdParams> {
    let missing = || page_error("JSD page: the `__CF$cv$params` assignment is missing");
    let r_missing = || page_error("JSD page: `r` is missing or empty");
    let t_unquoted = || page_error("JSD page: `t` must be a quoted string");

    let (_, source) = page.split_once(JSD_PARAMS_START).ok_or_else(missing)?;
    let (object, _) = source.split_once('}').ok_or_else(missing)?;
    let (r, _) = object
        .strip_prefix("r:'")
        .and_then(|rest| rest.split_once('\''))
        .ok_or_else(r_missing)?;
    if r.is_empty() {
        return Err(r_missing());
    }
    let t = match object.split_once(",t:") {
        None => "",
        Some((_, source)) => {
            source
                .strip_prefix('\'')
                .and_then(|quoted| quoted.split_once('\''))
                .ok_or_else(t_unquoted)?
                .0
        }
    };
    Ok(JsdParams {
        r: r.to_owned(),
        t: t.to_owned(),
        api: object.contains(",api:"),
    })
}

/// The `__cf_chl_tk=…` pair inside `cUPMDTk`, which the final challenge
/// submission carries in its referer, as `send_hash` reads it.
pub(super) fn challenge_token(c_upmd_tk: &str) -> Result<String> {
    let token = CHALLENGE_TOKEN
        .find(c_upmd_tk)
        .ok_or_else(|| page_error("`cUPMDTk` holds no challenge token"))?
        .as_str();
    if token == "__cf_chl_tk=" {
        return Err(page_error("the challenge token in `cUPMDTk` is empty"));
    }
    Ok(token.to_owned())
}

/// An error about a page the flow cannot read.
fn page_error(detail: &str) -> Error {
    Error::Cloudflare(format!("challenge page: {detail}"))
}

#[cfg(test)]
mod tests {
    use base64::engine::general_purpose::STANDARD;

    use super::*;
    use crate::Error;

    /// A challenge page, cut down to what the flow reads.
    const CHALLENGE_PAGE: &str = r#"<html><head><title>Just a moment...</title></head><body><script>(function(){window._cf_chl_opt = {cvId: '3',cZone: 'example.com',cType: 'managed',cRay: 'ray123',cH: 'ch-value',cUPMDTk: "\/?__cf_chl_tk=tk123",cFPWv: 'b',cITimeS: '1733650000',cTplC: 0,fa: "\/?__cf_chl_f_tk=fa123",md: 'md-value',mdrd: 'mdrd-value'};var cpo = document.createElement('script');cpo.src = '/cdn-cgi/challenge-platform/h/b/orchestrate/chl_page/v1?ray=ray123';history.replaceState(null, null, "\/?__cf_chl_rt_tk=rt123" + window._cf_chl_opt.cOgUHash);document.getElementsByTagName('head')[0].appendChild(cpo);}());</script></body></html>"#;

    /// The options object of [`CHALLENGE_PAGE`] as compact JSON, in source order.
    const OPTIONS_JSON: &str = r#"{"cvId":"3","cZone":"example.com","cType":"managed","cRay":"ray123","cH":"ch-value","cUPMDTk":"/?__cf_chl_tk=tk123","cFPWv":"b","cITimeS":"1733650000","cTplC":0,"fa":"/?__cf_chl_f_tk=fa123","md":"md-value","mdrd":"mdrd-value"}"#;

    /// Decodes a `main_body.payload` back into its JSON text.
    fn payload_json(payload: &str) -> String {
        let bytes = STANDARD.decode(payload).unwrap_or_default();
        String::from_utf8(bytes).unwrap_or_default()
    }

    #[test]
    fn pages_are_classified_by_their_markers() {
        let precursor = "<script>window.__CF$cv$params={r:'a'};</script><script src=\"/cdn-cgi/challenge-platform/scripts/precursor/main.js\"></script>";
        let both = format!("{CHALLENGE_PAGE}<script>window.__CF$cv$params={{r:'a'}};</script>");
        assert_eq!(classify(CHALLENGE_PAGE), PageKind::Challenge);
        assert_eq!(classify(precursor), PageKind::Jsd { is_precursor: true });
        assert_eq!(
            classify("<script>window.__CF$cv$params={r:'a'};</script>"),
            PageKind::Jsd {
                is_precursor: false
            }
        );
        assert_eq!(classify("<html>ok</html>"), PageKind::Plain);
        assert_eq!(classify(&both), PageKind::Challenge);
    }

    #[test]
    fn a_challenge_page_parses_into_main_body() -> Result<()> {
        let main_body = parse_challenge_page(CHALLENGE_PAGE, "https://example.com")?;
        assert_eq!(
            main_body.url,
            "/cdn-cgi/challenge-platform/h/b/orchestrate/chl_page/v1?ray=ray123"
        );
        assert_eq!(main_body.c_h, "ch-value");
        assert_eq!(main_body.c_upmd_tk, "/?__cf_chl_tk=tk123");
        assert_eq!(
            main_body.concat_history_replace_state,
            "https://example.com/?__cf_chl_rt_tk=rt123"
        );
        assert_eq!(payload_json(&main_body.payload), OPTIONS_JSON);
        Ok(())
    }

    #[test]
    fn the_payload_escapes_non_ascii_like_python() -> Result<()> {
        let page = CHALLENGE_PAGE.replace("cZone: 'example.com'", "cZone: 'bücher.example'");
        let main_body = parse_challenge_page(&page, "https://example.com")?;
        let json = payload_json(&main_body.payload);
        let escaped = format!("\"cZone\":\"b{}u00fccher.example\"", '\\');
        assert!(json.contains(&escaped), "{json}");
        assert!(!json.contains('ü'), "{json}");
        Ok(())
    }

    #[test]
    fn an_option_continued_over_a_line_break_parses() -> Result<()> {
        // The continuation is dropped from the value, as the reference flow's
        // json5 drops it, whatever line break it continues over.
        for line_break in ["\n", "\r", "\r\n"] {
            let page =
                CHALLENGE_PAGE.replace("md: 'md-value'", &format!("md: 'md-\\{line_break}value'"));
            let main_body = parse_challenge_page(&page, "https://example.com")?;
            assert_eq!(
                payload_json(&main_body.payload),
                OPTIONS_JSON,
                "{line_break:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn a_nested_option_keeps_its_source_order() -> Result<()> {
        let page = CHALLENGE_PAGE.replace("cTplC: 0,", "cTplC: 0,cRq: {ru: 'a', ra: 'b', c: 0},");
        let main_body = parse_challenge_page(&page, "https://example.com")?;
        let json = payload_json(&main_body.payload);
        assert!(
            json.contains(r#""cTplC":0,"cRq":{"ru":"a","ra":"b","c":0},"fa""#),
            "{json}"
        );
        Ok(())
    }

    #[test]
    fn an_option_json_cannot_hold_is_rejected() {
        for number in ["NaN", "Infinity", "-Infinity", "1e999"] {
            let page = CHALLENGE_PAGE.replace("cTplC: 0", &format!("cTplC: {number}"));
            let result = parse_challenge_page(&page, "https://example.com");
            assert!(
                matches!(&result, Err(Error::Cloudflare(message)) if message.contains("cannot be re-encoded")),
                "{number}: {result:?}"
            );
        }
    }

    #[test]
    fn an_option_nested_too_deeply_is_rejected() {
        let depth = 100_000;
        let nested = format!("cTplC: {}{},", "[".repeat(depth), "]".repeat(depth));
        let page = CHALLENGE_PAGE.replace("cTplC: 0,", &nested);
        let result = parse_challenge_page(&page, "https://example.com");
        assert!(
            matches!(&result, Err(Error::Cloudflare(message)) if message.contains("nested more than 512 levels deep")),
            "{result:?}"
        );
    }

    #[test]
    fn a_missing_option_is_rejected() {
        let page = CHALLENGE_PAGE.replace("cH: 'ch-value',", "");
        let result = parse_challenge_page(&page, "https://example.com");
        assert!(
            matches!(&result, Err(Error::Cloudflare(message)) if message.contains("cH")),
            "{result:?}"
        );
    }

    #[test]
    fn an_options_object_inside_an_expression_is_rejected() {
        let page = CHALLENGE_PAGE.replace("mdrd: 'mdrd-value'};", "mdrd: 'mdrd-value'}.x;");
        let result = parse_challenge_page(&page, "https://example.com");
        assert!(
            matches!(&result, Err(Error::Cloudflare(message)) if message.contains("expression")),
            "{result:?}"
        );
    }

    #[test]
    fn a_history_path_without_a_token_is_rejected() {
        let page =
            CHALLENGE_PAGE.replace(r#""\/?__cf_chl_rt_tk=rt123""#, r#""\/?__cf_chl_rt_tk=""#);
        let result = parse_challenge_page(&page, "https://example.com");
        assert!(
            matches!(&result, Err(Error::Cloudflare(message)) if message.contains("token")),
            "{result:?}"
        );
    }

    #[test]
    fn a_literal_pointing_off_the_site_is_rejected() {
        let script = "/cdn-cgi/challenge-platform/h/b/orchestrate/chl_page/v1?ray=ray123";
        let history = r"\/?__cf_chl_rt_tk";
        let cases = [
            // Appended to the origin, these make it userinfo, extend its host or
            // change its port.
            (
                script,
                "@127.0.0.1:2379/version",
                "challenge script address",
            ),
            (script, ".attacker.example/x.js", "challenge script address"),
            (script, "attacker.example/x.js", "challenge script address"),
            (script, ":8443/x.js", "challenge script address"),
            // These name another host to a URL resolver.
            (
                script,
                "//attacker.example/x.js",
                "challenge script address",
            ),
            (
                script,
                r"/\\attacker.example/x.js",
                "challenge script address",
            ),
            (
                script,
                "https://attacker.example/x.js",
                "challenge script address",
            ),
            (
                history,
                r"@attacker.example\/?__cf_chl_rt_tk",
                "history path",
            ),
            (
                history,
                r"\/\/attacker.example\/?__cf_chl_rt_tk",
                "history path",
            ),
        ];
        for (old, new, what) in cases {
            let page = CHALLENGE_PAGE.replace(old, new);
            assert_ne!(page, CHALLENGE_PAGE, "{new}");
            let result = parse_challenge_page(&page, "https://example.com");
            let reason = format!("{what} is not a path on the site");
            assert!(
                matches!(&result, Err(Error::Cloudflare(message)) if message.contains(&reason)),
                "{new}: {result:?}"
            );
        }
    }

    #[test]
    fn jsd_params_are_read_like_the_reference() -> Result<()> {
        let page = |object: &str| format!("<script>window.__CF$cv$params={object};</script>");
        assert_eq!(
            parse_jsd_params(&page("{r:'ray1',t:'MTcz'}"))?,
            JsdParams {
                r: "ray1".to_owned(),
                t: "MTcz".to_owned(),
                api: false
            }
        );
        assert!(parse_jsd_params(&page("{r:'ray1',t:'x',api:true}"))?.api);
        assert_eq!(parse_jsd_params(&page("{r:'ray1'}"))?.t, "");
        for broken in ["{t:'x'}", "{r:''}", "{r:'ray1',t:x}"] {
            assert!(
                matches!(parse_jsd_params(&page(broken)), Err(Error::Cloudflare(_))),
                "{broken}"
            );
        }
        Ok(())
    }

    #[test]
    fn the_challenge_token_comes_from_cupmdtk() -> Result<()> {
        assert_eq!(challenge_token("/?__cf_chl_tk=tk123")?, "__cf_chl_tk=tk123");
        assert_eq!(
            challenge_token("/?a=1&__cf_chl_tk=tk123&b=2")?,
            "__cf_chl_tk=tk123"
        );
        for broken in ["/?__cf_chl_tk=", "/?x=1"] {
            assert!(
                matches!(challenge_token(broken), Err(Error::Cloudflare(_))),
                "{broken}"
            );
        }
        Ok(())
    }
}
