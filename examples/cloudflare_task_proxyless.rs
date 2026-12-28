//! Demonstrates how to use EzCaptchaSolver to get a Cloudflare Turnstile token
//! step by step, without a proxy.
//!
//! **Task type:** [`CloudFlareTaskProxyless`]
//!
//! The service never visits the site here. Every step runs through the
//! synchronous endpoint and answers with what to request next; your own client
//! sends those requests, with the headers from step 1 and a TLS fingerprint
//! that matches that browser. This file walks the standalone Turnstile flow,
//! the shortest of the three:
//!
//! 1. Steps 1 and 10 return the browser to impersonate and the Turnstile path
//!    version. Run them again when a later step reports either unsupported.
//! 2. Load the Turnstile page, built from that version and the site key, and
//!    send it to step 4. Post the bytes its `encode_payload` stands for (it is
//!    base64) to `second_flow_url` as `application/octet-stream`, with
//!    `turnstile_ch` as the `cf-chl` header.
//! 3. Step 5 reads the reply and names three probes. Fetch them, then step 6
//!    builds the big-array payload; post it the same way.
//! 4. A reply of 12 000 characters or more needs step 7's click payload, whose
//!    reply then stands in for it.
//! 5. Step 8 turns the last reply into the token, told whether step 7 ran.
//!
//! A challenge page runs steps 2 to 9 around the same core, and a JSD or
//! precursor page takes step 11 alone; `CloudflareTask` describes both.
//!
//! For detailed usage instructions, see the
//! [official EzCaptchaSolver documentation](https://docs.ezxlabs.com/docs/captcha/api).

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Context;
use ezcapsolver::{AsyncEzCapSolverClient, CloudflareStep, CloudflareTask};

/// The page the widget sits on, with `/` as its path.
const WEBSITE_URL: &str = "https://example.com/";
/// The widget's site key.
const WEBSITE_KEY: &str = "0x4AAAAAAA...";
/// The widget's `action`; an empty string when it sets none.
const ACTION: &str = "login";
/// The widget's `cdata`; an empty string when it sets none.
const CDATA: &str = "";
/// Reply length, in characters, from which step 7 is needed.
const CLICK_THRESHOLD: usize = 12_000;

// What your own client captures between the steps.
/// The Turnstile page, base64-encoded.
const TURNSTILE_PAGE_B64: &str = "base64_encoded_turnstile_page";
/// The reply to posting step 4's payload.
const FIRST_FLOW_REPLY: &str = "reply_to_the_step_4_payload";
/// The image at `png_url`, base64-encoded.
const PNG_B64: &str = "base64_encoded_png";
/// The `desc` of the image's `Server-Timing` header; an empty string when it has none.
const SERVER_TIMING_DESC: &str = "";
/// The `cf-chl-peek` header of `token_url`; an empty string when it is absent.
const OK_TOKEN: &str = "";
/// The `cf-chl-request-receipt` header of `status_url`; an empty string when it is absent.
const PROBE_STATUS: &str = "";
/// The reply to posting step 6's payload.
const BIG_ARRAY_REPLY: &str = "reply_to_the_step_6_payload";
/// The reply to posting step 7's payload.
const CLICK_REPLY: &str = "reply_to_the_step_7_payload";

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let client = AsyncEzCapSolverClient::with_client_key("YOUR_API_KEY")?;

    // Steps 1 and 10: the browser to impersonate, and the Turnstile version.
    let browser = client
        .sync_solve_cloudflare_task_proxyless(&CloudflareTask::ua_version())
        .await?
        .solution;
    println!(
        "User-Agent: {}",
        browser.user_agent.as_deref().unwrap_or("-")
    );
    let now_version = client
        .sync_solve_cloudflare_task_proxyless(&CloudflareTask::turnstile_version())
        .await?
        .solution
        .now_version
        .context("step 10 returned no Turnstile version")?;

    // Load this page with your own client, then hand it to step 4.
    let page_url = format!(
        "https://challenges.cloudflare.com/cdn-cgi/challenge-platform/h/{now_version}\
         /turnstile/f/av0/rch/{}/{WEBSITE_KEY}/light/fbE/new/normal?lang=auto",
        random_segment(),
    );
    let script = client
        .sync_solve_cloudflare_task_proxyless(
            &CloudflareTask::builder()
                .step(CloudflareStep::TURNSTILE_SCRIPT)
                .website_url(WEBSITE_URL)
                .turnstile_page(TURNSTILE_PAGE_B64)
                .first_flow_data_5s_turn_page_url(&page_url)
                // Both go out, even when the widget sets neither.
                .action(ACTION)
                .cdata(CDATA)
                .build(),
        )
        .await?
        .solution
        .to_turnstile_script()
        .context("step 4 left out part of the Turnstile script")?;
    // Post the bytes `script.encode_payload` stands for (base64-decode it) to
    // this URL, with `script.turnstile_ch` as the `cf-chl` header.
    println!("Flow URL:   {}", script.second_flow_url);

    // Step 5: what to probe before the big-array payload.
    let probes = client
        .sync_solve_cloudflare_task_proxyless(
            &CloudflareTask::builder()
                .step(CloudflareStep::TURNSTILE_FIRST_FLOW)
                .website_url(WEBSITE_URL)
                .turnstile_first_flow(FIRST_FLOW_REPLY)
                .first_flow_data_5s_turn_page_url(&page_url)
                .turnstile_script(script.clone())
                .build(),
        )
        .await?
        .solution;
    // Fetch `png_url`, `token_url` and `status_url` for the next four values.
    println!("Image:      {}", probes.png_url.as_deref().unwrap_or("-"));

    // Step 6: the big-array payload, posted the same way as step 4's.
    let big_array = client
        .sync_solve_cloudflare_task_proxyless(
            &CloudflareTask::builder()
                .step(CloudflareStep::BIG_ARRAY_PAYLOAD)
                .maybe_turnstile_first_flow_data_payload(probes.payload)
                .png_base64(PNG_B64)
                .server_timing_desc(SERVER_TIMING_DESC)
                .ok_token(OK_TOKEN)
                .status(PROBE_STATUS)
                .turnstile_script_payload(script.payload.clone())
                .build(),
        )
        .await?
        .solution;

    // Step 7, only for a long reply: a click payload, whose reply stands in.
    let mut last_reply = BIG_ARRAY_REPLY;
    let clicked = BIG_ARRAY_REPLY.chars().count() >= CLICK_THRESHOLD;
    if clicked {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let click_payload = client
            .sync_solve_cloudflare_task_proxyless(
                &CloudflareTask::builder()
                    .step(CloudflareStep::CLICK_PAYLOAD)
                    .big_array_response(BIG_ARRAY_REPLY)
                    .maybe_big_array_payload(big_array.payload.clone())
                    .first_flow_data_5s_turn_page_url(&page_url)
                    .turnstile_script(script.clone())
                    .build(),
            )
            .await?
            .solution
            .encode_payload
            .context("step 7 returned no payload")?;
        // Post it the same way, and carry on with its reply.
        println!("Click:      {} characters", click_payload.len());
        last_reply = CLICK_REPLY;
    }

    // Step 8: the token, from the last reply and whether step 7 ran.
    let token = client
        .sync_solve_cloudflare_task_proxyless(
            &CloudflareTask::builder()
                .step(CloudflareStep::SMALL_FLOW)
                .small_flow(last_reply)
                .is_click(clicked)
                .turnstile_script_payload(script.payload)
                .maybe_big_array_payload(big_array.payload)
                .build(),
        )
        .await?
        .solution
        .encode_payload
        .context("step 8 returned no token")?;
    println!(
        "Token:      {}...",
        token.chars().take(64).collect::<String>()
    );

    println!("Balance:    {}", client.balance().await?);
    Ok(())
}

/// Five characters from `[a-z0-9]`: the random segment of a Turnstile page URL.
fn random_segment() -> String {
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let mut seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    (0..5)
        .map(|_| {
            let index = (seed % 36) as usize;
            seed /= 36;
            char::from(ALPHABET[index])
        })
        .collect()
}
