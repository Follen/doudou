//! Encrypted Douyin chat image download, AES-GCM decryption, MD5 & format verification.

use std::path::Path;
use std::time::Duration;

use aes_gcm::aead::{Aead as _, KeyInit as _};
use aes_gcm::{Aes256Gcm, Nonce};
use doudou_core::{DoudouError, Result, atomic_write_bytes, sha256_bytes, sha256_str};
use md5::{Digest as _, Md5};
use serde_json::{Value, json};

/// Validate a 32-hex-character MD5 string and normalize to lowercase.
pub fn exact_md5(value: Option<&Value>) -> Option<String> {
    let text = value?.as_str()?;
    if text.len() == 32 && text.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(text.to_ascii_lowercase())
    } else {
        None
    }
}

/// Match a declared MD5 against either the encrypted envelope or decrypted plaintext MD5.
pub fn match_image_md5(
    declared: Option<&str>,
    encrypted_md5: &str,
    clear_md5: &str,
) -> Result<Option<&'static str>> {
    let Some(expected) = declared else {
        return Ok(None);
    };
    if expected == encrypted_md5 {
        return Ok(Some("encrypted"));
    }
    if expected == clear_md5 {
        return Ok(Some("clear"));
    }
    Err(DoudouError::new(
        "MEDIA_MD5_MISMATCH",
        "Image MD5 did not match encrypted or plaintext digest.",
    ))
}

/// Extract the highest-resolution image URL from a Douyin message `resource_url` object.
pub fn first_image_url(resource: &serde_json::Map<String, Value>) -> Option<String> {
    for key in [
        "origin_url_list",
        "large_url_list",
        "medium_url_list",
        "thumb_url_list",
    ] {
        if let Some(first) = resource
            .get(key)
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(Value::as_str)
            && !first.is_empty()
        {
            return Some(first.to_owned());
        }
    }
    None
}

/// Detect image extension and MIME type from decoded file magic bytes.
pub fn detect_image(value: &[u8]) -> Result<(&'static str, &'static str)> {
    if value.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Ok(("png", "image/png"));
    }
    if value.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Ok(("jpg", "image/jpeg"));
    }
    if value.starts_with(b"GIF87a") || value.starts_with(b"GIF89a") {
        return Ok(("gif", "image/gif"));
    }
    if value.len() >= 12 && &value[8..12] == b"WEBP" {
        return Ok(("webp", "image/webp"));
    }
    if value.len() >= 12
        && matches!(
            &value[4..12],
            b"ftypheic" | b"ftypheix" | b"ftyphevc" | b"ftyphevx" | b"ftypmif1"
        )
    {
        return Ok(("heic", "image/heic"));
    }
    Err(DoudouError::new(
        "MEDIA_PROCESSING_FAILED",
        "unrecognized image format",
    ))
}

/// Decrypt a Douyin AES-256-GCM encrypted image blob (`12-byte nonce || ciphertext || 16-byte tag`).
pub fn decrypt_image(encrypted: &[u8], secret_key_hex: &str) -> Result<Vec<u8>> {
    let key = hex::decode(secret_key_hex).map_err(|_| {
        DoudouError::new("MEDIA_PROCESSING_FAILED", "invalid AES-GCM image key hex")
    })?;
    if key.len() != 32 || encrypted.len() < 29 {
        return Err(DoudouError::new(
            "MEDIA_PROCESSING_FAILED",
            "invalid AES-GCM image envelope",
        ));
    }
    let cipher = Aes256Gcm::new_from_slice(&key)
        .map_err(|_| DoudouError::new("MEDIA_PROCESSING_FAILED", "invalid AES-GCM image key"))?;
    let nonce = Nonce::from_slice(&encrypted[..12]);
    cipher
        .decrypt(nonce, &encrypted[12..])
        .map_err(|_| DoudouError::new("MEDIA_PROCESSING_FAILED", "AES-GCM image decryption failed"))
}

fn md5_hex(data: &[u8]) -> String {
    let mut hasher = Md5::new();
    hasher.update(data);
    hex::encode(hasher.finalize())
}

/// Verify and save an already-downloaded encrypted image payload for `message`.
pub fn process_downloaded_image(
    message: &Value,
    encrypted: &[u8],
    url: &str,
    directory: &Path,
) -> Result<Value> {
    let content = message.get("content").and_then(Value::as_object);
    let resource = content
        .and_then(|c| c.get("resource_url"))
        .and_then(Value::as_object)
        .ok_or_else(|| DoudouError::new("MEDIA_RESOURCE_MISSING", "Missing image resource."))?;
    let secret = resource
        .get("skey")
        .and_then(Value::as_str)
        .ok_or_else(|| DoudouError::new("MEDIA_RESOURCE_MISSING", "Missing image skey."))?;

    let raw_transport_md5 = resource.get("md5");
    let declared_transport_md5 = exact_md5(raw_transport_md5);
    if raw_transport_md5.is_some_and(|v| !v.is_null() && v.as_str() != Some(""))
        && declared_transport_md5.is_none()
    {
        return Err(DoudouError::new(
            "MEDIA_MD5_INVALID",
            "Invalid transport MD5.",
        ));
    }
    let encrypted_md5 = md5_hex(encrypted);
    let clear = decrypt_image(encrypted, secret)?;
    let (extension, mime) = detect_image(&clear)?;
    let actual_md5 = md5_hex(&clear);
    let resource_md5_scope = match_image_md5(
        declared_transport_md5.as_deref(),
        &encrypted_md5,
        &actual_md5,
    )?;
    let declared_content_md5 = exact_md5(content.and_then(|c| c.get("md5")));
    if let Some(expected) = declared_content_md5
        && expected != actual_md5
    {
        return Err(DoudouError::new(
            "MEDIA_MD5_MISMATCH",
            "Content MD5 mismatch.",
        ));
    }
    if let Some(declared_size) = resource.get("data_size").and_then(Value::as_u64)
        && declared_size != clear.len() as u64
    {
        return Err(DoudouError::new(
            "MEDIA_SIZE_MISMATCH",
            "Image size mismatch.",
        ));
    }
    let raw_mid = message
        .get("message_id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("image");
    let mid = doudou_core::safe_segment(raw_mid, 96).unwrap_or_else(|_| "image".to_owned());
    let target = directory.join(format!("{mid}.{extension}"));
    atomic_write_bytes(&target, &clear, None)?;
    Ok(json!({
        "status": "downloaded",
        "retryable": false,
        "local_path": target.display().to_string(),
        "format": extension,
        "mime": mime,
        "bytes": clear.len(),
        "md5": actual_md5,
        "sha256": sha256_bytes(&clear),
        "encrypted_bytes": encrypted.len(),
        "encrypted_md5": encrypted_md5,
        "resource_md5_scope": resource_md5_scope,
        "resource_url_sha256": sha256_str(url),
    }))
}

/// Maximum permitted encrypted media download size (32 MiB) to prevent OOM on untrusted URLs.
pub const MAX_MEDIA_DOWNLOAD_BYTES: usize = 32 * 1024 * 1024;

/// Validate that a media/cover URL strictly uses `https://` on an official Douyin / `ByteDance`
/// CDN domain (rejecting raw IP literals, localhost, non-HTTPS schemes, and non-ByteDance hosts).
pub fn is_allowed_douyin_media_url(raw_url: &str) -> bool {
    const ALLOWED_SUFFIXES: &[&str] = &[
        ".byteimg.com",
        ".byteacctimg.com",
        ".bytednsdoc.com",
        ".douyinpic.com",
        ".douyinvod.com",
        ".douyincdn.com",
        ".douyinstatic.com",
        ".iesdouyin.com",
        ".ibytedtos.com",
        ".bytedance.com",
        ".douyin.com",
        ".amemv.com",
        ".pstatp.com",
        ".snssdk.com",
        ".toutiaoimg.com",
        ".bdurl.net",
        ".bytegoofy.com",
        ".zjcdn.com",
        ".ttwstatic.com",
    ];
    let Ok(parsed) = url::Url::parse(raw_url) else {
        return false;
    };
    if parsed.scheme() != "https" || !parsed.username().is_empty() || parsed.password().is_some() {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    if host.parse::<std::net::IpAddr>().is_ok() {
        return false;
    }
    let lower = host.trim_end_matches('.').to_ascii_lowercase();
    lower == "douyin.com"
        || ALLOWED_SUFFIXES
            .iter()
            .any(|suffix| lower.ends_with(suffix) || lower == suffix.trim_start_matches('.'))
}

async fn read_bounded_response_bytes(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Option<Vec<u8>> {
    if !resp.status().is_success() {
        return None;
    }
    let declared_len = resp.content_length();
    let has_content_encoding = resp
        .headers()
        .contains_key(reqwest::header::CONTENT_ENCODING);
    if let Some(len) = declared_len
        && len > max_bytes as u64
    {
        return None;
    }
    let mut out = Vec::new();
    loop {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                if out.len().saturating_add(chunk.len()) > max_bytes {
                    return None;
                }
                out.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(_) => return None,
        }
    }
    if !has_content_encoding
        && let Some(expected) = declared_len
        && out.len() as u64 != expected
    {
        return None;
    }
    Some(out)
}

/// Download a validated Douyin/ByteDance media URL with redirects disabled and a hard byte cap.
pub async fn fetch_bounded_media_bytes(
    url: &str,
    referer: Option<&str>,
    max_bytes: usize,
) -> Option<Vec<u8>> {
    if !is_allowed_douyin_media_url(url) {
        return None;
    }
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(45))
        .user_agent("Mozilla/5.0")
        .build()
        .ok()?;
    let mut req = client.get(url);
    if let Some(r) = referer {
        req = req.header("referer", r);
    }
    let resp = req.send().await.ok()?;
    read_bounded_response_bytes(resp, max_bytes).await
}

/// Download, decrypt, verify, and persist image attachments for one IM message (`message_type == 27`).
pub async fn download_message_images(message: &Value, directory: &Path) -> Vec<Value> {
    let msg_type = message
        .get("message_type")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let resource = message
        .get("content")
        .and_then(Value::as_object)
        .and_then(|c| c.get("resource_url"))
        .and_then(Value::as_object);
    let Some(resource) = resource else {
        return Vec::new();
    };
    if msg_type != 27 {
        return Vec::new();
    }
    let Some(url) = first_image_url(resource) else {
        return vec![json!({
            "status": "failed",
            "retryable": true,
            "error_code": "MEDIA_RESOURCE_MISSING",
        })];
    };
    if resource.get("skey").and_then(Value::as_str).is_none() {
        return vec![json!({
            "status": "failed",
            "retryable": true,
            "error_code": "MEDIA_RESOURCE_MISSING",
        })];
    }
    if !is_allowed_douyin_media_url(&url) {
        return vec![json!({
            "status": "failed",
            "retryable": false,
            "error_code": "MEDIA_URL_UNTRUSTED",
            "resource_url_sha256": sha256_str(&url),
        })];
    }
    let byte_cap = resource
        .get("data_size")
        .and_then(Value::as_u64)
        .and_then(|sz| usize::try_from(sz).ok())
        .filter(|&sz| sz > 0)
        .map_or(MAX_MEDIA_DOWNLOAD_BYTES, |sz| {
            sz.saturating_add(4096).min(MAX_MEDIA_DOWNLOAD_BYTES)
        });
    let Some(encrypted) = fetch_bounded_media_bytes(&url, None, byte_cap).await else {
        return vec![json!({
            "status": "failed",
            "retryable": true,
            "error_code": "MEDIA_PROCESSING_FAILED",
            "resource_url_sha256": sha256_str(&url),
        })];
    };
    match process_downloaded_image(message, &encrypted, &url, directory) {
        Ok(record) => vec![record],
        Err(err) => {
            let code = if err.code.starts_with("MEDIA_") {
                err.code
            } else {
                "MEDIA_PROCESSING_FAILED".to_owned()
            };
            vec![json!({
                "status": "failed",
                "retryable": true,
                "error_code": code,
                "resource_url_sha256": sha256_str(&url),
            })]
        }
    }
}

#[cfg(test)]
mod tests {
    use aes_gcm::{Aes256Gcm, Nonce};
    use md5::Md5;
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn media_url_allowlist_blocks_ssrf_and_process_downloaded_image_sanitizes_message_id() {
        assert!(is_allowed_douyin_media_url(
            "https://p3-sign.douyinpic.com/tos-cn-i-0813/example.jpeg"
        ));
        assert!(is_allowed_douyin_media_url(
            "https://v26-web.douyinvod.com/abc/video.mp4"
        ));
        assert!(!is_allowed_douyin_media_url(
            "http://p3-sign.douyinpic.com/tos-cn-i-0813/insecure.jpeg"
        ));
        assert!(!is_allowed_douyin_media_url(
            "https://127.0.0.1:8080/internal"
        ));
        assert!(!is_allowed_douyin_media_url(
            "https://169.254.169.254/latest/meta-data/"
        ));
        assert!(!is_allowed_douyin_media_url(
            "https://user:pass@p3-sign.douyinpic.com/x.jpg"
        ));
        assert!(!is_allowed_douyin_media_url(
            "https://evil-douyinpic.com/x.jpg"
        ));

        // Build a minimal valid 1x1 PNG encrypted with AES-256-GCM and a traversal message_id.
        let png: &[u8] = &[
            0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H',
            b'D', b'R', 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00,
            0x00,
        ];
        let key = [0x42u8; 32];
        let nonce_bytes = [0x11u8; 12];
        let skey = hex::encode(key);
        let cipher = Aes256Gcm::new_from_slice(&key).unwrap();
        let ciphertext = cipher
            .encrypt(Nonce::from_slice(&nonce_bytes), png)
            .unwrap();
        let mut encrypted = Vec::from(nonce_bytes);
        encrypted.extend_from_slice(&ciphertext);
        let md5_hex = format!("{:x}", Md5::digest(png));

        let dir = TempDir::new().unwrap();
        let media_dir = dir.path().join("media");
        let msg = json!({
            "message_id": "../../outside/evil",
            "content": {
                "resource_url": {
                    "skey": skey,
                    "md5": md5_hex,
                    "data_size": png.len(),
                }
            }
        });
        let record = process_downloaded_image(
            &msg,
            &encrypted,
            "https://p3-sign.douyinpic.com/a.png",
            &media_dir,
        )
        .expect("decrypt & save");
        let saved_path = Path::new(record["local_path"].as_str().unwrap());
        assert!(
            saved_path.starts_with(&media_dir),
            "sanitized media path {saved_path:?} must stay inside {media_dir:?}"
        );
        assert!(!dir.path().join("outside").exists());
    }

    #[tokio::test]
    async fn read_bounded_response_bytes_rejects_truncated_mid_stream_body() {
        use tokio::io::AsyncWriteExt as _;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            // Request 1: truncated body (declares Content-Length: 100, drops after 16 bytes)
            let (mut s1, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 512];
            let _ = tokio::io::AsyncReadExt::read(&mut s1, &mut buf).await;
            s1.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\n\x89PNG\r\n\x1a\npartial!")
                .await
                .unwrap();
            drop(s1);

            // Request 2: complete body (declares Content-Length: 12, sends 12 bytes)
            let (mut s2, _) = listener.accept().await.unwrap();
            let _ = tokio::io::AsyncReadExt::read(&mut s2, &mut buf).await;
            s2.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 12\r\nConnection: close\r\n\r\n\x89PNG\r\n\x1a\nfull",
            )
            .await
            .unwrap();
            let _ = s2.shutdown().await;
        });

        let client = reqwest::Client::new();
        let resp_trunc = client
            .get(format!("http://{addr}/trunc.png"))
            .send()
            .await
            .unwrap();
        assert_eq!(
            read_bounded_response_bytes(resp_trunc, 1024).await,
            None,
            "mid-stream truncated response must return None instead of partial bytes"
        );

        let resp_ok = client
            .get(format!("http://{addr}/full.png"))
            .send()
            .await
            .unwrap();
        assert_eq!(
            read_bounded_response_bytes(resp_ok, 1024).await.as_deref(),
            Some(&b"\x89PNG\r\n\x1a\nfull"[..])
        );
        server.await.unwrap();
    }
}
