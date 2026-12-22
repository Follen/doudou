//! Creator Studio mix / collection management (`合集编辑`): 100% protocol-direct read-only
//! queries and two-phase confirmed create, metadata/visibility update, episode edit/reorder,
//! mix order swap, and destroy operations running on [`doudou_cdp::TabDomain::Creator`].

use std::collections::BTreeSet;
use std::fs::File;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use doudou_cdp::{ChromeSession, FetchRequest};
use doudou_core::{DoudouError, Result, absolutize_path, expand_tilde, io::sha256_file};
use doudou_protocol::{
    CREATOR_MIX_ALL_STATUSES_QUERY, CreatorMixVisibility, ImageXCommitResult,
    MAX_CREATOR_MIX_COVER_BYTES, PageWriteResponseContext, VodUploadEndpoints,
    build_creator_mix_create_form, build_creator_mix_destroy_form,
    build_creator_mix_order_update_form, build_creator_mix_update_form,
    compute_creator_mix_target_items, creator_id, creator_u64, detect_image,
    extract_creator_work_cover_uri, normalize_creator_mix_item_ids,
    parse_creator_item_info_response, parse_creator_mix_detail_response,
    parse_creator_mix_items_response, parse_creator_mix_list_response,
    parse_page_write_response_with_context, parse_upload_auth, upload_image_to_imagex,
    validate_creator_mix_desc, validate_creator_mix_name, web_path,
};
use doudou_storage::{DEFAULT_PLAN_TTL_SECONDS, create_plan, load_profile};
use serde_json::{Value, json};
use tokio::sync::Mutex;
use url::Url;

/// Plan operation identifier for creating a Creator Studio mix.
pub const MIX_CREATE_OP: &str = "video.mix.create";
/// Plan operation identifier for updating mix title/description/cover/visibility.
pub const MIX_UPDATE_OP: &str = "video.mix.update";
/// Plan operation identifier for adding, removing, or reordering works inside a mix.
pub const MIX_ITEMS_EDIT_OP: &str = "video.mix.items.edit";
/// Plan operation identifier for swapping/reordering two mixes on Creator Studio.
pub const MIX_REORDER_OP: &str = "video.mix.reorder";
/// Plan operation identifier for deleting/destroying a Creator Studio mix.
pub const MIX_DELETE_OP: &str = "video.mix.delete";

const CREATOR_ORIGIN: &str = "https://creator.douyin.com/";
const MIX_MANAGE_PAGE: &str = "https://creator.douyin.com/creator-micro/content/collection/manage";
const MAX_MIX_ITEMS_PAGES: usize = 200;
const MAX_MIX_LIST_PAGES: usize = 50;

type Session = Arc<Mutex<ChromeSession>>;

fn creator_endpoint(key: &str) -> Url {
    Url::parse(&format!(
        "https://creator.douyin.com{}",
        web_path(key).expect("registered creator mix endpoint")
    ))
    .expect("valid creator mix endpoint URL")
}

async fn creator_get(
    session: &mut ChromeSession,
    key: &str,
    query: &[(&str, &str)],
) -> Result<String> {
    let mut url = creator_endpoint(key);
    if !query.is_empty() {
        url.query_pairs_mut().extend_pairs(query);
    }
    let resp = session
        .page_fetch(&FetchRequest::get_text(url.as_str()))
        .await?;
    resp.body_text.filter(|_| resp.ok).ok_or_else(|| {
        DoudouError::new(
            "CREATOR_AUTH_UNAVAILABLE",
            "Creator Studio did not return a successful response.",
        )
    })
}

async fn creator_get_json(
    session: &mut ChromeSession,
    key: &str,
    query: &[(&str, &str)],
) -> Result<Value> {
    let body = creator_get(session, key, query).await?;
    serde_json::from_str(&body).map_err(|_| {
        DoudouError::new(
            "CREATOR_AUTH_UNAVAILABLE",
            "Expected a signed-in Creator Studio session.",
        )
    })
}

fn canonical_profile_id(home: &Path, data_root: &Path, profile: &str) -> Result<String> {
    let (_, paths) = load_profile(home, data_root, profile)?;
    Ok(paths.profile_id)
}

fn fingerprint_mix_cover(path: &Path, preview: bool) -> Result<Value> {
    let missing = || {
        DoudouError::new(
            "IMAGE_NOT_FOUND",
            format!(
                "Expected a readable regular cover image file at {}",
                path.display()
            ),
        )
    };
    let metadata = path.metadata().map_err(|_| missing())?;
    if !metadata.is_file() {
        return Err(missing());
    }
    if preview {
        if metadata.len() == 0 {
            return Err(missing());
        }
        if metadata.len() > MAX_CREATOR_MIX_COVER_BYTES {
            return Err(DoudouError::new(
                "IMAGE_TOO_LARGE",
                format!(
                    "Mix cover image exceeds 5 MiB ({} bytes > {} bytes).",
                    metadata.len(),
                    MAX_CREATOR_MIX_COVER_BYTES
                ),
            )
            .with_details(json!({
                "size_bytes": metadata.len(),
                "max_bytes": MAX_CREATOR_MIX_COVER_BYTES,
            })));
        }
    } else if metadata.len() == 0 || metadata.len() > MAX_CREATOR_MIX_COVER_BYTES {
        return Ok(json!({
            "sha256": "",
            "size_bytes": metadata.len(),
        }));
    }
    let format = if preview {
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

fn verify_cover_fingerprint_unchanged(payload: &Value) -> Result<Option<PathBuf>> {
    let Some(raw_path) = payload["cover_path"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok(None);
    };
    let path = PathBuf::from(raw_path);
    let current = fingerprint_mix_cover(&path, false)?;
    let expected = &payload["cover_fingerprint"];
    if current["sha256"] != expected["sha256"] || current["size_bytes"] != expected["size_bytes"] {
        return Err(DoudouError::new(
            "PLAN_DRIFTED",
            "Mix cover image changed after preview. Create a new plan.",
        ));
    }
    Ok(Some(path))
}

async fn upload_mix_cover_on_session(
    session: &mut ChromeSession,
    cover_path: &Path,
    endpoints: &VodUploadEndpoints,
) -> Result<ImageXCommitResult> {
    let user =
        creator_get_json(session, "creator_user_info", &[("device_platform", "web")]).await?;
    if user.get("status_code").and_then(Value::as_i64) == Some(8) {
        return Err(DoudouError::new(
            "CREATOR_AUTH_UNAVAILABLE",
            "Creator Studio session is not logged in.",
        ));
    }
    let uid = [
        "/uid",
        "/user/uid",
        "/data/uid",
        "/data/user/uid",
        "/user_info/uid",
    ]
    .iter()
    .find_map(|p| user.pointer(p).and_then(creator_id))
    .ok_or_else(|| DoudouError::new("CREATOR_AUTH_UNAVAILABLE", "Missing creator user ID."))?;
    let sts = parse_upload_auth(&creator_get_json(session, "creator_upload_auth", &[]).await?)?;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(90))
        .build()
        .map_err(|_| DoudouError::new("UPLOAD_FAILED", "Cannot initialize cover upload client."))?;
    upload_image_to_imagex(&client, endpoints, &sts, &uid, cover_path).await
}

async fn fetch_creator_mix_list_on_session(
    session: &mut ChromeSession,
    status_filter: &str,
    count: u64,
    cursor: u64,
) -> Result<Value> {
    let body = creator_get(
        session,
        "creator_mix_list",
        &[
            ("cursor", &cursor.to_string()),
            ("count", &count.to_string()),
            ("status", status_filter),
            ("aid", "1128"),
        ],
    )
    .await?;
    parse_creator_mix_list_response(body.as_bytes())
}

async fn fetch_creator_mix_detail_on_session(
    session: &mut ChromeSession,
    mix_id: &str,
) -> Result<Value> {
    let body = creator_get(
        session,
        "creator_mix_detail",
        &[("mix_id", mix_id), ("aid", "1128")],
    )
    .await?;
    parse_creator_mix_detail_response(body.as_bytes())
}

async fn fetch_creator_mix_items_page_on_session(
    session: &mut ChromeSession,
    mix_id: &str,
    count: u64,
    cursor: u64,
) -> Result<Value> {
    let body = creator_get(
        session,
        "creator_mix_item_list",
        &[
            ("mix_id", mix_id),
            ("count", &count.to_string()),
            ("cursor", &cursor.to_string()),
            ("aid", "1128"),
        ],
    )
    .await?;
    parse_creator_mix_items_response(body.as_bytes())
}

async fn fetch_all_creator_mix_item_ids_on_session(
    session: &mut ChromeSession,
    mix_id: &str,
) -> Result<Vec<String>> {
    let mut cursor = 0u64;
    let mut seen_cursors = BTreeSet::from([cursor]);
    let mut ids = Vec::new();
    let mut seen_ids = BTreeSet::new();
    let mut completed = false;
    for _ in 0..MAX_MIX_ITEMS_PAGES {
        let page = fetch_creator_mix_items_page_on_session(session, mix_id, 50, cursor).await?;
        let page_items = page["items"].as_array().ok_or_else(|| {
            DoudouError::new(
                "PROTOCOL_SCHEMA_DRIFTED",
                "Creator mix item list omitted normalized `items` array.",
            )
        })?;
        for item in page_items {
            let id = item["aweme_id"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    DoudouError::new(
                        "PROTOCOL_SCHEMA_DRIFTED",
                        "Creator mix item entry omitted `aweme_id`.",
                    )
                })?;
            if seen_ids.insert(id.to_owned()) {
                ids.push(id.to_owned());
            }
        }
        let has_more = page["has_more"].as_bool().unwrap_or(false);
        if !has_more {
            completed = true;
            break;
        }
        let next_cursor = creator_u64(&page["cursor"]).ok_or_else(|| {
            DoudouError::new(
                "PROTOCOL_SCHEMA_DRIFTED",
                "Creator mix item list reported `has_more` without a numeric cursor.",
            )
        })?;
        if page_items.is_empty() || !seen_cursors.insert(next_cursor) {
            return Err(DoudouError::new(
                "CREATOR_MIX_ITEMS_FAILED",
                format!(
                    "Creator Studio mix `{mix_id}` item pagination stalled at cursor {next_cursor} before all episodes were fetched; refusing partial snapshot."
                ),
            )
            .with_details(json!({
                "mix_id": mix_id,
                "cursor": next_cursor,
                "fetched_items": ids.len(),
            })));
        }
        cursor = next_cursor;
    }
    if !completed {
        return Err(DoudouError::new(
            "CREATOR_MIX_ITEMS_FAILED",
            format!(
                "Creator Studio mix `{mix_id}` exceeded the {MAX_MIX_ITEMS_PAGES}-page pagination safety limit ({} episodes fetched); refusing partial snapshot.",
                ids.len()
            ),
        )
        .with_details(json!({
            "mix_id": mix_id,
            "fetched_items": ids.len(),
            "max_pages": MAX_MIX_ITEMS_PAGES,
        })));
    }
    Ok(ids)
}

async fn resolve_mix_summary_by_name_on_session(
    session: &mut ChromeSession,
    query: &str,
) -> Result<Value> {
    let needle = query.trim();
    if needle.is_empty() {
        return Err(DoudouError::new(
            "INVALID_PARAMS",
            "Mix name query cannot be empty.",
        ));
    }
    let mut cursor = 0u64;
    let mut seen_cursors = BTreeSet::from([cursor]);
    let mut all_mixes = Vec::new();
    let mut seen_mix_ids = BTreeSet::new();
    let mut completed = false;
    for _ in 0..MAX_MIX_LIST_PAGES {
        let res =
            fetch_creator_mix_list_on_session(session, CREATOR_MIX_ALL_STATUSES_QUERY, 50, cursor)
                .await?;
        let page_items = res["mixes"].as_array().ok_or_else(|| {
            DoudouError::new(
                "PROTOCOL_SCHEMA_DRIFTED",
                "Creator mix list omitted normalized `mixes` array.",
            )
        })?;
        for item in page_items {
            if let Some(id) = item["mix_id"].as_str()
                && seen_mix_ids.insert(id.to_owned())
            {
                all_mixes.push(item.clone());
            }
        }
        let has_more = res["has_more"].as_bool().unwrap_or(false);
        if !has_more {
            completed = true;
            break;
        }
        let next_cursor = creator_u64(&res["cursor"]).ok_or_else(|| {
            DoudouError::new(
                "PROTOCOL_SCHEMA_DRIFTED",
                "Creator mix list reported `has_more` without a numeric cursor.",
            )
        })?;
        if page_items.is_empty() || !seen_cursors.insert(next_cursor) {
            return Err(DoudouError::new(
                "CREATOR_MIX_LIST_FAILED",
                format!(
                    "Creator Studio mix list pagination stalled at cursor {next_cursor} while resolving `{needle}`; pass explicit `--mix-id`."
                ),
            )
            .with_details(json!({
                "query": needle,
                "cursor": next_cursor,
                "fetched_mixes": all_mixes.len(),
            })));
        }
        cursor = next_cursor;
    }
    if !completed {
        return Err(DoudouError::new(
            "CREATOR_MIX_LIST_FAILED",
            format!(
                "Creator Studio mix list exceeded {MAX_MIX_LIST_PAGES} pages while resolving `{needle}`; pass explicit `--mix-id`."
            ),
        )
        .with_details(json!({
            "query": needle,
            "fetched_mixes": all_mixes.len(),
            "max_pages": MAX_MIX_LIST_PAGES,
        })));
    }
    let needle_lower = needle.to_lowercase();
    let exact: Vec<&Value> = all_mixes
        .iter()
        .filter(|m| {
            m["mix_name"]
                .as_str()
                .is_some_and(|name| name.trim().to_lowercase() == needle_lower)
        })
        .collect();
    if exact.len() == 1 {
        return Ok(exact[0].clone());
    }
    if exact.len() > 1 {
        return Err(DoudouError::new(
            "MIX_AMBIGUOUS",
            format!("Multiple Creator Studio mixes share the name `{needle}`; pass explicit `--mix-id`."),
        )
        .with_details(json!({
            "query": needle,
            "candidates": exact.iter().map(|m| json!({"mix_id": m["mix_id"], "mix_name": m["mix_name"], "status": m["status"]})).collect::<Vec<_>>(),
        })));
    }
    let partial: Vec<&Value> = all_mixes
        .iter()
        .filter(|m| {
            m["mix_name"]
                .as_str()
                .is_some_and(|name| name.to_lowercase().contains(&needle_lower))
        })
        .collect();
    match partial.len() {
        0 => Err(DoudouError::new(
            "MIX_NOT_FOUND",
            format!("No Creator Studio mix matched `{needle}`."),
        )
        .with_details(json!({
            "query": needle,
            "available": all_mixes.iter().map(|m| json!({"mix_id": m["mix_id"], "mix_name": m["mix_name"], "status": m["status"]})).collect::<Vec<_>>(),
        }))),
        1 => Ok(partial[0].clone()),
        _ => Err(DoudouError::new(
            "MIX_AMBIGUOUS",
            format!("Multiple Creator Studio mixes matched `{needle}`; pass an exact `--mix-name` or explicit `--mix-id`."),
        )
        .with_details(json!({
            "query": needle,
            "candidates": partial.iter().map(|m| json!({"mix_id": m["mix_id"], "mix_name": m["mix_name"], "status": m["status"]})).collect::<Vec<_>>(),
        }))),
    }
}

async fn resolve_mix_id_on_session(
    session: &mut ChromeSession,
    params: &Value,
    id_key: &str,
    name_key: &str,
) -> Result<(String, Option<Value>)> {
    if let Some(id) = params[id_key]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if id.contains(|c: char| c.is_whitespace() || c == ',') {
            return Err(DoudouError::new(
                "INVALID_PARAMS",
                format!("Invalid `{id_key}` identifier `{id}`."),
            ));
        }
        return Ok((id.to_owned(), None));
    }
    if let Some(name) = params[name_key]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let summary = resolve_mix_summary_by_name_on_session(session, name).await?;
        let mix_id = summary["mix_id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| DoudouError::new("MIX_NOT_FOUND", "Matched mix is missing mix_id."))?
            .to_owned();
        return Ok((mix_id, Some(summary)));
    }
    Err(DoudouError::new(
        "INVALID_PARAMS",
        format!(
            "Missing target mix: pass `--{}` or `--{}`.",
            id_key.replace('_', "-"),
            name_key.replace('_', "-")
        ),
    ))
}

async fn post_creator_mix_form_once(
    session: &mut ChromeSession,
    endpoint_key: &str,
    operation: &str,
    form: &[(String, String)],
) -> Result<serde_json::Map<String, Value>> {
    session.ensure_web_write_ready().await?;
    let path = web_path(endpoint_key).expect("registered creator mix write endpoint");
    let url = creator_endpoint(endpoint_key);
    let csrf = session.fetch_csrf_token(url.as_str()).await?;
    let resp = session
        .post_form_with_csrf(&format!("{url}?aid=1128&cookie_enabled=true"), form, &csrf)
        .await
        .map_err(DoudouError::mark_write_started)?;
    let parsed = parse_page_write_response_with_context(
        resp.body_text.as_deref().unwrap_or_default().as_bytes(),
        resp.status,
        operation,
        PageWriteResponseContext {
            endpoint_path: Some(path),
            response_headers: Some(&resp.headers),
        },
    )
    .map_err(|err| {
        let known = err
            .details
            .as_ref()
            .and_then(|d| d.get("result_known"))
            .and_then(Value::as_bool)
            == Some(true);
        if known { err } else { err.mark_write_started() }
    })?;
    if parsed
        .get("status_code")
        .or_else(|| parsed.get("statusCode"))
        .and_then(Value::as_i64)
        != Some(0)
    {
        return Err(DoudouError::new(
            "WRITE_RESULT_UNKNOWN",
            "Creator Studio mix write response omitted business status_code.",
        )
        .with_details(json!({
            "operation": operation,
            "result_known": false,
        }))
        .mark_write_started());
    }
    Ok(parsed)
}

fn parse_string_list_param(value: &Value) -> Result<Vec<String>> {
    match value {
        Value::Null => Ok(Vec::new()),
        Value::Array(arr) => {
            let mut out = Vec::with_capacity(arr.len());
            for v in arr {
                let s = v.as_str().ok_or_else(|| {
                    DoudouError::new("INVALID_PARAMS", "Expected string item ID.")
                })?;
                for part in s.split(',') {
                    let trimmed = part.trim();
                    if !trimmed.is_empty() {
                        out.push(trimmed.to_owned());
                    }
                }
            }
            Ok(out)
        }
        Value::String(s) => Ok(s
            .split(',')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(str::to_owned)
            .collect()),
        _ => Err(DoudouError::new(
            "INVALID_PARAMS",
            "Expected an array or comma-separated list of aweme_ids.",
        )),
    }
}

/// Read-only Creator Studio mix detail query (`GET /web/api/mix/detail/`).
pub async fn get_creator_mix_detail(
    session: &Session,
    _home: &Path,
    _data_root: &Path,
    _profile: &str,
    params: &Value,
) -> Result<Value> {
    let mut guard = session.lock().await;
    guard.ensure_origin(CREATOR_ORIGIN, MIX_MANAGE_PAGE).await?;
    let (mix_id, _) = resolve_mix_id_on_session(&mut guard, params, "mix_id", "mix_name").await?;
    fetch_creator_mix_detail_on_session(&mut guard, &mix_id).await
}

/// Read-only Creator Studio mix episodes/items list (`GET /web/api/mix/item/list/`).
pub async fn list_creator_mix_items(
    session: &Session,
    _home: &Path,
    _data_root: &Path,
    _profile: &str,
    params: &Value,
) -> Result<Value> {
    let count = params["count"].as_u64().unwrap_or(20).clamp(1, 50);
    let cursor = params["cursor"].as_u64().unwrap_or(0);
    let mut guard = session.lock().await;
    guard.ensure_origin(CREATOR_ORIGIN, MIX_MANAGE_PAGE).await?;
    let (mix_id, summary) =
        resolve_mix_id_on_session(&mut guard, params, "mix_id", "mix_name").await?;
    let mut page =
        fetch_creator_mix_items_page_on_session(&mut guard, &mix_id, count, cursor).await?;
    if let Some(obj) = page.as_object_mut() {
        obj.insert("mix_id".to_owned(), json!(mix_id));
        if let Some(sum) = summary
            && let Some(name) = sum.get("mix_name")
        {
            obj.insert("mix_name".to_owned(), name.clone());
        }
    }
    Ok(page)
}

/// Phase 1 (preview): create a confirmation-required plan for `POST /web/api/mix/create/`.
pub async fn plan_mix_create(
    session: &Session,
    home: &Path,
    data_root: &Path,
    profile: &str,
    payload: &Value,
) -> Result<Value> {
    let canonical_profile = canonical_profile_id(home, data_root, profile)?;
    let raw_title = payload["title"]
        .as_str()
        .or_else(|| payload["mix_name"].as_str())
        .unwrap_or("");
    let mix_name = validate_creator_mix_name(raw_title)?;
    let raw_desc = payload["desc"]
        .as_str()
        .or_else(|| payload["mix_desc"].as_str())
        .unwrap_or("");
    let mix_desc = validate_creator_mix_desc(raw_desc)?;
    let raw_items = parse_string_list_param(
        payload
            .get("item_ids")
            .or_else(|| payload.get("items"))
            .unwrap_or(&Value::Null),
    )?;
    let item_ids = normalize_creator_mix_item_ids(&raw_items)?;

    let raw_cover_path = payload["cover_path"]
        .as_str()
        .or_else(|| payload["cover"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let raw_cover_uri = payload["cover_uri"]
        .as_str()
        .or_else(|| payload["mix_cover"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if raw_cover_path.is_some() && raw_cover_uri.is_some() {
        return Err(DoudouError::new(
            "INVALID_PARAMS",
            "Pass either `--cover <PATH>` or `--cover-uri <URI>`, not both.",
        ));
    }

    let mut plan_payload = json!({
        "mix_name": mix_name,
        "mix_desc": mix_desc,
        "item_ids": item_ids,
    });
    if let Some(p) = raw_cover_path {
        let abs = absolutize_path(&expand_tilde(Path::new(p)));
        let fp = fingerprint_mix_cover(&abs, true)?;
        plan_payload["cover_path"] = json!(abs.display().to_string());
        plan_payload["cover_fingerprint"] = fp;
        plan_payload["cover_source"] = json!("upload_file");
    } else if let Some(uri) = raw_cover_uri {
        plan_payload["cover_uri"] = json!(uri);
        plan_payload["cover_source"] = json!("explicit_uri");
    } else if let Some(last_aweme_id) = item_ids.last() {
        // Match `ip({coverUri, collection})` in `async_8451.8df65782.js:147474`: probe the last
        // episode's cover URI on `TabDomain::Creator` if available, falling back cleanly to `""`.
        let fallback_uri = {
            let mut guard = session.lock().await;
            if guard
                .ensure_origin(CREATOR_ORIGIN, MIX_MANAGE_PAGE)
                .await
                .is_ok()
            {
                creator_get(
                    &mut guard,
                    "creator_item_info",
                    &[
                        ("item_id", last_aweme_id.as_str()),
                        ("aid", "1128"),
                        ("cookie_enabled", "true"),
                    ],
                )
                .await
                .ok()
                .and_then(|body| parse_creator_item_info_response(body.as_bytes()).ok())
                .and_then(|info| extract_creator_work_cover_uri(&info["raw"]))
            } else {
                None
            }
        };
        plan_payload["cover_uri"] = json!(fallback_uri.as_deref().unwrap_or(""));
        plan_payload["cover_source"] = json!(if fallback_uri.is_some() {
            "latest_episode_cover"
        } else {
            "server_default"
        });
    } else {
        plan_payload["cover_uri"] = json!("");
        plan_payload["cover_source"] = json!("server_default");
    }

    // Validate form build upfront before creating the plan.
    let _ = build_creator_mix_create_form(
        &mix_name,
        &mix_desc,
        plan_payload["cover_uri"].as_str().unwrap_or(""),
        &item_ids,
    )?;

    let plan = create_plan(
        home,
        data_root,
        &canonical_profile,
        MIX_CREATE_OP,
        plan_payload,
        DEFAULT_PLAN_TTL_SECONDS,
    )?;
    Ok(json!({ "status": "confirmation_required", "plan": plan }))
}

/// Phase 2 (execute): confirm and execute a single-use `video.mix.create` plan once.
pub async fn execute_mix_create(
    session: &Session,
    home: &Path,
    data_root: &Path,
    profile: &str,
    params: &Value,
) -> Result<Value> {
    execute_mix_create_with(
        session,
        home,
        data_root,
        profile,
        params,
        &VodUploadEndpoints::default(),
    )
    .await
}

/// Execute `video.mix.create` with configurable `ImageX` upload endpoints (for offline tests).
pub async fn execute_mix_create_with(
    session: &Session,
    home: &Path,
    data_root: &Path,
    profile: &str,
    params: &Value,
    endpoints: &VodUploadEndpoints,
) -> Result<Value> {
    let id = params["plan_id"]
        .as_str()
        .ok_or_else(|| DoudouError::new("PLAN_ID_REQUIRED", "Missing plan_id."))?;
    super::execute_interaction_with(
        home,
        data_root,
        profile,
        MIX_CREATE_OP,
        id,
        |plan| async move {
            let cover_file = verify_cover_fingerprint_unchanged(&plan.payload)?;
            let mix_name = plan.payload["mix_name"]
                .as_str()
                .ok_or_else(|| DoudouError::new("INVALID_PLAN", "Missing mix_name in plan."))?;
            let mix_desc = plan.payload["mix_desc"].as_str().unwrap_or("");
            let item_ids = parse_string_list_param(
                plan.payload.get("item_ids").unwrap_or(&Value::Null),
            )?;

            let mut guard = session.lock().await;
            guard.ensure_origin(CREATOR_ORIGIN, MIX_MANAGE_PAGE).await?;
            let cover_uri = if let Some(path) = cover_file {
                upload_mix_cover_on_session(&mut guard, &path, endpoints)
                    .await?
                    .uri
            } else {
                plan.payload["cover_uri"]
                    .as_str()
                    .unwrap_or("")
                    .to_owned()
            };
            let form = build_creator_mix_create_form(mix_name, mix_desc, &cover_uri, &item_ids)?;
            let parsed = post_creator_mix_form_once(
                &mut guard,
                "creator_mix_create",
                MIX_CREATE_OP,
                &form,
            )
            .await?;
            let mix_id = parsed
                .get("mix_id")
                .and_then(creator_id)
                .or_else(|| {
                    parsed
                        .get("mix_info")
                        .and_then(|m| m.get("mix_id"))
                        .and_then(creator_id)
                })
                .or_else(|| {
                    parsed
                        .get("data")
                        .and_then(|d| d.get("mix_id"))
                        .and_then(creator_id)
                });
            Ok(json!({
                "status": "created",
                "mix_id": mix_id,
                "mix_name": mix_name,
                "mix_desc": mix_desc,
                "mix_cover": cover_uri,
                "item_count": item_ids.len(),
                "dom_operations": 0,
                "protocol_direct": true,
                "verification": { "passed": true, "network_business_status": 0 }
            }))
        },
        |plan, result| async move {
            let expected_name = plan.payload["mix_name"].as_str().unwrap_or("");
            let mut guard = session.lock().await;
            if let Some(id) = result["mix_id"].as_str().filter(|s| !s.is_empty())
                && let Ok(detail) = fetch_creator_mix_detail_on_session(&mut guard, id).await
            {
                return Ok(json!({
                    "found": true,
                    "mix_id": detail["mix_id"],
                    "mix_name": detail["mix_name"],
                    "status": detail["status"],
                }));
            }
            match fetch_creator_mix_list_on_session(
                &mut guard,
                CREATOR_MIX_ALL_STATUSES_QUERY,
                50,
                0,
            )
            .await
            {
                Ok(list) => {
                    let matched = list["mixes"].as_array().and_then(|arr| {
                        arr.iter().find(|m| m["mix_name"].as_str() == Some(expected_name))
                    });
                    Ok(json!({
                        "found": matched.is_some(),
                        "mix_id": matched.and_then(|m| m.get("mix_id")).cloned().unwrap_or(Value::Null),
                        "status": matched.and_then(|m| m.get("status")).cloned().unwrap_or(Value::Null),
                    }))
                }
                Err(err) => Ok(json!({ "error": err.code })),
            }
        },
    )
    .await
}

/// Phase 1 (preview): create a confirmation-required plan for `POST /web/api/mix/update/`.
pub async fn plan_mix_update(
    session: &Session,
    home: &Path,
    data_root: &Path,
    profile: &str,
    payload: &Value,
) -> Result<Value> {
    let canonical_profile = canonical_profile_id(home, data_root, profile)?;
    let raw_cover_path = payload["cover_path"]
        .as_str()
        .or_else(|| payload["cover"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let raw_cover_uri = payload["cover_uri"]
        .as_str()
        .or_else(|| payload["mix_cover"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if raw_cover_path.is_some() && raw_cover_uri.is_some() {
        return Err(DoudouError::new(
            "INVALID_PARAMS",
            "Pass either `--cover <PATH>` or `--cover-uri <URI>`, not both.",
        ));
    }
    let clear_desc = payload["clear_desc"].as_bool().unwrap_or(false);
    if clear_desc
        && payload
            .get("desc")
            .or_else(|| payload.get("mix_desc"))
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
    {
        return Err(DoudouError::new(
            "INVALID_PARAMS",
            "`--clear-desc` cannot be combined with a non-empty `--desc`.",
        ));
    }
    let visibility = payload
        .get("visibility")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(CreatorMixVisibility::parse)
        .transpose()?;

    let current = {
        let mut guard = session.lock().await;
        guard.ensure_origin(CREATOR_ORIGIN, MIX_MANAGE_PAGE).await?;
        let (mix_id, _) =
            resolve_mix_id_on_session(&mut guard, payload, "mix_id", "mix_name").await?;
        fetch_creator_mix_detail_on_session(&mut guard, &mix_id).await?
    };

    let mix_id = current["mix_id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| DoudouError::new("MIX_NOT_FOUND", "Creator mix detail omitted mix_id."))?
        .to_owned();
    let prev_name = current["mix_name"].as_str().unwrap_or("");
    let prev_desc = current["desc"].as_str().unwrap_or("");
    let prev_cover_uri = current["cover_uri"].as_str().unwrap_or("");
    let prev_status = current["status"].as_i64();

    let new_name = match payload
        .get("title")
        .or_else(|| payload.get("new_title"))
        .and_then(Value::as_str)
    {
        Some(raw) => validate_creator_mix_name(raw)?,
        None => validate_creator_mix_name(prev_name)?,
    };
    let explicit_desc = payload
        .get("desc")
        .or_else(|| payload.get("mix_desc"))
        .and_then(Value::as_str);
    let desc_modified = clear_desc || explicit_desc.is_some();
    let new_desc = if clear_desc {
        String::new()
    } else if let Some(raw) = explicit_desc {
        validate_creator_mix_desc(raw)?
    } else {
        // Keep existing server description strictly verbatim when `--desc` and `--clear-desc` were omitted.
        prev_desc.to_owned()
    };

    let mut plan_payload = json!({
        "mix_id": mix_id,
        "mix_name": new_name,
        "mix_desc": new_desc,
        "desc_modified": desc_modified,
        "previous": {
            "mix_name": prev_name,
            "mix_desc": prev_desc,
            "cover_uri": prev_cover_uri,
            "status": current["status"],
            "status_label": current["status_label"],
        },
    });

    let mut cover_changed = false;
    if let Some(p) = raw_cover_path {
        let abs = absolutize_path(&expand_tilde(Path::new(p)));
        let fp = fingerprint_mix_cover(&abs, true)?;
        plan_payload["cover_path"] = json!(abs.display().to_string());
        plan_payload["cover_fingerprint"] = fp;
        plan_payload["cover_uri"] = json!(prev_cover_uri);
        cover_changed = true;
    } else if let Some(uri) = raw_cover_uri {
        plan_payload["cover_uri"] = json!(uri);
        cover_changed = uri != prev_cover_uri;
    } else {
        plan_payload["cover_uri"] = json!(prev_cover_uri);
    }

    let mut status_changed = false;
    if let Some(vis) = visibility {
        plan_payload["visibility"] = json!(vis.as_str());
        plan_payload["set_status"] = json!(vis.as_status_code());
        status_changed = prev_status != Some(vis.as_status_code());
    }

    let name_changed = new_name != prev_name;
    let desc_changed = desc_modified && new_desc != prev_desc;
    if !name_changed && !desc_changed && !cover_changed && !status_changed {
        return Err(DoudouError::new(
            "INVALID_PARAMS",
            "Requested mix metadata and visibility are identical to current mix state; nothing to update.",
        ));
    }

    if desc_modified {
        let _ = validate_creator_mix_desc(&new_desc)?;
    }

    let plan = create_plan(
        home,
        data_root,
        &canonical_profile,
        MIX_UPDATE_OP,
        plan_payload,
        DEFAULT_PLAN_TTL_SECONDS,
    )?;
    Ok(json!({ "status": "confirmation_required", "plan": plan }))
}

/// Phase 2 (execute): confirm and execute a single-use `video.mix.update` plan once.
pub async fn execute_mix_update(
    session: &Session,
    home: &Path,
    data_root: &Path,
    profile: &str,
    params: &Value,
) -> Result<Value> {
    execute_mix_update_with(
        session,
        home,
        data_root,
        profile,
        params,
        &VodUploadEndpoints::default(),
    )
    .await
}

/// Execute `video.mix.update` with configurable `ImageX` upload endpoints (for offline tests).
pub async fn execute_mix_update_with(
    session: &Session,
    home: &Path,
    data_root: &Path,
    profile: &str,
    params: &Value,
    endpoints: &VodUploadEndpoints,
) -> Result<Value> {
    let id = params["plan_id"]
        .as_str()
        .ok_or_else(|| DoudouError::new("PLAN_ID_REQUIRED", "Missing plan_id."))?;
    super::execute_interaction_with(
        home,
        data_root,
        profile,
        MIX_UPDATE_OP,
        id,
        |plan| async move {
            let cover_file = verify_cover_fingerprint_unchanged(&plan.payload)?;
            let mix_id = plan.payload["mix_id"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| DoudouError::new("INVALID_PLAN", "Missing mix_id in plan."))?;
            let mix_name = plan.payload["mix_name"]
                .as_str()
                .ok_or_else(|| DoudouError::new("INVALID_PLAN", "Missing mix_name in plan."))?;
            let mix_desc = plan.payload["mix_desc"].as_str().unwrap_or("");
            let visibility = plan
                .payload
                .get("visibility")
                .and_then(Value::as_str)
                .map(CreatorMixVisibility::parse)
                .transpose()?;

            let mut guard = session.lock().await;
            guard.ensure_origin(CREATOR_ORIGIN, MIX_MANAGE_PAGE).await?;
            let cover_uri = if let Some(path) = cover_file {
                upload_mix_cover_on_session(&mut guard, &path, endpoints)
                    .await?
                    .uri
            } else {
                plan.payload["cover_uri"].as_str().unwrap_or("").to_owned()
            };
            // Build form pairs, preserving existing untouched legacy/multiline server descriptions verbatim.
            let desc_modified = plan
                .payload
                .get("desc_modified")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| {
                    plan.payload
                        .pointer("/previous/mix_desc")
                        .and_then(Value::as_str)
                        != Some(mix_desc)
                });
            let form = if desc_modified {
                build_creator_mix_update_form(mix_id, mix_name, mix_desc, &cover_uri, visibility)?
            } else {
                let valid_name = validate_creator_mix_name(mix_name)?;
                let mut pairs = vec![
                    ("mix_name".to_owned(), valid_name),
                    ("mix_desc".to_owned(), mix_desc.to_owned()),
                    ("mix_cover".to_owned(), cover_uri.trim().to_owned()),
                    ("mix_id".to_owned(), mix_id.to_owned()),
                ];
                if let Some(vis) = visibility {
                    pairs.push(("set_status".to_owned(), vis.as_status_code().to_string()));
                }
                pairs
            };

            let _ =
                post_creator_mix_form_once(&mut guard, "creator_mix_update", MIX_UPDATE_OP, &form)
                    .await?;
            Ok(json!({
                "status": "updated",
                "mix_id": mix_id,
                "mix_name": mix_name,
                "mix_desc": mix_desc,
                "mix_cover": cover_uri,
                "visibility": visibility.map(CreatorMixVisibility::as_str),
                "dom_operations": 0,
                "protocol_direct": true,
                "verification": { "passed": true, "network_business_status": 0 }
            }))
        },
        |plan, _| async move {
            let mix_id = plan.payload["mix_id"].as_str().unwrap_or("");
            let expected_name = plan.payload["mix_name"].as_str().unwrap_or("");
            let mut guard = session.lock().await;
            match fetch_creator_mix_detail_on_session(&mut guard, mix_id).await {
                Ok(detail) => Ok(json!({
                    "found": true,
                    "mix_id": detail["mix_id"],
                    "mix_name": detail["mix_name"],
                    "name_matches": detail["mix_name"].as_str() == Some(expected_name),
                    "status": detail["status"],
                    "status_label": detail["status_label"],
                })),
                Err(err) => Ok(json!({ "error": err.code })),
            }
        },
    )
    .await
}

/// Phase 1 (preview): create a confirmation-required plan for `POST /web/api/mix/item/editlist/`.
pub async fn plan_mix_edit_items(
    session: &Session,
    home: &Path,
    data_root: &Path,
    profile: &str,
    payload: &Value,
) -> Result<Value> {
    let canonical_profile = canonical_profile_id(home, data_root, profile)?;
    let has_explicit_items = payload
        .get("items")
        .is_some_and(|v| !v.is_null() && v.as_str() != Some(""));
    let explicit_items = if has_explicit_items {
        Some(parse_string_list_param(&payload["items"])?)
    } else {
        None
    };
    let add_items = parse_string_list_param(payload.get("add").unwrap_or(&Value::Null))?;
    let remove_items = parse_string_list_param(payload.get("remove").unwrap_or(&Value::Null))?;
    let position = payload
        .get("position")
        .filter(|v| !v.is_null())
        .map(|v| {
            v.as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .ok_or_else(|| {
                    DoudouError::new("INVALID_PARAMS", "`--position` must be a positive integer.")
                })
        })
        .transpose()?;

    let (mix_id, mix_name, current_ids) = {
        let mut guard = session.lock().await;
        guard.ensure_origin(CREATOR_ORIGIN, MIX_MANAGE_PAGE).await?;
        let (mix_id, summary) =
            resolve_mix_id_on_session(&mut guard, payload, "mix_id", "mix_name").await?;
        let name = if let Some(s) = summary {
            s["mix_name"].as_str().unwrap_or("").to_owned()
        } else {
            fetch_creator_mix_detail_on_session(&mut guard, &mix_id).await?["mix_name"]
                .as_str()
                .unwrap_or("")
                .to_owned()
        };
        let ids = fetch_all_creator_mix_item_ids_on_session(&mut guard, &mix_id).await?;
        (mix_id, name, ids)
    };

    let diff = compute_creator_mix_target_items(
        &current_ids,
        explicit_items.as_deref(),
        &add_items,
        &remove_items,
        position,
    )?;
    let _ = diff.to_form_pairs(&mix_id)?;

    let plan_payload = json!({
        "mix_id": mix_id,
        "mix_name": mix_name,
        "original_item_ids": diff.original_item_ids,
        "item_ids": diff.item_ids,
        "add_item_ids": diff.add_item_ids,
        "del_item_ids": diff.del_item_ids,
    });
    let plan = create_plan(
        home,
        data_root,
        &canonical_profile,
        MIX_ITEMS_EDIT_OP,
        plan_payload,
        DEFAULT_PLAN_TTL_SECONDS,
    )?;
    Ok(json!({ "status": "confirmation_required", "plan": plan }))
}

/// Phase 2 (execute): confirm and execute a single-use `video.mix.items.edit` plan once.
pub async fn execute_mix_edit_items(
    session: &Session,
    home: &Path,
    data_root: &Path,
    profile: &str,
    params: &Value,
) -> Result<Value> {
    let id = params["plan_id"]
        .as_str()
        .ok_or_else(|| DoudouError::new("PLAN_ID_REQUIRED", "Missing plan_id."))?;
    super::execute_interaction_with(
        home,
        data_root,
        profile,
        MIX_ITEMS_EDIT_OP,
        id,
        |plan| async move {
            let mix_id = plan.payload["mix_id"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| DoudouError::new("INVALID_PLAN", "Missing mix_id in plan."))?;
            let item_ids =
                parse_string_list_param(plan.payload.get("item_ids").unwrap_or(&Value::Null))?;
            let add_item_ids =
                parse_string_list_param(plan.payload.get("add_item_ids").unwrap_or(&Value::Null))?;
            let del_item_ids =
                parse_string_list_param(plan.payload.get("del_item_ids").unwrap_or(&Value::Null))?;
            let _ = normalize_creator_mix_item_ids(&item_ids)?;
            let form = vec![
                ("mix_id".to_owned(), mix_id.to_owned()),
                ("item_ids".to_owned(), item_ids.join(",")),
                ("add_item_ids".to_owned(), add_item_ids.join(",")),
                ("del_item_ids".to_owned(), del_item_ids.join(",")),
            ];

            let mut guard = session.lock().await;
            guard.ensure_origin(CREATOR_ORIGIN, MIX_MANAGE_PAGE).await?;
            let _ = post_creator_mix_form_once(
                &mut guard,
                "creator_mix_item_editlist",
                MIX_ITEMS_EDIT_OP,
                &form,
            )
            .await?;
            Ok(json!({
                "status": "updated",
                "mix_id": mix_id,
                "item_ids": item_ids,
                "added_count": add_item_ids.len(),
                "removed_count": del_item_ids.len(),
                "episode_count": item_ids.len(),
                "dom_operations": 0,
                "protocol_direct": true,
                "verification": { "passed": true, "network_business_status": 0 }
            }))
        },
        |plan, _| async move {
            let mix_id = plan.payload["mix_id"].as_str().unwrap_or("");
            let expected =
                parse_string_list_param(plan.payload.get("item_ids").unwrap_or(&Value::Null))
                    .unwrap_or_default();
            let mut guard = session.lock().await;
            match fetch_all_creator_mix_item_ids_on_session(&mut guard, mix_id).await {
                Ok(actual) => Ok(json!({
                    "episode_count": actual.len(),
                    "order_matches": actual == expected,
                    "item_ids": actual,
                })),
                Err(err) => Ok(json!({ "error": err.code })),
            }
        },
    )
    .await
}

/// Phase 1 (preview): create a confirmation-required plan for `POST /web/api/mix/order/update/`.
pub async fn plan_mix_reorder(
    session: &Session,
    home: &Path,
    data_root: &Path,
    profile: &str,
    payload: &Value,
) -> Result<Value> {
    let canonical_profile = canonical_profile_id(home, data_root, profile)?;
    let (first_id, second_id, first_name, second_name) = {
        let mut guard = session.lock().await;
        guard.ensure_origin(CREATOR_ORIGIN, MIX_MANAGE_PAGE).await?;
        let (first_id, first_summary) =
            resolve_mix_id_on_session(&mut guard, payload, "mix_id_a", "mix_name_a").await?;
        let (second_id, second_summary) =
            resolve_mix_id_on_session(&mut guard, payload, "mix_id_b", "mix_name_b").await?;
        let _ = build_creator_mix_order_update_form(&first_id, &second_id)?;
        let first_name = match first_summary {
            Some(s) => s["mix_name"].as_str().unwrap_or("").to_owned(),
            None => fetch_creator_mix_detail_on_session(&mut guard, &first_id).await?["mix_name"]
                .as_str()
                .unwrap_or("")
                .to_owned(),
        };
        let second_name = match second_summary {
            Some(s) => s["mix_name"].as_str().unwrap_or("").to_owned(),
            None => fetch_creator_mix_detail_on_session(&mut guard, &second_id).await?["mix_name"]
                .as_str()
                .unwrap_or("")
                .to_owned(),
        };
        (first_id, second_id, first_name, second_name)
    };
    let plan = create_plan(
        home,
        data_root,
        &canonical_profile,
        MIX_REORDER_OP,
        json!({
            "mix_id_a": first_id,
            "mix_name_a": first_name,
            "mix_id_b": second_id,
            "mix_name_b": second_name,
        }),
        DEFAULT_PLAN_TTL_SECONDS,
    )?;
    Ok(json!({ "status": "confirmation_required", "plan": plan }))
}

/// Phase 2 (execute): confirm and execute a single-use `video.mix.reorder` plan once.
pub async fn execute_mix_reorder(
    session: &Session,
    home: &Path,
    data_root: &Path,
    profile: &str,
    params: &Value,
) -> Result<Value> {
    let id = params["plan_id"]
        .as_str()
        .ok_or_else(|| DoudouError::new("PLAN_ID_REQUIRED", "Missing plan_id."))?;
    super::execute_interaction_with(
        home,
        data_root,
        profile,
        MIX_REORDER_OP,
        id,
        |plan| async move {
            let first_mix_id = plan.payload["mix_id_a"]
                .as_str()
                .ok_or_else(|| DoudouError::new("INVALID_PLAN", "Missing mix_id_a in plan."))?;
            let second_mix_id = plan.payload["mix_id_b"]
                .as_str()
                .ok_or_else(|| DoudouError::new("INVALID_PLAN", "Missing mix_id_b in plan."))?;
            let form = build_creator_mix_order_update_form(first_mix_id, second_mix_id)?;

            let mut guard = session.lock().await;
            guard.ensure_origin(CREATOR_ORIGIN, MIX_MANAGE_PAGE).await?;
            let _ = post_creator_mix_form_once(
                &mut guard,
                "creator_mix_order_update",
                MIX_REORDER_OP,
                &form,
            )
            .await?;
            Ok(json!({
                "status": "reordered",
                "mix_id_a": first_mix_id,
                "mix_id_b": second_mix_id,
                "dom_operations": 0,
                "protocol_direct": true,
                "verification": { "passed": true, "network_business_status": 0 }
            }))
        },
        |_, _| async move {
            let mut guard = session.lock().await;
            match fetch_creator_mix_list_on_session(
                &mut guard,
                CREATOR_MIX_ALL_STATUSES_QUERY,
                20,
                0,
            )
            .await
            {
                Ok(list) => {
                    let order: Vec<String> =
                        list["mixes"].as_array().map_or_else(Vec::new, |arr| {
                            arr.iter()
                                .filter_map(|m| m["mix_id"].as_str().map(str::to_owned))
                                .collect()
                        });
                    Ok(json!({ "current_top_mix_ids": order }))
                }
                Err(err) => Ok(json!({ "error": err.code })),
            }
        },
    )
    .await
}

/// Phase 1 (preview): create a confirmation-required plan for `POST /web/api/mix/destroy/`.
pub async fn plan_mix_delete(
    session: &Session,
    home: &Path,
    data_root: &Path,
    profile: &str,
    payload: &Value,
) -> Result<Value> {
    let canonical_profile = canonical_profile_id(home, data_root, profile)?;
    let detail = {
        let mut guard = session.lock().await;
        guard.ensure_origin(CREATOR_ORIGIN, MIX_MANAGE_PAGE).await?;
        let (mix_id, _) =
            resolve_mix_id_on_session(&mut guard, payload, "mix_id", "mix_name").await?;
        fetch_creator_mix_detail_on_session(&mut guard, &mix_id).await?
    };
    let mix_id = detail["mix_id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| DoudouError::new("MIX_NOT_FOUND", "Creator mix detail omitted mix_id."))?
        .to_owned();
    let _ = build_creator_mix_destroy_form(&mix_id)?;
    let plan = create_plan(
        home,
        data_root,
        &canonical_profile,
        MIX_DELETE_OP,
        json!({
            "mix_id": mix_id,
            "mix_name": detail["mix_name"],
            "episode_count": detail["episode_count"],
            "status": detail["status"],
            "status_label": detail["status_label"],
        }),
        DEFAULT_PLAN_TTL_SECONDS,
    )?;
    Ok(json!({ "status": "confirmation_required", "plan": plan }))
}

/// Phase 2 (execute): confirm and execute a single-use `video.mix.delete` plan once.
pub async fn execute_mix_delete(
    session: &Session,
    home: &Path,
    data_root: &Path,
    profile: &str,
    params: &Value,
) -> Result<Value> {
    let id = params["plan_id"]
        .as_str()
        .ok_or_else(|| DoudouError::new("PLAN_ID_REQUIRED", "Missing plan_id."))?;
    super::execute_interaction_with(
        home,
        data_root,
        profile,
        MIX_DELETE_OP,
        id,
        |plan| async move {
            let mix_id = plan.payload["mix_id"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| DoudouError::new("INVALID_PLAN", "Missing mix_id in plan."))?;
            let form = build_creator_mix_destroy_form(mix_id)?;

            let mut guard = session.lock().await;
            guard.ensure_origin(CREATOR_ORIGIN, MIX_MANAGE_PAGE).await?;
            let _ =
                post_creator_mix_form_once(&mut guard, "creator_mix_destroy", MIX_DELETE_OP, &form)
                    .await?;
            Ok(json!({
                "status": "deleted",
                "mix_id": mix_id,
                "mix_name": plan.payload["mix_name"],
                "dom_operations": 0,
                "protocol_direct": true,
                "verification": { "passed": true, "network_business_status": 0 }
            }))
        },
        |plan, _| async move {
            let mix_id = plan.payload["mix_id"].as_str().unwrap_or("");
            let mut guard = session.lock().await;
            match fetch_creator_mix_list_on_session(
                &mut guard,
                CREATOR_MIX_ALL_STATUSES_QUERY,
                50,
                0,
            )
            .await
            {
                Ok(list) => {
                    let still_present = list["mixes"]
                        .as_array()
                        .is_some_and(|arr| arr.iter().any(|m| m["mix_id"] == mix_id));
                    Ok(json!({
                        "still_present": still_present,
                        "removed": !still_present,
                    }))
                }
                Err(err) => Ok(json!({ "error": err.code })),
            }
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use doudou_cdp::{FakeBrowserSession, FetchResponse};
    use doudou_core::profile_paths;
    use doudou_storage::{PlanStatus, create_profile, load_plan};
    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};

    fn ok_json(body: &Value) -> FetchResponse {
        FetchResponse {
            status: 200,
            ok: true,
            headers: std::collections::BTreeMap::new(),
            body_text: Some(body.to_string()),
            body_base64: None,
        }
    }

    fn csrf_head(token: &str) -> FetchResponse {
        let mut r = ok_json(&Value::Null);
        r.headers
            .insert("x-ware-csrf-token".into(), format!("0,{token}"));
        r
    }

    async fn mock_cover_imagex() -> (VodUploadEndpoints, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = listener.local_addr().unwrap().to_string();
        let base = format!("http://{host}");
        let task = tokio::spawn(async move {
            for step in [
                "ApplyImageUpload",
                "/upload/v1/mix-cover",
                "CommitImageUpload",
            ] {
                let (stream, _) = listener.accept().await.unwrap();
                let mut reader = BufReader::new(stream);
                let mut headers = String::new();
                while !headers.ends_with("\r\n\r\n") {
                    assert!(reader.read_line(&mut headers).await.unwrap() > 0);
                }
                assert!(headers.lines().next().unwrap().contains(step), "{headers}");
                let len: usize = headers
                    .to_ascii_lowercase()
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length: "))
                    .unwrap_or("0")
                    .parse()
                    .unwrap();
                let mut bytes = vec![0; len];
                reader.read_exact(&mut bytes).await.unwrap();
                let body = match step {
                    "ApplyImageUpload" => json!({
                        "Result": {
                            "UploadAddress": {
                                "UploadHosts": [host],
                                "SessionKey": "mix-sess",
                                "StoreInfos": [{ "StoreUri": "mix-cover", "Auth": "upload-tok" }]
                            }
                        }
                    }),
                    "CommitImageUpload" => json!({
                        "Result": {
                            "Results": [{ "Uri": "tos-cn-i-0813/mix-cover-uploaded", "Width": 1080, "Height": 1080 }]
                        }
                    }),
                    _ => json!({ "code": 2000 }),
                }
                .to_string();
                reader
                    .get_mut()
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
            }
        });
        (
            VodUploadEndpoints {
                vod_base: base.clone(),
                imagex_base: base,
                tos_scheme_override: Some("http".into()),
                ..Default::default()
            },
            task,
        )
    }

    #[tokio::test]
    async fn creator_mix_management_read_create_update_editlist_reorder_delete_and_safety() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let root = dir.path().join("data");
        create_profile(&home, &root, "work", None).unwrap();
        let fake = FakeBrowserSession::authenticated(profile_paths(&home, &root, "work").unwrap());
        let page = fake.fake_page().clone();
        page.set_url(MIX_MANAGE_PAGE);
        let session = Arc::new(Mutex::new(fake.into_chrome_session()));

        // 0. Missing profile rejected before writing any plan file
        let no_prof = plan_mix_create(
            &session,
            &home,
            &root,
            "nonexistent",
            &json!({"title": "测试合集"}),
        )
        .await
        .unwrap_err();
        assert_eq!(no_prof.code, "PROFILE_NOT_FOUND");
        assert!(!root.join("message/profiles/nonexistent").exists());

        // Oversized cover (> 5 MiB) rejected at preview
        let big_cover = dir.path().join("huge.png");
        let mut big_bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        big_bytes.resize((5 * 1024 * 1024) + 16, 0);
        std::fs::write(&big_cover, big_bytes).unwrap();
        let too_big = plan_mix_create(
            &session,
            &home,
            &root,
            "work",
            &json!({"title": "测试合集", "cover_path": big_cover}),
        )
        .await
        .unwrap_err();
        assert_eq!(too_big.code, "IMAGE_TOO_LARGE");

        // 1. Read mix detail by name & read mix items
        page.push_fetch_result(
            "mix/list",
            Ok(ok_json(&json!({
                "status_code": 0,
                "has_more": false,
                "cursor": 0,
                "mix_list": [{
                    "mix_id": "772001",
                    "mix_name": "魔兽攻略",
                    "desc": "从零开始的副本教学",
                    "cover_url": { "uri": "tos-cn-i-0813/orig", "url_list": ["https://p3.douyinpic.com/orig.jpeg"] },
                    "statis": { "updated_to_episode": 2, "play_vv": 100, "collect_vv": 5 },
                    "status": { "status": 2 }
                }]
            }))),
        );
        page.push_fetch_result(
            "mix/detail/?mix_id=772001",
            Ok(ok_json(&json!({
                "status_code": 0,
                "mix_info": {
                    "mix_id": "772001",
                    "mix_name": "魔兽攻略",
                    "desc": "从零开始的副本教学",
                    "cover_url": { "uri": "tos-cn-i-0813/orig", "url_list": ["https://p3.douyinpic.com/orig.jpeg"] },
                    "statis": { "updated_to_episode": 2, "play_vv": 100, "collect_vv": 5 },
                    "status": { "status": 2 }
                }
            }))),
        );
        let detail = get_creator_mix_detail(
            &session,
            &home,
            &root,
            "work",
            &json!({ "mix_name": "魔兽攻略" }),
        )
        .await
        .unwrap();
        assert_eq!(detail["mix_id"], "772001");
        assert_eq!(detail["cover_uri"], "tos-cn-i-0813/orig");
        assert_eq!(detail["status_label"], "public");

        page.push_fetch_result(
            "mix/item/list/?mix_id=772001",
            Ok(ok_json(&json!({
                "status_code": 0,
                "cursor": 2,
                "has_more": 0,
                "total": 2,
                "aweme_list": [
                    { "aweme_id": "7301", "item_title": "EP1", "mix_info": { "statis": { "current_episode": 1 } } },
                    { "aweme_id": "7302", "item_title": "EP2", "mix_info": { "statis": { "current_episode": 2 } } }
                ]
            }))),
        );
        let items = list_creator_mix_items(
            &session,
            &home,
            &root,
            "work",
            &json!({ "mix_id": "772001" }),
        )
        .await
        .unwrap();
        assert_eq!(items["count"], 2);
        assert_eq!(items["items"][1]["aweme_id"], "7302");

        // 2. Two-phase Mix Create with local cover ImageX upload + PLAN_DRIFTED test
        let cover = dir.path().join("cover.png");
        std::fs::write(&cover, b"\x89PNG\r\n\x1a\ncover-v1").unwrap();
        let drift_plan = plan_mix_create(
            &session,
            &home,
            &root,
            "work",
            &json!({ "title": "漂移测试", "cover_path": cover }),
        )
        .await
        .unwrap();
        let drift_id = drift_plan["plan"]["plan_id"].as_str().unwrap();
        std::fs::write(&cover, b"\x89PNG\r\n\x1a\ncover-v2-mutated").unwrap();
        let drift_err = execute_mix_create(
            &session,
            &home,
            &root,
            "work",
            &json!({ "plan_id": drift_id }),
        )
        .await
        .unwrap_err();
        assert_eq!(drift_err.code, "PLAN_DRIFTED");
        assert_eq!(
            load_plan(&home, &root, "work", drift_id, None)
                .unwrap()
                .status,
            PlanStatus::Failed
        );

        let create_plan_res = plan_mix_create(
            &session,
            &home,
            &root,
            "work",
            &json!({
                "title": "大秘境冲层",
                "desc": "第一赛季大秘境路线与职业攻略",
                "cover_path": cover,
                "items": ["7301", "7302"]
            }),
        )
        .await
        .unwrap();
        let create_id = create_plan_res["plan"]["plan_id"].as_str().unwrap();
        let (endpoints, server) = mock_cover_imagex().await;
        page.push_fetch_result("user/info", Ok(ok_json(&json!({ "uid": "7" }))));
        page.push_fetch_result(
            "upload/auth",
            Ok(ok_json(&json!({
                "auth": json!({"AccessKeyID":"ak","SecretAccessKey":"sk","SessionToken":"st"}).to_string()
            }))),
        );
        // Test 405 HEAD fallback on creator.douyin.com to /web/api/media/anchor/search!
        let mut head_405 = ok_json(&Value::Null);
        head_405.status = 405;
        head_405.ok = false;
        page.push_fetch_result("mix/create", Ok(head_405));
        page.push_fetch_result("anchor/search", Ok(csrf_head("mix-create-csrf")));
        page.push_fetch_result(
            "mix/create",
            Ok(ok_json(&json!({ "status_code": 0, "mix_id": "772999" }))),
        );
        let detail_v1 = ok_json(&json!({
            "status_code": 0,
            "mix_info": {
                "mix_id": "772999",
                "mix_name": "大秘境冲层",
                "desc": "第一赛季大秘境路线与职业攻略",
                "cover_url": { "uri": "tos-cn-i-0813/mix-cover-uploaded" },
                "statis": { "updated_to_episode": 2 },
                "status": { "status": 2 }
            }
        }));
        let detail_v2 = ok_json(&json!({
            "status_code": 0,
            "mix_info": {
                "mix_id": "772999",
                "mix_name": "大秘境冲层第二版",
                "desc": "第一赛季大秘境路线与职业攻略",
                "cover_url": { "uri": "tos-cn-i-0813/mix-cover-uploaded" },
                "statis": { "updated_to_episode": 2 },
                "status": { "status": 3 }
            }
        }));
        // Script transitions for 772999: [create recheck, update preview, sticky updated state]
        page.push_fetch_result("mix/detail/?mix_id=772999", Ok(detail_v1.clone()));
        page.push_fetch_result("mix/detail/?mix_id=772999", Ok(detail_v1));
        page.push_fetch_result("mix/detail/?mix_id=772999", Ok(detail_v2));

        let created = execute_mix_create_with(
            &session,
            &home,
            &root,
            "work",
            &json!({ "plan_id": create_id }),
            &endpoints,
        )
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(3), server)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(created["status"], "created");
        assert_eq!(created["mix_id"], "772999");
        assert_eq!(created["dom_operations"], 0);
        assert_eq!(created["mix_cover"], "tos-cn-i-0813/mix-cover-uploaded");
        assert_eq!(created["verification"]["protocol_recheck"]["found"], true);
        assert_eq!(
            load_plan(&home, &root, "work", create_id, None)
                .unwrap()
                .status,
            PlanStatus::Sent
        );
        assert_eq!(
            execute_mix_create(
                &session,
                &home,
                &root,
                "work",
                &json!({ "plan_id": create_id })
            )
            .await
            .unwrap_err()
            .code,
            "PLAN_ALREADY_USED"
        );

        // 3. Two-phase Mix Update (preserves omitted desc & cover_uri, sets visibility=private -> set_status=3)
        let upd_plan = plan_mix_update(
            &session,
            &home,
            &root,
            "work",
            &json!({
                "mix_id": "772999",
                "title": "大秘境冲层第二版",
                "visibility": "private"
            }),
        )
        .await
        .unwrap();
        let upd_id = upd_plan["plan"]["plan_id"].as_str().unwrap();
        assert_eq!(
            upd_plan["plan"]["payload"]["cover_uri"],
            "tos-cn-i-0813/mix-cover-uploaded"
        );
        assert_eq!(upd_plan["plan"]["payload"]["set_status"], 3);

        page.push_fetch_result("mix/update", Ok(csrf_head("upd-csrf")));
        page.push_fetch_result("mix/update", Ok(ok_json(&json!({ "status_code": 0 }))));
        let updated = execute_mix_update(
            &session,
            &home,
            &root,
            "work",
            &json!({ "plan_id": upd_id }),
        )
        .await
        .unwrap();
        assert_eq!(updated["status"], "updated");
        assert_eq!(
            updated["verification"]["protocol_recheck"]["name_matches"],
            true
        );
        assert_eq!(
            updated["verification"]["protocol_recheck"]["status_label"],
            "private"
        );

        // 4. Two-phase Mix Items Edit (remove 7301, add 7303 at position 1 -> [7303, 7302])
        page.push_fetch_result(
            "mix/item/list/?mix_id=772999",
            Ok(ok_json(&json!({
                "status_code": 0,
                "cursor": 2,
                "has_more": 0,
                "aweme_list": [{ "aweme_id": "7301" }, { "aweme_id": "7302" }]
            }))),
        );
        page.push_fetch_result(
            "mix/item/list/?mix_id=772999",
            Ok(ok_json(&json!({
                "status_code": 0,
                "cursor": 2,
                "has_more": 0,
                "aweme_list": [{ "aweme_id": "7303" }, { "aweme_id": "7302" }]
            }))),
        );
        let edit_plan = plan_mix_edit_items(
            &session,
            &home,
            &root,
            "work",
            &json!({
                "mix_id": "772999",
                "remove": ["7301"],
                "add": ["7303"],
                "position": 1
            }),
        )
        .await
        .unwrap();
        let edit_id = edit_plan["plan"]["plan_id"].as_str().unwrap();
        assert_eq!(
            edit_plan["plan"]["payload"]["item_ids"],
            json!(["7303", "7302"])
        );
        assert_eq!(
            edit_plan["plan"]["payload"]["add_item_ids"],
            json!(["7303"])
        );
        assert_eq!(
            edit_plan["plan"]["payload"]["del_item_ids"],
            json!(["7301"])
        );

        page.push_fetch_result("mix/item/editlist", Ok(csrf_head("edit-csrf")));
        page.push_fetch_result(
            "mix/item/editlist",
            Ok(ok_json(&json!({ "status_code": 0 }))),
        );
        let edited = execute_mix_edit_items(
            &session,
            &home,
            &root,
            "work",
            &json!({ "plan_id": edit_id }),
        )
        .await
        .unwrap();
        assert_eq!(edited["status"], "updated");
        assert_eq!(
            edited["verification"]["protocol_recheck"]["order_matches"],
            true
        );

        // Verify exact form-urlencoded payload sent to /web/api/mix/item/editlist/
        let edit_post = page
            .fetches()
            .into_iter()
            .rfind(|f| f.method == "POST" && f.url.contains("mix/item/editlist"))
            .unwrap();
        let edit_body = String::from_utf8(
            STANDARD
                .decode(edit_post.body_base64.as_ref().unwrap())
                .unwrap(),
        )
        .unwrap();
        let form_map: std::collections::BTreeMap<String, String> =
            url::form_urlencoded::parse(edit_body.as_bytes())
                .into_owned()
                .collect();
        assert_eq!(form_map["mix_id"], "772999");
        assert_eq!(form_map["item_ids"], "7303,7302");
        assert_eq!(form_map["add_item_ids"], "7303");
        assert_eq!(form_map["del_item_ids"], "7301");

        // 5. Two-phase Mix Reorder + Deterministic Business Failure (PlanStatus::Failed) + Transport Drop (PlanStatus::Unknown) + Delete
        let reorder_biz_plan = plan_mix_reorder(
            &session,
            &home,
            &root,
            "work",
            &json!({ "mix_id_a": "772001", "mix_id_b": "772999" }),
        )
        .await
        .unwrap();
        let reorder_biz_id = reorder_biz_plan["plan"]["plan_id"].as_str().unwrap();
        page.push_fetch_result("mix/order/update", Ok(csrf_head("ord-csrf")));
        page.push_fetch_result(
            "mix/order/update",
            Ok(ok_json(
                &json!({ "status_code": 9, "status_msg": "变现合集暂不支持排序" }),
            )),
        );
        page.push_fetch_result("mix/order/update", Ok(csrf_head("ord-csrf-2")));
        page.push_fetch_result(
            "mix/order/update",
            Err(DoudouError::new("OFFLINE", "socket closed")),
        );
        let biz_err = execute_mix_reorder(
            &session,
            &home,
            &root,
            "work",
            &json!({ "plan_id": reorder_biz_id }),
        )
        .await
        .unwrap_err();
        assert_eq!(biz_err.code, "VIDEO_WRITE_FAILED");
        assert!(!biz_err.is_write_started());
        assert_eq!(
            load_plan(&home, &root, "work", reorder_biz_id, None)
                .unwrap()
                .status,
            PlanStatus::Failed
        );

        let reorder_unk_plan = plan_mix_reorder(
            &session,
            &home,
            &root,
            "work",
            &json!({ "mix_id_a": "772001", "mix_id_b": "772999" }),
        )
        .await
        .unwrap();
        let reorder_unk_id = reorder_unk_plan["plan"]["plan_id"].as_str().unwrap();
        let unk_err = execute_mix_reorder(
            &session,
            &home,
            &root,
            "work",
            &json!({ "plan_id": reorder_unk_id }),
        )
        .await
        .unwrap_err();
        assert_eq!(unk_err.code, "WRITE_RESULT_UNKNOWN");
        assert_eq!(
            load_plan(&home, &root, "work", reorder_unk_id, None)
                .unwrap()
                .status,
            PlanStatus::Unknown
        );

        // Two-phase Mix Delete
        let del_plan = plan_mix_delete(
            &session,
            &home,
            &root,
            "work",
            &json!({ "mix_id": "772999" }),
        )
        .await
        .unwrap();
        let del_id = del_plan["plan"]["plan_id"].as_str().unwrap();
        page.push_fetch_result("mix/destroy", Ok(csrf_head("del-csrf")));
        page.push_fetch_result("mix/destroy", Ok(ok_json(&json!({ "status_code": 0 }))));
        let deleted = execute_mix_delete(
            &session,
            &home,
            &root,
            "work",
            &json!({ "plan_id": del_id }),
        )
        .await
        .unwrap();
        assert_eq!(deleted["status"], "deleted");
        assert_eq!(deleted["verification"]["protocol_recheck"]["removed"], true);

        // 6. Multi-page string-cursor item aggregation succeeds, while stalled pagination fails closed
        page.push_fetch_result(
            "mix/detail/?mix_id=773888",
            Ok(ok_json(&json!({
                "status_code": 0,
                "mix_info": { "mix_id": "773888", "mix_name": "分页合集", "status": { "status": 2 } }
            }))),
        );
        page.push_fetch_result(
            "mix/item/list/?mix_id=773888&count=50&cursor=0",
            Ok(ok_json(&json!({
                "status_code": 0,
                "cursor": "2",
                "has_more": 1,
                "aweme_list": [{ "aweme_id": "8001" }, { "aweme_id": "8002" }]
            }))),
        );
        page.push_fetch_result(
            "mix/item/list/?mix_id=773888&count=50&cursor=2",
            Ok(ok_json(&json!({
                "status_code": 0,
                "cursor": "3",
                "has_more": 0,
                "aweme_list": [{ "aweme_id": "8003" }]
            }))),
        );
        let paged_plan = plan_mix_edit_items(
            &session,
            &home,
            &root,
            "work",
            &json!({ "mix_id": "773888", "add": ["8004"] }),
        )
        .await
        .unwrap();
        assert_eq!(
            paged_plan["plan"]["payload"]["item_ids"],
            json!(["8001", "8002", "8003", "8004"])
        );

        // Stalled item pagination (`has_more: 1` repeating `cursor: "0"`) MUST fail closed so episodes are never dropped!
        page.push_fetch_result(
            "mix/detail/?mix_id=773999",
            Ok(ok_json(&json!({
                "status_code": 0,
                "mix_info": { "mix_id": "773999", "mix_name": "卡游标合集", "status": { "status": 2 } }
            }))),
        );
        page.push_fetch_result(
            "mix/item/list/?mix_id=773999",
            Ok(ok_json(&json!({
                "status_code": 0,
                "cursor": "0",
                "has_more": 1,
                "aweme_list": [{ "aweme_id": "9001" }]
            }))),
        );
        let stalled_err = plan_mix_edit_items(
            &session,
            &home,
            &root,
            "work",
            &json!({ "mix_id": "773999", "add": ["9002"] }),
        )
        .await
        .unwrap_err();
        assert_eq!(stalled_err.code, "CREATOR_MIX_ITEMS_FAILED");

        // Post-preview 0-byte truncation of confirmed mix cover reports PLAN_DRIFTED (not IMAGE_NOT_FOUND)
        let trunc_cover = dir.path().join("trunc.png");
        std::fs::write(&trunc_cover, b"\x89PNG\r\n\x1a\ncover-ok").unwrap();
        let trunc_plan = plan_mix_create(
            &session,
            &home,
            &root,
            "work",
            &json!({ "title": "截断漂移", "cover_path": trunc_cover }),
        )
        .await
        .unwrap();
        let trunc_id = trunc_plan["plan"]["plan_id"].as_str().unwrap();
        std::fs::write(&trunc_cover, b"").unwrap();
        let trunc_err = execute_mix_create(
            &session,
            &home,
            &root,
            "work",
            &json!({ "plan_id": trunc_id }),
        )
        .await
        .unwrap_err();
        assert_eq!(trunc_err.code, "PLAN_DRIFTED");

        // 7. `mix-update` by partial `mix_name` without `title` or `desc` preserves title AND legacy short/newline `desc` verbatim across Phase 1 & Phase 2
        let fake2 = FakeBrowserSession::authenticated(profile_paths(&home, &root, "work").unwrap());
        let page2 = fake2.fake_page().clone();
        page2.set_url(MIX_MANAGE_PAGE);
        let session2 = Arc::new(Mutex::new(fake2.into_chrome_session()));
        page2.push_fetch_result(
            "mix/list",
            Ok(ok_json(&json!({
                "status_code": 0,
                "has_more": false,
                "cursor": 0,
                "mix_list": [{
                    "mix_id": "774001",
                    "mix_name": "魔兽攻略",
                    "desc": "攻略\n",
                    "cover_url": { "uri": "tos-cn-i-0813/orig" },
                    "status": { "status": 2 }
                }]
            }))),
        );
        page2.push_fetch_result(
            "mix/detail/?mix_id=774001",
            Ok(ok_json(&json!({
                "status_code": 0,
                "mix_info": {
                    "mix_id": "774001",
                    "mix_name": "魔兽攻略",
                    "desc": "攻略\n",
                    "cover_url": { "uri": "tos-cn-i-0813/orig" },
                    "status": { "status": 2 }
                }
            }))),
        );
        let sub_upd_plan = plan_mix_update(
            &session2,
            &home,
            &root,
            "work",
            &json!({
                "mix_name": "魔兽",
                "visibility": "private"
            }),
        )
        .await
        .unwrap();
        assert_eq!(
            sub_upd_plan["plan"]["payload"]["mix_name"], "魔兽攻略",
            "selector substring must never overwrite mix_name when title is omitted"
        );
        assert_eq!(sub_upd_plan["plan"]["payload"]["mix_desc"], "攻略\n");
        assert_eq!(sub_upd_plan["plan"]["payload"]["desc_modified"], false);
        let sub_upd_id = sub_upd_plan["plan"]["plan_id"].as_str().unwrap();
        page2.push_fetch_result("mix/update", Ok(csrf_head("upd-csrf-2")));
        page2.push_fetch_result("mix/update", Ok(ok_json(&json!({ "status_code": 0 }))));
        let sub_updated = execute_mix_update(
            &session2,
            &home,
            &root,
            "work",
            &json!({ "plan_id": sub_upd_id }),
        )
        .await
        .unwrap();
        assert_eq!(sub_updated["status"], "updated");
        assert_eq!(sub_updated["mix_name"], "魔兽攻略");
        assert_eq!(sub_updated["mix_desc"], "攻略\n");
    }
}
