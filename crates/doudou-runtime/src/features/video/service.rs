//! Video feature services: identity lookup, user videos, video/comment collection,
//! and confirmed comment create / reply / like writes with read-back verification.

use std::future::Future;
use std::path::Path;
use std::sync::{Arc, LazyLock};

use doudou_cdp::{AuthPolicy, ChromeSession};
use doudou_core::{DoudouError, IdentityCache, Result};
use doudou_protocol::{
    build_comment_digg_form, build_comment_publish_form, build_web_api_url,
    parse_page_write_response, response_comment, web_path,
};
use doudou_storage::{
    DEFAULT_PLAN_TTL_SECONDS, ReceiptKind, TerminalPlanStatus, WritePlan, complete_plan,
    confirm_plan, create_plan, load_plan, read_video_comments, write_receipt,
};
use regex::Regex;
use serde_json::{Value, json};
use tokio::sync::Mutex as AsyncMutex;

use crate::features::chat::service::PlanExecutionGuard;
use crate::reads::video::{
    CollectVideoOptions, collect_user_videos, collect_video_with_options, resolve_identity,
};

fn value_as_string(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

fn visible_comment_text(text: &str) -> String {
    static INVISIBLE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\[[^\[\]\r\n]{1,24}\]|[\u{200b}\u{feff}]")
            .expect("valid comment token pattern")
    });
    INVISIBLE
        .replace_all(text, "")
        .trim_matches(['\u{200c}', '\u{200d}'])
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn comment_text_matches(actual: &str, planned: &str) -> bool {
    let planned = planned.replace("\r\n", "\n");
    let actual = actual.replace("\r\n", "\n");
    actual == planned || actual == planned.trim_end_matches('\n')
}

fn reply_target<'a>(cid: &'a str, reply_id: &'a str) -> (&'a str, Option<&'a str>) {
    if reply_id.is_empty() || reply_id == "0" || reply_id == cid {
        (cid, None)
    } else {
        (reply_id, Some(cid))
    }
}

/// Verify a video interaction (`video.comment.create`, `video.comment.reply`, or
/// `video.comment.like`) against collected protocol comments.
pub fn verify_interaction_readback(
    operation: &str,
    payload: &Value,
    result: &Value,
    comments: &[Value],
) -> Value {
    if operation == "video.comment.like" {
        let expected_cid = value_as_string(payload.pointer("/comment/cid"));
        let matches: Vec<&Value> = comments
            .iter()
            .filter(|item| value_as_string(item.get("cid")) == expected_cid)
            .collect();
        let user_digged = matches
            .first()
            .and_then(|m| m.get("user_digged").and_then(Value::as_bool));
        let passed = matches.len() == 1 && user_digged == Some(true);
        return json!({
            "passed": passed,
            "operation": operation,
            "comment_id": expected_cid,
            "matches": matches.len(),
            "user_digged": user_digged,
        });
    }

    let expected_cid = value_as_string(result.pointer("/created_comment/cid"));
    let matches: Vec<&Value> = comments
        .iter()
        .filter(|item| value_as_string(item.get("cid")) == expected_cid)
        .collect();
    let target_cid = value_as_string(payload.pointer("/comment/cid"));
    let target_root = value_as_string(payload.pointer("/comment/reply_id"));
    let (expected_root, expected_reply_to_reply) = if operation == "video.comment.reply" {
        reply_target(&target_cid, &target_root)
    } else {
        (expected_cid.as_str(), None)
    };
    let expected_text = payload.get("text").and_then(Value::as_str).unwrap_or("");
    let text_match = matches.first().is_some_and(|m| {
        m.get("text")
            .and_then(Value::as_str)
            .is_some_and(|actual| comment_text_matches(actual, expected_text))
    });
    let root_match = matches
        .first()
        .is_some_and(|m| value_as_string(m.get("reply_id")) == expected_root);
    let reply_to_reply_match = matches.first().is_some_and(|m| {
        let actual_rtr = value_as_string(m.get("reply_to_reply_id"));
        match expected_reply_to_reply {
            Some(expected_parent) => actual_rtr == expected_parent,
            None => actual_rtr.is_empty() || actual_rtr == "0" || actual_rtr == expected_root,
        }
    });
    let passed = !expected_cid.is_empty()
        && matches.len() == 1
        && text_match
        && root_match
        && reply_to_reply_match;

    json!({
        "passed": passed,
        "operation": operation,
        "comment_id": expected_cid,
        "root_comment_id": expected_root,
        "reply_to_reply_id": expected_reply_to_reply,
        "matches": matches.len(),
        "text_match": text_match,
        "root_match": root_match,
        "reply_to_reply_match": reply_to_reply_match,
    })
}

fn stored_protocol_recheck(
    home: &Path,
    data_root: &Path,
    profile: &str,
    operation: &str,
    plan: &WritePlan,
    result: &Value,
) -> Result<Value> {
    let aweme_id = value_as_string(plan.payload.get("aweme_id"));
    let comments = read_video_comments(home, data_root, profile, &aweme_id)?;
    let mut verification = verify_interaction_readback(operation, &plan.payload, result, &comments);
    let passed = verification
        .get("passed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let fallback_reason = if operation == "video.comment.like" {
        "stored_protocol_snapshot_did_not_reflect_updated_like_state"
    } else {
        "stored_protocol_snapshot_did_not_include_the_new_comment"
    };
    if let Some(obj) = verification.as_object_mut() {
        obj.insert("authoritative".to_owned(), json!(false));
        obj.insert("source".to_owned(), json!("stored_protocol_snapshot"));
        obj.insert("collected_comments".to_owned(), json!(comments.len()));
        obj.insert(
            "reason".to_owned(),
            if passed {
                Value::Null
            } else {
                json!(fallback_reason)
            },
        );
    }
    Ok(verification)
}

/// Resolve a Douyin ID to structured identity metadata.
pub async fn identity(
    session: &Arc<AsyncMutex<ChromeSession>>,
    home: &Path,
    data_root: &Path,
    profile: &str,
    douyin_id: &str,
) -> Result<Value> {
    let mut guard = session.lock().await;
    resolve_identity(&mut guard, home, data_root, profile, douyin_id).await
}

/// Collect a user's videos using cached or freshly resolved identity.
pub async fn videos(
    session: &Arc<AsyncMutex<ChromeSession>>,
    home: &Path,
    data_root: &Path,
    profile: &str,
    params: &Value,
) -> Result<Value> {
    let douyin_id = params
        .get("douyin_id")
        .and_then(Value::as_str)
        .ok_or_else(|| DoudouError::new("INVALID_PARAMS", "Missing douyin_id."))?;
    let max_pages = params
        .get("max_pages")
        .and_then(Value::as_u64)
        .map_or(1000, |v| v as usize);

    let cache = IdentityCache::load(home, data_root, profile)?;
    let resolved_identity = if let Some(cached) = cache.exact_unique_id(douyin_id) {
        cached
    } else {
        let mut guard = session.lock().await;
        let res = resolve_identity(&mut guard, home, data_root, profile, douyin_id).await?;
        res.get("identity").cloned().unwrap_or(Value::Null)
    };
    let mut guard = session.lock().await;
    collect_user_videos(
        &mut guard,
        home,
        data_root,
        profile,
        &resolved_identity,
        max_pages,
    )
    .await
}

/// Collect a single video's detail and comment/reply tree.
pub async fn video(
    session: &Arc<AsyncMutex<ChromeSession>>,
    home: &Path,
    data_root: &Path,
    profile: &str,
    params: &Value,
) -> Result<Value> {
    let sec_uid = params
        .get("sec_uid")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| DoudouError::new("VIDEO_TARGET_REQUIRED", "Missing sec_uid."))?;
    let aweme_id = params
        .get("aweme_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| DoudouError::new("VIDEO_TARGET_REQUIRED", "Missing aweme_id."))?;
    let max_pages = params
        .get("max_pages")
        .and_then(Value::as_u64)
        .map_or(1000, |v| v as usize);
    let incremental = params
        .get("incremental")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let skip_cover = params
        .get("skip_cover")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut guard = session.lock().await;
    collect_video_with_options(
        &mut guard,
        home,
        data_root,
        profile,
        sec_uid,
        aweme_id,
        CollectVideoOptions {
            max_pages,
            incremental,
            skip_cover,
        },
    )
    .await
}

/// Create a confirmation-required write plan for a video comment create, reply, or like.
pub fn preview_interaction(
    home: &Path,
    data_root: &Path,
    profile: &str,
    operation: &str,
    payload: &Value,
) -> Result<Value> {
    let aweme_id = payload
        .get("aweme_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let sec_uid = payload
        .get("sec_uid")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let (Some(aweme_id), Some(sec_uid)) = (aweme_id, sec_uid) else {
        return Err(DoudouError::new(
            "VIDEO_TARGET_REQUIRED",
            "A resolved sec_uid and aweme_id are required.",
        ));
    };

    if matches!(operation, "video.comment.create" | "video.comment.reply")
        && payload
            .get("text")
            .and_then(Value::as_str)
            .is_none_or(|s| s.trim().is_empty())
    {
        return Err(DoudouError::new(
            "COMMENT_TEXT_REQUIRED",
            "A non-empty confirmed comment body is required.",
        ));
    }

    let mut final_payload = payload.clone();
    if let Some(obj) = final_payload.as_object_mut() {
        obj.insert("aweme_id".to_owned(), json!(aweme_id));
        obj.insert("sec_uid".to_owned(), json!(sec_uid));
    }
    if matches!(operation, "video.comment.reply" | "video.comment.like") {
        let comment_id = value_as_string(payload.pointer("/comment/cid"))
            .trim()
            .to_owned();
        let all_comments = read_video_comments(home, data_root, profile, aweme_id)?;
        let matches: Vec<&Value> = all_comments
            .iter()
            .filter(|item| value_as_string(item.get("cid")) == comment_id)
            .collect();
        if matches.len() != 1 {
            return Err(DoudouError::new(
                "COMMENT_TARGET_NOT_FOUND",
                "The comment ID is not unique in the collected protocol records.",
            )
            .with_details(json!({
                "comment_id": comment_id,
                "matches": matches.len(),
            })));
        }
        let supplied_text = payload
            .pointer("/comment/text")
            .and_then(Value::as_str)
            .unwrap_or("");
        let actual_text = matches[0].get("text").and_then(Value::as_str).unwrap_or("");
        if !supplied_text.is_empty() && supplied_text != actual_text {
            return Err(DoudouError::new(
                "COMMENT_TARGET_DRIFTED",
                "The supplied comment text does not match the collected protocol record.",
            )
            .with_details(json!({ "comment_id": comment_id })));
        }
        if operation == "video.comment.like" {
            if let Some(supplied_digg) = payload
                .pointer("/comment/digg_count")
                .and_then(Value::as_u64)
            {
                let actual_digg = matches[0].get("digg_count").and_then(Value::as_u64);
                if actual_digg != Some(supplied_digg) {
                    return Err(DoudouError::new(
                        "COMMENT_TARGET_DRIFTED",
                        "The supplied digg_count does not match the collected protocol record.",
                    )
                    .with_details(json!({
                        "comment_id": comment_id,
                        "field": "digg_count",
                        "expected": supplied_digg,
                        "actual": actual_digg,
                    })));
                }
            }
            if let Some(supplied_liked) = payload
                .pointer("/comment/user_digged")
                .and_then(Value::as_bool)
            {
                let actual_liked = matches[0]
                    .get("user_digged")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if actual_liked != supplied_liked {
                    return Err(DoudouError::new(
                        "COMMENT_TARGET_DRIFTED",
                        "The supplied already_liked flag does not match the collected protocol record.",
                    )
                    .with_details(json!({
                        "comment_id": comment_id,
                        "field": "user_digged",
                        "expected": supplied_liked,
                        "actual": actual_liked,
                    })));
                }
            }
        }
        let target_visible = visible_comment_text(actual_text);
        let target_author = matches[0].pointer("/user/nickname").and_then(Value::as_str);
        let duplicate_count = all_comments
            .iter()
            .filter(|item| {
                let item_text = item.get("text").and_then(Value::as_str).unwrap_or("");
                let item_author = item.pointer("/user/nickname").and_then(Value::as_str);
                visible_comment_text(item_text) == target_visible && item_author == target_author
            })
            .count();
        let mut comment_record = matches[0].clone();
        if let Some(comment_obj) = comment_record.as_object_mut() {
            comment_obj.insert("duplicate_count".to_owned(), json!(duplicate_count));
        }
        let target_root_id = value_as_string(matches[0].get("reply_id"));
        let parent_comment = if !target_root_id.is_empty()
            && target_root_id != "0"
            && target_root_id != comment_id
        {
            all_comments
                .iter()
                .find(|item| value_as_string(item.get("cid")) == target_root_id)
                .map(|root| {
                    let root_text = root.get("text").and_then(Value::as_str).unwrap_or("");
                    let root_visible = visible_comment_text(root_text);
                    let root_author = root.pointer("/user/nickname").and_then(Value::as_str);
                    let root_duplicates = all_comments
                        .iter()
                        .filter(|item| {
                            let item_text = item.get("text").and_then(Value::as_str).unwrap_or("");
                            let item_author =
                                item.pointer("/user/nickname").and_then(Value::as_str);
                            visible_comment_text(item_text) == root_visible
                                && item_author == root_author
                        })
                        .count();
                    json!({
                        "cid": target_root_id,
                        "text": root_text,
                        "user": root.get("user").cloned().unwrap_or(Value::Null),
                        "duplicate_count": root_duplicates,
                    })
                })
        } else {
            None
        };
        if let Some(obj) = final_payload.as_object_mut() {
            obj.insert("comment".to_owned(), comment_record);
            if let Some(parent) = parent_comment {
                obj.insert("parent_comment".to_owned(), parent);
            }
        }
    }

    let plan = create_plan(
        home,
        data_root,
        profile,
        operation,
        final_payload,
        DEFAULT_PLAN_TTL_SECONDS,
    )?;
    Ok(json!({
        "status": "confirmation_required",
        "plan": plan,
    }))
}

/// Plan a top-level video comment creation (`video.comment.create`).
pub fn plan_comment(
    home: &Path,
    data_root: &Path,
    profile: &str,
    payload: &Value,
) -> Result<Value> {
    preview_interaction(home, data_root, profile, "video.comment.create", payload)
}

/// Plan a reply to an existing collected video comment (`video.comment.reply`).
pub fn plan_reply(home: &Path, data_root: &Path, profile: &str, payload: &Value) -> Result<Value> {
    preview_interaction(home, data_root, profile, "video.comment.reply", payload)
}

/// Plan liking an existing collected video comment (`video.comment.like`).
pub fn plan_comment_like(
    home: &Path,
    data_root: &Path,
    profile: &str,
    payload: &Value,
) -> Result<Value> {
    preview_interaction(home, data_root, profile, "video.comment.like", payload)
}

/// Execute a confirmed video interaction write plan with injectable write and protocol recheck hooks.
pub async fn execute_interaction_with<WriteFn, WriteFut, RecheckFn, RecheckFut>(
    home: &Path,
    data_root: &Path,
    profile: &str,
    operation: &str,
    plan_id: &str,
    write_fn: WriteFn,
    recheck_fn: RecheckFn,
) -> Result<Value>
where
    WriteFn: FnOnce(WritePlan) -> WriteFut,
    WriteFut: Future<Output = Result<Value>>,
    RecheckFn: FnOnce(WritePlan, Value) -> RecheckFut,
    RecheckFut: Future<Output = Result<Value>>,
{
    let stored = load_plan(home, data_root, profile, plan_id, Some(operation))?;
    let plan = confirm_plan(
        home,
        data_root,
        profile,
        plan_id,
        operation,
        &stored.payload,
    )?;
    let mut guard = PlanExecutionGuard::new(home, data_root, profile, &plan.plan_id);

    let outcome: Result<Value> = async {
        let mut result = write_fn(plan.clone()).await?;
        let write_started = result["status"] != "already_liked";
        let finalize = async {
            let readback = recheck_fn(plan.clone(), result.clone()).await?;
            if let Some(obj) = result.as_object_mut() {
                let ver = obj.entry("verification").or_insert_with(|| json!({}));
                if let Some(ver_obj) = ver.as_object_mut() {
                    ver_obj.insert("protocol_recheck".to_owned(), readback);
                }
            }
            let mut receipt = result.as_object().cloned().unwrap_or_default();
            receipt.insert("plan_id".to_owned(), json!(plan.plan_id));
            let files = write_receipt(
                home,
                data_root,
                profile,
                "video",
                operation,
                &Value::Object(receipt),
                ReceiptKind::Interaction,
            )?;
            complete_plan(
                home,
                data_root,
                profile,
                &plan.plan_id,
                TerminalPlanStatus::Sent,
                files["receipt"].as_str(),
            )?;
            if let Some(obj) = result.as_object_mut() {
                obj.insert("files".to_owned(), files);
            }
            Ok(result)
        }
        .await;
        finalize.map_err(|err: DoudouError| {
            if write_started {
                err.mark_write_started()
            } else {
                err
            }
        })
    }
    .await;

    if let Err(err) = &outcome {
        let terminal = if err.is_write_started() {
            TerminalPlanStatus::Unknown
        } else {
            TerminalPlanStatus::Failed
        };
        complete_plan(home, data_root, profile, &plan.plan_id, terminal, None).map_err(
            |save_err| {
                if err.is_write_started() {
                    save_err.mark_write_started()
                } else {
                    save_err
                }
            },
        )?;
    }
    guard.defuse();
    outcome
}

async fn submit_interaction(session: &mut ChromeSession, plan: &WritePlan) -> Result<Value> {
    let payload = &plan.payload;
    let operation = plan.operation.as_str();
    let aweme_id = payload["aweme_id"]
        .as_str()
        .filter(|id| !id.trim().is_empty())
        .ok_or_else(|| DoudouError::new("INVALID_PLAN", "Missing aweme_id in plan."))?;
    let cid = value_as_string(payload.pointer("/comment/cid"));
    if matches!(operation, "video.comment.reply" | "video.comment.like") && cid.trim().is_empty() {
        return Err(DoudouError::new(
            "INVALID_PLAN",
            "Missing comment.cid in plan.",
        ));
    }
    let text = payload["text"].as_str().unwrap_or("");
    let (path, form, target) = match operation {
        "video.comment.create" | "video.comment.reply" => {
            if text.trim().is_empty() {
                return Err(DoudouError::new(
                    "INVALID_PLAN",
                    "Missing comment text in plan.",
                ));
            }
            let reply_id = value_as_string(payload.pointer("/comment/reply_id"));
            let mut target = json!({"aweme_id": aweme_id, "text": text});
            let (root, parent) = if operation == "video.comment.reply" {
                let (root, parent) = reply_target(&cid, &reply_id);
                target["comment_id"] = json!(root);
                if let Some(parent) = parent {
                    target["reply_to_reply_id"] = json!(parent);
                }
                (Some(root), parent)
            } else {
                (None, None)
            };
            (
                web_path("comment_publish").unwrap_or("/aweme/v1/web/comment/publish/"),
                build_comment_publish_form(aweme_id, text, root, parent),
                target,
            )
        }
        "video.comment.like" => {
            if payload
                .pointer("/comment/user_digged")
                .and_then(Value::as_bool)
                .or_else(|| payload["already_liked"].as_bool())
                == Some(true)
            {
                return Ok(json!({
                    "status": "already_liked", "plan_id": plan.plan_id, "dom_operations": 0,
                    "protocol_direct": true,
                    "verification": {"passed": true, "already_liked": true, "source": "confirmed_plan"}
                }));
            }
            (
                web_path("comment_digg").unwrap_or("/aweme/v1/web/comment/digg/"),
                build_comment_digg_form(aweme_id, &cid, true),
                json!({"aweme_id": aweme_id, "comment_id": cid, "digg_type": "1"}),
            )
        }
        _ => {
            return Err(DoudouError::new(
                "INVALID_PLAN",
                "Unsupported video interaction.",
            ));
        }
    };

    session.ensure_authenticated(AuthPolicy::FailFast).await?;
    let video_url = format!("https://www.douyin.com/video/{aweme_id}");
    let on_video = |url: &str| {
        url.split(['?', '#'])
            .next()
            .is_some_and(|path| path.trim_end_matches('/') == video_url)
    };
    if !on_video(&session.ensure_page().await?.current_url().await?)
        && !on_video(&session.navigate_douyin(&video_url).await?.url)
    {
        return Err(DoudouError::new(
            "VIDEO_DETAIL_MISMATCH",
            "Navigation did not reach the confirmed video.",
        ));
    }
    let url = build_web_api_url(path, &[]);
    let csrf = session
        .fetch_csrf_token(&format!("https://www.douyin.com{path}"))
        .await?;

    // From the first POST onward a local error cannot make this plan safe to send again.
    let response = session
        .post_form_with_csrf(&url, &form, &csrf)
        .await
        .map_err(DoudouError::mark_write_started)?;
    let parsed = parse_page_write_response(
        response.body_text.as_deref().unwrap_or("").as_bytes(),
        response.status,
        operation,
    )
    .map_err(DoudouError::mark_write_started)?;
    if parsed
        .get("status_code")
        .or_else(|| parsed.get("statusCode"))
        .and_then(Value::as_i64)
        != Some(0)
    {
        return Err(DoudouError::new(
            "WRITE_RESULT_UNKNOWN",
            "The write response did not confirm business status zero.",
        )
        .mark_write_started());
    }
    let mut result = json!({
        "plan_id": plan.plan_id, "target": target, "dom_operations": 0, "protocol_direct": true,
        "verification": {"passed": true, "network_business_status": 0}
    });
    if operation == "video.comment.like" {
        result["status"] = json!("liked");
        result["verification"]["authoritative"] = json!(true);
        result["verification"]["source"] = json!("protocol_write_response");
    } else {
        let comment = response_comment(&parsed);
        let cid = value_as_string(comment.and_then(|c| c.get("cid")));
        let actual_text = comment
            .and_then(|c| c.get("text"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if cid.trim().is_empty() || !comment_text_matches(actual_text, text) {
            return Err(DoudouError::new(
                "WRITE_RESULT_UNKNOWN",
                "The write response did not contain the confirmed comment.",
            )
            .mark_write_started());
        }
        result["created_comment"] = json!({"cid": cid, "text": actual_text});
        result["status"] = json!(if operation == "video.comment.create" {
            "created"
        } else {
            "replied"
        });
    }
    Ok(result)
}

/// Execute a confirmed video interaction write plan with single-use confirmation and receipt logging.
pub async fn execute_interaction(
    session: &Arc<AsyncMutex<ChromeSession>>,
    home: &Path,
    data_root: &Path,
    profile: &str,
    operation: &str,
    params: &Value,
) -> Result<Value> {
    let plan_id = params
        .get("plan_id")
        .and_then(Value::as_str)
        .ok_or_else(|| DoudouError::new("PLAN_NOT_FOUND", "Missing plan_id."))?;
    execute_interaction_with(
        home,
        data_root,
        profile,
        operation,
        plan_id,
        |plan| async move {
            let mut session = session.lock().await;
            submit_interaction(&mut session, &plan).await
        },
        |plan, result| async move {
            stored_protocol_recheck(home, data_root, profile, operation, &plan, &result)
        },
    )
    .await
}

/// Execute a confirmed `video.comment.create` write plan.
pub async fn execute_comment(
    session: &Arc<AsyncMutex<ChromeSession>>,
    home: &Path,
    data_root: &Path,
    profile: &str,
    params: &Value,
) -> Result<Value> {
    execute_interaction(
        session,
        home,
        data_root,
        profile,
        "video.comment.create",
        params,
    )
    .await
}

/// Execute a confirmed `video.comment.reply` write plan.
pub async fn execute_reply(
    session: &Arc<AsyncMutex<ChromeSession>>,
    home: &Path,
    data_root: &Path,
    profile: &str,
    params: &Value,
) -> Result<Value> {
    execute_interaction(
        session,
        home,
        data_root,
        profile,
        "video.comment.reply",
        params,
    )
    .await
}

/// Execute a confirmed `video.comment.like` write plan.
pub async fn execute_comment_like(
    session: &Arc<AsyncMutex<ChromeSession>>,
    home: &Path,
    data_root: &Path,
    profile: &str,
    params: &Value,
) -> Result<Value> {
    execute_interaction(
        session,
        home,
        data_root,
        profile,
        "video.comment.like",
        params,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use doudou_cdp::{FakeBrowserSession, FakeCdpPage, FetchResponse};
    use doudou_core::{ProfilePaths, profile_paths};
    use doudou_storage::{PlanStatus, create_profile, video_directory};
    use tempfile::TempDir;

    struct Interaction {
        _dir: TempDir,
        paths: ProfilePaths,
        page: Arc<FakeCdpPage>,
        session: Arc<AsyncMutex<ChromeSession>>,
        plan: WritePlan,
    }

    impl Interaction {
        fn new(operation: &str, payload: Value) -> Self {
            let dir = TempDir::new().unwrap();
            let home = dir.path().join("home");
            let root = dir.path().join("data");
            create_profile(&home, &root, "work", None).unwrap();
            let paths = profile_paths(&home, &root, "work").unwrap();
            let fake = FakeBrowserSession::authenticated(paths.clone());
            let plan = create_plan(
                &home,
                &root,
                "work",
                operation,
                payload,
                DEFAULT_PLAN_TTL_SECONDS,
            )
            .unwrap();
            Self {
                _dir: dir,
                paths,
                page: Arc::clone(fake.fake_page()),
                session: Arc::new(AsyncMutex::new(fake.into_chrome_session())),
                plan,
            }
        }

        async fn execute(&self) -> Result<Value> {
            execute_interaction(
                &self.session,
                &self.paths.home,
                &self.paths.data_root,
                "work",
                &self.plan.operation,
                &json!({"plan_id":self.plan.plan_id}),
            )
            .await
        }

        fn status(&self) -> PlanStatus {
            load_plan(
                &self.paths.home,
                &self.paths.data_root,
                "work",
                &self.plan.plan_id,
                None,
            )
            .unwrap()
            .status
        }

        fn csrf(&self) {
            let mut head = response("");
            head.headers
                .insert("x-ware-csrf-token".into(), "0,test-token".into());
            self.page.push_fetch_result("/comment/", Ok(head));
        }
    }

    fn response(body: &str) -> FetchResponse {
        FetchResponse {
            status: 200,
            ok: true,
            headers: std::collections::BTreeMap::new(),
            body_text: Some(body.into()),
            body_base64: None,
        }
    }

    #[tokio::test]
    async fn confirmed_interactions_send_one_post_with_the_planned_target() {
        let text = "好 + & =";
        for (operation, status, path, reply_id) in [
            ("video.comment.create", "created", "publish", None),
            ("video.comment.reply", "replied", "publish", Some("0")),
            ("video.comment.reply", "replied", "publish", Some("root")),
            ("video.comment.like", "liked", "digg", None),
        ] {
            let run = Interaction::new(
                operation,
                json!({
                    "aweme_id":"22", "text":text, "comment":{"cid":"12","reply_id":reply_id}
                }),
            );
            let on_video = operation == "video.comment.like";
            if on_video {
                run.page
                    .set_url("https://www.douyin.com/video/22?from=search");
            }
            run.csrf();
            let created = json!({"cid":"99", "text":text});
            let body = if on_video {
                json!({"status_code":0})
            } else {
                json!({"status_code":0, "data":{"comment":created}})
            };
            run.page
                .push_fetch_result("/comment/", Ok(response(&body.to_string())));
            let result = run.execute().await.unwrap();
            assert_eq!(result["status"], status);
            assert_eq!(result["dom_operations"], 0);
            assert_eq!(result["protocol_direct"], true);
            assert_eq!(result["verification"]["passed"], true);
            assert_eq!(result["verification"]["network_business_status"], 0);
            assert_eq!(run.status(), PlanStatus::Sent);
            assert!(run.page.clicks().is_empty() && run.page.inserted_texts().is_empty());
            assert_eq!(run.page.navigations().len(), usize::from(!on_video));

            let requests = run.page.fetches();
            let [head, post] = requests.as_slice() else {
                panic!("expected one HEAD and one POST")
            };
            assert_eq!(head.method, "HEAD");
            assert_eq!(
                head.url,
                format!("https://www.douyin.com/aweme/v1/web/comment/{path}/")
            );
            assert_eq!(post.method, "POST");
            assert!(post.url.starts_with(&format!("{}?", head.url)));
            assert_eq!(post.headers["x-secsdk-csrf-token"], "test-token");
            let bytes = STANDARD
                .decode(post.body_base64.as_deref().unwrap())
                .unwrap();
            let fields = doudou_protocol::request_fields(&post.url, &bytes);
            assert_eq!(fields["aweme_id"], "22");
            if on_video {
                assert_eq!(result["verification"]["authoritative"], true);
                assert_eq!(result["verification"]["source"], "protocol_write_response");
                assert_eq!(fields["cid"], "12");
                assert_eq!(fields["digg_type"], "1");
            } else {
                assert_eq!(result["created_comment"], created);
                assert_eq!(fields["text"], text);
                let expected_root = reply_id.map(|id| if id == "0" { "12" } else { id });
                assert_eq!(fields.get("reply_id").map(String::as_str), expected_root);
                assert_eq!(
                    fields.get("reply_to_reply_id").map(String::as_str),
                    (reply_id == Some("root")).then_some("12")
                );
            }
            assert!(run.execute().await.is_err());
            assert_eq!(run.page.fetches().len(), 2);
        }
    }

    #[tokio::test]
    async fn invalid_plans_and_already_liked_do_not_send() {
        for (operation, payload) in [
            ("video.comment.create", json!({"text":"x"})),
            ("video.comment.create", json!({"aweme_id":"22","text":" "})),
            ("video.comment.reply", json!({"aweme_id":"22","text":"x"})),
            ("video.comment.like", json!({"aweme_id":"22"})),
        ] {
            let run = Interaction::new(operation, payload);
            let error = run.execute().await.unwrap_err();
            assert!(!error.is_write_started());
            assert_eq!(error.code, "INVALID_PLAN");
            assert_eq!(run.status(), PlanStatus::Failed);
            assert_eq!(run.page.fetches(), []);
        }
        let run = Interaction::new(
            "video.comment.like",
            json!({"aweme_id":"22","comment":{"cid":"12","user_digged":true}}),
        );
        assert_eq!(run.execute().await.unwrap()["status"], "already_liked");
        assert_eq!(run.status(), PlanStatus::Sent);
        assert_eq!(run.page.fetches(), []);
    }

    #[tokio::test]
    async fn failed_csrf_handshake_fails_the_plan_before_post() {
        for (outcome, code) in [
            (
                Err(DoudouError::new("CDP_ERROR", "connection closed")),
                "CDP_ERROR",
            ),
            (Ok(response("")), "CSRF_TOKEN_UNAVAILABLE"),
        ] {
            let run = Interaction::new("video.comment.create", json!({"aweme_id":"22","text":"x"}));
            run.page.push_fetch_result("/comment/", outcome);
            let err = run.execute().await.unwrap_err();
            assert_eq!(err.code, code);
            assert!(!err.is_write_started());
            assert_eq!(run.status(), PlanStatus::Failed);
            let requests = run.page.fetches();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].method, "HEAD");
        }
    }

    #[tokio::test]
    async fn post_send_errors_leave_a_single_use_unknown_plan() {
        for (outcome, code) in [
            (
                Err(DoudouError::new("CDP_ERROR", "transport failed")),
                "WRITE_RESULT_UNKNOWN",
            ),
            (Ok(response("")), "WRITE_RESULT_UNKNOWN"),
            (Ok(response("<html>")), "WRITE_RESULT_UNKNOWN"),
            (
                Ok(response(r#"{"decision":"KICK"}"#)),
                "WRITE_VERIFICATION_REQUIRED",
            ),
            (
                Ok(response(
                    r#"{"status_code":0,"comment":{"cid":"12","text":"wrong"}}"#,
                )),
                "WRITE_RESULT_UNKNOWN",
            ),
        ] {
            let run = Interaction::new("video.comment.create", json!({"aweme_id":"22","text":"x"}));
            run.csrf();
            run.page.push_fetch_result("/comment/", outcome);
            let err = run.execute().await.unwrap_err();
            assert_eq!(err.code, code);
            assert!(err.is_write_started());
            assert_eq!(run.status(), PlanStatus::Unknown);
            assert!(run.execute().await.is_err());
            assert_eq!(run.page.fetches().len(), 2);
        }
    }

    #[tokio::test]
    async fn post_send_storage_failures_leave_an_unknown_plan() {
        for fail_receipt in [false, true] {
            let run = Interaction::new(
                "video.comment.like",
                json!({"aweme_id":"22","comment":{"cid":"12"}}),
            );
            if fail_receipt {
                std::fs::create_dir_all(&run.paths.interactions).unwrap();
                std::fs::write(run.paths.interactions.join("video"), b"occupied").unwrap();
            } else {
                let dir =
                    video_directory(&run.paths.home, &run.paths.data_root, "work", "22").unwrap();
                std::fs::create_dir_all(&dir).unwrap();
                std::fs::write(dir.join("comments.jsonl"), b"{}\n").unwrap();
            }
            run.csrf();
            run.page
                .push_fetch_result("/comment/", Ok(response(r#"{"status_code":0}"#)));
            let err = run.execute().await.unwrap_err();
            assert_eq!(
                err.code,
                if fail_receipt {
                    "IO_ERROR"
                } else {
                    "INVALID_COMMENT_RECORD"
                }
            );
            assert!(err.is_write_started());
            assert_eq!(run.status(), PlanStatus::Unknown);
            assert_eq!(run.page.fetches().len(), 2);
        }
    }

    #[test]
    fn verify_interaction_readback_handles_nested_comment_replies() {
        let payload = json!({
            "aweme_id": "v-1",
            "text": "我也觉得",
            "comment": {
                "cid": "reply-b",
                "reply_id": "root-a",
                "reply_to_reply_id": null,
                "text": "不错",
            },
        });
        let result = json!({
            "created_comment": {
                "cid": "reply-c",
                "text": "我也觉得",
            },
        });
        let comments = vec![json!({
            "cid": "reply-c",
            "reply_id": "root-a",
            "reply_to_reply_id": "reply-b",
            "text": "我也觉得",
        })];
        let ok = verify_interaction_readback("video.comment.reply", &payload, &result, &comments);
        assert_eq!(ok["passed"], true);
        assert_eq!(ok["root_comment_id"], "root-a");
        assert_eq!(ok["reply_to_reply_id"], "reply-b");
        assert_eq!(ok["root_match"], true);
        assert_eq!(ok["reply_to_reply_match"], true);

        let wrong_parent = vec![json!({
            "cid": "reply-c",
            "reply_id": "root-a",
            "reply_to_reply_id": "reply-other",
            "text": "我也觉得",
        })];
        let bad =
            verify_interaction_readback("video.comment.reply", &payload, &result, &wrong_parent);
        assert_eq!(bad["passed"], false);
        assert_eq!(bad["reply_to_reply_match"], false);
    }
}
