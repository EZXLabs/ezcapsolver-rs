//! The standalone Turnstile workflow end to end, against one local server
//! standing in for the EzCaptchaSolver API and for Cloudflare.
//!
//! The challenge workflow is covered in `tests/ext_cloudflare_workflow.rs`;
//! this one lives here because its widget page comes from a fixed Cloudflare
//! origin, which only the private entry point can redirect.

use std::{
    net::TcpListener,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use base64::engine::general_purpose::STANDARD;
use lkrequest::RedirectPolicy;
use mockito::{Matcher, Mock, Server, ServerGuard};
use serde_json::{Value, json};
use tracing::subscriber::DefaultGuard;

use super::*;
use crate::ClientConfig;

type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

const PNG: &[u8] = b"\x89PNG\r\n\x1a\nimage";
const TURNSTILE_PAGE: &str = "<html>turnstile</html>";
/// The page the widget sits on.
const WEBSITE_URL: &str = "https://example.com/login";

/// How one Turnstile run behaves at the probes.
struct Scenario {
    /// The Turnstile version step 10 names.
    version: &'static str,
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

/// A session the way a caller builds one, with redirects off.
fn session() -> Session {
    lkrequest::Client::builder()
        .build()
        .session()
        .redirect_policy(RedirectPolicy::None)
        .build()
}

/// The widget every run solves.
fn widget() -> Widget<'static> {
    Widget {
        website_key: "0x4AAA",
        action: "login",
        cdata: "",
    }
}

/// The path of the widget's page at Turnstile version `version`, as a regex.
fn page_path(version: &str) -> String {
    format!(
        r"^/cdn-cgi/challenge-platform/h/{version}/turnstile/f/av0/rch/[a-z0-9]{{5}}/0x4AAA/light/fbE/new/normal"
    )
}

/// The user agent of Chrome `major`.
fn user_agent(major: u16) -> String {
    format!(
        "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{major}.0.0.0 Safari/537.36"
    )
}

/// Step 1's answer: a Chrome `major` browser.
fn identity(major: u16) -> Value {
    json!({
        "user_agent": user_agent(major),
        "sec_ch_ua": format!("\"Chromium\";v=\"{major}\""),
        "sec_ch_ua_full_version": format!("\"{major}.0.0.0\""),
        "sec_ch_ua_full_version_list": format!("\"Chromium\";v=\"{major}.0.0.0\""),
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

/// Serves the widget's page at Turnstile version `version`, and refuses step
/// 4 on it with `code`.
async fn refused_page(server: &mut ServerGuard, version: &str, code: &str) -> [Mock; 2] {
    [
        server
            .mock("GET", Matcher::Regex(page_path(version)))
            .with_body(TURNSTILE_PAGE)
            .create_async()
            .await,
        refuse(
            server,
            Matcher::AllOf(vec![
                step(4, json!({})),
                Matcher::Regex(format!("/h/{version}/turnstile/")),
            ]),
            code,
        )
        .await,
    ]
}

/// Whether `result` is the service refusing a step with error code `code`.
fn refused<T>(result: &Result<T>, code: &str) -> bool {
    matches!(result, Err(Error::EzError(error)) if error.error_code.as_deref() == Some(code))
}

/// A local port nothing listens on.
fn closed_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .map(|address| address.port())
        .unwrap_or(9)
}

/// What this crate logs at warning level or above while a capture is on.
#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl Logs {
    /// Collects every event on this thread until the guard drops.
    fn capture(&self) -> DefaultGuard {
        let logs = self.clone();
        tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_writer(move || logs.clone())
                .with_ansi(false)
                .with_max_level(tracing::Level::WARN)
                .finish(),
        )
    }

    /// The lines this crate wrote.
    fn lines(&self) -> Vec<String> {
        let written = self.0.lock().expect("the log buffer").clone();
        String::from_utf8_lossy(&written)
            .lines()
            .filter(|line| line.contains("ezcapsolver"))
            .map(str::to_owned)
            .collect()
    }
}

impl std::io::Write for Logs {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .expect("the log buffer")
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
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
    let path = page_path(scenario.version);
    let page_url = format!(
        r#""first_flow_data_5s_turnPageUrl":"{}{}\?lang=auto""#,
        regex::escape(&url),
        &path[1..]
    );

    vec![
        answer(server, step(1, json!({})), identity(157), 1).await,
        answer(
            server,
            step(10, json!({})),
            json!({"now_version": scenario.version}),
            1,
        )
        .await,
        server
            .mock("GET", Matcher::Regex(path))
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
        // The whole task, so a challenge payload sneaking in fails the match.
        answer(
            server,
            Matcher::Json(json!({
                "clientKey": "client-key",
                "task": {
                    "type": "CloudFlareTaskProxyless",
                    "step": 8,
                    "small_flow": "big-array-reply",
                    "is_click": false,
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

/// A run that gets through the probes to step 8, at Turnstile version
/// `version`, with a token probe this server answers.
fn completing(url: &str, version: &'static str) -> Scenario {
    Scenario {
        version,
        token_url: format!("{url}/probe/token"),
        ok_token: "peek",
        image_type: "image/png",
        completes: true,
    }
}

/// Checks that every mock was hit as often as expected.
async fn assert_all(mocks: &[Mock]) {
    for mock in mocks {
        mock.assert_async().await;
    }
}

#[tokio::test]
async fn a_turnstile_run_returns_the_step_8_token() -> TestResult {
    let mut server = Server::new_async().await;
    let url = server.url();
    let mocks = turnstile_site(&mut server, completing(&url, "b")).await;

    let token = client(&server)?
        .turnstile_challenge_at(&session(), WEBSITE_URL, &widget(), &url)
        .await?;
    assert_eq!(token.token, "0.token-value");
    assert_eq!(token.browser.user_agent, user_agent(157));
    assert_all(&mocks).await;
    Ok(())
}

/// Notes when the big-array post and step 8 arrive.
///
/// Its mocks are created before the site's, so they answer those two requests
/// in place of the site's own.
struct Step8Timing {
    /// Each noted request, with when it arrived.
    served: Arc<Mutex<Vec<(&'static str, Instant)>>>,
    /// The big-array post, and step 8 carrying at least the given fields.
    mocks: [Mock; 2],
}

impl Step8Timing {
    /// Starts noting; step 8 matches only when it carries `step_8`.
    async fn start(server: &mut ServerGuard, step_8: Value) -> Self {
        let served: Arc<Mutex<Vec<(&'static str, Instant)>>> = Arc::default();
        // Answers with `body`, noting under `name` when it did.
        let noted = |name: &'static str, body: String| {
            let served = Arc::clone(&served);
            move |_: &mockito::Request| {
                served
                    .lock()
                    .expect("the served log")
                    .push((name, Instant::now()));
                body.clone().into_bytes()
            }
        };
        let big_array = server
            .mock("POST", "/flow/2")
            .match_body("enc-6")
            .with_body_from_request(noted("big array", "big-array-reply".to_owned()))
            .create_async()
            .await;
        let small_flow = server
            .mock("POST", "/createSyncTask")
            .match_body(step(8, step_8))
            .with_header("content-type", "application/json")
            .with_body_from_request(noted(
                "step 8",
                json!({"errorId": 0, "status": "ready", "solution": {"encodePayload": "0.token-value"}})
                    .to_string(),
            ))
            .create_async()
            .await;
        Self {
            served,
            mocks: [big_array, small_flow],
        }
    }

    /// How long after the big-array reply step 8 was asked, once both came,
    /// in that order.
    async fn gap(&self) -> Duration {
        assert_all(&self.mocks).await;
        let served = self.served.lock().expect("the served log").clone();
        let names: Vec<_> = served.iter().map(|(name, _)| *name).collect();
        assert_eq!(names, ["big array", "step 8"]);
        served[1].1.duration_since(served[0].1)
    }
}

#[tokio::test]
async fn a_challenge_page_waits_before_step_8() -> TestResult {
    let mut server = Server::new_async().await;
    let url = server.url();
    let first_flow_payload = json!({"s": 3});
    let script_payload = json!({"s": 2});
    // A challenge page's steps 4 and 8 carry its payloads. Created before the
    // site, so they answer in place of the standalone widget's.
    let _script = answer(
        &mut server,
        step(4, json!({"first_flow_data_5s_payload": first_flow_payload})),
        json!({
            "payload": {"s": 4},
            "second_flow_url": format!("{url}/flow/2"),
            "TurnstilecH": "ts-ch",
            "encodePayload": "enc-4"
        }),
        1,
    )
    .await;
    let timing = Step8Timing::start(
        &mut server,
        json!({
            "first_flow_data_5s_payload": first_flow_payload,
            "script_5s_payload": script_payload
        }),
    )
    .await;
    let _site = turnstile_site(&mut server, completing(&url, "b")).await;

    let client = client(&server)?;
    let identity = client.cloudflare_browser().await?;
    let session = session();
    let main_body = CloudflareMainBody::default();
    let page_url = format!(
        "{url}/cdn-cgi/challenge-platform/h/b/turnstile/f/av0/rch/abc12/0x4AAA/light/fbE/new/normal"
    );
    client
        .turnstile_core(
            &Browser::new(&session, &identity),
            TurnstileRun {
                website_url: WEBSITE_URL,
                page_url: &page_url,
                mode: TurnstileMode::Challenge {
                    main_body: &main_body,
                    first_flow_payload: &first_flow_payload,
                    script_payload: &script_payload,
                },
            },
        )
        .await?;

    let gap = timing.gap().await;
    assert!(
        gap >= SMALL_FLOW_DELAY,
        "step 8 was asked {gap:?} after the big-array reply, want at least {SMALL_FLOW_DELAY:?}"
    );
    Ok(())
}

#[tokio::test]
async fn a_standalone_turnstile_goes_straight_to_step_8() -> TestResult {
    let mut server = Server::new_async().await;
    let url = server.url();
    let timing = Step8Timing::start(&mut server, json!({})).await;
    let _site = turnstile_site(&mut server, completing(&url, "b")).await;

    let token = client(&server)?
        .turnstile_challenge_at(&session(), WEBSITE_URL, &widget(), &url)
        .await?;
    assert_eq!(token.token, "0.token-value");
    let gap = timing.gap().await;
    assert!(
        gap < SMALL_FLOW_DELAY,
        "step 8 was asked {gap:?} after the big-array reply, want no pause"
    );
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
            ..completing(&url, "b")
        },
    )
    .await;

    let token = client(&server)?
        .turnstile_challenge_at(&session(), WEBSITE_URL, &widget(), &url)
        .await?;
    assert_eq!(token.token, "0.token-value");
    assert_all(&mocks).await;
    Ok(())
}

#[tokio::test]
async fn a_probe_image_that_is_not_a_png_fails_the_run() -> TestResult {
    let mut server = Server::new_async().await;
    let url = server.url();
    let mocks = turnstile_site(
        &mut server,
        Scenario {
            image_type: "text/html; charset=utf-8",
            completes: false,
            ..completing(&url, "b")
        },
    )
    .await;

    let result = client(&server)?
        .turnstile_challenge_at(&session(), WEBSITE_URL, &widget(), &url)
        .await;
    assert!(
        matches!(&result, Err(Error::Cloudflare(message)) if message.contains("text/html")),
        "{result:?}"
    );
    assert_all(&mocks).await;
    Ok(())
}

#[tokio::test]
async fn steps_1_and_10_are_asked_once_per_client() -> TestResult {
    let mut server = Server::new_async().await;
    let mocks = [
        answer(&mut server, step(1, json!({})), identity(157), 1).await,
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
        assert_eq!(
            client.cloudflare_browser().await?.user_agent,
            user_agent(157)
        );
        assert_eq!(*client.cloudflare_turnstile_version().await?, "b");
    }
    assert_all(&mocks).await;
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
    ];
    mocks.extend(refused_page(&mut server, "a", TURNSTILE_VERSION_NOT_SUPPORTED).await);
    // Its step 1 expects one hit: the retry keeps the browser.
    mocks.extend(turnstile_site(&mut server, completing(&url, "b")).await);

    let token = client(&server)?
        .turnstile_challenge_at(&session(), WEBSITE_URL, &widget(), &url)
        .await?;
    assert_eq!(token.token, "0.token-value");
    assert_all(&mocks).await;
    Ok(())
}

#[tokio::test]
async fn a_turnstile_version_refused_on_the_retry_is_dropped_too() -> TestResult {
    let mut server = Server::new_async().await;
    let url = server.url();
    // Step 10 names `a`, then `b`, and `turnstile_site` has it name `c` last.
    let mut mocks = Vec::new();
    for version in ["a", "b"] {
        mocks.push(
            answer(
                &mut server,
                step(10, json!({})),
                json!({"now_version": version}),
                1,
            )
            .await,
        );
        mocks.extend(refused_page(&mut server, version, TURNSTILE_VERSION_NOT_SUPPORTED).await);
    }
    mocks.extend(turnstile_site(&mut server, completing(&url, "c")).await);

    let client = client(&server)?;
    let session = session();
    let first = client
        .turnstile_challenge_at(&session, WEBSITE_URL, &widget(), &url)
        .await;
    assert!(
        refused(&first, TURNSTILE_VERSION_NOT_SUPPORTED),
        "{first:?}"
    );
    // One retry, not a loop; and the next run starts from a new step 10.
    let token = client
        .turnstile_challenge_at(&session, WEBSITE_URL, &widget(), &url)
        .await?;
    assert_eq!(token.token, "0.token-value");
    assert_all(&mocks).await;
    Ok(())
}

#[tokio::test]
async fn a_retired_browser_in_a_turnstile_run_is_dropped_too() -> TestResult {
    let mut server = Server::new_async().await;
    let url = server.url();
    let mut mocks = vec![
        answer(&mut server, step(1, json!({})), identity(157), 1).await,
        answer(&mut server, step(1, json!({})), identity(158), 1).await,
        answer(
            &mut server,
            step(10, json!({})),
            json!({"now_version": "b"}),
            1,
        )
        .await,
    ];
    mocks.extend(refused_page(&mut server, "b", UA_NOT_SUPPORTED).await);

    let client = client(&server)?;
    let result = client
        .turnstile_challenge_at(&session(), WEBSITE_URL, &widget(), &url)
        .await;
    assert!(refused(&result, UA_NOT_SUPPORTED), "{result:?}");
    // Not retried, and the Turnstile version stays kept, but the browser is
    // asked for again.
    assert_eq!(
        client.cloudflare_browser().await?.user_agent,
        user_agent(158)
    );
    assert_eq!(*client.cloudflare_turnstile_version().await?, "b");
    assert_all(&mocks).await;
    Ok(())
}

#[tokio::test]
async fn a_failed_step_is_logged_with_its_number() -> TestResult {
    let mut server = Server::new_async().await;
    let url = server.url();
    let mut mocks = vec![
        answer(&mut server, step(1, json!({})), identity(157), 1).await,
        answer(
            &mut server,
            step(10, json!({})),
            json!({"now_version": "b"}),
            1,
        )
        .await,
    ];
    mocks.extend(refused_page(&mut server, "b", "ERROR_SERVICE_UNAVAILABLE").await);
    let logs = Logs::default();
    let _capture = logs.capture();

    let result = client(&server)?
        .turnstile_challenge_at(&session(), WEBSITE_URL, &widget(), &url)
        .await;
    assert!(refused(&result, "ERROR_SERVICE_UNAVAILABLE"), "{result:?}");
    // The error does not say which step it came from; the log does, once.
    let lines = logs.lines();
    assert!(
        matches!(lines.as_slice(), [line] if line.contains("cloudflare step failed")
            && line.contains("step=4")
            && line.contains("ERROR_SERVICE_UNAVAILABLE")),
        "{lines:#?}"
    );
    assert_all(&mocks).await;
    Ok(())
}
