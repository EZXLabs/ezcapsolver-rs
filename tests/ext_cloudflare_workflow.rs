//! What the Cloudflare challenge workflow adds to the reference flow: a page
//! must not aim the caller's session off its site. The workflows themselves
//! have no tests, because they follow the reference flow, which changes often.
//!
//! One local server stands in for the site and the EzCaptchaSolver API, and a
//! second one for another host a page may name. The browser side runs on the
//! real lkrequest library.
#![cfg(feature = "cf")]

use ezcapsolver::{
    AsyncEzCapSolverClient, ClientConfig, Error,
    ext::{
        CloudflareOutcome,
        lkrequest::{self, RedirectPolicy, Session},
    },
};
use mockito::{Matcher, Mock, Server, ServerGuard};
use serde_json::json;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const SCRIPT_PATH: &str = "/cdn-cgi/challenge-platform/h/b/orchestrate/chl_page/v1?ray=8f00aa11";
const HISTORY_PATH: &str = "/?__cf_chl_rt_tk=tok";
const JSD_PAGE: &str =
    "<html><script>window.__CF$cv$params={r:'8f00aa11',t:'MTcwMA=='};</script></html>";
const MAIN_JS_PATH: &str = "/cdn-cgi/challenge-platform/scripts/jsd/main.js?ray=8f00aa11";
const JSD_SCRIPT_PATH: &str = "/cdn-cgi/challenge-platform/h/b/scripts/jsd/1a2b3c/main.js";

/// Addresses that leave the site once appended to it, or once a URL parser
/// reads them. `HOST` stands for the other host.
const OFF_SITE_ADDRESSES: [&str; 10] = [
    "@HOST/v2/keys",
    ":1@HOST/v2/keys",
    "\t@HOST/v2/keys",
    ".attacker.example/x",
    "attacker.example/x",
    ":8080/x",
    "//HOST/v2/keys",
    r"/\HOST/v2/keys",
    "/\t/HOST/v2/keys",
    "http://HOST/v2/keys",
];

/// The site, which also serves the API, another host a page may name, and the
/// mocks that say what each of them should be asked for.
struct World {
    site: ServerGuard,
    other: ServerGuard,
    mocks: Vec<Mock>,
}

impl World {
    /// Starts the site and the other host. The API names a browser at step 1,
    /// once; anything else must be prepared with [`Self::serve`] and
    /// [`Self::refuse`].
    async fn new() -> Self {
        let mut site = Server::new_async().await;
        let other = Server::new_async().await;
        let browser = json!({
            "user_agent": "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/157.0.0.0 Safari/537.36",
            "sec_ch_ua": r#""Chromium";v="157", "Google Chrome";v="157""#,
            "sec_ch_ua_full_version": "157.0.7000.100",
            "sec_ch_ua_full_version_list": r#""Chromium";v="157.0.7000.100""#,
            "accept_language": "en-US,en;q=0.9",
            "sec_ch_ua_platform_version": r#""19.0.0""#
        });
        let step_1 = site
            .mock("POST", "/createSyncTask")
            .match_body(step(1))
            .with_header("content-type", "application/json")
            .with_body(
                json!({"errorId": 0, "taskId": "t", "status": "ready", "solution": browser})
                    .to_string(),
            )
            .expect(1)
            .create_async()
            .await;
        Self {
            site,
            other,
            mocks: vec![step_1],
        }
    }

    /// Puts the other host in place of `HOST`, and the site's host in place of
    /// `SITE`.
    fn fill(&self, address: &str) -> String {
        address
            .replace("HOST", &self.other.host_with_port())
            .replace("SITE", &self.site.host_with_port())
    }

    /// Makes the site answer `GET path`, query included, once, with `status`,
    /// `location` as its `Location` header unless it is empty, and `body`.
    async fn serve(&mut self, path: &str, status: usize, location: &str, body: &str) {
        let mut page = self
            .site
            .mock("GET", path)
            .with_status(status)
            .with_body(body);
        if !location.is_empty() {
            page = page.with_header("location", location);
        }
        self.mocks.push(page.expect(1).create_async().await);
    }

    /// Makes the API refuse step `number`, once.
    async fn refuse(&mut self, number: u8) {
        let refusal = self
            .site
            .mock("POST", "/createSyncTask")
            .match_body(step(number))
            .with_header("content-type", "application/json")
            .with_body(
                json!({"errorId": 1, "errorCode": "ERROR_TEST", "errorDescription": "refused"})
                    .to_string(),
            )
            .expect(1)
            .create_async()
            .await;
        self.mocks.push(refusal);
    }

    /// Runs the challenge workflow on `page`, a page of the site, through a
    /// new session.
    ///
    /// A request the world was not prepared for, to the site, the API or the
    /// other host, lands on a mock that expects none, which [`Self::unmet`]
    /// then names.
    async fn solve(&mut self, page: &str) -> ezcapsolver::Result<CloudflareOutcome> {
        let site_gets = unprepared(&mut self.site, "GET").await;
        let site_posts = unprepared(&mut self.site, "POST").await;
        let other_gets = unprepared(&mut self.other, "GET").await;
        self.mocks.extend([site_gets, site_posts, other_gets]);
        let client = AsyncEzCapSolverClient::with_config(
            ClientConfig::default()
                .with_client_key("client-key")
                .with_base_urls(self.site.url(), self.site.url()),
        )?;
        client
            .solve_cloudflare_challenge(&session(), &format!("{}/", self.site.url()), page)
            .await
    }

    /// The mocks that did not get exactly the requests they expect.
    async fn unmet(&self) -> Vec<String> {
        let mut unmet = Vec::new();
        for mock in &self.mocks {
            if !mock.matched_async().await {
                unmet.push(mock.to_string());
            }
        }
        unmet
    }
}

/// A mock that takes every `method` request to `server` no earlier mock takes,
/// and expects none.
async fn unprepared(server: &mut ServerGuard, method: &str) -> Mock {
    server
        .mock(method, Matcher::Any)
        .expect(0)
        .create_async()
        .await
}

/// Matches a `CloudFlareTaskProxyless` task at step `number`.
fn step(number: u8) -> Matcher {
    Matcher::PartialJson(json!({"task": {"type": "CloudFlareTaskProxyless", "step": number}}))
}

/// A session the way a caller builds one, with redirects off.
fn session() -> Session {
    lkrequest::Client::builder()
        .build()
        .session()
        .redirect_policy(RedirectPolicy::None)
        .build()
}

/// A challenge page naming the two addresses, each as a JavaScript string
/// literal.
fn challenge_page(script_address: &str, history_path: &str) -> serde_json::Result<String> {
    Ok(format!(
        "<html><script>window._cf_chl_opt={{cvId:'3',cZone:'example.com',cType:'managed',\
         cRay:'8f00aa11',cH:'h',cUPMDTk:'/?__cf_chl_tk=tok',cFPWv:'b',cITimeS:'1700000000',\
         fa:'/?__cf_chl_f_tk=tok',md:'m'}};\
         var a=document.createElement('script');a.src={};\
         history.replaceState(null,null,{});</script></html>",
        serde_json::to_string(script_address)?,
        serde_json::to_string(history_path)?,
    ))
}

/// Whether `result` is a Cloudflare error whose message holds `reason`.
fn refused_with(result: &ezcapsolver::Result<CloudflareOutcome>, reason: &str) -> bool {
    matches!(result, Err(Error::Cloudflare(message)) if message.contains(reason))
}

#[tokio::test]
async fn a_script_address_off_the_site_is_refused_before_any_request() -> TestResult {
    let mut failures = Vec::new();
    for address in OFF_SITE_ADDRESSES {
        let mut world = World::new().await;
        let page = challenge_page(&world.fill(address), HISTORY_PATH)?;

        let result = world.solve(&page).await;
        let refused = refused_with(
            &result,
            "challenge script address is not a path on the site",
        );
        let unmet = world.unmet().await;
        if !refused || !unmet.is_empty() {
            failures.push(format!("{address:?}: {result:?}, unmet: {unmet:?}"));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
    Ok(())
}

#[tokio::test]
async fn a_history_path_off_the_site_is_refused_before_any_request() -> TestResult {
    let mut world = World::new().await;
    let page = challenge_page(SCRIPT_PATH, &world.fill(&format!("@HOST{HISTORY_PATH}")))?;

    let result = world.solve(&page).await;
    assert!(
        refused_with(&result, "history path is not a path on the site"),
        "{result:?}"
    );
    let unmet = world.unmet().await;
    assert!(unmet.is_empty(), "{unmet:#?}");
    Ok(())
}

#[tokio::test]
async fn a_script_address_on_the_site_is_loaded_from_the_site() -> TestResult {
    let mut world = World::new().await;
    world.serve(SCRIPT_PATH, 200, "", "the script").await;
    world.refuse(2).await;

    // Step 2 is refused, which ends the run once the script is loaded.
    let result = world
        .solve(&challenge_page(SCRIPT_PATH, HISTORY_PATH)?)
        .await;
    assert!(matches!(result, Err(Error::EzError(_))), "{result:?}");
    let unmet = world.unmet().await;
    assert!(unmet.is_empty(), "{unmet:#?}");
    Ok(())
}

#[tokio::test]
async fn a_jsd_redirect_off_the_site_is_not_followed() -> TestResult {
    let mut failures = Vec::new();
    for location in [
        "http://HOST/v2/keys",
        "//HOST/v2/keys",
        "http://SITE@HOST/v2/keys",
        "https://SITE/x",
    ] {
        let mut world = World::new().await;
        let location = world.fill(location);
        world.serve(MAIN_JS_PATH, 302, &location, "").await;

        let result = world.solve(JSD_PAGE).await;
        let refused = refused_with(&result, "the jsd script redirects off the site's origin");
        let unmet = world.unmet().await;
        if !refused || !unmet.is_empty() {
            failures.push(format!("{location:?}: {result:?}, unmet: {unmet:?}"));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
    Ok(())
}

#[tokio::test]
async fn a_jsd_redirect_on_the_site_is_followed() -> TestResult {
    let mut failures = Vec::new();
    for location in [
        JSD_SCRIPT_PATH.to_owned(),
        format!("http://SITE{JSD_SCRIPT_PATH}"),
    ] {
        let mut world = World::new().await;
        let location = world.fill(&location);
        world.serve(MAIN_JS_PATH, 302, &location, "").await;
        world.serve(JSD_SCRIPT_PATH, 200, "", "the script").await;
        world.refuse(11).await;

        // Step 11 is refused, which ends the run once the script is loaded.
        let result = world.solve(JSD_PAGE).await;
        let unmet = world.unmet().await;
        if !matches!(result, Err(Error::EzError(_))) || !unmet.is_empty() {
            failures.push(format!("{location:?}: {result:?}, unmet: {unmet:?}"));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
    Ok(())
}
