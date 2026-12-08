//! The Cloudflare challenge workflow end to end, against one local server
//! standing in for the protected site, Cloudflare and the EzCaptchaSolver API.
#![cfg(feature = "cf")]

use std::collections::BTreeMap;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use ezcapsolver::{
    AsyncEzCapSolverClient, ClientConfig, Error,
    ext::{CloudflareChallenge, CloudflareOutcome},
};
use mockito::{Matcher, Mock, Server, ServerGuard};
use serde_json::{Value, json};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const UA_157: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/157.0.0.0 Safari/537.36";
const PNG: &[u8] = b"\x89PNG\r\n\x1a\nimage";
const TURNSTILE_PAGE: &str = "<html>turnstile</html>";
const CHALLENGE_SCRIPT_PATH: &str = "/cdn-cgi/challenge-platform/h/b/orchestrate/chl_page/v1";

/// A 5-second challenge page, cut down to what the flow reads.
const FIVE_SECOND_PAGE: &str = r#"<html><head><title>Just a moment...</title></head><body><script>(function(){window._cf_chl_opt = {cvId: '3',cZone: 'example.com',cType: 'managed',cRay: 'ray123',cH: 'ch-value',cUPMDTk: "\/?__cf_chl_tk=tk123",cFPWv: 'b',cITimeS: '1733650000',cTplC: 0,fa: "\/?__cf_chl_f_tk=fa123",md: 'md-value',mdrd: 'mdrd-value'};var cpo = document.createElement('script');cpo.src = '/cdn-cgi/challenge-platform/h/b/orchestrate/chl_page/v1?ray=ray123';history.replaceState(null, null, "\/?__cf_chl_rt_tk=rt123" + window._cf_chl_opt.cOgUHash);document.getElementsByTagName('head')[0].appendChild(cpo);}());</script></body></html>"#;

/// A JSD challenge page, cut down to what the flow reads.
const JSD_PAGE: &str = "<html><script>window.__CF$cv$params={r:'ray9',t:'MTcz'};</script></html>";
/// Where the JSD submission goes.
const JSD_SUBMIT_PATH: &str = "/cdn-cgi/challenge-platform/h/b/jsd/r/ray9";
/// Error code of a step refusing a browser the service retired.
const UA_NOT_SUPPORTED: &str = "Cloudflare_UA_NOT_SUPPORTED";

/// The options object of [`FIVE_SECOND_PAGE`] as compact JSON, in source order.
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

/// A challenge run against the local server's root page.
fn challenge(server: &ServerGuard) -> CloudflareChallenge {
    CloudflareChallenge::builder()
        .target_url(format!("{}/", server.url()))
        .build()
}

/// Step 1's answer: a browser with the given user agent.
fn identity(user_agent: &str) -> Value {
    json!({
        "user_agent": user_agent,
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

/// [`JSD_PAGE`] at `/` and the script it loads, expecting `runs` loads.
async fn jsd_pages(server: &mut ServerGuard, runs: usize) -> Vec<Mock> {
    vec![
        server
            .mock("GET", "/")
            .with_body(JSD_PAGE)
            .expect(runs)
            .create_async()
            .await,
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

/// The `main_body` steps 2, 3, 4 and 9 must receive for [`FIVE_SECOND_PAGE`].
fn main_body(url: &str) -> Value {
    json!({
        "payload": STANDARD.encode(OPTIONS_JSON),
        "url": format!("{CHALLENGE_SCRIPT_PATH}?ray=ray123"),
        "cH": "ch-value",
        "cUPMDTk": "/?__cf_chl_tk=tk123",
        "concat_historyReplaceState": format!("{url}/?__cf_chl_rt_tk=rt123")
    })
}

/// How the big-array post and the final submission of a 5-second run answer.
struct FiveSecond {
    /// Reply to posting the step-6 payload.
    big_array_reply: String,
    /// Status of the final submission.
    verdict_status: usize,
    /// Body of the final submission.
    verdict_body: &'static str,
}

/// Every page, Cloudflare endpoint and API step one 5-second run touches.
async fn five_second_site(server: &mut ServerGuard, run: FiveSecond) -> Vec<Mock> {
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
        answer(server, step(1, json!({})), identity(UA_157), 1).await,
        // Cloudflare serves its challenge with an error status.
        server
            .mock("GET", "/")
            .with_status(403)
            .with_header("set-cookie", "__cf_bm=bm1; Path=/")
            .with_body(FIVE_SECOND_PAGE)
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

#[tokio::test]
async fn a_five_second_page_is_cleared() -> TestResult {
    let mut server = Server::new_async().await;
    let mocks = five_second_site(
        &mut server,
        FiveSecond {
            big_array_reply: "big-array-reply".to_owned(),
            verdict_status: 200,
            verdict_body: "<html>welcome</html>",
        },
    )
    .await;

    let outcome = client(&server)?
        .solve_cloudflare_challenge_workflow(&challenge(&server))
        .await?;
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
    assert_eq!(clearance.browser.user_agent, UA_157);
    assert_all(&mocks).await;
    Ok(())
}

#[tokio::test]
async fn a_long_big_array_reply_runs_the_click_step() -> TestResult {
    let mut server = Server::new_async().await;
    let mocks = five_second_site(
        &mut server,
        FiveSecond {
            big_array_reply: "x".repeat(12_000),
            verdict_status: 200,
            verdict_body: "<html>welcome</html>",
        },
    )
    .await;

    let outcome = client(&server)?
        .solve_cloudflare_challenge_workflow(&challenge(&server))
        .await?;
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
    let mocks = five_second_site(
        &mut server,
        FiveSecond {
            big_array_reply: "big-array-reply".to_owned(),
            verdict_status: 403,
            verdict_body: "<html><title>Just a moment...</title></html>",
        },
    )
    .await;

    let result = client(&server)?
        .solve_cloudflare_challenge_workflow(&challenge(&server))
        .await;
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
    let mut mocks = jsd_pages(&mut server, 1).await;
    mocks.extend([
        answer(&mut server, step(1, json!({})), identity(UA_157), 1).await,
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

    let outcome = client(&server)?
        .solve_cloudflare_challenge_workflow(&challenge(&server))
        .await?;
    let CloudflareOutcome::Passed(clearance) = outcome else {
        panic!("want a pass, got {outcome:?}");
    };
    assert_eq!(
        clearance.cookies,
        BTreeMap::from([("cf_clearance".to_owned(), "clear-jsd".to_owned())])
    );
    assert_eq!(clearance.body, "");
    assert_all(&mocks).await;
    Ok(())
}

#[tokio::test]
async fn a_page_without_a_challenge_costs_only_the_identity_step() -> TestResult {
    let mut server = Server::new_async().await;
    let mocks = vec![
        answer(&mut server, step(1, json!({})), identity(UA_157), 1).await,
        server
            .mock("GET", "/")
            .with_body("<html>ok</html>")
            .create_async()
            .await,
        answer(
            &mut server,
            Matcher::Regex(r#""step":(?:[2-9]|1[01])\b"#.to_owned()),
            json!({}),
            0,
        )
        .await,
    ];

    let outcome = client(&server)?
        .solve_cloudflare_challenge_workflow(&challenge(&server))
        .await?;
    assert_eq!(outcome, CloudflareOutcome::NotTriggered);
    assert_all(&mocks).await;
    Ok(())
}

#[tokio::test]
async fn an_unsupported_chrome_version_stops_before_the_site_and_is_not_kept() -> TestResult {
    let mut server = Server::new_async().await;
    let ua_99 = UA_157.replace("Chrome/157", "Chrome/99");
    let mocks = vec![
        answer(&mut server, step(1, json!({})), identity(&ua_99), 2).await,
        server.mock("GET", "/").expect(0).create_async().await,
    ];

    // Each run asks step 1 again: keeping the browser would fail every run
    // before any step could report it retired.
    let client = client(&server)?;
    for _ in 0..2 {
        let result = client
            .solve_cloudflare_challenge_workflow(&challenge(&server))
            .await;
        assert!(
            matches!(&result, Err(Error::Cloudflare(message)) if message.contains("99")),
            "{result:?}"
        );
    }
    assert_all(&mocks).await;
    Ok(())
}

#[tokio::test]
async fn later_runs_reuse_the_browser_of_the_first() -> TestResult {
    let mut server = Server::new_async().await;
    let mocks = vec![
        answer(&mut server, step(1, json!({})), identity(UA_157), 1).await,
        server
            .mock("GET", "/")
            .with_body("<html>ok</html>")
            .expect(2)
            .create_async()
            .await,
    ];

    let client = client(&server)?;
    // A clone shares what the original asked for.
    for client in [client.clone(), client] {
        let outcome = client
            .solve_cloudflare_challenge_workflow(&challenge(&server))
            .await?;
        assert_eq!(outcome, CloudflareOutcome::NotTriggered);
    }
    assert_all(&mocks).await;
    Ok(())
}

#[tokio::test]
async fn a_retired_browser_is_replaced_and_the_run_retried_once() -> TestResult {
    let mut server = Server::new_async().await;
    let url = server.url();
    let ua_158 = UA_157.replace("Chrome/157", "Chrome/158");
    // Mocks answer in the order they were made, each until it has its hits.
    let mut mocks = jsd_pages(&mut server, 2).await;
    mocks.extend([
        answer(&mut server, step(1, json!({})), identity(UA_157), 1).await,
        answer(&mut server, step(1, json!({})), identity(&ua_158), 1).await,
        refuse(&mut server, step(11, json!({})), UA_NOT_SUPPORTED, 1).await,
        answer(&mut server, step(11, json!({})), jsd_submission(&url), 1).await,
        server.mock("POST", JSD_SUBMIT_PATH).create_async().await,
    ]);

    let outcome = client(&server)?
        .solve_cloudflare_challenge_workflow(&challenge(&server))
        .await?;
    let CloudflareOutcome::Passed(clearance) = outcome else {
        panic!("want a pass, got {outcome:?}");
    };
    assert_eq!(clearance.browser.user_agent, ua_158);
    assert_all(&mocks).await;
    Ok(())
}

#[tokio::test]
async fn a_browser_refused_again_after_the_retry_fails_the_run() -> TestResult {
    let mut server = Server::new_async().await;
    let ua_158 = UA_157.replace("Chrome/157", "Chrome/158");
    // A third step 1 would land on the second mock and break its one hit.
    let mut mocks = jsd_pages(&mut server, 2).await;
    mocks.extend([
        answer(&mut server, step(1, json!({})), identity(UA_157), 1).await,
        answer(&mut server, step(1, json!({})), identity(&ua_158), 1).await,
        refuse(&mut server, step(11, json!({})), UA_NOT_SUPPORTED, 2).await,
        server
            .mock("POST", JSD_SUBMIT_PATH)
            .expect(0)
            .create_async()
            .await,
    ]);

    let result = client(&server)?
        .solve_cloudflare_challenge_workflow(&challenge(&server))
        .await;
    assert!(
        matches!(&result, Err(Error::EzError(error)) if error.error_code.as_deref() == Some(UA_NOT_SUPPORTED)),
        "{result:?}"
    );
    assert_all(&mocks).await;
    Ok(())
}

#[test]
fn the_challenge_workflow_future_is_send() -> ezcapsolver::Result<()> {
    let client =
        AsyncEzCapSolverClient::with_config(ClientConfig::default().with_client_key("client-key"))?;
    let challenge = CloudflareChallenge::builder()
        .target_url("https://example.com/")
        .build();
    drop(assert_send(
        client.solve_cloudflare_challenge_workflow(&challenge),
    ));
    Ok(())
}
