//! The Cloudflare challenge workflow end to end, against one local server
//! standing in for the protected site, Cloudflare and the EzCaptchaSolver API.
#![cfg(feature = "cf")]

use std::collections::BTreeMap;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use ezcapsolver::{
    AsyncEzCapSolverClient, ClientConfig, Error,
    ext::{
        CloudflareOutcome,
        lkrequest::{self, RedirectPolicy, Session},
    },
};
use mockito::{Matcher, Mock, Server, ServerGuard};
use serde_json::{Value, json};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const PNG: &[u8] = b"\x89PNG\r\n\x1a\nimage";
const TURNSTILE_PAGE: &str = "<html>turnstile</html>";
const CHALLENGE_SCRIPT_PATH: &str = "/cdn-cgi/challenge-platform/h/b/orchestrate/chl_page/v1";

/// A challenge page, cut down to what the flow reads.
const CHALLENGE_PAGE: &str = r#"<html><head><title>Just a moment...</title></head><body><script>(function(){window._cf_chl_opt = {cvId: '3',cZone: 'example.com',cType: 'managed',cRay: 'ray123',cH: 'ch-value',cUPMDTk: "\/?__cf_chl_tk=tk123",cFPWv: 'b',cITimeS: '1733650000',cTplC: 0,fa: "\/?__cf_chl_f_tk=fa123",md: 'md-value',mdrd: 'mdrd-value'};var cpo = document.createElement('script');cpo.src = '/cdn-cgi/challenge-platform/h/b/orchestrate/chl_page/v1?ray=ray123';history.replaceState(null, null, "\/?__cf_chl_rt_tk=rt123" + window._cf_chl_opt.cOgUHash);document.getElementsByTagName('head')[0].appendChild(cpo);}());</script></body></html>"#;

/// A JSD challenge page, cut down to what the flow reads.
const JSD_PAGE: &str = "<html><script>window.__CF$cv$params={r:'ray9',t:'MTcz'};</script></html>";
/// Where the JSD submission goes.
const JSD_SUBMIT_PATH: &str = "/cdn-cgi/challenge-platform/h/b/jsd/r/ray9";
/// Error code of a step refusing a browser the service retired.
const UA_NOT_SUPPORTED: &str = "Cloudflare_UA_NOT_SUPPORTED";

/// The options object of [`CHALLENGE_PAGE`] as compact JSON, in source order.
const OPTIONS_JSON: &str = r#"{"cvId":"3","cZone":"example.com","cType":"managed","cRay":"ray123","cH":"ch-value","cUPMDTk":"/?__cf_chl_tk=tk123","cFPWv":"b","cITimeS":"1733650000","cTplC":0,"fa":"/?__cf_chl_f_tk=fa123","md":"md-value","mdrd":"mdrd-value"}"#;

/// Requires a future to be `Send`, so callers can spawn it.
fn assert_send<T: Send>(future: T) -> T {
    future
}

/// A client whose API calls go to the local server.
fn client(server: &ServerGuard) -> ezcapsolver::Result<AsyncEzCapSolverClient> {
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

/// The local server's root page, where every challenge sits.
fn website_url(server: &ServerGuard) -> String {
    format!("{}/", server.url())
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

/// Refuses a step on the synchronous endpoint with an error code, expecting it
/// `hits` times.
async fn refuse(server: &mut ServerGuard, task: Matcher, code: &str, hits: usize) -> Mock {
    server
        .mock("POST", "/createSyncTask")
        .match_body(task)
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({"errorId": 1, "errorCode": code, "errorDescription": "not supported"})
                .to_string(),
        )
        .expect(hits)
        .create_async()
        .await
}

/// The script [`JSD_PAGE`] loads, expecting `runs` loads.
async fn jsd_script(server: &mut ServerGuard, runs: usize) -> Vec<Mock> {
    vec![
        server
            .mock("GET", "/cdn-cgi/challenge-platform/scripts/jsd/main.js")
            .match_query(Matcher::UrlEncoded("ray".to_owned(), "ray9".to_owned()))
            .with_status(302)
            .with_header(
                "location",
                "/cdn-cgi/challenge-platform/h/b/scripts/jsd/abc/main.js",
            )
            .expect(runs)
            .create_async()
            .await,
        server
            .mock(
                "GET",
                "/cdn-cgi/challenge-platform/h/b/scripts/jsd/abc/main.js",
            )
            .with_body("jsd-script")
            .expect(runs)
            .create_async()
            .await,
    ]
}

/// Step 11's answer for [`JSD_PAGE`].
fn jsd_submission(url: &str) -> Value {
    json!({
        "finally_url": format!("{url}{JSD_SUBMIT_PATH}"),
        "encodePayload": "jsd-payload"
    })
}

/// The `main_body` steps 2, 3, 4 and 9 must receive for [`CHALLENGE_PAGE`].
fn main_body(url: &str) -> Value {
    json!({
        "payload": STANDARD.encode(OPTIONS_JSON),
        "url": format!("{CHALLENGE_SCRIPT_PATH}?ray=ray123"),
        "cH": "ch-value",
        "cUPMDTk": "/?__cf_chl_tk=tk123",
        "concat_historyReplaceState": format!("{url}/?__cf_chl_rt_tk=rt123")
    })
}

/// How the big-array post and the final submission of a challenge-page run
/// answer.
struct ChallengeRun {
    /// Reply to posting the step-6 payload.
    big_array_reply: String,
    /// Status of the final submission.
    verdict_status: usize,
    /// Body of the final submission.
    verdict_body: &'static str,
}

/// Every page, Cloudflare endpoint and API step one challenge-page run touches.
async fn challenge_site(server: &mut ServerGuard, run: ChallengeRun) -> Vec<Mock> {
    let url = server.url();
    let clicks = usize::from(run.big_array_reply.chars().count() >= 12_000);
    let small_flow = if clicks == 1 {
        "click-reply".to_owned()
    } else {
        run.big_array_reply.clone()
    };
    let script = json!({
        "payload": {"s": 4},
        "second_flow_url": format!("{url}/flow/2"),
        "TurnstilecH": "ts-ch",
        "encodePayload": "enc-4"
    });

    vec![
        answer(server, step(1, json!({})), identity(157), 1).await,
        // The caller fetches the page; Cloudflare serves its challenge with an
        // error status.
        server
            .mock("GET", "/")
            .with_status(403)
            .with_header("set-cookie", "__cf_bm=bm1; Path=/")
            .with_body(CHALLENGE_PAGE)
            .create_async()
            .await,
        server
            .mock("GET", Matcher::Regex(format!("^{CHALLENGE_SCRIPT_PATH}")))
            .with_body("challenge-script")
            .create_async()
            .await,
        answer(
            server,
            step(
                2,
                json!({
                    "websiteURL": format!("{url}/"),
                    "sec_ch_ua_full_version": "\"157.0.0.0\"",
                    "first_script_text": STANDARD.encode("challenge-script"),
                    "main_body": main_body(&url)
                }),
            ),
            json!({"payload": {"s": 2}, "first_flow_url": format!("{url}/flow/1"), "encodePayload": "enc-2"}),
            1,
        )
        .await,
        // The jar's cookie rides in the empty Cookie header the flow sends.
        server
            .mock("POST", "/flow/1")
            .match_body("enc-2")
            .match_header("cf-chl", "ch-value")
            .match_header("cookie", Matcher::Regex("__cf_bm=bm1".to_owned()))
            .with_body("first-flow-reply")
            .create_async()
            .await,
        answer(
            server,
            step(
                3,
                json!({
                    "first_flow_5s": "first-flow-reply",
                    "websiteURL": format!("{url}/"),
                    "script_5s_payload": {"s": 2},
                    "script_5s_first_flow_url": format!("{url}/flow/1"),
                    "main_body": main_body(&url)
                }),
            ),
            json!({"payload": {"s": 3}, "turnPageUrl": format!("{url}/turnstile")}),
            1,
        )
        .await,
        server
            .mock("GET", "/turnstile")
            .with_body(TURNSTILE_PAGE)
            .create_async()
            .await,
        answer(
            server,
            step(
                4,
                json!({
                    "turnstile_page": STANDARD.encode(TURNSTILE_PAGE),
                    "first_flow_data_5s_payload": {"s": 3},
                    "first_flow_data_5s_turnPageUrl": format!("{url}/turnstile"),
                    "main_body": main_body(&url)
                }),
            ),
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
                "token_url": format!("{url}/probe/token"),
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
            .with_header("content-type", "image/png")
            .with_body(PNG)
            .create_async()
            .await,
        server
            .mock("GET", "/probe/token")
            .with_header("cf-chl-peek", "peek")
            .create_async()
            .await,
        answer(
            server,
            step(
                6,
                json!({"ok_token": "peek", "status": "status_200", "png_base64": STANDARD.encode(PNG)}),
            ),
            json!({"payload": {"s": 6}, "encodePayload": "enc-6"}),
            1,
        )
        .await,
        server
            .mock("POST", "/flow/2")
            .match_body("enc-6")
            .with_body(run.big_array_reply.clone())
            .create_async()
            .await,
        answer(
            server,
            step(
                7,
                json!({"big_array_response": run.big_array_reply, "big_array_payload": {"s": 6}}),
            ),
            json!({"encodePayload": "enc-7"}),
            clicks,
        )
        .await,
        server
            .mock("POST", "/flow/2")
            .match_body("enc-7")
            .with_body("click-reply")
            .expect(clicks)
            .create_async()
            .await,
        answer(
            server,
            step(
                8,
                json!({
                    "small_flow": small_flow,
                    "is_click": clicks == 1,
                    "first_flow_data_5s_payload": {"s": 3},
                    "script_5s_payload": {"s": 2},
                    "turnstile_script_payload": {"s": 4},
                    "big_array_payload": {"s": 6}
                }),
            ),
            json!({"encodePayload": "enc-8"}),
            1,
        )
        .await,
        server
            .mock("POST", "/flow/1")
            .match_body("enc-8")
            .with_body("small-array-reply")
            .create_async()
            .await,
        answer(
            server,
            step(
                9,
                json!({"small_array_response": "small-array-reply", "script_5s_payload": {"s": 2}}),
            ),
            json!({"encodePayload": "md=abc&r=1"}),
            1,
        )
        .await,
        server
            .mock("POST", "/")
            .match_body("md=abc&r=1")
            .match_header("referer", format!("{url}/?__cf_chl_tk=tk123").as_str())
            .with_status(run.verdict_status)
            .with_header("set-cookie", "cf_clearance=clear1; Path=/")
            .with_body(run.verdict_body)
            .create_async()
            .await,
    ]
}

/// Checks that every mock was hit as often as expected.
async fn assert_all(mocks: &[Mock]) {
    for mock in mocks {
        mock.assert_async().await;
    }
}

/// Fetches the challenge page through a new session, the way a caller would,
/// and runs the challenge workflow on it with that session.
///
/// The outer error is the page fetch failing; the inner result is the
/// workflow's.
async fn clear_challenge_page(
    server: &ServerGuard,
) -> Result<ezcapsolver::Result<CloudflareOutcome>, Box<dyn std::error::Error>> {
    let session = session();
    let url = website_url(server);
    let page = session.get(&url).send().await?;
    let html = String::from_utf8_lossy(page.bytes()).into_owned();
    Ok(client(server)?
        .solve_cloudflare_challenge(&session, &url, &html)
        .await)
}

#[tokio::test]
async fn a_challenge_page_is_cleared() -> TestResult {
    let mut server = Server::new_async().await;
    let mocks = challenge_site(
        &mut server,
        ChallengeRun {
            big_array_reply: "big-array-reply".to_owned(),
            verdict_status: 200,
            verdict_body: "<html>welcome</html>",
        },
    )
    .await;

    let outcome = clear_challenge_page(&server).await??;
    let CloudflareOutcome::Passed(clearance) = outcome else {
        panic!("want a pass, got {outcome:?}");
    };
    assert_eq!(
        clearance.cookies,
        BTreeMap::from([
            ("__cf_bm".to_owned(), "bm1".to_owned()),
            ("cf_clearance".to_owned(), "clear1".to_owned()),
        ])
    );
    assert_eq!(clearance.body, "<html>welcome</html>");
    assert_eq!(clearance.browser.user_agent, user_agent(157));
    assert_all(&mocks).await;
    Ok(())
}

#[tokio::test]
async fn a_long_big_array_reply_runs_the_click_step() -> TestResult {
    let mut server = Server::new_async().await;
    let mocks = challenge_site(
        &mut server,
        ChallengeRun {
            big_array_reply: "x".repeat(12_000),
            verdict_status: 200,
            verdict_body: "<html>welcome</html>",
        },
    )
    .await;

    let outcome = clear_challenge_page(&server).await??;
    assert!(
        matches!(outcome, CloudflareOutcome::Passed(_)),
        "{outcome:?}"
    );
    assert_all(&mocks).await;
    Ok(())
}

#[tokio::test]
async fn a_rejected_submission_is_reported() -> TestResult {
    let mut server = Server::new_async().await;
    let mocks = challenge_site(
        &mut server,
        ChallengeRun {
            big_array_reply: "big-array-reply".to_owned(),
            verdict_status: 403,
            verdict_body: "<html><title>Just a moment...</title></html>",
        },
    )
    .await;

    let result = clear_challenge_page(&server).await?;
    assert!(
        matches!(&result, Err(Error::Cloudflare(message)) if message.contains("not cleared")),
        "{result:?}"
    );
    assert_all(&mocks).await;
    Ok(())
}

#[tokio::test]
async fn a_jsd_page_is_cleared() -> TestResult {
    let mut server = Server::new_async().await;
    let url = server.url();
    let mut mocks = jsd_script(&mut server, 1).await;
    mocks.extend([
        answer(&mut server, step(1, json!({})), identity(157), 1).await,
        // The whole task, so a field the step does not take fails the match.
        answer(
            &mut server,
            Matcher::Json(json!({
                "clientKey": "client-key",
                "task": {
                    "type": "CloudFlareTaskProxyless",
                    "step": 11,
                    "sec_ch_ua_full_version": "\"157.0.0.0\"",
                    "jsd_page": {
                        "params_r": "ray9",
                        "params_t": "MTcz",
                        "params_api": false,
                        "script_text": STANDARD.encode("jsd-script")
                    },
                    "websiteURL": format!("{url}/"),
                    "is_precursor": false
                }
            })),
            jsd_submission(&url),
            1,
        )
        .await,
        server
            .mock("POST", JSD_SUBMIT_PATH)
            .match_body("jsd-payload")
            .with_header("set-cookie", "cf_clearance=clear-jsd; Path=/")
            .create_async()
            .await,
    ]);

    let session = session();
    let outcome = client(&server)?
        .solve_cloudflare_challenge(&session, &website_url(&server), JSD_PAGE)
        .await?;
    let CloudflareOutcome::Passed(clearance) = outcome else {
        panic!("want a pass, got {outcome:?}");
    };
    assert_eq!(
        clearance.cookies,
        BTreeMap::from([("cf_clearance".to_owned(), "clear-jsd".to_owned())])
    );
    assert_eq!(clearance.body, "");
    // The session keeps the cookies too.
    assert_eq!(
        session.get_cookies(&website_url(&server)),
        vec![("cf_clearance".to_owned(), "clear-jsd".to_owned())]
    );
    assert_all(&mocks).await;
    Ok(())
}

/// `path` on the local server, under a host name other than the one the site
/// uses: another origin, yet a request there still reaches the server.
fn elsewhere(server: &ServerGuard, path: &str) -> String {
    format!("localhost:{}{path}", server.socket_address().port())
}

/// A mock that fails the test if anything requests `/internal`.
async fn untouched_internal(server: &mut ServerGuard) -> Mock {
    server
        .mock("GET", "/internal")
        .expect(0)
        .create_async()
        .await
}

#[tokio::test]
async fn a_challenge_page_aiming_its_script_off_the_site_sends_nothing() -> TestResult {
    let mut server = Server::new_async().await;
    let mocks = vec![
        answer(&mut server, step(1, json!({})), identity(157), 1).await,
        untouched_internal(&mut server).await,
        answer(&mut server, step(2, json!({})), json!({}), 0).await,
    ];
    // Appended to the origin as text, this would make it userinfo.
    let literal = format!("@{}", elsewhere(&server, "/internal"));
    let page = CHALLENGE_PAGE.replace(&format!("{CHALLENGE_SCRIPT_PATH}?ray=ray123"), &literal);

    let result = client(&server)?
        .solve_cloudflare_challenge(&session(), &website_url(&server), &page)
        .await;
    assert!(
        matches!(&result, Err(Error::Cloudflare(message)) if message.contains("challenge script address is not a path")),
        "{result:?}"
    );
    assert_all(&mocks).await;
    Ok(())
}

#[tokio::test]
async fn a_jsd_script_redirect_off_the_site_is_not_followed() -> TestResult {
    let mut server = Server::new_async().await;
    let url = server.url();
    let internal = elsewhere(&server, "/internal");
    let port = server.socket_address().port();
    let locations = [
        format!("http://{internal}"),
        format!("//{internal}"),
        format!("/\\{internal}"),
        format!("{url}@{internal}"),
        format!("https://127.0.0.1:{port}/internal"),
        format!("http://127.0.0.1:{}/internal", port.wrapping_add(1)),
    ];
    let session = session();
    for location in locations {
        let mocks = vec![
            server
                .mock("GET", "/cdn-cgi/challenge-platform/scripts/jsd/main.js")
                .match_query(Matcher::UrlEncoded("ray".to_owned(), "ray9".to_owned()))
                .with_status(302)
                .with_header("location", &location)
                .create_async()
                .await,
            answer(&mut server, step(1, json!({})), identity(157), 1).await,
            untouched_internal(&mut server).await,
            answer(&mut server, step(11, json!({})), json!({}), 0).await,
        ];

        let result = client(&server)?
            .solve_cloudflare_challenge(&session, &website_url(&server), JSD_PAGE)
            .await;
        assert!(
            matches!(&result, Err(Error::Cloudflare(message)) if message.contains("redirects off the site's origin")),
            "{location}: {result:?}"
        );
        assert_all(&mocks).await;
        server.reset();
    }
    Ok(())
}

#[tokio::test]
async fn an_absolute_jsd_redirect_on_the_site_is_followed() -> TestResult {
    let mut server = Server::new_async().await;
    let url = server.url();
    let mocks = vec![
        server
            .mock("GET", "/cdn-cgi/challenge-platform/scripts/jsd/main.js")
            .match_query(Matcher::UrlEncoded("ray".to_owned(), "ray9".to_owned()))
            .with_status(302)
            .with_header(
                "location",
                &format!("{url}/cdn-cgi/challenge-platform/h/b/scripts/jsd/abc/main.js"),
            )
            .create_async()
            .await,
        server
            .mock(
                "GET",
                "/cdn-cgi/challenge-platform/h/b/scripts/jsd/abc/main.js",
            )
            .with_body("jsd-script")
            .create_async()
            .await,
        answer(&mut server, step(1, json!({})), identity(157), 1).await,
        answer(&mut server, step(11, json!({})), jsd_submission(&url), 1).await,
        server
            .mock("POST", JSD_SUBMIT_PATH)
            .match_body("jsd-payload")
            .create_async()
            .await,
    ];

    let outcome = client(&server)?
        .solve_cloudflare_challenge(&session(), &website_url(&server), JSD_PAGE)
        .await?;
    assert!(
        matches!(outcome, CloudflareOutcome::Passed(_)),
        "{outcome:?}"
    );
    assert_all(&mocks).await;
    Ok(())
}

#[tokio::test]
async fn a_page_without_a_challenge_costs_nothing() -> TestResult {
    let mut server = Server::new_async().await;
    let mocks = vec![
        answer(
            &mut server,
            Matcher::Regex(r#""step":\d+"#.to_owned()),
            json!({}),
            0,
        )
        .await,
    ];

    let outcome = client(&server)?
        .solve_cloudflare_challenge(&session(), &website_url(&server), "<html>ok</html>")
        .await?;
    assert_eq!(outcome, CloudflareOutcome::NotTriggered);
    assert_all(&mocks).await;
    Ok(())
}

#[tokio::test]
async fn the_workflows_present_the_browser_of_one_step_1() -> TestResult {
    let mut server = Server::new_async().await;
    let url = server.url();
    let mut mocks = jsd_script(&mut server, 2).await;
    mocks.extend([
        answer(&mut server, step(1, json!({})), identity(157), 1).await,
        answer(&mut server, step(11, json!({})), jsd_submission(&url), 2).await,
        server
            .mock("POST", JSD_SUBMIT_PATH)
            .expect(2)
            .create_async()
            .await,
    ]);

    let client = client(&server)?;
    let session = session();
    let browser = client.cloudflare_browser().await?;
    // A clone shares what the original asked for.
    for client in [client.clone(), client] {
        let outcome = client
            .solve_cloudflare_challenge(&session, &website_url(&server), JSD_PAGE)
            .await?;
        let CloudflareOutcome::Passed(clearance) = outcome else {
            panic!("want a pass, got {outcome:?}");
        };
        assert_eq!(clearance.browser, browser);
    }
    assert_all(&mocks).await;
    Ok(())
}

#[tokio::test]
async fn a_retired_browser_is_dropped_and_the_error_returned() -> TestResult {
    let mut server = Server::new_async().await;
    let url = server.url();
    let mut mocks = jsd_script(&mut server, 2).await;
    mocks.extend([
        answer(&mut server, step(1, json!({})), identity(157), 1).await,
        answer(&mut server, step(1, json!({})), identity(158), 1).await,
        refuse(
            &mut server,
            step(11, json!({"sec_ch_ua_full_version": "\"157.0.0.0\""})),
            UA_NOT_SUPPORTED,
            1,
        )
        .await,
        answer(
            &mut server,
            step(11, json!({"sec_ch_ua_full_version": "\"158.0.0.0\""})),
            jsd_submission(&url),
            1,
        )
        .await,
        server.mock("POST", JSD_SUBMIT_PATH).create_async().await,
    ]);

    let client = client(&server)?;
    let session = session();
    let result = client
        .solve_cloudflare_challenge(&session, &website_url(&server), JSD_PAGE)
        .await;
    assert!(
        matches!(&result, Err(Error::EzError(error)) if error.error_code.as_deref() == Some(UA_NOT_SUPPORTED)),
        "{result:?}"
    );
    // The page and the session are the caller's, so the run is not retried,
    // but the next browser comes from a new step 1, and a run with it passes.
    assert_eq!(
        client.cloudflare_browser().await?.user_agent,
        user_agent(158)
    );
    let outcome = client
        .solve_cloudflare_challenge(&session, &website_url(&server), JSD_PAGE)
        .await?;
    let CloudflareOutcome::Passed(clearance) = outcome else {
        panic!("want a pass, got {outcome:?}");
    };
    assert_eq!(clearance.browser.user_agent, user_agent(158));
    assert_all(&mocks).await;
    Ok(())
}

#[tokio::test]
async fn an_unusable_address_fails_before_any_task() -> TestResult {
    let mut server = Server::new_async().await;
    let mocks = vec![
        answer(
            &mut server,
            Matcher::Regex(r#""step":\d+"#.to_owned()),
            json!({}),
            0,
        )
        .await,
    ];

    let client = client(&server)?;
    let session = session();
    let challenge = client
        .solve_cloudflare_challenge(&session, "example.com/login", JSD_PAGE)
        .await;
    let turnstile = client
        .solve_cloudflare_turnstile_challenge(&session, "ftp://example.com/", "0x4AAA", "", "")
        .await;
    for result in [challenge.map(|_| ()), turnstile.map(|_| ())] {
        assert!(
            matches!(&result, Err(Error::Cloudflare(message)) if message.contains("website_url")),
            "{result:?}"
        );
    }
    assert_all(&mocks).await;
    Ok(())
}

#[tokio::test]
async fn the_workflow_futures_are_send() -> ezcapsolver::Result<()> {
    let client =
        AsyncEzCapSolverClient::with_config(ClientConfig::default().with_client_key("client-key"))?;
    let session = session();
    drop(assert_send(client.cloudflare_browser()));
    drop(assert_send(client.solve_cloudflare_challenge(
        &session,
        "https://example.com/",
        JSD_PAGE,
    )));
    drop(assert_send(client.solve_cloudflare_turnstile_challenge(
        &session,
        "https://example.com/login",
        "0x4AAA",
        "",
        "",
    )));
    Ok(())
}
