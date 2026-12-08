//! Demonstrates how to use EzCaptchaSolver to clear a Cloudflare challenge in
//! one call and get the cookies it leaves.
//!
//! **Task type:** [`CloudFlareTaskProxyless`], every step run inside the call.
//!
//! Needs the `cf` feature:
//!
//! ```text
//! cargo run --example cloudflare_challenge_workflow --features cf
//! ```
//!
//! The call tells a 5-second challenge from a JSD one itself. The service never
//! visits the site: the call asks it which browser to present, then sends every
//! request to the site and to Cloudflare itself, through `EZCAPTCHA_PROXY` when
//! it is set, with that browser's headers and TLS fingerprint. Keep using the
//! same browser and IP for the requests that carry the cookies.
//!
//! For detailed usage instructions, see the
//! [official EzCaptchaSolver documentation](https://docs.ezxlabs.com/docs/captcha/api).

use ezcapsolver::{
    AsyncEzCapSolverClient,
    ext::{CloudflareChallenge, CloudflareOutcome},
};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let client = AsyncEzCapSolverClient::with_client_key("YOUR_API_KEY")?;

    let challenge = CloudflareChallenge::builder()
        .target_url("https://example.com/")
        .maybe_proxy(std::env::var("EZCAPTCHA_PROXY").ok())
        .build();

    match client
        .solve_cloudflare_challenge_workflow(&challenge)
        .await?
    {
        CloudflareOutcome::Passed(clearance) => {
            for (name, value) in &clearance.cookies {
                println!("Cookie:     {name}={value}");
            }
            println!("User-Agent: {}", clearance.browser.user_agent);
            println!("Body:       {} bytes", clearance.body.len());
        }
        CloudflareOutcome::NotTriggered => println!("Challenge:  none on this page"),
    }

    println!("Balance:    {}", client.balance().await?);
    Ok(())
}
