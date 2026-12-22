//! User identity normalization, merging, caching, and recursive enrichment.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::error::Result;
use crate::io::{atomic_write_json, read_json, utc_now};
use crate::paths::{CURRENT_IDENTITY_SCHEMA, profile_paths};

pub const IDENTITY_FIELDS: &[&str] = &[
    "uid",
    "sec_uid",
    "unique_id",
    "nickname",
    "remark_name",
    "display_name",
];

const IDENTITY_KEYS: &[&str] = &[
    "sender",
    "author",
    "user",
    "mention",
    "mentions",
    "reference_user",
    "source_users",
    "joined_users",
    "participants",
    "members",
    "mentioned_users",
];

const IDENTITY_CONTAINER_KEYS: &[&str] = &[
    "candidates",
    "comments",
    "conversations",
    "messages",
    "records",
    "replies",
    "reply",
    "videos",
];

fn opt_text(value: Option<&Value>) -> Option<String> {
    match value {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.is_empty() => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Number(n)) => Some(n.to_string()),
        Some(Value::Bool(b)) => Some(b.to_string()),
        Some(other) => Some(other.to_string()),
    }
}

fn first_text(map: &Map<String, Value>, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|k| opt_text(map.get(*k)))
}

/// Normalize a raw user object into a `doudou.user-identity.v1` record.
pub fn normalize_identity(value: Option<&Value>, source: &str) -> Value {
    let empty = Map::new();
    let raw = value.and_then(Value::as_object).unwrap_or(&empty);
    let uid = first_text(raw, &["uid", "user_id", "userId"]);
    let sec_uid = first_text(raw, &["sec_uid", "secUid", "sec_user_id"]);
    let unique_id = first_text(raw, &["unique_id", "uniqueId"]);
    let nickname = first_text(raw, &["nickname", "nick_name", "name"]);
    let remark_name = first_text(raw, &["remark_name", "remarkName", "alias"]);
    let display_name = opt_text(raw.get("display_name"))
        .or_else(|| remark_name.clone())
        .or_else(|| nickname.clone())
        .or_else(|| unique_id.clone());

    let pairs: [(&str, Option<String>); 6] = [
        ("uid", uid),
        ("sec_uid", sec_uid),
        ("unique_id", unique_id),
        ("nickname", nickname),
        ("remark_name", remark_name),
        ("display_name", display_name),
    ];

    let available: Vec<&str> = pairs
        .iter()
        .filter_map(|(k, v)| v.as_ref().map(|_| *k))
        .collect();
    let missing: Vec<&str> = pairs
        .iter()
        .filter_map(|(k, v)| if v.is_none() { Some(*k) } else { None })
        .collect();
    let complete = ["uid", "sec_uid", "unique_id", "nickname"]
        .iter()
        .all(|k| available.contains(k));

    let existing_enrichment = raw.get("enrichment").and_then(Value::as_object);
    let sources: Vec<String> = existing_enrichment
        .and_then(|e| e.get("sources"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                .collect::<Vec<_>>()
        })
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| vec![source.to_owned()]);
    let updated_at = existing_enrichment
        .and_then(|e| e.get("updated_at"))
        .and_then(Value::as_str)
        .map_or_else(utc_now, ToOwned::to_owned);

    let mut out = Map::new();
    out.insert("schema".to_owned(), json!(CURRENT_IDENTITY_SCHEMA));
    for (k, v) in pairs {
        out.insert(k.to_owned(), v.map_or(Value::Null, Value::String));
    }
    out.insert(
        "enrichment".to_owned(),
        json!({
            "status": if complete { "complete" } else { "partial" },
            "sources": sources,
            "available_fields": available,
            "missing_fields": missing,
            "updated_at": updated_at,
        }),
    );
    Value::Object(out)
}

fn explicit_custom_display_name(value: Option<&Value>) -> Option<String> {
    let raw = value.and_then(Value::as_object)?;
    let dn = opt_text(raw.get("display_name"))?;
    let natural = first_text(raw, &["remark_name", "remarkName", "alias"])
        .or_else(|| first_text(raw, &["nickname", "nick_name", "name"]))
        .or_else(|| first_text(raw, &["unique_id", "uniqueId"]));
    (Some(dn.as_str()) != natural.as_deref()).then_some(dn)
}

/// Merge a candidate identity onto an existing identity, preferring non-null candidate fields
/// and recomputing `display_name` according to `remark_name > nickname > unique_id` unless an
/// explicit custom `display_name` override was provided.
pub fn merge_identity(current: Option<&Value>, candidate: Option<&Value>) -> Value {
    let left = normalize_identity(current, "existing");
    let right = normalize_identity(candidate, "candidate");
    let mut merged = Map::new();
    for key in IDENTITY_FIELDS {
        if *key == "display_name" {
            continue;
        }
        let chosen = opt_text(right.get(*key)).or_else(|| opt_text(left.get(*key)));
        merged.insert((*key).to_owned(), chosen.map_or(Value::Null, Value::String));
    }
    if let Some(custom_dn) =
        explicit_custom_display_name(candidate).or_else(|| explicit_custom_display_name(current))
    {
        merged.insert("display_name".to_owned(), Value::String(custom_dn));
    }
    let mut seen = HashSet::new();
    let mut sources = Vec::new();
    for src in [current, candidate].into_iter().flatten() {
        if let Some(arr) = src
            .get("enrichment")
            .and_then(|e| e.get("sources"))
            .and_then(Value::as_array)
        {
            for item in arr {
                if let Some(s) = item.as_str()
                    && seen.insert(s.to_owned())
                {
                    sources.push(s.to_owned());
                }
            }
        }
    }
    let primary_source = sources.first().map_or("merged", String::as_str);
    let mut value = normalize_identity(Some(&Value::Object(merged)), primary_source);
    let final_sources = if sources.is_empty() {
        vec!["merged".to_owned()]
    } else {
        sources
    };
    if let Some(enr) = value.get_mut("enrichment").and_then(Value::as_object_mut) {
        enr.insert("sources".to_owned(), json!(final_sources));
    }

    if let Some(curr) = current {
        let same_fields = IDENTITY_FIELDS
            .iter()
            .all(|k| curr.get(*k) == value.get(*k));
        let curr_sources: Vec<String> = curr
            .get("enrichment")
            .and_then(|e| e.get("sources"))
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        if same_fields
            && curr_sources == final_sources
            && let Some(curr_enr) = curr.get("enrichment")
            && let Some(obj) = value.as_object_mut()
        {
            obj.insert("enrichment".to_owned(), curr_enr.clone());
        }
    }
    value
}

fn immutable_ids_conflict(left: &Value, right: &Value) -> bool {
    if let (Some(uid_a), Some(uid_b)) = (opt_text(left.get("uid")), opt_text(right.get("uid")))
        && uid_a != uid_b
    {
        return true;
    }
    if let (Some(sec_a), Some(sec_b)) = (
        opt_text(left.get("sec_uid")),
        opt_text(right.get("sec_uid")),
    ) && sec_a != sec_b
    {
        return true;
    }
    false
}

/// Return true if two identity records share any non-empty `uid`, `sec_uid`, or `unique_id`
/// without conflicting on an immutable identifier (`uid` or `sec_uid`).
pub fn identity_matches(left: &Value, right: &Value) -> bool {
    if immutable_ids_conflict(left, right) {
        return false;
    }
    ["uid", "sec_uid", "unique_id"].iter().any(|key| {
        matches!(
            (opt_text(left.get(*key)), opt_text(right.get(*key))),
            (Some(a), Some(b)) if a == b
        )
    })
}

/// Per-profile persistent identity cache stored at `message/profiles/<profile>/identities/index.json`.
#[derive(Debug, Clone)]
pub struct IdentityCache {
    filename: PathBuf,
    pub records: Vec<Value>,
    by_uid: HashMap<String, Vec<usize>>,
    by_sec_uid: HashMap<String, Vec<usize>>,
    by_unique_id: HashMap<String, Vec<usize>>,
    dirty: bool,
}

impl IdentityCache {
    /// Load the identity cache for `profile`, creating an empty cache if absent.
    pub fn load(home: &Path, data_root: &Path, profile: &str) -> Result<Self> {
        let filename = profile_paths(home, data_root, profile)?
            .identities
            .join("index.json");
        let existing = read_json(&filename, true)?;
        let records = existing
            .and_then(|v| v.get("identities").cloned())
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default();
        let mut cache = Self {
            filename,
            by_uid: HashMap::with_capacity(records.len()),
            by_sec_uid: HashMap::with_capacity(records.len()),
            by_unique_id: HashMap::with_capacity(records.len()),
            records,
            dirty: false,
        };
        for idx in 0..cache.records.len() {
            cache.index_record(idx);
        }
        Ok(cache)
    }

    fn push_index_slot(slots: &mut Vec<usize>, idx: usize) {
        if let Err(pos) = slots.binary_search(&idx) {
            slots.insert(pos, idx);
        }
    }

    fn index_record(&mut self, idx: usize) {
        let record = &self.records[idx];
        if let Some(uid) = opt_text(record.get("uid")) {
            Self::push_index_slot(self.by_uid.entry(uid).or_default(), idx);
        }
        if let Some(sec_uid) = opt_text(record.get("sec_uid")) {
            Self::push_index_slot(self.by_sec_uid.entry(sec_uid).or_default(), idx);
        }
        if let Some(unique_id) = opt_text(record.get("unique_id")) {
            Self::push_index_slot(
                self.by_unique_id
                    .entry(unique_id.to_lowercase())
                    .or_default(),
                idx,
            );
        }
    }

    fn rebuild_indices(&mut self) {
        self.by_uid.clear();
        self.by_sec_uid.clear();
        self.by_unique_id.clear();
        for idx in 0..self.records.len() {
            self.index_record(idx);
        }
    }

    fn slots_have_pairwise_conflict(&self, slots: &[usize]) -> bool {
        for i in 0..slots.len() {
            for j in (i + 1)..slots.len() {
                if immutable_ids_conflict(&self.records[slots[i]], &self.records[slots[j]]) {
                    return true;
                }
            }
        }
        false
    }

    /// Clear a recycled `unique_id` from any older conflicting account once an authoritative record
    /// (`uid` or `sec_uid` present) claims that handle, re-normalizing the evicted record so
    /// `enrichment.status` transitions back to `"partial"` and `display_name` falls back to
    /// `remark_name > nickname > null`.
    fn evict_recycled_unique_id(&mut self, winner_idx: usize) -> bool {
        let winner = &self.records[winner_idx];
        let has_authoritative_id =
            opt_text(winner.get("uid")).is_some() || opt_text(winner.get("sec_uid")).is_some();
        let Some(handle) = opt_text(winner.get("unique_id")) else {
            return false;
        };
        if !has_authoritative_id {
            return false;
        }
        let handle_lower = handle.to_lowercase();
        let winner_snapshot = winner.clone();
        let mut evicted = false;
        for (idx, rec) in self.records.iter_mut().enumerate() {
            if idx == winner_idx {
                continue;
            }
            let same_handle =
                opt_text(rec.get("unique_id")).is_some_and(|u| u.to_lowercase() == handle_lower);
            if same_handle && immutable_ids_conflict(rec, &winner_snapshot) {
                let custom_dn = explicit_custom_display_name(Some(rec));
                if let Some(obj) = rec.as_object_mut() {
                    obj.insert("unique_id".to_owned(), Value::Null);
                    match custom_dn {
                        Some(custom) => {
                            obj.insert("display_name".to_owned(), Value::String(custom));
                        }
                        None => {
                            obj.insert("display_name".to_owned(), Value::Null);
                        }
                    }
                    if let Some(enr) = obj.get_mut("enrichment").and_then(Value::as_object_mut) {
                        enr.remove("updated_at");
                    }
                }
                *rec = normalize_identity(Some(rec), "evict");
                evicted = true;
            }
        }
        evicted
    }

    /// Find all record indices matching `uid`, `sec_uid`, or case-insensitive `unique_id` in
    /// ascending order, anchoring strictly on authoritative immutable (`uid`/`sec_uid`) matches
    /// first so a mutable `by_unique_id` hit on an older handle owner can never evict or corrupt
    /// an authoritative `uid`/`sec_uid` match.
    fn find_matching_indices(&self, candidate: &Value) -> Vec<usize> {
        let mut auth_indices = Vec::new();
        if let Some(uid) = opt_text(candidate.get("uid"))
            && let Some(slots) = self.by_uid.get(&uid)
        {
            auth_indices.extend_from_slice(slots);
        }
        if let Some(sec_uid) = opt_text(candidate.get("sec_uid"))
            && let Some(slots) = self.by_sec_uid.get(&sec_uid)
        {
            auth_indices.extend_from_slice(slots);
        }
        auth_indices.sort_unstable();
        auth_indices.dedup();
        auth_indices.retain(|&idx| !immutable_ids_conflict(&self.records[idx], candidate));
        if self.slots_have_pairwise_conflict(&auth_indices) {
            return Vec::new();
        }

        let mut handle_indices = Vec::new();
        if let Some(unique_id) = opt_text(candidate.get("unique_id"))
            && let Some(slots) = self.by_unique_id.get(&unique_id.to_lowercase())
        {
            handle_indices.extend_from_slice(slots);
        }
        handle_indices.sort_unstable();
        handle_indices.dedup();
        handle_indices.retain(|&idx| {
            !auth_indices.contains(&idx) && !immutable_ids_conflict(&self.records[idx], candidate)
        });
        if !auth_indices.is_empty() {
            handle_indices.retain(|&h| {
                auth_indices
                    .iter()
                    .all(|&a| !immutable_ids_conflict(&self.records[a], &self.records[h]))
            });
        }
        if self.slots_have_pairwise_conflict(&handle_indices) {
            handle_indices.clear();
        }

        let mut indices = auth_indices;
        indices.extend(handle_indices);
        indices.sort_unstable();
        indices.dedup();
        indices
    }

    /// Look up a cached identity by exact `sec_uid` in O(1) time.
    pub fn get_by_sec_uid(&self, sec_uid: &str) -> Option<&Value> {
        let idx = *self.by_sec_uid.get(sec_uid)?.first()?;
        self.records.get(idx)
    }

    /// Merge `value` into the cache and return the updated normalized record.
    ///
    /// When `value` bridges two previously separate partial records (e.g. `{uid}` and
    /// `{sec_uid, unique_id}`), folds all matched records into the primary entry and compacts
    /// duplicate slots so indices never shadow or split fields.
    pub fn merge(&mut self, value: &Value, source: &str) -> Value {
        let candidate = normalize_identity(Some(value), source);
        let matches = self.find_matching_indices(&candidate);
        if let Some(&primary_idx) = matches.first() {
            let mut combined = self.records[primary_idx].clone();
            for &other_idx in &matches[1..] {
                combined = merge_identity(Some(&self.records[other_idx]), Some(&combined));
            }
            let updated = merge_identity(Some(&combined), Some(&candidate));
            if matches.len() > 1 {
                self.records[primary_idx] = updated.clone();
                for &remove_idx in matches[1..].iter().rev() {
                    self.records.remove(remove_idx);
                }
                let _ = self.evict_recycled_unique_id(primary_idx);
                self.rebuild_indices();
                self.dirty = true;
                return updated;
            }
            let record_changed = self.records[primary_idx] != updated;
            let keys_changed = record_changed
                && ["uid", "sec_uid", "unique_id"].iter().any(|k| {
                    opt_text(self.records[primary_idx].get(*k)) != opt_text(updated.get(*k))
                });
            if record_changed {
                self.records[primary_idx] = updated;
            }
            let evicted = self.evict_recycled_unique_id(primary_idx);
            if keys_changed || evicted {
                self.rebuild_indices();
                self.dirty = true;
            } else if record_changed {
                self.index_record(primary_idx);
                self.dirty = true;
            }
            return self.records[primary_idx].clone();
        }
        let idx = self.records.len();
        self.records.push(candidate.clone());
        if self.evict_recycled_unique_id(idx) {
            self.rebuild_indices();
        } else {
            self.index_record(idx);
        }
        self.dirty = true;
        candidate
    }

    /// Enrich `value` from matching cached records without mutating the cache.
    pub fn enrich(&self, value: &Value, source: &str) -> Value {
        let candidate = normalize_identity(Some(value), source);
        let matches = self.find_matching_indices(&candidate);
        if matches.is_empty() {
            return candidate;
        }
        let mut combined = self.records[matches[0]].clone();
        for &other_idx in &matches[1..] {
            combined = merge_identity(Some(&self.records[other_idx]), Some(&combined));
        }
        merge_identity(Some(&combined), Some(&candidate))
    }

    /// Look up a unique cached identity matching `unique_id` (case-insensitive) with a `sec_uid`,
    /// failing closed (`None`) if multiple cached accounts with conflicting immutable IDs share `unique_id`
    /// (even if only one of them currently carries a `sec_uid`).
    pub fn exact_unique_id(&self, unique_id: &str) -> Option<Value> {
        let needle = unique_id.trim().to_lowercase();
        if needle.is_empty() {
            return None;
        }
        let slots = self.by_unique_id.get(&needle)?;
        if slots.is_empty() || self.slots_have_pairwise_conflict(slots) {
            return None;
        }
        let mut combined = self.records[slots[0]].clone();
        for &idx in &slots[1..] {
            combined = merge_identity(Some(&self.records[idx]), Some(&combined));
        }
        opt_text(combined.get("sec_uid")).map(|_| combined)
    }

    /// Atomically persist the sorted cache to disk when modified (or not yet created).
    pub fn save(&self) -> Result<()> {
        if !self.dirty && self.filename.is_file() {
            return Ok(());
        }
        let mut sorted = self.records.clone();
        sorted.sort_by_cached_key(|v| {
            (
                opt_text(v.get("sec_uid")).unwrap_or_default(),
                opt_text(v.get("uid")).unwrap_or_default(),
                opt_text(v.get("unique_id")).unwrap_or_default(),
            )
        });
        let doc = json!({
            "schema": "doudou.identity-cache.v1",
            "updated_at": utc_now(),
            "count": sorted.len(),
            "identities": sorted,
        });
        atomic_write_json(&self.filename, &doc, None)
    }
}

/// Recursively enrich known identity fields in a JSON value using `cache`.
pub fn enrich_known_identities(value: &Value, cache: &IdentityCache, source: &str) -> Value {
    match value {
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| enrich_known_identities(item, cache, source))
                .collect(),
        ),
        Value::Object(map) => {
            let mut output = map.clone();
            let has_id = ["uid", "sec_uid", "unique_id", "secUid"]
                .iter()
                .any(|k| opt_text(output.get(*k)).is_some());
            let is_non_identity_schema = output
                .get("schema")
                .and_then(Value::as_str)
                .is_some_and(|s| s != CURRENT_IDENTITY_SCHEMA);
            if has_id && !is_non_identity_schema {
                let enriched = cache.enrich(&Value::Object(output.clone()), source);
                if let Value::Object(enriched_map) = enriched {
                    for (k, v) in enriched_map {
                        output.insert(k, v);
                    }
                }
            }
            for key in IDENTITY_KEYS {
                if let Some(child) = output.get(*key).cloned() {
                    output.insert(
                        (*key).to_owned(),
                        enrich_known_identities(&child, cache, source),
                    );
                }
            }
            for key in IDENTITY_CONTAINER_KEYS {
                if let Some(child) = output.get(*key).cloned() {
                    output.insert(
                        (*key).to_owned(),
                        enrich_known_identities(&child, cache, source),
                    );
                }
            }
            if let Some(sys) = output.get("system_event").cloned()
                && sys.is_object()
            {
                output.insert(
                    "system_event".to_owned(),
                    enrich_known_identities(&sys, cache, source),
                );
            }
            if let Some(Value::Object(props)) = output.get("property_list").cloned() {
                let mut enriched_props = serde_json::Map::with_capacity(props.len());
                for (reaction_key, bucket) in props {
                    let enriched_bucket = match bucket {
                        Value::Array(items) => Value::Array(
                            items
                                .iter()
                                .map(|item| enrich_known_identities(item, cache, source))
                                .collect(),
                        ),
                        Value::Object(mut bucket_map) => {
                            if let Some(Value::Array(items)) = bucket_map.get("items").cloned() {
                                bucket_map.insert(
                                    "items".to_owned(),
                                    Value::Array(
                                        items
                                            .iter()
                                            .map(|item| {
                                                enrich_known_identities(item, cache, source)
                                            })
                                            .collect(),
                                    ),
                                );
                            }
                            Value::Object(bucket_map)
                        }
                        other => other,
                    };
                    enriched_props.insert(reaction_key, enriched_bucket);
                }
                output.insert("property_list".to_owned(), Value::Object(enriched_props));
            }
            Value::Object(output)
        }
        other => other.clone(),
    }
}

/// Collect unique `sec_uid` values in encounter order from all identity fields inside `value`.
pub fn known_identity_sec_uids(value: &Value) -> Vec<String> {
    fn visit(
        current: &Value,
        identity_context: bool,
        seen: &mut HashSet<String>,
        out: &mut Vec<String>,
    ) {
        match current {
            Value::Array(items) => {
                for item in items {
                    visit(item, identity_context, seen, out);
                }
            }
            Value::Object(map) => {
                if identity_context
                    && let Some(sec_uid) = opt_text(map.get("sec_uid"))
                    && seen.insert(sec_uid.clone())
                {
                    out.push(sec_uid);
                }
                for key in IDENTITY_KEYS {
                    if let Some(child) = map.get(*key) {
                        visit(child, true, seen, out);
                    }
                }
                for key in IDENTITY_CONTAINER_KEYS {
                    if let Some(child) = map.get(*key) {
                        visit(child, false, seen, out);
                    }
                }
                if let Some(sys) = map.get("system_event")
                    && sys.is_object()
                {
                    visit(sys, false, seen, out);
                }
                if let Some(Value::Object(props)) = map.get("property_list") {
                    for bucket in props.values() {
                        match bucket {
                            Value::Array(items) => {
                                for item in items {
                                    visit(item, true, seen, out);
                                }
                            }
                            Value::Object(bucket_map) => {
                                if let Some(items) = bucket_map.get("items") {
                                    visit(items, true, seen, out);
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            _ => {}
        }
    }
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    visit(value, false, &mut seen, &mut out);
    out
}

/// Enrich sender, mention, and referenced-message user identities across a batch of messages.
pub fn enrich_message_identities(
    messages: &[Value],
    cache: &IdentityCache,
    source: &str,
    reference_catalog: &[Value],
) -> Vec<Value> {
    let mut catalog: BTreeMap<String, &Value> = BTreeMap::new();
    for item in reference_catalog.iter().chain(messages.iter()) {
        if let Some(mid) = opt_text(item.get("message_id")) {
            catalog.insert(mid, item);
        }
    }
    let mut output = Vec::with_capacity(messages.len());
    for message in messages {
        let mut obj = message.as_object().cloned().unwrap_or_else(Map::new);
        let mut mentions: Vec<Value> = obj
            .get("mentioned_users")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if let Some(rich) = obj
            .get("content")
            .and_then(|c| c.get("richTextInfos"))
            .and_then(Value::as_array)
        {
            for item in rich {
                let info_type = item.get("infoType").and_then(Value::as_i64).unwrap_or(0);
                if matches!(info_type, 1 | 6)
                    && let Some(uid) = item.get("info").and_then(|i| opt_text(i.get("uid")))
                {
                    mentions.push(json!({ "uid": uid }));
                }
            }
        }
        let mut merged_mentions: Vec<Value> = Vec::new();
        for mention in &mentions {
            let candidate = cache.enrich(mention, &format!("{source}-mention"));
            if let Some(existing) = merged_mentions
                .iter_mut()
                .find(|ex| identity_matches(ex, &candidate))
            {
                *existing = merge_identity(Some(existing), Some(&candidate));
            } else {
                merged_mentions.push(candidate);
            }
        }
        if !merged_mentions.is_empty() {
            obj.insert("mentioned_users".to_owned(), Value::Array(merged_mentions));
        }

        let reference_id = opt_text(obj.get("reply_to_message_id")).or_else(|| {
            obj.get("reference_info")
                .and_then(|r| opt_text(r.get("referenced_message_id")))
        });
        if let Some(ref_id) = reference_id {
            let ref_user = catalog
                .get(&ref_id)
                .and_then(|target| target.get("sender"))
                .or_else(|| obj.get("reference_user"))
                .cloned()
                .unwrap_or_else(|| json!({}));
            obj.insert(
                "reference_user".to_owned(),
                cache.enrich(&ref_user, &format!("{source}-reference")),
            );
        }
        output.push(enrich_known_identities(&Value::Object(obj), cache, source));
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_identity_never_downgrades_display_name_and_upgrades_stale_unique_id_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let mut cache = IdentityCache::load(dir.path(), dir.path(), "work").unwrap();

        // 1. Merging a partial unique_id-only update onto remark/nickname must NOT downgrade display_name
        cache.merge(
            &json!({
                "uid": "1001",
                "sec_uid": "MS4w1001",
                "nickname": "小王",
                "remark_name": "王总"
            }),
            "im",
        );
        let after_partial = cache.merge(
            &json!({
                "sec_uid": "MS4w1001",
                "unique_id": "wang_123"
            }),
            "web",
        );
        assert_eq!(after_partial["remark_name"], "王总");
        assert_eq!(after_partial["nickname"], "小王");
        assert_eq!(after_partial["unique_id"], "wang_123");
        assert_eq!(after_partial["display_name"], "王总");

        // 2. Enriching a previously normalized partial record whose display_name fell back to unique_id
        //    must upgrade display_name to remark_name > nickname
        let partial_norm = normalize_identity(
            Some(&json!({
                "uid": "1001",
                "unique_id": "wang_123"
            })),
            "video",
        );
        assert_eq!(partial_norm["display_name"], "wang_123");
        let enriched = cache.enrich(&partial_norm, "enrich");
        assert_eq!(enriched["remark_name"], "王总");
        assert_eq!(enriched["display_name"], "王总");

        // 3. Order-independent split-record folding via bridge record
        cache.merge(
            &json!({
                "sec_uid": "S_SPLIT",
                "unique_id": "handle_split"
            }),
            "web",
        );
        cache.merge(
            &json!({
                "uid": "2002",
                "nickname": "Alice"
            }),
            "im",
        );
        let folded = cache.merge(
            &json!({
                "uid": "2002",
                "sec_uid": "S_SPLIT"
            }),
            "bridge",
        );
        assert_eq!(folded["nickname"], "Alice");
        assert_eq!(folded["unique_id"], "handle_split");
        assert_eq!(folded["display_name"], "Alice");

        // 4. Explicit custom display_name distinct from remark_name/nickname/unique_id is preserved
        let custom = merge_identity(
            Some(&json!({"uid": "3003", "nickname": "Bob"})),
            Some(&json!({"uid": "3003", "unique_id": "bob_id", "display_name": "Custom VIP"})),
        );
        assert_eq!(custom["display_name"], "Custom VIP");

        // 5. Recycled unique_id (without prior rename) evicts stale handle, supports case-insensitive
        // bridging, and enriches / extracts sec_uids inside `property_list.<reaction>.items[..]`
        cache.merge(
            &json!({"uid": "10", "sec_uid": "S10", "unique_id": "cool_id", "nickname": "OldOwner"}),
            "web",
        );
        cache.merge(
            &json!({"sec_uid": "S20", "unique_id": "cool_id", "nickname": "NewOwner"}),
            "web",
        );
        assert_eq!(
            cache.get_by_sec_uid("S10").unwrap()["unique_id"],
            Value::Null,
            "stale recycled unique_id must be cleared from prior owner"
        );
        assert_eq!(
            cache.get_by_sec_uid("S10").unwrap()["enrichment"]["status"],
            "partial",
            "evicted record must downgrade enrichment.status from complete to partial so online lookup re-fetches new unique_id"
        );
        assert!(
            cache.get_by_sec_uid("S10").unwrap()["enrichment"]["missing_fields"]
                .as_array()
                .unwrap()
                .contains(&json!("unique_id"))
        );
        assert_eq!(
            cache.exact_unique_id("COOL_ID").unwrap()["sec_uid"],
            "S20",
            "new owner must immediately resolve via case-insensitive exact_unique_id"
        );
        // Case-insensitive bridging of uid onto NewOwner (without touching OldOwner)
        let bridged = cache.merge(&json!({"uid": "20", "unique_id": "Cool_ID"}), "im");
        assert_eq!(bridged["sec_uid"], "S20");
        assert_eq!(bridged["uid"], "20");

        // 6. Immutable-ID priority over lower-index mutable `by_unique_id` match + null display_name fallback + loaded disk conflict guard
        let mut cache2 = IdentityCache::load(dir.path(), dir.path(), "work2").unwrap();
        // records[0]: prior handle owner with only `uid` and `unique_id` (no nickname/remark_name)
        cache2.merge(&json!({"uid": "100", "unique_id": "recycled_h"}), "im");
        // records[1]: new handle owner known by (uid, sec_uid) before handle was known
        cache2.merge(
            &json!({"uid": "200", "sec_uid": "S200", "nickname": "TrueOwner"}),
            "im",
        );
        // Web lookup reports (sec_uid: "S200", unique_id: "recycled_h") without `uid`:
        // MUST anchor on records[1] (`S200`), NEVER splice `S200` onto records[0] (`uid: "100"`)!
        let merged_true = cache2.merge(
            &json!({"sec_uid": "S200", "unique_id": "recycled_h", "nickname": "TrueOwner"}),
            "web",
        );
        assert_eq!(merged_true["uid"], "200");
        assert_eq!(merged_true["sec_uid"], "S200");
        assert_eq!(merged_true["unique_id"], "recycled_h");
        assert_eq!(cache2.records[0]["uid"], "100");
        assert_eq!(cache2.records[0]["sec_uid"], Value::Null);
        assert_eq!(cache2.records[0]["unique_id"], Value::Null);
        assert_eq!(
            cache2.records[0]["display_name"],
            Value::Null,
            "evicted record without remark_name/nickname must normalize display_name to null, not empty string"
        );

        // Simulate conflicting duplicate handle loaded from disk where one record lacks `sec_uid`:
        // `exact_unique_id` must return None instead of ignoring the `sec_uid: null` conflict!
        let disk_path = profile_paths(dir.path(), dir.path(), "work3")
            .unwrap()
            .identities
            .join("index.json");
        atomic_write_json(
            &disk_path,
            &json!({
                "schema": "doudou.identity-cache.v1",
                "updated_at": utc_now(),
                "count": 2,
                "identities": [
                    normalize_identity(Some(&json!({"uid": "10", "sec_uid": "S10", "unique_id": "ambig_h"})), "disk"),
                    normalize_identity(Some(&json!({"uid": "20", "unique_id": "ambig_h"})), "disk")
                ]
            }),
            None,
        )
        .unwrap();
        let loaded_conflict = IdentityCache::load(dir.path(), dir.path(), "work3").unwrap();
        assert_eq!(loaded_conflict.exact_unique_id("ambig_h"), None);

        let msg_with_reactions = json!({
            "message_id": "m1",
            "property_list": {
                "se:[爱心]": {
                    "items": [
                        { "sec_uid": "S20" }
                    ]
                }
            }
        });
        assert_eq!(known_identity_sec_uids(&msg_with_reactions), vec!["S20"]);
        let enriched_msg = enrich_known_identities(&msg_with_reactions, &cache, "reaction");
        assert_eq!(
            enriched_msg["property_list"]["se:[爱心]"]["items"][0]["nickname"],
            "NewOwner"
        );
        assert_eq!(
            enriched_msg["property_list"]["se:[爱心]"]["items"][0]["uid"],
            "20"
        );
    }
}
