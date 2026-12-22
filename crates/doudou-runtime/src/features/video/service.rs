//! Video feature services: identity lookup, user videos, video/comment collection,
//! and confirmed comment create / reply / like writes with read-back verification.

use std::fs::File;
use std::future::Future;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use doudou_cdp::{AuthPolicy, ChromeSession, FetchRequest};
use doudou_core::{DoudouError, IdentityCache, Result, absolutize_path, io::sha256_file};
use doudou_protocol::{
    CommentImageAttachment, PageWriteResponseContext, VodUploadEndpoints,
    build_comment_delete_form, build_comment_digg_form, build_comment_publish_form_with_image,
    build_video_collect_form, build_video_digg_form, build_web_api_url, detect_image,
    parse_comment_upload_auth, parse_page_write_response_with_context, response_comment,
    upload_image_to_imagex, web_path,
};
use doudou_storage::{
    DEFAULT_PLAN_TTL_SECONDS, ReceiptKind, TerminalPlanStatus, WritePlan, complete_plan,
    confirm_plan, create_plan, load_plan, read_video_comments, write_receipt,
};
use regex::Regex;
use serde_json::{Map, Value, json};
use tokio::sync::Mutex as AsyncMutex;
use url::Url;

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

fn comment_text_matches_with_image(actual: &str, planned: &str, has_image: bool) -> bool {
    if has_image && planned.trim().is_empty() {
        actual.trim().is_empty() || actual.trim() == "[图片]"
    } else {
        comment_text_matches(actual, planned)
    }
}

fn fingerprint_comment_image(path: &Path, check_magic: bool) -> Result<Value> {
    const MAX_COMMENT_IMAGE_BYTES: u64 = 20 * 1024 * 1024;
    let missing = || {
        DoudouError::new(
            "IMAGE_NOT_FOUND",
            format!(
                "Expected a readable regular image file at {}",
                path.display()
            ),
        )
    };
    let metadata = path.metadata().map_err(|_| missing())?;
    if !metadata.is_file() {
        return Err(missing());
    }
    if check_magic {
        if metadata.len() == 0 {
            return Err(missing());
        }
        if metadata.len() > MAX_COMMENT_IMAGE_BYTES {
            return Err(DoudouError::new(
                "IMAGE_TOO_LARGE",
                format!(
                    "Comment image exceeds 20 MiB ({} bytes > {} bytes).",
                    metadata.len(),
                    MAX_COMMENT_IMAGE_BYTES
                ),
            )
            .with_details(json!({
                "size_bytes": metadata.len(),
                "max_bytes": MAX_COMMENT_IMAGE_BYTES,
            })));
        }
    } else if metadata.len() == 0 || metadata.len() > MAX_COMMENT_IMAGE_BYTES {
        return Ok(json!({
            "sha256": "",
            "size_bytes": metadata.len(),
        }));
    }
    let format = if check_magic {
        let mut header = [0u8; 32];
        let n = File::open(path)
            .and_then(|mut f| f.read(&mut header))
            .map_err(|_| missing())?;
        let (ext, _) = detect_image(&header[..n])?;
        Some(ext.to_owned())
    } else {
        None
    };
    let sha256 = sha256_file(path).map_err(|_| missing())?;
    let mut out = json!({
        "sha256": sha256,
        "size_bytes": metadata.len(),
    });
    if let Some(ext) = format {
        out["format"] = json!(ext);
    }
    Ok(out)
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
    let has_image = payload
        .get("image_path")
        .or_else(|| payload.get("image"))
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
        || payload
            .get("image_fingerprint")
            .is_some_and(Value::is_object)
        || result
            .pointer("/created_comment/image_uri")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
    let text_match = matches.first().is_some_and(|m| {
        m.get("text")
            .and_then(Value::as_str)
            .is_some_and(|actual| comment_text_matches_with_image(actual, expected_text, has_image))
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
    if matches!(
        operation,
        "video.comment.delete" | "video.digg" | "video.favorite"
    ) {
        return Ok(json!({
            "passed": true,
            "authoritative": true,
            "source": "protocol_write_response",
            "operation": operation,
        }));
    }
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

/// Create a confirmation-required write plan for a video comment create, reply, like, delete, digg, or favorite.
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
    let requires_sec_uid = matches!(
        operation,
        "video.comment.create" | "video.comment.reply" | "video.comment.like"
    );
    let Some(aweme_id) = aweme_id else {
        return Err(DoudouError::new(
            "VIDEO_TARGET_REQUIRED",
            "A target aweme_id is required.",
        ));
    };
    if requires_sec_uid && sec_uid.is_none() {
        return Err(DoudouError::new(
            "VIDEO_TARGET_REQUIRED",
            "A resolved sec_uid and aweme_id are required.",
        ));
    }

    let raw_image = payload
        .get("image_path")
        .or_else(|| payload.get("image"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let mut final_payload = payload.clone();
    if let Some(obj) = final_payload.as_object_mut() {
        obj.insert("aweme_id".to_owned(), json!(aweme_id));
        if let Some(sec_uid) = sec_uid {
            obj.insert("sec_uid".to_owned(), json!(sec_uid));
        }
    }

    if matches!(operation, "video.comment.create" | "video.comment.reply") {
        let has_text = payload
            .get("text")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        if let Some(img_str) = raw_image {
            let abs = absolutize_path(&doudou_core::expand_tilde(Path::new(img_str)));
            let fp = fingerprint_comment_image(&abs, true)?;
            if let Some(obj) = final_payload.as_object_mut() {
                obj.insert("image_path".to_owned(), json!(abs.display().to_string()));
                obj.insert("image_fingerprint".to_owned(), fp);
            }
        } else if !has_text {
            return Err(DoudouError::new(
                "COMMENT_TEXT_REQUIRED",
                "A non-empty comment text or --image path is required.",
            ));
        }
    }

    if operation == "video.comment.delete" {
        let comment_id = value_as_string(
            payload
                .pointer("/comment/cid")
                .or_else(|| payload.get("comment_id")),
        )
        .trim()
        .to_owned();
        if comment_id.is_empty() {
            return Err(DoudouError::new(
                "COMMENT_TARGET_NOT_FOUND",
                "A non-empty --comment-id is required to delete a comment.",
            ));
        }
        if let Some(obj) = final_payload.as_object_mut() {
            obj.insert("comment".to_owned(), json!({ "cid": comment_id }));
            let block = obj.get("block").and_then(Value::as_bool).unwrap_or(false);
            obj.insert("block".to_owned(), json!(block));
        }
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
        let known_business_failure = matches!(
            err.code.as_str(),
            "VIDEO_WRITE_FAILED" | "CREATOR_AUTH_UNAVAILABLE" | "CREATOR_COMMENTS_FAILED"
        ) && err
            .details
            .as_ref()
            .and_then(|d| d.get("result_known"))
            .and_then(Value::as_bool)
            == Some(true);
        let terminal = if err.is_write_started() && !known_business_failure {
            TerminalPlanStatus::Unknown
        } else {
            TerminalPlanStatus::Failed
        };
        complete_plan(home, data_root, profile, &plan.plan_id, terminal, None).map_err(
            |save_err| {
                if err.is_write_started() && !known_business_failure {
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

/// Plan deleting a video comment (`video.comment.delete`).
pub fn plan_comment_delete(
    home: &Path,
    data_root: &Path,
    profile: &str,
    payload: &Value,
) -> Result<Value> {
    preview_interaction(home, data_root, profile, "video.comment.delete", payload)
}

/// Plan liking or unliking a video (`video.digg`).
pub fn plan_video_digg(
    home: &Path,
    data_root: &Path,
    profile: &str,
    payload: &Value,
) -> Result<Value> {
    preview_interaction(home, data_root, profile, "video.digg", payload)
}

/// Plan collecting or unfavoriting a video (`video.favorite`).
pub fn plan_video_favorite(
    home: &Path,
    data_root: &Path,
    profile: &str,
    payload: &Value,
) -> Result<Value> {
    preview_interaction(home, data_root, profile, "video.favorite", payload)
}

async fn upload_comment_image(
    session: &mut ChromeSession,
    image_path: &Path,
    detected_format: &str,
    endpoints_override: Option<&VodUploadEndpoints>,
) -> Result<CommentImageAttachment> {
    let auth_path = web_path("comment_upload_auth").unwrap_or("/aweme/v1/web/comment/upload/auth/");
    let auth_url = build_web_api_url(auth_path, &[("content_type", "0")]);
    let auth_resp = session
        .page_fetch(&FetchRequest::get_text(&auth_url))
        .await?;
    let auth_json: Value = auth_resp
        .body_text
        .as_deref()
        .filter(|_| auth_resp.ok)
        .and_then(|s| serde_json::from_str(s).ok())
        .ok_or_else(|| {
            DoudouError::new(
                "UPLOAD_FAILED",
                "Failed to fetch comment image upload credentials.",
            )
        })?;
    let auth = parse_comment_upload_auth(&auth_json)?;

    // Best-effort lookup of signed-in user ID for ImageX X-Storage-U header.
    let uid = {
        let user_url = build_web_api_url(
            web_path("user_info").unwrap_or("/aweme/v1/web/im/user/info/"),
            &[],
        );
        session
            .page_fetch(&FetchRequest::get_text(&user_url))
            .await
            .ok()
            .and_then(|r| r.body_text)
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .and_then(|v| {
                ["/uid", "/user/uid", "/data/uid", "/data/user/uid"]
                    .iter()
                    .find_map(|p| v.pointer(p).and_then(doudou_protocol::creator_id))
            })
            .unwrap_or_default()
    };

    let endpoints = if let Some(custom) = endpoints_override {
        VodUploadEndpoints {
            vod_base: custom.vod_base.clone(),
            imagex_base: custom.imagex_base.clone(),
            region: custom.region.clone(),
            app_id: "6383".into(),
            space_name: custom.space_name.clone(),
            image_service_id: auth.service_id.clone(),
            tos_scheme_override: custom.tos_scheme_override.clone(),
        }
    } else {
        let imagex_base = if auth.upload_domain.starts_with("http://")
            || auth.upload_domain.starts_with("https://")
        {
            auth.upload_domain.clone()
        } else {
            format!("https://{}", auth.upload_domain)
        };
        VodUploadEndpoints {
            imagex_base,
            app_id: "6383".into(),
            image_service_id: auth.service_id.clone(),
            ..Default::default()
        }
    };

    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(std::time::Duration::from_secs(15))
        .timeout(std::time::Duration::from_secs(60))
        .build()
        .map_err(|_| DoudouError::new("UPLOAD_FAILED", "Cannot initialize upload client."))?;
    let committed =
        upload_image_to_imagex(&client, &endpoints, &auth.sts, &uid, image_path).await?;
    let format = committed
        .format
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| {
            if detected_format == "jpg" {
                "jpeg".to_owned()
            } else {
                detected_format.to_owned()
            }
        });
    Ok(CommentImageAttachment {
        uri: committed.uri,
        width: committed.width.unwrap_or(0),
        height: committed.height.unwrap_or(0),
        format,
    })
}

/// Read-only Creator Studio ownership probe: returns the signed-in creator's `sec_uid`
/// when the active page is on `https://creator.douyin.com/` and `creator_user_info` succeeds.
async fn creator_session_sec_uid(session: &mut ChromeSession) -> Option<String> {
    let path = web_path("creator_user_info").unwrap_or("/web/api/media/user/info/");
    let url = format!("https://creator.douyin.com{path}?device_platform=web");
    let resp = session
        .page_fetch(&FetchRequest::get_text(&url))
        .await
        .ok()?;
    let body = resp.body_text.filter(|_| resp.ok)?;
    let parsed: Value = serde_json::from_str(&body).ok()?;
    let status_code = parsed
        .get("status_code")
        .or_else(|| parsed.get("statusCode"))
        .and_then(Value::as_i64);
    if status_code.is_some_and(|code| code != 0) {
        return None;
    }
    [
        "/sec_uid",
        "/user/sec_uid",
        "/data/sec_uid",
        "/data/user/sec_uid",
        "/user_info/sec_uid",
        "/user_profile/sec_uid",
    ]
    .iter()
    .find_map(|ptr| {
        parsed
            .pointer(ptr)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    })
}

fn finalize_comment_write_result(
    plan_id: &str,
    operation: &str,
    target: &Value,
    text: &str,
    uploaded_image: Option<&CommentImageAttachment>,
    parsed: &Map<String, Value>,
    write_origin: &str,
) -> Result<Value> {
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
        "plan_id": plan_id,
        "target": target,
        "dom_operations": 0,
        "protocol_direct": true,
        "write_origin": write_origin,
        "verification": {"passed": true, "network_business_status": 0}
    });
    if operation == "video.comment.like" {
        result["status"] = json!("liked");
        result["verification"]["authoritative"] = json!(true);
        result["verification"]["source"] = json!("protocol_write_response");
        return Ok(result);
    }
    let comment = response_comment(parsed);
    let cid = value_as_string(comment.and_then(|c| c.get("cid")));
    let actual_text = comment
        .and_then(|c| c.get("text"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if cid.trim().is_empty()
        || !comment_text_matches_with_image(actual_text, text, uploaded_image.is_some())
    {
        return Err(DoudouError::new(
            "WRITE_RESULT_UNKNOWN",
            "The write response did not contain the confirmed comment.",
        )
        .mark_write_started());
    }
    let mut created = json!({"cid": cid, "text": actual_text});
    if let Some(img) = uploaded_image {
        created["image_uri"] = json!(img.uri);
        created["image_width"] = json!(img.width);
        created["image_height"] = json!(img.height);
        created["image_format"] = json!(img.format);
    }
    result["created_comment"] = created;
    result["status"] = json!(if operation == "video.comment.create" {
        "created"
    } else {
        "replied"
    });
    Ok(result)
}

fn mark_started_unless_known_rejection(err: DoudouError) -> DoudouError {
    let known = err
        .details
        .as_ref()
        .and_then(|d| d.get("result_known"))
        .and_then(Value::as_bool)
        == Some(true);
    if known { err } else { err.mark_write_started() }
}

async fn submit_creator_comment_interaction(
    session: &mut ChromeSession,
    plan: &WritePlan,
    aweme_id: &str,
    cid: &str,
    text: &str,
) -> Result<Value> {
    let operation = plan.operation.as_str();
    session.ensure_web_write_ready().await?;

    let (path, mut query_pairs, body, target) = match operation {
        "video.comment.create" | "video.comment.reply" => {
            let reply_id = value_as_string(plan.payload.pointer("/comment/reply_id"));
            let mut target = json!({"aweme_id": aweme_id, "text": text});
            let (root, parent) = if operation == "video.comment.reply" {
                let (root, parent) = reply_target(cid, &reply_id);
                target["comment_id"] = json!(root);
                if let Some(parent) = parent {
                    target["reply_to_reply_id"] = json!(parent);
                }
                (Some(root), parent)
            } else {
                (None, None)
            };
            let mut query = vec![
                ("aweme_id".to_owned(), aweme_id.to_owned()),
                ("text".to_owned(), text.to_owned()),
                ("channel_id".to_owned(), "618".to_owned()),
            ];
            let mut body_obj = Map::new();
            body_obj.insert("aweme_id".to_owned(), json!(aweme_id));
            body_obj.insert("text".to_owned(), json!(text));
            body_obj.insert("channel_id".to_owned(), json!(618));
            if let Some(root_id) = root {
                query.push(("reply_id".to_owned(), root_id.to_owned()));
                body_obj.insert("reply_id".to_owned(), json!(root_id));
            }
            if let Some(parent_id) = parent {
                query.push(("reply_to_reply_id".to_owned(), parent_id.to_owned()));
                body_obj.insert("reply_to_reply_id".to_owned(), json!(parent_id));
            }
            (
                web_path("creator_comment_publish")
                    .unwrap_or("/aweme/janus/creator/comment/aweme/v1/comment/publish/"),
                query,
                Value::Object(body_obj).to_string(),
                target,
            )
        }
        "video.comment.like" => {
            let query = vec![
                ("cid".to_owned(), cid.to_owned()),
                ("aweme_id".to_owned(), aweme_id.to_owned()),
                ("digg_type".to_owned(), "1".to_owned()),
                ("channel_id".to_owned(), "618".to_owned()),
            ];
            let body = json!({
                "cid": cid,
                "aweme_id": aweme_id,
                "digg_type": 1,
                "channel_id": 618,
            })
            .to_string();
            (
                web_path("creator_comment_digg")
                    .unwrap_or("/aweme/janus/creator/comment/aweme/v1/web/comment/digg/"),
                query,
                body,
                json!({"aweme_id": aweme_id, "comment_id": cid, "digg_type": "1"}),
            )
        }
        _ => {
            return Err(DoudouError::new(
                "INVALID_PLAN",
                "Unsupported Creator Studio comment interaction.",
            ));
        }
    };

    query_pairs.push(("aid".to_owned(), "2906".to_owned()));
    query_pairs.push(("device_platform".to_owned(), "webapp".to_owned()));
    let mut url =
        Url::parse(&format!("https://creator.douyin.com{path}")).expect("valid creator url");
    {
        let mut ser = url.query_pairs_mut();
        for (k, v) in &query_pairs {
            ser.append_pair(k, v);
        }
    }

    // Irreversible once-only POST on Creator Studio: never fall back to main site after dispatch.
    let response = session
        .post_json_once(url.as_str(), &body)
        .await
        .map_err(DoudouError::mark_write_started)?;
    let parsed = parse_page_write_response_with_context(
        response.body_text.as_deref().unwrap_or("").as_bytes(),
        response.status,
        operation,
        PageWriteResponseContext {
            endpoint_path: Some(path),
            response_headers: Some(&response.headers),
        },
    )
    .map_err(mark_started_unless_known_rejection)?;

    finalize_comment_write_result(
        &plan.plan_id,
        operation,
        &target,
        text,
        None,
        &parsed,
        "creator_studio",
    )
}

struct WebInteractionSpec<'a> {
    path: &'a str,
    extra_query: &'a [(&'a str, &'a str)],
    form: Vec<(String, String)>,
    target: Value,
}

async fn submit_interaction(
    session: &mut ChromeSession,
    creator_session: Option<&Arc<AsyncMutex<ChromeSession>>>,
    plan: &WritePlan,
    endpoints_override: Option<&VodUploadEndpoints>,
) -> Result<Value> {
    let payload = &plan.payload;
    let operation = plan.operation.as_str();
    let aweme_id = payload["aweme_id"]
        .as_str()
        .filter(|id| !id.trim().is_empty())
        .ok_or_else(|| DoudouError::new("INVALID_PLAN", "Missing aweme_id in plan."))?;
    let cid = value_as_string(payload.pointer("/comment/cid"));
    if matches!(
        operation,
        "video.comment.reply" | "video.comment.like" | "video.comment.delete"
    ) && cid.trim().is_empty()
    {
        return Err(DoudouError::new(
            "INVALID_PLAN",
            "Missing comment.cid in plan.",
        ));
    }
    let text = payload["text"].as_str().unwrap_or("");
    let image_path = payload["image_path"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let image_format_hint = payload
        .pointer("/image_fingerprint/format")
        .and_then(Value::as_str)
        .unwrap_or("png")
        .to_owned();

    // Verify image fingerprint before starting any network write.
    if let Some(path) = image_path.as_deref() {
        let current_fp = fingerprint_comment_image(path, false)?;
        let expected_sha = payload.pointer("/image_fingerprint/sha256");
        let expected_size = payload.pointer("/image_fingerprint/size_bytes");
        if expected_sha != Some(&current_fp["sha256"])
            || expected_size != Some(&current_fp["size_bytes"])
        {
            return Err(DoudouError::new(
                "PLAN_DRIFTED",
                "Comment image changed after preview. Create a new plan.",
            ));
        }
    }

    // Handle Creator Studio comment delete+block separately (lives on creator.douyin.com).
    if operation == "video.comment.delete" && payload["block"].as_bool() == Some(true) {
        let path = web_path("creator_comment_multi_delete")
            .unwrap_or("/aweme/janus/creator/comment/aweme/v1/web/comment/multi_delete/");
        session
            .ensure_origin(
                "https://creator.douyin.com/",
                "https://creator.douyin.com/creator-micro/interactive/comment",
            )
            .await?;
        session.ensure_web_write_ready().await?;
        let base_url = format!("https://creator.douyin.com{path}");
        let csrf = session.fetch_csrf_token(&base_url).await?;
        let mut post_url = Url::parse(&base_url).expect("valid creator url");
        post_url.query_pairs_mut().extend_pairs([
            ("cids", cid.as_str()),
            ("need_block", "true"),
            ("channel_id", "618"),
            ("aid", "2906"),
            ("device_platform", "webapp"),
        ]);
        let body = json!({ "cids": cid, "need_block": true }).to_string();
        let response = session
            .post_json_with_csrf(post_url.as_str(), &body, &csrf)
            .await
            .map_err(DoudouError::mark_write_started)?;
        let parsed = parse_page_write_response_with_context(
            response.body_text.as_deref().unwrap_or("").as_bytes(),
            response.status,
            operation,
            PageWriteResponseContext {
                endpoint_path: Some(path),
                response_headers: Some(&response.headers),
            },
        )
        .map_err(mark_started_unless_known_rejection)?;
        if parsed
            .get("status_code")
            .or_else(|| parsed.get("statusCode"))
            .and_then(Value::as_i64)
            != Some(0)
        {
            return Err(DoudouError::new(
                "WRITE_RESULT_UNKNOWN",
                "The delete+block response did not confirm business status zero.",
            )
            .mark_write_started());
        }
        if let Some(results) = parsed.get("delete_result").and_then(Value::as_array)
            && !results.is_empty()
            && !results.iter().any(|entry| {
                entry
                    .get("result")
                    .is_some_and(doudou_protocol::creator_bool)
            })
        {
            return Err(DoudouError::new(
                "VIDEO_WRITE_FAILED",
                "Creator Studio reported that comment deletion did not succeed.",
            )
            .with_details(json!({
                "comment_id": cid,
                "delete_result": results,
                "result_known": true,
            })));
        }
        return Ok(json!({
            "status": "deleted",
            "blocked": true,
            "plan_id": plan.plan_id,
            "target": { "aweme_id": aweme_id, "comment_id": cid, "block": true },
            "dom_operations": 0,
            "protocol_direct": true,
            "write_origin": "creator_studio",
            "verification": {
                "passed": true,
                "network_business_status": 0,
                "authoritative": true,
                "source": "protocol_write_response"
            }
        }));
    }

    if operation == "video.comment.like"
        && payload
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

    if matches!(operation, "video.comment.create" | "video.comment.reply")
        && text.trim().is_empty()
        && image_path.is_none()
    {
        return Err(DoudouError::new(
            "INVALID_PLAN",
            "Missing comment text or image_path in plan.",
        ));
    }

    // Fast creator-owned comment write path: when Creator Studio tab is already open (or the
    // active single-page session is on `creator.douyin.com`) and owns the target `sec_uid`
    // (verified read-only via `creator_user_info`), submit text comment create/reply/like
    // directly through Creator Studio's Janus API without touching `www.douyin.com`.
    if matches!(
        operation,
        "video.comment.create" | "video.comment.reply" | "video.comment.like"
    ) && image_path.is_none()
    {
        let plan_sec_uid = payload["sec_uid"].as_str().unwrap_or("").trim();
        if !plan_sec_uid.is_empty() {
            if session
                .ensure_page()
                .await?
                .current_url()
                .await?
                .starts_with("https://creator.douyin.com/")
                && creator_session_sec_uid(session)
                    .await
                    .is_some_and(|creator_uid| creator_uid == plan_sec_uid)
            {
                return submit_creator_comment_interaction(session, plan, aweme_id, &cid, text)
                    .await;
            }
            if session.domain() != doudou_cdp::TabDomain::Creator
                && let Some(creator_mutex) = creator_session
                && session.has_open_tab(doudou_cdp::TabDomain::Creator)
            {
                let mut creator_sess = creator_mutex.lock().await;
                if creator_sess
                    .ensure_page()
                    .await?
                    .current_url()
                    .await?
                    .starts_with("https://creator.douyin.com/")
                    && creator_session_sec_uid(&mut creator_sess)
                        .await
                        .is_some_and(|creator_uid| creator_uid == plan_sec_uid)
                {
                    return submit_creator_comment_interaction(
                        &mut creator_sess,
                        plan,
                        aweme_id,
                        &cid,
                        text,
                    )
                    .await;
                }
            }
        }
    }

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
    session.ensure_web_write_ready().await?;

    let uploaded_image = if let Some(path) = image_path.as_deref() {
        Some(upload_comment_image(session, path, &image_format_hint, endpoints_override).await?)
    } else {
        None
    };

    let spec = match operation {
        "video.comment.create" | "video.comment.reply" => {
            let reply_id = value_as_string(payload.pointer("/comment/reply_id"));
            let mut target = json!({"aweme_id": aweme_id, "text": text});
            if let Some(img) = &uploaded_image {
                target["image_uri"] = json!(img.uri);
            }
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
            WebInteractionSpec {
                path: web_path("comment_publish").unwrap_or("/aweme/v1/web/comment/publish"),
                extra_query: &[("app_name", "aweme"), ("update_version_code", "170400")],
                form: build_comment_publish_form_with_image(
                    aweme_id,
                    text,
                    root,
                    parent,
                    uploaded_image.as_ref(),
                ),
                target,
            }
        }
        "video.comment.like" => WebInteractionSpec {
            path: web_path("comment_digg").unwrap_or("/aweme/v1/web/comment/digg"),
            extra_query: &[("app_name", "aweme"), ("update_version_code", "170400")],
            form: build_comment_digg_form(aweme_id, &cid, true),
            target: json!({"aweme_id": aweme_id, "comment_id": cid, "digg_type": "1"}),
        },
        "video.comment.delete" => WebInteractionSpec {
            path: web_path("comment_delete").unwrap_or("/aweme/v1/web/comment/delete"),
            extra_query: &[("app_name", "aweme"), ("update_version_code", "170400")],
            form: build_comment_delete_form(&cid),
            target: json!({"aweme_id": aweme_id, "comment_id": cid, "block": false}),
        },
        "video.digg" => {
            let like = payload["like"].as_bool().unwrap_or(true);
            WebInteractionSpec {
                path: web_path("video_digg").unwrap_or("/aweme/v1/web/commit/item/digg"),
                extra_query: &[],
                form: build_video_digg_form(aweme_id, like),
                target: json!({"aweme_id": aweme_id, "like": like}),
            }
        }
        "video.favorite" => {
            let collect = payload["collect"].as_bool().unwrap_or(true);
            WebInteractionSpec {
                path: web_path("video_collect").unwrap_or("/aweme/v1/web/aweme/collect/"),
                extra_query: &[],
                form: build_video_collect_form(aweme_id, collect),
                target: json!({"aweme_id": aweme_id, "collect": collect}),
            }
        }
        _ => {
            return Err(DoudouError::new(
                "INVALID_PLAN",
                "Unsupported video interaction.",
            ));
        }
    };
    let WebInteractionSpec {
        path,
        extra_query,
        form,
        target,
    } = spec;

    let url = build_web_api_url(path, extra_query);
    let csrf = session
        .fetch_csrf_token(&format!("https://www.douyin.com{path}"))
        .await?;

    // From the first POST onward a local error cannot make this plan safe to send again.
    let response = session
        .post_form_with_csrf(&url, &form, &csrf)
        .await
        .map_err(DoudouError::mark_write_started)?;
    let parsed = parse_page_write_response_with_context(
        response.body_text.as_deref().unwrap_or("").as_bytes(),
        response.status,
        operation,
        PageWriteResponseContext {
            endpoint_path: Some(path),
            response_headers: Some(&response.headers),
        },
    )
    .map_err(mark_started_unless_known_rejection)?;
    if matches!(
        operation,
        "video.comment.create" | "video.comment.reply" | "video.comment.like"
    ) {
        return finalize_comment_write_result(
            &plan.plan_id,
            operation,
            &target,
            text,
            uploaded_image.as_ref(),
            &parsed,
            "www",
        );
    }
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
        "write_origin": "www",
        "verification": {"passed": true, "network_business_status": 0}
    });
    match operation {
        "video.comment.delete" => {
            result["status"] = json!("deleted");
            result["blocked"] = json!(false);
            result["verification"]["authoritative"] = json!(true);
            result["verification"]["source"] = json!("protocol_write_response");
        }
        "video.digg" => {
            let like = payload["like"].as_bool().unwrap_or(true);
            result["status"] = json!(if like { "digged" } else { "undigged" });
            result["verification"]["authoritative"] = json!(true);
            result["verification"]["source"] = json!("protocol_write_response");
        }
        "video.favorite" => {
            let collect = payload["collect"].as_bool().unwrap_or(true);
            result["status"] = json!(if collect { "favorited" } else { "unfavorited" });
            result["verification"]["authoritative"] = json!(true);
            result["verification"]["source"] = json!("protocol_write_response");
        }
        _ => unreachable!("comment create/reply/like finalized above"),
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
    execute_interaction_with_creator(session, None, home, data_root, profile, operation, params)
        .await
}

/// Execute a confirmed video interaction write plan with an optional pre-locked `Creator` tab
/// session handle (supplied only when `BrokerState` acquired `creator_lock`).
pub async fn execute_interaction_with_creator(
    session: &Arc<AsyncMutex<ChromeSession>>,
    creator_session: Option<&Arc<AsyncMutex<ChromeSession>>>,
    home: &Path,
    data_root: &Path,
    profile: &str,
    operation: &str,
    params: &Value,
) -> Result<Value> {
    execute_interaction_inner(
        session,
        creator_session,
        home,
        data_root,
        profile,
        operation,
        params,
        None,
    )
    .await
}

/// Execute a confirmed video interaction write plan with optional custom `ImageX` upload endpoints.
pub async fn execute_interaction_with_endpoints(
    session: &Arc<AsyncMutex<ChromeSession>>,
    home: &Path,
    data_root: &Path,
    profile: &str,
    operation: &str,
    params: &Value,
    endpoints_override: Option<&VodUploadEndpoints>,
) -> Result<Value> {
    execute_interaction_inner(
        session,
        None,
        home,
        data_root,
        profile,
        operation,
        params,
        endpoints_override,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn execute_interaction_inner(
    session: &Arc<AsyncMutex<ChromeSession>>,
    creator_session: Option<&Arc<AsyncMutex<ChromeSession>>>,
    home: &Path,
    data_root: &Path,
    profile: &str,
    operation: &str,
    params: &Value,
    endpoints_override: Option<&VodUploadEndpoints>,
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
            submit_interaction(&mut session, creator_session, &plan, endpoints_override).await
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
                format!("https://www.douyin.com/aweme/v1/web/comment/{path}")
            );
            assert_eq!(post.method, "POST");
            assert!(post.url.starts_with(&format!("{}?", head.url)));
            assert_eq!(post.headers["x-secsdk-csrf-token"], "test-token");
            let bytes = STANDARD
                .decode(post.body_base64.as_deref().unwrap())
                .unwrap();
            let fields = doudou_protocol::request_fields(&post.url, &bytes);
            assert_eq!(fields["aweme_id"], "22");
            assert_eq!(fields["app_name"], "aweme");
            assert_eq!(fields["update_version_code"], "170400");
            if on_video {
                assert_eq!(result["verification"]["authoritative"], true);
                assert_eq!(result["verification"]["source"], "protocol_write_response");
                assert_eq!(fields["cid"], "12");
                assert_eq!(fields["digg_type"], "1");
            } else {
                assert_eq!(result["created_comment"], created);
                assert_eq!(fields["text"], text);
                assert_eq!(fields["text_extra"], "[]");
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

    #[tokio::test]
    async fn comment_with_image_uploads_via_imagex_and_detects_plan_drift() {
        use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};

        let dir = TempDir::new().unwrap();
        let home = dir.path().join("home");
        let root = dir.path().join("data");
        create_profile(&home, &root, "work", None).unwrap();
        let img_path = dir.path().join("talent.png");
        std::fs::write(&img_path, b"\x89PNG\r\n\x1a\nfake-png-content").unwrap();

        // 1. Pure-image comment preview succeeds without text and fingerprints the image
        let planned = plan_comment(
            &home,
            &root,
            "work",
            &json!({
                "sec_uid": "MS4w_test",
                "aweme_id": "7721101384430439689",
                "text": "",
                "image_path": img_path.display().to_string(),
            }),
        )
        .unwrap();
        let plan_id = planned["plan"]["plan_id"].as_str().unwrap().to_owned();
        assert_eq!(
            planned["plan"]["payload"]["image_fingerprint"]["format"],
            "png"
        );

        // Mock ImageX server (ApplyImageUpload -> TOS upload -> CommitImageUpload)
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = listener.local_addr().unwrap().to_string();
        let base = format!("http://{host}");
        let server = tokio::spawn(async move {
            for step in [
                "ApplyImageUpload",
                "/upload/v1/comment-img",
                "CommitImageUpload",
            ] {
                let (stream, _) = listener.accept().await.unwrap();
                let mut reader = BufReader::new(stream);
                let mut headers = String::new();
                while !headers.ends_with("\r\n\r\n") {
                    assert!(reader.read_line(&mut headers).await.unwrap() > 0);
                }
                assert!(headers.lines().next().unwrap().contains(step), "{headers}");
                let lower = headers.to_ascii_lowercase();
                let len: usize = lower
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length: "))
                    .unwrap_or("0")
                    .parse()
                    .unwrap();
                let mut body = vec![0; len];
                reader.read_exact(&mut body).await.unwrap();
                let reply = match step {
                    "ApplyImageUpload" => json!({
                        "Result": {
                            "UploadAddress": {
                                "UploadHosts": [host],
                                "SessionKey": "img-session",
                                "StoreInfos": [{ "StoreUri": "comment-img", "Auth": "img-auth" }]
                            }
                        }
                    }),
                    "CommitImageUpload" => json!({
                        "Result": {
                            "Results": [{ "Uri": "tos-cn-i-comment/abc123", "Width": 640, "Height": 480, "Format": "png" }]
                        }
                    }),
                    _ => json!({ "code": 2000 }),
                }
                .to_string();
                reader
                    .get_mut()
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                            reply.len()
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
            }
        });

        let paths = profile_paths(&home, &root, "work").unwrap();
        let fake = FakeBrowserSession::authenticated(paths);
        let page = Arc::clone(fake.fake_page());
        page.set_url("https://www.douyin.com/video/7721101384430439689");
        page.push_fetch_result(
            "comment/upload/auth",
            Ok(response(
                &json!({
                    "status_code": 0,
                    "access_key": "ak",
                    "secret_key": "sk",
                    "session_token": "st",
                    "service_id": "p14lwwcsbr",
                    "upload_domain": "imagex.bytedanceapi.com"
                })
                .to_string(),
            )),
        );
        page.push_fetch_result(
            "im/user/info",
            Ok(response(&json!({"uid": "77"}).to_string())),
        );
        let mut head = response("");
        head.headers
            .insert("x-ware-csrf-token".into(), "0,csrf-img".into());
        page.push_fetch_result("comment/publish", Ok(head));
        page.push_fetch_result(
            "comment/publish",
            Ok(response(
                &json!({
                    "status_code": 0,
                    "comment": { "cid": "9001", "text": "[图片]" }
                })
                .to_string(),
            )),
        );
        let session = Arc::new(AsyncMutex::new(fake.into_chrome_session()));
        let endpoints = VodUploadEndpoints {
            vod_base: base.clone(),
            imagex_base: base,
            tos_scheme_override: Some("http".into()),
            ..Default::default()
        };
        let res = execute_interaction_with_endpoints(
            &session,
            &home,
            &root,
            "work",
            "video.comment.create",
            &json!({ "plan_id": plan_id }),
            Some(&endpoints),
        )
        .await
        .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(3), server)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(res["status"], "created");
        assert_eq!(res["created_comment"]["cid"], "9001");
        assert_eq!(
            res["created_comment"]["image_uri"],
            "tos-cn-i-comment/abc123"
        );
        assert_eq!(res["created_comment"]["image_width"], 640);
        assert_eq!(res["created_comment"]["image_height"], 480);
        assert_eq!(res["created_comment"]["image_format"], "png");

        let post = page
            .fetches()
            .into_iter()
            .find(|r| r.method == "POST")
            .unwrap();
        let post_bytes = STANDARD
            .decode(post.body_base64.as_deref().unwrap())
            .unwrap();
        let fields = doudou_protocol::request_fields(&post.url, &post_bytes);
        assert_eq!(fields["image_uri_list"], "tos-cn-i-comment/abc123");
        assert_eq!(fields["image_widths"], "640");
        assert_eq!(fields["image_heights"], "480");
        assert_eq!(fields["image_formats"], "png");

        // 2. Modified image after preview fails closed with PLAN_DRIFTED before any network call
        let drifted_plan = plan_comment(
            &home,
            &root,
            "work",
            &json!({
                "sec_uid": "MS4w_test",
                "aweme_id": "7721101384430439689",
                "text": "hi",
                "image_path": img_path.display().to_string(),
            }),
        )
        .unwrap();
        std::fs::write(&img_path, b"\x89PNG\r\n\x1a\nmutated-bytes").unwrap();
        let err = execute_interaction(
            &session,
            &home,
            &root,
            "work",
            "video.comment.create",
            &json!({ "plan_id": drifted_plan["plan"]["plan_id"] }),
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, "PLAN_DRIFTED");
        assert!(!err.is_write_started());
    }

    #[tokio::test]
    async fn comment_delete_video_digg_and_favorite_send_verified_forms() {
        // 1. Main-site comment delete
        let del = Interaction::new(
            "video.comment.delete",
            json!({ "aweme_id": "55", "comment": { "cid": "c99" }, "block": false }),
        );
        del.page.set_url("https://www.douyin.com/video/55");
        del.csrf();
        del.page
            .push_fetch_result("/comment/", Ok(response(r#"{"status_code":0}"#)));
        let res = del.execute().await.unwrap();
        assert_eq!(res["status"], "deleted");
        assert_eq!(res["blocked"], false);
        let post = del
            .page
            .fetches()
            .into_iter()
            .find(|r| r.method == "POST")
            .unwrap();
        let fields = doudou_protocol::request_fields(
            &post.url,
            &STANDARD.decode(post.body_base64.unwrap()).unwrap(),
        );
        assert_eq!(fields["cid"], "c99");
        assert_eq!(fields["channel_id"], "0");

        // 2. Creator Studio comment delete + block
        let del_block = Interaction::new(
            "video.comment.delete",
            json!({ "aweme_id": "55", "comment": { "cid": "c99" }, "block": true }),
        );
        del_block
            .page
            .set_url("https://creator.douyin.com/creator-micro/interactive/comment");
        let mut head = response("");
        head.headers
            .insert("x-ware-csrf-token".into(), "0,creator-csrf".into());
        del_block.page.push_fetch_result("multi_delete", Ok(head));
        del_block
            .page
            .push_fetch_result("multi_delete", Ok(response(r#"{"status_code":0}"#)));
        let res = del_block.execute().await.unwrap();
        assert_eq!(res["status"], "deleted");
        assert_eq!(res["blocked"], true);

        // 3. Video digg (unlike)
        let digg = Interaction::new("video.digg", json!({ "aweme_id": "55", "like": false }));
        digg.page.set_url("https://www.douyin.com/video/55");
        let mut head = response("");
        head.headers
            .insert("x-ware-csrf-token".into(), "0,digg-csrf".into());
        digg.page.push_fetch_result("item/digg", Ok(head));
        digg.page.push_fetch_result(
            "item/digg",
            Ok(response(r#"{"status_code":0,"is_digg":0}"#)),
        );
        let res = digg.execute().await.unwrap();
        assert_eq!(res["status"], "undigged");
        let post = digg
            .page
            .fetches()
            .into_iter()
            .find(|r| r.method == "POST")
            .unwrap();
        let fields = doudou_protocol::request_fields(
            &post.url,
            &STANDARD.decode(post.body_base64.unwrap()).unwrap(),
        );
        assert_eq!(fields["aweme_id"], "55");
        assert_eq!(fields["type"], "0");

        // 4. Video favorite (collect)
        let fav = Interaction::new(
            "video.favorite",
            json!({ "aweme_id": "55", "collect": true }),
        );
        fav.page.set_url("https://www.douyin.com/video/55");
        let mut head = response("");
        head.headers
            .insert("x-ware-csrf-token".into(), "0,fav-csrf".into());
        fav.page.push_fetch_result("aweme/collect", Ok(head));
        fav.page
            .push_fetch_result("aweme/collect", Ok(response(r#"{"status_code":0}"#)));
        let res = fav.execute().await.unwrap();
        assert_eq!(res["status"], "favorited");
        let post = fav
            .page
            .fetches()
            .into_iter()
            .find(|r| r.method == "POST")
            .unwrap();
        let fields = doudou_protocol::request_fields(
            &post.url,
            &STANDARD.decode(post.body_base64.unwrap()).unwrap(),
        );
        assert_eq!(fields["aweme_id"], "55");
        assert_eq!(fields["action"], "1");
    }

    #[tokio::test]
    async fn empty_200_reply_reports_endpoint_and_logid_diagnostics_without_retry() {
        let run = Interaction::new(
            "video.comment.reply",
            json!({
                "sec_uid": "MS4w_owner",
                "aweme_id": "7721101384430439689",
                "text": "谢谢支持",
                "comment": { "cid": "7721225521723573029", "reply_id": "0" }
            }),
        );
        run.page
            .set_url("https://www.douyin.com/video/7721101384430439689");
        run.csrf();
        run.page
            .push_fetch_result("/comment/publish", Ok(response("")));

        let err = run.execute().await.unwrap_err();
        assert_eq!(err.code, "WRITE_RESULT_UNKNOWN");
        assert!(err.is_write_started());
        assert_eq!(run.status(), PlanStatus::Unknown);
        let details = err.details.as_ref().unwrap();
        assert_eq!(details["http_status"], 200);
        assert_eq!(details["response_bytes"], 0);
        assert_eq!(details["endpoint_path"], "/aweme/v1/web/comment/publish");
        assert_eq!(details["has_logid"], false);
        assert_eq!(
            details["empty_2xx_hint"],
            "edge_or_signature_rejection_no_backend_logid"
        );
        assert_eq!(run.page.fetches().len(), 2);
    }

    #[tokio::test]
    async fn creator_owned_reply_and_like_use_creator_studio_janus_when_on_creator_origin() {
        // 1. Creator-owned nested reply on creator.douyin.com skips www navigation
        let run = Interaction::new(
            "video.comment.reply",
            json!({
                "sec_uid": "MS4w_self",
                "aweme_id": "7721101384430439689",
                "text": "25敏更稳",
                "comment": { "cid": "c-child", "reply_id": "c-root" }
            }),
        );
        run.page
            .set_url("https://creator.douyin.com/creator-micro/interactive/comment");
        run.page.push_fetch_result(
            "/web/api/media/user/info/",
            Ok(response(
                &json!({ "status_code": 0, "user_profile": { "sec_uid": "MS4w_self" } })
                    .to_string(),
            )),
        );
        run.page.push_fetch_result(
            "/aweme/janus/creator/comment/aweme/v1/comment/publish/",
            Ok(response(
                &json!({
                    "status_code": 0,
                    "comment": { "cid": "c-new", "text": "25敏更稳" }
                })
                .to_string(),
            )),
        );

        let res = run.execute().await.unwrap();
        assert_eq!(res["status"], "replied");
        assert_eq!(res["write_origin"], "creator_studio");
        assert_eq!(res["created_comment"]["cid"], "c-new");
        assert_eq!(run.status(), PlanStatus::Sent);
        assert_eq!(run.page.navigations(), Vec::<String>::new());

        let fetches = run.page.fetches();
        assert_eq!(fetches.len(), 2);
        assert_eq!(fetches[0].method, "GET");
        assert_eq!(fetches[1].method, "POST");
        assert!(fetches[1].no_redirect);
        let post_bytes = STANDARD
            .decode(fetches[1].body_base64.as_deref().unwrap())
            .unwrap();
        let fields = doudou_protocol::request_fields(&fetches[1].url, &post_bytes);
        assert_eq!(fields["aid"], "2906");
        assert_eq!(fields["device_platform"], "webapp");
        assert_eq!(fields["channel_id"], "618");
        assert_eq!(fields["aweme_id"], "7721101384430439689");
        assert_eq!(fields["reply_id"], "c-root");
        assert_eq!(fields["reply_to_reply_id"], "c-child");
        assert_eq!(fields["text"], "25敏更稳");

        // 2. Creator-owned comment like on creator.douyin.com
        let like_run = Interaction::new(
            "video.comment.like",
            json!({
                "sec_uid": "MS4w_self",
                "aweme_id": "7721101384430439689",
                "comment": { "cid": "c-root" }
            }),
        );
        like_run
            .page
            .set_url("https://creator.douyin.com/creator-micro/interactive/comment");
        like_run.page.push_fetch_result(
            "/web/api/media/user/info/",
            Ok(response(
                &json!({ "status_code": 0, "user_profile": { "sec_uid": "MS4w_self" } })
                    .to_string(),
            )),
        );
        like_run.page.push_fetch_result(
            "/aweme/janus/creator/comment/aweme/v1/web/comment/digg/",
            Ok(response(&json!({ "status_code": 0 }).to_string())),
        );
        let like_res = like_run.execute().await.unwrap();
        assert_eq!(like_res["status"], "liked");
        assert_eq!(like_res["write_origin"], "creator_studio");
        assert_eq!(like_run.page.navigations(), Vec::<String>::new());
    }

    #[tokio::test]
    async fn creator_studio_falls_back_to_www_only_before_post_and_never_after_post() {
        // 1. Different author sec_uid on creator.douyin.com routes to www.douyin.com (zero creator POST)
        let other = Interaction::new(
            "video.comment.reply",
            json!({
                "sec_uid": "MS4w_other_author",
                "aweme_id": "22",
                "text": "hello",
                "comment": { "cid": "12", "reply_id": "0" }
            }),
        );
        other
            .page
            .set_url("https://creator.douyin.com/creator-micro/interactive/comment");
        other.page.push_fetch_result(
            "/web/api/media/user/info/",
            Ok(response(
                &json!({ "status_code": 0, "user_profile": { "sec_uid": "MS4w_self" } })
                    .to_string(),
            )),
        );
        other.csrf();
        other.page.push_fetch_result(
            "/comment/",
            Ok(response(
                &json!({ "status_code": 0, "comment": { "cid": "99", "text": "hello" } })
                    .to_string(),
            )),
        );
        let res = other.execute().await.unwrap();
        assert_eq!(res["status"], "replied");
        assert_eq!(res["write_origin"], "www");
        assert_eq!(
            other
                .page
                .fetches()
                .iter()
                .filter(|r| r.method == "POST")
                .count(),
            1
        );

        // 2. Once Creator Studio POST is dispatched, an empty 200 NEVER falls back to www.douyin.com
        let unknown = Interaction::new(
            "video.comment.reply",
            json!({
                "sec_uid": "MS4w_self",
                "aweme_id": "22",
                "text": "hello",
                "comment": { "cid": "12", "reply_id": "0" }
            }),
        );
        unknown
            .page
            .set_url("https://creator.douyin.com/creator-micro/interactive/comment");
        unknown.page.push_fetch_result(
            "/web/api/media/user/info/",
            Ok(response(
                &json!({ "status_code": 0, "user_profile": { "sec_uid": "MS4w_self" } })
                    .to_string(),
            )),
        );
        unknown.page.push_fetch_result(
            "/aweme/janus/creator/comment/aweme/v1/comment/publish/",
            Ok(response("")),
        );
        let err = unknown.execute().await.unwrap_err();
        assert_eq!(err.code, "WRITE_RESULT_UNKNOWN");
        assert!(err.is_write_started());
        assert_eq!(unknown.status(), PlanStatus::Unknown);
        assert_eq!(
            unknown
                .page
                .fetches()
                .iter()
                .filter(|r| r.method == "POST")
                .count(),
            1
        );
        assert_eq!(unknown.page.navigations(), Vec::<String>::new());
    }

    #[tokio::test]
    async fn creator_comment_delete_with_block_sends_query_and_validates_delete_result() {
        let run = Interaction::new(
            "video.comment.delete",
            json!({
                "aweme_id": "22",
                "block": true,
                "comment": { "cid": "cid-42" }
            }),
        );
        run.page
            .set_url("https://creator.douyin.com/creator-micro/interactive/comment");
        let mut head = response("");
        head.headers
            .insert("x-ware-csrf-token".into(), "0,creator-csrf".into());
        run.page.push_fetch_result("multi_delete", Ok(head));
        run.page.push_fetch_result(
            "multi_delete",
            Ok(response(
                &json!({
                    "status_code": 0,
                    "delete_result": [{ "cid": "cid-42", "result": true }]
                })
                .to_string(),
            )),
        );
        let res = run.execute().await.unwrap();
        assert_eq!(res["status"], "deleted");
        assert_eq!(res["blocked"], true);
        assert_eq!(res["write_origin"], "creator_studio");
        let post = run
            .page
            .fetches()
            .into_iter()
            .find(|r| r.method == "POST")
            .expect("multi_delete POST");
        assert!(post.url.contains("cids=cid-42"), "url: {}", post.url);
        assert!(post.url.contains("need_block=true"), "url: {}", post.url);
        assert!(post.url.contains("aid=2906"), "url: {}", post.url);

        // When delete_result reports result: false for all entries, fail with VIDEO_WRITE_FAILED
        let failed = Interaction::new(
            "video.comment.delete",
            json!({
                "aweme_id": "22",
                "block": true,
                "comment": { "cid": "cid-99" }
            }),
        );
        failed
            .page
            .set_url("https://creator.douyin.com/creator-micro/interactive/comment");
        let mut head2 = response("");
        head2
            .headers
            .insert("x-ware-csrf-token".into(), "0,creator-csrf".into());
        failed.page.push_fetch_result("multi_delete", Ok(head2));
        failed.page.push_fetch_result(
            "multi_delete",
            Ok(response(
                &json!({
                    "status_code": 0,
                    "delete_result": [{ "cid": "cid-99", "result": false }]
                })
                .to_string(),
            )),
        );
        let err = failed.execute().await.unwrap_err();
        assert_eq!(err.code, "VIDEO_WRITE_FAILED");
    }

    #[test]
    fn verify_interaction_readback_accepts_pure_image_comment_and_reply_placeholder() {
        let comments = vec![
            json!({
                "cid": "9001",
                "text": "[图片]",
                "reply_id": "9001",
                "reply_to_reply_id": "0",
            }),
            json!({
                "cid": "9002",
                "text": "[图片]",
                "reply_id": "5000",
                "reply_to_reply_id": "0",
            }),
        ];
        let create_ok = verify_interaction_readback(
            "video.comment.create",
            &json!({ "aweme_id": "1", "text": "", "image_path": "/tmp/pic.png" }),
            &json!({ "created_comment": { "cid": "9001", "image_uri": "tos-cn-i-0813/pic" } }),
            &comments,
        );
        assert_eq!(create_ok["text_match"], true);
        assert_eq!(create_ok["passed"], true);

        let reply_ok = verify_interaction_readback(
            "video.comment.reply",
            &json!({
                "aweme_id": "1",
                "text": "",
                "image_path": "/tmp/pic.png",
                "comment": { "cid": "5000", "reply_id": "5000" }
            }),
            &json!({ "created_comment": { "cid": "9002" } }),
            &comments,
        );
        assert_eq!(reply_ok["text_match"], true);
        assert_eq!(reply_ok["passed"], true);

        // Without a planned/created image, `[图片]` must NOT match empty expected text.
        let no_image = verify_interaction_readback(
            "video.comment.create",
            &json!({ "aweme_id": "1", "text": "" }),
            &json!({ "created_comment": { "cid": "9001" } }),
            &comments,
        );
        assert_eq!(no_image["text_match"], false);
        assert_eq!(no_image["passed"], false);

        // Post-preview 0-byte truncation yields mismatching fingerprint for PLAN_DRIFTED (not IMAGE_NOT_FOUND)
        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join("c.png");
        std::fs::write(&img, b"\x89PNG\r\n\x1a\npayload").unwrap();
        let preview_fp = fingerprint_comment_image(&img, true).unwrap();
        std::fs::write(&img, b"").unwrap();
        let after_trunc = fingerprint_comment_image(&img, false).unwrap();
        assert_ne!(preview_fp["size_bytes"], after_trunc["size_bytes"]);
    }
}
