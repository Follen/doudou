//! Video read services: Douyin ID resolution, user video index collection,
//! and video detail + resumable checkpointed comment/reply collection.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, Instant};

use doudou_cdp::{
    AuthPolicy, CapturedNetworkExchange, CdpPageOps, ChromeSession, EvalWorld, NetworkCaptureBuffer,
};
use doudou_core::{DoudouError, IdentityCache, Result, enrich_known_identities, merge_identity};
use doudou_protocol::{
    FetchResponse as ProtoFetchResponse, ResponseCodes, build_web_api_url, contract_list,
    contract_value, identities_in, normalize_comment, normalize_video, normalize_video_detail,
    parse_render_data, resolve_comment_parents, web_path,
};
use doudou_storage::{
    merge_video_comments, read_comment_checkpoint, read_video_comments, write_comment_checkpoint,
    write_identity, write_video, write_video_index,
};
use serde_json::{Map, Value, json};
use url::Url;

use crate::reads::transport::{fetch_json, parse_result};

const COMMENT_CODES: ResponseCodes = ResponseCodes {
    empty: "COMMENT_RESPONSE_EMPTY",
    invalid: "COMMENT_RESPONSE_INVALID",
    failed: "COMMENT_COLLECT_FAILED",
};

const VIDEO_LIST_CODES: ResponseCodes = ResponseCodes {
    empty: "VIDEO_RESPONSE_EMPTY",
    invalid: "VIDEO_RESPONSE_INVALID",
    failed: "VIDEO_COLLECT_FAILED",
};

const VOLATILE_QUERY_KEYS: &[&str] = &["msToken", "a_bogus"];
const REPLY_INCOMPATIBLE_QUERY_KEYS: &[&str] =
    &["aweme_id", "insert_ids", "whale_cut_token", "rcFT"];

fn url_with_query(raw: &str, remove: &[&str], changes: &[(&str, &str)]) -> String {
    let Ok(mut parsed) = Url::parse(raw) else {
        return raw.to_owned();
    };
    let mut pairs: BTreeMap<String, String> = parsed
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    for key in VOLATILE_QUERY_KEYS.iter().chain(remove.iter()) {
        pairs.remove(*key);
    }
    for (k, v) in changes {
        pairs.insert((*k).to_owned(), (*v).to_owned());
    }
    {
        let mut ser = parsed.query_pairs_mut();
        ser.clear();
        for (k, v) in &pairs {
            ser.append_pair(k, v);
        }
    }
    parsed.to_string()
}

fn captured_template(
    buffer: &NetworkCaptureBuffer,
    path: &str,
    aweme_id: Option<&str>,
) -> Option<String> {
    buffer.find_rev_map(|ex| {
        let url = Url::parse(&ex.url).ok()?;
        (ex.method.eq_ignore_ascii_case("GET")
            && ex.url.starts_with("https://www.douyin.com/")
            && url.path() == path
            && aweme_id.is_none_or(|id| {
                url.query_pairs()
                    .any(|(k, v)| matches!(k.as_ref(), "aweme_id" | "item_id") && v == id)
            }))
        .then(|| ex.url.clone())
    })
}

async fn read_render_data(page: &dyn CdpPageOps) -> Option<Value> {
    let text = page
        .eval_json(
            "document.querySelector('#RENDER_DATA')?.textContent ?? null",
            EvalWorld::Isolated,
        )
        .await
        .ok()?;
    parse_render_data(text.as_str()?).ok().map(Value::Object)
}

fn reply_url(
    root_template: &str,
    aweme_id: &str,
    root_cid: &str,
    cursor: &str,
    reported_reply_count: u64,
) -> String {
    let count = reported_reply_count.clamp(1, 10).to_string();
    let updated = url_with_query(
        root_template,
        REPLY_INCOMPATIBLE_QUERY_KEYS,
        &[
            ("cursor", cursor),
            ("item_id", aweme_id),
            ("comment_id", root_cid),
            ("count", &count),
            ("item_type", "0"),
            ("pc_img_format", "webp"),
        ],
    );
    let Ok(mut parsed) = Url::parse(&updated) else {
        return updated;
    };
    let reply_path = web_path("comment_reply").unwrap_or("/aweme/v1/web/comment/list/reply/");
    parsed.set_path(reply_path);
    parsed.to_string()
}

fn exchange_to_proto_response(ex: &CapturedNetworkExchange) -> ProtoFetchResponse {
    let text = ex
        .response_body
        .as_deref()
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .unwrap_or_default();
    ProtoFetchResponse {
        http_status: ex.status.unwrap_or(0),
        content_type: ex
            .response_headers
            .get("content-type")
            .cloned()
            .unwrap_or_default(),
        retry_after: ex.response_headers.get("retry-after").cloned(),
        text,
    }
}

fn value_as_string(val: Option<&Value>) -> String {
    match val {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

fn value_as_bool(val: Option<&Value>) -> bool {
    match val {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0) != 0,
        Some(Value::String(s)) => matches!(s.as_str(), "1" | "true" | "True"),
        _ => false,
    }
}

const IDENTITY_CAPTURE_PATTERNS: &[&str] = &[
    "/aweme/v1/web/",
    "discover/search",
    "user/profile",
    "user/detail",
    "aweme/post",
];

fn is_html_document_exchange(ex: &CapturedNetworkExchange) -> bool {
    if ex
        .resource_type
        .as_deref()
        .is_some_and(|rt| rt.eq_ignore_ascii_case("Document"))
    {
        return true;
    }
    if ex
        .mime_type
        .as_deref()
        .is_some_and(|mime| mime.to_ascii_lowercase().contains("text/html"))
    {
        return true;
    }
    ex.response_headers.iter().any(|(k, v)| {
        k.eq_ignore_ascii_case("content-type") && v.to_ascii_lowercase().contains("text/html")
    })
}

fn is_ready_identity_api_exchange(ex: &CapturedNetworkExchange) -> bool {
    if ex.method.eq_ignore_ascii_case("OPTIONS")
        || ex.status.is_none()
        || ex.response_body.is_none()
        || is_html_document_exchange(ex)
    {
        return false;
    }
    let path = ex.url.split('?').next().unwrap_or(&ex.url).to_lowercase();
    IDENTITY_CAPTURE_PATTERNS.iter().any(|p| path.contains(p))
}

fn extract_identity_candidates(captured_values: &[Value]) -> Vec<Value> {
    let mut candidates: BTreeMap<(String, String, String), Value> = BTreeMap::new();
    for value in captured_values {
        for item in identities_in(value) {
            let k = (
                value_as_string(item.get("unique_id")),
                value_as_string(item.get("sec_uid")),
                value_as_string(item.get("uid")),
            );
            candidates.insert(k, item);
        }
    }
    candidates.into_values().collect()
}

fn is_search_verify_check(value: &Map<String, Value>) -> bool {
    value
        .get("search_nil_info")
        .and_then(Value::as_object)
        .and_then(|info| {
            info.get("search_nil_type")
                .or_else(|| info.get("search_nil_item"))
        })
        .and_then(Value::as_str)
        .is_some_and(|tag| tag.eq_ignore_ascii_case("verify_check"))
}

/// Resolve a Douyin handle (`unique_id`) to a structured user identity (`sec_uid`, `uid`, etc.).
pub async fn resolve_identity(
    session: &mut ChromeSession,
    home: &Path,
    data_root: &Path,
    profile: &str,
    douyin_id: &str,
) -> Result<Value> {
    let _ = session.ensure_authenticated(AuthPolicy::FailFast).await?;
    let encoded: String = url::form_urlencoded::byte_serialize(douyin_id.as_bytes()).collect();
    let needle = douyin_id.to_lowercase();
    let mut captured_values: Vec<Value> = Vec::new();
    let mut protocol_errors: Vec<DoudouError> = Vec::new();

    // Fast path: Douyin's in-page search autocomplete API (`/aweme/v1/web/search/sug/`)
    // returns exact `rich_sug_sec_uid` / `rich_sug_user_id` / `rich_sug_short_id` directly
    // without leaving `/chat` or triggering full-page search `verify_check`.
    if session.mode() != doudou_cdp::SessionMode::Fake {
        let sug_url = format!(
            "https://www.douyin.com/aweme/v1/web/search/sug/?keyword={encoded}&source=normal_search&aid=6383"
        );
        if let Ok(sug_map) = fetch_json(
            session,
            &sug_url,
            ResponseCodes {
                empty: "IDENTITY_RESPONSE_EMPTY",
                invalid: "IDENTITY_RESPONSE_INVALID",
                failed: "IDENTITY_LOOKUP_FAILED",
            },
            "identity.sug",
            15_000,
            false,
        )
        .await
        {
            captured_values.push(Value::Object(sug_map));
        }
    }

    let sug_candidates = extract_identity_candidates(&captured_values);
    let sug_exact_matches: Vec<&Value> = sug_candidates
        .iter()
        .filter(|item| {
            value_as_string(item.get("unique_id")).to_lowercase() == needle
                && !value_as_string(item.get("sec_uid")).is_empty()
        })
        .collect();

    let mut verify_check_seen = false;
    let values = if sug_exact_matches.len() == 1 {
        sug_candidates
    } else {
        let page = session.ensure_page().await?;
        let buffer = page
            .enable_network_capture(
                IDENTITY_CAPTURE_PATTERNS
                    .iter()
                    .map(|p| (*p).to_owned())
                    .collect(),
            )
            .await?;
        let mut seen_request_ids: HashSet<String> = buffer.request_ids();

        let search_url = format!("https://www.douyin.com/search/{encoded}?type=user");
        let _ = session.navigate_douyin(&search_url).await?;

        if let Some(render) = read_render_data(page.as_ref()).await {
            captured_values.push(render);
        }

        // Wait boundedly for JSON API search/profile responses with completed response bodies
        // (skipping HTML document navigations), checking both SSR #RENDER_DATA and XHR responses.
        let wait_budget = if session.mode() == doudou_cdp::SessionMode::Fake {
            Duration::from_millis(200)
        } else {
            Duration::from_secs(10)
        };
        let deadline = Instant::now() + wait_budget;

        loop {
            let ready: Vec<CapturedNetworkExchange> = buffer.filter_cloned(|ex| {
                !seen_request_ids.contains(&ex.request_id) && is_ready_identity_api_exchange(ex)
            });

            for ex in ready {
                seen_request_ids.insert(ex.request_id.clone());
                let proto = exchange_to_proto_response(&ex);
                match parse_result(
                    session,
                    &proto,
                    ResponseCodes {
                        empty: "IDENTITY_RESPONSE_EMPTY",
                        invalid: "IDENTITY_RESPONSE_INVALID",
                        failed: "IDENTITY_LOOKUP_FAILED",
                    },
                    "identity.lookup",
                )
                .await
                {
                    Ok(map) => {
                        if is_search_verify_check(&map) {
                            verify_check_seen = true;
                        }
                        captured_values.push(Value::Object(map));
                    }
                    Err(err) => protocol_errors.push(err),
                }
            }

            let current_values = extract_identity_candidates(&captured_values);
            let has_exact = current_values.iter().any(|item| {
                value_as_string(item.get("unique_id")).to_lowercase() == needle
                    && !value_as_string(item.get("sec_uid")).is_empty()
            });
            if has_exact {
                break current_values;
            }

            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break current_values;
            }
            let _ = buffer
                .wait_for(remaining.min(Duration::from_millis(250)), |ex| {
                    !seen_request_ids.contains(&ex.request_id) && is_ready_identity_api_exchange(ex)
                })
                .await;
        }
    };

    if values.is_empty() && verify_check_seen {
        return Err(DoudouError::new(
            "VERIFICATION_REQUIRED",
            "Douyin search requested account verification (`verify_check`).",
        )
        .with_details(json!({
            "douyin_id": douyin_id,
            "operation": "identity.lookup",
            "search_nil_type": "verify_check",
        })));
    }

    let exact: Vec<&Value> = values
        .iter()
        .filter(|item| {
            value_as_string(item.get("unique_id")).to_lowercase() == needle
                && !value_as_string(item.get("sec_uid")).is_empty()
        })
        .collect();

    if exact.len() != 1 {
        if let Some(blocking) = protocol_errors.iter().find(|e| {
            matches!(
                e.code.as_str(),
                "LOGIN_REQUIRED" | "VERIFICATION_REQUIRED" | "RATE_LIMITED"
            )
        }) {
            return Err(blocking.clone());
        }
        let code = if exact.len() > 1 {
            "IDENTITY_AMBIGUOUS"
        } else {
            "IDENTITY_NOT_FOUND"
        };
        let err_codes: Vec<String> = protocol_errors
            .iter()
            .map(|e| e.code.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        return Err(DoudouError::new(
            code,
            "The Douyin ID did not resolve to one exact structured identity.",
        )
        .with_details(json!({
            "douyin_id": douyin_id,
            "candidates": values,
            "protocol_error_codes": err_codes,
        })));
    }

    let mut cache = IdentityCache::load(home, data_root, profile)?;
    let merged_values: Vec<Value> = values
        .iter()
        .map(|item| cache.merge(item, "identity-resolve"))
        .collect();
    let exact_identity = merged_values
        .iter()
        .find(|item| value_as_string(item.get("unique_id")).to_lowercase() == needle)
        .cloned()
        .expect("exact identity validated above");
    cache.save()?;

    let files = write_identity(home, data_root, profile, &exact_identity, &merged_values)?;
    Ok(json!({
        "status": "resolved",
        "identity": exact_identity,
        "candidates": merged_values,
        "files": files,
    }))
}

/// Collect a user's published videos by following the Web API pagination cursor.
pub async fn collect_user_videos(
    session: &mut ChromeSession,
    home: &Path,
    data_root: &Path,
    profile: &str,
    identity: &Value,
    max_pages: usize,
) -> Result<Value> {
    let sec_uid = identity
        .get("sec_uid")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| DoudouError::new("INVALID_IDENTITY", "User identity is missing sec_uid."))?;
    let list_path = web_path("video_list").unwrap_or("/aweme/v1/web/aweme/post/");
    let page = session.ensure_page().await?;
    let on_douyin = page
        .current_url()
        .await?
        .starts_with("https://www.douyin.com/");
    session.ensure_authenticated(AuthPolicy::FailFast).await?;
    let buffer = page
        .enable_network_capture(vec![list_path.to_owned()])
        .await?;
    if !on_douyin {
        let navigation = session
            .navigate_douyin(&format!("https://www.douyin.com/user/{sec_uid}"))
            .await?;
        if !navigation.url.starts_with("https://www.douyin.com/") {
            return Err(DoudouError::new(
                "INVALID_DOUYIN_ORIGIN",
                "Profile navigation left the Douyin web origin.",
            ));
        }
    }

    let mut videos: HashMap<String, Value> = HashMap::new();
    let mut pages: Vec<Value> = Vec::new();
    let mut cursor_in = json!(0);
    let mut seen_cursors = HashSet::from(["0".to_owned()]);
    let mut finished = false;

    for page_number in 1..=max_pages {
        let cursor = value_as_string(Some(&cursor_in));
        let query = [
            ("sec_user_id", sec_uid),
            ("max_cursor", &cursor),
            ("count", "18"),
        ];
        let url = match captured_template(&buffer, list_path, None) {
            Some(template) => url_with_query(&template, &[], &query),
            None => build_web_api_url(list_path, &query),
        };
        let value = fetch_json(session, &url, VIDEO_LIST_CODES, "video.list", 15_000, true).await?;
        let raw_items = contract_list(&value, "video_items", "video.list")?;
        let mut added = 0usize;
        for raw in raw_items {
            let item = normalize_video(raw);
            let aid = value_as_string(item.get("aweme_id"));
            if !aid.is_empty() && !videos.contains_key(&aid) {
                videos.insert(aid, item);
                added += 1;
            }
        }
        let cursor_out = contract_value(&value, "video_cursor").cloned();
        let has_more = value_as_bool(contract_value(&value, "has_more"));
        pages.push(json!({
            "page": page_number,
            "cursor_in": cursor_in,
            "cursor_out": cursor_out,
            "received": raw_items.len(),
            "added": added,
            "has_more": has_more,
        }));
        if !has_more {
            finished = true;
            break;
        }
        if page_number >= max_pages {
            break;
        }
        let cursor_out_str = cursor_out
            .as_ref()
            .map(|v| value_as_string(Some(v)))
            .unwrap_or_default();
        if cursor_out_str.is_empty() || !seen_cursors.insert(cursor_out_str) {
            return Err(DoudouError::new(
                "VIDEO_CURSOR_STALLED",
                "Video pagination cursor did not advance.",
            )
            .with_details(json!({ "cursor": cursor_out })));
        }
        cursor_in = cursor_out.unwrap_or(Value::Null);
    }

    if !finished {
        return Err(DoudouError::new(
            "VIDEO_PAGE_LIMIT",
            "Video collection reached the configured page limit.",
        )
        .with_details(json!({ "max_pages": max_pages })));
    }

    let mut cache = IdentityCache::load(home, data_root, profile)?;
    for item in videos.values() {
        if let Some(author) = item.get("author") {
            let _ = cache.merge(author, "video-list");
        }
    }
    let mut ordered: Vec<Value> = videos
        .into_values()
        .map(|item| enrich_known_identities(&item, &cache, "video-list"))
        .collect();
    cache.save()?;

    ordered.sort_by(|left, right| {
        let key = |v: &Value| {
            let ct = v.get("create_time").and_then(Value::as_i64).unwrap_or(0);
            let aid = value_as_string(v.get("aweme_id"));
            (std::cmp::Reverse(ct), aid)
        };
        key(left).cmp(&key(right))
    });

    let files = write_video_index(home, data_root, profile, identity, &ordered, &pages)?;
    Ok(json!({
        "status": "collected",
        "identity": identity,
        "count": ordered.len(),
        "pages": pages,
        "pagination_trigger": "protocol_direct_fetch",
        "ignored_non_json_responses": 0,
        "files": files,
    }))
}

#[allow(clippy::too_many_arguments)]
async fn collect_reply_thread<F>(
    session: &mut ChromeSession,
    reply_template: &str,
    aweme_id: &str,
    root_cid: &str,
    reported_reply_count: u64,
    initial_cursor: &str,
    completed_pages: usize,
    max_pages: usize,
    mut on_page: F,
) -> Result<()>
where
    F: FnMut(&str, usize, Value, Vec<Value>) -> Result<()>,
{
    let mut cursor = if initial_cursor.is_empty() {
        "0".to_owned()
    } else {
        initial_cursor.to_owned()
    };
    let pacing = if session.mode() == doudou_cdp::SessionMode::Fake {
        Duration::from_millis(1)
    } else {
        Duration::from_secs(3)
    };

    for page_number in (completed_pages + 1)..=max_pages {
        tokio::time::sleep(pacing).await;
        let url = reply_url(
            reply_template,
            aweme_id,
            root_cid,
            &cursor,
            reported_reply_count,
        );
        let value = match fetch_json(
            session,
            &url,
            COMMENT_CODES,
            "comment.reply.list",
            25_000,
            true,
        )
        .await
        {
            Ok(v) => v,
            Err(mut err) => {
                let parsed_url = Url::parse(&url).ok();
                let query_map: BTreeMap<String, String> = parsed_url
                    .as_ref()
                    .map(|u| {
                        u.query_pairs()
                            .map(|(k, v)| (k.into_owned(), v.into_owned()))
                            .collect()
                    })
                    .unwrap_or_default();
                let mut details = err
                    .details
                    .as_ref()
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                details.insert(
                    "request_contract".to_owned(),
                    json!({
                        "path": parsed_url.as_ref().map_or("", Url::path),
                        "query_keys": query_map.keys().cloned().collect::<Vec<_>>(),
                        "item_id_matches": query_map.get("item_id").map(String::as_str) == Some(aweme_id),
                        "count": query_map.get("count"),
                        "cursor": query_map.get("cursor"),
                    }),
                );
                err.details = Some(Value::Object(details));
                return Err(err);
            }
        };

        let batch = contract_list(&value, "comments", "comment.reply.list")?;
        let next_cursor_val = contract_value(&value, "comment_cursor").cloned();
        let next_cursor = value_as_string(next_cursor_val.as_ref());
        let has_more = value_as_bool(contract_value(&value, "has_more"));
        let page_comments: Vec<Value> = batch
            .iter()
            .map(|raw| normalize_comment(raw, aweme_id))
            .collect();
        let page_record = json!({
            "kind": "reply",
            "root_cid": root_cid,
            "page": page_number,
            "cursor_in": cursor,
            "cursor_out": next_cursor_val,
            "received": batch.len(),
            "has_more": has_more,
        });

        if !has_more {
            on_page("", page_number, page_record, page_comments)?;
            return Ok(());
        }
        if next_cursor == cursor {
            on_page(&cursor, page_number, page_record, page_comments)?;
            return Err(DoudouError::new(
                "COMMENT_CURSOR_STALLED",
                "Reply comment cursor did not advance.",
            )
            .with_details(json!({ "root_cid": root_cid })));
        }
        on_page(&next_cursor, page_number, page_record, page_comments)?;
        cursor = next_cursor;
    }

    Err(DoudouError::new(
        "COMMENT_PAGE_LIMIT",
        "Reply comment collection reached the configured page limit.",
    )
    .with_details(json!({ "root_cid": root_cid, "max_pages": max_pages })))
}

async fn download_cover_bytes(cover_url: &str) -> Option<Vec<u8>> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
        .ok()?;
    let resp = client
        .get(cover_url)
        .header("referer", "https://www.douyin.com/")
        .send()
        .await
        .ok()?;
    if resp.status() != reqwest::StatusCode::OK {
        return None;
    }
    let bytes = resp.bytes().await.ok()?.to_vec();
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF])
        || bytes.starts_with(b"\x89PNG")
        || bytes.starts_with(b"RIFF")
    {
        Some(bytes)
    } else {
        None
    }
}

fn detail_url_allows_aweme(raw_url: &str, aweme_id: &str) -> bool {
    let Ok(parsed) = Url::parse(raw_url) else {
        return true;
    };
    let mut saw_id_param = false;
    for (k, v) in parsed.query_pairs() {
        if k == "aweme_id" || k == "item_id" {
            saw_id_param = true;
            if v == aweme_id {
                return true;
            }
        }
    }
    !saw_id_param
}

fn merge_video_detail_author(base: &mut Value, supplement: &Value) {
    let Some(supp_author) = supplement.get("author") else {
        return;
    };
    let merged_author = merge_identity(Some(supp_author), base.get("author"));
    if let Some(obj) = base.as_object_mut() {
        obj.insert("author".to_owned(), merged_author);
    }
}

const VIDEO_DETAIL_CODES: ResponseCodes = ResponseCodes {
    empty: "VIDEO_DETAIL_RESPONSE_EMPTY",
    invalid: "VIDEO_DETAIL_RESPONSE_INVALID",
    failed: "VIDEO_DETAIL_FAILED",
};

async fn wait_for_matching_video_detail(
    session: &mut ChromeSession,
    buffer: &NetworkCaptureBuffer,
    mut seen: HashSet<String>,
    detail_path: &str,
    aweme_id: &str,
) -> Result<Value> {
    // Page hydration may already have a detail response in flight.
    let endpoint = format!("https://www.douyin.com{detail_path}");
    let deadline = Instant::now() + Duration::from_millis(500);
    while let Some(exchange) = buffer
        .wait_for(deadline.saturating_duration_since(Instant::now()), |ex| {
            !seen.contains(&ex.request_id)
                && ex.method.eq_ignore_ascii_case("GET")
                && ex.url.split('?').next() == Some(endpoint.as_str())
                && detail_url_allows_aweme(&ex.url, aweme_id)
                && ex.status.is_some()
                && ex.response_body.is_some()
        })
        .await
    {
        seen.insert(exchange.request_id.clone());
        let response = exchange_to_proto_response(&exchange);
        let body = parse_result(session, &response, VIDEO_DETAIL_CODES, "video.detail").await?;
        if let Some(raw) = contract_value(&body, "video_detail") {
            let candidate = normalize_video_detail(raw);
            if candidate["aweme_id"] == aweme_id
                && candidate["author"]["sec_uid"]
                    .as_str()
                    .is_some_and(|id| !id.trim().is_empty())
            {
                return Ok(candidate);
            }
        }
    }

    let url = build_web_api_url(detail_path, &[("aweme_id", aweme_id)]);
    let body = fetch_json(
        session,
        &url,
        VIDEO_DETAIL_CODES,
        "video.detail",
        15_000,
        true,
    )
    .await?;
    let detail =
        normalize_video_detail(contract_value(&body, "video_detail").unwrap_or(&Value::Null));
    if detail["aweme_id"] != aweme_id {
        return Err(DoudouError::new(
            "VIDEO_DETAIL_MISMATCH",
            "API detail does not match the requested video.",
        )
        .with_details(json!({"expected": aweme_id, "actual": detail["aweme_id"]})));
    }
    Ok(detail)
}

/// Collect a video's detail metadata, cover image, and full root + reply comments with
/// resumable on-disk pagination checkpoints.
pub async fn collect_video(
    session: &mut ChromeSession,
    home: &Path,
    data_root: &Path,
    profile: &str,
    sec_uid: &str,
    aweme_id: &str,
    max_pages: usize,
) -> Result<Value> {
    let expected_sec_uid = sec_uid.trim();
    let aweme_id = aweme_id.trim();
    if expected_sec_uid.is_empty() || aweme_id.is_empty() {
        return Err(DoudouError::new(
            "VIDEO_TARGET_REQUIRED",
            "Both non-empty --sec-uid and --aweme-id are required.",
        ));
    }
    let _ = session.ensure_authenticated(AuthPolicy::FailFast).await?;
    let root_path = web_path("comment_root").unwrap_or("/aweme/v1/web/comment/list/");
    let detail_path = web_path("video_detail").unwrap_or("/aweme/v1/web/aweme/detail/");

    let page = session.ensure_page().await?;
    let buffer = page
        .enable_network_capture(vec![root_path.to_owned(), detail_path.to_owned()])
        .await?;
    let seen_request_ids = buffer.request_ids();
    let source_url = format!("https://www.douyin.com/video/{aweme_id}");
    session.navigate_douyin(&source_url).await?;

    let render = read_render_data(page.as_ref()).await;
    let ssr = render
        .as_ref()
        .and_then(|data| data.pointer("/app/videoDetail"))
        .filter(|detail| detail.as_object().is_some_and(|obj| !obj.is_empty()));
    let mut normalized = {
        let api_detail = wait_for_matching_video_detail(
            session,
            &buffer,
            seen_request_ids,
            detail_path,
            aweme_id,
        );
        if let Some(raw) = ssr {
            let mut detail = normalize_video_detail(raw);
            if detail["aweme_id"] != aweme_id {
                return Err(DoudouError::new(
                    "VIDEO_DETAIL_MISMATCH",
                    "SSR detail does not match the requested video.",
                )
                .with_details(json!({"expected": aweme_id, "actual": detail["aweme_id"]})));
            }
            if detail["author"]["sec_uid"]
                .as_str()
                .is_none_or(|id| id.trim().is_empty())
            {
                merge_video_detail_author(&mut detail, &api_detail.await?);
            }
            detail
        } else {
            api_detail.await?
        }
    };
    let actual_sec_uid = normalized["author"]["sec_uid"]
        .as_str()
        .unwrap_or("")
        .trim();
    if actual_sec_uid != expected_sec_uid {
        return Err(DoudouError::new(
            "VIDEO_DETAIL_MISMATCH",
            if actual_sec_uid.is_empty() {
                "Video detail did not include author sec_uid to verify against --sec-uid."
            } else {
                "Video author sec_uid does not match the requested --sec-uid."
            },
        )
        .with_details(json!({
            "aweme_id": aweme_id,
            "expected_sec_uid": expected_sec_uid,
            "actual_sec_uid": actual_sec_uid,
        })));
    }

    let root_template =
        captured_template(&buffer, root_path, Some(aweme_id)).unwrap_or_else(|| {
            build_web_api_url(
                root_path,
                &[("aweme_id", aweme_id), ("cursor", "0"), ("count", "20")],
            )
        });

    let (cp_opt, partial) = read_comment_checkpoint(home, data_root, profile, aweme_id)?;
    let (checkpoint, mut comments) = match cp_opt {
        Some(cp) if cp.get("status").and_then(Value::as_str) != Some("completed") => (cp, partial),
        _ => (json!({}), Vec::new()),
    };

    let mut pages: Vec<Value> = checkpoint
        .get("pages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut embedded_reply_counts: BTreeMap<String, usize> = checkpoint
        .get("embedded_reply_counts")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .map(|(k, v)| (k.clone(), v.as_u64().unwrap_or(0) as usize))
                .collect()
        })
        .unwrap_or_default();
    let mut completed_reply_root_ids: BTreeSet<String> = checkpoint
        .get("completed_reply_root_ids")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let mut reply_cursors: BTreeMap<String, String> = checkpoint
        .get("reply_cursors")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())))
                .collect()
        })
        .unwrap_or_default();
    let mut reply_completed_pages: BTreeMap<String, usize> = checkpoint
        .get("reply_completed_pages")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .map(|(k, v)| (k.clone(), v.as_u64().unwrap_or(0) as usize))
                .collect()
        })
        .unwrap_or_default();
    let mut completed_root_pages = checkpoint
        .get("completed_root_pages")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let mut root_complete = checkpoint
        .get("root_complete")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut cursor = checkpoint
        .get("root_cursor")
        .map(|v| value_as_string(Some(v)))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "0".to_owned());

    let persist = |status: &str,
                   cursor: &str,
                   root_complete: bool,
                   completed_root_pages: usize,
                   completed_reply_root_ids: &BTreeSet<String>,
                   next_reply_root_id: Option<&str>,
                   embedded_reply_counts: &BTreeMap<String, usize>,
                   reply_cursors: &BTreeMap<String, String>,
                   reply_completed_pages: &BTreeMap<String, usize>,
                   pages: &[Value],
                   error: Option<&DoudouError>,
                   records: &[Value]|
     -> Result<()> {
        let mut record = Map::new();
        record.insert("status".to_owned(), json!(status));
        record.insert("root_cursor".to_owned(), json!(cursor));
        record.insert("root_complete".to_owned(), json!(root_complete));
        record.insert(
            "completed_root_pages".to_owned(),
            json!(completed_root_pages),
        );
        record.insert(
            "completed_reply_root_ids".to_owned(),
            json!(completed_reply_root_ids.iter().collect::<Vec<_>>()),
        );
        record.insert("next_reply_root_id".to_owned(), json!(next_reply_root_id));
        record.insert(
            "embedded_reply_counts".to_owned(),
            json!(embedded_reply_counts),
        );
        record.insert("reply_cursors".to_owned(), json!(reply_cursors));
        record.insert(
            "reply_completed_pages".to_owned(),
            json!(reply_completed_pages),
        );
        record.insert("pages".to_owned(), Value::Array(pages.to_vec()));
        if let Some(err) = error {
            record.insert(
                "last_error".to_owned(),
                json!({ "code": err.code, "details": err.details }),
            );
        }
        let _ = write_comment_checkpoint(
            home,
            data_root,
            profile,
            aweme_id,
            &Value::Object(record),
            records,
        )?;
        Ok(())
    };

    let paginate_outcome: Result<()> = async {
        if !root_complete {
            let mut finished_roots = false;
            for page_number in (completed_root_pages + 1)..=max_pages {
                let page_url = url_with_query(&root_template, &[], &[("cursor", &cursor)]);
                let value = fetch_json(
                    session,
                    &page_url,
                    COMMENT_CODES,
                    "comment.root.list",
                    25_000,
                    true,
                )
                .await?;
                let raw_roots = contract_list(&value, "comments", "comment.root.list")?;
                let batch: Vec<Value> = raw_roots
                    .iter()
                    .map(|raw| normalize_comment(raw, aweme_id))
                    .collect();
                for (raw_root, root) in raw_roots.iter().zip(batch.iter()) {
                    comments.push(root.clone());
                    let embedded = raw_root
                        .as_object()
                        .and_then(|obj| contract_value(obj, "embedded_replies"))
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    let root_cid = value_as_string(root.get("cid"));
                    embedded_reply_counts.insert(root_cid, embedded.len());
                    for emb in &embedded {
                        comments.push(normalize_comment(emb, aweme_id));
                    }
                }
                let next_cursor_val = contract_value(&value, "comment_cursor").cloned();
                let next_cursor = value_as_string(next_cursor_val.as_ref());
                let has_more = value_as_bool(contract_value(&value, "has_more"));
                pages.push(json!({
                    "kind": "root",
                    "page": page_number,
                    "cursor_in": cursor,
                    "cursor_out": next_cursor_val,
                    "received": batch.len(),
                    "has_more": has_more,
                }));
                completed_root_pages = page_number;
                root_complete = !has_more;
                if has_more && next_cursor == cursor {
                    return Err(DoudouError::new(
                        "COMMENT_CURSOR_STALLED",
                        "Root comment cursor did not advance.",
                    ));
                }
                cursor = next_cursor;
                persist(
                    "running",
                    &cursor,
                    root_complete,
                    completed_root_pages,
                    &completed_reply_root_ids,
                    None,
                    &embedded_reply_counts,
                    &reply_cursors,
                    &reply_completed_pages,
                    &pages,
                    None,
                    &comments,
                )?;
                if root_complete {
                    finished_roots = true;
                    break;
                }
            }
            if !finished_roots {
                return Err(DoudouError::new(
                    "COMMENT_PAGE_LIMIT",
                    "Root comment collection reached the configured page limit.",
                )
                .with_details(json!({ "max_pages": max_pages })));
            }
        }

        let reply_targets: Vec<(String, u64)> = comments
            .iter()
            .filter_map(|item| {
                let cid = value_as_string(item.get("cid"));
                let reply_id = value_as_string(item.get("reply_id"));
                if cid.is_empty() || cid != reply_id {
                    return None;
                }
                let reported = item
                    .get("reported_reply_count")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let embedded = embedded_reply_counts.get(&cid).copied().unwrap_or(0) as u64;
                if reported > embedded && !completed_reply_root_ids.contains(&cid) {
                    Some((cid, reported))
                } else {
                    None
                }
            })
            .collect();

        for (root_cid, reported) in &reply_targets {
            let start_cursor = reply_cursors
                .get(root_cid)
                .cloned()
                .unwrap_or_else(|| "0".to_owned());
            let start_pages = reply_completed_pages.get(root_cid).copied().unwrap_or(0);
            let reply_outcome = collect_reply_thread(
                session,
                &root_template,
                aweme_id,
                root_cid,
                *reported,
                &start_cursor,
                start_pages,
                max_pages,
                |next_reply_cursor, page_number, page_record, page_comments| {
                    comments.extend(page_comments);
                    pages.push(page_record);
                    if next_reply_cursor.is_empty() {
                        reply_cursors.remove(root_cid);
                        reply_completed_pages.remove(root_cid);
                    } else {
                        reply_cursors.insert(root_cid.clone(), next_reply_cursor.to_owned());
                        reply_completed_pages.insert(root_cid.clone(), page_number);
                    }
                    persist(
                        "running",
                        &cursor,
                        root_complete,
                        completed_root_pages,
                        &completed_reply_root_ids,
                        Some(root_cid.as_str()),
                        &embedded_reply_counts,
                        &reply_cursors,
                        &reply_completed_pages,
                        &pages,
                        None,
                        &comments,
                    )
                },
            )
            .await;
            if let Err(mut err) = reply_outcome {
                let mut details = err
                    .details
                    .as_ref()
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                details.insert("root_cid".to_owned(), json!(root_cid));
                err.details = Some(Value::Object(details));
                return Err(err);
            }
            completed_reply_root_ids.insert(root_cid.clone());
            reply_cursors.remove(root_cid);
            reply_completed_pages.remove(root_cid);
            let next_pending = reply_targets
                .iter()
                .find(|(cid, _)| !completed_reply_root_ids.contains(cid))
                .map(|(cid, _)| cid.as_str());
            persist(
                "running",
                &cursor,
                root_complete,
                completed_root_pages,
                &completed_reply_root_ids,
                next_pending,
                &embedded_reply_counts,
                &reply_cursors,
                &reply_completed_pages,
                &pages,
                None,
                &comments,
            )?;
        }
        Ok(())
    }
    .await;

    if let Err(err) = paginate_outcome {
        let _ = persist(
            "failed",
            &cursor,
            root_complete,
            completed_root_pages,
            &completed_reply_root_ids,
            None,
            &embedded_reply_counts,
            &reply_cursors,
            &reply_completed_pages,
            &pages,
            Some(&err),
            &comments,
        );
        return Err(err);
    }

    let current_comments = merge_video_comments(&[], &comments);
    let cover = match normalized
        .get("cover_url")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        Some(url) if session.mode() != doudou_cdp::SessionMode::Fake => {
            download_cover_bytes(url).await
        }
        _ => None,
    };

    let mut cache = IdentityCache::load(home, data_root, profile)?;
    if let Some(author) = normalized.get("author") {
        let _ = cache.merge(author, "video-detail");
    }
    for comment in &current_comments {
        if let Some(user) = comment.get("user") {
            let _ = cache.merge(user, "comment");
        }
    }
    normalized = enrich_known_identities(&normalized, &cache, "video-detail");
    let enriched_current: Vec<Value> = current_comments
        .iter()
        .map(|item| enrich_known_identities(item, &cache, "comment"))
        .collect();
    let existing = read_video_comments(home, data_root, profile, aweme_id)?;
    let mut merged_comments = merge_video_comments(&existing, &enriched_current);
    resolve_comment_parents(&mut merged_comments);
    cache.save()?;

    let files = write_video(
        home,
        data_root,
        profile,
        &normalized,
        cover.as_deref(),
        &merged_comments,
        &pages,
    )?;
    persist(
        "completed",
        &cursor,
        root_complete,
        completed_root_pages,
        &completed_reply_root_ids,
        None,
        &embedded_reply_counts,
        &reply_cursors,
        &reply_completed_pages,
        &pages,
        None,
        &enriched_current,
    )?;

    Ok(json!({
        "status": "collected",
        "video": normalized,
        "comments": merged_comments.len(),
        "pages": pages,
        "files": files,
    }))
}

#[cfg(test)]
mod tests {
    use doudou_cdp::FakeBrowserSession;
    use doudou_core::profile_paths;
    use doudou_storage::create_profile;
    use std::sync::Arc;
    use tempfile::TempDir;

    use super::*;

    #[tokio::test]
    async fn resolve_identity_skips_html_document_and_waits_for_response_body() {
        let dir = TempDir::new().expect("tempdir");
        let home = dir.path().join("home");
        let root = dir.path().join("project");
        create_profile(&home, &root, "work", None).expect("profile");
        let paths = profile_paths(&home, &root, "work").expect("paths");

        let mut fake = FakeBrowserSession::authenticated(paths);
        let page = std::sync::Arc::clone(fake.fake_page());
        let buffer = page.capture_buffer();

        // Simulate live navigation order:
        // 1. HTML Document response arrives first (must be skipped, never treated as verification).
        // 2. JSON search XHR arrives with status=Some(200) and response_body=None (in-flight).
        // 3. Network.getResponseBody populates response_body shortly afterward.
        let producer = tokio::spawn(async move {
            for _ in 0..100 {
                if !page.navigations().is_empty() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }

            let mut html_headers = BTreeMap::new();
            html_headers.insert(
                "content-type".to_owned(),
                "text/html; charset=utf-8".to_owned(),
            );
            buffer.upsert(CapturedNetworkExchange {
                request_id: "doc-html-1".to_owned(),
                url: "https://www.douyin.com/search/Rurutia.wow?type=user".to_owned(),
                method: "GET".to_owned(),
                status: Some(200),
                mime_type: Some("text/html".to_owned()),
                request_headers: BTreeMap::new(),
                response_headers: html_headers,
                request_body: None,
                response_body: Some(b"<html><body>captcha check</body></html>".to_vec()),
                resource_type: Some("Document".to_owned()),
                timestamp: doudou_core::utc_now(),
            });

            let mut json_headers = BTreeMap::new();
            json_headers.insert("content-type".to_owned(), "application/json".to_owned());
            buffer.upsert(CapturedNetworkExchange {
                request_id: "xhr-search-1".to_owned(),
                url: "https://www.douyin.com/aweme/v1/web/discover/search/?keyword=Rurutia.wow"
                    .to_owned(),
                method: "GET".to_owned(),
                status: Some(200),
                mime_type: Some("application/json".to_owned()),
                request_headers: BTreeMap::new(),
                response_headers: json_headers,
                request_body: None,
                response_body: None,
                resource_type: Some("XHR".to_owned()),
                timestamp: doudou_core::utc_now(),
            });

            tokio::time::sleep(Duration::from_millis(15)).await;
            let body = serde_json::to_vec(&json!({
                "status_code": 0,
                "user_list": [{
                    "user_info": {
                        "unique_id": "Rurutia.wow",
                        "sec_uid": "MS4wLjAB_rurutia",
                        "uid": "123456",
                        "nickname": "Rurutia"
                    }
                }]
            }))
            .expect("serialize search json");
            buffer.update_by_id("xhr-search-1", |ex| {
                ex.response_body = Some(body);
            });
        });

        let result = resolve_identity(fake.session_mut(), &home, &root, "work", "Rurutia.wow")
            .await
            .expect("resolve_identity should skip HTML and resolve JSON XHR");
        producer.await.expect("producer task");

        assert_eq!(result["status"], "resolved");
        assert_eq!(result["identity"]["sec_uid"], "MS4wLjAB_rurutia");
        assert_eq!(result["identity"]["unique_id"], "Rurutia.wow");

        let patterns = fake.fake_page().network_capture_patterns();
        assert_eq!(patterns.len(), 1);
        assert!(
            !patterns[0].iter().any(|p| p == "search"),
            "capture patterns must not include bare 'search': {:?}",
            patterns[0]
        );
        assert!(patterns[0].iter().any(|p| p == "/aweme/v1/web/"));
    }

    fn json_response(body: &Value) -> doudou_cdp::FetchResponse {
        doudou_cdp::FetchResponse {
            status: 200,
            ok: true,
            headers: BTreeMap::from([("content-type".into(), "application/json".into())]),
            body_text: Some(body.to_string()),
            body_base64: None,
        }
    }

    #[tokio::test]
    async fn collect_user_videos_fetches_each_cursor_and_reuses_inflight_template() {
        let dir = TempDir::new().unwrap();
        let home = dir.path().join("home");
        let root = dir.path().join("data");
        create_profile(&home, &root, "work", None).unwrap();
        let paths = profile_paths(&home, &root, "work").unwrap();
        let mut fake = FakeBrowserSession::authenticated(paths);
        let page = Arc::clone(fake.fake_page());
        let path = "/aweme/v1/web/aweme/post/";
        let identity = json!({"sec_uid":"wanted"});
        let first = json!({"status_code":0, "aweme_list":[{"aweme_id":"1","create_time":5}],
            "max_cursor":42, "has_more":1});
        let last = json!({"status_code":0, "aweme_list":[{"aweme_id":"1"},{"aweme_id":"2","create_time":10}],
            "max_cursor":0, "has_more":0});
        page.push_fetch_result("max_cursor=0", Ok(json_response(&first)));
        page.push_fetch_result("max_cursor=42", Ok(json_response(&last)));
        let limit = collect_user_videos(fake.session_mut(), &home, &root, "work", &identity, 1)
            .await
            .unwrap_err();
        assert_eq!(limit.code, "VIDEO_PAGE_LIMIT");
        assert_eq!(page.navigations(), Vec::<String>::new());
        page.set_url("about:blank");
        page.push_captured_exchange(CapturedNetworkExchange {
            request_id: "old-page".into(),
            url: format!("https://www.douyin.com{path}?sec_user_id=other&max_cursor=99&template_field=profile"),
            method: "GET".into(),
            status: None,
            mime_type: None,
            request_headers: BTreeMap::new(),
            response_headers: BTreeMap::new(),
            request_body: None,
            response_body: None,
            resource_type: None,
            timestamp: doudou_core::utc_now(),
        });
        let result = collect_user_videos(fake.session_mut(), &home, &root, "work", &identity, 2)
            .await
            .unwrap();
        assert_eq!(result["pagination_trigger"], "protocol_direct_fetch");
        assert_eq!(result["count"], 2);
        let stored = doudou_storage::read_video_index(&home, &root, "work", &identity).unwrap();
        assert_eq!(stored[0]["aweme_id"], "2");
        assert_eq!(stored[1]["aweme_id"], "1");

        let requests = page.fetches();
        assert_eq!(requests.len(), 3);
        for (index, (req, cursor)) in requests.iter().zip(["0", "0", "42"]).enumerate() {
            assert_eq!(req.method, "GET");
            let url = Url::parse(&req.url).unwrap();
            assert_eq!(url.path(), path);
            let query: BTreeMap<_, _> = url.query_pairs().collect();
            assert_eq!(query["sec_user_id"], "wanted");
            assert_eq!(query["max_cursor"], cursor);
            assert_eq!(query["count"], "18");
            if index == 0 {
                assert_eq!(query["device_platform"], "webapp");
            } else {
                assert_eq!(query["template_field"], "profile");
            }
        }
        assert_eq!(
            page.navigations()
                .iter()
                .filter(|url| url.contains("/user/"))
                .collect::<Vec<_>>(),
            ["https://www.douyin.com/user/wanted"]
        );
        assert_eq!(page.mouse_wheels(), []);
        assert!(
            page.evaluations()
                .iter()
                .all(|eval| !eval.expression.contains("scroll"))
        );
    }

    #[tokio::test]
    async fn collect_video_fetches_detail_root_and_replies_without_page_templates() {
        let dir = TempDir::new().unwrap();
        let home = dir.path().join("home");
        let root = dir.path().join("data");
        create_profile(&home, &root, "work", None).unwrap();
        let mut fake =
            FakeBrowserSession::authenticated(profile_paths(&home, &root, "work").unwrap());
        let page = Arc::clone(fake.fake_page());
        page.push_fetch_result(
            "/aweme/detail/",
            Ok(json_response(&json!({
                "aweme_detail": {"aweme_id":"22","author":{"sec_uid":"author"}}
            }))),
        );
        page.push_fetch_result("/comment/list/?", Ok(json_response(&json!({
            "comments":[{"cid":"11","text":"root","reply_comment_total":1}], "has_more":0, "cursor":0
        }))));
        page.push_fetch_result(
            "/comment/list/reply/",
            Ok(json_response(&json!({
                "comments":[{"cid":"12","reply_id":"11","text":"nested"}], "has_more":0, "cursor":0
            }))),
        );
        let result = collect_video(fake.session_mut(), &home, &root, "work", "author", "22", 2)
            .await
            .unwrap();
        assert_eq!(result["comments"], 2);
        assert_eq!(page.navigations(), ["https://www.douyin.com/video/22"]);
        assert_eq!(page.clicks(), []);
        let requests = page.fetches();
        assert_eq!(requests.len(), 3);
        assert!(requests.iter().all(|request| request.method == "GET"));
        assert!(requests[0].url.contains("aweme_id=22"));
        assert!(requests[1].url.contains("aweme_id=22"));
        assert!(requests[2].url.contains("item_id=22"));
        assert!(requests[2].url.contains("comment_id=11"));
    }

    #[tokio::test]
    async fn ssr_author_supplement_requires_the_same_video() {
        let dir = TempDir::new().unwrap();
        let home = dir.path().join("home");
        let root = dir.path().join("data");
        create_profile(&home, &root, "work", None).unwrap();
        let mut fake =
            FakeBrowserSession::authenticated(profile_paths(&home, &root, "work").unwrap());
        let page = Arc::clone(fake.fake_page());
        let ssr = json!({"app":{"videoDetail":{
            "awemeId":"22", "itemTitle":"SSR title", "authorInfo":{"nickname":"SSR author"}
        }}});
        page.push_eval_result("#RENDER_DATA", json!(ssr.to_string()));
        for id in ["other", "22"] {
            page.push_fetch_result("/aweme/detail/", Ok(json_response(&json!({
                "aweme_detail":{"aweme_id":id, "author":{"sec_uid":"author","nickname":"API author"}}
            }))));
        }
        page.push_fetch_result(
            "/comment/list/",
            Ok(json_response(&json!({"comments":[], "has_more":0}))),
        );
        let err = collect_video(fake.session_mut(), &home, &root, "work", "author", "22", 1)
            .await
            .unwrap_err();
        assert_eq!(err.code, "VIDEO_DETAIL_MISMATCH");
        assert_eq!(page.fetches().len(), 1);

        let result = collect_video(fake.session_mut(), &home, &root, "work", "author", "22", 1)
            .await
            .unwrap();
        assert_eq!(result["video"]["title"], "SSR title");
        assert_eq!(result["video"]["author"]["nickname"], "SSR author");
        assert_eq!(result["video"]["author"]["sec_uid"], "author");
    }

    #[tokio::test]
    async fn collect_video_rejects_mismatched_author_sec_uid_before_collecting_comments() {
        let dir = TempDir::new().expect("tempdir");
        let home = dir.path().join("home");
        let root = dir.path().join("project");
        create_profile(&home, &root, "work", None).expect("profile");
        let paths = profile_paths(&home, &root, "work").expect("paths");

        let mut fake = FakeBrowserSession::authenticated(paths);
        let buffer = fake.fake_page().capture_buffer();
        let buf_clone = buffer.clone();
        let feeder = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            let mut headers = BTreeMap::new();
            headers.insert("content-type".to_owned(), "application/json".to_owned());
            // First emit an unrelated video's detail response to verify it is skipped.
            let other_payload = serde_json::to_vec(&json!({
                "status_code": 0,
                "aweme_detail": {
                    "aweme_id": "9999999",
                    "desc": "Unrelated video",
                    "author": {
                        "uid": "999",
                        "sec_uid": "sec-unrelated",
                        "nickname": "Other",
                    }
                }
            }))
            .expect("other detail json");
            buf_clone.upsert(CapturedNetworkExchange {
                request_id: "detail-other".to_owned(),
                url: "https://www.douyin.com/aweme/v1/web/aweme/detail/?aweme_id=9999999"
                    .to_owned(),
                method: "GET".to_owned(),
                status: Some(200),
                mime_type: Some("application/json".to_owned()),
                request_headers: BTreeMap::new(),
                response_headers: headers.clone(),
                request_body: None,
                response_body: Some(other_payload),
                resource_type: Some("XHR".to_owned()),
                timestamp: doudou_core::utc_now(),
            });
            let detail_payload = serde_json::to_vec(&json!({
                "status_code": 0,
                "aweme_detail": {
                    "aweme_id": "7300123",
                    "desc": "Author B video",
                    "author": {
                        "uid": "200",
                        "sec_uid": "sec-author-B",
                        "nickname": "Author B",
                    }
                }
            }))
            .expect("detail json");
            buf_clone.upsert(CapturedNetworkExchange {
                request_id: "detail-1".to_owned(),
                url: "https://www.douyin.com/aweme/v1/web/aweme/detail/?aweme_id=7300123"
                    .to_owned(),
                method: "GET".to_owned(),
                status: Some(200),
                mime_type: Some("application/json".to_owned()),
                request_headers: BTreeMap::new(),
                response_headers: headers,
                request_body: None,
                response_body: Some(detail_payload),
                resource_type: Some("XHR".to_owned()),
                timestamp: doudou_core::utc_now(),
            });
        });

        let err = collect_video(
            fake.session_mut(),
            &home,
            &root,
            "work",
            "sec-author-A",
            "7300123",
            5,
        )
        .await
        .expect_err("mismatched sec_uid must fail closed");
        feeder.await.expect("feeder");
        assert_eq!(err.code, "VIDEO_DETAIL_MISMATCH");

        let blank_err = collect_video(
            fake.session_mut(),
            &home,
            &root,
            "work",
            "   ",
            "7300123",
            5,
        )
        .await
        .expect_err("whitespace sec_uid must fail closed");
        assert_eq!(blank_err.code, "VIDEO_TARGET_REQUIRED");

        // Supplementing missing author sec_uid preserves existing SSR title, hashtags, and nickname.
        let mut ssr = json!({
            "aweme_id": "7300123",
            "title": "SSR Title",
            "hashtags": ["rust", "douyin"],
            "author": { "uid": "200", "nickname": "Author B" },
        });
        let api = json!({
            "aweme_id": "7300123",
            "title": Value::Null,
            "hashtags": [],
            "author": { "uid": "200", "sec_uid": "sec-author-B", "nickname": "API Nickname" },
        });
        merge_video_detail_author(&mut ssr, &api);
        assert_eq!(ssr["title"], "SSR Title");
        assert_eq!(ssr["hashtags"], json!(["rust", "douyin"]));
        assert_eq!(ssr["author"]["sec_uid"], "sec-author-B");
        assert_eq!(ssr["author"]["nickname"], "Author B");
    }

    #[tokio::test]
    async fn warm_chat_profile_without_im_init_collects_multiple_videos_and_retries_reply_timeout()
    {
        let dir = TempDir::new().unwrap();
        let home = dir.path().join("home");
        let root = dir.path().join("data");
        create_profile(&home, &root, "lychee", None).unwrap();
        let paths = profile_paths(&home, &root, "lychee").unwrap();

        // Simulate a warm-IndexedDB profile: NO get_message_by_init captured (`im_initialized=false`),
        // `chat_loaded=true` only while on /chat, and `chat_loaded=false` after navigating to /video/*.
        let page = Arc::new(doudou_cdp::FakeCdpPage::new());
        page.set_url("https://www.douyin.com/chat");
        page.push_eval_result("second-verify-mask", Value::Null);
        // First eval (on /chat): chat_loaded = true; all subsequent evals (on /video/*): false.
        page.push_eval_result("conversation-item", json!(true));
        page.push_eval_result("conversation-item", json!(false));

        page.push_fetch_result(
            "aweme_id=22",
            Ok(json_response(&json!({
                "status_code": 0,
                "aweme_detail": {"aweme_id": "22", "author": {"sec_uid": "author-1"}}
            }))),
        );
        page.push_fetch_result(
            "aweme_id=22",
            Ok(json_response(&json!({
                "status_code": 0,
                "comments": [{"cid": "11", "text": "root", "reply_comment_total": 1}],
                "has_more": 0,
                "cursor": 0
            }))),
        );
        // First reply fetch times out transiently; second attempt succeeds.
        page.push_fetch_result(
            "/comment/list/reply/",
            Err(DoudouError::new(
                "PROTOCOL_TRANSPORT_TIMEOUT",
                "The page-context protocol request exceeded its bounded timeout.",
            )),
        );
        page.push_fetch_result(
            "/comment/list/reply/",
            Ok(json_response(&json!({
                "status_code": 0,
                "comments": [{"cid": "12", "reply_id": "11", "text": "nested"}],
                "has_more": 0,
                "cursor": 0
            }))),
        );

        let mut fake = FakeBrowserSession::from_page(paths, Arc::clone(&page));
        let first = collect_video(
            fake.session_mut(),
            &home,
            &root,
            "lychee",
            "author-1",
            "22",
            2,
        )
        .await
        .expect("warm profile must not report LOGIN_REQUIRED on /video/22");
        assert_eq!(first["comments"], 2);

        // Profile metadata must stay `valid` (never polluted to `login_required`).
        let meta = doudou_core::read_json(
            &home.join("profiles").join("lychee").join("profile.json"),
            false,
        )
        .unwrap()
        .unwrap();
        assert_eq!(meta["login_status"], "valid");

        // Second consecutive collect starts while parked on /video/22 (not /chat) and must
        // stay authenticated without bouncing back to /chat or failing.
        page.push_fetch_result(
            "aweme_id=23",
            Ok(json_response(&json!({
                "status_code": 0,
                "aweme_detail": {"aweme_id": "23", "author": {"sec_uid": "author-1"}}
            }))),
        );
        page.push_fetch_result(
            "aweme_id=23",
            Ok(json_response(&json!({
                "status_code": 0,
                "comments": [],
                "has_more": 0,
                "cursor": 0
            }))),
        );
        let second = collect_video(
            fake.session_mut(),
            &home,
            &root,
            "lychee",
            "author-1",
            "23",
            2,
        )
        .await
        .expect("second consecutive video collect must succeed from /video/22");
        assert_eq!(second["comments"], 0);
        assert_eq!(
            page.navigations(),
            [
                "https://www.douyin.com/video/22",
                "https://www.douyin.com/video/23"
            ]
        );
    }
}
