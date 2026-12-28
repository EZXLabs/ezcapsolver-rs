//! Integration tests for task type and request parameter serialization.

use ezcapsolver::{
    AkamaiSbsdTask, AkamaiWebTask, Cloudflare5sTask, CloudflareJsdPage, CloudflareMainBody,
    CloudflareStep, CloudflareTask, CloudflareTurnstileScript, CloudflareTurnstileTask,
    DataDomeJsType, DataDomeStep, DataDomeTagsTask, DataDomeTask, FunCaptchaClassificationTask,
    FunCaptchaTask, HcaptchaClassificationTask, HcaptchaTask, IncapsulaTask, PerimeterXTask,
    RecaptchaV2ClassificationTask, RecaptchaV2Task, RecaptchaV3Task, TaskMode, TaskType,
    TlsForwardTask, TlsHttpMethod,
};
use serde_json::{Value, json};

#[test]
fn known_task_types_have_canonical_names_and_modes() {
    assert_eq!(TaskType::KNOWN.len(), 24);
    assert_eq!(
        TaskType::KNOWN
            .iter()
            .filter(|task_type| task_type.mode() == Some(TaskMode::Async))
            .count(),
        14
    );
    assert_eq!(
        TaskType::KNOWN
            .iter()
            .filter(|task_type| task_type.mode() == Some(TaskMode::Sync))
            .count(),
        10
    );

    let expected = [
        "ReCaptchaV2TaskProxyless",
        "ReCaptchaV2TaskProxylessS9",
        "ReCaptchaV2STaskProxyless",
        "ReCaptchaV2EnterpriseTaskProxyless",
        "ReCaptchaV2SEnterpriseTaskProxyless",
        "ReCaptchaV2Classification",
        "ReCaptchaV3TaskProxyless",
        "ReCaptchaV3TaskProxylessS9",
        "ReCaptchaV3EnterpriseTaskProxyless",
        "ReCaptchaV3EnterpriseTaskProxylessS9",
        "FuncaptchaTaskProxyless",
        "FunCaptchaClassification",
        "PerimeterX",
        "HCaptcha",
        "HCaptchaClassification",
        "AkamaiWEBTaskProxyless",
        "AkamaiSBSDTaskProxyless",
        "TlsTask",
        "CloudFlare5STask",
        "CloudFlareTurnstileTask",
        "CloudFlareTaskProxyless",
        "DataDomeTaskProxyless",
        "DataDomeTagsTaskProxyless",
        "IncapsulaTaskProxyless",
    ];
    let actual: Vec<_> = TaskType::KNOWN.iter().map(TaskType::as_str).collect();
    assert_eq!(actual, expected);
}

#[test]
fn all_task_parameter_structs_implement_default() {
    fn assert_default<T: Default>() {}

    assert_default::<AkamaiWebTask>();
    assert_default::<AkamaiSbsdTask>();
    assert_default::<Cloudflare5sTask>();
    assert_default::<CloudflareTask>();
    assert_default::<CloudflareTurnstileTask>();
    assert_default::<CloudflareStep>();
    assert_default::<CloudflareMainBody>();
    assert_default::<CloudflareTurnstileScript>();
    assert_default::<CloudflareJsdPage>();
    assert_default::<DataDomeTask>();
    assert_default::<DataDomeTagsTask>();
    assert_default::<FunCaptchaTask>();
    assert_default::<FunCaptchaClassificationTask>();
    assert_default::<HcaptchaTask>();
    assert_default::<HcaptchaClassificationTask>();
    assert_default::<IncapsulaTask>();
    assert_default::<PerimeterXTask>();
    assert_default::<RecaptchaV2Task>();
    assert_default::<RecaptchaV3Task>();
    assert_default::<RecaptchaV2ClassificationTask>();
    assert_default::<TlsForwardTask>();
}

#[test]
fn task_parameters_can_be_built_with_struct_literals() {
    let recaptcha_v2 = RecaptchaV2Task {
        website_url: "https://example.com".to_owned(),
        website_key: "site-key".to_owned(),
        is_invisible: true,
        s: Some("challenge-s".to_owned()),
        ..Default::default()
    };
    assert_eq!(recaptcha_v2.website_key, "site-key");
    assert_eq!(recaptcha_v2.s.as_deref(), Some("challenge-s"));

    let recaptcha_v3 = RecaptchaV3Task {
        website_url: "https://example.com".to_owned(),
        website_key: "site-key".to_owned(),
        page_action: Some("login".to_owned()),
        ..Default::default()
    };
    assert!(recaptcha_v3.is_invisible);
    assert_eq!(recaptcha_v3.page_action.as_deref(), Some("login"));
}

#[test]
fn recaptcha_serializes_parameters_and_pass_through_values() -> Result<(), serde_json::Error> {
    let mut task = RecaptchaV2Task {
        website_url: "https://example.com/challenge".to_owned(),
        website_key: "site-key".to_owned(),
        is_invisible: true,
        ..Default::default()
    };
    task.extra.insert("futureFlag".to_owned(), json!(true));

    assert_eq!(
        serde_json::to_value(task)?,
        json!({
            "websiteURL": "https://example.com/challenge",
            "websiteKey": "site-key",
            "isInvisible": true,
            "futureFlag": true
        })
    );
    Ok(())
}

/// A pass-through key never overwrites a field the model already produced.
///
/// The method a caller reached for is what chose the declared value, so letting
/// `extra` win would send a parameter the call site never mentions — and the
/// task is billed either way. A key the declared fields did *not* emit, such as
/// an unset optional, is still free for `extra` to supply.
#[test]
fn pass_through_values_never_shadow_declared_fields() -> Result<(), serde_json::Error> {
    let mut task = RecaptchaV2Task {
        website_url: "https://example.com/challenge".to_owned(),
        website_key: "declared-key".to_owned(),
        is_invisible: false,
        // `s` stays unset: it is optional and is skipped when serialising.
        ..Default::default()
    };
    for (key, value) in [
        ("websiteURL", json!("https://evil.example")),
        ("websiteKey", json!("extra-key")),
        ("isInvisible", json!(true)),
        ("s", json!("from-extra")),
        ("brandNew", json!(42)),
    ] {
        task.extra.insert(key.to_owned(), value);
    }

    assert_eq!(
        serde_json::to_value(task)?,
        json!({
            "websiteURL": "https://example.com/challenge",
            "websiteKey": "declared-key",
            "isInvisible": false,
            "s": "from-extra",
            "brandNew": 42
        })
    );
    Ok(())
}

/// Serializing a model twice over produces each key once.
///
/// A flattened map would emit the colliding key a second time instead of
/// dropping it, which parses back to whichever copy the reader happens to keep.
#[test]
fn colliding_pass_through_keys_are_not_emitted_twice() -> Result<(), serde_json::Error> {
    let mut task = RecaptchaV2Task {
        website_url: "https://example.com".to_owned(),
        website_key: "declared-key".to_owned(),
        ..Default::default()
    };
    task.extra
        .insert("websiteKey".to_owned(), json!("extra-key"));

    let rendered = serde_json::to_string(&task)?;
    assert_eq!(rendered.matches("\"websiteKey\"").count(), 1);
    assert!(rendered.contains("\"websiteKey\":\"declared-key\""));
    Ok(())
}

/// Every model resists shadowing, not just the ones with a case written by hand.
///
/// A model reaches this behaviour through two edits that are easy to apply to
/// fifteen of sixteen types — the `remote` attribute and the macro entry — so
/// the guard is driven off `Default` and covers all of them at once.
#[test]
fn no_model_lets_a_pass_through_value_shadow_a_declared_field() -> Result<(), serde_json::Error> {
    macro_rules! assert_declared_fields_win {
        ($($ty:ty),+ $(,)?) => {$({
            let mut task = <$ty>::default();
            let declared = serde_json::to_value(&task)?;
            let keys: Vec<String> = declared
                .as_object()
                .expect("a task model serializes as an object")
                .keys()
                .cloned()
                .collect();

            // Put every key the model produces into extra, then check that none of
            // them was displaced.
            for key in &keys {
                task.extra.insert(key.clone(), json!("SHADOWED"));
            }
            task.extra.insert("brandNewParam".to_owned(), json!("kept"));

            let merged = serde_json::to_value(&task)?;
            for key in &keys {
                assert_eq!(
                    merged[key], declared[key],
                    "{}: extra overwrote the declared field `{key}`",
                    stringify!($ty)
                );
            }
            assert_eq!(
                merged["brandNewParam"], json!("kept"),
                "{}: a non-colliding pass-through key was dropped",
                stringify!($ty)
            );
        })+};
    }

    assert_declared_fields_win!(
        AkamaiSbsdTask,
        AkamaiWebTask,
        Cloudflare5sTask,
        CloudflareTask,
        CloudflareTurnstileTask,
        DataDomeTagsTask,
        DataDomeTask,
        FunCaptchaClassificationTask,
        FunCaptchaTask,
        HcaptchaClassificationTask,
        HcaptchaTask,
        IncapsulaTask,
        PerimeterXTask,
        RecaptchaV2ClassificationTask,
        RecaptchaV2Task,
        RecaptchaV3Task,
        TlsForwardTask,
    );
    Ok(())
}

#[test]
fn mixed_naming_strategies_match_the_service_contract() -> Result<(), serde_json::Error> {
    let tls = TlsForwardTask {
        tls_type: "chrome_131".to_owned(),
        proxy: "http://user:pass@127.0.0.1:8080".to_owned(),
        method: TlsHttpMethod::Post,
        url: "https://example.com/api".to_owned(),
        headers: None,
        headers_order: Some("host,user-agent".to_owned()),
        cookies: None,
        body: None,
        body_raw: false,
        extra: Default::default(),
    };
    assert_eq!(
        serde_json::to_value(tls)?,
        json!({
            "tls_type": "chrome_131",
            "proxy": "http://user:pass@127.0.0.1:8080",
            "method": "POST",
            "url": "https://example.com/api",
            "headers_order": "host,user-agent",
            // Stays snake_case like its neighbours: this model has no
            // rename_all, unlike every other task.
            "body_raw": false
        })
    );

    let data_dome = DataDomeTask {
        html_b64: Some("PGh0bWw+".to_owned()),
        step: DataDomeStep::Two,
        image: String::new(),
        referer: None,
        parent_url: Some("https://example.com/parent".to_owned()),
        equipment: None,
        hash: Some("challenge-hash".to_owned()),
        user_agent: Some("Mozilla/5.0".to_owned()),
        external_js_hash: Some("js-hash".to_owned()),
        external_js_base64: Some("anM=".to_owned()),
        extra: Default::default(),
    };
    assert_eq!(
        serde_json::to_value(data_dome)?,
        json!({
            "html_b64": "PGh0bWw+",
            "step": "2",
            "image": "",
            "parent_url": "https://example.com/parent",
            "hash": "challenge-hash",
            "user_agent": "Mozilla/5.0",
            "external_js_hash": "js-hash",
            "external_js_base64": "anM="
        })
    );

    // Step 3 needs no HTML, so an unset `html_b64` stays off the wire.
    let step_three = DataDomeTask {
        step: DataDomeStep::Three,
        ..Default::default()
    };
    assert_eq!(
        serde_json::to_value(step_three)?,
        json!({"step": "3", "image": ""})
    );

    let incapsula = IncapsulaTask {
        script: "script source".to_owned(),
        script_url: "https://example.com/reese84.js".to_owned(),
        page_url: "https://example.com".to_owned(),
        accept_language: Some("en-US,en;q=0.9".to_owned()),
        ua: "Mozilla/5.0".to_owned(),
        pow: Some("pow-token".to_owned()),
        ..Default::default()
    };
    assert_eq!(
        serde_json::to_value(incapsula)?,
        json!({
            "script": "script source",
            "scriptUrl": "https://example.com/reese84.js",
            "pageUrl": "https://example.com",
            "acceptLanguage": "en-US,en;q=0.9",
            "ua": "Mozilla/5.0",
            "pow": "pow-token"
        })
    );
    Ok(())
}

#[test]
fn enum_backed_task_fields_use_service_values() -> Result<(), serde_json::Error> {
    let tags = DataDomeTagsTask {
        ddk: "dd-key".to_owned(),
        jstype: DataDomeJsType::Ch,
        cid: String::new(),
        bpc: 1,
        referer: "https://example.com/path".to_owned(),
        ua: "Mozilla/5.0".to_owned(),
        fields: Default::default(),
        extra: Default::default(),
    };
    let value = serde_json::to_value(tags)?;
    assert_eq!(value["jstype"], Value::String("ch".to_owned()));
    assert_eq!(value["fields"], json!({}));
    assert_eq!(
        value,
        json!({
            "ddk": "dd-key",
            "jstype": "ch",
            "cid": "",
            "bpc": 1,
            "referer": "https://example.com/path",
            "ua": "Mozilla/5.0",
            "fields": {}
        })
    );

    // DataDome `step` is a string on the wire, not a number.
    for (step, wire) in [
        (DataDomeStep::One, "1"),
        (DataDomeStep::Two, "2"),
        (DataDomeStep::Three, "3"),
    ] {
        assert_eq!(serde_json::to_value(step)?, json!(wire));
    }
    Ok(())
}

#[test]
fn every_remaining_request_model_matches_the_wire_contract() -> Result<(), serde_json::Error> {
    let recaptcha_v3 = RecaptchaV3Task {
        website_url: "https://example.com".to_owned(),
        website_key: "site-key".to_owned(),
        page_action: Some("login".to_owned()),
        website_title: Some("Example".to_owned()),
        check_field: Some("field".to_owned()),
        ..Default::default()
    };
    assert_eq!(
        serde_json::to_value(recaptcha_v3)?,
        json!({
            "websiteURL": "https://example.com",
            "websiteKey": "site-key",
            "isInvisible": true,
            "pageAction": "login",
            "websiteTitle": "Example",
            "checkField": "field"
        })
    );

    let classification = RecaptchaV2ClassificationTask {
        image: "aW1n".to_owned(),
        question: "/m/0k4j".to_owned(),
        ..Default::default()
    };
    assert_eq!(
        serde_json::to_value(classification)?,
        json!({"image": "aW1n", "question": "/m/0k4j", "size": 4})
    );

    let funcaptcha = FunCaptchaTask {
        website_url: "https://example.com".to_owned(),
        website_key: "site-key".to_owned(),
        data: Some(r#"{"blob":"abc"}"#.to_owned()),
        api_js_subdomain: Some("client-api".to_owned()),
        proxy: Some("http://127.0.0.1:8080:user:pass".to_owned()),
        cn: true,
        ..Default::default()
    };
    assert_eq!(
        serde_json::to_value(funcaptcha)?,
        json!({
            "websiteURL": "https://example.com",
            "websiteKey": "site-key",
            "data": r#"{"blob":"abc"}"#,
            "funcaptchaApiJSSubdomain": "client-api",
            "proxy": "http://127.0.0.1:8080:user:pass",
            "cn": true
        })
    );

    let funcaptcha_classification = FunCaptchaClassificationTask {
        image: "aW1n".to_owned(),
        question: "rotate".to_owned(),
        ..Default::default()
    };
    assert_eq!(
        serde_json::to_value(funcaptcha_classification)?,
        json!({"image": "aW1n", "question": "rotate"})
    );

    let hcaptcha = HcaptchaTask {
        website_url: "https://example.com".to_owned(),
        website_key: "site-key".to_owned(),
        lang: "en-US".to_owned(),
        invisible: true,
        rq_data: Some("rq".to_owned()),
        ..Default::default()
    };
    assert_eq!(
        serde_json::to_value(hcaptcha)?,
        json!({
            "websiteURL": "https://example.com",
            "websiteKey": "site-key",
            "lang": "en-US",
            // No `is` prefix, unlike the reCAPTCHA types, and all lowercase
            // `rqdata`, unlike the Cloudflare types' `rqData`.
            "invisible": true,
            "rqdata": "rq"
        })
    );

    let hcaptcha_classification = HcaptchaClassificationTask {
        images: Some(vec!["aW1n".to_owned()]),
        question: Some("bicycle".to_owned()),
        ..Default::default()
    };
    assert_eq!(
        serde_json::to_value(hcaptcha_classification)?,
        json!({"images": ["aW1n"], "question": "bicycle"})
    );

    let perimeter_x = PerimeterXTask {
        website_key: "PX-app-id".to_owned(),
        invisible: true,
        ..Default::default()
    };
    assert_eq!(
        serde_json::to_value(perimeter_x)?,
        json!({"websiteKey": "PX-app-id", "invisible": true})
    );

    let akamai_web = AkamaiWebTask {
        page_url: "https://example.com".to_owned(),
        v3_url: "https://example.com/v3.js".to_owned(),
        ua: "Mozilla/5.0".to_owned(),
        lang: "en".to_owned(),
        index: 1,
        abck: "abck-value".to_owned(),
        bmsz: "bmsz-value".to_owned(),
        script_base64: "c2NyaXB0".to_owned(),
        encode_data: "state".to_owned(),
        ..Default::default()
    };
    assert_eq!(
        serde_json::to_value(akamai_web)?,
        json!({
            "pageUrl": "https://example.com",
            "v3Url": "https://example.com/v3.js",
            "ua": "Mozilla/5.0",
            "lang": "en",
            "index": 1,
            "abck": "abck-value",
            "bmsz": "bmsz-value",
            "script_base64": "c2NyaXB0",
            "encodeData": "state"
        })
    );

    let akamai_sbsd = AkamaiSbsdTask {
        page_url: "https://example.com".to_owned(),
        sbsd_url: "https://example.com/sbsd.js".to_owned(),
        bm_so: "bm-so".to_owned(),
        ua: "Mozilla/5.0".to_owned(),
        lang: "en".to_owned(),
        script_base64: "c2NyaXB0".to_owned(),
        ..Default::default()
    };
    assert_eq!(
        serde_json::to_value(akamai_sbsd)?,
        json!({
            "pageUrl": "https://example.com",
            "sbsdUrl": "https://example.com/sbsd.js",
            "bmSo": "bm-so",
            "ua": "Mozilla/5.0",
            "lang": "en",
            "script_base64": "c2NyaXB0"
        })
    );

    let cloudflare_5s = Cloudflare5sTask {
        website_url: "https://example.com".to_owned(),
        proxy: "http://user:pass@127.0.0.1:8080".to_owned(),
        rq_data: Some(
            [("cType".to_owned(), json!("managed"))]
                .into_iter()
                .collect(),
        ),
        ..Default::default()
    };
    assert_eq!(
        serde_json::to_value(cloudflare_5s)?,
        json!({
            "websiteURL": "https://example.com",
            "proxy": "http://user:pass@127.0.0.1:8080",
            "rqData": {"cType": "managed"}
        })
    );

    let turnstile = CloudflareTurnstileTask {
        website_url: "https://example.com".to_owned(),
        website_key: "0x4AAA".to_owned(),
        ..Default::default()
    };
    assert_eq!(
        serde_json::to_value(turnstile)?,
        json!({"websiteURL": "https://example.com", "websiteKey": "0x4AAA"})
    );
    Ok(())
}

#[test]
fn cloudflare_task_serializes_every_step_wire_shape() -> Result<(), serde_json::Error> {
    let main_body = CloudflareMainBody::builder()
        .payload("bWFpbi1vcHRz")
        .url("/cdn-cgi/challenge-platform/h/b/orchestrate/chl_page/v1")
        .c_h("ch-value")
        .c_upmd_tk("/?__cf_chl_tk=abc")
        .concat_history_replace_state("https://example.com/?__cf_chl_rt_tk=abc")
        .build();
    let turnstile_script = CloudflareTurnstileScript::builder()
        .payload(json!({"state": "ts-4"}))
        .second_flow_url("https://challenges.cloudflare.com/flow/2")
        .turnstile_ch("ts-ch")
        .encode_payload("enc-4")
        .build();

    // Steps 1 and 10 carry only the integer step number.
    assert_eq!(
        serde_json::to_value(CloudflareTask::ua_version())?,
        json!({"step": 1})
    );
    assert_eq!(
        serde_json::to_value(CloudflareTask::turnstile_version())?,
        json!({"step": 10})
    );

    // Step 2: challenge first script.
    let step2 = CloudflareTask::builder()
        .step(CloudflareStep::FIRST_SCRIPT)
        .sec_ch_ua_full_version("\"157.0.0.0\"")
        .website_url("https://example.com/")
        .first_script_text("c2NyaXB0")
        .main_body(main_body.clone())
        .build();
    assert_eq!(
        serde_json::to_value(&step2)?,
        json!({
            "step": 2,
            "sec_ch_ua_full_version": "\"157.0.0.0\"",
            "websiteURL": "https://example.com/",
            "first_script_text": "c2NyaXB0",
            "main_body": {
                "payload": "bWFpbi1vcHRz",
                "url": "/cdn-cgi/challenge-platform/h/b/orchestrate/chl_page/v1",
                "cH": "ch-value",
                "cUPMDTk": "/?__cf_chl_tk=abc",
                "concat_historyReplaceState": "https://example.com/?__cf_chl_rt_tk=abc"
            }
        })
    );

    // Step 3: challenge first flow.
    let step3 = CloudflareTask::builder()
        .step(CloudflareStep::FIRST_FLOW)
        .first_flow_5s("flow-resp")
        .website_url("https://example.com/")
        .script_5s_payload(json!({"state": "s2"}))
        .script_5s_first_flow_url("https://example.com/flow/1")
        .main_body(main_body.clone())
        .build();
    assert_eq!(
        serde_json::to_value(&step3)?,
        json!({
            "step": 3,
            "first_flow_5s": "flow-resp",
            "websiteURL": "https://example.com/",
            "script_5s_payload": {"state": "s2"},
            "script_5s_first_flow_url": "https://example.com/flow/1",
            "main_body": {
                "payload": "bWFpbi1vcHRz",
                "url": "/cdn-cgi/challenge-platform/h/b/orchestrate/chl_page/v1",
                "cH": "ch-value",
                "cUPMDTk": "/?__cf_chl_tk=abc",
                "concat_historyReplaceState": "https://example.com/?__cf_chl_rt_tk=abc"
            }
        })
    );

    // Step 4 (challenge page mode) omits action/cdata.
    let step4_challenge = CloudflareTask::builder()
        .step(CloudflareStep::TURNSTILE_SCRIPT)
        .turnstile_page("aHRtbA==")
        .website_url("https://example.com/")
        .first_flow_data_5s_payload(json!({"state": "s3"}))
        .first_flow_data_5s_turn_page_url("https://challenges.cloudflare.com/turn")
        .main_body(main_body.clone())
        .build();
    assert_eq!(
        serde_json::to_value(&step4_challenge)?,
        json!({
            "step": 4,
            "turnstile_page": "aHRtbA==",
            "websiteURL": "https://example.com/",
            "first_flow_data_5s_payload": {"state": "s3"},
            "first_flow_data_5s_turnPageUrl": "https://challenges.cloudflare.com/turn",
            "main_body": {
                "payload": "bWFpbi1vcHRz",
                "url": "/cdn-cgi/challenge-platform/h/b/orchestrate/chl_page/v1",
                "cH": "ch-value",
                "cUPMDTk": "/?__cf_chl_tk=abc",
                "concat_historyReplaceState": "https://example.com/?__cf_chl_rt_tk=abc"
            }
        })
    );

    // Step 4 (standalone Turnstile mode) sends action/cdata and omits main_body.
    let step4_turnstile = CloudflareTask::builder()
        .step(CloudflareStep::TURNSTILE_SCRIPT)
        .turnstile_page("aHRtbA==")
        .website_url("https://dash.cloudflare.com/login")
        .first_flow_data_5s_turn_page_url("https://challenges.cloudflare.com/turnstile")
        .action("login")
        .cdata("")
        .build();
    assert_eq!(
        serde_json::to_value(&step4_turnstile)?,
        json!({
            "step": 4,
            "turnstile_page": "aHRtbA==",
            "websiteURL": "https://dash.cloudflare.com/login",
            "first_flow_data_5s_turnPageUrl": "https://challenges.cloudflare.com/turnstile",
            "action": "login",
            "cdata": ""
        })
    );

    // Step 5: Turnstile first flow.
    let step5 = CloudflareTask::builder()
        .step(CloudflareStep::TURNSTILE_FIRST_FLOW)
        .website_url("https://example.com/")
        .turnstile_first_flow("ts-flow-resp")
        .first_flow_data_5s_turn_page_url("https://challenges.cloudflare.com/turn")
        .turnstile_script(turnstile_script.clone())
        .build();
    assert_eq!(
        serde_json::to_value(&step5)?,
        json!({
            "step": 5,
            "websiteURL": "https://example.com/",
            "turnstile_first_flow": "ts-flow-resp",
            "first_flow_data_5s_turnPageUrl": "https://challenges.cloudflare.com/turn",
            "turnstile_script": {
                "payload": {"state": "ts-4"},
                "second_flow_url": "https://challenges.cloudflare.com/flow/2",
                "TurnstilecH": "ts-ch",
                "encodePayload": "enc-4"
            }
        })
    );

    // Step 6: Big array payload.
    let step6 = CloudflareTask::builder()
        .step(CloudflareStep::BIG_ARRAY_PAYLOAD)
        .turnstile_first_flow_data_payload(json!({"state": "s5"}))
        .png_base64("iVBORw==")
        .server_timing_desc("?proto=TCP&rtt=12")
        .ok_token("")
        .status("receipt")
        .turnstile_script_payload(json!({"state": "ts-4"}))
        .build();
    assert_eq!(
        serde_json::to_value(&step6)?,
        json!({
            "step": 6,
            "turnstile_first_flow_data_payload": {"state": "s5"},
            "png_base64": "iVBORw==",
            "server_timing_desc": "?proto=TCP&rtt=12",
            "ok_token": "",
            "status": "receipt",
            "turnstile_script_payload": {"state": "ts-4"}
        })
    );

    // Step 7: Conditional click payload.
    let step7 = CloudflareTask::builder()
        .step(CloudflareStep::CLICK_PAYLOAD)
        .big_array_response("large-response")
        .big_array_payload(json!({"state": "s6"}))
        .first_flow_data_5s_turn_page_url("https://challenges.cloudflare.com/turn")
        .turnstile_script(turnstile_script)
        .build();
    assert_eq!(
        serde_json::to_value(&step7)?,
        json!({
            "step": 7,
            "big_array_response": "large-response",
            "big_array_payload": {"state": "s6"},
            "first_flow_data_5s_turnPageUrl": "https://challenges.cloudflare.com/turn",
            "turnstile_script": {
                "payload": {"state": "ts-4"},
                "second_flow_url": "https://challenges.cloudflare.com/flow/2",
                "TurnstilecH": "ts-ch",
                "encodePayload": "enc-4"
            }
        })
    );

    // Step 8 (5s mode) includes first_flow_data_5s_payload and script_5s_payload.
    let step8_challenge = CloudflareTask::builder()
        .step(CloudflareStep::SMALL_FLOW)
        .small_flow("big-resp")
        .is_click(false)
        .first_flow_data_5s_payload(json!({"state": "s3"}))
        .script_5s_payload(json!({"state": "s2"}))
        .turnstile_script_payload(json!({"state": "ts-4"}))
        .big_array_payload(json!({"state": "s6"}))
        .build();
    assert_eq!(
        serde_json::to_value(&step8_challenge)?,
        json!({
            "step": 8,
            "small_flow": "big-resp",
            "is_click": false,
            "first_flow_data_5s_payload": {"state": "s3"},
            "script_5s_payload": {"state": "s2"},
            "turnstile_script_payload": {"state": "ts-4"},
            "big_array_payload": {"state": "s6"}
        })
    );

    // Step 8 (Turnstile challenge mode) omits both challenge payloads.
    let step8_turnstile = CloudflareTask::builder()
        .step(CloudflareStep::SMALL_FLOW)
        .small_flow("big-resp")
        .is_click(true)
        .turnstile_script_payload(json!({"state": "ts-4"}))
        .big_array_payload(json!({"state": "s6"}))
        .build();
    assert_eq!(
        serde_json::to_value(&step8_turnstile)?,
        json!({
            "step": 8,
            "small_flow": "big-resp",
            "is_click": true,
            "turnstile_script_payload": {"state": "ts-4"},
            "big_array_payload": {"state": "s6"}
        })
    );

    // Step 9: Final submit body.
    let step9 = CloudflareTask::builder()
        .step(CloudflareStep::FINAL_SUBMIT)
        .small_array_response("small-resp")
        .script_5s_payload(json!({"state": "s2"}))
        .main_body(main_body)
        .build();
    assert_eq!(
        serde_json::to_value(&step9)?,
        json!({
            "step": 9,
            "small_array_response": "small-resp",
            "script_5s_payload": {"state": "s2"},
            "main_body": {
                "payload": "bWFpbi1vcHRz",
                "url": "/cdn-cgi/challenge-platform/h/b/orchestrate/chl_page/v1",
                "cH": "ch-value",
                "cUPMDTk": "/?__cf_chl_tk=abc",
                "concat_historyReplaceState": "https://example.com/?__cf_chl_rt_tk=abc"
            }
        })
    );

    // Step 11: JSD / precursor explicitly preserves boolean false values.
    let jsd_page = CloudflareJsdPage::builder()
        .params_r("ray-id")
        .script_text("anNk")
        .build();
    let step11 = CloudflareTask::builder()
        .step(CloudflareStep::JSD)
        .sec_ch_ua_full_version("\"157.0.0.0\"")
        .website_url("https://example.com/")
        .jsd_page(jsd_page)
        .is_precursor(false)
        .build();
    assert_eq!(
        serde_json::to_value(&step11)?,
        json!({
            "step": 11,
            "sec_ch_ua_full_version": "\"157.0.0.0\"",
            "websiteURL": "https://example.com/",
            "jsd_page": {
                "params_r": "ray-id",
                "params_t": "",
                "params_api": false,
                "script_text": "anNk"
            },
            "is_precursor": false
        })
    );

    // Future step numbers stay reachable through CloudflareStep::from + extra.
    let future_step = CloudflareStep::from(12);
    assert_eq!(future_step.as_u8(), 12);
    let mut future = CloudflareTask::builder().step(future_step).build();
    future.extra.insert("newParam".to_owned(), json!(true));
    assert_eq!(
        serde_json::to_value(&future)?,
        json!({"step": 12, "newParam": true})
    );
    Ok(())
}
