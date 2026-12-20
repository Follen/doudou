//! Creator Studio wire formats and signed media transfers.
use doudou_core::{DoudouError, Result, io::sha256_reader, sha256_bytes};
use reqwest::{Client, RequestBuilder};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::fmt::Write as _;
use std::{collections::BTreeMap, fs::File, io::Read, path::Path};
use url::Url;

fn digest(bytes: &[u8]) -> [u8; 32] {
    sha256_reader(bytes).expect("reading memory is infallible")
}
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut block = [0; 64];
    if key.len() > 64 {
        block[..32].copy_from_slice(&digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = block.map(|v| v ^ 0x36).to_vec();
    inner.extend_from_slice(data);
    let mut outer = block.map(|v| v ^ 0x5c).to_vec();
    outer.extend_from_slice(&digest(&inner));
    digest(&outer)
}

pub struct Crc32Hasher(u32);
impl Default for Crc32Hasher {
    fn default() -> Self {
        Self(u32::MAX)
    }
}
impl Crc32Hasher {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn update(&mut self, data: &[u8]) {
        const TABLE: [u32; 256] = {
            let mut table = [0; 256];
            let mut i = 0;
            while i < 256 {
                let mut v = i as u32;
                let mut j = 0;
                while j < 8 {
                    v = (v >> 1) ^ if v & 1 == 1 { 0xedb8_8320 } else { 0 };
                    j += 1;
                }
                table[i] = v;
                i += 1;
            }
            table
        };
        for &b in data {
            self.0 = (self.0 >> 8) ^ TABLE[usize::from(self.0 as u8 ^ b)];
        }
    }
    pub fn finalize(self) -> u32 {
        !self.0
    }
}
pub fn crc32_hex(data: &[u8]) -> String {
    let mut hash = Crc32Hasher::new();
    hash.update(data);
    format!("{:08x}", hash.finalize())
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct StsCredentials {
    #[serde(rename = "AccessKeyID", alias = "AccessKeyId")]
    pub access_key_id: String,
    pub secret_access_key: String,
    pub session_token: String,
    #[serde(default)]
    pub expired_time: String,
    #[serde(default)]
    pub current_time: String,
}
pub fn parse_upload_auth(body: &Value) -> Result<StsCredentials> {
    body.get("auth")
        .or_else(|| body.pointer("/data/auth"))
        .and_then(Value::as_str)
        .and_then(|s| serde_json::from_str::<StsCredentials>(s).ok())
        .filter(|s| {
            ![&s.access_key_id, &s.secret_access_key, &s.session_token]
                .iter()
                .any(|v| v.is_empty())
        })
        .ok_or_else(|| DoudouError::new("CREATOR_AUTH_UNAVAILABLE", "Missing upload credentials."))
}
fn encode(raw: &str) -> String {
    let mut s = String::new();
    for b in raw.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            s.push(char::from(b));
        } else {
            write!(s, "%{b:02X}").unwrap();
        }
    }
    s
}

pub fn sign_aws4_request(
    method: &str,
    url: &Url,
    service: &str,
    region: &str,
    sts: &StsCredentials,
    body: &[u8],
    amz_date: &str,
) -> Result<BTreeMap<String, String>> {
    let date = amz_date.get(..8).ok_or_else(upload_error)?;
    let scope = format!("{date}/{region}/{service}/aws4_request");
    let mut pairs = url.query_pairs().collect::<Vec<_>>();
    pairs.sort_unstable();
    let query = pairs
        .iter()
        .map(|(k, v)| format!("{}={}", encode(k), encode(v)))
        .collect::<Vec<_>>()
        .join("&");
    let payload_hash = sha256_bytes(body);
    let mut signed_pairs: Vec<(String, String)> = vec![
        ("x-amz-date".to_owned(), amz_date.to_owned()),
        ("x-amz-security-token".to_owned(), sts.session_token.clone()),
    ];
    let mut headers = BTreeMap::from([
        ("X-Amz-Date".to_owned(), amz_date.to_owned()),
        ("x-amz-security-token".to_owned(), sts.session_token.clone()),
    ]);
    if method == "POST" && !body.is_empty() {
        signed_pairs.push(("x-amz-content-sha256".to_owned(), payload_hash.clone()));
        headers.insert("X-Amz-Content-Sha256".into(), payload_hash.clone());
    }
    signed_pairs.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    let names = signed_pairs
        .iter()
        .map(|(k, _)| k.as_str())
        .collect::<Vec<_>>()
        .join(";");

    let mut canonical = String::new();
    for (k, v) in &signed_pairs {
        writeln!(canonical, "{k}:{}", v.trim()).unwrap();
    }
    let request = format!(
        "{method}\n{}\n{query}\n{canonical}\n{names}\n{payload_hash}",
        url.path()
    );
    let string = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        sha256_bytes(request.as_bytes())
    );
    let mut key = hmac_sha256(
        format!("AWS4{}", sts.secret_access_key).as_bytes(),
        date.as_bytes(),
    );
    for part in [region, service, "aws4_request"] {
        key = hmac_sha256(&key, part.as_bytes());
    }
    let signature = hex::encode(hmac_sha256(&key, string.as_bytes()));
    headers.insert(
        "Authorization".into(),
        format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={names}, Signature={signature}",
            sts.access_key_id
        ),
    );
    Ok(headers)
}

#[derive(Debug, PartialEq)]
pub enum UploadPlan {
    Direct,
    /// Each pair is a byte offset and length.
    Multipart {
        slice_size: u64,
        parts: Vec<(u64, u64)>,
    },
}
impl UploadPlan {
    pub fn new(size: u64) -> Self {
        const MIB: u64 = 1 << 20;
        let slice_size = match size {
            524_288_000.. => 10 * MIB,
            104_857_600.. => 5 * MIB,
            _ => 3 * MIB,
        };
        if size <= slice_size {
            return Self::Direct;
        }
        let slice_size = slice_size.max(5 * MIB);
        let mut parts = Vec::new();
        let mut offset = 0;
        while size - offset >= 2 * slice_size {
            parts.push((offset, slice_size));
            offset += slice_size;
        }
        parts.push((offset, size - offset));
        Self::Multipart { slice_size, parts }
    }
}

pub struct VodUploadEndpoints {
    pub vod_base: String,
    pub imagex_base: String,
    pub region: String,
    pub app_id: String,
    pub space_name: String,
    pub image_service_id: String,
    pub tos_scheme_override: Option<String>,
}
impl Default for VodUploadEndpoints {
    fn default() -> Self {
        Self {
            vod_base: "https://vod.bytedanceapi.com".into(),
            imagex_base: "https://imagex.bytedanceapi.com".into(),
            region: "cn-north-1".into(),
            app_id: "2906".into(),
            space_name: "aweme".into(),
            image_service_id: "jm8ajry58r".into(),
            tos_scheme_override: None,
        }
    }
}
#[derive(Debug)]
pub struct VodCommitResult {
    pub vid: String,
    pub video_meta: Value,
}
#[derive(Debug)]
pub struct ImageXCommitResult {
    pub uri: String,
    pub width: Option<u64>,
    pub height: Option<u64>,
    pub format: Option<String>,
}

/// STS credentials and `ImageX` service target returned by `/aweme/v1/web/comment/upload/auth/`.
pub struct CommentUploadAuth {
    pub sts: StsCredentials,
    pub service_id: String,
    pub upload_domain: String,
}

impl std::fmt::Debug for CommentUploadAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CommentUploadAuth")
            .field("sts", &"<redacted>")
            .field("service_id", &self.service_id)
            .field("upload_domain", &self.upload_domain)
            .finish()
    }
}

/// Parse `/aweme/v1/web/comment/upload/auth/` into `ImageX` STS credentials and service config.
pub fn parse_comment_upload_auth(body: &Value) -> Result<CommentUploadAuth> {
    let invalid = || {
        DoudouError::new(
            "UPLOAD_FAILED",
            "Missing or invalid comment image upload credentials.",
        )
    };
    let data = body.get("data").filter(|v| v.is_object()).unwrap_or(body);
    if body
        .get("status_code")
        .and_then(Value::as_i64)
        .is_some_and(|code| code != 0)
    {
        return Err(invalid());
    }
    let access_key_id = data
        .get("access_key")
        .or_else(|| data.get("AccessKeyID"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(invalid)?
        .to_owned();
    let secret_access_key = data
        .get("secret_key")
        .or_else(|| data.get("SecretAccessKey"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(invalid)?
        .to_owned();
    let session_token = data
        .get("session_token")
        .or_else(|| data.get("SessionToken"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(invalid)?
        .to_owned();
    let service_id = data
        .get("service_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("p14lwwcsbr")
        .to_owned();
    let upload_domain = data
        .get("upload_domain")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("imagex.bytedanceapi.com")
        .to_owned();
    Ok(CommentUploadAuth {
        sts: StsCredentials {
            access_key_id,
            secret_access_key,
            session_token,
            expired_time: data
                .get("expired_time")
                .map(ToString::to_string)
                .unwrap_or_default(),
            current_time: data
                .get("current_time")
                .map(ToString::to_string)
                .unwrap_or_default(),
        },
        service_id,
        upload_domain,
    })
}
fn upload_error() -> DoudouError {
    DoudouError::new(
        "UPLOAD_FAILED",
        "Media upload failed or returned an invalid response.",
    )
}
fn required(v: &Value) -> Result<&str> {
    v.as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(upload_error)
}
async fn send(request: RequestBuilder) -> Result<Value> {
    let response = request
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|_| upload_error())?;
    response.json().await.map_err(|_| upload_error())
}
struct Upload<'a> {
    client: &'a Client,
    endpoints: &'a VodUploadEndpoints,
    sts: &'a StsCredentials,
    uid: &'a str,
}
impl Upload<'_> {
    async fn api(&self, action: &str, size: Option<u64>, payload: Option<Value>) -> Result<Value> {
        let e = self.endpoints;
        let (base, service, version, key, value) = if action.contains("Image") {
            (
                &e.imagex_base,
                "imagex",
                "2018-08-01",
                "ServiceId",
                &e.image_service_id,
            )
        } else {
            (&e.vod_base, "vod", "2020-11-19", "SpaceName", &e.space_name)
        };
        let mut url = Url::parse(base).map_err(|_| upload_error())?;
        url.query_pairs_mut().extend_pairs([
            ("Action", action),
            ("Version", version),
            (key, value),
        ]);
        if let Some(size) = size {
            url.query_pairs_mut().extend_pairs([
                ("FileType", "video"),
                ("IsInner", "1"),
                ("FileSize", &size.to_string()),
            ]);
        }
        url.query_pairs_mut()
            .extend_pairs([("app_id", e.app_id.as_str()), ("user_id", self.uid)]);
        let method = if payload.is_some() {
            reqwest::Method::POST
        } else {
            let nonce = sha256_bytes(doudou_core::random_id("s").as_bytes());
            url.query_pairs_mut().append_pair("s", &nonce[..11]);
            reqwest::Method::GET
        };
        let body = payload.map(|v| v.to_string()).unwrap_or_default();
        let now = doudou_core::utc_now();
        let date = format!("{}Z", now[..19].replace(['-', ':'], ""));
        let headers = sign_aws4_request(
            method.as_str(),
            &url,
            service,
            &e.region,
            self.sts,
            body.as_bytes(),
            &date,
        )?;
        let mut request = self.client.request(method, url);
        for (k, v) in headers {
            request = request.header(k, v);
        }
        if !body.is_empty() {
            request = request
                .header("Content-Type", "text/plain;charset=UTF-8")
                .body(body);
        }
        let mut response = send(request).await?;
        if !response["Result"].is_object() {
            return Err(upload_error());
        }
        Ok(response["Result"].take())
    }
    async fn transfer(
        &self,
        node: &Value,
        mut file: File,
        size: u64,
        plan: UploadPlan,
    ) -> Result<()> {
        let store = &node["StoreInfos"][0];
        let host = required(node.get("UploadHost").unwrap_or(&node["UploadHosts"][0]))?;
        let scheme = self
            .endpoints
            .tos_scheme_override
            .as_deref()
            .unwrap_or("https");
        let uri = required(&store["StoreUri"])?;
        let url = format!("{scheme}://{host}/upload/v1/{uri}");
        let auth = required(&store["Auth"])?;
        let post = |suffix: &str| {
            self.client
                .post(format!("{url}{suffix}"))
                .header("Authorization", auth)
                .header("X-Storage-U", self.uid)
        };
        let mut read = |len: u64| -> Result<Vec<u8>> {
            let mut bytes = vec![0; usize::try_from(len).map_err(|_| upload_error())?];
            file.read_exact(&mut bytes).map_err(|_| upload_error())?;
            Ok(bytes)
        };
        let send_bytes = |suffix: &str, bytes: Vec<u8>| {
            let crc = crc32_hex(&bytes);
            let request = post(suffix)
                .header("Content-Type", "application/octet-stream")
                .header("Content-CRC32", &crc)
                .body(bytes);
            async move {
                tos(request).await?;
                Ok::<_, DoudouError>(crc)
            }
        };
        match plan {
            UploadPlan::Direct => {
                send_bytes("", read(size)?).await?;
            }
            UploadPlan::Multipart { parts, .. } => {
                let id = if let Ok(id) = required(&store["UploadID"]) {
                    encode(id)
                } else {
                    let init = tos(post("?uploadmode=part&phase=init")).await?;
                    encode(
                        required(&init["data"]["uploadid"])
                            .or_else(|_| required(&init["data"]["upload_id"]))?,
                    )
                };
                let mut checksums = Vec::new();
                for (i, (_, len)) in parts.into_iter().enumerate() {
                    let n = i + 1;
                    let crc = send_bytes(
                        &format!("?uploadid={id}&part_number={n}&phase=transfer"),
                        read(len)?,
                    )
                    .await?;
                    checksums.push(format!("{n}:{crc}"));
                }
                tos(
                    post(&format!("?uploadmode=part&phase=finish&uploadid={id}"))
                        .header("Content-Type", "text/plain")
                        .body(checksums.join(",")),
                )
                .await?;
            }
        }
        Ok(())
    }
}
async fn tos(request: RequestBuilder) -> Result<Value> {
    let value = send(request).await?;
    if value["code"] != 2000 {
        return Err(upload_error());
    }
    Ok(value)
}
pub async fn upload_video_to_vod(
    client: &Client,
    endpoints: &VodUploadEndpoints,
    sts: &StsCredentials,
    uid: &str,
    file_path: &Path,
) -> Result<VodCommitResult> {
    let upload = Upload {
        client,
        endpoints,
        sts,
        uid,
    };
    let file = File::open(file_path).map_err(|_| upload_error())?;
    let size = file.metadata().map_err(|_| upload_error())?.len();
    let apply = upload.api("ApplyUploadInner", Some(size), None).await?;
    let node = &apply["InnerUploadAddress"]["UploadNodes"][0];
    let session = required(&node["SessionKey"])?;
    upload
        .transfer(node, file, size, UploadPlan::new(size))
        .await?;
    let commit = json!({
        "SessionKey": session,
        "Functions": [
            {"name": "GetMeta"},
            {"name": "Snapshot", "input": {"SnapshotTime": 0}}
        ],
        "CallbackArgs": json!({"psm": "douyin.creator.content"}).to_string()
    });
    let result = upload.api("CommitUploadInner", None, Some(commit)).await?;
    let item = &result["Results"][0];
    let vid = required(&item["Vid"])?;
    if node["Vid"].as_str().is_some_and(|expected| expected != vid) {
        return Err(upload_error());
    }
    Ok(VodCommitResult {
        vid: vid.into(),
        video_meta: item["VideoMeta"].clone(),
    })
}
pub async fn upload_image_to_imagex(
    client: &Client,
    endpoints: &VodUploadEndpoints,
    sts: &StsCredentials,
    uid: &str,
    file_path: &Path,
) -> Result<ImageXCommitResult> {
    let upload = Upload {
        client,
        endpoints,
        sts,
        uid,
    };
    let file = File::open(file_path).map_err(|_| upload_error())?;
    let size = file.metadata().map_err(|_| upload_error())?.len();
    let apply = upload.api("ApplyImageUpload", None, None).await?;
    let node = &apply["UploadAddress"];
    let session = required(&node["SessionKey"])?;
    upload
        .transfer(node, file, size, UploadPlan::Direct)
        .await?;
    let result = upload
        .api(
            "CommitImageUpload",
            None,
            Some(json!({"SessionKey":session})),
        )
        .await?;
    let item = &result["Results"][0];
    let dimension = |key: &str, plugin_key: &str| {
        item[key]
            .as_u64()
            .or_else(|| result["PluginResult"][0][plugin_key].as_u64())
            .or_else(|| result["PluginResult"][0]["ImageInfo"][key].as_u64())
    };
    let format = item["Format"]
        .as_str()
        .or_else(|| result["PluginResult"][0]["ImageFormat"].as_str())
        .or_else(|| result["PluginResult"][0]["ImageInfo"]["Format"].as_str())
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned);
    Ok(ImageXCommitResult {
        uri: required(&item["Uri"])?.into(),
        width: dimension("Width", "ImageWidth"),
        height: dimension("Height", "ImageHeight"),
        format,
    })
}

#[derive(Default, Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum VideoVisibility {
    Public = 0,
    #[default]
    Private = 1,
    Friends = 2,
}
#[derive(Default, Serialize)]
pub struct CoverConfig {
    pub poster: String,
    pub poster_delay: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upload_poster: Option<String>,
    #[serde(
        rename = "custom_cover_image_width",
        skip_serializing_if = "Option::is_none"
    )]
    pub width: Option<u64>,
    #[serde(
        rename = "custom_cover_image_height",
        skip_serializing_if = "Option::is_none"
    )]
    pub height: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub horizontal_custom_cover_image_uri: Option<String>,
    #[serde(
        rename = "horizontal_custom_cover_image_width",
        skip_serializing_if = "Option::is_none"
    )]
    pub horizontal_cover_width: Option<u64>,
    #[serde(
        rename = "horizontal_custom_cover_image_height",
        skip_serializing_if = "Option::is_none"
    )]
    pub horizontal_cover_height: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub horizontal_cover_tsp: Option<u64>,
    pub cover_text: Option<String>,
    pub cover_text_uri: Option<String>,
}
pub struct HashtagSpan {
    pub name: String,
    pub id: Option<String>,
}
#[derive(Deserialize, Serialize)]
pub struct ChapterItem {
    pub desc: String,
    pub timestamp_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}
pub struct PoiTag {
    pub id: String,
    pub name: String,
}
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct MixTag {
    pub mix_id: String,
    pub mix_order: u64,
}
/// Anchor attachment (e.g. game handle `type = 13017`) serialized into `create_v2`'s `item.anchor`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct AnchorTag {
    pub id: String,
    #[serde(rename = "type", alias = "anchor_type")]
    pub anchor_type: i64,
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<i64>,
}
#[derive(Default, Serialize)]
pub struct SyncConfig {
    pub should_sync: bool,
    pub sync_to_toutiao: bool,
    pub limit_client_keys: Vec<String>,
}
#[derive(Default)]
pub struct CreateV2PayloadInput {
    pub video_id: String,
    pub creation_id: String,
    pub title: String,
    pub caption: String,
    pub tags: Vec<HashtagSpan>,
    pub visibility: VideoVisibility,
    pub allow_download: bool,
    pub timing: i64,
    pub cover: CoverConfig,
    pub poi: Option<PoiTag>,
    pub mix: Option<MixTag>,
    pub anchor: Option<AnchorTag>,
    pub chapters: Vec<ChapterItem>,
    pub sync: SyncConfig,
    pub music_id: String,
    pub music_source: u64,
    pub hot_sentence: String,
    pub user_declare_info: Map<String, Value>,
    pub extra_item_patch: Option<Map<String, Value>>,
}
fn merge(target: &mut Value, patch: &Value) {
    if let (Some(map), Some(fields)) = (target.as_object_mut(), patch.as_object()) {
        for (k, v) in fields {
            merge(map.entry(k).or_insert(Value::Null), v);
        }
    } else {
        target.clone_from(patch);
    }
}
pub fn build_create_v2_body(input: &CreateV2PayloadInput) -> Value {
    let mut text = match (
        input.title.trim().is_empty(),
        input.caption.trim().is_empty(),
    ) {
        (false, false) => format!("{} {}", input.title.trim(), input.caption.trim()),
        (false, true) => input.title.trim().to_owned(),
        (true, false) => input.caption.trim().to_owned(),
        (true, true) => String::new(),
    };
    let mut extra = Vec::new();
    let mut challenges = Vec::new();
    for tag in &input.tags {
        let name = tag.name.trim().trim_start_matches('#');
        if name.is_empty() {
            continue;
        }
        if !text.is_empty() && !text.ends_with(char::is_whitespace) {
            text.push(' ');
        }
        let start = text.encode_utf16().count();
        text.push('#');
        text.push_str(name);
        let end = text.encode_utf16().count();
        extra.push(json!({
            "type": 1,
            "start": start,
            "end": end,
            "hashtag_name": name,
            "hashtag_id": tag.id.as_deref().unwrap_or_default()
        }));
        challenges.push(json!(name));
    }
    let music_id = (!input.music_id.trim().is_empty()).then_some(input.music_id.as_str());
    let mut common = json!({
        "video_id": input.video_id,
        "creation_id": input.creation_id,
        "media_type": 4,
        "item_title": input.title,
        "caption": input.caption,
        "text": text,
        "text_extra": Value::Array(extra).to_string(),
        "challenges": Value::Array(challenges).to_string(),
        "mentions": "[]",
        "activity": "[]",
        "hashtag_source": "",
        "interaction_stickers": "[]",
        "visibility_type": input.visibility as u8,
        "download": u8::from(input.allow_download),
        "timing": input.timing,
        "music_source": input.music_source,
        "music_id": music_id,
        "hot_sentence": input.hot_sentence
    });
    if !input.user_declare_info.is_empty() {
        common["user_declare_info"] =
            json!(Value::Object(input.user_declare_info.clone()).to_string());
    }
    if let Some(poi) = &input.poi {
        common["poi_id"] = json!(poi.id);
        common["poi_name"] = json!(poi.name);
    }
    let mut cover = json!(input.cover);
    if let Some(obj) = cover.as_object_mut() {
        obj.insert("cover_tools_info".to_owned(), json!("{}"));
    }
    let chapter = if input.chapters.is_empty() {
        json!({})
    } else {
        let details: Vec<Value> = input
            .chapters
            .iter()
            .map(|c| {
                json!({
                    "desc": c.desc,
                    "timestamp": c.timestamp_ms,
                    "detail": c.detail
                })
            })
            .collect();
        json!({
            "chapter": json!({
                "chapter_abstract": "",
                "chapter_details": details,
                "chapter_type": 1
            }).to_string()
        })
    };
    let mut sync = json!({
        "should_sync": input.sync.should_sync,
        "sync_to_toutiao": u8::from(input.sync.sync_to_toutiao)
    });
    if !input.sync.limit_client_keys.is_empty() {
        sync["limit_client_keys"] = json!(input.sync.limit_client_keys);
    }
    let anchor = if let Some(tag) = &input.anchor {
        let mut inner = Map::new();
        inner.insert("id".to_owned(), json!(tag.id));
        inner.insert("type".to_owned(), json!(tag.anchor_type));
        inner.insert("content".to_owned(), json!(tag.content));
        if let Some(name) = tag.name.as_deref().filter(|s| !s.is_empty())
            && tag.anchor_type == 13001
        {
            inner.insert("name".to_owned(), json!(name));
        }
        let mut wrapper = Map::new();
        if tag.anchor_type == 13010 {
            inner.insert("source".to_owned(), json!(tag.source.unwrap_or(1)));
            wrapper.insert("anchor_business_type".to_owned(), json!(tag.anchor_type));
            wrapper.insert("anchor_content".to_owned(), json!(tag.content));
        } else if let Some(source) = tag.source {
            inner.insert("source".to_owned(), json!(source));
        }
        wrapper.insert("anchor".to_owned(), json!(Value::Object(inner).to_string()));
        Value::Object(wrapper)
    } else {
        json!({})
    };
    let mut item = json!({
        "common": common,
        "cover": cover,
        "mix": input.mix.as_ref().map_or_else(|| json!({}), |mix| json!(mix)),
        "selected_member": { "is_selected_member_video": false },
        "chapter": chapter,
        "anchor": anchor,
        "sync": sync,
        "open_platform": {},
        "assistant": { "is_preview": 0, "is_post_assistant": 0 }
    });
    if let Some(patch) = &input.extra_item_patch {
        for (k, v) in patch {
            merge(&mut item[k], v);
        }
    }
    json!({"item": item})
}

#[derive(Debug)]
pub enum CreateV2Outcome {
    Published {
        aweme_id: String,
        body: Value,
    },
    VerificationRequired {
        decision: String,
    },
    BusinessError {
        status_code: i64,
        status_msg: String,
    },
}
pub fn creator_id(value: &Value) -> Option<String> {
    match value {
        Value::String(s) if !s.trim().is_empty() => Some(s.clone()),
        Value::Number(n) if n.is_u64() => Some(n.to_string()),
        _ => None,
    }
}
pub fn parse_create_v2_response(
    http_status: u16,
    headers: &BTreeMap<String, String>,
    body: &[u8],
) -> Result<CreateV2Outcome> {
    let header = |name: &str| {
        headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map_or("", |(_, v)| v.trim())
    };
    let decision = header("x-tt-verify-passport-decision");
    if header("bd_passport_security_gateway") == "1" || !decision.is_empty() {
        return Ok(CreateV2Outcome::VerificationRequired {
            decision: decision.into(),
        });
    }
    let unknown = || {
        DoudouError::new(
            "WRITE_RESULT_UNKNOWN",
            "No definitive publish response. Check video works before taking further action.",
        )
        .with_details(json!({"http_status":http_status}))
        .mark_write_started()
    };
    let body: Value = serde_json::from_slice(body).map_err(|_| unknown())?;
    let status_code = body["status_code"].as_i64().ok_or_else(unknown)?;
    if status_code != 0 {
        return Ok(CreateV2Outcome::BusinessError {
            status_code,
            status_msg: body["status_msg"].as_str().unwrap_or_default().into(),
        });
    }
    let aweme_id = [
        "/aweme/aweme_id",
        "/aweme_id",
        "/item_id",
        "/data/aweme_id",
        "/data/item_id",
    ]
    .iter()
    .find_map(|p| body.pointer(p).and_then(creator_id))
    .ok_or_else(unknown)?;
    Ok(CreateV2Outcome::Published { aweme_id, body })
}
pub fn parse_creator_works_response(body: &[u8]) -> Result<Value> {
    let invalid = || {
        DoudouError::new(
            "PROTOCOL_SCHEMA_DRIFTED",
            "Creator work list is unavailable or malformed.",
        )
    };
    let root: Value = serde_json::from_slice(body).map_err(|_| invalid())?;
    if root.get("status_code").is_some_and(|v| v != 0) {
        return Err(invalid());
    }
    let data = root.get("data").filter(|v| v.is_object()).unwrap_or(&root);
    let items = [
        "aweme_list",
        "work_list",
        "item_list",
        "items",
        "list",
        "works",
    ]
    .iter()
    .find_map(|key| data[key].as_array())
    .ok_or_else(invalid)?;
    let works = items
        .iter()
        .map(|item| {
            let mut work = item.clone();
            if let Some(id) = creator_id(&item["aweme_id"]).or_else(|| creator_id(&item["item_id"]))
            {
                work["aweme_id"] = json!(id);
            }
            work
        })
        .collect::<Vec<_>>();
    Ok(
        json!({"works":works,"count":works.len(),"max_cursor":data.get("max_cursor").or_else(||data.get("cursor")).cloned().unwrap_or(json!(0)),"has_more":data["has_more"]==true||data["has_more"]==1}),
    )
}

/// Build the Creator Studio `comment_select_options` query parameter from CLI filter & crowd names.
pub fn creator_comment_select_options(filter: &str, crowd: &str) -> Result<String> {
    let filter_val = match filter.trim().to_ascii_lowercase().as_str() {
        "" | "all" | "0" => "0",
        "unreplied" | "not_replied" => "not_replied",
        "question" => "question",
        "disturb" => "disturb",
        other => {
            return Err(DoudouError::new(
                "INVALID_PARAMS",
                format!(
                    "Unsupported creator comment filter `{other}` (expected: all, unreplied, question, disturb)."
                ),
            ));
        }
    };
    let crowd_val = match crowd.trim().to_ascii_lowercase().as_str() {
        "" | "all" | "0" => "0",
        "fans" => "fans",
        "friend" => "friend",
        "following" => "following",
        "long" => "long",
        other => {
            return Err(DoudouError::new(
                "INVALID_PARAMS",
                format!(
                    "Unsupported creator comment crowd `{other}` (expected: all, fans, friend, following, long)."
                ),
            ));
        }
    };
    let combined = if crowd_val == filter_val || crowd_val == "0" {
        filter_val.to_owned()
    } else if filter_val == "0" {
        crowd_val.to_owned()
    } else {
        format!("{crowd_val},{filter_val}")
    };
    Ok(combined)
}

/// Map a CLI sort name to Creator Studio's numeric `sort_options` value.
pub fn creator_comment_sort_option(sort: &str) -> Result<u64> {
    match sort.trim().to_ascii_lowercase().as_str() {
        "" | "latest" | "0" => Ok(0),
        "oldest" | "1" => Ok(1),
        "hot" | "2" => Ok(2),
        "smart" | "3" => Ok(3),
        other => Err(DoudouError::new(
            "INVALID_PARAMS",
            format!(
                "Unsupported creator comment sort `{other}` (expected: latest, oldest, hot, smart)."
            ),
        )),
    }
}

/// Parsed page from Creator Studio's `comment/list/select/` or `comment/list/reply/` endpoints.
#[derive(Debug, Clone)]
pub struct CreatorCommentPage {
    pub comments: Vec<Value>,
    pub total: u64,
    pub cursor: i64,
    pub has_more: bool,
}

/// Parse a Creator Studio comment list or reply list JSON payload into normalized comment records.
pub fn parse_creator_comments_response(
    body: &[u8],
    fallback_aweme_id: &str,
) -> Result<CreatorCommentPage> {
    let drifted = || {
        DoudouError::new(
            "PROTOCOL_SCHEMA_DRIFTED",
            "Creator Studio comment response is unavailable or malformed.",
        )
    };
    let root: Value = serde_json::from_slice(body).map_err(|_| drifted())?;
    let status_code = root
        .get("status_code")
        .and_then(Value::as_i64)
        .ok_or_else(drifted)?;
    if status_code == 8 {
        return Err(DoudouError::new(
            "CREATOR_AUTH_UNAVAILABLE",
            "Creator Studio session is not logged in.",
        )
        .with_details(json!({
            "status_code": status_code,
            "status_msg": root.get("status_msg").and_then(Value::as_str).unwrap_or(""),
        })));
    }
    if status_code != 0 {
        return Err(DoudouError::new(
            "CREATOR_COMMENTS_FAILED",
            "Creator Studio rejected the comment query.",
        )
        .with_details(json!({
            "status_code": status_code,
            "status_msg": root.get("status_msg").and_then(Value::as_str).unwrap_or(""),
        })));
    }
    let raw_comments = match root.get("comments") {
        Some(Value::Array(items)) => items.as_slice(),
        Some(Value::Null) | None => &[],
        Some(_) => return Err(drifted()),
    };
    let mut comments = Vec::with_capacity(raw_comments.len());
    for raw in raw_comments {
        let mut normalized = crate::web::normalize_comment(raw, fallback_aweme_id);
        if let Some(obj) = normalized.as_object_mut() {
            if let Some(v) = raw.get("is_author_digged").and_then(Value::as_bool) {
                obj.insert("is_author_digged".to_owned(), json!(v));
            }
            if let Some(v) = raw
                .get("ip_label")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                obj.insert("ip_label".to_owned(), json!(v));
            }
            if let Some(labels) = raw.get("label_list").and_then(Value::as_array)
                && !labels.is_empty()
            {
                obj.insert("label_list".to_owned(), Value::Array(labels.clone()));
            }
        }
        comments.push(normalized);
    }
    let total = root
        .get("total")
        .and_then(Value::as_u64)
        .unwrap_or(comments.len() as u64);
    let cursor = root.get("cursor").and_then(Value::as_i64).unwrap_or(0);
    let has_more = match root.get("has_more") {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_i64() == Some(1),
        _ => false,
    };
    Ok(CreatorCommentPage {
        comments,
        total,
        cursor,
        has_more,
    })
}

/// Parse Creator Studio's `/web/api/mix/list/` response into normalized mix entries.
pub fn parse_creator_mix_list_response(body: &[u8]) -> Result<Value> {
    let invalid = || {
        DoudouError::new(
            "PROTOCOL_SCHEMA_DRIFTED",
            "Creator mix list is unavailable or malformed.",
        )
    };
    let root: Value = serde_json::from_slice(body).map_err(|_| invalid())?;
    let status_code = root
        .get("status_code")
        .and_then(Value::as_i64)
        .ok_or_else(invalid)?;
    if status_code == 8 {
        return Err(DoudouError::new(
            "CREATOR_AUTH_UNAVAILABLE",
            "Creator Studio session is not logged in.",
        ));
    }
    if status_code != 0 {
        return Err(DoudouError::new(
            "CREATOR_MIX_LIST_FAILED",
            root.get("status_msg")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("Creator Studio rejected the mix list query."),
        )
        .with_details(json!({ "status_code": status_code })));
    }
    let raw_list = match root.get("mix_list") {
        Some(Value::Array(items)) => items.as_slice(),
        Some(Value::Null) | None => &[],
        Some(_) => return Err(invalid()),
    };
    let mixes: Vec<Value> = raw_list
        .iter()
        .filter_map(|item| {
            let mix_id = creator_id(&item["mix_id"])?;
            let mix_name = item["mix_name"].as_str().unwrap_or("").trim();
            let episode_count = item
                .pointer("/statis/updated_to_episode")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            Some(json!({
                "mix_id": mix_id,
                "mix_name": mix_name,
                "desc": item["desc"].as_str().unwrap_or(""),
                "status": item.pointer("/status/status").cloned().unwrap_or(Value::Null),
                "episode_count": episode_count,
                "next_mix_order": episode_count,
                "play_vv": item.pointer("/statis/play_vv").and_then(Value::as_u64).unwrap_or(0),
                "collect_vv": item.pointer("/statis/collect_vv").and_then(Value::as_u64).unwrap_or(0),
                "cover_url": crate::web::first_url(item.get("cover_url")),
                "create_time": item.get("create_time").cloned().unwrap_or(Value::Null),
            }))
        })
        .collect();
    let has_more = matches!(root.get("has_more"), Some(Value::Bool(true)))
        || root.get("has_more").and_then(Value::as_i64) == Some(1);
    Ok(json!({
        "mixes": mixes,
        "count": mixes.len(),
        "total": root.get("total").and_then(Value::as_u64).unwrap_or(mixes.len() as u64),
        "cursor": root.get("cursor").cloned().unwrap_or(json!(0)),
        "has_more": has_more,
    }))
}

/// Parse Creator Studio's `/webcast/gamecp/mount_page/search` or `game_list` response into attachable game anchors.
pub fn parse_creator_game_search_response(body: &[u8]) -> Result<Value> {
    let invalid = || {
        DoudouError::new(
            "PROTOCOL_SCHEMA_DRIFTED",
            "Creator game anchor response is unavailable or malformed.",
        )
    };
    let root: Value = serde_json::from_slice(body).map_err(|_| invalid())?;
    if let Some(code) = root.get("status_code").and_then(Value::as_i64)
        && code != 0
    {
        if code == 8 {
            return Err(DoudouError::new(
                "CREATOR_AUTH_UNAVAILABLE",
                "Creator Studio session is not logged in.",
            ));
        }
        return Err(DoudouError::new(
            "CREATOR_GAME_SEARCH_FAILED",
            root.pointer("/data/prompts")
                .or_else(|| root.get("status_msg"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("Creator Studio rejected the game anchor query."),
        )
        .with_details(json!({ "status_code": code })));
    }
    let data = root.get("data").filter(|v| v.is_object()).unwrap_or(&root);
    let raw_games = data
        .get("mount_games")
        .or_else(|| data.get("games"))
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    let mut games = Vec::with_capacity(raw_games.len());
    for entry in raw_games {
        let info = entry.get("game_info").unwrap_or(entry);
        let name = info["name"].as_str().unwrap_or("").trim();
        let svp_raw = info["short_video_point"].as_str().unwrap_or("");
        let svp: Value = serde_json::from_str(svp_raw).unwrap_or(Value::Null);
        let anchor_id = svp["anchor_id"]
            .as_str()
            .or_else(|| info["id"].as_str())
            .unwrap_or("")
            .trim();
        let anchor_type = svp["anchor_business_type"].as_i64().unwrap_or(13017);
        let anchor_title = svp["anchor_title"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(name)
            .trim();
        let anchor_content = svp["anchor_content"].as_str().unwrap_or("").trim();
        let source = svp["source"].as_i64();
        if anchor_id.is_empty() && anchor_title.is_empty() {
            continue;
        }
        let anchor = AnchorTag {
            id: anchor_id.to_owned(),
            anchor_type,
            content: anchor_content.to_owned(),
            name: Some(anchor_title.to_owned()),
            source,
        };
        games.push(json!({
            "name": if name.is_empty() { anchor_title } else { name },
            "anchor_id": anchor_id,
            "anchor_type": anchor_type,
            "anchor_title": anchor_title,
            "game_platform": info.get("game_platform").cloned().unwrap_or(Value::Null),
            "icon": info.get("icon").cloned().unwrap_or(Value::Null),
            "anchor": anchor,
        }));
    }
    Ok(json!({
        "games": games,
        "count": games.len(),
        "has_more": data.get("has_more").and_then(Value::as_bool).unwrap_or(false),
    }))
}

/// Parse Creator Studio's `/aweme/v1/poi/search/` response into normalized POI entries.
pub fn parse_creator_poi_search_response(body: &[u8]) -> Result<Value> {
    let invalid = || {
        DoudouError::new(
            "PROTOCOL_SCHEMA_DRIFTED",
            "Creator POI search response is unavailable or malformed.",
        )
    };
    let root: Value = serde_json::from_slice(body).map_err(|_| invalid())?;
    let status_code = root
        .get("status_code")
        .and_then(Value::as_i64)
        .ok_or_else(invalid)?;
    if status_code != 0 {
        return Err(DoudouError::new(
            "CREATOR_POI_SEARCH_FAILED",
            root.get("status_msg")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("Creator Studio rejected the POI search."),
        )
        .with_details(json!({ "status_code": status_code })));
    }
    let raw_list = match root.get("poi_list") {
        Some(Value::Array(items)) => items.as_slice(),
        Some(Value::Null) | None => &[],
        Some(_) => return Err(invalid()),
    };
    let pois: Vec<Value> = raw_list
        .iter()
        .filter_map(|item| {
            let poi_id = creator_id(&item["poi_id"])?;
            let poi_name = item["poi_name"].as_str().unwrap_or("").trim();
            let addr = item.get("address_info");
            Some(json!({
                "poi_id": poi_id,
                "poi_name": poi_name,
                "city": addr.and_then(|a| a.get("city")).cloned().unwrap_or(Value::Null),
                "province": addr.and_then(|a| a.get("province")).cloned().unwrap_or(Value::Null),
                "address": addr.and_then(|a| a.get("simple_addr")).or_else(|| addr.and_then(|a| a.get("address"))).cloned().unwrap_or(Value::Null),
                "type_name": item.get("type_name").cloned().unwrap_or(Value::Null),
                "user_count": item.get("user_count").cloned().unwrap_or(Value::Null),
            }))
        })
        .collect();
    let has_more = matches!(root.get("has_more"), Some(Value::Bool(true)))
        || root.get("has_more").and_then(Value::as_i64) == Some(1);
    Ok(json!({
        "pois": pois,
        "count": pois.len(),
        "page": root.get("page").cloned().unwrap_or(json!(1)),
        "has_more": has_more,
    }))
}

/// Parse Creator Studio's `/aweme/v1/search/challengesug/` response into normalized hashtags.
pub fn parse_creator_hashtag_search_response(body: &[u8]) -> Result<Value> {
    let invalid = || {
        DoudouError::new(
            "PROTOCOL_SCHEMA_DRIFTED",
            "Creator hashtag suggestion response is unavailable or malformed.",
        )
    };
    let root: Value = serde_json::from_slice(body).map_err(|_| invalid())?;
    if root
        .get("status_code")
        .and_then(Value::as_i64)
        .is_some_and(|code| code != 0)
    {
        return Err(invalid());
    }
    let list = root
        .get("challenge_list")
        .or_else(|| root.get("sug_list"))
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    let tags: Vec<Value> = list
        .iter()
        .filter_map(|item| {
            let name = item["cha_name"]
                .as_str()
                .or_else(|| item["content"].as_str())?
                .trim();
            if name.is_empty() {
                return None;
            }
            let cid = creator_id(&item["cid"]).or_else(|| creator_id(&item["id"]));
            Some(json!({
                "name": name,
                "cid": cid,
                "view_count": item.get("view_count").cloned().unwrap_or(Value::Null),
                "user_count": item.get("user_count").cloned().unwrap_or(Value::Null),
            }))
        })
        .collect();
    Ok(json!({
        "tags": tags,
        "count": tags.len(),
    }))
}

/// Parse Creator Studio's `/web/api/media/item/info/` response into structured work detail.
pub fn parse_creator_item_info_response(body: &[u8]) -> Result<Value> {
    let invalid = || {
        DoudouError::new(
            "PROTOCOL_SCHEMA_DRIFTED",
            "Creator item detail is unavailable or malformed.",
        )
    };
    let root: Value = serde_json::from_slice(body).map_err(|_| invalid())?;
    let status_code = root
        .get("status_code")
        .and_then(Value::as_i64)
        .ok_or_else(invalid)?;
    if status_code == 8 {
        return Err(DoudouError::new(
            "CREATOR_AUTH_UNAVAILABLE",
            "Creator Studio session is not logged in.",
        ));
    }
    if status_code != 0 {
        return Err(DoudouError::new(
            "CREATOR_ITEM_INFO_FAILED",
            root.get("status_msg")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("Creator Studio rejected the item detail query."),
        )
        .with_details(json!({ "status_code": status_code })));
    }
    let aweme = root
        .get("aweme")
        .filter(|v| v.is_object())
        .ok_or_else(invalid)?;
    let aweme_id = creator_id(&aweme["aweme_id"])
        .or_else(|| creator_id(&aweme["item_id"]))
        .unwrap_or_default();
    Ok(json!({
        "aweme_id": aweme_id,
        "item_title": aweme.get("item_title").cloned().unwrap_or(Value::Null),
        "caption": aweme.get("caption").cloned().unwrap_or(Value::Null),
        "desc": aweme.get("desc").cloned().unwrap_or(Value::Null),
        "create_time": aweme.get("create_time").cloned().unwrap_or(Value::Null),
        "status": aweme.get("status").cloned().unwrap_or(Value::Null),
        "statistics": aweme.get("statistics").cloned().unwrap_or(Value::Null),
        "mix_info": aweme.get("mix_info").cloned().unwrap_or(Value::Null),
        "anchor_info": aweme.get("anchor_info").cloned().unwrap_or(Value::Null),
        "video_control": aweme.get("video_control").cloned().unwrap_or(Value::Null),
        "cover_url": crate::web::first_url(aweme.get("Cover").or_else(|| aweme.pointer("/video/cover"))),
        "raw": aweme,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn signed_request_matches_independent_hmac_vector() {
        let sts=parse_upload_auth(&json!({"auth":json!({"AccessKeyID":"key","SecretAccessKey":"secret","SessionToken":"t"}).to_string()})).unwrap();
        let url = Url::parse("https://vod.bytedanceapi.com/?app_id=1&Z=x+y&Action=A").unwrap();
        let headers = sign_aws4_request(
            "POST",
            &url,
            "vod",
            "cn-north-1",
            &sts,
            b"{}",
            "20260101T010203Z",
        )
        .unwrap();
        assert_eq!(
            headers["X-Amz-Content-Sha256"],
            "44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a"
        );
        assert_eq!(
            headers["Authorization"],
            "AWS4-HMAC-SHA256 Credential=key/20260101/cn-north-1/vod/aws4_request, SignedHeaders=x-amz-content-sha256;x-amz-date;x-amz-security-token, Signature=ef583108c09351efe408dc9fe2ed1b46407cd8ad19fde3845c248ce00cf2ccba"
        );
    }
    #[test]
    fn crc_and_slice_boundaries() {
        assert_eq!(crc32_hex(b"123456789"), "cbf43926");
        let m = 1 << 20;
        assert_eq!(UploadPlan::new(3 * m), UploadPlan::Direct);
        assert_eq!(
            UploadPlan::new(11 * m),
            UploadPlan::Multipart {
                slice_size: 5 * m,
                parts: vec![(0, 5 * m), (5 * m, 6 * m)]
            }
        );
        for (size, expected) in [
            (3 * m + 1, 5 * m),
            (100 * m, 5 * m),
            (500 * m - 1, 5 * m),
            (500 * m, 10 * m),
        ] {
            let UploadPlan::Multipart { slice_size, parts } = UploadPlan::new(size) else {
                panic!()
            };
            assert_eq!(slice_size, expected);
            assert_eq!(parts.iter().map(|p| p.1).sum::<u64>(), size);
        }
    }
    #[test]
    fn tags_use_utf16_and_nested_patch_preserves_private_visibility() {
        let input = CreateV2PayloadInput {
            title: "标题".into(),
            caption: "🐈".into(),
            tags: vec![HashtagSpan {
                name: "#猫".into(),
                id: Some("42".into()),
            }],
            extra_item_patch: Some(serde_json::from_value(json!({"common":{"custom":1}})).unwrap()),
            ..Default::default()
        };
        let body = build_create_v2_body(&input);
        let c = &body["item"]["common"];
        assert_eq!(c["item_title"], "标题");
        assert_eq!(c["caption"], "🐈");
        assert_eq!(c["text"], "标题 🐈 #猫");
        let extra: Value = serde_json::from_str(c["text_extra"].as_str().unwrap()).unwrap();
        assert_eq!(extra[0]["start"], 6);
        assert_eq!(extra[0]["end"], 8);
        assert_eq!(c["challenges"], r#"["猫"]"#);
        assert_eq!(c["music_id"], Value::Null);
        assert_eq!(c["custom"], 1);
        assert_eq!(c["visibility_type"], 1);
        assert_eq!(body["item"]["sync"]["sync_to_toutiao"], 0);
        assert_eq!(body["item"]["cover"]["cover_tools_info"], "{}");
        assert_eq!(body["item"].as_object().unwrap().len(), 9);
    }
    #[test]
    fn gateway_precedes_body_and_success_requires_id() {
        for (k, v) in [
            ("BD_PASSPORT_SECURITY_GATEWAY", "1"),
            ("X-Tt-Verify-Passport-Decision", "verify"),
        ] {
            assert!(matches!(
                parse_create_v2_response(403, &BTreeMap::from([(k.into(), v.into())]), b"")
                    .unwrap(),
                CreateV2Outcome::VerificationRequired { .. }
            ));
        }
        for body in ["", "invalid", r#"{"status_code":0}"#] {
            assert!(
                parse_create_v2_response(200, &BTreeMap::new(), body.as_bytes())
                    .unwrap_err()
                    .is_write_started()
            );
        }
        assert!(matches!(
            parse_create_v2_response(200, &BTreeMap::new(), br#"{"status_code":1}"#).unwrap(),
            CreateV2Outcome::BusinessError { .. }
        ));
        assert!(
            matches!(parse_create_v2_response(200,&BTreeMap::new(),br#"{"status_code":0,"data":{"item_id":123}}"#).unwrap(),CreateV2Outcome::Published{aweme_id,..} if aweme_id=="123")
        );
    }

    #[test]
    fn creator_comment_options_and_response_parser_match_contract() {
        assert_eq!(creator_comment_select_options("all", "all").unwrap(), "0");
        assert_eq!(
            creator_comment_select_options("unreplied", "all").unwrap(),
            "not_replied"
        );
        assert_eq!(
            creator_comment_select_options("all", "fans").unwrap(),
            "fans"
        );
        assert_eq!(
            creator_comment_select_options("question", "fans").unwrap(),
            "fans,question"
        );
        assert_eq!(
            creator_comment_select_options("bogus", "all")
                .unwrap_err()
                .code,
            "INVALID_PARAMS"
        );
        assert_eq!(creator_comment_sort_option("latest").unwrap(), 0);
        assert_eq!(creator_comment_sort_option("oldest").unwrap(), 1);
        assert_eq!(creator_comment_sort_option("hot").unwrap(), 2);
        assert_eq!(creator_comment_sort_option("smart").unwrap(), 3);
        assert_eq!(
            creator_comment_sort_option("random").unwrap_err().code,
            "INVALID_PARAMS"
        );

        let page = parse_creator_comments_response(
            br#"{"status_code":0,"total":3,"cursor":20,"has_more":1,"comments":[{"cid":"10","aweme_id":"99","text":"hello","create_time":1700000000,"digg_count":4,"reply_comment_total":2,"is_author_digged":true,"ip_label":"Guangdong","user":{"uid":"1","nickname":"Alice"}}]}"#,
            "99",
        )
        .unwrap();
        assert_eq!(page.total, 3);
        assert_eq!(page.cursor, 20);
        assert!(page.has_more);
        assert_eq!(page.comments.len(), 1);
        assert_eq!(page.comments[0]["cid"], "10");
        assert_eq!(page.comments[0]["is_author_digged"], true);
        assert_eq!(page.comments[0]["ip_label"], "Guangdong");
        assert_eq!(page.comments[0]["reported_reply_count"], 2);

        let unauth = parse_creator_comments_response(
            br#"{"status_code":8,"status_msg":"not logged in"}"#,
            "99",
        )
        .unwrap_err();
        assert_eq!(unauth.code, "CREATOR_AUTH_UNAVAILABLE");

        let biz =
            parse_creator_comments_response(br#"{"status_code":5,"status_msg":"invalid"}"#, "99")
                .unwrap_err();
        assert_eq!(biz.code, "CREATOR_COMMENTS_FAILED");
    }

    #[test]
    fn game_anchor_serializes_into_create_v2_item_anchor() {
        let input = CreateV2PayloadInput {
            video_id: "vid-1".into(),
            anchor: Some(AnchorTag {
                id: "cgm-dcb2fc8e1b2b2811".into(),
                anchor_type: 13017,
                content: r#"{"anchor_title":"魔兽世界","type":13017}"#.into(),
                name: Some("魔兽世界".into()),
                source: Some(9),
            }),
            ..Default::default()
        };
        let body = build_create_v2_body(&input);
        let anchor_str = body["item"]["anchor"]["anchor"].as_str().unwrap();
        let parsed: Value = serde_json::from_str(anchor_str).unwrap();
        assert_eq!(parsed["id"], "cgm-dcb2fc8e1b2b2811");
        assert_eq!(parsed["type"], 13017);
        assert_eq!(parsed["source"], 9);
        assert_eq!(
            parsed["content"],
            r#"{"anchor_title":"魔兽世界","type":13017}"#
        );
    }

    #[test]
    fn parse_mix_game_poi_hashtag_and_comment_upload_auth_contracts() {
        let mixes = parse_creator_mix_list_response(
            r#"{"status_code":0,"cursor":100,"has_more":false,"total":1,"mix_list":[{"mix_id":"7720671173280794666","mix_name":"魔兽攻略","desc":"合集简介","statis":{"updated_to_episode":12,"play_vv":500,"collect_vv":9},"status":{"status":2}}]}"#.as_bytes(),
        )
        .unwrap();
        assert_eq!(mixes["count"], 1);
        assert_eq!(mixes["mixes"][0]["mix_id"], "7720671173280794666");
        assert_eq!(mixes["mixes"][0]["mix_name"], "魔兽攻略");
        assert_eq!(mixes["mixes"][0]["episode_count"], 12);
        assert_eq!(mixes["mixes"][0]["next_mix_order"], 12);

        let games = parse_creator_game_search_response(
            r#"{"data":{"mount_games":[{"game_info":{"name":"魔兽世界","game_platform":5,"short_video_point":"{\"anchor_business_type\":13017,\"anchor_title\":\"魔兽世界\",\"source\":9,\"anchor_id\":\"cgm-dcb2fc8e1b2b2811\",\"anchor_content\":\"{\\\"type\\\":13017}\"}"}}]}}"#.as_bytes(),
        )
        .unwrap();
        assert_eq!(games["count"], 1);
        assert_eq!(games["games"][0]["name"], "魔兽世界");
        assert_eq!(games["games"][0]["anchor_id"], "cgm-dcb2fc8e1b2b2811");
        assert_eq!(games["games"][0]["anchor"]["type"], 13017);
        assert_eq!(games["games"][0]["anchor"]["source"], 9);

        let pois = parse_creator_poi_search_response(
            r#"{"status_code":0,"page":1,"has_more":true,"poi_list":[{"poi_id":"6762786594052147212","poi_name":"北京航空航天大学","address_info":{"city":"北京市","simple_addr":"学院路37号"}}]}"#.as_bytes(),
        )
        .unwrap();
        assert_eq!(pois["count"], 1);
        assert_eq!(pois["pois"][0]["poi_id"], "6762786594052147212");
        assert_eq!(pois["pois"][0]["poi_name"], "北京航空航天大学");

        let tags = parse_creator_hashtag_search_response(
            r#"{"status_code":0,"challenge_list":[{"cid":"1637231816730628","cha_name":"魔兽世界","view_count":999}]}"#.as_bytes(),
        )
        .unwrap();
        assert_eq!(tags["count"], 1);
        assert_eq!(tags["tags"][0]["name"], "魔兽世界");
        assert_eq!(tags["tags"][0]["cid"], "1637231816730628");

        let auth = parse_comment_upload_auth(&json!({
            "status_code": 0,
            "access_key": "ak",
            "secret_key": "sk",
            "session_token": "st",
            "service_id": "p14lwwcsbr",
            "upload_domain": "imagex.bytedanceapi.com"
        }))
        .unwrap();
        assert_eq!(auth.sts.access_key_id, "ak");
        assert_eq!(auth.service_id, "p14lwwcsbr");
        assert_eq!(auth.upload_domain, "imagex.bytedanceapi.com");
    }
}
