//! Portable Douyin authentication cookie bundle export and import.
//!
//! Enables logging in once on a local desktop browser and transferring the authenticated Douyin
//! cookie bundle into a headless server or container profile with strict fail-closed validation.

use std::collections::HashMap;
use std::fs;
use std::io::Read as _;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use doudou_cdp::{
    ChromeSession, Cookie, SessionMode, VerificationKind, contains_douyin_auth_cookie,
    is_allowed_douyin_cookie_domain,
};
use doudou_core::{DoudouError, Result, atomic_write_json, utc_now};
use doudou_storage::update_profile;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::sync::Mutex as AsyncMutex;

/// Schema identifier for Doudou portable Douyin auth cookie bundles.
pub const AUTH_BUNDLE_SCHEMA: &str = "doudou.auth-bundle.v1";

/// Maximum accepted raw auth bundle payload size (2 MiB) so oversized inputs fail fast.
const MAX_AUTH_BUNDLE_BYTES: usize = 2 * 1024 * 1024;

/// Maximum time to wait for Douyin `/chat` SPA hydration after cookie injection in live Chrome.
const IMPORT_SETTLE_TIMEOUT: Duration = Duration::from_secs(12);

/// Polling interval while waiting for imported cookies to settle into a valid session.
const IMPORT_SETTLE_POLL_INTERVAL: Duration = Duration::from_millis(300);

/// Portable, validated Douyin authentication cookie bundle.
///
/// [`std::fmt::Debug`] is hand-written to redact raw cookie values and report only `cookie_count`.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct AuthCookieBundle {
    /// Schema identifier (`"doudou.auth-bundle.v1"`).
    pub schema: String,
    /// UTC timestamp when the bundle was exported or normalized.
    pub exported_at: String,
    /// Optional source profile identifier from the exporting machine.
    pub source_profile: Option<String>,
    /// Validated cookies scoped strictly to `douyin.com` and `*.douyin.com`.
    pub cookies: Vec<Cookie>,
}

impl std::fmt::Debug for AuthCookieBundle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthCookieBundle")
            .field("schema", &self.schema)
            .field("exported_at", &self.exported_at)
            .field("source_profile", &self.source_profile)
            .field("cookie_count", &self.cookies.len())
            .finish()
    }
}

#[derive(Deserialize)]
struct RawCookie {
    name: String,
    value: String,
    domain: String,
    #[serde(default)]
    path: Option<String>,
    #[serde(default, alias = "expirationDate")]
    expires: Option<f64>,
    #[serde(default, alias = "httpOnly")]
    http_only: Option<bool>,
    #[serde(default)]
    secure: Option<bool>,
    #[serde(default, alias = "sameSite")]
    same_site: Option<String>,
}

fn normalize_same_site(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() {
        return None;
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "strict" => Some("Strict".to_owned()),
        "lax" => Some("Lax".to_owned()),
        "none" | "no_restriction" => Some("None".to_owned()),
        _ => None,
    }
}

/// Parse and strictly validate a portable Douyin auth cookie bundle at the system boundary.
///
/// Accepts both `doudou.auth-bundle.v1` JSON objects and raw browser/cookie-editor JSON arrays.
/// Fails closed if input exceeds 2 MiB, contains an unknown schema, includes any empty or
/// non-Douyin cookie, or lacks a required Douyin session cookie.
pub fn parse_auth_bundle(raw: &str) -> Result<AuthCookieBundle> {
    if raw.len() > MAX_AUTH_BUNDLE_BYTES {
        return Err(DoudouError::new(
            "AUTH_BUNDLE_INVALID",
            format!(
                "Auth cookie bundle exceeds the maximum allowed size of {MAX_AUTH_BUNDLE_BYTES} bytes."
            ),
        ));
    }

    let parsed: Value = serde_json::from_str(raw).map_err(|err| {
        DoudouError::new(
            "AUTH_BUNDLE_INVALID",
            format!("Auth cookie bundle is not valid JSON: {err}"),
        )
    })?;

    let (exported_at, source_profile, raw_cookies) = match parsed {
        Value::Object(mut map) => {
            if let Some(schema_val) = map.get("schema") {
                let Some(schema_str) = schema_val.as_str() else {
                    return Err(DoudouError::new(
                        "AUTH_BUNDLE_INVALID",
                        "Auth cookie bundle 'schema' field must be a string.",
                    ));
                };
                if schema_str != AUTH_BUNDLE_SCHEMA {
                    return Err(DoudouError::new(
                        "AUTH_BUNDLE_INVALID",
                        format!(
                            "Unsupported auth cookie bundle schema '{schema_str}'; expected '{AUTH_BUNDLE_SCHEMA}'."
                        ),
                    ));
                }
            }
            let exported_at = map
                .get("exported_at")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map_or_else(utc_now, str::to_owned);
            let source_profile = map
                .get("source_profile")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let Some(Value::Array(items)) = map.remove("cookies") else {
                return Err(DoudouError::new(
                    "AUTH_BUNDLE_INVALID",
                    "Auth cookie bundle object must contain a 'cookies' array.",
                ));
            };
            (exported_at, source_profile, items)
        }
        Value::Array(items) => (utc_now(), None, items),
        _ => {
            return Err(DoudouError::new(
                "AUTH_BUNDLE_INVALID",
                "Auth cookie bundle must be a JSON object or cookie array.",
            ));
        }
    };

    let mut cookies: Vec<Cookie> = Vec::with_capacity(raw_cookies.len());
    let mut seen: HashMap<(String, String, String), usize> =
        HashMap::with_capacity(raw_cookies.len());

    for (index, item) in raw_cookies.into_iter().enumerate() {
        let raw_cookie: RawCookie = serde_json::from_value(item).map_err(|err| {
            DoudouError::new(
                "AUTH_BUNDLE_INVALID",
                format!("Cookie entry at index {index} is malformed: {err}"),
            )
        })?;

        let name = raw_cookie.name.trim().to_owned();
        if name.is_empty() {
            return Err(DoudouError::new(
                "AUTH_BUNDLE_INVALID",
                format!("Cookie entry at index {index} has an empty name."),
            ));
        }
        if raw_cookie.value.is_empty() {
            return Err(DoudouError::new(
                "AUTH_BUNDLE_INVALID",
                format!("Cookie '{name}' at index {index} has an empty value."),
            ));
        }

        let domain = raw_cookie.domain.trim().to_owned();
        if !is_allowed_douyin_cookie_domain(&domain) {
            return Err(DoudouError::new(
                "AUTH_BUNDLE_INVALID",
                format!(
                    "Cookie '{name}' has disallowed domain '{domain}'; only douyin.com and *.douyin.com are permitted."
                ),
            ));
        }

        let path = raw_cookie
            .path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("/")
            .to_owned();
        let expires = raw_cookie.expires.filter(|v| v.is_finite()).unwrap_or(-1.0);
        let cookie = Cookie {
            name: name.clone(),
            value: raw_cookie.value,
            domain: domain.clone(),
            path: path.clone(),
            expires,
            http_only: raw_cookie.http_only.unwrap_or(false),
            secure: raw_cookie.secure.unwrap_or(false),
            same_site: normalize_same_site(raw_cookie.same_site.as_deref()),
        };

        let key = (name, domain.to_ascii_lowercase(), path);
        if let Some(&existing_idx) = seen.get(&key) {
            cookies[existing_idx] = cookie;
        } else {
            seen.insert(key, cookies.len());
            cookies.push(cookie);
        }
    }

    if !contains_douyin_auth_cookie(&cookies) {
        return Err(DoudouError::new(
            "AUTH_BUNDLE_MISSING_SESSION",
            "Auth cookie bundle does not contain a required Douyin session cookie (sessionid, sessionid_ss, sid_tt, or uid_tt).",
        ));
    }

    Ok(AuthCookieBundle {
        schema: AUTH_BUNDLE_SCHEMA.to_owned(),
        exported_at,
        source_profile,
        cookies,
    })
}

fn read_auth_bundle_file(path: &Path) -> Result<String> {
    let file = fs::File::open(path).map_err(|err| {
        DoudouError::new(
            "IO_ERROR",
            format!(
                "Failed opening auth cookie bundle '{}': {err}",
                path.display()
            ),
        )
    })?;
    let mut bytes = Vec::new();
    file.take((MAX_AUTH_BUNDLE_BYTES as u64) + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| {
            DoudouError::new(
                "IO_ERROR",
                format!(
                    "Failed reading auth cookie bundle '{}': {err}",
                    path.display()
                ),
            )
        })?;
    if bytes.len() > MAX_AUTH_BUNDLE_BYTES {
        return Err(DoudouError::new(
            "AUTH_BUNDLE_INVALID",
            format!(
                "Auth cookie bundle exceeds the maximum allowed size of {MAX_AUTH_BUNDLE_BYTES} bytes."
            ),
        ));
    }
    String::from_utf8(bytes).map_err(|err| {
        DoudouError::new(
            "AUTH_BUNDLE_INVALID",
            format!("Auth cookie bundle is not valid UTF-8: {err}"),
        )
    })
}

fn is_blocking_captcha(kind: Option<VerificationKind>) -> bool {
    matches!(
        kind,
        Some(
            VerificationKind::Slider
                | VerificationKind::Passkey
                | VerificationKind::GenericVerification
        )
    )
}

fn verification_kind_str(kind: Option<VerificationKind>) -> Option<&'static str> {
    match kind {
        Some(VerificationKind::SmsCode) => Some("sms_code"),
        Some(VerificationKind::QuickLoginSms) => Some("quick_login_sms"),
        Some(VerificationKind::Slider) => Some("slider"),
        Some(VerificationKind::QrLogin) => Some("qr_login"),
        Some(VerificationKind::Passkey) => Some("passkey"),
        Some(_) => Some("generic_verification"),
        None => None,
    }
}

/// Export authenticated Douyin session cookies from the active profile browser session.
///
/// Writes a `0o600` JSON file when `output_path` is provided (returning metadata only, never
/// echoing cookie values), or embeds the bundle when `include_bundle` is `true`.
pub async fn auth_export(
    session: &Arc<AsyncMutex<ChromeSession>>,
    _home: &Path,
    _data_root: &Path,
    profile_name: &str,
    params: &Value,
) -> Result<Value> {
    let cookies = {
        let mut guard = session.lock().await;
        guard.export_douyin_cookies().await?
    };

    if !contains_douyin_auth_cookie(&cookies) {
        return Err(DoudouError::new(
            "LOGIN_REQUIRED",
            "The profile has no authenticated Douyin session cookies to export.",
        ));
    }

    let exported_at = utc_now();
    let cookie_count = cookies.len();
    let bundle = AuthCookieBundle {
        schema: AUTH_BUNDLE_SCHEMA.to_owned(),
        exported_at: exported_at.clone(),
        source_profile: Some(profile_name.to_owned()),
        cookies,
    };

    let output_path = params
        .get("output_path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let include_bundle = params
        .get("include_bundle")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if let Some(out_path) = output_path {
        let resolved_out =
            doudou_core::absolutize_path(&doudou_core::expand_tilde(Path::new(out_path)));
        let resolved_out_str = resolved_out.display().to_string();
        atomic_write_json(&resolved_out, &bundle, Some(0o600))?;
        Ok(json!({
            "status": "exported",
            "schema": AUTH_BUNDLE_SCHEMA,
            "profile_id": profile_name,
            "output_path": resolved_out_str,
            "cookie_count": cookie_count,
            "has_auth_cookie": true,
            "exported_at": exported_at,
        }))
    } else if include_bundle {
        Ok(json!({
            "status": "exported",
            "schema": AUTH_BUNDLE_SCHEMA,
            "profile_id": profile_name,
            "cookie_count": cookie_count,
            "has_auth_cookie": true,
            "exported_at": exported_at,
            "bundle": bundle,
        }))
    } else {
        Err(DoudouError::new(
            "MISSING_ARGUMENT",
            "Specify --output <path> or --stdout to export auth cookies.",
        ))
    }
}

/// Import a validated Douyin auth cookie bundle into the profile session and verify login state.
///
/// Parses and validates the bundle strictly before acquiring the session lock or touching Chrome.
/// Fails closed on disallowed domains, missing session cookies, captcha/secondary verification,
/// or rejected sessions.
pub async fn auth_import(
    session: &Arc<AsyncMutex<ChromeSession>>,
    home: &Path,
    data_root: &Path,
    profile_name: &str,
    params: &Value,
) -> Result<Value> {
    let bundle_json = params
        .get("bundle_json")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let input_path = params
        .get("input_path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let raw = if let Some(inline) = bundle_json {
        inline.to_owned()
    } else if let Some(path_str) = input_path {
        let resolved_in =
            doudou_core::absolutize_path(&doudou_core::expand_tilde(Path::new(path_str)));
        read_auth_bundle_file(&resolved_in)?
    } else {
        return Err(DoudouError::new(
            "MISSING_ARGUMENT",
            "Specify --input <path> or --stdin to import auth cookies.",
        ));
    };

    let bundle = parse_auth_bundle(&raw)?;

    let (imported_count, login, page_url) = {
        let mut guard = session.lock().await;
        let imported_count = guard.import_douyin_cookies(&bundle.cookies).await?;
        let _ = guard.navigate_douyin("/chat").await?;

        let mut login = guard.classify_login().await?;
        if guard.mode() != SessionMode::Fake
            && !login.valid
            && !login.verification_visible
            && guard.has_douyin_auth_cookie().await
        {
            let deadline = Instant::now() + IMPORT_SETTLE_TIMEOUT;
            while Instant::now() < deadline {
                tokio::time::sleep(IMPORT_SETTLE_POLL_INTERVAL).await;
                login = guard.classify_login().await?;
                if login.valid
                    || login.verification_visible
                    || !guard.has_douyin_auth_cookie().await
                {
                    break;
                }
            }
        }

        if is_blocking_captcha(login.verification_kind) {
            return Err(DoudouError::new(
                "VERIFICATION_REQUIRED",
                "Douyin presented an interactive verification challenge after cookie import.",
            )
            .with_details(json!({
                "status": "verification_required",
                "profile_id": profile_name,
                "verification_kind": verification_kind_str(login.verification_kind),
                "imported_cookie_count": imported_count,
                "checked_at": utc_now(),
            })));
        }

        if login.valid || login.verification_kind == Some(VerificationKind::SmsCode) {
            let secondary_mask = guard.has_secondary_verify_mask().await.unwrap_or(false);
            let secondary_ax = super::auth::resolve_ax_auth_controls(&guard.ax_tree().await?)
                .secondary_verification;
            if secondary_mask || secondary_ax {
                return Err(DoudouError::new(
                    "VERIFICATION_REQUIRED",
                    "Douyin requires secondary SMS verification after cookie import.",
                )
                .with_details(json!({
                    "status": "verification_required",
                    "profile_id": profile_name,
                    "verification_kind": "sms_code",
                    "imported_cookie_count": imported_count,
                    "checked_at": utc_now(),
                })));
            }
        }

        if !login.valid {
            return Err(DoudouError::new(
                "AUTH_IMPORT_REJECTED",
                "Imported Douyin cookies did not produce a valid authenticated session.",
            )
            .with_details(json!({
                "profile_id": profile_name,
                "imported_cookie_count": imported_count,
                "login": login,
                "checked_at": utc_now(),
            })));
        }

        let status = guard.status().await;
        (imported_count, login, status.page_url)
    };

    let checked_at = utc_now();
    let mut patch = Map::new();
    patch.insert("login_status".to_owned(), json!("valid"));
    patch.insert("last_login_verified_at".to_owned(), json!(checked_at));
    patch.insert("last_error_code".to_owned(), Value::Null);
    let _ = update_profile(home, data_root, profile_name, &patch);

    Ok(json!({
        "status": "authenticated",
        "profile_id": profile_name,
        "imported_cookie_count": imported_count,
        "login": login,
        "page_url": page_url,
        "checked_at": checked_at,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use doudou_cdp::{AxNode, CdpPageOps as _, FakeBrowserSession, FakeCdpPage};
    use doudou_core::profile_paths;
    use doudou_storage::{create_profile, load_profile};

    fn sample_auth_cookie(name: &str, value: &str, domain: &str) -> Cookie {
        Cookie {
            name: name.to_owned(),
            value: value.to_owned(),
            domain: domain.to_owned(),
            path: "/".to_owned(),
            expires: 1_900_000_000.0,
            http_only: true,
            secure: true,
            same_site: Some("Lax".to_owned()),
        }
    }

    fn valid_bundle_json(secret: &str) -> String {
        json!({
            "schema": AUTH_BUNDLE_SCHEMA,
            "exported_at": "2026-12-03T06:00:00.000Z",
            "source_profile": "desktop-main",
            "cookies": [
                {
                    "name": "sessionid",
                    "value": secret,
                    "domain": ".douyin.com",
                    "path": "/",
                    "expires": 1_900_000_000.0,
                    "http_only": true,
                    "secure": true,
                    "same_site": "Lax"
                },
                {
                    "name": "ttwid",
                    "value": "ttwid-val",
                    "domain": "www.douyin.com",
                    "path": "",
                    "expires": -1.0,
                    "http_only": false,
                    "secure": true,
                    "same_site": null
                }
            ]
        })
        .to_string()
    }

    fn secondary_ax_nodes() -> Vec<AxNode> {
        let ax = |id: i64, parent: i64, role: &str, name: &str| AxNode {
            node_id: id.to_string(),
            parent_id: (parent != 0).then(|| parent.to_string()),
            role: role.to_owned(),
            name: name.to_owned(),
            description: String::new(),
            value: String::new(),
            disabled: false,
            focused: false,
            ignored: false,
            backend_dom_node_id: Some(id),
            child_ids: Vec::new(),
        };
        vec![
            ax(1, 0, "RootWebArea", ""),
            ax(2, 1, "dialog", ""),
            ax(3, 2, "heading", "身份验证"),
            ax(4, 2, "textbox", "验证码"),
            ax(5, 2, "button", "接收短信验证码"),
            ax(6, 2, "button", "验证"),
        ]
    }

    #[test]
    fn parse_auth_bundle_accepts_doudou_schema_and_normalizes_fields() {
        let raw = valid_bundle_json("secret-session-token");
        let bundle = parse_auth_bundle(&raw).expect("valid doudou bundle");
        assert_eq!(bundle.schema, AUTH_BUNDLE_SCHEMA);
        assert_eq!(bundle.exported_at, "2026-12-03T06:00:00.000Z");
        assert_eq!(bundle.source_profile.as_deref(), Some("desktop-main"));
        assert_eq!(bundle.cookies.len(), 2);
        assert_eq!(bundle.cookies[0].name, "sessionid");
        assert_eq!(bundle.cookies[0].same_site.as_deref(), Some("Lax"));
        assert_eq!(bundle.cookies[1].path, "/");
        assert_eq!(bundle.cookies[1].same_site, None);
    }

    #[test]
    fn parse_auth_bundle_accepts_browser_cookie_editor_array_and_deduplicates_last_wins() {
        let raw = json!([
            {
                "name": " sessionid ",
                "value": "old-session-value",
                "domain": ".DOUYIN.COM",
                "path": "/",
                "expirationDate": 1_800_000_000.5,
                "httpOnly": false,
                "secure": false,
                "sameSite": "unspecified"
            },
            {
                "name": "sessionid",
                "value": "newest-session-value",
                "domain": ".douyin.com",
                "expirationDate": 1_900_000_000.25,
                "httpOnly": true,
                "secure": true,
                "sameSite": "no_restriction"
            },
            {
                "name": "sid_tt",
                "value": "sid-value",
                "domain": "sso.douyin.com",
                "path": "/auth",
                "sameSite": "STRICT"
            }
        ])
        .to_string();

        let bundle = parse_auth_bundle(&raw).expect("valid cookie-editor array");
        assert_eq!(bundle.schema, AUTH_BUNDLE_SCHEMA);
        assert_eq!(bundle.source_profile, None);
        assert_eq!(bundle.cookies.len(), 2);

        let session = &bundle.cookies[0];
        assert_eq!(session.name, "sessionid");
        assert_eq!(session.value, "newest-session-value");
        assert_eq!(session.domain, ".douyin.com");
        assert_eq!(session.path, "/");
        assert_eq!(session.expires.to_bits(), 1_900_000_000.25_f64.to_bits());
        assert!(session.http_only);
        assert!(session.secure);
        assert_eq!(session.same_site.as_deref(), Some("None"));

        let sid = &bundle.cookies[1];
        assert_eq!(sid.path, "/auth");
        assert_eq!(sid.expires.to_bits(), (-1.0_f64).to_bits());
        assert_eq!(sid.same_site.as_deref(), Some("Strict"));
    }

    #[test]
    fn parse_auth_bundle_rejects_bad_schema_disallowed_domains_missing_session_and_oversized() {
        let bad_schema = json!({
            "schema": "doudou.auth-bundle.v999",
            "cookies": [
                {"name": "sessionid", "value": "tok", "domain": ".douyin.com"}
            ]
        })
        .to_string();
        assert_eq!(
            parse_auth_bundle(&bad_schema).unwrap_err().code,
            "AUTH_BUNDLE_INVALID"
        );

        for evil_domain in ["evil-douyin.com", "example.com", "douyin.com.attacker.net"] {
            let mixed = json!([
                {"name": "sessionid", "value": "tok", "domain": ".douyin.com"},
                {"name": "leak", "value": "x", "domain": evil_domain}
            ])
            .to_string();
            assert_eq!(
                parse_auth_bundle(&mixed).unwrap_err().code,
                "AUTH_BUNDLE_INVALID",
                "domain {evil_domain} must be rejected"
            );
        }

        let no_session = json!([
            {"name": "ttwid", "value": "guest-only", "domain": ".douyin.com"}
        ])
        .to_string();
        assert_eq!(
            parse_auth_bundle(&no_session).unwrap_err().code,
            "AUTH_BUNDLE_MISSING_SESSION"
        );

        let empty_value = json!([
            {"name": "sessionid", "value": "", "domain": ".douyin.com"}
        ])
        .to_string();
        assert_eq!(
            parse_auth_bundle(&empty_value).unwrap_err().code,
            "AUTH_BUNDLE_INVALID"
        );

        let oversized = " ".repeat(MAX_AUTH_BUNDLE_BYTES + 1);
        assert_eq!(
            parse_auth_bundle(&oversized).unwrap_err().code,
            "AUTH_BUNDLE_INVALID"
        );
    }

    #[test]
    fn auth_cookie_bundle_debug_redacts_cookie_values() {
        let secret = "super-secret-sessionid-9f8e7d6c";
        let bundle = AuthCookieBundle {
            schema: AUTH_BUNDLE_SCHEMA.to_owned(),
            exported_at: "2026-12-03T06:00:00.000Z".to_owned(),
            source_profile: Some("desktop".to_owned()),
            cookies: vec![sample_auth_cookie("sessionid", secret, ".douyin.com")],
        };

        let rendered = format!("{bundle:?}");
        assert!(rendered.contains("cookie_count: 1"));
        assert!(rendered.contains("doudou.auth-bundle.v1"));
        assert!(
            !rendered.contains(secret),
            "Debug output leaked cookie secret: {rendered}"
        );
        assert!(!rendered.contains("sessionid"));
    }

    #[tokio::test]
    async fn auth_export_fails_closed_when_unauthenticated_and_writes_redacted_file_when_authenticated()
     {
        let dir = tempfile::tempdir().unwrap();
        let paths = profile_paths(dir.path(), dir.path(), "export-test").unwrap();
        let page = Arc::new(FakeCdpPage::new());
        page.set_cookies(vec![sample_auth_cookie("ttwid", "guest", ".douyin.com")]);
        let session = Arc::new(AsyncMutex::new(
            FakeBrowserSession::from_page(paths, page.clone()).into_chrome_session(),
        ));

        let out_file = dir.path().join("bundle.json");
        let unauth_err = auth_export(
            &session,
            dir.path(),
            dir.path(),
            "export-test",
            &json!({"output_path": out_file.display().to_string()}),
        )
        .await
        .unwrap_err();
        assert_eq!(unauth_err.code, "LOGIN_REQUIRED");
        assert!(!out_file.exists());

        let secret = "exported-secret-cookie-value";
        page.set_cookies(vec![
            sample_auth_cookie("sessionid", secret, ".douyin.com"),
            sample_auth_cookie("ttwid", "guest", ".douyin.com"),
        ]);

        let missing_arg = auth_export(&session, dir.path(), dir.path(), "export-test", &json!({}))
            .await
            .unwrap_err();
        assert_eq!(missing_arg.code, "MISSING_ARGUMENT");

        let exported = auth_export(
            &session,
            dir.path(),
            dir.path(),
            "export-test",
            &json!({"output_path": out_file.display().to_string()}),
        )
        .await
        .unwrap();
        assert_eq!(exported["status"], "exported");
        assert_eq!(exported["schema"], AUTH_BUNDLE_SCHEMA);
        assert_eq!(exported["profile_id"], "export-test");
        assert_eq!(exported["cookie_count"], 2);
        assert_eq!(exported["has_auth_cookie"], true);
        assert!(exported.get("bundle").is_none());
        assert!(
            !exported.to_string().contains(secret),
            "metadata response must never echo cookie secrets"
        );

        let disk_raw = fs::read_to_string(&out_file).unwrap();
        let reparsed = parse_auth_bundle(&disk_raw).unwrap();
        assert_eq!(reparsed.cookies.len(), 2);
        assert_eq!(reparsed.source_profile.as_deref(), Some("export-test"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::metadata(&out_file).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let stdout_export = auth_export(
            &session,
            dir.path(),
            dir.path(),
            "export-test",
            &json!({"include_bundle": true}),
        )
        .await
        .unwrap();
        assert_eq!(stdout_export["bundle"]["schema"], AUTH_BUNDLE_SCHEMA);
        assert_eq!(
            stdout_export["bundle"]["cookies"].as_array().unwrap().len(),
            2
        );
    }

    #[tokio::test]
    async fn auth_import_fails_closed_before_touching_chrome_on_bad_domain() {
        let dir = tempfile::tempdir().unwrap();
        let paths = profile_paths(dir.path(), dir.path(), "guard-test").unwrap();
        let page = Arc::new(FakeCdpPage::new());
        page.set_cookies(vec![sample_auth_cookie(
            "existing",
            "keep-me",
            ".douyin.com",
        )]);
        let session = Arc::new(AsyncMutex::new(
            FakeBrowserSession::from_page(paths, page.clone()).into_chrome_session(),
        ));

        let bad_bundle = json!([
            {"name": "sessionid", "value": "tok", "domain": ".douyin.com"},
            {"name": "evil", "value": "bad", "domain": "evil-douyin.com"}
        ])
        .to_string();

        // Hold the session lock while calling auth_import: if validation touched the lock or
        // Chrome, this would block instead of returning AUTH_BUNDLE_INVALID immediately.
        let held_lock = session.lock().await;
        let err = auth_import(
            &session,
            dir.path(),
            dir.path(),
            "guard-test",
            &json!({"bundle_json": bad_bundle}),
        )
        .await
        .unwrap_err();
        drop(held_lock);

        assert_eq!(err.code, "AUTH_BUNDLE_INVALID");
        assert_eq!(page.navigations(), Vec::<String>::new());
        assert_eq!(page.evaluations(), Vec::<doudou_cdp::RecordedEval>::new());
        let missing_err = auth_import(&session, dir.path(), dir.path(), "guard-test", &json!({}))
            .await
            .unwrap_err();
        assert_eq!(missing_err.code, "MISSING_ARGUMENT");

        let jar = page.cookies(&[]).await.unwrap();
        assert_eq!(jar.len(), 1);
        assert_eq!(jar[0].name, "existing");
    }

    #[tokio::test]
    async fn auth_import_fails_closed_when_session_is_rejected_or_verification_appears() {
        let dir = tempfile::tempdir().unwrap();
        let paths = profile_paths(dir.path(), dir.path(), "reject-test").unwrap();
        let page = Arc::new(FakeCdpPage::new());
        let session = Arc::new(AsyncMutex::new(
            FakeBrowserSession::from_page(paths, page.clone()).into_chrome_session(),
        ));
        let raw = valid_bundle_json("expired-token");

        // Case 1: cookies injected, /chat does not authenticate -> AUTH_IMPORT_REJECTED.
        let rejected = auth_import(
            &session,
            dir.path(),
            dir.path(),
            "reject-test",
            &json!({"bundle_json": raw}),
        )
        .await
        .unwrap_err();
        assert_eq!(rejected.code, "AUTH_IMPORT_REJECTED");
        assert_eq!(
            rejected.details.as_ref().unwrap()["imported_cookie_count"],
            json!(2)
        );

        // Case 2: slider captcha appears -> VERIFICATION_REQUIRED.
        page.push_eval_result("Passkey", json!("slider"));
        let captcha = auth_import(
            &session,
            dir.path(),
            dir.path(),
            "reject-test",
            &json!({"bundle_json": raw}),
        )
        .await
        .unwrap_err();
        assert_eq!(captcha.code, "VERIFICATION_REQUIRED");
        assert_eq!(
            captcha.details.as_ref().unwrap()["verification_kind"],
            json!("slider")
        );

        // Case 3: login.valid is true, but AX secondary verification modal is active -> VERIFICATION_REQUIRED.
        let page2 = Arc::new(FakeCdpPage::new());
        page2.push_eval_result("conversation-item", json!(true));
        page2.set_ax_tree(secondary_ax_nodes());
        let paths2 = profile_paths(dir.path(), dir.path(), "secondary-test").unwrap();
        let session2 = Arc::new(AsyncMutex::new(
            FakeBrowserSession::from_page(paths2, page2).into_chrome_session(),
        ));
        let secondary = auth_import(
            &session2,
            dir.path(),
            dir.path(),
            "secondary-test",
            &json!({"bundle_json": raw}),
        )
        .await
        .unwrap_err();
        assert_eq!(secondary.code, "VERIFICATION_REQUIRED");
        assert_eq!(
            secondary.details.as_ref().unwrap()["verification_kind"],
            json!("sms_code")
        );

        // Case 4: login.valid is true, AX tree empty, but .second-verify-mask DOM overlay is visible.
        let page3 = Arc::new(FakeCdpPage::new());
        page3.push_eval_result("conversation-item", json!(true));
        page3.push_eval_result("some(isVisible)", json!(true));
        let paths3 = profile_paths(dir.path(), dir.path(), "mask-test").unwrap();
        let session3 = Arc::new(AsyncMutex::new(
            FakeBrowserSession::from_page(paths3, page3).into_chrome_session(),
        ));
        let masked = auth_import(
            &session3,
            dir.path(),
            dir.path(),
            "mask-test",
            &json!({"bundle_json": raw}),
        )
        .await
        .unwrap_err();
        assert_eq!(masked.code, "VERIFICATION_REQUIRED");
        assert_eq!(
            masked.details.as_ref().unwrap()["verification_kind"],
            json!("sms_code")
        );
    }

    #[tokio::test]
    async fn auth_import_succeeds_from_file_and_updates_profile_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let data_root = dir.path().join("data");
        let (_, paths) = create_profile(&home, &data_root, "server-bot", None).unwrap();

        let bundle_path = dir.path().join("imported-bundle.json");
        fs::write(&bundle_path, valid_bundle_json("valid-session-token")).unwrap();

        let page = Arc::new(FakeCdpPage::new());
        page.push_eval_result("conversation-item", json!(true));
        let session = Arc::new(AsyncMutex::new(
            FakeBrowserSession::from_page(paths, page.clone()).into_chrome_session(),
        ));

        let result = auth_import(
            &session,
            &home,
            &data_root,
            "server-bot",
            &json!({"input_path": bundle_path.display().to_string()}),
        )
        .await
        .unwrap();

        assert_eq!(result["status"], "authenticated");
        assert_eq!(result["profile_id"], "server-bot");
        assert_eq!(result["imported_cookie_count"], 2);
        assert_eq!(result["login"]["valid"], true);
        assert_eq!(result["page_url"], "https://www.douyin.com/chat");
        assert_eq!(page.navigations(), vec!["https://www.douyin.com/chat"]);

        let (profile, _) = load_profile(&home, &data_root, "server-bot").unwrap();
        assert_eq!(profile["login_status"], "valid");
        assert!(profile["last_login_verified_at"].as_str().is_some());
        assert!(profile["last_error_code"].is_null());
    }
}
