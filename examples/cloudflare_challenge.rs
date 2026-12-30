//! Demonstrates how to use EzCaptchaSolver to clear a Cloudflare challenge on
//! a page you fetch, through your own session.
//!
//! **Task type:** [`CloudFlareTaskProxyless`], every step run inside the call.
//!
//! Needs the `cf` feature:
//!
//! ```text
//! cargo run --example cloudflare_challenge --features cf
//! ```
//!
//! Fetch the page through your lkrequest session as the browser the service
//! names, then hand the session, the address and the page to the call. The
//! cookies it earns stay in the session, so keep using it for the site.
//!
//! For detailed usage instructions, see the
//! [official EzCaptchaSolver documentation](https://docs.ezxlabs.com/docs/captcha/api).

use std::time::Duration;

use ezcapsolver::{
    AsyncEzCapSolverClient,
    ext::{
        CloudflareOutcome,
        lkrequest::{self, RedirectPolicy, preset},
    },
};
use tracing::Level;
use tracing_subscriber::{filter::Targets, prelude::*};

const WEBSITE_URL: &str = "https://example.com/";

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Show the SDK's logs, down to every step of the flow. Scoped to this
    // crate: a global DEBUG also turns on the HTTP stack's own output. Raise it
    // to `Level::TRACE` to add request and response bodies.
    tracing_subscriber::registry()
        .with(tracing_subscriber::fmt::layer())
        .with(Targets::new().with_target("ezcapsolver", Level::DEBUG))
        .init();

    // The TLS fingerprint has to match the Chrome version in the User-Agent the
    // service names (Chrome 157 here). Redirects stay off: the flow reads some
    // of them itself.
    let http = lkrequest::Client::builder()
        .preset(preset::chrome_157())
        .build();
    let mut session = http.session().redirect_policy(RedirectPolicy::None);
    if let Ok(proxy) = std::env::var("EZCAPTCHA_PROXY") {
        session = session.proxy(&proxy);
    }
    let session = session.build();

    let client = AsyncEzCapSolverClient::with_client_key("YOUR_API_KEY")?;
    let browser = client.cloudflare_browser().await?;
    let headers = [
        ("sec-ch-ua", browser.sec_ch_ua.as_str()),
        ("sec-ch-ua-mobile", "?0"),
        (
            "sec-ch-ua-full-version",
            browser.sec_ch_ua_full_version.as_str(),
        ),
        ("sec-ch-ua-arch", "\"x86\""),
        ("sec-ch-ua-platform", "\"Windows\""),
        (
            "sec-ch-ua-platform-version",
            browser.sec_ch_ua_platform_version.as_str(),
        ),
        ("sec-ch-ua-model", "\"\""),
        ("sec-ch-ua-bitness", "\"64\""),
        (
            "sec-ch-ua-full-version-list",
            browser.sec_ch_ua_full_version_list.as_str(),
        ),
        ("upgrade-insecure-requests", "1"),
        ("user-agent", browser.user_agent.as_str()),
        (
            "accept",
            "text/html,application/xhtml+xml,application/xml;q=0.9,image/jxl,image/avif,image/webp,image/apng,*/*;q=0.8,application/signed-exchange;v=b3;q=0.7",
        ),
        ("sec-fetch-site", "none"),
        ("sec-fetch-mode", "navigate"),
        ("sec-fetch-user", "?1"),
        ("sec-fetch-dest", "document"),
        ("accept-encoding", "gzip, deflate, br, zstd"),
        ("accept-language", browser.accept_language.as_str()),
        ("priority", "u=0, i"),
    ];
    // Fetch the target site page
    let page = session
        .get(WEBSITE_URL)
        .headers_ordered(headers)
        .header_order(headers.iter().map(|(name, _)| *name).collect())
        .timeout(Duration::from_secs(30))
        .send()
        .await?;
    // Solve task challenges
    match client
        .solve_cloudflare_challenge(&session, WEBSITE_URL, page.text()?)
        .await?
    {
        CloudflareOutcome::Passed(clearance) => {
            println!("Cookies:    {:?}", clearance.cookies);
            println!("User-Agent: {}", clearance.browser.user_agent);
            println!(
                "Body:       {}",
                clearance.body.chars().take(100).collect::<String>()
            );
        }
        CloudflareOutcome::NotTriggered => println!("Challenge:  none on this page"),
    }

    println!("Balance:    {}", client.balance().await?);
    Ok(())
}
