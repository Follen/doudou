//! Creator Studio fast comment management queries (`doudou video comments`).
//!
//! Uses `creator.douyin.com`'s comment management endpoints (`/web/api/third_party/aweme/api/comment/read/...`)
//! together with `/janus/douyin/creator/pc/work_list` to inspect comments across all works (or a
//! single work) with server-side filters (`unreplied`, `question`, `disturb`, crowd, keyword)
//! in seconds without navigating to main-site `/video/<id>` pages.

use std::cmp::Reverse;
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use doudou_cdp::{CdpPageOps, ChromeSession, FetchRequest, SessionMode};
use doudou_core::{DoudouError, Result};
use doudou_protocol::{
    CreatorCommentPage, creator_comment_select_options, creator_comment_sort_option, creator_i64,
    creator_u64, parse_creator_comments_response, parse_creator_works_response, web_path,
};
use futures_util::stream::{self, StreamExt as _};
use serde_json::{Value, json};
use tokio::sync::Mutex as AsyncMutex;
use url::Url;

type Session = Arc<AsyncMutex<ChromeSession>>;

const CREATOR_ORIGIN: &str = "https://creator.douyin.com/";
const COMMENT_PAGE: &str = "https://creator.douyin.com/creator-micro/interactive/comment";
const COMMENT_CONCURRENCY: usize = 4;
const WORK_LIST_MAX_PAGES: usize = 10;

fn creator_endpoint(key: &str, query: &[(&str, &str)]) -> Url {
    let path = web_path(key).expect("registered creator endpoint");
    let mut url = Url::parse(&format!("https://creator.douyin.com{path}")).expect("valid url");
    if !query.is_empty() {
        url.query_pairs_mut().extend_pairs(query);
    }
    url
}

async fn fetch_creator_text(page: &dyn CdpPageOps, url: &str, timeout_ms: u64) -> Result<String> {
    let request = FetchRequest::get_text(url).with_timeout_ms(timeout_ms);
    let outer = Duration::from_millis(timeout_ms.saturating_add(2_000));
    let resp = tokio::time::timeout(outer, page.fetch_in_page(&request))
        .await
        .map_err(|_| {
            DoudouError::new(
                "PROTOCOL_TRANSPORT_TIMEOUT",
                "Creator Studio request exceeded its bounded timeout.",
            )
            .with_details(json!({ "url": url, "timeout_ms": timeout_ms }))
        })??;
    resp.body_text.filter(|_| resp.ok).ok_or_else(|| {
        DoudouError::new(
            "CREATOR_AUTH_UNAVAILABLE",
            "Creator Studio did not return a successful response.",
        )
        .with_details(json!({ "url": url, "http_status": resp.status }))
    })
}

async fn ensure_creator_page(session: &mut ChromeSession) -> Result<Arc<dyn CdpPageOps>> {
    let navigated = session.ensure_origin(CREATOR_ORIGIN, COMMENT_PAGE).await?;
    if navigated && session.mode() != SessionMode::Fake {
        tokio::time::sleep(Duration::from_millis(400)).await;
    }
    session.ensure_page().await
}

#[derive(Debug, Clone)]
struct WorkMeta {
    aweme_id: String,
    desc: String,
    create_time: i64,
    reported_comment_count: u64,
}

async fn collect_creator_works_with_comments(
    page: &dyn CdpPageOps,
    max_works: usize,
) -> Result<(usize, Vec<WorkMeta>)> {
    let mut cursor: u64 = 0;
    let mut seen_cursors: BTreeSet<u64> = BTreeSet::from([cursor]);
    let mut seen_ids: BTreeSet<String> = BTreeSet::new();
    let mut works_scanned: usize = 0;
    let mut with_comments: Vec<WorkMeta> = Vec::new();

    for _ in 0..WORK_LIST_MAX_PAGES {
        let cursor_str = cursor.to_string();
        let url = creator_endpoint(
            "creator_work_list",
            &[
                ("status", "0"),
                ("count", "30"),
                ("max_cursor", &cursor_str),
                ("aid", "1128"),
                ("cookie_enabled", "true"),
            ],
        );
        let body = fetch_creator_text(page, url.as_str(), 20_000).await?;
        let parsed = parse_creator_works_response(body.as_bytes())?;
        let works = parsed["works"].as_array().cloned().unwrap_or_default();
        for work in works {
            let aweme_id = work["aweme_id"].as_str().unwrap_or("").trim().to_owned();
            if aweme_id.is_empty() || !seen_ids.insert(aweme_id.clone()) {
                continue;
            }
            works_scanned += 1;
            let comment_count = work
                .pointer("/statistics/comment_count")
                .and_then(creator_u64)
                .unwrap_or(0);
            if comment_count > 0 {
                let desc = work
                    .get("desc")
                    .or_else(|| work.get("item_title"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                let create_time = work.get("create_time").and_then(creator_i64).unwrap_or(0);
                with_comments.push(WorkMeta {
                    aweme_id,
                    desc,
                    create_time,
                    reported_comment_count: comment_count,
                });
                if with_comments.len() >= max_works {
                    return Ok((works_scanned, with_comments));
                }
            }
        }
        let has_more = parsed["has_more"].as_bool().unwrap_or(false);
        let next_cursor = creator_u64(&parsed["max_cursor"]).unwrap_or(0);
        if !has_more || !seen_cursors.insert(next_cursor) {
            break;
        }
        cursor = next_cursor;
    }

    Ok((works_scanned, with_comments))
}

#[derive(Debug, Clone)]
struct SelectQuery<'a> {
    select_options: &'a str,
    sort_option: &'a str,
    keyword: &'a str,
    count: u64,
    start_cursor: u64,
    max_pages: usize,
}

async fn fetch_work_comment_pages(
    page: &dyn CdpPageOps,
    aweme_id: &str,
    query: &SelectQuery<'_>,
) -> Result<CreatorCommentPage> {
    let mut cursor: i64 = query.start_cursor as i64;
    let mut seen_cursors: BTreeSet<i64> = BTreeSet::from([cursor]);
    let mut all_comments: Vec<Value> = Vec::new();
    let mut seen_cids: BTreeSet<String> = BTreeSet::new();
    let mut total: u64 = 0;
    let mut has_more = false;
    let count_str = query.count.to_string();

    for page_idx in 0..query.max_pages {
        let cursor_str = cursor.to_string();
        let mut params = vec![
            ("aweme_id", aweme_id),
            ("cursor", cursor_str.as_str()),
            ("count", count_str.as_str()),
            ("comment_select_options", query.select_options),
            ("sort_options", query.sort_option),
            ("channel_id", "618"),
            ("app_id", "2906"),
            ("aid", "2906"),
            ("device_platform", "webapp"),
        ];
        if !query.keyword.is_empty() {
            params.push(("keyword", query.keyword));
        }
        let url = creator_endpoint("creator_comment_select", &params);
        let body = fetch_creator_text(page, url.as_str(), 20_000).await?;
        let parsed = parse_creator_comments_response(body.as_bytes(), aweme_id)?;
        if page_idx == 0 {
            total = parsed.total;
        } else {
            total = total.max(parsed.total);
        }
        for item in parsed.comments {
            let cid = item
                .get("cid")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            if cid.is_empty() || seen_cids.insert(cid) {
                all_comments.push(item);
            }
        }
        has_more = parsed.has_more;
        if !has_more || !seen_cursors.insert(parsed.cursor) {
            cursor = parsed.cursor;
            break;
        }
        cursor = parsed.cursor;
    }

    Ok(CreatorCommentPage {
        comments: all_comments,
        total,
        cursor,
        has_more,
    })
}

async fn fetch_comment_replies(
    page: &dyn CdpPageOps,
    aweme_id: &str,
    comment_id: &str,
    max_reply_pages: usize,
) -> Result<Vec<Value>> {
    let mut cursor: i64 = 0;
    let mut seen_cursors: BTreeSet<i64> = BTreeSet::from([cursor]);
    let mut replies: Vec<Value> = Vec::new();
    let mut seen_cids: BTreeSet<String> = BTreeSet::new();

    for _ in 0..max_reply_pages {
        let cursor_str = cursor.to_string();
        let url = creator_endpoint(
            "creator_comment_reply",
            &[
                ("item_id", aweme_id),
                ("comment_id", comment_id),
                ("cursor", cursor_str.as_str()),
                ("count", "20"),
                ("channel_id", "618"),
                ("app_id", "2906"),
                ("aid", "2906"),
                ("device_platform", "webapp"),
            ],
        );
        let body = fetch_creator_text(page, url.as_str(), 20_000).await?;
        let parsed = parse_creator_comments_response(body.as_bytes(), aweme_id)?;
        for item in parsed.comments {
            let cid = item
                .get("cid")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            if cid.is_empty() || seen_cids.insert(cid) {
                replies.push(item);
            }
        }
        if !parsed.has_more || !seen_cursors.insert(parsed.cursor) {
            break;
        }
        cursor = parsed.cursor;
    }
    Ok(replies)
}

async fn attach_nested_replies(
    page: &Arc<dyn CdpPageOps>,
    comments: &mut [Value],
    max_reply_pages: usize,
) -> Result<usize> {
    let targets: Vec<(usize, String, String)> = comments
        .iter()
        .enumerate()
        .filter_map(|(idx, item)| {
            let reported = item
                .get("reported_reply_count")
                .and_then(creator_u64)
                .unwrap_or(0);
            if reported == 0 {
                return None;
            }
            let aweme_id = item.get("aweme_id").and_then(Value::as_str)?.trim();
            let cid = item.get("cid").and_then(Value::as_str)?.trim();
            if aweme_id.is_empty() || cid.is_empty() {
                return None;
            }
            Some((idx, aweme_id.to_owned(), cid.to_owned()))
        })
        .collect();

    if targets.is_empty() {
        return Ok(0);
    }

    let fetched: Vec<Result<(usize, Vec<Value>)>> = stream::iter(targets)
        .map(|(idx, aweme_id, cid)| {
            let page = Arc::clone(page);
            async move {
                let replies =
                    fetch_comment_replies(page.as_ref(), &aweme_id, &cid, max_reply_pages).await?;
                Ok((idx, replies))
            }
        })
        .buffer_unordered(COMMENT_CONCURRENCY)
        .collect()
        .await;

    let mut total_replies = 0usize;
    for outcome in fetched {
        let (idx, replies) = outcome?;
        total_replies += replies.len();
        if let Some(obj) = comments[idx].as_object_mut() {
            obj.insert("replies".to_owned(), Value::Array(replies));
        }
    }
    Ok(total_replies)
}

fn sort_comments_globally(comments: &mut [Value], sort: &str) {
    match sort {
        "latest" => comments.sort_by(|a, b| {
            let ct_a = a.get("create_time").and_then(creator_i64).unwrap_or(0);
            let ct_b = b.get("create_time").and_then(creator_i64).unwrap_or(0);
            let cid_a = a.get("cid").and_then(Value::as_str).unwrap_or("");
            let cid_b = b.get("cid").and_then(Value::as_str).unwrap_or("");
            (Reverse(ct_a), Reverse(cid_a)).cmp(&(Reverse(ct_b), Reverse(cid_b)))
        }),
        "oldest" => comments.sort_by(|a, b| {
            let ct_a = a.get("create_time").and_then(creator_i64).unwrap_or(0);
            let ct_b = b.get("create_time").and_then(creator_i64).unwrap_or(0);
            let cid_a = a.get("cid").and_then(Value::as_str).unwrap_or("");
            let cid_b = b.get("cid").and_then(Value::as_str).unwrap_or("");
            (ct_a, cid_a).cmp(&(ct_b, cid_b))
        }),
        "hot" => comments.sort_by(|a, b| {
            let d_a = a.get("digg_count").and_then(creator_i64).unwrap_or(0);
            let d_b = b.get("digg_count").and_then(creator_i64).unwrap_or(0);
            let ct_a = a.get("create_time").and_then(creator_i64).unwrap_or(0);
            let ct_b = b.get("create_time").and_then(creator_i64).unwrap_or(0);
            let cid_a = a.get("cid").and_then(Value::as_str).unwrap_or("");
            let cid_b = b.get("cid").and_then(Value::as_str).unwrap_or("");
            (Reverse(d_a), Reverse(ct_a), Reverse(cid_a)).cmp(&(
                Reverse(d_b),
                Reverse(ct_b),
                Reverse(cid_b),
            ))
        }),
        _ => {}
    }
}

/// Query comments (and optionally nested replies) via Douyin Creator Studio comment management APIs.
pub async fn list_creator_comments(
    session: &Session,
    _home: &Path,
    _data_root: &Path,
    _profile: &str,
    params: &Value,
) -> Result<Value> {
    let aweme_id = params
        .get("aweme_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let filter = params
        .get("filter")
        .and_then(Value::as_str)
        .unwrap_or("all")
        .trim()
        .to_ascii_lowercase();
    let crowd = params
        .get("crowd")
        .and_then(Value::as_str)
        .unwrap_or("all")
        .trim()
        .to_ascii_lowercase();
    let sort = params
        .get("sort")
        .and_then(Value::as_str)
        .unwrap_or("latest")
        .trim()
        .to_ascii_lowercase();
    let keyword = params
        .get("keyword")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let include_replies = params
        .get("include_replies")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let count = params
        .get("count")
        .and_then(Value::as_u64)
        .unwrap_or(20)
        .clamp(1, 50);
    let cursor = params.get("cursor").and_then(Value::as_u64).unwrap_or(0);
    let default_max_pages = if aweme_id.is_some() { 5 } else { 1 };
    let max_pages = params
        .get("max_pages")
        .and_then(Value::as_u64)
        .map_or(default_max_pages, |v| (v as usize).clamp(1, 50));
    let max_works = params
        .get("max_works")
        .and_then(Value::as_u64)
        .map_or(20, |v| (v as usize).clamp(1, 100));
    let max_reply_pages = params
        .get("max_reply_pages")
        .and_then(Value::as_u64)
        .map_or(3, |v| (v as usize).clamp(1, 20));

    let select_options = creator_comment_select_options(&filter, &crowd)?;
    let sort_option = creator_comment_sort_option(&sort)?.to_string();

    let mut guard = session.lock().await;
    let page = ensure_creator_page(&mut guard).await?;

    let query = SelectQuery {
        select_options: &select_options,
        sort_option: &sort_option,
        keyword: &keyword,
        count,
        start_cursor: cursor,
        max_pages,
    };

    if let Some(target_aweme_id) = aweme_id {
        let mut fetched = fetch_work_comment_pages(page.as_ref(), &target_aweme_id, &query).await?;
        let reply_count = if include_replies {
            attach_nested_replies(&page, &mut fetched.comments, max_reply_pages).await?
        } else {
            0
        };
        return Ok(json!({
            "status": "ok",
            "mode": "single_work",
            "aweme_id": target_aweme_id,
            "filter": filter,
            "crowd": crowd,
            "sort": sort,
            "keyword": keyword,
            "include_replies": include_replies,
            "total": fetched.total,
            "count": fetched.comments.len(),
            "reply_count": reply_count,
            "has_more": fetched.has_more,
            "next_cursor": fetched.cursor,
            "comments": fetched.comments,
        }));
    }

    let (works_scanned, works_with_comments) =
        collect_creator_works_with_comments(page.as_ref(), max_works).await?;

    let work_results: Vec<Result<(WorkMeta, CreatorCommentPage)>> =
        stream::iter(works_with_comments)
            .map(|meta| {
                let page = Arc::clone(&page);
                let select_options = select_options.clone();
                let sort_option = sort_option.clone();
                let keyword = keyword.clone();
                async move {
                    let q = SelectQuery {
                        select_options: &select_options,
                        sort_option: &sort_option,
                        keyword: &keyword,
                        count,
                        start_cursor: 0,
                        max_pages,
                    };
                    let fetched =
                        fetch_work_comment_pages(page.as_ref(), &meta.aweme_id, &q).await?;
                    Ok((meta, fetched))
                }
            })
            .buffer_unordered(COMMENT_CONCURRENCY)
            .collect()
            .await;

    let mut work_summaries: Vec<Value> = Vec::with_capacity(work_results.len());
    let mut aggregated: Vec<Value> = Vec::new();
    for outcome in work_results {
        let (meta, fetched) = outcome?;
        let fetched_len = fetched.comments.len();
        work_summaries.push(json!({
            "aweme_id": meta.aweme_id,
            "desc": meta.desc,
            "create_time": meta.create_time,
            "reported_comment_count": meta.reported_comment_count,
            "fetched_comments": fetched_len,
            "total_matching": fetched.total,
            "has_more": fetched.has_more,
        }));
        for mut item in fetched.comments {
            if let Some(obj) = item.as_object_mut() {
                obj.insert("work_desc".to_owned(), json!(meta.desc));
            }
            aggregated.push(item);
        }
    }

    work_summaries.sort_by(|a, b| {
        let ct_a = a.get("create_time").and_then(Value::as_i64).unwrap_or(0);
        let ct_b = b.get("create_time").and_then(Value::as_i64).unwrap_or(0);
        Reverse(ct_a).cmp(&Reverse(ct_b))
    });
    sort_comments_globally(&mut aggregated, &sort);

    let reply_count = if include_replies {
        attach_nested_replies(&page, &mut aggregated, max_reply_pages).await?
    } else {
        0
    };

    Ok(json!({
        "status": "ok",
        "mode": "all_works",
        "filter": filter,
        "crowd": crowd,
        "sort": sort,
        "keyword": keyword,
        "include_replies": include_replies,
        "works_scanned": works_scanned,
        "works_with_comments": work_summaries.len(),
        "total_comments": aggregated.len(),
        "reply_count": reply_count,
        "works": work_summaries,
        "comments": aggregated,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use doudou_cdp::{FakeCdpPage, FetchResponse};
    use doudou_core::profile_paths;
    use doudou_storage::create_profile;
    use std::collections::BTreeMap;
    use tempfile::TempDir;

    fn ok_json(body: &Value) -> FetchResponse {
        FetchResponse {
            status: 200,
            ok: true,
            headers: BTreeMap::from([("content-type".to_owned(), "application/json".to_owned())]),
            body_text: Some(body.to_string()),
            body_base64: None,
        }
    }

    #[tokio::test]
    async fn all_works_mode_skips_zero_comment_works_filters_unreplied_and_attaches_replies() {
        let dir = TempDir::new().unwrap();
        let home = dir.path().join("home");
        let root = dir.path().join("data");
        create_profile(&home, &root, "lychee", None).unwrap();
        let paths = profile_paths(&home, &root, "lychee").unwrap();
        let page = Arc::new(FakeCdpPage::new());
        page.set_url(COMMENT_PAGE);

        page.push_fetch_result(
            "work_list?status=0&count=30&max_cursor=0",
            Ok(ok_json(&json!({
                "status_code": 0,
                "has_more": "1",
                "max_cursor": "1715000000000",
                "aweme_list": [
                    {"aweme_id": "100", "desc": "No comments", "create_time": 1000, "statistics": {"comment_count": "0"}},
                    {"aweme_id": "200", "desc": "Video A", "create_time": "2000", "statistics": {"comment_count": 2}}
                ]
            }))),
        );
        page.push_fetch_result(
            "work_list?status=0&count=30&max_cursor=1715000000000",
            Ok(ok_json(&json!({
                "status_code": 0,
                "has_more": 0,
                "max_cursor": 0,
                "aweme_list": [
                    {"aweme_id": "300", "desc": "Video B", "create_time": "3000", "statistics": {"comment_count": "1"}}
                ]
            }))),
        );
        page.push_fetch_result(
            "aweme_id=200",
            Ok(ok_json(&json!({
                "status_code": 0,
                "total": "1",
                "cursor": "20",
                "has_more": "0",
                "comments": [
                    {
                        "cid": "c200",
                        "aweme_id": "200",
                        "text": "Older comment",
                        "create_time": "500",
                        "digg_count": "10",
                        "reply_comment_total": "1",
                        "is_author_digged": false,
                        "user": {"uid": "u1", "nickname": "Alice"}
                    }
                ]
            }))),
        );
        page.push_fetch_result(
            "aweme_id=300",
            Ok(ok_json(&json!({
                "status_code": 0,
                "total": 1,
                "cursor": 20,
                "has_more": 0,
                "comments": [
                    {
                        "cid": "c300",
                        "aweme_id": "300",
                        "text": "Newer comment",
                        "create_time": "900",
                        "digg_count": 2,
                        "reply_comment_total": 0,
                        "user": {"uid": "u2", "nickname": "Bob"}
                    }
                ]
            }))),
        );
        page.push_fetch_result(
            "comment_id=c200",
            Ok(ok_json(&json!({
                "status_code": 0,
                "cursor": 20,
                "has_more": 0,
                "comments": [
                    {
                        "cid": "r201",
                        "aweme_id": "200",
                        "reply_id": "c200",
                        "text": "Nested reply",
                        "create_time": 510,
                        "user": {"uid": "u3", "nickname": "Creator"}
                    }
                ]
            }))),
        );

        let session = Arc::new(AsyncMutex::new(ChromeSession::with_page(
            paths,
            Arc::clone(&page) as Arc<dyn CdpPageOps>,
            SessionMode::Fake,
        )));
        let res = list_creator_comments(
            &session,
            &home,
            &root,
            "lychee",
            &json!({
                "filter": "unreplied",
                "sort": "latest",
                "include_replies": true,
            }),
        )
        .await
        .expect("creator comments");

        assert_eq!(res["mode"], "all_works");
        assert_eq!(res["works_scanned"], 3);
        assert_eq!(res["works_with_comments"], 2);
        assert_eq!(res["total_comments"], 2);
        assert_eq!(res["reply_count"], 1);
        // Zero navigation because already on creator.douyin.com
        assert_eq!(page.navigations(), Vec::<String>::new());
        // Sorted latest first: c300 (900) before c200 (500)
        assert_eq!(res["comments"][0]["cid"], "c300");
        assert_eq!(res["comments"][0]["work_desc"], "Video B");
        assert_eq!(res["comments"][1]["cid"], "c200");
        assert_eq!(res["comments"][1]["work_desc"], "Video A");
        assert_eq!(res["comments"][1]["replies"][0]["cid"], "r201");

        // Verify exact Creator Studio wire contract params (channel_id=618, aid=2906, not_replied)
        let fetches = page.fetches();
        assert!(fetches.iter().all(|req| !req.url.contains("aweme_id=100")));
        let select_req = fetches
            .iter()
            .find(|req| req.url.contains("aweme_id=200"))
            .unwrap();
        assert!(select_req.url.contains("channel_id=618"));
        assert!(select_req.url.contains("app_id=2906"));
        assert!(select_req.url.contains("aid=2906"));
        assert!(
            select_req
                .url
                .contains("comment_select_options=not_replied")
        );
        assert!(select_req.url.contains("sort_options=0"));
    }

    #[tokio::test]
    async fn single_work_mode_rejects_unauthenticated_status_8() {
        let dir = TempDir::new().unwrap();
        let home = dir.path().join("home");
        let root = dir.path().join("data");
        create_profile(&home, &root, "lychee", None).unwrap();
        let paths = profile_paths(&home, &root, "lychee").unwrap();
        let page = Arc::new(FakeCdpPage::new());
        page.set_url(COMMENT_PAGE);
        page.push_fetch_result(
            "aweme_id=777",
            Ok(ok_json(&json!({
                "status_code": 8,
                "status_msg": "用户未登录"
            }))),
        );

        let session = Arc::new(AsyncMutex::new(ChromeSession::with_page(
            paths,
            Arc::clone(&page) as Arc<dyn CdpPageOps>,
            SessionMode::Fake,
        )));
        let err = list_creator_comments(
            &session,
            &home,
            &root,
            "lychee",
            &json!({ "aweme_id": "777" }),
        )
        .await
        .expect_err("status_code 8 must fail as CREATOR_AUTH_UNAVAILABLE");
        assert_eq!(err.code, "CREATOR_AUTH_UNAVAILABLE");
    }
}
