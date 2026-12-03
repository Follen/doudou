use super::*;
use png::{BitDepth, ColorType};

const SHORT_LOGIN_URL: &str = "https://v.douyin.com/YpLyeaLdt-0/?hide_nav_bar=1";

// Match the dimensions and QR version of the Passport image without storing a login capture.
fn login_png(color: ColorType, depth: BitDepth) -> (Vec<u8>, Vec<String>) {
    let code =
        QrCode::with_version(SHORT_LOGIN_URL, qrcode::Version::Normal(4), EcLevel::M).unwrap();
    let rows: Vec<String> = code
        .to_colors()
        .chunks_exact(code.width())
        .map(|row| {
            row.iter()
                .map(|&c| if c == Color::Dark { '1' } else { '0' })
                .collect()
        })
        .collect();
    let bits = depth as u8;
    let white = ((1_u16 << bits) - 1) as u8;
    let scale = 12;
    let margin = (512 - code.width() * scale) / 2;
    let inside = margin..margin + code.width() * scale;
    let mut pixels = Vec::with_capacity(512 * 512 * color.samples());
    for y in 0..512 {
        for x in 0..512 {
            let dark = inside.contains(&x)
                && inside.contains(&y)
                && code[((x - margin) / scale, (y - margin) / scale)] == Color::Dark;
            let gray = if dark { 0 } else { white };
            let alpha = if dark { 255 } else { 0 };
            match color {
                ColorType::Indexed => pixels.push(u8::from(dark)),
                ColorType::Grayscale => pixels.push(gray),
                ColorType::GrayscaleAlpha => pixels.extend([0, alpha]),
                ColorType::Rgb => pixels.extend([gray; 3]),
                ColorType::Rgba => pixels.extend([0, 0, 0, alpha]),
            }
        }
    }
    if bits < 8 {
        pixels = pixels
            .chunks_exact(usize::from(8 / bits))
            .map(|samples| {
                samples
                    .iter()
                    .fold(0, |packed, sample| packed << bits | sample)
            })
            .collect();
    }
    let mut bytes = Vec::new();
    let mut encoder = png::Encoder::new(&mut bytes, 512, 512);
    encoder.set_color(color);
    encoder.set_depth(depth);
    if color == ColorType::Indexed {
        encoder.set_palette([255, 255, 255, 0, 0, 0].as_slice());
    }
    encoder
        .write_header()
        .unwrap()
        .write_image_data(&pixels)
        .unwrap();
    (bytes, rows)
}

#[test]
fn png_decoder_reads_packed_samples_palette_colors_and_transparency() {
    for (color, depths) in [
        (
            ColorType::Indexed,
            &[
                BitDepth::One,
                BitDepth::Two,
                BitDepth::Four,
                BitDepth::Eight,
            ][..],
        ),
        (
            ColorType::Grayscale,
            &[
                BitDepth::One,
                BitDepth::Two,
                BitDepth::Four,
                BitDepth::Eight,
            ][..],
        ),
        (ColorType::GrayscaleAlpha, &[BitDepth::Eight][..]),
        (ColorType::Rgb, &[BitDepth::Eight][..]),
        (ColorType::Rgba, &[BitDepth::Eight][..]),
    ] {
        for &depth in depths {
            let (bytes, _) = login_png(color, depth);
            assert_eq!(
                decode_qr_url_from_png(&bytes).as_deref(),
                Some(SHORT_LOGIN_URL),
                "{color:?} {depth:?}"
            );
        }
    }
}

#[tokio::test]
async fn passport_png_drives_the_saved_image_terminal_and_reported_url() {
    let (png, rows) = login_png(ColorType::Indexed, BitDepth::One);
    assert_eq!(
        decode_qr_url_from_png(&png).as_deref(),
        Some(SHORT_LOGIN_URL)
    );
    let dir = tempfile::tempdir().unwrap();
    let paths = profile_paths(dir.path(), dir.path(), "short-qr").unwrap();
    let page = Arc::new(doudou_cdp::FakeCdpPage::new());
    page.set_url("https://www.douyin.com/chat");
    let index = format!(
        "https://api.amemv.com/ucenter_web/app/aweme/scan_login/index/?token={}",
        "x".repeat(310)
    );
    page.push_captured_exchange(exchange(
        "get",
        "get_qrcode",
        &json!({"data": {
            "qrcode": BASE64.encode(&png), "qrcode_index_url": index
        }}),
    ));
    let session = Arc::new(AsyncMutex::new(
        doudou_cdp::FakeBrowserSession::from_page(paths, page).into_chrome_session(),
    ));
    let start = auth_start(&session, dir.path(), dir.path(), "short-qr", &json!({}))
        .await
        .unwrap();
    let status = auth_status(&session, dir.path(), dir.path(), "short-qr")
        .await
        .unwrap();
    for result in [start, status] {
        assert_eq!(result["status"], "qr_ready");
        assert_eq!(result["qr_modules"], 33);
        assert_eq!(result["qr_url"], SHORT_LOGIN_URL);
        assert_eq!(result["qr_source"], "passport_url");
        assert_eq!(
            result["qr_terminal"],
            render_qr_terminal(&rows).unwrap().ansi
        );
        assert_eq!(
            fs::read(result["qr_latest_path"].as_str().unwrap()).unwrap(),
            png
        );
    }
}

#[tokio::test]
async fn passport_and_dom_reject_decodable_non_login_qrs() {
    let page = doudou_cdp::FakeCdpPage::new();
    for url in [
        "https://www.douyin.com/home",
        "https://www.douyin.com/jingxuan",
        "https://evil.example/phish",
    ] {
        assert!(!is_douyin_login_qr_url(url));
        let bytes = encode_qr_png(&encode_qr_matrix(url).unwrap(), 5).unwrap();
        let panel = Panel {
            ax: AxAuthControls::default(),
            document_has_content: true,
            recording: json!({"qr_data_url": format!("data:image/png;base64,{}", BASE64.encode(&bytes))}),
        };
        let passport = PassportTelemetry {
            qrcode_png: Some(bytes),
            qrcode_index_url: Some("https://www.douyin.com/qr".to_owned()),
            ..Default::default()
        };
        for telemetry in [passport, PassportTelemetry::default()] {
            assert!(
                resolve_qr_artifact(&page, &panel, &telemetry)
                    .await
                    .is_none(),
                "{url}"
            );
        }
    }
}

#[test]
fn passport_capture_accepts_only_https_login_urls_on_douyin_hosts() {
    let buffer = NetworkCaptureBuffer::new();
    for (url, accepted) in [
        (SHORT_LOGIN_URL, true),
        ("https://v.douyin.com/short/", true),
        ("https://api.amemv.com/app/scan_login/index", true),
        ("https://api.amemv.com/scan_qrcode", true),
        ("https://api.amemv.com/passport/login", true),
        ("https://sso.douyin.com/passport/web/x", true),
        ("https://douyin.com/qrcode", true),
        ("https://www.douyin.com/qr", true),
        ("https://www.douyin.com/scan_login", true),
        ("https://v.douyin.com/?x=1", false),
        ("https://www.douyin.com", false),
        ("https://www.douyin.com/home", false),
        ("https://www.douyin.com/jingxuan", false),
        ("https://api.amemv.com/download", false),
        ("https://www.douyin.com/download", false),
        ("http://v.douyin.com/short", false),
        ("https://douyin.com.evil.example/qrcode", false),
        ("https://otherdouyin.com/qr", false),
        ("https://douyin.com@evil.example/qr", false),
        ("https://www.douyin.com/?dest=/qrcode", false),
    ] {
        buffer.upsert(exchange(
            "qr",
            "get_qrcode",
            &json!({"data":{"qrcode_index_url":url}}),
        ));
        assert_eq!(
            inspect_passport_capture(&buffer)
                .qrcode_index_url
                .as_deref(),
            accepted.then_some(url),
            "{url}"
        );
    }
}

#[tokio::test]
#[ignore = "requires a locally installed Chrome or Chromium"]
async fn chrome_selects_only_the_login_qr_among_download_promos() {
    let dir = tempfile::tempdir().unwrap();
    let paths = profile_paths(dir.path(), dir.path(), "dom").unwrap();
    let mut session = ChromeSession::new(doudou_cdp::SessionConfig::new(paths));
    let page = session.ensure_page().await.unwrap();
    let (png, _) = login_png(ColorType::Indexed, BitDepth::One);
    let login = format!("data:image/png;base64,{}", BASE64.encode(png));
    let promo =
        encode_qr_png(&encode_qr_matrix("https://www.douyin.com/home").unwrap(), 3).unwrap();
    let promo = format!("data:image/png;base64,{}", BASE64.encode(promo));
    let html = format!(
        r#"
        <div class="qrcode"><img src="{promo}"></div>
        <div role="alertdialog">下载客户端<img alt="二维码" src="{promo}"></div>
        <div id="login-panel-new">扫码登录
            <aside>下载抖音精选<div class="qrcode"><img src="{promo}"></div></aside>
            <div id="douyin_login_comp_scan_code_qrcode"><img src="{login}"></div>
        </div>
    "#
    );
    page.eval_json(&format!("document.body.innerHTML = {}; Promise.all(Array.from(document.images, img => img.decode())).then(() => true)", json!(html)), EvalWorld::Isolated).await.unwrap();
    let selected = qr_image(page.as_ref(), None).await;
    page.eval_json(
        "document.querySelector('#douyin_login_comp_scan_code_qrcode').remove(); true",
        EvalWorld::Isolated,
    )
    .await
    .unwrap();
    let promos_only = qr_image(page.as_ref(), None).await;
    session.close().await.unwrap();
    assert_eq!(selected["qr_data_url"], login);
    assert!(promos_only["qr_data_url"].is_null());
}

#[tokio::test]
async fn dom_login_png_owns_its_url_and_terminal_matrix() {
    let (bytes, rows) = login_png(ColorType::Indexed, BitDepth::One);
    let panel = Panel {
        ax: AxAuthControls::default(),
        document_has_content: true,
        recording: json!({"qr_data_url": format!("data:image/png;base64,{}", BASE64.encode(&bytes))}),
    };
    let artifact = resolve_qr_artifact(
        &doudou_cdp::FakeCdpPage::new(),
        &panel,
        &PassportTelemetry::default(),
    )
    .await
    .unwrap();
    assert_eq!(artifact.qr_url.as_deref(), Some(SHORT_LOGIN_URL));
    assert_eq!(artifact.source, "dom_data_url");
    assert_eq!(artifact.png_bytes, bytes);
    assert_eq!(artifact.terminal_qr, render_qr_terminal(&rows));
}
