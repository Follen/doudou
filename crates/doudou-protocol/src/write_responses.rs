//! Web write request encoding, field validation, and response classification.

use std::collections::BTreeMap;

use doudou_core::{DoudouError, Result, sha256_bytes};
use serde_json::{Map, Value, json};
use url::Url;

/// Common query parameters for Douyin's PC web endpoints.
pub const WEB_COMMON_QUERY: &str = "device_platform=webapp&aid=6383&channel=channel_pc_web&pc_client_type=1&version_code=170400&version_name=17.4.0&cookie_enabled=true&platform=PC";

/// Build a Douyin Web API URL and form-encode any extra query pairs.
pub fn build_web_api_url(path: &str, extra_query: &[(&str, &str)]) -> String {
    let mut url = Url::parse("https://www.douyin.com").expect("valid Douyin origin");
    url.set_path(path);
    url.set_query(Some(WEB_COMMON_QUERY));
    url.query_pairs_mut().extend_pairs(extra_query);
    url.into()
}

/// Extract the token from the second segment of an `x-ware-csrf-token` header.
pub fn parse_secsdk_csrf_token(header_value: &str) -> Option<String> {
    header_value
        .split(',')
        .nth(1)
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .map(str::to_owned)
}

/// Uploaded image metadata attached to a Douyin web comment publish form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommentImageAttachment {
    pub uri: String,
    pub width: u64,
    pub height: u64,
    pub format: String,
}

/// Build a top-level comment or a reply to a root or nested comment.
pub fn build_comment_publish_form(
    aweme_id: &str,
    text: &str,
    reply_id: Option<&str>,
    reply_to_reply_id: Option<&str>,
) -> Vec<(String, String)> {
    build_comment_publish_form_with_image(aweme_id, text, reply_id, reply_to_reply_id, None)
}

/// Build a top-level comment or reply form with an optional uploaded comment image.
pub fn build_comment_publish_form_with_image(
    aweme_id: &str,
    text: &str,
    reply_id: Option<&str>,
    reply_to_reply_id: Option<&str>,
    image: Option<&CommentImageAttachment>,
) -> Vec<(String, String)> {
    let mut fields = vec![
        ("aweme_id".to_owned(), aweme_id.to_owned()),
        ("text".to_owned(), text.to_owned()),
        ("text_extra".to_owned(), "[]".to_owned()),
        ("comment_send_celltime".to_owned(), "2340".to_owned()),
        ("comment_video_celltime".to_owned(), "5120".to_owned()),
        ("one_level_comment_rank".to_owned(), "-1".to_owned()),
        ("paste_edit_method".to_owned(), "non_paste".to_owned()),
    ];
    for (key, id) in [
        ("reply_id", reply_id),
        ("reply_to_reply_id", reply_to_reply_id),
    ] {
        if let Some(id) = id.filter(|s| !s.is_empty()) {
            fields.push((key.to_owned(), id.to_owned()));
        }
    }
    if let Some(img) = image {
        fields.push(("image_uri_list".to_owned(), img.uri.clone()));
        fields.push(("image_widths".to_owned(), img.width.to_string()));
        fields.push(("image_heights".to_owned(), img.height.to_string()));
        fields.push(("image_formats".to_owned(), img.format.clone()));
    }
    fields
}

/// Build a main-site comment delete form (`POST /aweme/v1/web/comment/delete`).
pub fn build_comment_delete_form(cid: &str) -> Vec<(String, String)> {
    [("cid", cid), ("channel_id", "0"), ("app_name", "aweme")]
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .into()
}

/// Build a video digg (like/unlike) form (`POST /aweme/v1/web/commit/item/digg`).
pub fn build_video_digg_form(aweme_id: &str, like: bool) -> Vec<(String, String)> {
    [
        ("aweme_id", aweme_id),
        ("type", if like { "1" } else { "0" }),
        ("item_type", "0"),
    ]
    .map(|(k, v)| (k.to_owned(), v.to_owned()))
    .into()
}

/// Build a video collect (favorite/unfavorite) form (`POST /aweme/v1/web/aweme/collect/`).
pub fn build_video_collect_form(aweme_id: &str, collect: bool) -> Vec<(String, String)> {
    [
        ("aweme_id", aweme_id),
        ("action", if collect { "1" } else { "0" }),
        ("aweme_type", "0"),
    ]
    .map(|(k, v)| (k.to_owned(), v.to_owned()))
    .into()
}

/// Build a like or unlike form for one comment.
pub fn build_comment_digg_form(aweme_id: &str, cid: &str, like: bool) -> Vec<(String, String)> {
    [
        ("aweme_id", aweme_id),
        ("cid", cid),
        ("digg_type", if like { "1" } else { "2" }),
        ("channel_id", "0"),
    ]
    .map(|(k, v)| (k.to_owned(), v.to_owned()))
    .into()
}

/// Decode query and JSON/form request fields used to verify page-generated writes.
pub fn request_fields(raw_url: &str, body: &[u8]) -> BTreeMap<String, String> {
    let mut fields = BTreeMap::new();
    if let Ok(parsed) = Url::parse(raw_url) {
        for (k, v) in parsed.query_pairs() {
            fields.insert(k.into_owned(), v.into_owned());
        }
    }
    if !body.is_empty() {
        let decoded = String::from_utf8_lossy(body);
        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&decoded) {
            for (k, v) in map {
                match v {
                    Value::String(s) => {
                        fields.insert(k, s);
                    }
                    Value::Number(n) => {
                        fields.insert(k, n.to_string());
                    }
                    Value::Bool(b) => {
                        fields.insert(k, b.to_string());
                    }
                    _ => {}
                }
            }
        } else {
            for (k, v) in url::form_urlencoded::parse(body) {
                fields.insert(k.into_owned(), v.into_owned());
            }
        }
    }
    fields
}

/// Verify that a captured comment write/like request matches the confirmed plan fields.
pub fn validate_comment_request(
    fields: &BTreeMap<String, String>,
    aweme_id: &str,
    text: Option<&str>,
    comment_id: Option<&str>,
    digg_type: Option<&str>,
) -> Result<BTreeMap<String, String>> {
    validate_comment_request_with_parent(fields, aweme_id, text, comment_id, None, digg_type)
}

/// Verify that a captured comment write/like request matches the confirmed plan fields,
/// including an optional `reply_to_reply_id` when replying to a nested reply.
pub fn validate_comment_request_with_parent(
    fields: &BTreeMap<String, String>,
    aweme_id: &str,
    text: Option<&str>,
    comment_id: Option<&str>,
    reply_to_reply_id: Option<&str>,
    digg_type: Option<&str>,
) -> Result<BTreeMap<String, String>> {
    let actual_aweme = fields
        .get("aweme_id")
        .or_else(|| fields.get("item_id"))
        .map(String::as_str);
    let actual_text = fields.get("text").map(String::as_str);
    let actual_comment = fields
        .get("comment_id")
        .or_else(|| fields.get("cid"))
        .or_else(|| fields.get("reply_id"))
        .map(String::as_str);
    let actual_reply_to_reply = fields
        .get("reply_to_reply_id")
        .map(String::as_str)
        .filter(|s| !s.is_empty() && *s != "0");
    let actual_digg = fields.get("digg_type").map(String::as_str);

    let mut mismatches = Vec::new();
    if actual_aweme != Some(aweme_id) {
        mismatches.push("aweme_id");
    }
    if let Some(expected_text) = text {
        let expected_norm = expected_text.replace("\r\n", "\n");
        let text_ok = actual_text.is_some_and(|actual| {
            let actual_norm = actual.replace("\r\n", "\n");
            actual == expected_text
                || actual_norm == expected_norm
                || actual_norm == expected_norm.trim_end_matches('\n')
        });
        if !text_ok {
            mismatches.push("text");
        }
    }
    if let Some(expected_cid) = comment_id
        && actual_comment != Some(expected_cid)
    {
        mismatches.push("comment_id");
    }
    match reply_to_reply_id {
        Some(expected_parent) => {
            if actual_reply_to_reply != Some(expected_parent) {
                mismatches.push("reply_to_reply_id");
            }
        }
        None if digg_type.is_none() => {
            if let Some(actual_parent) = actual_reply_to_reply
                && comment_id != Some(actual_parent)
            {
                mismatches.push("reply_to_reply_id");
            }
        }
        None => {}
    }
    if let Some(expected_digg) = digg_type
        && actual_digg != Some(expected_digg)
    {
        mismatches.push("digg_type");
    }
    if !mismatches.is_empty() {
        return Err(DoudouError::new(
            "PAGE_WRITE_REQUEST_DRIFTED",
            "The page-generated write request did not match the confirmed plan.",
        )
        .with_details(json!({
            "write_started": true,
            "mismatched_fields": mismatches,
        })));
    }

    let mut verified = BTreeMap::new();
    verified.insert("aweme_id".to_owned(), aweme_id.to_owned());
    if let Some(t) = actual_text
        && text.is_some()
    {
        verified.insert("text".to_owned(), t.to_owned());
    }
    if let Some(c) = actual_comment
        && comment_id.is_some()
    {
        verified.insert("comment_id".to_owned(), c.to_owned());
    }
    if let Some(parent) = actual_reply_to_reply
        && reply_to_reply_id.is_some()
    {
        verified.insert("reply_to_reply_id".to_owned(), parent.to_owned());
    }
    if let Some(d) = actual_digg
        && digg_type.is_some()
    {
        verified.insert("digg_type".to_owned(), d.to_owned());
    }
    Ok(verified)
}

/// Optional redacted response context used to enrich page-write diagnostics without
/// ever exposing cookies, CSRF tokens, `sec_uid`, or raw gateway header values.
#[derive(Debug, Default, Clone, Copy)]
pub struct PageWriteResponseContext<'a> {
    /// Sanitized request endpoint path (no query string).
    pub endpoint_path: Option<&'a str>,
    /// Lowercased response headers returned by the in-page fetch transport.
    pub response_headers: Option<&'a BTreeMap<String, String>>,
}

fn header_ci<'a>(headers: &'a BTreeMap<String, String>, name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.trim())
        .filter(|v| !v.is_empty())
}

/// Classify a captured page-generated write response body and HTTP status.
pub fn parse_page_write_response(
    body: &[u8],
    http_status: u16,
    operation: &str,
) -> Result<Map<String, Value>> {
    parse_page_write_response_with_context(
        body,
        http_status,
        operation,
        PageWriteResponseContext::default(),
    )
}

/// Classify a captured page-generated write response body, HTTP status, and optional
/// redacted response context (endpoint path, response content-type, `x-tt-logid` presence,
/// and `x-tt-verify-passport-decision` presence).
pub fn parse_page_write_response_with_context(
    body: &[u8],
    http_status: u16,
    operation: &str,
    context: PageWriteResponseContext<'_>,
) -> Result<Map<String, Value>> {
    let mut metadata = Map::new();
    metadata.insert("write_started".to_owned(), json!(true));
    metadata.insert("operation".to_owned(), json!(operation));
    metadata.insert("http_status".to_owned(), json!(http_status));
    metadata.insert("response_bytes".to_owned(), json!(body.len()));
    metadata.insert("response_sha256".to_owned(), json!(sha256_bytes(body)));

    if let Some(path) = context.endpoint_path.filter(|p| !p.is_empty()) {
        let sanitized_path = path.split(['?', '#']).next().unwrap_or(path);
        metadata.insert("endpoint_path".to_owned(), json!(sanitized_path));
    }

    let mut has_logid: Option<bool> = None;
    let mut has_verify_passport = false;
    if let Some(headers) = context.response_headers {
        if let Some(ct) = header_ci(headers, "content-type") {
            metadata.insert("response_content_type".to_owned(), json!(ct));
        }
        let logid_present = header_ci(headers, "x-tt-logid").is_some();
        has_logid = Some(logid_present);
        metadata.insert("has_logid".to_owned(), json!(logid_present));
        has_verify_passport = header_ci(headers, "x-tt-verify-passport-decision").is_some();
        if has_verify_passport {
            metadata.insert("has_verify_passport_decision".to_owned(), json!(true));
        }
    }

    if has_verify_passport {
        metadata.insert("result_known".to_owned(), json!(true));
        metadata.insert("gateway_decision".to_owned(), json!("VERIFY_PASSPORT"));
        return Err(DoudouError::new(
            "WRITE_VERIFICATION_REQUIRED",
            "The page write reached secondary passport verification.",
        )
        .with_details(Value::Object(metadata)));
    }

    if body.is_empty() {
        let message = if (200..300).contains(&http_status) {
            let hint = if has_logid == Some(false) {
                "edge_or_signature_rejection_no_backend_logid"
            } else {
                "empty_2xx_body_verify_via_readonly_check"
            };
            metadata.insert("empty_2xx_hint".to_owned(), json!(hint));
            "The page write returned an empty HTTP 2xx response (0 bytes), which typically indicates an edge, signature, or session rejection without a receipt; run a read-only check before creating a new plan."
        } else {
            "The page write returned an empty response."
        };
        return Err(
            DoudouError::new("WRITE_RESULT_UNKNOWN", message).with_details(Value::Object(metadata))
        );
    }
    let parsed: Value = serde_json::from_slice(body).map_err(|_| {
        DoudouError::new(
            "WRITE_RESULT_UNKNOWN",
            "The page write returned a non-JSON response.",
        )
        .with_details(Value::Object(metadata.clone()))
    })?;
    let Value::Object(obj) = parsed else {
        return Err(DoudouError::new(
            "WRITE_RESULT_UNKNOWN",
            "The page write response was not an object.",
        )
        .with_details(Value::Object(metadata)));
    };

    let decision = obj
        .get("decision")
        .and_then(Value::as_str)
        .or_else(|| {
            obj.get("data")
                .and_then(|d| d.get("decision"))
                .and_then(Value::as_str)
        })
        .unwrap_or("");
    if decision.eq_ignore_ascii_case("KICK") {
        metadata.insert("result_known".to_owned(), json!(true));
        metadata.insert("gateway_decision".to_owned(), json!("KICK"));
        return Err(DoudouError::new(
            "WRITE_VERIFICATION_REQUIRED",
            "The page write reached account verification.",
        )
        .with_details(Value::Object(metadata)));
    }

    let status_code = obj.get("status_code").or_else(|| obj.get("statusCode"));
    let explicit_business_error = match status_code {
        None | Some(Value::Null) => false,
        Some(Value::Number(n)) => n.as_i64() != Some(0),
        _ => true,
    };
    if explicit_business_error {
        metadata.remove("write_started");
        metadata.insert("result_known".to_owned(), json!(true));
        metadata.insert(
            "status_code".to_owned(),
            status_code.cloned().unwrap_or(Value::Null),
        );
        let status_msg = obj
            .get("status_msg")
            .or_else(|| obj.get("statusMsg"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(msg) = status_msg {
            metadata.insert("status_msg".to_owned(), json!(msg));
        }
        let is_creator_endpoint = context
            .endpoint_path
            .is_some_and(|p| p.starts_with("/web/api/") || p.starts_with("/aweme/janus/creator/"));
        if is_creator_endpoint && status_code.and_then(Value::as_i64) == Some(8) {
            return Err(DoudouError::new(
                "CREATOR_AUTH_UNAVAILABLE",
                status_msg.unwrap_or("Creator Studio session is not logged in."),
            )
            .with_details(Value::Object(metadata)));
        }
        return Err(DoudouError::new(
            "VIDEO_WRITE_FAILED",
            status_msg.unwrap_or("The page write returned a business error."),
        )
        .with_details(Value::Object(metadata)));
    }
    if !(200..300).contains(&http_status) {
        metadata.insert("result_known".to_owned(), json!(false));
        return Err(DoudouError::new(
            "WRITE_RESULT_UNKNOWN",
            format!("The page write returned non-success HTTP status {http_status} without a business status_code."),
        )
        .with_details(Value::Object(metadata)));
    }
    Ok(obj)
}

/// Extract the created comment object from a publish response payload.
pub fn response_comment(value: &Map<String, Value>) -> Option<&Map<String, Value>> {
    value.get("comment").and_then(Value::as_object).or_else(|| {
        value
            .get("data")
            .and_then(Value::as_object)
            .and_then(|d| d.get("comment"))
            .and_then(Value::as_object)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contracts::web_path;

    #[test]
    fn csrf_header_requires_a_nonempty_second_segment() {
        assert_eq!(
            parse_secsdk_csrf_token("0, 001-test "),
            Some("001-test".into())
        );
        assert_eq!(
            parse_secsdk_csrf_token("0,second,third").as_deref(),
            Some("second")
        );
        for header in ["", "only-one", "0,", "0,  ,third"] {
            assert_eq!(parse_secsdk_csrf_token(header), None);
        }
    }

    #[test]
    fn web_url_preserves_common_query_and_encodes_extra_pairs() {
        let path = web_path("comment_delete").unwrap();
        assert_eq!(path, "/aweme/v1/web/comment/delete");
        assert_eq!(
            web_path("comment_publish").unwrap(),
            "/aweme/v1/web/comment/publish"
        );
        assert_eq!(
            web_path("comment_digg").unwrap(),
            "/aweme/v1/web/comment/digg"
        );
        assert_eq!(
            web_path("video_digg").unwrap(),
            "/aweme/v1/web/commit/item/digg"
        );
        assert_eq!(
            web_path("creator_comment_publish").unwrap(),
            "/aweme/janus/creator/comment/aweme/v1/comment/publish/"
        );
        assert_eq!(
            web_path("creator_comment_digg").unwrap(),
            "/aweme/janus/creator/comment/aweme/v1/web/comment/digg/"
        );
        let base = build_web_api_url(path, &[]);
        assert_eq!(
            base,
            "https://www.douyin.com/aweme/v1/web/comment/delete?device_platform=webapp&aid=6383&channel=channel_pc_web&pc_client_type=1&version_code=170400&version_name=17.4.0&cookie_enabled=true&platform=PC"
        );
        let url = build_web_api_url(path, &[("a&b", "中 +%"), ("a&b", "")]);
        assert_eq!(url, format!("{base}&a%26b=%E4%B8%AD+%2B%25&a%26b="));
    }

    fn decode_form(endpoint: &str, form: &[(String, String)]) -> BTreeMap<String, String> {
        let body = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(form)
            .finish();
        let url = build_web_api_url(web_path(endpoint).unwrap(), &[]);
        request_fields(&url, body.as_bytes())
    }

    #[test]
    fn comment_publish_forms_match_root_reply_and_nested_reply_plans() {
        let text = "你好 + & =\n";
        for (root, parent) in [
            (None, None),
            (Some(""), Some("")),
            (Some("10"), None),
            (Some("10"), Some("20")),
        ] {
            let form = build_comment_publish_form("123", text, root, parent);
            let fields = decode_form("comment_publish", &form);
            assert_eq!(fields["text_extra"], "[]");
            assert_eq!(fields["comment_send_celltime"], "2340");
            assert_eq!(fields["comment_video_celltime"], "5120");
            assert_eq!(fields["one_level_comment_rank"], "-1");
            assert_eq!(fields["paste_edit_method"], "non_paste");
            let root = root.filter(|s| !s.is_empty());
            let parent = parent.filter(|s| !s.is_empty());
            assert_eq!(fields.get("reply_id").map(String::as_str), root);
            assert_eq!(fields.get("reply_to_reply_id").map(String::as_str), parent);
            let verified = validate_comment_request_with_parent(
                &fields,
                "123",
                Some(text),
                root,
                parent,
                None,
            )
            .unwrap();
            assert_eq!(verified["text"], text);
        }
    }

    #[test]
    fn comment_digg_forms_match_like_and_unlike_plans() {
        for (like, expected) in [(true, "1"), (false, "2")] {
            let fields = decode_form("comment_digg", &build_comment_digg_form("123", "33", like));
            assert_eq!(fields["channel_id"], "0");
            let verified =
                validate_comment_request(&fields, "123", None, Some("33"), Some(expected)).unwrap();
            assert_eq!(verified["comment_id"], "33");
            assert_eq!(verified["digg_type"], expected);
        }
    }

    #[test]
    fn empty_200_write_diagnostics_report_logid_and_verify_passport_header() {
        let headers_no_logid =
            BTreeMap::from([("content-type".to_owned(), "text/plain".to_owned())]);
        let err = parse_page_write_response_with_context(
            b"",
            200,
            "video.comment.reply",
            PageWriteResponseContext {
                endpoint_path: Some("/aweme/v1/web/comment/publish?msToken=secret"),
                response_headers: Some(&headers_no_logid),
            },
        )
        .unwrap_err();
        assert_eq!(err.code, "WRITE_RESULT_UNKNOWN");
        assert!(err.message.contains("0 bytes"));
        let details = err.details.as_ref().unwrap();
        assert_eq!(details["endpoint_path"], "/aweme/v1/web/comment/publish");
        assert_eq!(details["has_logid"], false);
        assert_eq!(details["response_content_type"], "text/plain");
        assert_eq!(
            details["empty_2xx_hint"],
            "edge_or_signature_rejection_no_backend_logid"
        );

        let headers_with_logid = BTreeMap::from([("x-tt-logid".to_owned(), "log-123".to_owned())]);
        let err2 = parse_page_write_response_with_context(
            b"",
            200,
            "video.comment.reply",
            PageWriteResponseContext {
                endpoint_path: Some("/aweme/v1/web/comment/publish"),
                response_headers: Some(&headers_with_logid),
            },
        )
        .unwrap_err();
        assert_eq!(err2.code, "WRITE_RESULT_UNKNOWN");
        let details2 = err2.details.as_ref().unwrap();
        assert_eq!(details2["has_logid"], true);
        assert_eq!(
            details2["empty_2xx_hint"],
            "empty_2xx_body_verify_via_readonly_check"
        );
        // Never leak raw header values in diagnostics
        assert!(!details2.to_string().contains("log-123"));

        let headers_passport = BTreeMap::from([(
            "x-tt-verify-passport-decision".to_owned(),
            r#"{"decision":"verify"}"#.to_owned(),
        )]);
        let err3 = parse_page_write_response_with_context(
            b"",
            200,
            "video.comment.reply",
            PageWriteResponseContext {
                endpoint_path: Some("/aweme/v1/web/comment/publish"),
                response_headers: Some(&headers_passport),
            },
        )
        .unwrap_err();
        assert_eq!(err3.code, "WRITE_VERIFICATION_REQUIRED");
        assert_eq!(
            err3.details.as_ref().unwrap()["gateway_decision"],
            "VERIFY_PASSPORT"
        );

        // Non-2xx gateway JSON without `status_code` must be WRITE_RESULT_UNKNOWN (result_known=false).
        let err_502 = parse_page_write_response_with_context(
            br#"{"error":"bad_gateway"}"#,
            502,
            "video.comment.create",
            PageWriteResponseContext::default(),
        )
        .unwrap_err();
        assert_eq!(err_502.code, "WRITE_RESULT_UNKNOWN");
        assert_eq!(err_502.details.as_ref().unwrap()["result_known"], false);

        // Explicit non-zero `status_code` is a deterministic business rejection (result_known=true).
        let err_biz = parse_page_write_response_with_context(
            br#"{"status_code":3002290,"status_msg":"comment rejected"}"#,
            200,
            "video.comment.create",
            PageWriteResponseContext::default(),
        )
        .unwrap_err();
        assert_eq!(err_biz.code, "VIDEO_WRITE_FAILED");
        assert_eq!(err_biz.details.as_ref().unwrap()["result_known"], true);
    }
}
