//! Creator Studio publishing and read-only work list.
use chrono::{DateTime, Utc};
use doudou_cdp::{ChromeSession, FetchRequest};
use doudou_core::{DoudouError, Result, absolutize_path, io::sha256_file, random_id};
use doudou_protocol::{
    AnchorTag, ChapterItem, CoverConfig, CreateV2Outcome, CreateV2PayloadInput, HashtagSpan,
    MixTag, PoiTag, SyncConfig, VideoVisibility, VodUploadEndpoints, build_create_v2_body,
    creator_id, detect_image, parse_create_v2_response, parse_creator_game_search_response,
    parse_creator_hashtag_search_response, parse_creator_item_info_response,
    parse_creator_mix_list_response, parse_creator_poi_search_response,
    parse_creator_works_response, parse_upload_auth, upload_image_to_imagex, upload_video_to_vod,
    web_path,
};
use doudou_storage::{DEFAULT_PLAN_TTL_SECONDS, create_plan};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::{
    fs::File,
    io::Read,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::sync::Mutex;
use url::Url;

const OP: &str = "video.publish";
const DELETE_OP: &str = "video.delete";
const UPLOAD_PAGE: &str = "https://creator.douyin.com/creator-micro/content/upload";
type Session = Arc<Mutex<ChromeSession>>;

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
struct PublishOptions {
    video_path: PathBuf,
    cover_path: Option<PathBuf>,
    horizontal_cover_path: Option<PathBuf>,
    title: String,
    caption: String,
    tags: Vec<String>,
    visibility: VideoVisibility,
    cover_delay: u64,
    allow_download: bool,
    schedule_at: Option<String>,
    poi_id: Option<String>,
    poi_name: Option<String>,
    mix_id: Option<String>,
    mix_name: Option<String>,
    mix_order: u64,
    anchor: Option<AnchorTag>,
    hotspot: String,
    music_id: String,
    sync_toutiao: bool,
    chapters: Vec<ChapterItem>,
    declaration: Map<String, Value>,
    extra_item_patch: Option<Map<String, Value>>,
}
fn options(value: &Value) -> Result<PublishOptions> {
    serde_json::from_value(value.clone()).map_err(|e| {
        DoudouError::new(
            "INVALID_PARAMS",
            format!("Invalid video publish options: {e}"),
        )
    })
}
fn timing(schedule: Option<&str>) -> Result<i64> {
    let Some(raw) = schedule else { return Ok(0) };
    DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|d| d.timestamp())
        .filter(|&t| t > Utc::now().timestamp())
        .ok_or_else(|| {
            DoudouError::new(
                "INVALID_PARAMS",
                "--schedule-at must be a future RFC3339 timestamp.",
            )
        })
}
fn fingerprint(path: &Path, image: bool, preview: bool) -> Result<Value> {
    const MAX_VIDEO_BYTES: u64 = 16_u64 << 30;
    const MAX_COVER_BYTES: u64 = doudou_protocol::MAX_IMAGEX_UPLOAD_BYTES;
    let missing = || {
        DoudouError::new(
            if image {
                "IMAGE_NOT_FOUND"
            } else {
                "VIDEO_FILE_NOT_FOUND"
            },
            format!("Expected a readable regular file at {}", path.display()),
        )
    };
    let metadata = path.metadata().map_err(|_| missing())?;
    if !metadata.is_file() {
        return Err(missing());
    }
    let max_bytes = if image {
        MAX_COVER_BYTES
    } else {
        MAX_VIDEO_BYTES
    };
    if preview {
        if metadata.len() == 0 {
            return Err(missing());
        }
        if metadata.len() > max_bytes {
            return Err(if image {
                DoudouError::new(
                    "IMAGE_TOO_LARGE",
                    format!(
                        "Cover image exceeds 20 MiB ({} bytes > {MAX_COVER_BYTES} bytes).",
                        metadata.len()
                    ),
                )
                .with_details(json!({
                    "size_bytes": metadata.len(),
                    "max_bytes": MAX_COVER_BYTES,
                }))
            } else {
                DoudouError::new("VIDEO_FILE_TOO_LARGE", "Video exceeds 16 GiB.")
            });
        }
        if image {
            let mut header = [0; 32];
            let n = File::open(path)
                .and_then(|mut f| f.read(&mut header))
                .map_err(|_| missing())?;
            detect_image(&header[..n])?;
        }
    } else if metadata.len() == 0 || metadata.len() > max_bytes {
        // Post-preview file truncation to 0 bytes or growth past max_bytes is detected as PLAN_DRIFTED
        // without hashing an unbounded mutated file.
        return Ok(json!({"sha256": "", "size_bytes": metadata.len()}));
    }
    Ok(json!({"sha256":sha256_file(path).map_err(|_|missing())?,"size_bytes":metadata.len()}))
}
fn files(o: &PublishOptions, preview: bool) -> Result<Value> {
    let mut files = json!({"video":fingerprint(&o.video_path,false,preview)?});
    for (key, path) in [
        ("cover", &o.cover_path),
        ("horizontal_cover", &o.horizontal_cover_path),
    ] {
        if let Some(path) = path {
            files[key] = fingerprint(path, true, preview)?;
        }
    }
    Ok(files)
}
pub fn plan_publish(
    home: &Path,
    data_root: &Path,
    profile: &str,
    payload: &Value,
) -> Result<Value> {
    let mut o = options(payload)?;
    let timestamp = timing(o.schedule_at.as_deref())?;
    o.video_path = absolutize_path(&doudou_core::expand_tilde(&o.video_path));
    for path in [&mut o.cover_path, &mut o.horizontal_cover_path]
        .into_iter()
        .flatten()
    {
        *path = absolutize_path(&doudou_core::expand_tilde(path));
    }
    let mut payload = json!(o);
    payload["files"] = files(&o, true)?;
    payload["timing"] = json!(timestamp);
    let plan = create_plan(
        home,
        data_root,
        profile,
        OP,
        payload,
        DEFAULT_PLAN_TTL_SECONDS,
    )?;
    Ok(json!({"status":"confirmation_required","plan":plan}))
}

fn endpoint(key: &str) -> Url {
    Url::parse(&format!(
        "https://creator.douyin.com{}",
        web_path(key).expect("registered creator endpoint")
    ))
    .unwrap()
}
async fn get(session: &mut ChromeSession, key: &str, query: &[(&str, &str)]) -> Result<String> {
    let mut url = endpoint(key);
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
async fn get_json(session: &mut ChromeSession, key: &str, query: &[(&str, &str)]) -> Result<Value> {
    let body = get(session, key, query).await?;
    serde_json::from_str(&body).map_err(|_| {
        DoudouError::new(
            "CREATOR_AUTH_UNAVAILABLE",
            "Expected a signed-in Creator Studio session.",
        )
    })
}
async fn list_creator_works_on_session(
    session: &mut ChromeSession,
    params: &Value,
) -> Result<Value> {
    let number = |key: &str, default: u64| params[key].as_u64().unwrap_or(default).to_string();
    let body = get(
        session,
        "creator_work_list",
        &[
            ("status", &number("status", 0)),
            ("count", &number("count", 20)),
            ("max_cursor", &number("cursor", 0)),
            ("aid", "1128"),
            ("cookie_enabled", "true"),
        ],
    )
    .await?;
    parse_creator_works_response(body.as_bytes())
}
pub async fn list_creator_works(
    session: &Session,
    _home: &Path,
    _data_root: &Path,
    _profile: &str,
    params: &Value,
) -> Result<Value> {
    let mut session = session.lock().await;
    session
        .ensure_origin("https://creator.douyin.com/", UPLOAD_PAGE)
        .await?;
    list_creator_works_on_session(&mut session, params).await
}

/// List Creator Studio mixes/playlists (`GET /web/api/mix/list/`).
pub async fn list_creator_mixes(
    session: &Session,
    _home: &Path,
    _data_root: &Path,
    _profile: &str,
    params: &Value,
) -> Result<Value> {
    let number = |key: &str, default: u64| params[key].as_u64().unwrap_or(default).to_string();
    let status = if params["all"].as_bool() == Some(true) {
        doudou_protocol::CREATOR_MIX_ALL_STATUSES_QUERY.to_owned()
    } else if let Some(raw) = params["status"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        raw.to_owned()
    } else {
        number("status", 2)
    };
    let mut session = session.lock().await;
    session
        .ensure_origin("https://creator.douyin.com/", UPLOAD_PAGE)
        .await?;
    let body = get(
        &mut session,
        "creator_mix_list",
        &[
            ("cursor", &number("cursor", 0)),
            ("count", &number("count", 20)),
            ("status", &status),
            ("aid", "1128"),
        ],
    )
    .await?;
    parse_creator_mix_list_response(body.as_bytes())
}

/// Search or list Creator Studio attachable game anchors (`13017`).
pub async fn search_creator_games(
    session: &Session,
    _home: &Path,
    _data_root: &Path,
    _profile: &str,
    params: &Value,
) -> Result<Value> {
    let query = params["query"].as_str().unwrap_or("").trim();
    let limit = params["limit"].as_u64().unwrap_or(20).clamp(1, 50);
    let offset = params["offset"].as_u64().unwrap_or(0);
    let limit_str = limit.to_string();
    let offset_str = offset.to_string();
    let mut session = session.lock().await;
    session
        .ensure_origin("https://creator.douyin.com/", UPLOAD_PAGE)
        .await?;
    let body = if query.is_empty() {
        get(
            &mut session,
            "creator_game_list",
            &[
                ("version_code", "24.0.0"),
                ("aid", "2906"),
                ("scene", "1"),
                ("offset", &offset_str),
                ("limit", &limit_str),
            ],
        )
        .await?
    } else {
        get(
            &mut session,
            "creator_game_search",
            &[
                ("version_code", "24.0.0"),
                ("aid", "2906"),
                ("game_name", query),
                ("scene", "1"),
            ],
        )
        .await?
    };
    let mut parsed = parse_creator_game_search_response(body.as_bytes())?;
    if let Some(games) = parsed.get_mut("games").and_then(Value::as_array_mut) {
        games.truncate(limit as usize);
        let len = games.len();
        parsed["count"] = json!(len);
    }
    Ok(parsed)
}

/// Search Creator Studio location POIs (`GET /aweme/v1/poi/search/`).
pub async fn search_creator_pois(
    session: &Session,
    _home: &Path,
    _data_root: &Path,
    _profile: &str,
    params: &Value,
) -> Result<Value> {
    let query = params["query"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| DoudouError::new("INVALID_PARAMS", "Missing non-empty POI query."))?;
    let page = params["page"].as_u64().unwrap_or(1).max(1).to_string();
    let count = params["count"]
        .as_u64()
        .unwrap_or(10)
        .clamp(1, 50)
        .to_string();
    let mut session = session.lock().await;
    session
        .ensure_origin("https://creator.douyin.com/", UPLOAD_PAGE)
        .await?;
    let body = get(
        &mut session,
        "creator_poi_search",
        &[
            ("keywords", query),
            ("page", &page),
            ("count", &count),
            ("from_webapp", "1"),
        ],
    )
    .await?;
    parse_creator_poi_search_response(body.as_bytes())
}

/// Search Creator Studio hashtag suggestions (`GET /aweme/v1/search/challengesug/`).
pub async fn search_creator_hashtags(
    session: &Session,
    _home: &Path,
    _data_root: &Path,
    _profile: &str,
    params: &Value,
) -> Result<Value> {
    let query = params["query"]
        .as_str()
        .map(str::trim)
        .map(|s| s.trim_start_matches('#'))
        .filter(|s| !s.is_empty())
        .ok_or_else(|| DoudouError::new("INVALID_PARAMS", "Missing non-empty tag query."))?;
    let mut session = session.lock().await;
    session
        .ensure_origin("https://creator.douyin.com/", UPLOAD_PAGE)
        .await?;
    let body = get(
        &mut session,
        "creator_hashtag_sug",
        &[("keyword", query), ("aid", "1128")],
    )
    .await?;
    parse_creator_hashtag_search_response(body.as_bytes())
}

/// Fetch detailed Creator Studio metadata for one work (`GET /web/api/media/item/info/`).
pub async fn get_creator_item_info(
    session: &Session,
    _home: &Path,
    _data_root: &Path,
    _profile: &str,
    params: &Value,
) -> Result<Value> {
    let aweme_id = params["aweme_id"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| DoudouError::new("VIDEO_TARGET_REQUIRED", "Missing aweme_id."))?;
    let mut session = session.lock().await;
    session
        .ensure_origin("https://creator.douyin.com/", UPLOAD_PAGE)
        .await?;
    let body = get(
        &mut session,
        "creator_item_info",
        &[
            ("item_id", aweme_id),
            ("aid", "1128"),
            ("cookie_enabled", "true"),
        ],
    )
    .await?;
    parse_creator_item_info_response(body.as_bytes())
}

/// Create a confirmation-required write plan to delete a Creator Studio work.
pub fn plan_delete_work(
    home: &Path,
    data_root: &Path,
    profile: &str,
    payload: &Value,
) -> Result<Value> {
    let aweme_id = payload["aweme_id"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| DoudouError::new("VIDEO_TARGET_REQUIRED", "Missing aweme_id."))?;
    let plan = create_plan(
        home,
        data_root,
        profile,
        DELETE_OP,
        json!({ "aweme_id": aweme_id }),
        DEFAULT_PLAN_TTL_SECONDS,
    )?;
    Ok(json!({ "status": "confirmation_required", "plan": plan }))
}

/// Execute a confirmed Creator Studio work deletion (`POST /web/api/media/aweme/delete/`).
pub async fn execute_delete_work(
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
        DELETE_OP,
        id,
        |plan| async move {
            let aweme_id = plan.payload["aweme_id"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| DoudouError::new("INVALID_PLAN", "Missing aweme_id in plan."))?;
            let mut guard = session.lock().await;
            guard
                .ensure_origin("https://creator.douyin.com/", UPLOAD_PAGE)
                .await?;
            guard.ensure_web_write_ready().await?;
            let path = web_path("creator_aweme_delete").unwrap_or("/web/api/media/aweme/delete/");
            let url = endpoint("creator_aweme_delete");
            let csrf = guard.fetch_csrf_token(url.as_str()).await?;
            let form = vec![("item_id".to_owned(), aweme_id.to_owned())];
            let resp = guard
                .post_form_with_csrf(&format!("{url}?aid=1128&cookie_enabled=true"), &form, &csrf)
                .await
                .map_err(DoudouError::mark_write_started)?;
            let parsed = doudou_protocol::parse_page_write_response_with_context(
                resp.body_text.as_deref().unwrap_or_default().as_bytes(),
                resp.status,
                DELETE_OP,
                doudou_protocol::PageWriteResponseContext {
                    endpoint_path: Some(path),
                    response_headers: Some(&resp.headers),
                },
            )
            .map_err(|mut err| {
                let known = err
                    .details
                    .as_ref()
                    .and_then(|d| d.get("result_known"))
                    .and_then(Value::as_bool)
                    == Some(true);
                if let Some(Value::Object(map)) = err.details.as_mut() {
                    map.insert("aweme_id".to_owned(), json!(aweme_id));
                }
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
                    "Creator Studio delete response omitted business status_code.",
                )
                .with_details(json!({
                    "aweme_id": aweme_id,
                    "result_known": false,
                }))
                .mark_write_started());
            }
            Ok(json!({
                "status": "deleted",
                "aweme_id": aweme_id,
                "verification": { "passed": true, "network_business_status": 0 }
            }))
        },
        |plan, _| async move {
            let aweme_id = plan.payload["aweme_id"].as_str().unwrap_or("");
            let mut guard = session.lock().await;
            match list_creator_works_on_session(&mut guard, &Value::Null).await {
                Ok(list) => {
                    let still_present = list["works"]
                        .as_array()
                        .is_some_and(|works| works.iter().any(|work| work["aweme_id"] == aweme_id));
                    Ok(json!({ "still_present": still_present, "removed": !still_present }))
                }
                Err(err) => Ok(json!({ "error": err.code })),
            }
        },
    )
    .await
}
async fn transcode(session: &mut ChromeSession, vid: &str) -> Result<Value> {
    for attempt in 0..20 {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(1500)).await;
        }
        let response = get_json(
            session,
            "creator_video_transend",
            &[
                ("video_id", vid),
                ("aid", "1128"),
                ("cookie_enabled", "true"),
            ],
        )
        .await?;
        let data = response.get("data").unwrap_or(&response);
        if response["status_code"] == 0 && data["encode"] == 1 {
            return Ok(data.clone());
        }
    }
    Err(DoudouError::new(
        "TRANSCODE_TIMEOUT",
        "Video was not ready after 20 checks.",
    ))
}
async fn hashtag_id(session: &mut ChromeSession, name: &str) -> Option<String> {
    let data = get_json(
        session,
        "creator_hashtag_sug",
        &[("keyword", name), ("aid", "1128")],
    )
    .await
    .ok()?;
    let list = data
        .get("challenge_list")
        .or_else(|| data.get("sug_list"))?
        .as_array()?;
    let found = list
        .iter()
        .find(|v| v["cha_name"] == name || v["content"] == name)?;
    creator_id(&found["cid"]).or_else(|| creator_id(&found["id"]))
}

async fn submit(
    session: &mut ChromeSession,
    o: PublishOptions,
    endpoints: &VodUploadEndpoints,
) -> Result<Value> {
    session.navigate_douyin(UPLOAD_PAGE).await?;
    let user = get_json(session, "creator_user_info", &[("device_platform", "web")]).await?;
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
    let sts = parse_upload_auth(&get_json(session, "creator_upload_auth", &[]).await?)?;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(300))
        .build()
        .map_err(|_| DoudouError::new("UPLOAD_FAILED", "Cannot initialize upload client."))?;
    let video = upload_video_to_vod(&client, endpoints, &sts, &uid, &o.video_path).await?;
    let _ = get_json(
        session,
        "creator_video_enable",
        &[
            ("video_id", &video.vid),
            ("aid", "1128"),
            ("cookie_enabled", "true"),
        ],
    )
    .await;
    let mut cover = CoverConfig {
        poster_delay: o.cover_delay,
        ..Default::default()
    };
    if let Some(path) = o.cover_path {
        let image = upload_image_to_imagex(&client, endpoints, &sts, &uid, &path).await?;
        cover.upload_poster = Some(image.uri);
        cover.width = image.width;
        cover.height = image.height;
    }
    if let Some(path) = o.horizontal_cover_path {
        let image = upload_image_to_imagex(&client, endpoints, &sts, &uid, &path).await?;
        cover.horizontal_custom_cover_image_uri = Some(image.uri);
        cover.horizontal_cover_width = image.width;
        cover.horizontal_cover_height = image.height;
        cover.horizontal_cover_tsp = Some(o.cover_delay);
    }
    let encoded = transcode(session, &video.vid).await?;
    cover.poster = encoded["poster_uri"].as_str().unwrap_or_default().into();
    let parse_dim = |val: &Value| val.as_u64().or_else(|| val.as_str()?.parse().ok());
    if cover.upload_poster.is_none() {
        cover.width =
            parse_dim(&encoded["width"]).or_else(|| parse_dim(&video.video_meta["Width"]));
        cover.height =
            parse_dim(&encoded["height"]).or_else(|| parse_dim(&video.video_meta["Height"]));
    }
    let mut tags = Vec::new();
    for tag in o.tags {
        let name = tag.trim().trim_start_matches('#');
        if !name.is_empty() {
            tags.push(HashtagSpan {
                name: name.to_owned(),
                id: hashtag_id(session, name).await,
            });
        }
    }
    let url = endpoint("creator_aweme_create_v2");
    session.ensure_web_write_ready().await?;
    let csrf = session.fetch_csrf_token(url.as_str()).await?;
    let body = build_create_v2_body(&CreateV2PayloadInput {
        video_id: video.vid,
        creation_id: random_id("creation"),
        title: o.title,
        caption: o.caption,
        tags,
        cover,
        visibility: o.visibility,
        allow_download: o.allow_download,
        timing: timing(o.schedule_at.as_deref())?,
        poi: o.poi_id.map(|id| PoiTag {
            id,
            name: o.poi_name.unwrap_or_default(),
        }),
        mix: o.mix_id.map(|mix_id| MixTag {
            mix_id,
            mix_order: o.mix_order,
        }),
        anchor: o.anchor,
        chapters: o.chapters,
        sync: SyncConfig {
            should_sync: o.sync_toutiao,
            sync_to_toutiao: o.sync_toutiao,
            ..Default::default()
        },
        music_source: u64::from(!o.music_id.is_empty()),
        music_id: o.music_id,
        hot_sentence: o.hotspot,
        user_declare_info: o.declaration,
        extra_item_patch: o.extra_item_patch,
    });
    let response = session
        .post_json_with_csrf(
            &format!("{url}?read_aid=2906&aid=1128&cookie_enabled=true"),
            &body.to_string(),
            &csrf,
        )
        .await
        .map_err(DoudouError::mark_write_started)?;
    match parse_create_v2_response(
        response.status,
        &response.headers,
        response.body_text.as_deref().unwrap_or_default().as_bytes(),
    )
    .map_err(DoudouError::mark_write_started)?
    {
        CreateV2Outcome::Published { aweme_id, .. } => {
            Ok(json!({"status":"published","aweme_id":aweme_id}))
        }
        CreateV2Outcome::VerificationRequired { .. } => Err(DoudouError::new(
            "WRITE_VERIFICATION_REQUIRED",
            "Complete verification in Creator Studio before making a new plan.",
        )
        .with_details(json!({"result_known":true,"published":false}))),
        CreateV2Outcome::BusinessError {
            status_code,
            status_msg,
        } => Err(
            DoudouError::new("VIDEO_WRITE_FAILED", status_msg).with_details(
                json!({"status_code":status_code,"result_known":true,"published":false}),
            ),
        ),
    }
}

pub async fn execute_publish(
    session: &Session,
    home: &Path,
    data_root: &Path,
    profile: &str,
    params: &Value,
) -> Result<Value> {
    execute_publish_with(
        session,
        home,
        data_root,
        profile,
        params,
        &VodUploadEndpoints::default(),
    )
    .await
}
pub async fn execute_publish_with(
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
        OP,
        id,
        |plan| async move {
            let o = options(&plan.payload)?;
            if files(&o, false)? != plan.payload["files"] {
                return Err(DoudouError::new(
                    "PLAN_DRIFTED",
                    "Media changed after preview. Create a new plan.",
                ));
            }
            timing(o.schedule_at.as_deref())?;
            let mut guard = session.lock().await;
            submit(&mut guard, o, endpoints).await
        },
        |_, result| async move {
            let mut guard = session.lock().await;
            match list_creator_works_on_session(&mut guard, &Value::Null).await {
                Ok(list) => {
                    let found = list["works"].as_array().is_some_and(|works| {
                        works
                            .iter()
                            .any(|work| work["aweme_id"] == result["aweme_id"])
                    });
                    Ok(json!({"found": found}))
                }
                Err(err) => Ok(json!({"error": err.code})),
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

    fn response(body: &Value) -> FetchResponse {
        FetchResponse {
            status: 200,
            ok: true,
            headers: std::collections::BTreeMap::new(),
            body_text: Some(body.to_string()),
            body_base64: None,
        }
    }

    async fn mock_upload(
        multipart: bool,
        cover: bool,
    ) -> (VodUploadEndpoints, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = listener.local_addr().unwrap().to_string();
        let base = format!("http://{host}");
        let task = tokio::spawn(async move {
            let mut steps = vec!["ApplyUploadInner"];
            if multipart {
                steps.extend([
                    "phase=init",
                    "part_number=1",
                    "part_number=2",
                    "phase=finish",
                ]);
            } else {
                steps.push("/upload/v1/video");
            }
            steps.push("CommitUploadInner");
            if cover {
                steps.extend(["ApplyImageUpload", "/upload/v1/image", "CommitImageUpload"]);
            }
            let mut crcs = Vec::new();
            for step in steps {
                let (stream, _) = listener.accept().await.unwrap();
                let mut reader = BufReader::new(stream);
                let mut headers = String::new();
                while !headers.ends_with("\r\n\r\n") {
                    assert!(reader.read_line(&mut headers).await.unwrap() > 0);
                }
                assert!(headers.lines().next().unwrap().contains(step), "{headers}");
                let lower = headers.to_ascii_lowercase();
                let len = lower
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length: "))
                    .unwrap_or("0")
                    .parse()
                    .unwrap();
                let mut bytes = vec![0; len];
                reader.read_exact(&mut bytes).await.unwrap();
                if step.starts_with("Apply") || step.starts_with("Commit") {
                    assert!(lower.contains("authorization: aws4-hmac-sha256"));
                    if step.starts_with("Commit") {
                        assert!(lower.contains(&format!(
                            "x-amz-content-sha256: {}",
                            doudou_core::sha256_bytes(&bytes)
                        )));
                        assert_eq!(
                            serde_json::from_slice::<Value>(&bytes).unwrap()["SessionKey"],
                            "session"
                        );
                    }
                } else {
                    assert!(lower.contains("authorization: upload"));
                    assert!(lower.contains("x-storage-u: 7"));
                }
                let result=match step{
                "ApplyUploadInner"=>json!({"Result":{"InnerUploadAddress":{"UploadNodes":[{"UploadHost":host,"Vid":"v","SessionKey":"session","StoreInfos":[{"StoreUri":"video","Auth":"upload","UploadID":""}]}]}}}),
                "CommitUploadInner"=>json!({"Result":{"Results":[{"Vid":"v","VideoMeta":{"Width":720}}]}}),
                "ApplyImageUpload"=>json!({"Result":{"UploadAddress":{"UploadHosts":[host],"SessionKey":"session","StoreInfos":[{"StoreUri":"image","Auth":"upload"}]}}}),
                "CommitImageUpload"=>json!({"Result":{"Results":[{"Uri":"cover-uri","Width":720,"Height":1280}]}}),
                "phase=init"=>json!({"code":2000,"data":{"uploadid":"parts"}}),
                "phase=finish"=>{assert_eq!(bytes,crcs.join(",").as_bytes());json!({"code":2000})}
                _=>{
                    let crc=doudou_protocol::crc32_hex(&bytes);
                    assert!(lower.contains(&format!("content-crc32: {crc}")));
                    if step.starts_with("part_number"){assert!(headers.contains("uploadid=parts"));assert_eq!(len,if crcs.is_empty(){5<<20}else{6<<20});}
                    crcs.push(format!("{}:{crc}",crcs.len()+1));json!({"code":2000})
                }
            }.to_string();
                reader.get_mut().write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{result}",result.len()).as_bytes()).await.unwrap();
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

    #[test]
    fn preview_validates_schedule_and_structured_fields() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("clip.mp4");
        std::fs::write(&path, b"clip").unwrap();
        for mut value in [
            json!({"schedule_at":"2020-01-01T00:00:00Z"}),
            json!({"schedule_at":"tomorrow"}),
            json!({"chapters":{}}),
            json!({"declaration":[]}),
            json!({"extra_item_patch":[]}),
            json!({"visibility":"everyone"}),
        ] {
            value["video_path"] = json!(path);
            let err = plan_publish(dir.path(), dir.path(), "work", &value).unwrap_err();
            assert_eq!(err.code, "INVALID_PARAMS");
        }
    }

    #[tokio::test]
    async fn publish_and_recheck() {
        for scenario in [
            "direct",
            "multipart",
            "gateway",
            "disconnect",
            "business",
            "drift",
            "missing",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let home = dir.path();
            let root = home.join("data");
            create_profile(home, &root, "work", None).unwrap();
            let fake =
                FakeBrowserSession::authenticated(profile_paths(home, &root, "work").unwrap());
            let page = fake.fake_page().clone();
            let session = Arc::new(Mutex::new(fake.into_chrome_session()));
            let path = home.join("movie.mp4");
            let multipart = scenario == "multipart";
            std::fs::write(&path, vec![7; if multipart { 11 << 20 } else { 32 }]).unwrap();
            let cover = home.join("cover.png");
            std::fs::write(&cover, b"\x89PNG\r\n\x1a\nsample").unwrap();
            let with_cover = scenario == "direct";
            let plan = plan_publish(
                home,
                &root,
                "work",
                &json!({"video_path":path,"cover_path":with_cover.then_some(&cover)}),
            )
            .unwrap();
            assert_eq!(plan["status"], "confirmation_required");
            assert_eq!(plan["plan"]["payload"]["visibility"], "private");
            let id = plan["plan"]["plan_id"].as_str().unwrap();
            let params = json!({"plan_id":id});
            let stored = || load_plan(home, &root, "work", id, None).unwrap();
            if matches!(scenario, "drift" | "missing") {
                if scenario == "drift" {
                    std::fs::write(&path, [8; 32]).unwrap();
                } else {
                    std::fs::remove_file(&path).unwrap();
                }
                let err = execute_publish(&session, home, &root, "work", &params)
                    .await
                    .unwrap_err();
                assert_eq!(
                    err.code,
                    if scenario == "drift" {
                        "PLAN_DRIFTED"
                    } else {
                        "VIDEO_FILE_NOT_FOUND"
                    }
                );
                assert!(!err.is_write_started());
                assert_eq!(stored().status, PlanStatus::Failed);
                assert_eq!(page.fetches().len(), 0);
                continue;
            }
            let (endpoints, server) = mock_upload(multipart, with_cover).await;
            page.push_fetch_result("user/info", Ok(response(&json!({"uid":"7"}))));
            page.push_fetch_result("upload/auth",Ok(response(&json!({"auth":json!({"AccessKeyID":"a","SecretAccessKey":"b","SessionToken":"c"}).to_string()}))));
            page.push_fetch_result("video/enable", Ok(response(&json!({"status_code":0}))));
            page.push_fetch_result(
                "transend",
                Ok(response(
                    &json!({"status_code":0,"encode":1,"poster_uri":"poster"}),
                )),
            );
            let mut head = response(&Value::Null);
            head.headers
                .insert("x-ware-csrf-token".into(), "0,csrf".into());
            page.push_fetch_result("create_v2", Ok(head));
            let answer = match scenario {
                "gateway" => {
                    let mut r = response(&Value::Null);
                    r.headers
                        .insert("bd_passport_security_gateway".into(), "1".into());
                    Ok(r)
                }
                "disconnect" => Err(DoudouError::new("OFFLINE", "lost")),
                "business" => Ok(response(&json!({"status_code":9,"status_msg":"rejected"}))),
                _ => Ok(response(&json!({"status_code":0,"aweme_id":"123"}))),
            };
            page.push_fetch_result("create_v2", answer);
            page.push_fetch_result(
                "work_list",
                Ok(response(
                    &json!({"status_code":0,"work_list":[{"item_id":123}]}),
                )),
            );
            let result =
                execute_publish_with(&session, home, &root, "work", &params, &endpoints).await;
            tokio::time::timeout(Duration::from_secs(3), server)
                .await
                .unwrap()
                .unwrap();
            match scenario {
                "disconnect" => {
                    assert_eq!(result.unwrap_err().code, "WRITE_RESULT_UNKNOWN");
                    assert_eq!(stored().status, PlanStatus::Unknown);
                }
                "business" | "gateway" => {
                    let err = result.unwrap_err();
                    assert_eq!(
                        err.code,
                        if scenario == "gateway" {
                            "WRITE_VERIFICATION_REQUIRED"
                        } else {
                            "VIDEO_WRITE_FAILED"
                        }
                    );
                    assert!(!err.is_write_started());
                    assert_eq!(stored().status, PlanStatus::Failed);
                }
                _ => {
                    let published = result.unwrap();
                    assert_eq!(published["verification"]["protocol_recheck"]["found"], true);
                    assert_eq!(stored().status, PlanStatus::Sent);
                    assert!(stored().receipt.is_some());
                }
            }
            assert_eq!(
                execute_publish(&session, home, &root, "work", &params)
                    .await
                    .unwrap_err()
                    .code,
                "PLAN_ALREADY_USED"
            );
            let calls = page.fetches();
            let posts = calls
                .iter()
                .filter(|r| r.method == "POST")
                .collect::<Vec<_>>();
            assert_eq!(posts.len(), 1);
            let body: Value = serde_json::from_slice(
                &STANDARD
                    .decode(posts[0].body_base64.as_ref().unwrap())
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(body["item"]["common"]["video_id"], "v");
            if with_cover {
                assert_eq!(body["item"]["cover"]["upload_poster"], "cover-uri");
            }
        }
    }

    #[tokio::test]
    async fn works_paginates_without_writes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let fake = FakeBrowserSession::authenticated(profile_paths(root, root, "work").unwrap());
        let page = fake.fake_page().clone();
        page.push_fetch_result(
            "work_list",
            Ok(response(
                &json!({"data":{"aweme_list":[{"aweme_id":123}],"max_cursor":10,"has_more":1}}),
            )),
        );
        let session = Arc::new(Mutex::new(fake.into_chrome_session()));
        let result = list_creator_works(&session, root, root, "work", &json!({"cursor":8}))
            .await
            .unwrap();
        assert_eq!(result["works"][0]["aweme_id"], "123");
        assert_eq!(result["max_cursor"], 10);
        assert_eq!(result["has_more"], true);
        assert_eq!(page.fetches()[0].method, "GET");
        assert!(
            page.fetches()[0]
                .url
                .contains("status=0&count=20&max_cursor=8")
        );
    }

    #[tokio::test]
    async fn creator_mixes_games_pois_tags_item_info_and_delete_work() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        create_profile(root, root, "work", None).unwrap();
        let fake = FakeBrowserSession::authenticated(profile_paths(root, root, "work").unwrap());
        let page = fake.fake_page().clone();
        page.set_url(UPLOAD_PAGE);

        page.push_fetch_result(
            "mix/list",
            Ok(response(&json!({
                "status_code": 0,
                "cursor": 0,
                "has_more": false,
                "total": 1,
                "mix_list": [{
                    "mix_id": "7720671173280794666",
                    "mix_name": "魔兽攻略",
                    "desc": "副本",
                    "statis": { "updated_to_episode": 12, "play_vv": 1000, "collect_vv": 10 },
                    "status": { "status": 2 }
                }]
            }))),
        );
        page.push_fetch_result(
            "mount_page/search",
            Ok(response(&json!({
                "data": {
                    "mount_games": [{
                        "game_info": {
                            "name": "魔兽世界",
                            "game_platform": 5,
                            "short_video_point": json!({
                                "anchor_business_type": 13017,
                                "anchor_id": "cgm-dcb2fc8e1b2b2811",
                                "anchor_title": "魔兽世界",
                                "source": 9,
                                "anchor_content": r#"{"type":13017,"anchor_title":"魔兽世界"}"#
                            }).to_string()
                        }
                    }]
                }
            }))),
        );
        page.push_fetch_result(
            "poi/search",
            Ok(response(&json!({
                "status_code": 0,
                "page": 1,
                "has_more": false,
                "poi_list": [{
                    "poi_id": "6762786594052147212",
                    "poi_name": "北京航空航天大学",
                    "address_info": { "city": "北京市" }
                }]
            }))),
        );
        page.push_fetch_result(
            "challengesug",
            Ok(response(&json!({
                "status_code": 0,
                "challenge_list": [{ "cid": "1637231816730628", "cha_name": "魔兽世界" }]
            }))),
        );
        page.push_fetch_result(
            "item/info",
            Ok(response(&json!({
                "status_code": 0,
                "aweme": {
                    "aweme_id": "7721101384430439689",
                    "desc": "攻略",
                    "anchor_info": { "id": "cgm-dcb2fc8e1b2b2811", "name": "魔兽世界", "type": 13017 }
                }
            }))),
        );

        let session = Arc::new(Mutex::new(fake.into_chrome_session()));

        let mixes = list_creator_mixes(&session, root, root, "work", &json!({}))
            .await
            .unwrap();
        assert_eq!(mixes["mixes"][0]["mix_id"], "7720671173280794666");
        assert_eq!(mixes["mixes"][0]["next_mix_order"], 12);

        let games = search_creator_games(
            &session,
            root,
            root,
            "work",
            &json!({ "query": "魔兽世界" }),
        )
        .await
        .unwrap();
        assert_eq!(games["games"][0]["anchor_id"], "cgm-dcb2fc8e1b2b2811");
        assert_eq!(games["games"][0]["anchor"]["type"], 13017);

        let pois = search_creator_pois(&session, root, root, "work", &json!({ "query": "北京" }))
            .await
            .unwrap();
        assert_eq!(pois["pois"][0]["poi_id"], "6762786594052147212");

        let tags = search_creator_hashtags(
            &session,
            root,
            root,
            "work",
            &json!({ "query": "#魔兽世界" }),
        )
        .await
        .unwrap();
        assert_eq!(tags["tags"][0]["cid"], "1637231816730628");

        let info = get_creator_item_info(
            &session,
            root,
            root,
            "work",
            &json!({ "aweme_id": "7721101384430439689" }),
        )
        .await
        .unwrap();
        assert_eq!(info["anchor_info"]["id"], "cgm-dcb2fc8e1b2b2811");

        // Two-phase work deletion + readback
        let plan = plan_delete_work(
            root,
            root,
            "work",
            &json!({ "aweme_id": "7721101384430439689" }),
        )
        .unwrap();
        let plan_id = plan["plan"]["plan_id"].as_str().unwrap();
        let mut head = response(&Value::Null);
        head.headers
            .insert("x-ware-csrf-token".into(), "0,del-csrf".into());
        page.push_fetch_result("aweme/delete", Ok(head));
        page.push_fetch_result("aweme/delete", Ok(response(&json!({ "status_code": 0 }))));
        page.push_fetch_result(
            "work_list",
            Ok(response(&json!({ "status_code": 0, "aweme_list": [] }))),
        );
        let deleted =
            execute_delete_work(&session, root, root, "work", &json!({ "plan_id": plan_id }))
                .await
                .unwrap();
        assert_eq!(deleted["status"], "deleted");
        assert_eq!(deleted["verification"]["protocol_recheck"]["removed"], true);

        // Oversized publish cover (> 20 MiB) rejected at preview with IMAGE_TOO_LARGE
        let vid = root.join("ok.mp4");
        std::fs::write(&vid, b"video-bytes").unwrap();
        let big_cover = root.join("huge_cover.png");
        let f = File::create(&big_cover).unwrap();
        f.set_len(doudou_protocol::MAX_IMAGEX_UPLOAD_BYTES + 1)
            .unwrap();
        let err = plan_publish(
            root,
            root,
            "work",
            &json!({
                "video_path": vid,
                "cover_path": big_cover,
                "title": "t"
            }),
        )
        .unwrap_err();
        assert_eq!(err.code, "IMAGE_TOO_LARGE");
    }
}
