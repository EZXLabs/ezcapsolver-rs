//! Demonstrates how to use EzCaptchaSolver to get the token of a standalone
//! Cloudflare Turnstile challenge, through your own session.
//!
//! **Task type:** [`CloudFlareTaskProxyless`], every step run inside the call.
//!
//! Needs the `cf` feature:
//!
//! ```text
//! cargo run --example cloudflare_turnstile_challenge --features cf
//! ```
//!
//! The service never visits the site, and the SDK does not open sessions. You
//! build the lkrequest client and session, the client with the TLS fingerprint
//! of the browser the service names, the session through `EZCAPTCHA_PROXY`
//! when it is set and with redirects off. The call loads and works through the
//! widget on Cloudflare with it. Submit the token with the same browser's
//! headers.
//!
//! For detailed usage instructions, see the
//! [official EzCaptchaSolver documentation](https://docs.ezxlabs.com/docs/captcha/api).

use ezcapsolver::{
    AsyncEzCapSolverClient,
    ext::lkrequest::{self, RedirectPolicy, preset},
};
use tracing::Level;
use tracing_subscriber::{filter::Targets, prelude::*};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Show the SDK's logs, down to every step of the flow. Scoped to this
    // crate: a global DEBUG also turns on the HTTP stack's own output. Raise it
    // to `Level::TRACE` to add request and response bodies.
    tracing_subscriber::registry()
        .with(tracing_subscriber::fmt::layer())
        .with(Targets::new().with_target("ezcapsolver", Level::DEBUG))
        .init();

    // Your own lkrequest client. Its fingerprint has to match the Chrome
    // version in the User-Agent the service names: Chrome 157 here.
    let http = lkrequest::Client::builder()
        .preset(preset::chrome_157())
        .build();
    // Redirects stay off, as the workflows expect.
    let mut session = http.session().redirect_policy(RedirectPolicy::None);
    if let Ok(proxy) = std::env::var("EZCAPTCHA_PROXY") {
        session = session.proxy(&proxy);
    }
    let session = session.build();

    let client = AsyncEzCapSolverClient::with_client_key("YOUR_API_KEY")?;
    // Pass an empty `action` or `cdata` when the widget sets none.
    let token = client
        .solve_cloudflare_turnstile_challenge(
            &session,
            "https://example.com/login",
            "0x4AAAAAAA...",
            "login",
            "",
        )
        .await?;
    println!(
        "Token:      {}...",
        token.token.chars().take(64).collect::<String>()
    );
    println!("User-Agent: {}", token.browser.user_agent);
    println!("Balance:    {}", client.balance().await?);
    Ok(())
}
