//! The Cloudflare workflows on the async client.
//!
//! Every step is a `CloudFlareTaskProxyless` task on the synchronous endpoint;
//! between steps the browser fetches what the last one named. The order and
//! the parameters follow the reference flow (`cf-demo/CloudFlare.py`).

use std::{sync::Arc, time::Duration};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::Value;
use tracing::{debug, info, warn};
use url::Url;

use super::{
    CloudflareBrowser, CloudflareChallenge, CloudflareClearance, CloudflareOutcome,
    CloudflareTurnstile, CloudflareTurnstileToken,
    address::{CHALLENGES_ORIGIN, SiteAddress, random_segment, turnstile_page_url},
    browser::{Browser, tls_preset},
    page::{PageKind, challenge_token, classify, parse_challenge_page, parse_jsd_params},
};
use crate::{
    AsyncEzCapSolverClient, CloudflareJsdPage, CloudflareMainBody, CloudflareSolution,
    CloudflareStep, CloudflareTask, Error, Result,
};

/// Length, in characters, from which a big-array reply needs the click step.
const CLICK_THRESHOLD_CHARS: usize = 12_000;
/// Pause before the click step, as the reference flow takes.
const CLICK_DELAY: Duration = Duration::from_secs(1);
/// Text of a 5-second page, still there when a submission was not accepted.
const STILL_CHALLENGED: &str = "Just a moment...";
/// Error code of a step refusing the browser of step 1, which the service has
/// retired.
const UA_NOT_SUPPORTED: &str = "Cloudflare_UA_NOT_SUPPORTED";
/// Error code of a step refusing the Turnstile version of step 10, which the
/// service has retired.
const TURNSTILE_VERSION_NOT_SUPPORTED: &str = "Cloudflare_TURNSTILE_VERSION_NOT_SUPPORTED";

/// Where a run of the Turnstile steps 4 to 8 comes from.
#[derive(Clone, Copy)]
enum TurnstileMode<'a> {
    /// The Turnstile a 5-second page embeds.
    FiveSecond {
        /// The page's `main_body`.
        main_body: &'a CloudflareMainBody,
        /// The `payload` of step 3.
        first_flow_payload: &'a Value,
        /// The `payload` of step 2.
        script_payload: &'a Value,
    },
    /// A standalone widget.
    Standalone {
        /// The widget's `action`.
        action: &'a str,
        /// The widget's `cdata`.
        cdata: &'a str,
    },
}

/// One run of the Turnstile steps 4 to 8.
struct TurnstileRun<'a> {
    /// The page address sent as `websiteURL`, and the referer of the frame.
    website_url: &'a str,
    /// The Turnstile page to load.
    page_url: &'a str,
    /// Which flow the run belongs to.
    mode: TurnstileMode<'a>,
}

impl AsyncEzCapSolverClient {
    /// Clears the Cloudflare challenge in front of a page and returns the
    /// cookies it leaves.
    ///
    /// Only the page address is needed; the whole flow runs inside this call:
    ///
    /// 1. Step 1 names the browser to present: its headers go on every
    ///    browser-side request, and its Chrome version picks the TLS
    ///    fingerprint.
    /// 2. The target page is fetched. A page without a 5-second or JSD
    ///    challenge ends the run with [`CloudflareOutcome::NotTriggered`].
    /// 3. A 5-second challenge runs steps 2 to 9, fetching and posting what
    ///    each step names, then submits the final form back to the page.
    /// 4. A JSD or precursor challenge loads its script and runs step 11, then
    ///    posts the submission it returns.
    ///
    /// Every step is a `CloudFlareTaskProxyless` task on the synchronous
    /// endpoint, so a run costs 7 or 8 tasks for a 5-second challenge (step 7
    /// runs only when Cloudflare asks for a click), or 1 for a JSD challenge.
    /// Step 1 is asked once per client, clones included, and its browser kept
    /// for later runs. A step answering `Cloudflare_UA_NOT_SUPPORTED` means
    /// the service has retired that browser: step 1 is asked again and the
    /// run starts over once with the new one.
    ///
    /// The cookies are tied to the browser in [`CloudflareClearance::browser`]
    /// and to the IP of [`CloudflareChallenge::proxy`]: keep using both on the
    /// requests that carry them.
    ///
    /// # Errors
    ///
    /// - [`Error::Cloudflare`] when the flow cannot go on: an unusable
    ///   `target_url`, a browser step 1 returned without a TLS fingerprint, a
    ///   page or step answer missing what the next step needs, or a
    ///   submission Cloudflare did not accept.
    /// - [`Error::CloudflareBrowserRequest`] when a request to the protected
    ///   site or to Cloudflare fails.
    /// - Any error of the API calls, as from
    ///   [`Self::sync_solve_cloudflare_task_proxyless`].
    pub async fn solve_cloudflare_challenge_workflow(
        &self,
        challenge: &CloudflareChallenge,
    ) -> Result<CloudflareOutcome> {
        let site = SiteAddress::parse(&challenge.target_url, "target_url")?;
        let browser = self.cloudflare_browser().await?;
        match self.challenge_run(challenge, &site, &browser).await {
            Err(error) if has_error_code(&error, UA_NOT_SUPPORTED) => {
                warn!(
                    %error,
                    user_agent = %browser.user_agent,
                    "the service no longer supports the kept cloudflare browser; asking step 1 again and retrying the run once"
                );
                let browser = self
                    .cloudflare
                    .browser
                    .replace(&browser, self.fetch_cloudflare_browser())
                    .await?;
                self.challenge_run(challenge, &site, &browser).await
            }
            outcome => outcome,
        }
    }

    /// Gets a token for a standalone Cloudflare Turnstile widget.
    ///
    /// The whole flow runs inside this call: step 1 names the browser to
    /// present, step 10 the Turnstile version the widget's page address is
    /// built from, and steps 4 to 8 work through the widget, loading and
    /// posting what each names. Step 8 returns the token.
    ///
    /// Every step is a `CloudFlareTaskProxyless` task on the synchronous
    /// endpoint, so a run costs 4 tasks, or 5 when Cloudflare asks for a
    /// click. Steps 1 and 10 are asked once per client, clones included, and
    /// their answers kept for later runs. A step answering
    /// `Cloudflare_TURNSTILE_VERSION_NOT_SUPPORTED` means the service has
    /// retired that version: step 10 is asked again and steps 4 to 8 run once
    /// more on the new one.
    ///
    /// Submit the token with the headers of
    /// [`CloudflareTurnstileToken::browser`].
    ///
    /// # Errors
    ///
    /// - [`Error::Cloudflare`] when the flow cannot go on: an unusable
    ///   `website_url`, a browser step 1 returned without a TLS fingerprint,
    ///   or a step answer missing what the next step needs.
    /// - [`Error::CloudflareBrowserRequest`] when a request to Cloudflare
    ///   fails.
    /// - Any error of the API calls, as from
    ///   [`Self::sync_solve_cloudflare_task_proxyless`].
    pub async fn solve_cloudflare_turnstile_workflow(
        &self,
        turnstile: &CloudflareTurnstile,
    ) -> Result<CloudflareTurnstileToken> {
        self.turnstile_workflow_at(turnstile, CHALLENGES_ORIGIN)
            .await
    }

    /// The Turnstile workflow with the origin its pages load from, which tests
    /// point at a local server.
    async fn turnstile_workflow_at(
        &self,
        turnstile: &CloudflareTurnstile,
        challenges_origin: &str,
    ) -> Result<CloudflareTurnstileToken> {
        let site = SiteAddress::parse(&turnstile.website_url, "website_url")?;
        let identity = self.cloudflare_browser().await?;
        let browser = Browser::open(
            CloudflareBrowser::clone(&identity),
            turnstile.proxy.as_deref(),
        )?;
        let version = self.cloudflare_turnstile_version().await?;

        let token = match self
            .standalone_turnstile(&browser, turnstile, &site, challenges_origin, &version)
            .await
        {
            Err(error) if has_error_code(&error, TURNSTILE_VERSION_NOT_SUPPORTED) => {
                warn!(
                    %error,
                    now_version = %version,
                    "the service no longer supports the kept Turnstile version; asking step 10 again and retrying the widget once"
                );
                let version = self
                    .cloudflare
                    .turnstile_version
                    .replace(&version, self.fetch_turnstile_version())
                    .await?;
                self.standalone_turnstile(&browser, turnstile, &site, challenges_origin, &version)
                    .await?
            }
            token => token?,
        };
        info!("cloudflare turnstile token issued");
        Ok(CloudflareTurnstileToken {
            token,
            browser: browser.identity().clone(),
        })
    }

    /// One run of the challenge workflow, presenting `identity`.
    async fn challenge_run(
        &self,
        challenge: &CloudflareChallenge,
        site: &SiteAddress,
        identity: &CloudflareBrowser,
    ) -> Result<CloudflareOutcome> {
        let browser = Browser::open(identity.clone(), challenge.proxy.as_deref())?;
        let page = browser
            .get(site.website_url(), browser.identity().navigation())
            .await?
            .text();
        let clearance = match classify(&page) {
            PageKind::Plain => {
                info!("cloudflare did not challenge the target page");
                return Ok(CloudflareOutcome::NotTriggered);
            }
            PageKind::FiveSecond => self.five_second_flow(&browser, site, &page).await?,
            PageKind::Jsd { is_precursor } => {
                self.jsd_flow(&browser, site, &page, is_precursor).await?
            }
        };
        info!(
            cookies = clearance.cookies.len(),
            "cloudflare challenge passed"
        );
        Ok(CloudflareOutcome::Passed(clearance))
    }

    /// Steps 4 to 8 on a standalone widget whose page is at Turnstile version
    /// `now_version`. Returns the token.
    async fn standalone_turnstile(
        &self,
        browser: &Browser,
        turnstile: &CloudflareTurnstile,
        site: &SiteAddress,
        challenges_origin: &str,
        now_version: &str,
    ) -> Result<String> {
        let page_url = turnstile_page_url(
            challenges_origin,
            now_version,
            &random_segment(),
            &turnstile.website_key,
        );
        self.turnstile_core(
            browser,
            TurnstileRun {
                website_url: site.website_url(),
                page_url: &page_url,
                mode: TurnstileMode::Standalone {
                    action: &turnstile.action,
                    cdata: &turnstile.cdata,
                },
            },
        )
        .await
    }

    /// Runs one `CloudFlareTaskProxyless` step and returns its solution.
    async fn cloudflare_step(&self, task: &CloudflareTask) -> Result<CloudflareSolution> {
        debug!(step = task.step.as_u8(), "running a cloudflare step");
        Ok(self
            .sync_solve_cloudflare_task_proxyless(task)
            .await?
            .solution)
    }

    /// The browser to present: the one an earlier step 1 of this client or a
    /// clone named, or, the first time, a new one.
    async fn cloudflare_browser(&self) -> Result<Arc<CloudflareBrowser>> {
        self.cloudflare
            .browser
            .get_or_fetch(self.fetch_cloudflare_browser())
            .await
    }

    /// Step 1: the browser identity the service supports.
    ///
    /// One without a TLS fingerprint fails here, before it is kept: every run
    /// would stop on it before reaching a step that could report it retired.
    async fn fetch_cloudflare_browser(&self) -> Result<CloudflareBrowser> {
        let answer = self.cloudflare_step(&CloudflareTask::ua_version()).await?;
        let browser = CloudflareBrowser {
            user_agent: required(answer.user_agent, 1, "user_agent")?,
            sec_ch_ua: required(answer.sec_ch_ua, 1, "sec_ch_ua")?,
            sec_ch_ua_full_version: required(
                answer.sec_ch_ua_full_version,
                1,
                "sec_ch_ua_full_version",
            )?,
            sec_ch_ua_full_version_list: required(
                answer.sec_ch_ua_full_version_list,
                1,
                "sec_ch_ua_full_version_list",
            )?,
            accept_language: required(answer.accept_language, 1, "accept_language")?,
            sec_ch_ua_platform_version: required(
                answer.sec_ch_ua_platform_version,
                1,
                "sec_ch_ua_platform_version",
            )?,
        };
        tls_preset(&browser)?;
        info!(
            user_agent = %browser.user_agent,
            "cloudflare step 1 named the browser to present; later runs reuse it"
        );
        Ok(browser)
    }

    /// The Turnstile version standalone widgets load: the one an earlier step
    /// 10 of this client or a clone named, or, the first time, a new one.
    async fn cloudflare_turnstile_version(&self) -> Result<Arc<String>> {
        self.cloudflare
            .turnstile_version
            .get_or_fetch(self.fetch_turnstile_version())
            .await
    }

    /// Step 10: the Turnstile version the service supports.
    async fn fetch_turnstile_version(&self) -> Result<String> {
        let now_version = required(
            self.cloudflare_step(&CloudflareTask::turnstile_version())
                .await?
                .now_version,
            10,
            "now_version",
        )?;
        info!(
            now_version = %now_version,
            "cloudflare step 10 named the Turnstile version; later runs reuse it"
        );
        Ok(now_version)
    }

    /// The 5-second challenge: steps 2 and 3, the Turnstile the page embeds,
    /// then step 9 and the final submission (`solve_normal_challenge`).
    async fn five_second_flow(
        &self,
        browser: &Browser,
        site: &SiteAddress,
        page: &str,
    ) -> Result<CloudflareClearance> {
        let identity = browser.identity();
        let origin = site.origin();
        let website_url = site.website_url();
        let main_body = parse_challenge_page(page, &origin)?;
        // Read up front: without it the final submission cannot be made, and
        // finding that out after step 9 would waste every step before it.
        let submit_referer = site.submit_referer(&challenge_token(&main_body.c_upmd_tk)?);

        let script = browser
            .get(
                &format!("{origin}{}", main_body.url),
                identity.challenge_script(&main_body.concat_history_replace_state),
            )
            .await?;
        let first_script = self
            .cloudflare_step(
                &CloudflareTask::builder()
                    .step(CloudflareStep::FIRST_SCRIPT)
                    .sec_ch_ua_full_version(&identity.sec_ch_ua_full_version)
                    .website_url(website_url)
                    .first_script_text(encode_text(&script.text()))
                    .main_body(main_body.clone())
                    .build(),
            )
            .await?;
        let script_payload = required(first_script.payload, 2, "payload")?;
        let first_flow_url = required(first_script.first_flow_url, 2, "first_flow_url")?;
        let first_flow_body = required(first_script.encode_payload, 2, "encodePayload")?;

        let first_flow = browser
            .post(
                &first_flow_url,
                identity.challenge_flow(&first_flow_body, &main_body.c_h, &origin, website_url),
                &first_flow_body,
            )
            .await?;
        let first_flow_data = self
            .cloudflare_step(
                &CloudflareTask::builder()
                    .step(CloudflareStep::FIRST_FLOW)
                    .first_flow_5s(first_flow.text())
                    .website_url(website_url)
                    .script_5s_payload(script_payload.clone())
                    .script_5s_first_flow_url(&first_flow_url)
                    .main_body(main_body.clone())
                    .build(),
            )
            .await?;
        let first_flow_payload = required(first_flow_data.payload, 3, "payload")?;
        let turn_page_url = required(first_flow_data.turn_page_url, 3, "turnPageUrl")?;

        let small_array = self
            .turnstile_core(
                browser,
                TurnstileRun {
                    website_url,
                    page_url: &turn_page_url,
                    mode: TurnstileMode::FiveSecond {
                        main_body: &main_body,
                        first_flow_payload: &first_flow_payload,
                        script_payload: &script_payload,
                    },
                },
            )
            .await?;

        let small_array_reply = browser
            .post(
                &first_flow_url,
                identity.challenge_flow(&small_array, &main_body.c_h, &origin, website_url),
                &small_array,
            )
            .await?;
        let form = required(
            self.cloudflare_step(
                &CloudflareTask::builder()
                    .step(CloudflareStep::FINAL_SUBMIT)
                    .small_array_response(small_array_reply.text())
                    .script_5s_payload(script_payload)
                    .main_body(main_body.clone())
                    .build(),
            )
            .await?
            .encode_payload,
            9,
            "encodePayload",
        )?;

        let verdict = browser
            .post(
                website_url,
                identity.challenge_submit(&form, &origin, &submit_referer),
                &form,
            )
            .await?;
        let body = verdict.text();
        if verdict.status == 403 && body.contains(STILL_CHALLENGED) {
            return Err(Error::Cloudflare(
                "the 5-second challenge was not cleared: the submission came back as the challenge page"
                    .to_owned(),
            ));
        }
        Ok(CloudflareClearance {
            cookies: browser.cookies(website_url),
            // A redirect carries no page; the caller follows it with the cookies.
            body: if verdict.status == 302 {
                String::new()
            } else {
                body
            },
            browser: identity.clone(),
        })
    }

    /// The JSD or precursor challenge: its redirected script, step 11, and
    /// the submission it returns (`solve_jsd`, `scrawl_jsd_page`).
    async fn jsd_flow(
        &self,
        browser: &Browser,
        site: &SiteAddress,
        page: &str,
        is_precursor: bool,
    ) -> Result<CloudflareClearance> {
        let identity = browser.identity();
        let origin = site.origin();
        let params = parse_jsd_params(page)?;
        let kind = if is_precursor { "precursor" } else { "jsd" };

        let mut main_js = Url::parse(&format!(
            "{origin}/cdn-cgi/challenge-platform/scripts/{kind}/main.js"
        ))
        .map_err(|error| Error::Cloudflare(format!("the {kind} script address: {error}")))?;
        main_js.query_pairs_mut().append_pair("ray", &params.r);
        let redirect = browser.get(main_js.as_str(), identity.jsd_script()).await?;
        if redirect.status != 302 {
            return Err(Error::Cloudflare(format!(
                "the {kind} script answered {} instead of a redirect",
                redirect.status
            )));
        }
        let location = redirect.header("location").ok_or_else(|| {
            Error::Cloudflare(format!("the {kind} script redirect has no location"))
        })?;
        let script_url = main_js.join(location).map_err(|error| {
            Error::Cloudflare(format!("the {kind} script redirect `{location}`: {error}"))
        })?;
        let script = browser
            .get(script_url.as_str(), identity.jsd_script())
            .await?;

        let answer = self
            .cloudflare_step(
                &CloudflareTask::builder()
                    .step(CloudflareStep::JSD)
                    .sec_ch_ua_full_version(&identity.sec_ch_ua_full_version)
                    .jsd_page(CloudflareJsdPage {
                        params_r: params.r,
                        params_t: params.t,
                        params_api: params.api,
                        script_text: encode_text(&script.text()),
                    })
                    .website_url(site.website_url())
                    .is_precursor(is_precursor)
                    .build(),
            )
            .await?;
        let finally_url = required(answer.finally_url, 11, "finally_url")?;
        let submission = required(answer.encode_payload, 11, "encodePayload")?;

        let verdict = browser
            .post(&finally_url, identity.jsd_submit(&origin), &submission)
            .await?;
        if verdict.status != 200 {
            return Err(Error::Cloudflare(format!(
                "the {kind} submission was rejected with status {}",
                verdict.status
            )));
        }
        Ok(CloudflareClearance {
            cookies: browser.cookies(site.website_url()),
            body: String::new(),
            browser: identity.clone(),
        })
    }

    /// Steps 4 to 8 on one Turnstile, shared by the 5-second and standalone
    /// flows. Returns the `encodePayload` of step 8: the small-array payload
    /// of a 5-second challenge, or the token of a standalone widget.
    async fn turnstile_core(&self, browser: &Browser, run: TurnstileRun<'_>) -> Result<String> {
        let identity = browser.identity();
        let TurnstileRun {
            website_url,
            page_url,
            mode,
        } = run;

        let page = browser
            .get(page_url, identity.turnstile_page(website_url))
            .await?;
        let builder = CloudflareTask::builder()
            .step(CloudflareStep::TURNSTILE_SCRIPT)
            .turnstile_page(encode_text(&page.text()))
            .website_url(website_url)
            .first_flow_data_5s_turn_page_url(page_url);
        let task = match mode {
            TurnstileMode::FiveSecond {
                main_body,
                first_flow_payload,
                ..
            } => builder
                .first_flow_data_5s_payload(first_flow_payload.clone())
                .main_body(main_body.clone())
                .build(),
            // A standalone widget sends both, even empty.
            TurnstileMode::Standalone { action, cdata } => {
                builder.action(action).cdata(cdata).build()
            }
        };
        let script = self
            .cloudflare_step(&task)
            .await?
            .to_turnstile_script()
            .ok_or_else(|| {
                Error::Cloudflare("step 4 returned an incomplete Turnstile script".to_owned())
            })?;

        let first_flow = browser
            .post(
                &script.second_flow_url,
                identity.turnstile_flow(
                    &script.encode_payload,
                    &script.turnstile_ch,
                    page_url,
                    true,
                ),
                &script.encode_payload,
            )
            .await?;
        let probes = self
            .cloudflare_step(
                &CloudflareTask::builder()
                    .step(CloudflareStep::TURNSTILE_FIRST_FLOW)
                    .website_url(website_url)
                    .turnstile_first_flow(first_flow.text())
                    .first_flow_data_5s_turn_page_url(page_url)
                    .turnstile_script(script.clone())
                    .build(),
            )
            .await?;
        let probe_payload = required(probes.payload, 5, "payload")?;
        let status_url = required(probes.status_url, 5, "status_url")?;
        let png_url = required(probes.png_url, 5, "png_url")?;
        let token_url = required(probes.token_url, 5, "token_url")?;

        let status = probe_status(browser, &status_url).await?;
        let png = probe_image(browser, &png_url, page_url).await?;
        let ok_token = probe_token(browser, &token_url).await;
        let big_array = self
            .cloudflare_step(
                &CloudflareTask::builder()
                    .step(CloudflareStep::BIG_ARRAY_PAYLOAD)
                    .turnstile_first_flow_data_payload(probe_payload)
                    .png_base64(png)
                    .ok_token(ok_token)
                    .status(status)
                    .turnstile_script_payload(script.payload.clone())
                    .build(),
            )
            .await?;
        let big_array_payload = required(big_array.payload, 6, "payload")?;
        let big_array_body = required(big_array.encode_payload, 6, "encodePayload")?;

        let mut reply = browser
            .post(
                &script.second_flow_url,
                identity.turnstile_flow(&big_array_body, &script.turnstile_ch, page_url, false),
                &big_array_body,
            )
            .await?
            .text();
        if reply.chars().count() >= CLICK_THRESHOLD_CHARS {
            debug!("the big-array reply asks for a click");
            tokio::time::sleep(CLICK_DELAY).await;
            let click = required(
                self.cloudflare_step(
                    &CloudflareTask::builder()
                        .step(CloudflareStep::CLICK_PAYLOAD)
                        .big_array_response(reply)
                        .big_array_payload(big_array_payload.clone())
                        .first_flow_data_5s_turn_page_url(page_url)
                        .turnstile_script(script.clone())
                        .build(),
                )
                .await?
                .encode_payload,
                7,
                "encodePayload",
            )?;
            reply = browser
                .post(
                    &script.second_flow_url,
                    identity.turnstile_flow(&click, &script.turnstile_ch, page_url, true),
                    &click,
                )
                .await?
                .text();
        }

        let builder = CloudflareTask::builder()
            .step(CloudflareStep::SMALL_FLOW)
            .small_flow(reply)
            .turnstile_script_payload(script.payload)
            .big_array_payload(big_array_payload);
        let task = match mode {
            TurnstileMode::FiveSecond {
                first_flow_payload,
                script_payload,
                ..
            } => builder
                .first_flow_data_5s_payload(first_flow_payload.clone())
                .script_5s_payload(script_payload.clone())
                .build(),
            TurnstileMode::Standalone { .. } => builder.build(),
        };
        required(
            self.cloudflare_step(&task).await?.encode_payload,
            8,
            "encodePayload",
        )
    }
}

/// `status_<code>` of `status_url`, retrying a failed request once
/// (`get_status`).
async fn probe_status(browser: &Browser, url: &str) -> Result<String> {
    let headers = || browser.identity().status_probe();
    let reply = match browser.get(url, headers()).await {
        Ok(reply) => reply,
        Err(_) => browser.get(url, headers()).await?,
    };
    Ok(format!("status_{}", reply.status))
}

/// The probe image as base64, retrying a failed request once (`get_png`).
///
/// An empty body, or one that is not a PNG, ends the run.
async fn probe_image(browser: &Browser, url: &str, referer: &str) -> Result<String> {
    let headers = || browser.identity().image_probe(referer);
    let reply = match browser.get(url, headers()).await {
        Ok(reply) => reply,
        Err(_) => browser.get(url, headers()).await?,
    };
    if reply.body.is_empty() {
        return Err(Error::Cloudflare("the probe image is empty".to_owned()));
    }
    let content_type = reply
        .header("content-type")
        .and_then(|value| value.split(';').next())
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if content_type != "image/png" {
        return Err(Error::Cloudflare(format!(
            "the probe image is `{content_type}`, not a PNG"
        )));
    }
    Ok(STANDARD.encode(&reply.body))
}

/// The `cf-chl-peek` header of `token_url`, or an empty string when the
/// request fails or the header is missing (`get_ok_token`).
async fn probe_token(browser: &Browser, url: &str) -> String {
    match browser.get(url, browser.identity().token_probe()).await {
        Ok(reply) => reply
            .header("cf-chl-peek")
            .map(str::trim)
            .unwrap_or_default()
            .to_owned(),
        Err(error) => {
            debug!(%error, "the token probe failed; going on without its token");
            String::new()
        }
    }
}

/// Text as base64, the way pages and scripts travel to the service.
fn encode_text(text: &str) -> String {
    STANDARD.encode(text.as_bytes())
}

/// A field the next step needs from a step's answer.
fn required<T>(value: Option<T>, step: u8, field: &str) -> Result<T> {
    value.ok_or_else(|| Error::Cloudflare(format!("step {step} returned no `{field}`")))
}

/// Whether `error` is the service refusing a step with error code `code`.
fn has_error_code(error: &Error, code: &str) -> bool {
    matches!(error, Error::EzError(error) if error.error_code.as_deref() == Some(code))
}

#[cfg(test)]
mod tests;
