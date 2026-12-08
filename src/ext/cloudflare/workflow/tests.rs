//! The standalone Turnstile workflow end to end, against one local server
//! standing in for the EzCaptchaSolver API and for Cloudflare.
//!
//! The challenge workflow is covered in `tests/ext_cloudflare_workflow.rs`;
//! this one lives here because its first page comes from a fixed Cloudflare
//! origin, which only the private entry point can redirect.

use std::net::TcpListener;

use base64::engine::general_purpose::STANDARD;
use mockito::{Matcher, Mock, Server, ServerGuard};
use serde_json::{Value, json};

use super::*;
use crate::ClientConfig;

type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

const UA_157: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/157.0.0.0 Safari/537.36";
const PNG: &[u8] = b"\x89PNG\r\n\x1a\nimage";
const TURNSTILE_PAGE: &str = "<html>turnstile</html>";
const PAGE_PATH: &str =
    r"^/cdn-cgi/challenge-platform/h/b/turnstile/f/av0/rch/[a-z0-9]{5}/0x4AAA/light/fbE/new/normal";
/// The widget's page at Turnstile version `a`, which the service retires.
const RETIRED_PAGE_PATH: &str =
    r"^/cdn-cgi/challenge-platform/h/a/turnstile/f/av0/rch/[a-z0-9]{5}/0x4AAA/light/fbE/new/normal";

/// How one Turnstile run behaves at the probes.
struct Scenario {
    /// Where step 5 points the token probe.
    token_url: String,
    /// What step 6 should receive as `ok_token`.
    ok_token: &'static str,
    /// Content type of the probe image.
    image_type: &'static str,
    /// Whether the run gets past the probes to step 8.
    completes: bool,
}

/// A client whose API calls go to the local server.
fn client(server: &ServerGuard) -> Result<AsyncEzCapSolverClient> {
    AsyncEzCapSolverClient::with_config(
        ClientConfig::default()
            .with_client_key("client-key")
            .with_base_urls(server.url(), server.url()),
    )
}

/// The widget every run solves.
fn widget() -> CloudflareTurnstile {
    CloudflareTurnstile::builder()
        .website_url("https://example.com/login")
        .website_key("0x4AAA")
        .action("login")
        .build()
}

/// Step 1's answer: a Chrome 157 browser.
fn identity() -> Value {
    json!({
        "user_agent": UA_157,
        "sec_ch_ua": "\"Chromium\";v=\"157\"",
        "sec_ch_ua_full_version": "\"157.0.0.0\"",
        "sec_ch_ua_full_version_list": "\"Chromium\";v=\"157.0.0.0\"",
        "accept_language": "en-US,en;q=0.9",
        "sec_ch_ua_platform_version": "\"15.0.0\""
    })
}

/// Matches a `CloudFlareTaskProxyless` step carrying at least `fields`.
fn step(number: u8, fields: Value) -> Matcher {
    let mut task = json!({"type": "CloudFlareTaskProxyless", "step": number});
    if let (Some(task), Some(fields)) = (task.as_object_mut(), fields.as_object()) {
        task.extend(fields.clone());
    }
    Matcher::PartialJson(json!({ "task": task }))
}

/// Answers one step on the synchronous endpoint, expecting it `hits` times.
async fn answer(server: &mut ServerGuard, task: Matcher, solution: Value, hits: usize) -> Mock {
    server
        .mock("POST", "/createSyncTask")
        .match_body(task)
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(json!({"errorId": 0, "status": "ready", "solution": solution}).to_string())
        .expect(hits)
        .create_async()
        .await
}

/// Refuses one step on the synchronous endpoint with an error code.
async fn refuse(server: &mut ServerGuard, task: Matcher, code: &str) -> Mock {
    server
        .mock("POST", "/createSyncTask")
        .match_body(task)
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({"errorId": 1, "errorCode": code, "errorDescription": "not supported"})
                .to_string(),
        )
        .create_async()
        .await
}

/// A local port nothing listens on.
fn closed_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .map(|address| address.port())
        .unwrap_or(9)
}

/// Every API step and Cloudflare endpoint one run touches.
async fn turnstile_site(server: &mut ServerGuard, scenario: Scenario) -> Vec<Mock> {
    let url = server.url();
    let later = usize::from(scenario.completes);
    // The token probe runs after the image probe, and only reaches this server
    // when step 5 points it here.
    let token_hits = usize::from(scenario.completes && scenario.token_url.starts_with(&url));
    let script = json!({
        "payload": {"s": 4},
        "second_flow_url": format!("{url}/flow/2"),
        "TurnstilecH": "ts-ch",
        "encodePayload": "enc-4"
    });
    let page_url = format!(
        r#""first_flow_data_5s_turnPageUrl":"{}{}\?lang=auto""#,
        regex::escape(&url),
        &PAGE_PATH[1..]
    );

    vec![
        answer(server, step(1, json!({})), identity(), 1).await,
        answer(server, step(10, json!({})), json!({"now_version": "b"}), 1).await,
        server
            .mock("GET", Matcher::Regex(PAGE_PATH.to_owned()))
            .with_body(TURNSTILE_PAGE)
            .create_async()
            .await,
        answer(
            server,
            Matcher::AllOf(vec![
                step(
                    4,
                    json!({
                        "action": "login",
                        "cdata": "",
                        "turnstile_page": STANDARD.encode(TURNSTILE_PAGE),
                        "websiteURL": "https://example.com/login"
                    }),
                ),
                Matcher::Regex(page_url),
            ]),
            script.clone(),
            1,
        )
        .await,
        server
            .mock("POST", "/flow/2")
            .match_body("enc-4")
            .with_body("turnstile-flow-reply")
            .create_async()
            .await,
        answer(
            server,
            step(
                5,
                json!({"turnstile_first_flow": "turnstile-flow-reply", "turnstile_script": script}),
            ),
            json!({
                "payload": {"s": 5},
                "token_url": scenario.token_url,
                "status_url": format!("{url}/probe/status"),
                "socket": false,
                "png_url": format!("{url}/probe/image.png")
            }),
            1,
        )
        .await,
        server.mock("GET", "/probe/status").create_async().await,
        server
            .mock("GET", "/probe/image.png")
            .with_header("content-type", scenario.image_type)
            .with_body(PNG)
            .create_async()
            .await,
        server
            .mock("GET", "/probe/token")
            .with_header("cf-chl-peek", " peek ")
            .expect(token_hits)
            .create_async()
            .await,
        answer(
            server,
            step(
                6,
                json!({
                    "turnstile_first_flow_data_payload": {"s": 5},
                    "png_base64": STANDARD.encode(PNG),
                    "ok_token": scenario.ok_token,
                    "status": "status_200",
                    "turnstile_script_payload": {"s": 4}
                }),
            ),
            json!({"payload": {"s": 6}, "encodePayload": "enc-6"}),
            later,
        )
        .await,
        server
            .mock("POST", "/flow/2")
            .match_body("enc-6")
            .with_body("big-array-reply")
            .expect(later)
            .create_async()
            .await,
        answer(server, step(7, json!({})), json!({}), 0).await,
        // The whole task, so a 5-second payload sneaking in fails the match.
        answer(
            server,
            Matcher::Json(json!({
                "clientKey": "client-key",
                "task": {
                    "type": "CloudFlareTaskProxyless",
                    "step": 8,
                    "small_flow": "big-array-reply",
                    "turnstile_script_payload": {"s": 4},
                    "big_array_payload": {"s": 6}
                }
            })),
            json!({"encodePayload": "0.token-value"}),
            later,
        )
        .await,
    ]
}

#[tokio::test]
async fn a_turnstile_run_returns_the_step_8_token() -> TestResult {
    let mut server = Server::new_async().await;
    let url = server.url();
    let mocks = turnstile_site(
        &mut server,
        Scenario {
            token_url: format!("{url}/probe/token"),
            ok_token: "peek",
            image_type: "image/png",
            completes: true,
        },
    )
    .await;

    let token = client(&server)?
        .turnstile_workflow_at(&widget(), &url)
        .await?;
    assert_eq!(token.token, "0.token-value");
    assert_eq!(token.browser.user_agent, UA_157);
    for mock in &mocks {
        mock.assert_async().await;
    }
    Ok(())
}

#[tokio::test]
async fn a_broken_token_probe_still_finishes_the_run() -> TestResult {
    let mut server = Server::new_async().await;
    let url = server.url();
    let mocks = turnstile_site(
        &mut server,
        Scenario {
            token_url: format!("http://127.0.0.1:{}/probe/token", closed_port()),
            ok_token: "",
            image_type: "image/png",
            completes: true,
        },
    )
    .await;

    let token = client(&server)?
        .turnstile_workflow_at(&widget(), &url)
        .await?;
    assert_eq!(token.token, "0.token-value");
    for mock in &mocks {
        mock.assert_async().await;
    }
    Ok(())
}

#[tokio::test]
async fn a_probe_image_that_is_not_a_png_fails_the_run() -> TestResult {
    let mut server = Server::new_async().await;
    let url = server.url();
    let mocks = turnstile_site(
        &mut server,
        Scenario {
            token_url: format!("{url}/probe/token"),
            ok_token: "peek",
            image_type: "text/html; charset=utf-8",
            completes: false,
        },
    )
    .await;

    let result = client(&server)?
        .turnstile_workflow_at(&widget(), &url)
        .await;
    assert!(
        matches!(&result, Err(Error::Cloudflare(message)) if message.contains("text/html")),
        "{result:?}"
    );
    for mock in &mocks {
        mock.assert_async().await;
    }
    Ok(())
}

#[tokio::test]
async fn steps_1_and_10_are_asked_once_per_client() -> TestResult {
    let mut server = Server::new_async().await;
    let mocks = [
        answer(&mut server, step(1, json!({})), identity(), 1).await,
        answer(
            &mut server,
            step(10, json!({})),
            json!({"now_version": "b"}),
            1,
        )
        .await,
    ];

    let client = client(&server)?;
    // A clone shares what the original asked for.
    for client in [client.clone(), client] {
        assert_eq!(client.cloudflare_browser().await?.user_agent, UA_157);
        assert_eq!(*client.cloudflare_turnstile_version().await?, "b");
    }
    for mock in &mocks {
        mock.assert_async().await;
    }
    Ok(())
}

#[tokio::test]
async fn a_retired_turnstile_version_is_replaced_and_the_widget_retried_once() -> TestResult {
    let mut server = Server::new_async().await;
    let url = server.url();
    // Mocks answer in the order they were made, each until it has its hits:
    // step 10 names `a` first, and `turnstile_site` has it name `b` next.
    let mut mocks = vec![
        answer(
            &mut server,
            step(10, json!({})),
            json!({"now_version": "a"}),
            1,
        )
        .await,
        server
            .mock("GET", Matcher::Regex(RETIRED_PAGE_PATH.to_owned()))
            .with_body(TURNSTILE_PAGE)
            .create_async()
            .await,
        refuse(
            &mut server,
            Matcher::AllOf(vec![
                step(4, json!({})),
                Matcher::Regex("/h/a/turnstile/".to_owned()),
            ]),
            "Cloudflare_TURNSTILE_VERSION_NOT_SUPPORTED",
        )
        .await,
    ];
    // Its step 1 expects one hit: the retry keeps the browser.
    mocks.extend(
        turnstile_site(
            &mut server,
            Scenario {
                token_url: format!("{url}/probe/token"),
                ok_token: "peek",
                image_type: "image/png",
                completes: true,
            },
        )
        .await,
    );

    let token = client(&server)?
        .turnstile_workflow_at(&widget(), &url)
        .await?;
    assert_eq!(token.token, "0.token-value");
    for mock in &mocks {
        mock.assert_async().await;
    }
    Ok(())
}
