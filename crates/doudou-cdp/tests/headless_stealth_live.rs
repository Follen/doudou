//! Live headless Chrome stealth & Client Hints verification against an in-process `127.0.0.1`
//! loopback server (strictly `--headless=new` + `CREATE_NO_WINDOW`, temporary user-data-dir,
//! zero external network traffic, zero headed windows).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use doudou_cdp::{
    CdpBrowser, CdpConnection, CdpPageOps as _, ChromeLaunchOptions, EvalWorld, LaunchMode,
    LoadWait, discover_chrome,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;

#[derive(Debug, Clone)]
struct CapturedHttpRequest {
    path: String,
    headers: BTreeMap<String, String>,
}

async fn spawn_loopback_ch_server() -> (u16, Arc<Mutex<Vec<CapturedHttpRequest>>>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback server");
    let port = listener.local_addr().expect("local addr").port();
    let recorded = Arc::new(Mutex::new(Vec::<CapturedHttpRequest>::new()));
    let recorded_clone = Arc::clone(&recorded);

    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let recorded_req = Arc::clone(&recorded_clone);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 16384];
                let mut total = 0usize;
                loop {
                    match stream.read(&mut buf[total..]).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            total += n;
                            if buf[..total].windows(4).any(|w| w == b"\r\n\r\n")
                                || total == buf.len()
                            {
                                break;
                            }
                        }
                    }
                }
                if total == 0 {
                    return;
                }
                let raw = String::from_utf8_lossy(&buf[..total]);
                let mut lines = raw.split("\r\n");
                let req_line = lines.next().unwrap_or_default();
                let path = req_line.split_whitespace().nth(1).unwrap_or("/").to_owned();
                let mut headers = BTreeMap::new();
                for line in lines {
                    if line.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':') {
                        headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
                    }
                }
                recorded_req
                    .lock()
                    .expect("recorded lock")
                    .push(CapturedHttpRequest {
                        path: path.clone(),
                        headers,
                    });

                let body = if path.starts_with("/echo") {
                    r#"{"ok":true}"#
                } else {
                    r#"<!doctype html><html><head><meta charset="utf-8"><title>Stealth Probe</title></head><body>ok</body></html>"#
                };
                let content_type = if path.starts_with("/echo") {
                    "application/json"
                } else {
                    "text/html; charset=utf-8"
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\n\
                     Content-Type: {content_type}\r\n\
                     Accept-CH: Sec-CH-UA, Sec-CH-UA-Mobile, Sec-CH-UA-Platform, Sec-CH-UA-Platform-Version, Sec-CH-UA-Arch, Sec-CH-UA-Bitness, Sec-CH-UA-Full-Version-List, Sec-CH-UA-Model, Sec-CH-UA-WoW64, Sec-CH-UA-Form-Factors\r\n\
                     Critical-CH: Sec-CH-UA-Platform-Version, Sec-CH-UA-Full-Version-List\r\n\
                     Content-Length: {}\r\n\
                     Connection: close\r\n\r\n\
                     {body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });

    (port, recorded)
}

fn normalize_expected_brand_list(list: &Value, browser_brand: doudou_cdp::BrowserBrand) -> Value {
    let Some(arr) = list.as_array() else {
        return list.clone();
    };
    Value::Array(
        arr.iter()
            .filter_map(|entry| {
                let brand = entry["brand"].as_str().unwrap_or("");
                if brand.eq_ignore_ascii_case("HeadlessChrome")
                    || brand.eq_ignore_ascii_case("HeadlessEdg")
                {
                    let replacement = match browser_brand {
                        doudou_cdp::BrowserBrand::Edge => Some("Microsoft Edge"),
                        doudou_cdp::BrowserBrand::Chromium => None,
                        _ => Some("Google Chrome"),
                    }?;
                    Some(json!({
                        "brand": replacement,
                        "version": entry["version"],
                    }))
                } else {
                    Some(json!({
                        "brand": brand,
                        "version": entry["version"],
                    }))
                }
            })
            .collect(),
    )
}

async fn read_native_unoverridden_ch(conn: &CdpConnection, port: u16) -> Value {
    let created = conn
        .send_command(
            "Target.createTarget",
            json!({ "url": format!("http://127.0.0.1:{port}/raw") }),
            None,
        )
        .await
        .expect("create raw target");
    let tid = created["targetId"].as_str().expect("targetId").to_owned();
    let attached = conn
        .send_command(
            "Target.attachToTarget",
            json!({ "targetId": tid, "flatten": true }),
            None,
        )
        .await
        .expect("attach raw target");
    let sid = attached["sessionId"]
        .as_str()
        .expect("sessionId")
        .to_owned();

    let mut raw_ch = Value::Null;
    for _ in 0..40 {
        if let Ok(res) = conn
            .send_command(
                "Runtime.evaluate",
                json!({
                    "expression": r"(async () => {
                        if (location.href === 'about:blank' || document.readyState !== 'complete') return null;
                        const uad = navigator.userAgentData;
                        if (!uad) return null;
                        const hi = await uad.getHighEntropyValues([
                            'architecture', 'bitness', 'formFactors', 'fullVersionList',
                            'model', 'platform', 'platformVersion', 'uaFullVersion', 'wow64'
                        ]);
                        return {
                            ua: navigator.userAgent,
                            brands: uad.brands,
                            mobile: uad.mobile,
                            platform: uad.platform,
                            hi,
                        };
                    })()",
                    "awaitPromise": true,
                    "returnByValue": true,
                }),
                Some(&sid),
            )
            .await
            && let Some(val) = res.pointer("/result/value")
            && val.is_object()
        {
            raw_ch = val.clone();
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let _ = conn
        .send_command("Target.closeTarget", json!({ "targetId": tid }), None)
        .await;
    raw_ch
}

async fn inspect_sanitized_tab(page: &doudou_cdp::CdpPage, port: u16, tag: &str) -> Value {
    let url = format!("http://127.0.0.1:{port}/{tag}");
    page.goto(&url, LoadWait::Load, Duration::from_secs(10))
        .await
        .expect("goto sanitized loopback");
    let _ = page
        .eval_json(
            &format!("fetch('/echo-{tag}').then(r => r.json())"),
            EvalWorld::Isolated,
        )
        .await
        .expect("subresource fetch after Accept-CH");

    page.eval_json(
        r"(async () => {
            const uad = navigator.userAgentData;
            const hi = uad ? await uad.getHighEntropyValues([
                'architecture', 'bitness', 'formFactors', 'fullVersionList',
                'model', 'platform', 'platformVersion', 'uaFullVersion', 'wow64'
            ]) : null;
            return {
                isSecureContext: window.isSecureContext,
                ua: navigator.userAgent,
                webdriver: navigator.webdriver,
                ownDescriptorUndefined: Object.getOwnPropertyDescriptor(navigator, 'webdriver') === undefined,
                protoHasWebdriver: Object.getOwnPropertyDescriptor(Navigator.prototype, 'webdriver') !== undefined,
                brands: uad ? uad.brands : null,
                mobile: uad ? uad.mobile : null,
                platform: uad ? uad.platform : null,
                hi,
            };
        })()",
        EvalWorld::Isolated,
    )
    .await
    .expect("read sanitized state")
}

#[tokio::test]
#[ignore = "launches real local headless Chrome against 127.0.0.1 loopback server"]
async fn live_headless_chrome_preserves_native_grease_across_multi_tabs_and_hides_headless_markers()
{
    let Ok(discovered) = discover_chrome() else {
        eprintln!("skipping: no local Chrome binary discovered");
        return;
    };

    let (port, recorded) = spawn_loopback_ch_server().await;
    let dir = TempDir::new().expect("tempdir");
    let opts = ChromeLaunchOptions::new(dir.path().join("profile"), LaunchMode::Headless)
        .with_startup_timeout(Duration::from_secs(20));

    let mut browser = CdpBrowser::launch(opts)
        .await
        .expect("launch headless Chrome");
    let native = read_native_unoverridden_ch(browser.connection(), port).await;
    assert!(
        native.is_object(),
        "expected native userAgentData: {native}"
    );

    // Open TWO independent domain tabs from about:blank and verify distinct targets + identical CH!
    let tab1 = browser.open_new_tab().await.expect("open tab 1");
    let tab2 = browser.open_new_tab().await.expect("open tab 2");
    assert_ne!(
        tab1.target_id(),
        tab2.target_id(),
        "open_new_tab must create distinct browser tabs"
    );

    let state1 = inspect_sanitized_tab(&tab1, port, "tab1").await;
    let state2 = inspect_sanitized_tab(&tab2, port, "tab2").await;

    // Close tab2 and verify dead-tab tracking triggers immediately without killing tab1!
    tab2.close().await.expect("close tab2");
    assert!(
        tab2.is_closed(),
        "closed tab2 must report is_closed() == true"
    );
    assert!(!tab1.is_closed(), "closing tab2 must not affect live tab1");
    assert_eq!(
        tab1.current_url().await.expect("tab1 url still readable"),
        format!("http://127.0.0.1:{port}/tab1")
    );

    let _ = tab1.close().await;
    browser.close().await.expect("close headless browser");

    let expected_brands = normalize_expected_brand_list(&native["brands"], discovered.brand);
    let expected_full_list =
        normalize_expected_brand_list(&native["hi"]["fullVersionList"], discovered.brand);

    for (label, sanitized) in [("tab1", &state1), ("tab2", &state2)] {
        assert_eq!(sanitized["isSecureContext"], json!(true), "{label}");
        assert_eq!(sanitized["webdriver"], json!(false), "{label}");
        assert_eq!(sanitized["ownDescriptorUndefined"], json!(true), "{label}");
        assert_eq!(sanitized["protoHasWebdriver"], json!(true), "{label}");
        let ua = sanitized["ua"].as_str().expect("ua");
        assert!(
            !ua.contains("Headless"),
            "{label} UA still contains Headless: {ua}"
        );
        assert_eq!(
            sanitized["brands"], expected_brands,
            "{label} GREASE brands mismatch native Chrome"
        );
        assert_eq!(
            sanitized["hi"]["fullVersionList"], expected_full_list,
            "{label} fullVersionList mismatch native Chrome"
        );
        assert_eq!(
            sanitized["hi"]["platform"], native["hi"]["platform"],
            "{label} platform mismatch"
        );
        assert_eq!(
            sanitized["hi"]["platformVersion"], native["hi"]["platformVersion"],
            "{label} platformVersion mismatch"
        );
        assert_eq!(
            sanitized["hi"]["architecture"], native["hi"]["architecture"],
            "{label} architecture mismatch"
        );
        assert_eq!(
            sanitized["hi"]["bitness"], native["hi"]["bitness"],
            "{label} bitness mismatch"
        );
        assert_eq!(
            sanitized["hi"]["wow64"], native["hi"]["wow64"],
            "{label} wow64 mismatch"
        );
        assert_eq!(
            sanitized["hi"]["formFactors"], native["hi"]["formFactors"],
            "{label} formFactors mismatch"
        );
    }

    let reqs = recorded.lock().expect("recorded lock").clone();
    for tag in ["/echo-tab1", "/echo-tab2"] {
        let echo_req = reqs
            .iter()
            .find(|r| r.path == tag)
            .unwrap_or_else(|| panic!("missing captured HTTP request for {tag}"));
        let h = &echo_req.headers;
        let ua_hdr = h.get("user-agent").expect("user-agent header");
        let ch_ua = h.get("sec-ch-ua").expect("sec-ch-ua header");
        let ch_full = h
            .get("sec-ch-ua-full-version-list")
            .expect("sec-ch-ua-full-version-list header");
        let ch_plat = h.get("sec-ch-ua-platform").expect("sec-ch-ua-platform");
        let ch_plat_ver = h
            .get("sec-ch-ua-platform-version")
            .expect("sec-ch-ua-platform-version");
        let accept_lang = h.get("accept-language").expect("accept-language");

        assert!(!ua_hdr.contains("Headless"), "{tag} HTTP UA: {ua_hdr}");
        assert!(!ch_ua.contains("Headless"), "{tag} Sec-CH-UA: {ch_ua}");
        assert!(
            !ch_ua.contains("Not_A Brand"),
            "{tag} fell back to hardcoded brand: {ch_ua}"
        );
        assert!(
            !ch_full.contains("Headless"),
            "{tag} Sec-CH-UA-Full-Version-List: {ch_full}"
        );
        let expected_http_plat = format!(
            "\"{}\"",
            native["hi"]["platform"]
                .as_str()
                .expect("native high-entropy platform")
        );
        assert_eq!(ch_plat, &expected_http_plat);
        assert!(
            ch_plat_ver.len() > 2,
            "{tag} Sec-CH-UA-Platform-Version empty: {ch_plat_ver}"
        );
        assert!(
            !accept_lang.contains(";q=0.9;q=0.9"),
            "{tag} duplicate q-value leak in Accept-Language: {accept_lang}"
        );
    }
}
