//! Douyin live-stream monitoring services (`live.status` and `live.watch`).
//!
//! Combines:
//! 1. Target special-follow & live-notification readiness check (`/aweme/v1/web/user/profile/other/`,
//!    `https://live.douyin.com/webcast/user/`, `/aweme/v1/web/user/appointment/list/`).
//! 2. Fast-path WebSocket push decoding on `TabDomain::Web` (`wss://frontier-pc.douyin.com/ws/v2`,
//!    `wss://bytelink100-ws.douyin.com/bytelink/wss/v1/`, and `wss://frontier-im.douyin.com/ws/v2`).
//! 3. Guaranteed fallback polling (`check_user_live_status` chunked to <=50 UIDs with paired
//!    `distribution_scenes`, `/webcast/web/feed/follow/`, and `/webcast/room/info_by_user/`).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use doudou_cdp::{AuthPolicy, ChromeSession, SessionMode};
use doudou_core::{DoudouError, IdentityCache, Result, utc_now};
use doudou_protocol::{
    DEFAULT_DISTRIBUTION_SCENE, KnownLiveRoom, LiveMonitorState, LivePushSignal, LiveRoomSnapshot,
    LiveSignalKind, ProfileOtherFollowInfo, ResponseCodes, TargetFollowCheck,
    WebcastUserFollowInfo, build_check_user_live_status_url, build_target_follow_check,
    build_user_appointment_list_url, build_user_profile_other_url, build_webcast_feed_follow_url,
    build_webcast_room_info_by_user_url, build_webcast_user_url, chunk_live_status_uids,
    live_room_url, parse_appointment_list_owners, parse_bytelink_distribution_status,
    parse_check_user_live_status_response, parse_frontier_pc_live_push, parse_frontier_push_notify,
    parse_im_live_share_signal, parse_profile_other_follow_info, parse_room_info_by_user_response,
    parse_webcast_feed_follow_response, parse_webcast_user_info,
};
use serde_json::{Value, json};
use tokio::sync::Mutex as AsyncMutex;

use crate::reads::transport::fetch_json;
use crate::reads::video::resolve_identity;

/// Default Douyin Web landing page on `TabDomain::Web` where Chrome opens `frontier-pc`,
/// `bytelink100-ws`, and `frontier-im` WebSocket connections.
pub const LIVE_WEB_PAGE_URL: &str = "https://www.douyin.com/jingxuan";

const LIVE_FETCH_TIMEOUT_MS: u64 = 15_000;

const LIVE_HTTP_CODES: ResponseCodes = ResponseCodes {
    empty: "LIVE_RESPONSE_EMPTY",
    invalid: "LIVE_RESPONSE_INVALID",
    failed: "LIVE_REQUEST_FAILED",
};

const LIVE_WS_CAPTURE_PATTERNS: &[&str] = &[
    "frontier-pc.douyin.com",
    "bytelink100-ws.douyin.com",
    "frontier-im.douyin.com",
];

#[derive(Debug, Clone)]
enum RawTarget {
    Uid(String),
    SecUid(String),
    DouyinId(String),
}

fn collect_raw_targets(params: &Value) -> Vec<RawTarget> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    if let Some(arr) = params.get("uids").and_then(Value::as_array) {
        for item in arr.iter().filter_map(Value::as_str) {
            let v = item.trim();
            if !v.is_empty() && seen.insert(format!("uid:{v}")) {
                out.push(RawTarget::Uid(v.to_owned()));
            }
        }
    }
    if let Some(arr) = params.get("sec_uids").and_then(Value::as_array) {
        for item in arr.iter().filter_map(Value::as_str) {
            let v = item.trim();
            if !v.is_empty() && seen.insert(format!("sec:{v}")) {
                out.push(RawTarget::SecUid(v.to_owned()));
            }
        }
    }
    if let Some(arr) = params.get("targets").and_then(Value::as_array) {
        for item in arr.iter().filter_map(Value::as_str) {
            let v = item.trim();
            if v.is_empty() {
                continue;
            }
            if v.bytes().all(|b| b.is_ascii_digit()) {
                if seen.insert(format!("uid:{v}")) {
                    out.push(RawTarget::Uid(v.to_owned()));
                }
            } else if v.starts_with("MS4w") {
                if seen.insert(format!("sec:{v}")) {
                    out.push(RawTarget::SecUid(v.to_owned()));
                }
            } else if seen.insert(format!("handle:{v}")) {
                out.push(RawTarget::DouyinId(v.to_owned()));
            }
        }
    }
    out
}

fn lookup_cached_uid_sec(
    cache: Option<&IdentityCache>,
    target: &RawTarget,
) -> (Option<String>, Option<String>) {
    let Some(cache) = cache else {
        return (None, None);
    };
    let candidate = match target {
        RawTarget::Uid(uid) => cache.enrich(&json!({ "uid": uid }), "live-target"),
        RawTarget::SecUid(sec_uid) => cache
            .get_by_sec_uid(sec_uid)
            .cloned()
            .unwrap_or_else(|| cache.enrich(&json!({ "sec_uid": sec_uid }), "live-target")),
        RawTarget::DouyinId(handle) => cache
            .exact_unique_id(handle)
            .unwrap_or_else(|| cache.enrich(&json!({ "unique_id": handle }), "live-target")),
    };
    let uid = candidate
        .get("uid")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let sec_uid = candidate
        .get("sec_uid")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    (uid, sec_uid)
}

async fn fetch_json_value(
    session: &mut ChromeSession,
    url: &str,
    operation: &str,
) -> Result<Value> {
    let map = fetch_json(
        session,
        url,
        LIVE_HTTP_CODES,
        operation,
        LIVE_FETCH_TIMEOUT_MS,
        true,
    )
    .await?;
    Ok(Value::Object(map))
}

async fn fetch_appointments_best_effort(session: &mut ChromeSession) -> BTreeSet<String> {
    let url = build_user_appointment_list_url();
    match fetch_json_value(session, &url, "live.appointments").await {
        Ok(val) => parse_appointment_list_owners(&val),
        Err(_) => BTreeSet::new(),
    }
}

async fn fetch_batch_live_status(
    session: &mut ChromeSession,
    uids: &[String],
    scene: u32,
) -> Result<HashMap<String, LiveRoomSnapshot>> {
    let mut live_map = HashMap::new();
    for chunk in chunk_live_status_uids(uids) {
        let url = build_check_user_live_status_url(chunk, scene)?;
        let val = fetch_json_value(session, &url, "live.check_user_live_status").await?;
        for room in parse_check_user_live_status_response(&val)? {
            live_map.insert(room.anchor_uid.clone(), room);
        }
    }
    Ok(live_map)
}

async fn fetch_room_info_best_effort(
    session: &mut ChromeSession,
    uid: &str,
) -> Result<Option<LiveRoomSnapshot>> {
    let url = build_webcast_room_info_by_user_url(uid);
    let val = fetch_json_value(session, &url, "live.room_info_by_user").await?;
    parse_room_info_by_user_response(&val, uid)
}

async fn fetch_feed_follow_rooms(session: &mut ChromeSession) -> Result<Vec<LiveRoomSnapshot>> {
    let url = build_webcast_feed_follow_url();
    let val = fetch_json_value(session, &url, "live.feed_follow").await?;
    parse_webcast_feed_follow_response(&val)
}

fn merge_room_snapshot(
    base: &LiveRoomSnapshot,
    enrichment: Option<&LiveRoomSnapshot>,
    follow_check: Option<&TargetFollowCheck>,
) -> LiveRoomSnapshot {
    let mut merged = base.clone();
    if let Some(rich) = enrichment {
        if merged.room_id.is_none() || rich.room_id.is_some() {
            merged.room_id = rich.room_id.clone().or(merged.room_id);
        }
        merged.web_rid = rich.web_rid.clone().or(merged.web_rid);
        merged.live_url = rich
            .live_url
            .clone()
            .or_else(|| live_room_url(merged.web_rid.as_deref()))
            .or(merged.live_url);
        merged.title = rich.title.clone().or(merged.title);
        merged.anchor_sec_uid = rich.anchor_sec_uid.clone().or(merged.anchor_sec_uid);
        merged.anchor_nickname = rich.anchor_nickname.clone().or(merged.anchor_nickname);
        merged.viewer_count = rich.viewer_count.or(merged.viewer_count);
        merged.user_count_str = rich.user_count_str.clone().or(merged.user_count_str);
        merged.cover_url = rich.cover_url.clone().or(merged.cover_url);
        merged.room_status = rich.room_status.or(merged.room_status);
        merged.follow_status = rich.follow_status.or(merged.follow_status);
    }
    if let Some(check) = follow_check {
        merged.anchor_sec_uid = merged.anchor_sec_uid.or_else(|| check.sec_uid.clone());
        merged.anchor_nickname = merged.anchor_nickname.or_else(|| check.nickname.clone());
        merged.web_rid = merged.web_rid.or_else(|| check.web_rid.clone());
        merged.live_url = merged
            .live_url
            .or_else(|| live_room_url(merged.web_rid.as_deref()));
        merged.follow_status = merged.follow_status.or(check.follow_status);
    }
    merged
}

struct ResolvedTargetsBundle {
    checks: Vec<TargetFollowCheck>,
    live_rooms: Vec<LiveRoomSnapshot>,
    errors: Vec<Value>,
}

async fn resolve_and_check_targets(
    session: &mut ChromeSession,
    home: &Path,
    data_root: &Path,
    profile_name: &str,
    raw_targets: &[RawTarget],
    scene: u32,
) -> Result<ResolvedTargetsBundle> {
    let cache = IdentityCache::load(home, data_root, profile_name).ok();
    let appointed_owners = fetch_appointments_best_effort(session).await;

    let mut per_target: Vec<(
        String,
        Option<ProfileOtherFollowInfo>,
        Option<WebcastUserFollowInfo>,
    )> = Vec::new();
    let mut seen_uids = HashSet::new();
    let mut errors = Vec::new();

    for raw in raw_targets {
        let mut profile_info: Option<ProfileOtherFollowInfo> = None;
        let mut webcast_info: Option<WebcastUserFollowInfo> = None;

        let (mut uid, mut sec_uid) = match raw {
            RawTarget::Uid(u) => {
                let (_, cached_sec) = lookup_cached_uid_sec(cache.as_ref(), raw);
                (Some(u.clone()), cached_sec)
            }
            RawTarget::SecUid(s) => {
                let (cached_uid, _) = lookup_cached_uid_sec(cache.as_ref(), raw);
                (cached_uid, Some(s.clone()))
            }
            RawTarget::DouyinId(handle) => {
                let (cached_uid, cached_sec) = lookup_cached_uid_sec(cache.as_ref(), raw);
                if cached_uid.is_some() || cached_sec.is_some() {
                    (cached_uid, cached_sec)
                } else {
                    match resolve_identity(session, home, data_root, profile_name, handle).await {
                        Ok(resolved) => (
                            resolved
                                .pointer("/identity/uid")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                                .map(ToOwned::to_owned),
                            resolved
                                .pointer("/identity/sec_uid")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                                .map(ToOwned::to_owned),
                        ),
                        Err(err) => {
                            errors.push(json!({
                                "target": handle,
                                "stage": "identity_resolve",
                                "code": err.code,
                                "message": err.message,
                            }));
                            continue;
                        }
                    }
                }
            }
        };

        // If we have uid, query `live.douyin.com/webcast/user/` first (gives `follow_info.push_status`
        // AND fills in missing `sec_uid`!).
        if let Some(ref u) = uid {
            let url = build_webcast_user_url(u);
            if let Ok(val) = fetch_json_value(session, &url, "live.webcast_user").await
                && let Ok(parsed) = parse_webcast_user_info(&val)
            {
                if sec_uid.is_none() {
                    sec_uid.clone_from(&parsed.sec_uid);
                }
                webcast_info = Some(parsed);
            }
        }

        // Query `/aweme/v1/web/user/profile/other/` for `special_follow_status`, `is_top`, `follow_status`.
        if let Some(ref sec) = sec_uid {
            let url = build_user_profile_other_url(sec);
            match fetch_json_value(session, &url, "live.user_profile_other").await {
                Ok(val) => match parse_profile_other_follow_info(&val) {
                    Ok(parsed) => {
                        if uid.is_none() {
                            uid.clone_from(&parsed.uid);
                        }
                        profile_info = Some(parsed);
                    }
                    Err(err) => {
                        errors.push(json!({
                            "target": sec,
                            "stage": "profile_other_parse",
                            "code": err.code,
                            "message": err.message,
                        }));
                    }
                },
                Err(err) => {
                    errors.push(json!({
                        "target": sec,
                        "stage": "profile_other_fetch",
                        "code": err.code,
                        "message": err.message,
                    }));
                }
            }
        }

        // If we started from `sec_uid` and discovered `uid` from `profile/other`, now fetch `webcast/user`
        // so `live_push_status` (`follow_info.push_status`) is populated too.
        if webcast_info.is_none()
            && let Some(ref u) = uid
        {
            let url = build_webcast_user_url(u);
            if let Ok(val) = fetch_json_value(session, &url, "live.webcast_user").await
                && let Ok(parsed) = parse_webcast_user_info(&val)
            {
                webcast_info = Some(parsed);
            }
        }

        let Some(final_uid) = uid else {
            errors.push(json!({
                "target": format!("{raw:?}"),
                "stage": "resolve_uid",
                "code": "LIVE_TARGET_UNRESOLVED",
                "message": "Could not resolve a numeric Douyin UID for this target.",
            }));
            continue;
        };

        if seen_uids.insert(final_uid.clone()) {
            per_target.push((final_uid, profile_info, webcast_info));
        }
    }

    let all_uids: Vec<String> = per_target.iter().map(|(u, _, _)| u.clone()).collect();
    let batch_live = if all_uids.is_empty() {
        HashMap::new()
    } else {
        fetch_batch_live_status(session, &all_uids, scene).await?
    };

    let mut checks = Vec::with_capacity(per_target.len());
    let mut live_rooms = Vec::new();
    for (uid, prof, wc) in &per_target {
        let mut live_snap = batch_live.get(uid).cloned();
        let prof_says_live = prof
            .as_ref()
            .and_then(|p| p.live_status)
            .is_some_and(|s| s > 0);
        if live_snap.is_some() || prof_says_live {
            let enriched = fetch_room_info_best_effort(session, uid)
                .await
                .ok()
                .flatten();
            if let Some(base) = live_snap.as_ref() {
                live_snap = Some(merge_room_snapshot(base, enriched.as_ref(), None));
            } else if let Some(rich) = enriched {
                live_snap = Some(rich);
            }
        }
        let check = build_target_follow_check(
            uid,
            prof.as_ref(),
            wc.as_ref(),
            &appointed_owners,
            live_snap.as_ref(),
        );
        if let Some(snap) = live_snap {
            live_rooms.push(merge_room_snapshot(&snap, None, Some(&check)));
        }
        checks.push(check);
    }

    Ok(ResolvedTargetsBundle {
        checks,
        live_rooms,
        errors,
    })
}

fn channel_health(capture: &doudou_cdp::NetworkCaptureBuffer, tab_closed: bool) -> Value {
    let urls = if tab_closed {
        Vec::new()
    } else {
        capture.active_ws_urls()
    };
    let frontier_pc_connected = urls.iter().any(|u| u.contains("frontier-pc"));
    let bytelink_connected = urls.iter().any(|u| u.contains("bytelink"));
    let frontier_im_connected = urls.iter().any(|u| u.contains("frontier-im"));
    json!({
        "frontier_pc_connected": frontier_pc_connected,
        "bytelink_connected": bytelink_connected,
        "frontier_im_connected": frontier_im_connected,
        "active_ws_urls": urls,
    })
}

/// One-shot live status & special-follow readiness check (`live.status`).
pub async fn status(
    session: &Arc<AsyncMutex<ChromeSession>>,
    home: &Path,
    data_root: &Path,
    profile_name: &str,
    params: &Value,
) -> Result<Value> {
    let raw_targets = collect_raw_targets(params);
    let scene = params
        .get("distribution_scene")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(DEFAULT_DISTRIBUTION_SCENE);

    let mut guard = session.lock().await;
    guard
        .ensure_origin(LIVE_WEB_PAGE_URL, LIVE_WEB_PAGE_URL)
        .await?;
    guard.ensure_authenticated(AuthPolicy::FailFast).await?;
    let page = guard.ensure_page().await?;
    let capture = page
        .enable_network_capture(
            LIVE_WS_CAPTURE_PATTERNS
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
        )
        .await?;

    let checked_at = utc_now();
    if !raw_targets.is_empty() {
        let bundle = resolve_and_check_targets(
            &mut guard,
            home,
            data_root,
            profile_name,
            &raw_targets,
            scene,
        )
        .await?;
        let special_follow_count = bundle
            .checks
            .iter()
            .filter(|c| c.is_special_follow == Some(true))
            .count();
        let live_push_enabled_count = bundle
            .checks
            .iter()
            .filter(|c| c.live_push_enabled == Some(true))
            .count();
        let frontier_pc_push_ready_count = bundle
            .checks
            .iter()
            .filter(|c| c.frontier_pc_push_likely)
            .count();
        let channels = channel_health(&capture, page.is_closed());
        return Ok(json!({
            "schema": "doudou.live-status.v1",
            "status": "ok",
            "scope": "targets",
            "checked_at": checked_at,
            "target_count": bundle.checks.len(),
            "live_count": bundle.live_rooms.len(),
            "special_follow_count": special_follow_count,
            "live_push_enabled_count": live_push_enabled_count,
            "frontier_pc_push_ready_count": frontier_pc_push_ready_count,
            "targets": bundle.checks,
            "live_rooms": bundle.live_rooms,
            "errors": bundle.errors,
            "channels": channels,
        }));
    }

    let rooms = fetch_feed_follow_rooms(&mut guard).await?;
    let appointments = fetch_appointments_best_effort(&mut guard).await;
    let channels = channel_health(&capture, page.is_closed());
    Ok(json!({
        "schema": "doudou.live-status.v1",
        "status": "ok",
        "scope": "follow",
        "checked_at": checked_at,
        "live_count": rooms.len(),
        "appointed_owner_count": appointments.len(),
        "live_rooms": rooms,
        "channels": channels,
    }))
}

fn parse_known_live_rooms(params: &Value) -> Option<BTreeMap<String, KnownLiveRoom>> {
    let raw = params.get("known_live_rooms")?;
    if raw.is_null() {
        return None;
    }
    serde_json::from_value::<BTreeMap<String, KnownLiveRoom>>(raw.clone()).ok()
}

fn parse_preresolved_targets(params: &Value) -> Option<Vec<TargetFollowCheck>> {
    let raw = params.get("resolved_targets")?;
    if raw.is_null() {
        return None;
    }
    serde_json::from_value::<Vec<TargetFollowCheck>>(raw.clone()).ok()
}

fn signal_matches_targets(sig: &LivePushSignal, target_uids: &HashSet<String>) -> bool {
    if target_uids.is_empty() {
        return true;
    }
    sig.anchor_uid
        .as_deref()
        .is_some_and(|uid| target_uids.contains(uid))
}

fn snapshot_from_signal(sig: &LivePushSignal) -> Option<LiveRoomSnapshot> {
    let uid = sig.anchor_uid.clone()?;
    Some(LiveRoomSnapshot {
        anchor_uid: uid,
        anchor_sec_uid: sig.anchor_sec_uid.clone(),
        anchor_nickname: sig.anchor_nickname.clone(),
        room_id: sig.room_id.clone(),
        live_url: live_room_url(sig.web_rid.as_deref()).or_else(|| sig.open_url.clone()),
        web_rid: sig.web_rid.clone(),
        title: sig.title.clone().or_else(|| sig.text.clone()),
        live_status: sig.live_status.or(Some(1)),
        room_status: None,
        viewer_count: None,
        user_count_str: None,
        cover_url: sig.image_url.clone(),
        follow_status: None,
    })
}

/// Watch Douyin live-start and live-end events via dual-channel monitoring (`live.watch`):
/// - Fast path: CDP `Network.webSocketFrameReceived` on `TabDomain::Web` (`frontier-pc`,
///   `bytelink100-ws`, and optional `frontier-im` live cards).
/// - Fallback path: periodic `check_user_live_status` (for explicit targets, chunked <=50) or
///   `/webcast/web/feed/follow/` (for all followed anchors), plus `/webcast/room/info_by_user/`
///   enrichment so every emitted event is complete and deduplicated.
pub async fn watch_with_context(
    session: &Arc<AsyncMutex<ChromeSession>>,
    domain_lock: Option<&Arc<AsyncMutex<()>>>,
    identity_ctx: Option<(&Path, &Path, &str)>,
    params: &Value,
) -> Result<Value> {
    let timeout_seconds = params
        .get("timeout_seconds")
        .and_then(Value::as_f64)
        .unwrap_or(30.0)
        .clamp(0.1, 300.0);
    let limit = params
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(20)
        .clamp(1, 500) as usize;
    let include_buffered = params
        .get("include_buffered")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let include_im_cards = params
        .get("include_im_cards")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let emit_initial = params
        .get("emit_initial")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let eager = params.get("eager").and_then(Value::as_bool).unwrap_or(true);
    let explicit_coalesce_ms = params.get("coalesce_ms").and_then(Value::as_u64);
    let since_cursor = params.get("since_cursor").and_then(Value::as_u64);
    let skip_follow_check = params
        .get("skip_follow_check")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let scene = params
        .get("distribution_scene")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(DEFAULT_DISTRIBUTION_SCENE);
    let raw_targets = collect_raw_targets(params);
    let preresolved_targets = parse_preresolved_targets(params);
    let prior_known = parse_known_live_rooms(params);

    let mut events = Vec::new();
    let mut fallback_errors = Vec::new();
    let mut target_checks: Vec<TargetFollowCheck> = Vec::new();
    let mut initial_live_rooms: Vec<LiveRoomSnapshot> = Vec::new();

    let (page, capture, is_fake) = {
        let _web_domain_guard = match domain_lock {
            Some(lock) => Some(lock.lock().await),
            None => None,
        };
        let mut guard = session.lock().await;
        let is_fake = guard.mode() == SessionMode::Fake;
        guard
            .ensure_origin(LIVE_WEB_PAGE_URL, LIVE_WEB_PAGE_URL)
            .await?;
        guard.ensure_authenticated(AuthPolicy::FailFast).await?;
        let page = guard.ensure_page().await?;
        let buf = page
            .enable_network_capture(
                LIVE_WS_CAPTURE_PATTERNS
                    .iter()
                    .map(|s| (*s).to_owned())
                    .collect(),
            )
            .await?;

        if let Some(prev_targets) = preresolved_targets.filter(|_| skip_follow_check) {
            target_checks = prev_targets;
        } else if !raw_targets.is_empty() {
            let (home, data_root, profile_name) = identity_ctx.ok_or_else(|| {
                DoudouError::new(
                    "INTERNAL_ERROR",
                    "live.watch target resolution requires profile context.",
                )
            })?;
            let bundle = resolve_and_check_targets(
                &mut guard,
                home,
                data_root,
                profile_name,
                &raw_targets,
                scene,
            )
            .await?;
            target_checks = bundle.checks;
            initial_live_rooms = bundle.live_rooms;
            fallback_errors.extend(bundle.errors);
        } else if prior_known.is_none() {
            match fetch_feed_follow_rooms(&mut guard).await {
                Ok(rooms) => initial_live_rooms = rooms,
                Err(err) => fallback_errors.push(json!({
                    "stage": "initial_feed_follow",
                    "code": err.code,
                    "message": err.message,
                })),
            }
        }

        (page, buf, is_fake)
    };

    let min_poll_secs = if is_fake { 0.05 } else { 5.0 };
    let poll_interval_seconds = params
        .get("poll_interval_seconds")
        .and_then(Value::as_f64)
        .unwrap_or(20.0)
        .clamp(min_poll_secs, 120.0);
    let coalesce_ms = explicit_coalesce_ms
        .unwrap_or(if is_fake { 0 } else { 100 })
        .min(5_000);

    let scope = if !raw_targets.is_empty() || !target_checks.is_empty() {
        "targets"
    } else {
        "follow"
    };
    let check_by_uid: HashMap<String, TargetFollowCheck> = target_checks
        .iter()
        .map(|c| (c.uid.clone(), c.clone()))
        .collect();
    let target_uids_vec: Vec<String> = target_checks.iter().map(|c| c.uid.clone()).collect();
    let target_uids_set: HashSet<String> = target_uids_vec.iter().cloned().collect();

    let mut state = match prior_known {
        Some(known) => LiveMonitorState::from_known_rooms(known),
        None => LiveMonitorState::new(),
    };

    let boot_now = utc_now();
    for room in &initial_live_rooms {
        if emit_initial {
            if let Some(ev) = state.observe_started(
                room,
                if scope == "targets" {
                    "initial_check_user_live_status"
                } else {
                    "initial_feed_follow"
                },
                &boot_now,
                None,
                Some("initial_live_snapshot"),
                check_by_uid.get(&room.anchor_uid),
            ) {
                events.push(ev);
            }
        } else {
            state.seed_baseline(room);
        }
    }

    let mut cursor = match since_cursor {
        Some(c) => c,
        None if include_buffered => 0,
        None => capture.ws_cursor(),
    };
    let start_instant = tokio::time::Instant::now();
    let deadline = start_instant + Duration::from_secs_f64(timeout_seconds);
    let poll_interval = Duration::from_secs_f64(poll_interval_seconds);
    // If we already ran the initial snapshot in this call, schedule the next fallback poll one
    // full `poll_interval` from now; on subsequent `--follow` windows (`skip_follow_check`), run
    // the first fallback poll after `poll_interval` (or immediately if `timeout < poll_interval`
    // and we still want at least one fallback check before timeout? Schedule at `poll_interval`
    // capped only when continuing a follow cycle).
    let mut next_poll_at = start_instant + poll_interval;
    let mut flush_deadline: Option<tokio::time::Instant> = if eager && !events.is_empty() {
        Some((start_instant + Duration::from_millis(coalesce_ms)).min(deadline))
    } else {
        None
    };

    let mut frames_inspected: usize = 0;
    let mut gap_detected = false;
    let mut oldest_cursor: Option<u64> = None;
    let mut dropped_frames: u64 = 0;
    let mut fallback_poll_count: usize = 0;
    let mut last_fallback_at: Option<String> = None;

    if events.len() < limit {
        loop {
            // 1. Drain fast-path WebSocket frames.
            let batch = capture.ws_frames_since_checked(cursor);
            if oldest_cursor.is_none() {
                oldest_cursor = Some(batch.oldest_cursor);
            }
            if batch.gap_detected {
                if !gap_detected {
                    oldest_cursor = Some(batch.oldest_cursor);
                }
                gap_detected = true;
                dropped_frames = dropped_frames.saturating_add(batch.dropped_frames);
            }

            let mut hit_limit = false;
            for (seq, frame) in batch.frames {
                cursor = seq.saturating_add(1);
                frames_inspected += 1;
                if frame.opcode != 2 {
                    continue;
                }

                let mut parsed_signals: Vec<LivePushSignal> = Vec::new();
                if frame.url.contains("frontier-pc") {
                    if let Ok(Some(sig)) = parse_frontier_pc_live_push(&frame.payload) {
                        parsed_signals.push(sig);
                    }
                } else if frame.url.contains("bytelink") {
                    if let Ok(sigs) = parse_bytelink_distribution_status(&frame.payload) {
                        parsed_signals.extend(sigs);
                    }
                } else if include_im_cards && frame.url.contains("frontier-im") {
                    if let Ok(Some(im_ev)) = parse_frontier_push_notify(&frame.payload)
                        && let Some(sig) = parse_im_live_share_signal(&im_ev)
                    {
                        parsed_signals.push(sig);
                    }
                } else if frame.url.is_empty() {
                    if let Ok(Some(sig)) = parse_frontier_pc_live_push(&frame.payload) {
                        parsed_signals.push(sig);
                    } else if let Ok(sigs) = parse_bytelink_distribution_status(&frame.payload)
                        && !sigs.is_empty()
                    {
                        parsed_signals.extend(sigs);
                    } else if include_im_cards
                        && let Ok(Some(im_ev)) = parse_frontier_push_notify(&frame.payload)
                        && let Some(sig) = parse_im_live_share_signal(&im_ev)
                    {
                        parsed_signals.push(sig);
                    }
                }

                for sig in parsed_signals {
                    if !signal_matches_targets(&sig, &target_uids_set) {
                        continue;
                    }
                    match sig.kind {
                        LiveSignalKind::Started => {
                            let Some(mut snap) = snapshot_from_signal(&sig) else {
                                continue;
                            };
                            let needs_verify_or_enrich = sig.source == "im_live_card"
                                || snap.web_rid.is_none()
                                || snap.title.is_none()
                                || snap.anchor_nickname.is_none();
                            if needs_verify_or_enrich && !page.is_closed() {
                                let _web_domain_guard = match domain_lock {
                                    Some(lock) => Some(lock.lock().await),
                                    None => None,
                                };
                                let mut guard = session.lock().await;
                                match fetch_room_info_best_effort(&mut guard, &snap.anchor_uid)
                                    .await
                                {
                                    Ok(Some(rich)) => {
                                        snap = merge_room_snapshot(
                                            &snap,
                                            Some(&rich),
                                            check_by_uid.get(&snap.anchor_uid),
                                        );
                                    }
                                    Ok(None) if sig.source == "im_live_card" => {
                                        // Stale or ended shared live card in IM: reject to prevent false positives.
                                        continue;
                                    }
                                    Ok(None) | Err(_) => {
                                        snap = merge_room_snapshot(
                                            &snap,
                                            None,
                                            check_by_uid.get(&snap.anchor_uid),
                                        );
                                    }
                                }
                            } else {
                                snap = merge_room_snapshot(
                                    &snap,
                                    None,
                                    check_by_uid.get(&snap.anchor_uid),
                                );
                            }

                            if let Some(mut ev) = state.observe_started(
                                &snap,
                                &sig.source,
                                &frame.timestamp,
                                sig.event_time_ms,
                                sig.raw_event_type.as_deref(),
                                check_by_uid.get(&snap.anchor_uid),
                            ) {
                                if let Some(obj) = ev.as_object_mut() {
                                    obj.insert("cursor".to_owned(), json!(seq));
                                    if let Some(cid) = sig.conversation_id {
                                        obj.insert("conversation_id".to_owned(), json!(cid));
                                    }
                                    if let Some(mid) = sig.message_id {
                                        obj.insert("message_id".to_owned(), json!(mid));
                                    }
                                }
                                events.push(ev);
                                if eager && flush_deadline.is_none() {
                                    flush_deadline = Some(
                                        (tokio::time::Instant::now()
                                            + Duration::from_millis(coalesce_ms))
                                        .min(deadline),
                                    );
                                }
                                if events.len() >= limit {
                                    hit_limit = true;
                                    break;
                                }
                            }
                        }
                        LiveSignalKind::Ended => {
                            let Some(uid) = sig.anchor_uid.as_deref() else {
                                continue;
                            };
                            if let Some(mut ev) = state.observe_ended(
                                uid,
                                sig.room_id.as_deref(),
                                &sig.source,
                                &frame.timestamp,
                                sig.event_time_ms,
                                sig.raw_event_type.as_deref(),
                            ) {
                                if let Some(obj) = ev.as_object_mut() {
                                    obj.insert("cursor".to_owned(), json!(seq));
                                }
                                events.push(ev);
                                if eager && flush_deadline.is_none() {
                                    flush_deadline = Some(
                                        (tokio::time::Instant::now()
                                            + Duration::from_millis(coalesce_ms))
                                        .min(deadline),
                                    );
                                }
                                if events.len() >= limit {
                                    hit_limit = true;
                                    break;
                                }
                            }
                        }
                    }
                }
                if hit_limit {
                    break;
                }
            }
            if !hit_limit {
                cursor = batch.next_cursor;
            }
            if hit_limit {
                break;
            }

            // 2. Run scheduled fallback poll to guarantee zero misses.
            let now = tokio::time::Instant::now();
            if now >= next_poll_at && !page.is_closed() {
                next_poll_at = now + poll_interval;
                let poll_ts = utc_now();
                fallback_poll_count += 1;
                last_fallback_at = Some(poll_ts.clone());

                let _web_domain_guard = match domain_lock {
                    Some(lock) => Some(lock.lock().await),
                    None => None,
                };
                let mut guard = session.lock().await;

                if scope == "targets" {
                    match fetch_batch_live_status(&mut guard, &target_uids_vec, scene).await {
                        Ok(live_map) => {
                            let live_uids: HashSet<String> = live_map.keys().cloned().collect();
                            for (uid, base_snap) in live_map {
                                let already_known_same =
                                    state.known_rooms().get(&uid).is_some_and(|k| {
                                        base_snap
                                            .room_id
                                            .as_deref()
                                            .is_some_and(|rid| k.room_id == rid)
                                    });
                                let full_snap = if already_known_same {
                                    merge_room_snapshot(&base_snap, None, check_by_uid.get(&uid))
                                } else {
                                    let rich = fetch_room_info_best_effort(&mut guard, &uid)
                                        .await
                                        .ok()
                                        .flatten();
                                    merge_room_snapshot(
                                        &base_snap,
                                        rich.as_ref(),
                                        check_by_uid.get(&uid),
                                    )
                                };
                                if let Some(ev) = state.observe_started(
                                    &full_snap,
                                    "poll_check_user_live_status",
                                    &poll_ts,
                                    None,
                                    Some("fallback_poll"),
                                    check_by_uid.get(&uid),
                                ) {
                                    events.push(ev);
                                }
                            }
                            let ended = state.reconcile_offline(
                                &live_uids,
                                Some(&target_uids_set),
                                "poll_check_user_live_status",
                                &poll_ts,
                            );
                            events.extend(ended);
                        }
                        Err(err) => {
                            fallback_errors.push(json!({
                                "stage": "fallback_check_user_live_status",
                                "at": poll_ts,
                                "code": err.code,
                                "message": err.message,
                            }));
                        }
                    }
                } else {
                    match fetch_feed_follow_rooms(&mut guard).await {
                        Ok(rooms) => {
                            let live_uids: HashSet<String> =
                                rooms.iter().map(|r| r.anchor_uid.clone()).collect();
                            for room in rooms {
                                if let Some(ev) = state.observe_started(
                                    &room,
                                    "poll_feed_follow",
                                    &poll_ts,
                                    None,
                                    Some("fallback_poll"),
                                    None,
                                ) {
                                    events.push(ev);
                                }
                            }
                            let ended = state.reconcile_offline(
                                &live_uids,
                                None,
                                "poll_feed_follow",
                                &poll_ts,
                            );
                            events.extend(ended);
                        }
                        Err(err) => {
                            fallback_errors.push(json!({
                                "stage": "fallback_feed_follow",
                                "at": poll_ts,
                                "code": err.code,
                                "message": err.message,
                            }));
                        }
                    }
                }

                if !events.is_empty() && eager && flush_deadline.is_none() {
                    flush_deadline = Some(
                        (tokio::time::Instant::now() + Duration::from_millis(coalesce_ms))
                            .min(deadline),
                    );
                }
                if events.len() >= limit {
                    events.truncate(limit);
                    break;
                }
            }

            if eager && !events.is_empty() && coalesce_ms == 0 {
                break;
            }
            if page.is_closed() {
                break;
            }
            let now = tokio::time::Instant::now();
            let effective_deadline = flush_deadline.map_or(deadline, |fd| fd.min(deadline));
            if now >= effective_deadline {
                break;
            }
            let next_wakeup = effective_deadline.min(next_poll_at);
            let remaining = next_wakeup.saturating_duration_since(now);
            capture
                .wait_ws_since(cursor, remaining.min(Duration::from_millis(250)))
                .await;
        }
    }

    let tab_closed = page.is_closed();
    let mut channels = channel_health(&capture, tab_closed);
    if let Some(obj) = channels.as_object_mut() {
        obj.insert("fallback_poll_count".to_owned(), json!(fallback_poll_count));
        obj.insert("last_fallback_at".to_owned(), json!(last_fallback_at));
        obj.insert(
            "poll_interval_seconds".to_owned(),
            json!(poll_interval_seconds),
        );
        obj.insert("include_im_cards".to_owned(), json!(include_im_cards));
    }

    Ok(json!({
        "status": "ok",
        "scope": scope,
        "event_count": events.len(),
        "frames_inspected": frames_inspected,
        "next_cursor": cursor,
        "oldest_cursor": oldest_cursor.unwrap_or(cursor),
        "gap_detected": gap_detected,
        "dropped_frames": dropped_frames,
        "tab_closed": tab_closed,
        "target_checks": target_checks,
        "known_live_rooms": state.known_rooms(),
        "channels": channels,
        "fallback_errors": fallback_errors,
        "events": events,
    }))
}
