//! Demonstrates how to use EzCaptchaSolver to get a token for a standalone
//! Cloudflare Turnstile widget in one call.
//!
//! **Task type:** [`CloudFlareTaskProxyless`], every step run inside the call.
//!
//! Needs the `cf` feature:
//!
//! ```text
//! cargo run --example cloudflare_turnstile_workflow --features cf
//! ```
//!
//! The service never visits the site: the call asks it which browser to
//! present, then loads and works through the widget on Cloudflare itself,
//! through `EZCAPTCHA_PROXY` when it is set, with that browser's headers and
//! TLS fingerprint. Submit the token with the same browser's headers.
//!
//! For detailed usage instructions, see the
//! [official EzCaptchaSolver documentation](https://docs.ezxlabs.com/docs/captcha/api).

use ezcapsolver::{AsyncEzCapSolverClient, ext::CloudflareTurnstile};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let client = AsyncEzCapSolverClient::with_client_key("YOUR_API_KEY")?;

    // Leave `action` and `cdata` unset when the widget has none; they are sent
    // as empty strings.
    let widget = CloudflareTurnstile::builder()
        .website_url("https://example.com/login")
        .website_key("0x4AAAAAAA...")
        .action("login")
        .maybe_proxy(std::env::var("EZCAPTCHA_PROXY").ok())
        .build();

    let token = client.solve_cloudflare_turnstile_workflow(&widget).await?;
    println!(
        "Token:      {}...",
        token.token.chars().take(64).collect::<String>()
    );
    println!("User-Agent: {}", token.browser.user_agent);

    println!("Balance:    {}", client.balance().await?);
    Ok(())
}
