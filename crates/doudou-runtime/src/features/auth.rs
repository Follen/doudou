//! Headless QR code and SMS authentication flows kept alive inside the profile broker.
//!
//! Supports two complementary workflows without launching a headed browser window:
//! - **Agent / non-blocking**: `session.auth.start` opens Douyin in headless Chrome, extracts the
//!   QR PNG to disk, and returns immediately while keeping the page alive; callers can inspect
//!   `session.auth.status`, call `session.auth.refresh_qr`, complete SMS with
//!   `session.auth.sms_send` / `session.auth.sms_verify`, or wait with `session.auth.wait`.
//! - **Terminal / blocking**: `doudou session login --headless` runs start, prints the QR image
//!   path, and waits until authentication succeeds or secondary verification is required.
//!
//! Never attempts to solve or bypass CAPTCHA/slider challenges: if a slider or passkey challenge
//! appears, every operation fails closed with `VERIFICATION_REQUIRED`.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use chrono::Utc;
use doudou_cdp::{
    AxNode, CdpPageOps, ChromeSession, EvalWorld, KeyEventSpec, KeyModifiers, LoginClassification,
    MouseButton, NetworkCaptureBuffer, SessionMode, VerificationKind,
};
use doudou_core::{
    DoudouError, Result, atomic_write_bytes, profile_paths, sha256_bytes, sha256_str, utc_now,
};
use qrcode::{Color, EcLevel, QrCode};
use rqrr::BitGrid as _;
use serde_json::{Value, json};
use tokio::sync::Mutex as AsyncMutex;

const PASSPORT_CAPTURE_PATTERNS: &[&str] = &[
    "/get_qrcode",
    "/check_qrconnect",
    "/send_code",
    "/sms_login",
];

/// Login controls observed in one accessibility snapshot. IDs refer to the current document.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct AxAuthControls {
    pub secondary_verification: bool,
    pub phone_input: Option<i64>,
    pub code_input: Option<i64>,
    pub sms_tab: Option<i64>,
    pub get_code_button: Option<i64>,
    pub sms_countdown_active: bool,
    pub submit_button: Option<AxButtonControl>,
    pub refresh_qr_button: Option<i64>,
    pub inline_error: Option<String>,
    pub has_qr_panel: bool,
    pub qr_expired: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AxButtonControl {
    pub backend_dom_node_id: i64,
    pub disabled: bool,
}

fn mentions(node: &AxNode, terms: &[&str]) -> bool {
    terms
        .iter()
        .any(|term| node.name.contains(term) || node.description.contains(term))
}

fn textbox(node: &AxNode) -> bool {
    matches!(node.role.as_str(), "textbox" | "spinbutton")
}

fn qr_label(node: &AxNode) -> bool {
    matches!(
        node.role.as_str(),
        "image" | "img" | "heading" | "StaticText" | "button" | "tab"
    ) && mentions(
        node,
        &["二维码", "扫码登录", "扫码登陆", "扫描登录", "扫一扫登录"],
    )
}

struct AuthTree<'a> {
    nodes: &'a [AxNode],
    parents: Vec<Option<usize>>,
    children: Vec<Vec<usize>>,
}

impl<'a> AuthTree<'a> {
    fn new(nodes: &'a [AxNode]) -> Self {
        let ids: HashMap<_, _> = nodes
            .iter()
            .enumerate()
            .map(|(i, n)| (n.node_id.as_str(), i))
            .collect();
        let mut parents: Vec<_> = nodes
            .iter()
            .map(|n| {
                n.parent_id
                    .as_ref()
                    .and_then(|id| ids.get(id.as_str()).copied())
            })
            .collect();
        for (i, n) in nodes.iter().enumerate() {
            for id in &n.child_ids {
                if let Some(&child) = ids.get(id.as_str()) {
                    parents[child].get_or_insert(i);
                }
            }
        }
        let mut children = vec![Vec::new(); nodes.len()];
        for (i, &parent) in parents.iter().enumerate() {
            if let Some(parent) = parent {
                children[parent].push(i);
            }
        }
        Self {
            nodes,
            parents,
            children,
        }
    }

    fn subtree(&self, root: usize) -> Vec<usize> {
        let mut subtree = Vec::new();
        let mut todo = vec![root];
        while let Some(i) = todo.pop() {
            if !self.nodes[i].ignored {
                subtree.push(i);
            }
            todo.extend(self.children[i].iter().rev());
        }
        subtree
    }

    fn label(&self, i: usize) -> &str {
        let node = &self.nodes[i];
        if node.name.trim().is_empty()
            && node.role == "generic"
            && let [child] = self.children[i].as_slice()
            && !self.nodes[*child].ignored
            && self.nodes[*child].role == "StaticText"
        {
            return self.nodes[*child].name.trim();
        }
        node.name.trim()
    }

    /// Look outwards from verification labels. A class-only modal usually has
    /// role "generic". Stop before a common ancestor includes the background login form.
    fn secondary_scope(&self) -> Option<Vec<usize>> {
        let mut scopes = HashSet::new();
        let mut best = None;
        let mut found_marker = false;
        for (i, node) in self.nodes.iter().enumerate() {
            let marker = mentions(
                node,
                &["身份验证", "接收短信验证码", "发送短信验证", "安全验证"],
            );
            let verify = node.role == "button" && node.name.trim() == "验证";
            let declared_dialog = matches!(node.role.as_str(), "dialog" | "alertdialog");
            if node.ignored || !(marker || verify || declared_dialog) {
                continue;
            }
            found_marker |= marker && declared_dialog;
            let mut parent = Some(i);
            while let Some(root) = parent {
                parent = self.parents[root];
                let container = &self.nodes[root];
                if container.ignored
                    || !matches!(
                        container.role.as_str(),
                        "dialog"
                            | "alertdialog"
                            | "generic"
                            | "group"
                            | "region"
                            | "form"
                            | "section"
                    )
                {
                    continue;
                }
                let dialog = matches!(container.role.as_str(), "dialog" | "alertdialog");
                if !marker && !dialog {
                    continue;
                }
                if marker && !scopes.insert(root) {
                    break;
                }
                let scope = self.subtree(root);
                if scope.iter().any(|&j| {
                    qr_label(&self.nodes[j])
                        || textbox(&self.nodes[j]) && mentions(&self.nodes[j], &["手机号"])
                        || matches!(self.label(j), "短信登录" | "验证码登录" | "扫码登录")
                }) {
                    break;
                }
                let has_input = scope.iter().any(|&j| textbox(&self.nodes[j]));
                let has_submit = scope
                    .iter()
                    .any(|&j| matches!(self.label(j), "验证" | "确定" | "确认" | "下一步"));
                let has_send = scope.iter().any(|&j| SEND_LABELS.contains(&self.label(j)));
                let has_otp = scope.iter().any(|&j| {
                    textbox(&self.nodes[j]) && mentions(&self.nodes[j], &["验证码", "OTP"])
                });
                let verify_action = scope.iter().any(|&j| self.label(j) == "验证");
                if !marker && !(has_input && (verify_action || has_send || (has_otp && has_submit)))
                {
                    continue;
                }
                if dialog || has_otp || (has_input && has_submit) || has_send {
                    found_marker = true;
                    // A complete form already defines its scope. A send button in a
                    // sibling branch must not make a broader ancestor preferable.
                    let rank = (
                        dialog,
                        has_input && has_submit,
                        has_input,
                        std::cmp::Reverse(scope.len()),
                    );
                    if best.as_ref().is_none_or(|(prev, _)| rank > *prev) {
                        best = Some((rank, scope));
                    }
                }
                if dialog {
                    break;
                }
            }
        }
        found_marker.then(|| best.map(|(_, scope)| scope).unwrap_or_default())
    }

    /// When a non-secondary login dialog (`role="dialog"` / `"alertdialog"`) wraps the QR or
    /// primary login controls, scope primary control & expiry detection to that dialog so
    /// background Douyin feed prose (e.g. video titles mentioning "过期" or "超时") and homepage
    /// "刷新" buttons cannot falsely trigger QR expiration or clicks.
    fn primary_login_dialog_scope(&self) -> Option<Vec<usize>> {
        let mut best: Option<(usize, Vec<usize>)> = None;
        for (i, node) in self.nodes.iter().enumerate() {
            if node.ignored || !matches!(node.role.as_str(), "dialog" | "alertdialog") {
                continue;
            }
            let scope = self.subtree(i);
            let is_login_dialog = scope.iter().any(|&j| {
                let n = &self.nodes[j];
                qr_label(n)
                    || (textbox(n) && mentions(n, &["手机号", "验证码"]))
                    || matches!(self.label(j), "短信登录" | "验证码登录" | "扫码登录")
            });
            if is_login_dialog && best.as_ref().is_none_or(|(len, _)| scope.len() < *len) {
                best = Some((scope.len(), scope));
            }
        }
        best.map(|(_, scope)| scope)
    }
}

const SEND_LABELS: &[&str] = &[
    "接收短信验证码",
    "获取验证码",
    "重新发送",
    "重新获取",
    "发送验证码",
];

/// Resolve every actionable node against the same active login surface.
#[must_use]
pub fn resolve_ax_auth_controls(nodes: &[AxNode]) -> AxAuthControls {
    static COUNTDOWN: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"^[0-9]+\s*[s秒]|后重发|重新发送[(（][0-9]+")
            .expect("SMS countdown pattern")
    });
    let tree = AuthTree::new(nodes);
    let secondary_scope = tree.secondary_scope();
    let mut controls = AxAuthControls {
        secondary_verification: secondary_scope.is_some(),
        ..Default::default()
    };
    let (scope, in_login_dialog) = if let Some(sec) = secondary_scope {
        (sec, true)
    } else if let Some(primary) = tree.primary_login_dialog_scope() {
        (primary, true)
    } else {
        (
            (0..nodes.len()).filter(|&i| !nodes[i].ignored).collect(),
            false,
        )
    };
    let mut best_send = usize::MAX;
    let mut numeric_input = None;
    let mut refresh = None;
    for i in scope {
        let node = &nodes[i];
        let label = tree.label(i);
        let role = node.role.as_str();
        if !controls.secondary_verification {
            controls.has_qr_panel |= qr_label(node);
            let expired_hit = matches!(
                role,
                "StaticText" | "heading" | "button" | "generic" | "alert"
            ) && (mentions(
                node,
                &[
                    "二维码已失效",
                    "二维码已过期",
                    "二维码失效",
                    "二维码过期",
                    "重新获取二维码",
                    "重新加载二维码",
                ],
            ) || (in_login_dialog
                && mentions(node, &["已失效", "已过期"])));
            controls.qr_expired |= expired_hit;
        }
        if matches!(
            role,
            "StaticText" | "button" | "generic" | "alert" | "paragraph"
        ) {
            controls.sms_countdown_active |= COUNTDOWN.is_match(label);
            if controls.inline_error.is_none()
                && (3..=80).contains(&label.chars().count())
                && [
                    "错误",
                    "无效",
                    "不正确",
                    "频繁",
                    "上限",
                    "格式",
                    "失败",
                    "请先",
                    "请输入正确",
                ]
                .iter()
                .any(|word| label.contains(word))
            {
                controls.inline_error = Some(label.to_owned());
            }
        }
        let Some(id) = node.backend_dom_node_id else {
            continue;
        };
        if textbox(node) && !node.disabled {
            if mentions(node, &["手机号"]) {
                if !controls.secondary_verification {
                    controls.phone_input.get_or_insert(id);
                }
            } else if mentions(node, &["验证码"]) {
                controls.code_input.get_or_insert(id);
            } else if controls.secondary_verification
                && (label.is_empty() || mentions(node, &["数字", "OTP"]) || role == "spinbutton")
            {
                numeric_input.get_or_insert(id);
            }
        }
        if !matches!(role, "button" | "generic" | "link" | "tab") {
            continue;
        }
        if matches!(label, "验证" | "登录" | "确定" | "确认" | "下一步") {
            controls.submit_button.get_or_insert(AxButtonControl {
                backend_dom_node_id: id,
                disabled: node.disabled,
            });
        }
        if node.disabled {
            continue;
        }
        if matches!(label, "验证码登录" | "短信登录") {
            controls.sms_tab.get_or_insert(id);
        }
        if let Some(rank) = SEND_LABELS.iter().position(|&s| label == s)
            && rank < best_send
        {
            best_send = rank;
            controls.get_code_button = Some(id);
        }
        if label.contains("刷新二维码")
            || matches!(label, "重新获取二维码" | "重新加载二维码" | "点击刷新")
            || (in_login_dialog && label.contains("刷新"))
        {
            refresh.get_or_insert(id);
        }
    }
    controls.code_input = controls.code_input.or(numeric_input);
    if controls.qr_expired {
        controls.refresh_qr_button = refresh;
    }
    controls
}

// Sample the finder pattern to recover the module grid from the actual QR image.
// Passport supplies the PNG when captured; the DOM lookup is only the image fallback.
const QR_IMAGE_JS: &str = r#"(async (passportImage) => {
  let image = null;
  if (passportImage) {
    try {
      const img = new Image();
      img.src = passportImage;
      await img.decode();
      image = img;
    } catch (_) {
      return {};
    }
  }
  if (!image) {
    const panel = ':is(#douyin_login_comp_scan_code_qrcode,#douyin_login_comp_flat_panel,#douyin-login-new-id,#login-panel-new,[role="dialog"],[role="alertdialog"],[id*="login" i],[class*="login" i])';
    const media = ':is(img,canvas)';
    const loginText = /扫码登录|扫一扫|验证码登录|短信登录/;
    image = [...document.querySelectorAll(`${panel} ${media},${panel}${media}`)].find(el => {
      if (!el.checkVisibility()) return false;
      const marker = el.closest('[id*="qrcode" i],[class*="qrcode" i],[class*="qr-code" i]');
      if (!marker && !/二维码|扫码|qrcode/i.test(el.getAttribute('alt') || el.getAttribute('src') || '')) return false;
      for (let node = el; node && node !== document.body; node = node.parentElement) {
        const text = node.innerText || node.getAttribute('alt') || '';
        if (/下载客户端|下载抖音|抖音精选/.test(text) && !loginText.test(text)) return false;
        if (node.matches('[role="dialog"],[role="alertdialog"]')) break;
        if (node !== el && node.matches(panel) && loginText.test(text)) break;
      }
      return true;
    });
  }
  if (!image) return {};
  const w = image.naturalWidth || image.width, h = image.naturalHeight || image.height;
  let qrDataUrl = (typeof image.src === 'string' && image.src.startsWith('data:image/png;base64,')) ? image.src : null;
  if (!qrDataUrl && typeof image.toDataURL === 'function') {
    try { qrDataUrl = image.toDataURL('image/png'); } catch (_) {}
  }
  const result = {};
  if (qrDataUrl) result.qr_data_url = qrDataUrl;
  if (Math.min(w,h) < 21 || Math.max(w,h) > 2048) return result;
  const canvas = document.createElement('canvas');
  canvas.width = w; canvas.height = h;
  const ctx = canvas.getContext('2d', { willReadFrequently: true });
  if (!ctx) return result;
  ctx.fillStyle = 'white'; ctx.fillRect(0,0,w,h);
  try {
    ctx.drawImage(image,0,0);
    if (!result.qr_data_url) {
      result.qr_data_url = canvas.toDataURL('image/png');
    }
  } catch (_) {
    return result;
  }
  let pixels;
  try { pixels = ctx.getImageData(0,0,w,h).data; } catch (_) { return result; }
  const dark = (x,y) => {
    const p = (w*y+x)*4; return pixels[p]+pixels[p+1]+pixels[p+2] < 384;
  };
  let left = w, top = h, right = -1, bottom = -1;
  for (let y=0; y<h; y++) for (let x=0; x<w; x++) if (dark(x,y)) {
    left=Math.min(left,x); right=Math.max(right,x); top=Math.min(top,y); bottom=Math.max(bottom,y);
  }
  const width=right-left+1, height=bottom-top+1;
  if (width < 21 || height < 21) return result;
  // Scan the upper finder band so rounded/anti-aliased QR finder corners still report the full 7-module run.
  let bestRun = 0;
  const bandEnd = Math.min(bottom, top + Math.max(2, Math.floor(height / 30)));
  for (let y = top; y <= bandEnd; y++) {
    let sx = left;
    while (sx <= Math.min(right, left + 2) && !dark(sx, y)) sx++;
    if (sx <= right && dark(sx, y)) {
      let run = 0;
      while (sx + run <= right && dark(sx + run, y)) run++;
      if (run > bestRun) bestRun = run;
    }
  }
  const estimate=7*width/bestRun, size=21+4*Math.round((estimate-21)/4);
  if (bestRun && size>=21 && size<=177 && Math.abs(size-estimate)<1.5 && Math.abs(width-height)<=width*.05) {
    result.qr_matrix=Array.from({length:size}, (_,r) => Array.from({length:size}, (_,c) =>
      dark(left+Math.floor((c+.5)*width/size),top+Math.floor((r+.5)*height/size)) ? '1':'0').join(''));
  }
  return result;
})"#;

#[derive(Default, serde::Deserialize)]
struct QrImage {
    qr_data_url: Option<String>,
    qr_matrix: Option<Vec<String>>,
}

async fn qr_image(page: &dyn CdpPageOps, png: Option<&[u8]>) -> Value {
    let source = png.map(|bytes| format!("data:image/png;base64,{}", BASE64.encode(bytes)));
    page.eval_json(
        &format!("{QR_IMAGE_JS}({})", json!(source)),
        EvalWorld::Isolated,
    )
    .await
    .unwrap_or(Value::Null)
}

// Old recorded fake pages carry click centers. Live pages only expose AX targets.
#[derive(Clone, Copy)]
enum Target {
    Ax(i64),
    Recorded(f64, f64),
}

impl Target {
    async fn click(self, guard: &mut ChromeSession) -> Result<()> {
        ensure_action_allowed(guard).await?;
        match self {
            Self::Ax(id) => {
                guard.click_ax_node(id).await?;
            }
            Self::Recorded(x, y) => {
                guard
                    .ensure_page()
                    .await?
                    .click_xy(x, y, MouseButton::Left, 1)
                    .await?;
            }
        }
        Ok(())
    }
}

pub(crate) struct Panel {
    ax: AxAuthControls,
    document_has_content: bool,
    recording: Value,
}

enum KnownVerification {
    Unchecked,
    Checked(Option<VerificationKind>),
}

impl Panel {
    async fn read(guard: &mut ChromeSession) -> Result<Self> {
        Self::read_with_kind(guard, KnownVerification::Unchecked).await
    }

    async fn read_with_kind(
        guard: &mut ChromeSession,
        known_kind: KnownVerification,
    ) -> Result<Self> {
        let nodes = guard.ax_tree().await?;
        let mut ax = resolve_ax_auth_controls(&nodes);
        if !nodes.is_empty() && !ax.secondary_verification {
            let kind = match known_kind {
                KnownVerification::Checked(k) => k,
                KnownVerification::Unchecked => guard.detect_verification_kind().await?,
            };
            // Only promote to secondary_verification when `.second-verify-mask` is actually
            // visible in the DOM. Douyin's primary login modal renders SMS inputs alongside the
            // QR panel before the QR <img> finishes loading and must NOT wipe primary AX controls.
            if kind == Some(VerificationKind::SmsCode) && guard.has_secondary_verify_mask().await? {
                ax = AxAuthControls {
                    secondary_verification: true,
                    ..Default::default()
                };
            }
        }
        let recording = if nodes.is_empty() && guard.mode() == SessionMode::Fake {
            qr_image(guard.ensure_page().await?.as_ref(), None).await
        } else {
            Value::Null
        };
        let document_has_content = nodes
            .iter()
            .any(|n| !n.ignored && !matches!(n.role.as_str(), "RootWebArea" | "none" | "generic"));
        Ok(Self {
            ax,
            document_has_content,
            recording,
        })
    }

    fn target(&self, id: Option<i64>, rect: &str) -> Option<Target> {
        if let Some(id) = id {
            return Some(Target::Ax(id));
        }
        let r = self.recording.get(rect)?;
        Some(Target::Recorded(
            r["x"].as_f64()? + r["width"].as_f64()? / 2.0,
            r["y"].as_f64()? + r["height"].as_f64()? / 2.0,
        ))
    }

    fn sms_available(&self) -> bool {
        self.ax.secondary_verification
            || self.ax.sms_tab.is_some()
            || self.ax.phone_input.is_some()
            || self.ax.code_input.is_some()
            || self.recording["sms_available"] == true
    }

    fn countdown(&self) -> bool {
        self.ax.sms_countdown_active || self.recording["sms_countdown_active"] == true
    }

    fn error(&self) -> Option<&str> {
        self.ax
            .inline_error
            .as_deref()
            .or_else(|| self.recording["inline_error"].as_str())
    }

    fn qr_visible(&self) -> bool {
        self.ax.has_qr_panel
            || self.recording["has_qr_panel"] == true
            || self.recording["qr_data_url"].is_string()
    }

    fn has_current_qr(
        &self,
        kind: Option<VerificationKind>,
        on_douyin_page: bool,
        telemetry: &PassportTelemetry,
    ) -> bool {
        self.qr_visible()
            || kind == Some(VerificationKind::QrLogin)
            || (on_douyin_page
                && (telemetry.qrcode_index_url.is_some()
                    || (self.document_has_content
                        && (telemetry.qrcode_png.is_some() || telemetry.qr_status.is_some()))))
    }

    fn verification_kind(&self, kind: Option<VerificationKind>) -> Option<&'static str> {
        if self.ax.secondary_verification && !is_blocking_captcha(kind) {
            Some("sms_code")
        } else {
            verification_kind_str(kind)
        }
    }

    fn sms_active(&self, kind: Option<VerificationKind>) -> bool {
        self.ax.secondary_verification
            || (!self.qr_visible()
                && (matches!(
                    kind,
                    Some(VerificationKind::SmsCode | VerificationKind::QuickLoginSms)
                ) || (self.ax.code_input.is_some() && kind != Some(VerificationKind::QrLogin))))
    }
}

/// Mask a phone number so raw digits never appear in JSON responses or logs.
pub fn mask_phone(phone: &str) -> String {
    let digits: Vec<char> = phone.chars().filter(|c| !c.is_whitespace()).collect();
    if digits.len() <= 4 {
        return "****".to_owned();
    }
    if digits.len() <= 7 {
        let tail: String = digits[digits.len() - 2..].iter().collect();
        return format!("****{tail}");
    }
    let head: String = digits[..3].iter().collect();
    let tail: String = digits[digits.len() - 4..].iter().collect();
    format!("{head}****{tail}")
}

/// Decode a `data:image/...;base64,<payload>` URL into raw bytes.
pub fn decode_data_image_url(data_url: &str) -> Option<Vec<u8>> {
    let comma = data_url.find(',')?;
    let header = &data_url[..comma];
    if !header.starts_with("data:image/") || !header.contains(";base64") {
        return None;
    }
    let b64 = data_url[comma + 1..].trim();
    BASE64.decode(b64).ok().filter(|bytes| !bytes.is_empty())
}

struct DecodedQr {
    url: String,
    matrix: Vec<String>,
}

fn decode_qr_from_png(png_bytes: &[u8]) -> Option<DecodedQr> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(png_bytes));
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().ok()?;
    let (width, height) = reader.info().size();
    if !(21..=2048).contains(&width) || !(21..=2048).contains(&height) {
        return None;
    }
    let mut pixels = vec![0; reader.output_buffer_size()?];
    let frame = reader.next_frame(&mut pixels).ok()?;
    let (width, height) = (frame.width as usize, frame.height as usize);
    let channels = frame.color_type.samples();
    let mut image = rqrr::PreparedImage::prepare_from_greyscale(width, height, |x, y| {
        let start = y * frame.line_size + x * channels;
        let (luma, alpha) = match &pixels[start..start + channels] {
            [gray] => return *gray,
            [gray, alpha] => (u32::from(*gray), *alpha),
            [red, green, blue, rest @ ..] => {
                let luma =
                    (299 * u32::from(*red) + 587 * u32::from(*green) + 114 * u32::from(*blue))
                        / 1000;
                (luma, rest.first().copied().unwrap_or(255))
            }
            _ => unreachable!("PNG expands to one through four channels"),
        };
        // Composite transparent backgrounds onto the same white used by the DOM fallback.
        (255 - (255 - luma) * u32::from(alpha) / 255) as u8
    });
    image.detect_grids().into_iter().find_map(|grid| {
        let (_, url) = grid.decode().ok()?;
        // Encoding the URL again can change the QR version, error correction, and mask.
        let size = grid.grid.size();
        let matrix = (0..size)
            .map(|y| {
                (0..size)
                    .map(|x| if grid.grid.bit(y, x) { '1' } else { '0' })
                    .collect()
            })
            .collect();
        Some(DecodedQr { url, matrix })
    })
}

fn decode_qr_url_from_png(png_bytes: &[u8]) -> Option<String> {
    decode_qr_from_png(png_bytes).map(|qr| qr.url)
}

fn is_douyin_login_qr_url(raw: &str) -> bool {
    let Ok(url) = url::Url::parse(raw) else {
        return false;
    };
    if !raw
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
        || url.scheme() != "https"
    {
        return false;
    }
    let path = url.path();
    match url.host_str() {
        Some("v.douyin.com") => !path.trim_matches('/').is_empty(),
        Some("api.amemv.com") => {
            path.contains("/scan_login/")
                || path.contains("/scan_qrcode")
                || path.contains("/passport/")
        }
        Some(host) if host == "douyin.com" || host.ends_with(".douyin.com") => {
            path == "/qr"
                || path.contains("/passport/")
                || path.contains("/qrcode")
                || path.contains("/scan_login")
        }
        _ => false,
    }
}

/// Rendered terminal-scannable QR code derived from a square binary module matrix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalQr {
    /// Grid dimension (`N` for an `N x N` QR symbol, excluding quiet zone).
    pub modules: usize,
    /// ANSI black-on-white (`\x1b[30;47m`) Unicode half-block QR safe for dark and light terminals.
    pub ansi: String,
    /// Plain ANSI-free Unicode half-block QR (inverted for dark-background terminals/code blocks).
    pub text: String,
}

/// Render a square `"0"`/`"1"` QR module matrix into compact Unicode half-block terminal art.
pub fn render_qr_terminal(matrix: &[String]) -> Option<TerminalQr> {
    const QUIET: usize = 2;
    let size = matrix.len();
    if !(21..=81).contains(&size) {
        return None;
    }
    let mut grid = Vec::with_capacity(size);
    for row in matrix {
        if row.len() != size {
            return None;
        }
        let mut bits = Vec::with_capacity(size);
        for b in row.bytes() {
            match b {
                b'1' => bits.push(true),
                b'0' => bits.push(false),
                _ => return None,
            }
        }
        grid.push(bits);
    }

    let total = size + QUIET * 2;
    let is_dark = |r: usize, c: usize| -> bool {
        if r < QUIET || c < QUIET || r >= size + QUIET || c >= size + QUIET {
            false
        } else {
            grid[r - QUIET][c - QUIET]
        }
    };

    let mut ansi_lines = Vec::with_capacity(total.div_ceil(2));
    let mut text_lines = Vec::with_capacity(total.div_ceil(2));

    let mut r = 0;
    while r < total {
        let mut ansi_line = String::from("\x1b[30;47m");
        let mut text_line = String::with_capacity(total);
        for c in 0..total {
            let top_dark = is_dark(r, c);
            let bot_dark = if r + 1 < total {
                is_dark(r + 1, c)
            } else {
                false
            };
            // In ANSI black-fg (30) on white-bg (47), filled block = dark module, space = light.
            let ansi_ch = match (top_dark, bot_dark) {
                (true, true) => '█',
                (true, false) => '▀',
                (false, true) => '▄',
                (false, false) => ' ',
            };
            // In plain text (typically rendered in dark terminals/code blocks), light = filled block.
            let text_ch = match (!top_dark, !bot_dark) {
                (true, true) => '█',
                (true, false) => '▀',
                (false, true) => '▄',
                (false, false) => ' ',
            };
            ansi_line.push(ansi_ch);
            text_line.push(text_ch);
        }
        ansi_line.push_str("\x1b[0m");
        ansi_lines.push(ansi_line);
        text_lines.push(text_line);
        r += 2;
    }

    Some(TerminalQr {
        modules: size,
        ansi: ansi_lines.join("\n"),
        text: text_lines.join("\n"),
    })
}

/// Encode `data` into a square binary QR module matrix (`'1'` = dark, `'0'` = light).
pub fn encode_qr_matrix(data: &str) -> Option<Vec<String>> {
    if data.is_empty() {
        return None;
    }
    let code = QrCode::with_error_correction_level(data.as_bytes(), EcLevel::L).ok()?;
    let size = code.width();
    if !(21..=177).contains(&size) {
        return None;
    }
    let colors = code.to_colors();
    if colors.len() != size * size {
        return None;
    }
    let rows: Vec<String> = colors
        .chunks_exact(size)
        .map(|chunk| {
            chunk
                .iter()
                .map(|c| match c {
                    Color::Dark => '1',
                    Color::Light => '0',
                })
                .collect()
        })
        .collect();
    (rows.len() == size).then_some(rows)
}

fn crc32_ieee(chunk_type: [u8; 4], data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFF_u32;
    for &byte in chunk_type.iter().chain(data) {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn adler32(data: &[u8]) -> u32 {
    const MOD_ADLER: u32 = 65_521;
    let mut s1 = 1_u32;
    let mut s2 = 0_u32;
    for &byte in data {
        s1 = (s1 + u32::from(byte)) % MOD_ADLER;
        s2 = (s2 + s1) % MOD_ADLER;
    }
    (s2 << 16) | s1
}

fn zlib_stored(raw: &[u8]) -> Vec<u8> {
    const MAX_STORED_BLOCK: usize = 65_535;
    let num_blocks = raw.len().div_ceil(MAX_STORED_BLOCK).max(1);
    let mut out = Vec::with_capacity(2 + raw.len() + num_blocks * 5 + 4);
    // Zlib header: CM=8 (DEFLATE), CINFO=7 (32K window), FCHECK=1 ((0x7801 % 31) == 0).
    out.extend_from_slice(&[0x78, 0x01]);
    if raw.is_empty() {
        out.push(0x01);
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&0xFFFF_u16.to_le_bytes());
    } else {
        let mut chunks = raw.chunks(MAX_STORED_BLOCK).peekable();
        while let Some(chunk) = chunks.next() {
            let bfinal = u8::from(chunks.peek().is_none());
            let len = chunk.len() as u16;
            let nlen = !len;
            out.push(bfinal);
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&nlen.to_le_bytes());
            out.extend_from_slice(chunk);
        }
    }
    out.extend_from_slice(&adler32(raw).to_be_bytes());
    out
}

fn push_png_chunk(out: &mut Vec<u8>, chunk_type: [u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(&chunk_type);
    out.extend_from_slice(data);
    out.extend_from_slice(&crc32_ieee(chunk_type, data).to_be_bytes());
}

/// Encode a square `"0"`/`"1"` QR module matrix into an 8-bit grayscale PNG with a 4-module white quiet zone.
pub fn encode_qr_png(matrix: &[String], module_px: usize) -> Option<Vec<u8>> {
    const QUIET_MODULES: usize = 4;
    const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

    let size = matrix.len();
    if !(21..=177).contains(&size) {
        return None;
    }
    let mut grid = Vec::with_capacity(size);
    for row in matrix {
        if row.len() != size {
            return None;
        }
        let mut bits = Vec::with_capacity(size);
        for byte in row.bytes() {
            match byte {
                b'1' => bits.push(true),
                b'0' => bits.push(false),
                _ => return None,
            }
        }
        grid.push(bits);
    }

    let scale = module_px.clamp(2, 16);
    let total_modules = size + QUIET_MODULES * 2;
    let dim = total_modules * scale;
    let scanline_len = 1 + dim;
    let mut raw = Vec::with_capacity(dim * scanline_len);

    let mut white_scanline = vec![0xFF_u8; scanline_len];
    white_scanline[0] = 0; // PNG filter type 0 (None).

    for mod_r in 0..total_modules {
        if mod_r < QUIET_MODULES || mod_r >= size + QUIET_MODULES {
            for _ in 0..scale {
                raw.extend_from_slice(&white_scanline);
            }
            continue;
        }
        let row_bits = &grid[mod_r - QUIET_MODULES];
        let mut scanline = Vec::with_capacity(scanline_len);
        scanline.push(0); // PNG filter type 0 (None).
        scanline.resize(1 + QUIET_MODULES * scale, 0xFF);
        for &dark in row_bits {
            let color = if dark { 0x00_u8 } else { 0xFF_u8 };
            scanline.resize(scanline.len() + scale, color);
        }
        scanline.resize(scanline_len, 0xFF);
        for _ in 0..scale {
            raw.extend_from_slice(&scanline);
        }
    }

    let idat = zlib_stored(&raw);
    let mut ihdr = [0_u8; 13];
    ihdr[0..4].copy_from_slice(&(dim as u32).to_be_bytes());
    ihdr[4..8].copy_from_slice(&(dim as u32).to_be_bytes());
    ihdr[8] = 8; // bit depth = 8
    ihdr[9] = 0; // color type = 0 (grayscale)

    let mut png = Vec::with_capacity(8 + 25 + 12 + idat.len() + 12);
    png.extend_from_slice(&PNG_SIGNATURE);
    push_png_chunk(&mut png, *b"IHDR", &ihdr);
    push_png_chunk(&mut png, *b"IDAT", &idat);
    push_png_chunk(&mut png, *b"IEND", &[]);
    Some(png)
}

/// Normalized status returned by Douyin's `/passport/web/check_qrconnect` endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QrConnectStatus {
    New,
    Scanned,
    Confirmed,
    Refused,
    Expired,
    Other(String),
}

impl QrConnectStatus {
    fn parse(raw: &str) -> Self {
        match raw {
            "1" | "new" => Self::New,
            "2" | "scanned" => Self::Scanned,
            "3" | "confirmed" => Self::Confirmed,
            "4" | "refused" => Self::Refused,
            "5" | "expired" => Self::Expired,
            other => Self::Other(other.to_owned()),
        }
    }

    /// Return the canonical wire label for this QR connection status.
    pub fn as_str(&self) -> &str {
        match self {
            Self::New => "new",
            Self::Scanned => "scanned",
            Self::Confirmed => "confirmed",
            Self::Refused => "refused",
            Self::Expired => "expired",
            Self::Other(other) => other.as_str(),
        }
    }
}

const QR_REJECTED_MESSAGE: &str = "Douyin rejected the QR login request.";

#[derive(Debug, serde::Serialize)]
struct QrRequestError {
    error_code: Option<i64>,
    description: String,
    http_status: Option<u16>,
}

#[derive(Debug, Default)]
pub(crate) struct PassportTelemetry {
    qrcode_png: Option<Vec<u8>>,
    qrcode_index_url: Option<String>,
    qr_token_sha256: Option<String>,
    expire_time: Option<i64>,
    qr_status: Option<QrConnectStatus>,
    qr_request_error: Option<QrRequestError>,
    qr_response_pending: bool,
    send_code: Option<SmsSendReceipt>,
    sms_login_requested: bool,
    sms_login_error: Option<String>,
}

impl PassportTelemetry {
    fn blocks_qr_artifacts(&self) -> bool {
        self.qr_request_error.is_some() || self.qr_response_pending
    }
}

#[derive(Debug)]
enum SmsSendReceipt {
    Confirmed,
    Rejected(String),
}

fn inspect_passport_capture(buffer: &NetworkCaptureBuffer) -> PassportTelemetry {
    let mut out = PassportTelemetry::default();
    buffer.for_each(|ex| {
        if !PASSPORT_CAPTURE_PATTERNS
            .iter()
            .any(|path| ex.url.contains(path))
            || ex.method.eq_ignore_ascii_case("OPTIONS")
        {
            return;
        }
        let Ok(url) = url::Url::parse(&ex.url) else {
            return;
        };
        if url.scheme() != "https"
            || !url
                .host_str()
                .is_some_and(|h| h == "douyin.com" || h.ends_with(".douyin.com"))
        {
            return;
        }
        let path = url.path().trim_end_matches('/');
        out.sms_login_requested |= matches!(path, "/passport/web/sms_login" | "/sms_login")
            && ex.method.eq_ignore_ascii_case("POST");
        let is_qr_request = matches!(path, "/passport/web/get_qrcode" | "/get_qrcode");
        let json = match ex
            .response_body
            .as_deref()
            .and_then(|body| serde_json::from_slice(body).ok())
        {
            Some(json) => json,
            None if is_qr_request => Value::Null,
            None => return,
        };
        let data = json.get("data").and_then(Value::as_object);
        if is_qr_request {
            out.qrcode_png = None;
            out.qrcode_index_url = None;
            out.qr_token_sha256 = None;
            out.expire_time = None;
            out.qr_status = None;
            out.qr_request_error = None;
            out.qr_response_pending = ex.response_body.is_none();
            let error_code = data
                .and_then(|d| d.get("error_code"))
                .and_then(Value::as_i64);
            let msg = json
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if error_code.is_some_and(|c| c != 0)
                || ex.status.is_some_and(|s| !(200..300).contains(&s))
                || msg == "error"
            {
                let description = data
                    .and_then(|d| d.get("description"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(QR_REJECTED_MESSAGE);
                out.qr_request_error = Some(QrRequestError {
                    error_code,
                    description: description.to_owned(),
                    http_status: ex.status,
                });
                return;
            }
            if let Some(d) = data {
                if let Some(b64) = d.get("qrcode").and_then(Value::as_str)
                    && let Some(bytes) =
                        decode_data_image_url(b64).or_else(|| BASE64.decode(b64.trim()).ok())
                    && !bytes.is_empty()
                {
                    out.qrcode_png = Some(bytes);
                }
                if let Some(index_url) = d
                    .get("qrcode_index_url")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| is_douyin_login_qr_url(s))
                {
                    out.qrcode_index_url = Some(index_url.to_owned());
                }
                if let Some(token) = d
                    .get("token")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    out.qr_token_sha256 = Some(sha256_str(token));
                }
                if let Some(exp) = d.get("expire_time").and_then(Value::as_i64) {
                    out.expire_time = Some(exp);
                }
            }
        } else if matches!(path, "/passport/web/check_qrconnect" | "/check_qrconnect") {
            if !out.blocks_qr_artifacts()
                && let Some(st) = data
                    .and_then(|d| d.get("status"))
                    .and_then(|v| {
                        v.as_str()
                            .map(str::to_owned)
                            .or_else(|| v.as_i64().map(|n| n.to_string()))
                    })
                    .filter(|s| !s.is_empty())
            {
                out.qr_status = Some(QrConnectStatus::parse(&st));
            }
        } else if matches!(path, "/passport/web/send_code" | "/send_code") {
            let err_code = data
                .and_then(|d| d.get("error_code"))
                .and_then(Value::as_i64);
            let msg = json
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if ex.status.is_some_and(|s| (200..300).contains(&s))
                && (err_code == Some(0) || msg == "success" && err_code.is_none())
                && (msg.is_empty() || msg == "success")
            {
                out.send_code = Some(SmsSendReceipt::Confirmed);
            } else {
                let desc = data
                    .and_then(|d| d.get("description"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("Douyin rejected the SMS code request.");
                out.send_code = Some(SmsSendReceipt::Rejected(desc.to_owned()));
            }
        } else if matches!(path, "/passport/web/sms_login" | "/sms_login") {
            let err_code = data
                .and_then(|d| d.get("error_code"))
                .and_then(Value::as_i64)
                .unwrap_or(0);
            if err_code != 0
                || ex.status.is_some_and(|s| !(200..300).contains(&s))
                || json["message"] == "error"
            {
                let desc = data
                    .and_then(|d| d.get("description"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("Douyin rejected the SMS verification code.");
                out.sms_login_error = Some(desc.to_owned());
            } else {
                out.sms_login_error = None;
            }
        }
    });
    out
}

fn qr_rejected_error(
    profile_name: &str,
    err: &QrRequestError,
    page_url: &str,
    sms_available: bool,
) -> DoudouError {
    DoudouError::new("AUTH_QR_REJECTED", QR_REJECTED_MESSAGE).with_details(json!({
        "profile_id": profile_name,
        "error_code": err.error_code,
        "description": err.description,
        "http_status": err.http_status,
        "page_url": page_url,
        "sms_available": sms_available,
        "recommended_action": "Stop retrying QR login; run doudou on a local desktop/residential network, configure a non-datacenter proxy via `--chrome-flags`, or sign in locally and transfer cookies with `doudou session auth export` / `session auth import` (flagged datacenter IPs may still receive gateway KICK).",
    }))
}

fn persist_qr_png(
    home: &Path,
    data_root: &Path,
    profile_name: &str,
    png_bytes: &[u8],
) -> Result<(PathBuf, PathBuf, String)> {
    let paths = profile_paths(home, data_root, profile_name)?;
    let auth_dir = paths.diagnostics.join("auth");
    fs::create_dir_all(&auth_dir).map_err(|err| {
        DoudouError::new(
            "IO_ERROR",
            format!("Failed creating auth diagnostics directory: {err}"),
        )
    })?;
    let stamp = Utc::now().format("%Y%m%dT%H%M%SZ");
    let sha = sha256_bytes(png_bytes);
    let short = &sha[..8];
    let versioned = auth_dir.join(format!("qr-{stamp}-{short}.png"));
    let latest = auth_dir.join("latest-qr.png");
    atomic_write_bytes(&versioned, png_bytes, Some(0o600))?;
    atomic_write_bytes(&latest, png_bytes, Some(0o600))?;
    Ok((versioned, latest, sha))
}

async fn enable_passport_capture(page: &dyn CdpPageOps) -> Result<NetworkCaptureBuffer> {
    let patterns = PASSPORT_CAPTURE_PATTERNS
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    page.enable_network_capture(patterns).await
}

pub(crate) async fn check_and_settle_authenticated(
    guard: &mut ChromeSession,
    settle_budget: Duration,
) -> Result<Option<LoginClassification>> {
    let initial = guard.classify_login().await?;
    if initial.valid {
        return Ok(
            (!resolve_ax_auth_controls(&guard.ax_tree().await?).secondary_verification)
                .then_some(initial),
        );
    }
    if guard.mode() == SessionMode::Fake {
        return Ok(None);
    }
    if !initial.verification_visible && guard.has_douyin_auth_cookie().await {
        let current_url = match guard.ensure_page().await {
            Ok(p) => p.current_url().await.unwrap_or_default(),
            Err(_) => String::new(),
        };
        if !current_url.starts_with("https://www.douyin.com/chat") {
            if is_blocking_captcha(guard.detect_verification_kind().await?) {
                return Ok(None);
            }
            guard.capture_buffer().clear();
            let _ = guard.navigate_douyin("/chat").await;
        }
        let deadline = Instant::now() + settle_budget;
        while Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(300)).await;
            let probe = guard.classify_login().await?;
            if probe.valid {
                return Ok((!resolve_ax_auth_controls(&guard.ax_tree().await?)
                    .secondary_verification)
                    .then_some(probe));
            }
            if probe.verification_visible {
                return Ok(None);
            }
        }
    }
    Ok(None)
}

pub(crate) fn verification_kind_str(kind: Option<VerificationKind>) -> Option<&'static str> {
    match kind {
        Some(VerificationKind::SmsCode) => Some("sms_code"),
        Some(VerificationKind::QuickLoginSms) => Some("quick_login_sms"),
        Some(VerificationKind::Slider) => Some("slider"),
        Some(VerificationKind::QrLogin) => Some("qr_login"),
        Some(VerificationKind::Passkey) => Some("passkey"),
        Some(VerificationKind::GenericVerification | _) => Some("generic_verification"),
        None => None,
    }
}

pub(crate) fn is_blocking_captcha(kind: Option<VerificationKind>) -> bool {
    matches!(
        kind,
        Some(
            VerificationKind::Slider
                | VerificationKind::Passkey
                | VerificationKind::GenericVerification
        )
    )
}

fn on_douyin(raw: &str) -> bool {
    url::Url::parse(raw)
        .is_ok_and(|u| u.scheme() == "https" && u.host_str() == Some("www.douyin.com"))
}

/// Unified authentication surface state shared across `auth_start`, `auth_status`,
/// and `auth_refresh_qr` so every entry point agrees on the active login phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthSurfaceState {
    Authenticated,
    CaptchaBlocked(VerificationKind),
    SecondarySmsRequired,
    QrExpired,
    QrScanned,
    QrConfirmed,
    QrReady,
    PrimarySmsRequired,
    LoginRequired,
}

impl AuthSurfaceState {
    fn status_str(self) -> &'static str {
        match self {
            Self::Authenticated => "authenticated",
            Self::CaptchaBlocked(_) => "verification_required",
            Self::SecondarySmsRequired | Self::PrimarySmsRequired => "sms_required",
            Self::QrExpired => "qr_expired",
            Self::QrScanned => "qr_scanned",
            Self::QrConfirmed => "qr_confirmed",
            Self::QrReady => "qr_ready",
            Self::LoginRequired => "login_required",
        }
    }
}

pub(crate) fn classify_auth_state(
    on_douyin_page: bool,
    login: &LoginClassification,
    panel: &Panel,
    telemetry: &PassportTelemetry,
    has_live_qr_artifact: bool,
) -> AuthSurfaceState {
    classify_auth_state_at(
        on_douyin_page,
        login,
        panel,
        telemetry,
        has_live_qr_artifact,
        Utc::now().timestamp(),
    )
}

fn classify_auth_state_at(
    on_douyin_page: bool,
    login: &LoginClassification,
    panel: &Panel,
    telemetry: &PassportTelemetry,
    has_live_qr_artifact: bool,
    now_ts: i64,
) -> AuthSurfaceState {
    if login.valid && !panel.ax.secondary_verification {
        return AuthSurfaceState::Authenticated;
    }
    if let Some(kind) = login.verification_kind
        && is_blocking_captcha(Some(kind))
    {
        return AuthSurfaceState::CaptchaBlocked(kind);
    }
    if panel.ax.secondary_verification {
        return AuthSurfaceState::SecondarySmsRequired;
    }
    if !on_douyin_page {
        return AuthSurfaceState::LoginRequired;
    }
    let explicit_sms_challenge = !panel.qr_visible()
        && matches!(
            login.verification_kind,
            Some(VerificationKind::SmsCode | VerificationKind::QuickLoginSms)
        );
    if explicit_sms_challenge
        || (panel.sms_active(login.verification_kind)
            && telemetry.qrcode_index_url.is_none()
            && telemetry.qrcode_png.is_none())
    {
        return AuthSurfaceState::PrimarySmsRequired;
    }
    if telemetry.blocks_qr_artifacts()
        || (!panel.has_current_qr(login.verification_kind, on_douyin_page, telemetry)
            && !has_live_qr_artifact)
    {
        return AuthSurfaceState::LoginRequired;
    }
    match telemetry.qr_status {
        Some(QrConnectStatus::Scanned) => AuthSurfaceState::QrScanned,
        Some(QrConnectStatus::Confirmed) => AuthSurfaceState::QrConfirmed,
        Some(QrConnectStatus::Expired) => AuthSurfaceState::QrExpired,
        _ if telemetry
            .expire_time
            .is_some_and(|exp| exp >= 1_000_000_000 && now_ts >= exp) =>
        {
            AuthSurfaceState::QrExpired
        }
        None if panel.ax.qr_expired => AuthSurfaceState::QrExpired,
        _ if has_live_qr_artifact => AuthSurfaceState::QrReady,
        _ => AuthSurfaceState::LoginRequired,
    }
}

struct ResolvedQrArtifact {
    png_bytes: Vec<u8>,
    source: &'static str,
    qr_url: Option<String>,
    terminal_qr: Option<TerminalQr>,
}

impl ResolvedQrArtifact {
    fn from_decoded(qr: DecodedQr, bytes: &[u8], source: &'static str) -> Option<Self> {
        is_douyin_login_qr_url(&qr.url).then(|| Self {
            png_bytes: bytes.to_vec(),
            source,
            qr_url: Some(qr.url),
            terminal_qr: render_qr_terminal(&qr.matrix),
        })
    }
}

async fn resolve_qr_artifact(
    page: &dyn CdpPageOps,
    panel: &Panel,
    telemetry: &PassportTelemetry,
) -> Option<ResolvedQrArtifact> {
    if telemetry.blocks_qr_artifacts() {
        return None;
    }
    if let Some(bytes) = telemetry.qrcode_png.as_deref()
        && let Some(qr) = decode_qr_from_png(bytes)
    {
        return ResolvedQrArtifact::from_decoded(qr, bytes, "passport_url");
    }
    if let Some(url) = telemetry.qrcode_index_url.as_deref()
        && let Some(matrix) = encode_qr_matrix(url)
    {
        let terminal_qr = render_qr_terminal(&matrix);
        let png_bytes = telemetry
            .qrcode_png
            .clone()
            .or_else(|| encode_qr_png(&matrix, 8));
        if let Some(png_bytes) = png_bytes {
            return Some(ResolvedQrArtifact {
                png_bytes,
                source: "passport_url",
                qr_url: Some(url.to_owned()),
                terminal_qr,
            });
        }
    }

    let qr = if panel.recording.is_object() {
        panel.recording.clone()
    } else {
        qr_image(page, telemetry.qrcode_png.as_deref()).await
    };
    let image: QrImage = serde_json::from_value(qr).unwrap_or_default();
    let (png_bytes, source) = if let Some(bytes) = &telemetry.qrcode_png {
        (bytes.clone(), "passport_api")
    } else {
        let bytes = decode_data_image_url(image.qr_data_url.as_deref()?)?;
        if let Some(qr) = decode_qr_from_png(&bytes) {
            return ResolvedQrArtifact::from_decoded(qr, &bytes, "dom_data_url");
        }
        (bytes, "dom_data_url")
    };
    let terminal_qr = image.qr_matrix.as_deref().and_then(render_qr_terminal);
    Some(ResolvedQrArtifact {
        png_bytes,
        source,
        qr_url: None,
        terminal_qr,
    })
}

/// Start headless authentication: open Douyin in headless Chrome, capture QR PNG to disk,
/// and return immediately while keeping the page alive inside the broker.
pub async fn auth_start(
    session: &Arc<AsyncMutex<ChromeSession>>,
    home: &Path,
    data_root: &Path,
    profile_name: &str,
    params: &Value,
) -> Result<Value> {
    let force_reload = params
        .get("force_reload")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut guard = session.lock().await;
    let is_fake = guard.mode() == SessionMode::Fake;
    let page = guard.ensure_page().await?;
    enable_passport_capture(page.as_ref()).await?;

    let current_url = page.current_url().await.unwrap_or_default();
    if force_reload || !on_douyin(&current_url) {
        let kind = guard.detect_verification_kind().await?;
        if is_blocking_captcha(kind) {
            return Ok(blocked_result(profile_name, kind));
        }
        page.capture_buffer().clear();
        let _ = guard.navigate_douyin("/chat").await?;
    }

    if let Some(login) = check_and_settle_authenticated(&mut guard, Duration::from_secs(6)).await? {
        let status = guard.status().await;
        return Ok(json!({
            "status": "authenticated",
            "profile_id": profile_name,
            "login": login,
            "page_url": status.page_url,
            "checked_at": utc_now(),
        }));
    }

    let page = guard.ensure_page().await?;
    let capture_buf = page.capture_buffer();
    let wait_budget = if is_fake {
        Duration::from_millis(200)
    } else {
        Duration::from_secs(15)
    };
    let sms_only_grace_deadline = if is_fake {
        Instant::now()
    } else {
        Instant::now() + Duration::from_secs(3)
    };
    let deadline = Instant::now() + wait_budget;

    loop {
        let login = guard.classify_login().await?;
        let panel = Panel::read_with_kind(
            &mut guard,
            KnownVerification::Checked(login.verification_kind),
        )
        .await?;
        let telemetry = inspect_passport_capture(&capture_buf);
        let page_url = page.current_url().await.unwrap_or_default();
        let on_douyin_page = on_douyin(&page_url);

        match classify_auth_state(on_douyin_page, &login, &panel, &telemetry, false) {
            AuthSurfaceState::Authenticated => {
                let status = guard.status().await;
                return Ok(json!({
                    "status": "authenticated",
                    "profile_id": profile_name,
                    "login": login,
                    "page_url": status.page_url,
                    "checked_at": utc_now(),
                }));
            }
            AuthSurfaceState::CaptchaBlocked(kind) => {
                return Ok(blocked_result(profile_name, Some(kind)));
            }
            AuthSurfaceState::SecondarySmsRequired => {
                return Ok(json!({
                    "status": "sms_required",
                    "profile_id": profile_name,
                    "sms_available": true,
                    "verification_kind": panel.verification_kind(login.verification_kind),
                    "page_url": page_url,
                    "checked_at": utc_now(),
                }));
            }
            AuthSurfaceState::PrimarySmsRequired => {
                if Instant::now() >= sms_only_grace_deadline {
                    return Ok(json!({
                        "status": "sms_required",
                        "profile_id": profile_name,
                        "sms_available": true,
                        "verification_kind": panel.verification_kind(login.verification_kind),
                        "page_url": page_url,
                        "checked_at": utc_now(),
                    }));
                }
            }
            _ if on_douyin_page => {
                if let Some(err) = &telemetry.qr_request_error {
                    return Err(qr_rejected_error(
                        profile_name,
                        err,
                        &page_url,
                        panel.sms_available(),
                    ));
                }
                let artifact = resolve_qr_artifact(page.as_ref(), &panel, &telemetry).await;
                let state = classify_auth_state(
                    on_douyin_page,
                    &login,
                    &panel,
                    &telemetry,
                    artifact.is_some(),
                );
                if matches!(
                    state,
                    AuthSurfaceState::QrExpired
                        | AuthSurfaceState::QrScanned
                        | AuthSurfaceState::QrConfirmed
                        | AuthSurfaceState::QrReady
                ) && let Some(artifact) = artifact
                {
                    let (versioned, latest, sha) =
                        persist_qr_png(home, data_root, profile_name, &artifact.png_bytes)?;
                    let status_str = if state == AuthSurfaceState::QrExpired {
                        "qr_expired"
                    } else {
                        "qr_ready"
                    };
                    let payload = json!({
                        "status": status_str,
                        "profile_id": profile_name,
                        "qr_image_path": versioned.display().to_string(),
                        "qr_latest_path": latest.display().to_string(),
                        "qr_sha256": sha,
                        "qr_source": artifact.source,
                        "qr_url": artifact.qr_url.or(telemetry.qrcode_index_url),
                        "qr_token_sha256": telemetry.qr_token_sha256,
                        "qr_status": telemetry.qr_status.as_ref().map_or("new", QrConnectStatus::as_str),
                        "qr_modules": artifact.terminal_qr.as_ref().map(|q| q.modules),
                        "qr_terminal": artifact.terminal_qr.as_ref().map(|q| q.ansi.as_str()),
                        "qr_text": artifact.terminal_qr.as_ref().map(|q| q.text.as_str()),
                        "expire_time": telemetry.expire_time,
                        "sms_available": panel.sms_available(),
                        "verification_kind": verification_kind_str(login.verification_kind),
                        "page_url": page_url,
                        "checked_at": utc_now(),
                    });
                    if let Some(auth_dir) = latest.parent()
                        && let Ok(meta_bytes) = serde_json::to_vec_pretty(&payload)
                    {
                        let _ = atomic_write_bytes(
                            &auth_dir.join("latest-qr.json"),
                            &meta_bytes,
                            Some(0o600),
                        );
                    }
                    return Ok(payload);
                }
            }
            _ => {}
        }

        if Instant::now() >= deadline {
            return Err(DoudouError::new(
                "AUTH_QR_NOT_READY",
                "Timed out waiting for the Douyin QR login modal or SMS form in headless Chrome.",
            )
            .with_details(json!({
                "profile_id": profile_name,
                "verification_kind": verification_kind_str(login.verification_kind),
                "sms_available": panel.sms_available(),
            })));
        }
        tokio::time::sleep(Duration::from_millis(if is_fake { 20 } else { 300 })).await;
    }
}

/// Inspect the live headless authentication page without reloading it.
pub async fn auth_status(
    session: &Arc<AsyncMutex<ChromeSession>>,
    home: &Path,
    data_root: &Path,
    profile_name: &str,
) -> Result<Value> {
    let mut guard = session.lock().await;
    let paths = profile_paths(home, data_root, profile_name)?;
    let latest_qr = paths.diagnostics.join("auth").join("latest-qr.png");

    if let Some(login) = check_and_settle_authenticated(&mut guard, Duration::from_secs(5)).await? {
        let status = guard.status().await;
        return Ok(json!({
            "status": "authenticated",
            "profile_id": profile_name,
            "qr_error": inspect_passport_capture(&guard.capture_buffer()).qr_request_error,
            "login": login,
            "page_url": status.page_url,
            "checked_at": utc_now(),
        }));
    }

    let page = guard.ensure_page().await?;
    let capture_buf = page.capture_buffer();
    let login = guard.classify_login().await?;
    let panel = Panel::read_with_kind(
        &mut guard,
        KnownVerification::Checked(login.verification_kind),
    )
    .await?;
    let telemetry = inspect_passport_capture(&capture_buf);
    let page_url = page.current_url().await.unwrap_or_default();
    let on_douyin_page = on_douyin(&page_url);

    let mut qr_image_path_opt: Option<String> = None;
    let mut qr_latest_path_opt = (!telemetry.blocks_qr_artifacts() && latest_qr.is_file())
        .then(|| latest_qr.display().to_string());
    let mut qr_sha256_opt: Option<String> = None;
    let mut qr_source_opt: Option<&'static str> = None;
    let mut qr_url = None;
    let mut qr_terminal_opt: Option<TerminalQr> = None;

    let pre_state = classify_auth_state(on_douyin_page, &login, &panel, &telemetry, false);
    let state = if on_douyin_page && pre_state == AuthSurfaceState::LoginRequired {
        let artifact = resolve_qr_artifact(page.as_ref(), &panel, &telemetry).await;
        let has_live_qr = artifact.is_some();
        let resolved = classify_auth_state(on_douyin_page, &login, &panel, &telemetry, has_live_qr);
        if resolved == AuthSurfaceState::QrReady
            && let Some(artifact) = artifact
        {
            let live_sha = sha256_bytes(&artifact.png_bytes);
            let existing_sha = fs::read(&latest_qr).ok().map(|b| sha256_bytes(&b));
            if existing_sha.as_deref() == Some(live_sha.as_str()) {
                qr_latest_path_opt = Some(latest_qr.display().to_string());
                qr_sha256_opt = Some(live_sha);
            } else {
                let (versioned, latest, sha) =
                    persist_qr_png(home, data_root, profile_name, &artifact.png_bytes)?;
                qr_image_path_opt = Some(versioned.display().to_string());
                qr_latest_path_opt = Some(latest.display().to_string());
                qr_sha256_opt = Some(sha);
            }
            qr_source_opt = Some(artifact.source);
            qr_url = artifact.qr_url.or(telemetry.qrcode_index_url);
            qr_terminal_opt = artifact.terminal_qr;
        }
        resolved
    } else {
        if matches!(
            pre_state,
            AuthSurfaceState::QrExpired
                | AuthSurfaceState::QrScanned
                | AuthSurfaceState::QrConfirmed
        ) {
            qr_url = match telemetry
                .qrcode_png
                .as_deref()
                .and_then(decode_qr_url_from_png)
            {
                Some(url) => is_douyin_login_qr_url(&url).then_some(url),
                None => telemetry.qrcode_index_url,
            };
        }
        pre_state
    };

    Ok(json!({
        "status": state.status_str(),
        "profile_id": profile_name,
        "qr_error": telemetry.qr_request_error,
        "qr_image_path": qr_image_path_opt,
        "qr_latest_path": qr_latest_path_opt,
        "qr_sha256": qr_sha256_opt,
        "qr_source": qr_source_opt,
        "qr_url": qr_url,
        "qr_token_sha256": telemetry.qr_token_sha256,
        "qr_modules": qr_terminal_opt.as_ref().map(|q| q.modules),
        "qr_terminal": qr_terminal_opt.as_ref().map(|q| q.ansi.as_str()),
        "qr_text": qr_terminal_opt.as_ref().map(|q| q.text.as_str()),
        "qr_status": telemetry.qr_status.as_ref().map(QrConnectStatus::as_str),
        "expire_time": telemetry.expire_time,
        "sms_available": panel.sms_available(),
        "sms_countdown_active": panel.countdown(),
        "inline_error": panel.error(),
        "verification_kind": panel.verification_kind(login.verification_kind),
        "page_url": page_url,
        "checked_at": utc_now(),
    }))
}

/// Refresh an expired or stale QR code on the live headless page and save the updated PNG.
pub async fn auth_refresh_qr(
    session: &Arc<AsyncMutex<ChromeSession>>,
    home: &Path,
    data_root: &Path,
    profile_name: &str,
) -> Result<Value> {
    let previous_sha = {
        let paths = profile_paths(home, data_root, profile_name)?;
        let latest = paths.diagnostics.join("auth").join("latest-qr.png");
        fs::read(&latest).ok().map(|b| sha256_bytes(&b))
    };

    {
        let mut guard = session.lock().await;
        let page = guard.ensure_page().await?;
        let login = guard.classify_login().await?;
        let panel = Panel::read_with_kind(
            &mut guard,
            KnownVerification::Checked(login.verification_kind),
        )
        .await?;
        let page_url = page.current_url().await.unwrap_or_default();
        let telemetry = inspect_passport_capture(&page.capture_buffer());
        match classify_auth_state(on_douyin(&page_url), &login, &panel, &telemetry, false) {
            AuthSurfaceState::CaptchaBlocked(kind) => {
                return Ok(blocked_result(profile_name, Some(kind)));
            }
            AuthSurfaceState::Authenticated | AuthSurfaceState::SecondarySmsRequired => {
                drop(guard);
                return auth_status(session, home, data_root, profile_name).await;
            }
            _ => {}
        }
        let capture = enable_passport_capture(page.as_ref()).await?;
        capture.clear();
        if let Some(button) = panel.target(panel.ax.refresh_qr_button, "refresh_rect") {
            if let Err(err) = button.click(&mut guard).await {
                return auth_outcome(Err(err));
            }
            tokio::time::sleep(Duration::from_millis(
                if guard.mode() == SessionMode::Fake {
                    20
                } else {
                    800
                },
            ))
            .await;
        } else {
            if let Err(err) = ensure_action_allowed(&mut guard).await {
                return auth_outcome(Err(err));
            }
            guard.navigate_douyin("/chat").await?;
        }
    }

    let mut result = auth_start(session, home, data_root, profile_name, &json!({})).await?;
    if let Some(obj) = result.as_object_mut() {
        let new_sha = obj
            .get("qr_sha256")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        obj.insert(
            "qr_changed".to_owned(),
            json!(previous_sha.is_some() && previous_sha != new_sha),
        );
    }
    Ok(result)
}

pub(crate) fn blocked_result(profile: &str, kind: Option<VerificationKind>) -> Value {
    json!({ "status": "verification_required", "profile_id": profile,
        "verification_kind": verification_kind_str(kind), "checked_at": utc_now(),
        "message": "Complete the verification challenge in a local desktop with `doudou session login`." })
}

async fn ensure_action_allowed(guard: &mut ChromeSession) -> Result<()> {
    let kind = guard.detect_verification_kind().await?;
    if is_blocking_captcha(kind) {
        return Err(DoudouError::new(
            "VERIFICATION_REQUIRED",
            "An interactive verification challenge is visible.",
        )
        .with_details(blocked_result(&guard.paths().profile_id, kind)));
    }
    Ok(())
}

fn auth_outcome(result: Result<Value>) -> Result<Value> {
    match result {
        Err(DoudouError {
            code,
            details: Some(details),
            ..
        }) if code == "VERIFICATION_REQUIRED" && details["status"] == "verification_required" => {
            Ok(details)
        }
        other => other,
    }
}

async fn fill_input(
    guard: &mut ChromeSession,
    page: &dyn CdpPageOps,
    target: Target,
    text: &str,
    digit_keys: bool,
) -> Result<()> {
    target.click(guard).await?;
    let select_all = KeyEventSpec {
        key: "a".to_owned(),
        code: Some("KeyA".to_owned()),
        windows_virtual_key_code: Some(65),
        modifiers: KeyModifiers {
            ctrl: !cfg!(target_os = "macos"),
            meta: cfg!(target_os = "macos"),
            ..Default::default()
        },
        text: None,
    };
    ensure_action_allowed(guard).await?;
    page.dispatch_key(&select_all).await?;
    ensure_action_allowed(guard).await?;
    page.dispatch_key(&KeyEventSpec::named("Backspace")).await?;
    if digit_keys && text.bytes().all(|b| b.is_ascii_digit()) {
        for digit in text.bytes() {
            ensure_action_allowed(guard).await?;
            let key = char::from(digit);
            page.dispatch_key(&KeyEventSpec {
                key: key.to_string(),
                code: Some(format!("Digit{key}")),
                windows_virtual_key_code: Some(i32::from(digit)),
                modifiers: KeyModifiers::default(),
                text: Some(key.to_string()),
            })
            .await?;
        }
    } else {
        ensure_action_allowed(guard).await?;
        page.insert_text(text).await?;
    }
    Ok(())
}

async fn initial_sms_state(guard: &mut ChromeSession, profile: &str) -> Result<Option<Value>> {
    let login = guard.classify_login().await?;
    if is_blocking_captcha(login.verification_kind) {
        return Ok(Some(blocked_result(profile, login.verification_kind)));
    }
    if login.valid && !resolve_ax_auth_controls(&guard.ax_tree().await?).secondary_verification {
        return Ok(Some(
            json!({ "status": "authenticated", "profile_id": profile, "login": login,
            "page_url": guard.status().await.page_url, "checked_at": utc_now() }),
        ));
    }
    Ok(None)
}

async fn send_sms(guard: &mut ChromeSession, profile: &str, phone: Option<&str>) -> Result<Value> {
    let page = guard.ensure_page().await?;
    let buffer = enable_passport_capture(page.as_ref()).await?;
    if let Some(result) = initial_sms_state(guard, profile).await? {
        return Ok(result);
    }
    if !on_douyin(&page.current_url().await?) {
        ensure_action_allowed(guard).await?;
        buffer.clear();
        guard.navigate_douyin("/chat").await?;
    }
    let fake = guard.mode() == SessionMode::Fake;
    let mut panel = Panel::read(guard).await?;
    let ready_by = Instant::now() + Duration::from_secs(2);
    while !fake && !panel.sms_available() && Instant::now() < ready_by {
        if let Some(result) = initial_sms_state(guard, profile).await? {
            return Ok(result);
        }
        buffer.wait_change(Duration::from_millis(100)).await;
        panel = Panel::read(guard).await?;
    }
    if !panel.ax.secondary_verification
        && panel.ax.code_input.is_none()
        && panel.ax.phone_input.is_none()
        && let Some(tab) = panel.target(panel.ax.sms_tab, "sms_tab_rect")
    {
        tab.click(guard).await?;
        tokio::time::sleep(Duration::from_millis(if fake { 20 } else { 400 })).await;
        panel = Panel::read(guard).await?;
    }
    ensure_action_allowed(guard).await?;
    let phone = phone.filter(|_| !panel.ax.secondary_verification);
    let masked = phone.map(mask_phone);
    if let Some(phone) = phone
        && !panel.countdown()
    {
        let field = panel
            .target(panel.ax.phone_input, "phone_rect")
            .ok_or_else(|| {
                DoudouError::new(
                    "AUTH_SMS_FORM_NOT_FOUND",
                    "The login panel has no phone number input.",
                )
            })?;
        fill_input(guard, page.as_ref(), field, phone, false).await?;
        panel = Panel::read(guard).await?;
    }
    ensure_action_allowed(guard).await?;
    if panel.countdown() {
        return Ok(
            json!({ "status": "sms_sent", "profile_id": profile, "phone_masked": masked,
            "already_cooling_down": true, "checked_at": utc_now() }),
        );
    }
    let send = panel
        .target(panel.ax.get_code_button, "get_code_rect")
        .ok_or_else(|| {
            DoudouError::new(
                "AUTH_SMS_BUTTON_NOT_FOUND",
                "The active login panel has no enabled SMS code button.",
            )
        })?;
    buffer.clear();
    send.click(guard).await?;
    let deadline = Instant::now() + Duration::from_millis(if fake { 80 } else { 3000 });
    loop {
        ensure_action_allowed(guard).await?;
        let after = Panel::read(guard).await?;
        let telemetry = inspect_passport_capture(&buffer);
        let countdown = after.countdown()
            && (!panel.ax.secondary_verification || after.ax.secondary_verification);
        if let Some(SmsSendReceipt::Rejected(msg)) = telemetry.send_code {
            return Err(DoudouError::new("AUTH_SMS_SEND_FAILED", msg));
        }
        if telemetry.send_code.is_some() || countdown {
            return Ok(
                json!({ "status": "sms_sent", "profile_id": profile, "phone_masked": masked,
                "countdown_active": countdown, "checked_at": utc_now() }),
            );
        }
        if let Some(msg) = after.error().filter(|msg| Some(*msg) != panel.error()) {
            return Err(DoudouError::new("AUTH_SMS_SEND_FAILED", msg));
        }
        if Instant::now() >= deadline {
            break;
        }
        buffer
            .wait_change(Duration::from_millis(if fake { 20 } else { 200 }))
            .await;
    }
    Err(DoudouError::new(
        "AUTH_SMS_SEND_FAILED",
        "Timed out waiting for Douyin to confirm the SMS code request.",
    )
    .with_details(
        json!({ "profile_id": profile, "phone_masked": masked, "countdown_active": false }),
    ))
}

/// Request an SMS code for the active login form.
pub async fn auth_sms_send(
    session: &Arc<AsyncMutex<ChromeSession>>,
    _home: &Path,
    _data_root: &Path,
    profile_name: &str,
    params: &Value,
) -> Result<Value> {
    let phone = params["phone"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    auth_outcome(send_sms(&mut *session.lock().await, profile_name, phone).await)
}

async fn verify_sms(guard: &mut ChromeSession, profile: &str, code: &str) -> Result<Value> {
    let page = guard.ensure_page().await?;
    let buffer = enable_passport_capture(page.as_ref()).await?;
    if let Some(result) = initial_sms_state(guard, profile).await? {
        return Ok(result);
    }
    let fake = guard.mode() == SessionMode::Fake;
    let panel = Panel::read(guard).await?;
    let field = panel
        .target(panel.ax.code_input, "code_rect")
        .ok_or_else(|| {
            DoudouError::new(
                "AUTH_SMS_FORM_NOT_FOUND",
                "The active login panel has no SMS code input.",
            )
        })?;
    let secondary = panel.ax.secondary_verification;
    // Some OTP forms submit on the last keyup. Start a fresh attempt before typing.
    buffer.clear();
    fill_input(guard, page.as_ref(), field, code, secondary).await?;
    let ready_by = Instant::now() + Duration::from_millis(if fake { 60 } else { 800 });
    let before_submit = loop {
        ensure_action_allowed(guard).await?;
        let after = Panel::read(guard).await?;
        let telemetry = inspect_passport_capture(&buffer);
        if let Some(msg) = telemetry.sms_login_error {
            return Err(DoudouError::new("AUTH_SMS_VERIFY_FAILED", msg));
        }
        if telemetry.sms_login_requested {
            break after;
        }
        if secondary != after.ax.secondary_verification {
            if let Some(result) = initial_sms_state(guard, profile).await? {
                return Ok(result);
            }
            return Err(DoudouError::new(
                "AUTH_SMS_FORM_NOT_FOUND",
                "The verification panel changed while entering the code.",
            ));
        }
        if !after.ax.submit_button.is_some_and(|button| button.disabled) {
            break after;
        }
        if Instant::now() >= ready_by {
            return Err(DoudouError::new(
                "SMS_VERIFY_DISABLED",
                "The verification button is still disabled after code entry.",
            ));
        }
        tokio::time::sleep(Duration::from_millis(if fake { 10 } else { 80 })).await;
    };
    if !inspect_passport_capture(&buffer).sms_login_requested {
        let submit = before_submit.target(
            before_submit
                .ax
                .submit_button
                .map(|b| b.backend_dom_node_id),
            "submit_rect",
        );
        if let Some(submit) = submit {
            submit.click(guard).await?;
        } else if !secondary
            && before_submit
                .target(before_submit.ax.code_input, "code_rect")
                .is_some()
        {
            ensure_action_allowed(guard).await?;
            page.dispatch_key(&KeyEventSpec::named("Enter")).await?;
        } else {
            return Err(DoudouError::new(
                "AUTH_SMS_FORM_NOT_FOUND",
                "The active verification panel has no submit button.",
            ));
        }
    }
    let deadline = Instant::now() + Duration::from_millis(if fake { 200 } else { 15000 });
    loop {
        if let Some(login) = check_and_settle_authenticated(guard, Duration::from_secs(4)).await? {
            return Ok(
                json!({ "status": "authenticated", "profile_id": profile, "login": login,
                "page_url": guard.status().await.page_url, "checked_at": utc_now() }),
            );
        }
        ensure_action_allowed(guard).await?;
        let after = Panel::read(guard).await?;
        if let Some(msg) = inspect_passport_capture(&buffer)
            .sms_login_error
            .as_deref()
            .or_else(|| {
                after
                    .error()
                    .filter(|msg| Some(*msg) != before_submit.error())
            })
        {
            return Err(DoudouError::new("AUTH_SMS_VERIFY_FAILED", msg)
                .with_details(json!({ "profile_id": profile })));
        }
        if Instant::now() >= deadline {
            break;
        }
        buffer
            .wait_change(Duration::from_millis(if fake { 25 } else { 350 }))
            .await;
    }
    Err(DoudouError::new(
        "AUTH_SMS_VERIFY_FAILED",
        "Timed out waiting for SMS login confirmation on Douyin.",
    )
    .with_details(json!({ "profile_id": profile })))
}

/// Enter the user-supplied code and verify the resulting session.
pub async fn auth_sms_verify(
    session: &Arc<AsyncMutex<ChromeSession>>,
    _home: &Path,
    _data_root: &Path,
    profile_name: &str,
    params: &Value,
) -> Result<Value> {
    let code = params["code"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            DoudouError::new(
                "MISSING_ARGUMENT",
                "A non-empty SMS verification code is required.",
            )
        })?;
    auth_outcome(verify_sms(&mut *session.lock().await, profile_name, code).await)
}

/// Poll the live headless auth page until authenticated, SMS required, captcha blocked, or timed out.
pub async fn auth_wait(
    session: &Arc<AsyncMutex<ChromeSession>>,
    home: &Path,
    data_root: &Path,
    profile_name: &str,
    params: &Value,
) -> Result<Value> {
    let timeout_seconds = params
        .get("timeout_seconds")
        .and_then(Value::as_f64)
        .unwrap_or(180.0)
        .clamp(1.0, 600.0);
    let auto_refresh = params
        .get("auto_refresh")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let (is_fake, capture_buf) = {
        let guard = session.lock().await;
        (guard.mode() == SessionMode::Fake, guard.capture_buffer())
    };

    let deadline = Instant::now() + Duration::from_secs_f64(timeout_seconds);
    let mut refresh_count = 0u32;

    while Instant::now() < deadline {
        let snap = auth_status(session, home, data_root, profile_name).await?;
        let state = snap
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("login_required");
        match state {
            "authenticated" | "sms_required" => return Ok(snap),
            "verification_required" => {
                return Err(DoudouError::new(
                    "VERIFICATION_REQUIRED",
                    "Headless authentication encountered a slider or passkey challenge. Use `doudou session login` in a local desktop terminal.",
                )
                .with_details(snap));
            }
            _ if snap["qr_error"].is_object() => {
                return Err(
                    DoudouError::new("AUTH_QR_REJECTED", QR_REJECTED_MESSAGE).with_details(snap)
                );
            }
            "qr_expired" => {
                if auto_refresh && refresh_count < 3 {
                    refresh_count += 1;
                    let _ = auth_refresh_qr(session, home, data_root, profile_name).await?;
                } else {
                    return Ok(snap);
                }
            }
            _ => {}
        }
        let step = Duration::from_millis(if is_fake { 25 } else { 300 });
        capture_buf.wait_change(step).await;
    }

    Err(DoudouError::new(
        "AUTH_LOGIN_TIMEOUT",
        format!(
            "Headless authentication for profile `{profile_name}` did not complete within {timeout_seconds:.0}s."
        ),
    )
    .with_details(json!({
        "profile_id": profile_name,
        "timeout_seconds": timeout_seconds,
        "qr_refreshes": refresh_count,
    })))
}

#[cfg(test)]
mod tests {
    mod qr;

    use super::*;
    use std::collections::BTreeMap;

    fn ax(id: i64, parent: i64, role: &str, name: &str) -> AxNode {
        AxNode {
            node_id: id.to_string(),
            parent_id: (parent != 0).then(|| parent.to_string()),
            role: role.to_owned(),
            name: name.to_owned(),
            description: String::new(),
            value: String::new(),
            disabled: false,
            focused: false,
            ignored: false,
            backend_dom_node_id: Some(id),
            child_ids: Vec::new(),
        }
    }

    fn secondary_nodes(role: &str) -> Vec<AxNode> {
        let mut ignored = ax(11, 10, "generic", "获取验证码");
        ignored.ignored = true;
        ignored.child_ids.push("14".into());
        let mut verify = ax(15, 11, "button", "验证");
        verify.disabled = true;
        vec![
            ax(1, 0, "RootWebArea", ""),
            ax(2, 1, "image", "扫码登录二维码"),
            ax(3, 1, "textbox", "手机号"),
            ax(4, 1, "button", "获取验证码"),
            ax(5, 1, "button", "登录"),
            ax(6, 1, "textbox", "验证码"),
            ax(7, 1, "StaticText", "60 秒后重发"),
            ax(8, 1, "StaticText", "二维码已过期"),
            ax(9, 1, "tab", "短信登录"),
            ax(10, 1, role, ""),
            ignored,
            ax(12, 11, "button", "发送短信验证"),
            ax(13, 11, "button", "接收短信验证码"),
            ax(14, 0, "textbox", ""),
            verify,
            ax(16, 11, "heading", "身份验证"),
            ax(17, 1, "StaticText", "登录失败"),
            ax(18, 1, "button", "刷新二维码"),
            ax(19, 11, "button", "获取验证码"),
        ]
    }

    #[test]
    fn secondary_dialog_owns_every_control_even_with_a_full_login_panel_behind_it() {
        for role in ["dialog", "generic"] {
            assert_eq!(
                resolve_ax_auth_controls(&secondary_nodes(role)),
                AxAuthControls {
                    secondary_verification: true,
                    code_input: Some(14),
                    get_code_button: Some(13),
                    submit_button: Some(AxButtonControl {
                        backend_dom_node_id: 15,
                        disabled: true
                    }),
                    ..Default::default()
                }
            );
        }
        let mut missing = secondary_nodes("dialog");
        missing.retain(|n| !matches!(n.backend_dom_node_id, Some(13 | 19)));
        assert!(resolve_ax_auth_controls(&missing).get_code_button.is_none());
    }

    #[test]
    fn quick_login_resolves_phone_code_buttons_countdown_and_inline_error() {
        let mut phone = ax(2, 1, "textbox", "");
        phone.description = "输入手机号".into();
        let nodes = vec![
            ax(1, 0, "dialog", "快捷登录"),
            phone,
            ax(3, 1, "textbox", "验证码"),
            ax(4, 1, "generic", "获取验证码"),
            ax(5, 1, "button", "登录"),
            ax(6, 1, "tab", "验证码登录"),
            ax(7, 1, "StaticText", "59 s"),
            ax(8, 1, "alert", "手机号格式错误"),
        ];
        assert_eq!(
            resolve_ax_auth_controls(&nodes),
            AxAuthControls {
                phone_input: Some(2),
                code_input: Some(3),
                sms_tab: Some(6),
                get_code_button: Some(4),
                submit_button: Some(AxButtonControl {
                    backend_dom_node_id: 5,
                    disabled: false
                }),
                sms_countdown_active: true,
                inline_error: Some("手机号格式错误".into()),
                ..Default::default()
            }
        );
    }

    #[test]
    fn implicit_modal_does_not_expand_for_a_background_send_button_or_match_chat_prose() {
        let mut nodes = vec![
            ax(1, 0, "RootWebArea", ""),
            ax(2, 1, "generic", ""),
            ax(3, 2, "button", "获取验证码"),
            ax(4, 2, "generic", ""),
            ax(5, 4, "heading", "身份验证"),
            ax(6, 4, "textbox", "验证码"),
            ax(7, 4, "button", "验证"),
        ];
        let modal = resolve_ax_auth_controls(&nodes);
        assert!(modal.secondary_verification);
        assert_eq!(modal.get_code_button, None);
        nodes = vec![
            ax(1, 0, "RootWebArea", ""),
            ax(2, 1, "generic", ""),
            ax(3, 2, "StaticText", "账号身份验证已经完成"),
            ax(4, 2, "textbox", "发送消息"),
        ];
        assert!(!resolve_ax_auth_controls(&nodes).secondary_verification);
    }

    fn exchange(id: &str, endpoint: &str, response: &Value) -> doudou_cdp::CapturedNetworkExchange {
        doudou_cdp::CapturedNetworkExchange {
            request_id: id.to_owned(),
            url: format!("https://www.douyin.com/passport/web/{endpoint}/"),
            method: "POST".to_owned(),
            status: Some(200),
            mime_type: Some("application/json".to_owned()),
            request_headers: BTreeMap::new(),
            response_headers: BTreeMap::new(),
            request_body: None,
            response_body: Some(serde_json::to_vec(response).unwrap()),
            resource_type: None,
            timestamp: utc_now(),
        }
    }

    #[tokio::test]
    async fn passport_qr_wins_over_dom_image_but_confirmation_needs_a_valid_session() {
        let dir = tempfile::tempdir().unwrap();
        let paths = profile_paths(dir.path(), dir.path(), "qr-test").unwrap();
        let page = Arc::new(doudou_cdp::FakeCdpPage::new());
        page.set_url("https://www.douyin.com/chat");
        page.push_eval_result(
            "qrDataUrl",
            json!({"has_qr_panel":true, "qr_data_url":"data:image/png;base64,b2xk"}),
        );
        page.push_captured_exchange(exchange(
            "old",
            "check_qrconnect",
            &json!({"data":{"status":"expired"}}),
        ));
        page.push_captured_exchange(exchange(
            "new",
            "get_qrcode",
            &json!({"data":{"qrcode":BASE64.encode(b"network image")}}),
        ));
        let session = Arc::new(AsyncMutex::new(
            doudou_cdp::FakeBrowserSession::from_page(paths, page.clone()).into_chrome_session(),
        ));
        let start = auth_start(&session, dir.path(), dir.path(), "qr-test", &json!({}))
            .await
            .unwrap();
        assert_eq!(start["status"], "qr_ready");
        assert_eq!(start["qr_source"], "passport_api");
        assert_eq!(
            fs::read(start["qr_image_path"].as_str().unwrap()).unwrap(),
            b"network image"
        );
        page.push_captured_exchange(exchange(
            "confirmed",
            "check_qrconnect",
            &json!({"data":{"status":"confirmed"}}),
        ));
        let status = auth_status(&session, dir.path(), dir.path(), "qr-test")
            .await
            .unwrap();
        assert_eq!(status["status"], "qr_confirmed");
        assert_eq!(status["qr_status"], "confirmed");
    }

    #[test]
    fn sms_send_requires_a_success_response_and_login_errors_are_scoped_to_the_attempt() {
        let buffer = NetworkCaptureBuffer::new();
        buffer.upsert(exchange("bad", "send_code", &json!({})));
        assert!(matches!(
            inspect_passport_capture(&buffer).send_code,
            Some(SmsSendReceipt::Rejected(_))
        ));
        buffer.upsert(exchange(
            "ok",
            "send_code",
            &json!({"message":"success","data":{"error_code":0}}),
        ));
        assert!(matches!(
            inspect_passport_capture(&buffer).send_code,
            Some(SmsSendReceipt::Confirmed)
        ));
        buffer.upsert(exchange(
            "otp",
            "sms_login",
            &json!({"data":{"error_code":1202,"description":"验证码无效"}}),
        ));
        assert_eq!(
            inspect_passport_capture(&buffer).sms_login_error.as_deref(),
            Some("验证码无效")
        );
        buffer.clear();
        assert!(inspect_passport_capture(&buffer).sms_login_error.is_none());
    }

    #[tokio::test]
    async fn secondary_sms_ignores_phone_dispatches_digit_keys_and_refuses_disabled_submit() {
        let dir = tempfile::tempdir().unwrap();
        let paths = profile_paths(dir.path(), dir.path(), "test").unwrap();
        let page = Arc::new(doudou_cdp::FakeCdpPage::new());
        page.set_url("https://www.douyin.com/chat");
        page.set_ax_tree(secondary_nodes("dialog"));
        page.set_content_quad_center(13, (13.0, 20.0));
        page.set_content_quad_center(14, (14.0, 20.0));
        let session = Arc::new(AsyncMutex::new(
            doudou_cdp::FakeBrowserSession::from_page(paths, page.clone()).into_chrome_session(),
        ));
        let start = auth_start(&session, dir.path(), dir.path(), "test", &json!({}))
            .await
            .unwrap();
        assert_eq!(start["status"], "sms_required");
        let update = async {
            while page.clicks().is_empty() {
                tokio::task::yield_now().await;
            }
            let mut nodes = secondary_nodes("dialog");
            nodes.push(ax(20, 10, "StaticText", "59s 后重发"));
            page.set_ax_tree(nodes);
        };
        let request = json!({"phone": "13812345678"});
        let (sent, ()) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(
                auth_sms_send(&session, dir.path(), dir.path(), "test", &request),
                update
            )
        })
        .await
        .unwrap();
        let sent = sent.unwrap();
        assert_eq!(sent["status"], "sms_sent");
        assert!(sent["phone_masked"].is_null());
        page.set_ax_tree(secondary_nodes("dialog"));
        let err = auth_sms_verify(
            &session,
            dir.path(),
            dir.path(),
            "test",
            &json!({"code":"025381"}),
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, "SMS_VERIFY_DISABLED");
        assert_eq!(
            page.clicks().iter().map(|c| c.x).collect::<Vec<_>>(),
            [13.0, 14.0]
        );
        assert_eq!(page.inserted_texts(), Vec::<String>::new());
        assert_eq!(
            page.dispatched_keys()
                .into_iter()
                .filter_map(|k| k.text)
                .collect::<String>(),
            "025381"
        );
    }

    #[tokio::test]
    #[ignore = "requires a locally installed Chrome or Chromium"]
    async fn secondary_sms_keyup_enables_submit_in_chrome() {
        let dir = tempfile::tempdir().unwrap();
        let paths = profile_paths(dir.path(), dir.path(), "test").unwrap();
        let mut guard = ChromeSession::new(doudou_cdp::SessionConfig::new(paths));
        let page = guard.ensure_page().await.unwrap();
        page.eval_json(r#"document.body.innerHTML = '<input placeholder="手机号"><button>获取验证码</button><div class="second-verify-mask" role="dialog"><h2>身份验证</h2><input id="otp" inputmode="numeric"><button id="verify" disabled>验证</button><p role="alert"></p></div>';
            const otp = document.querySelector('#otp'), verify = document.querySelector('#verify');
            const digits = [];
            otp.onkeyup = e => { if (/^[0-9]$/.test(e.key)) digits.push(e.key); verify.disabled = digits.join('') !== '025381'; };
            verify.onclick = () => { document.title = otp.value; document.querySelector('[role=alert]').textContent = '测试验证码无效'; };
            true"#, EvalWorld::Isolated).await.unwrap();
        let result = verify_sms(&mut guard, "test", "025381").await;
        let title = page.title().await.unwrap();
        guard.close().await.unwrap();
        assert_eq!(result.unwrap_err().message, "测试验证码无效");
        assert_eq!(title, "025381");
    }

    #[test]
    fn mask_phone_hides_middle_digits() {
        assert_eq!(mask_phone("13812345678"), "138****5678");
        assert_eq!(mask_phone(" 138 1234 5678 "), "138****5678");
        assert_eq!(mask_phone("1234"), "****");
    }

    #[test]
    fn decode_data_image_url_handles_valid_and_invalid_inputs() {
        let png = b"\x89PNG\r\n\x1a\nhello";
        let url = format!("data:image/png;base64,{}", BASE64.encode(png));
        assert_eq!(decode_data_image_url(&url).as_deref(), Some(png.as_slice()));
        assert!(decode_data_image_url("https://example.com/a.png").is_none());
        assert!(decode_data_image_url("data:text/plain;base64,aGk=").is_none());
    }

    #[test]
    fn render_qr_terminal_builds_ansi_and_plain_half_block_art() {
        let mut matrix = vec!["0".repeat(21); 21];
        matrix[0] = "1".repeat(21);
        matrix[20] = "1".repeat(21);
        let rendered = render_qr_terminal(&matrix).expect("valid 21x21 qr");
        assert_eq!(rendered.modules, 21);
        // 21 + 4 quiet-zone rows = 25 rows -> ceil(25/2) = 13 half-block lines.
        assert_eq!(rendered.ansi.lines().count(), 13);
        assert_eq!(rendered.text.lines().count(), 13);
        assert!(
            rendered
                .ansi
                .lines()
                .all(|line| line.starts_with("\x1b[30;47m") && line.ends_with("\x1b[0m"))
        );
        assert!(
            rendered.ansi.contains('▀')
                || rendered.ansi.contains('▄')
                || rendered.ansi.contains('█')
        );
        assert!(render_qr_terminal(&vec!["10".to_owned(); 2]).is_none());
        assert!(render_qr_terminal(&vec!["1".repeat(20); 21]).is_none());
    }

    #[test]
    fn background_feed_expiry_prose_does_not_mark_qr_expired() {
        let nodes = vec![
            ax(1, 0, "RootWebArea", ""),
            ax(2, 1, "StaticText", "牛奶过期了还能喝吗"),
            ax(3, 1, "StaticText", "订单超时自动取消"),
            ax(4, 1, "StaticText", "优惠券即将失效"),
            ax(5, 1, "button", "刷新推荐"),
            ax(6, 1, "dialog", "扫码登录"),
            ax(7, 6, "image", "扫码登录二维码"),
            ax(8, 6, "textbox", "手机号"),
            ax(9, 6, "textbox", "验证码"),
            ax(10, 6, "button", "获取验证码"),
        ];
        let controls = resolve_ax_auth_controls(&nodes);
        assert!(!controls.secondary_verification);
        assert!(controls.has_qr_panel);
        assert!(!controls.qr_expired);
        assert_eq!(controls.refresh_qr_button, None);
        assert_eq!(controls.phone_input, Some(8));
        assert_eq!(controls.code_input, Some(9));
        assert_eq!(controls.get_code_button, Some(10));

        let mut expired_nodes = nodes;
        expired_nodes.push(ax(11, 6, "StaticText", "二维码已失效"));
        expired_nodes.push(ax(12, 6, "button", "刷新"));
        let expired = resolve_ax_auth_controls(&expired_nodes);
        assert!(expired.qr_expired);
        assert_eq!(expired.refresh_qr_button, Some(12));
    }

    #[test]
    fn passport_capture_supports_sso_paths_and_numeric_qr_status() {
        let buffer = NetworkCaptureBuffer::new();
        let make = |id: &str, url: &str, body: &Value| doudou_cdp::CapturedNetworkExchange {
            request_id: id.to_owned(),
            url: url.to_owned(),
            method: "GET".to_owned(),
            status: Some(200),
            mime_type: Some("application/json".to_owned()),
            request_headers: BTreeMap::new(),
            response_headers: BTreeMap::new(),
            request_body: None,
            response_body: Some(serde_json::to_vec(body).unwrap()),
            resource_type: None,
            timestamp: utc_now(),
        };
        buffer.upsert(make(
            "qr1",
            "https://sso.douyin.com/get_qrcode/?aid=6383",
            &json!({"data":{"qrcode":BASE64.encode(b"sso-png"),"expire_time":1_900_000_000_i64}}),
        ));
        buffer.upsert(make(
            "chk1",
            "https://sso.douyin.com/check_qrconnect/?aid=6383",
            &json!({"data":{"status":"2"}}),
        ));
        let tel = inspect_passport_capture(&buffer);
        assert_eq!(tel.qrcode_png.as_deref(), Some(b"sso-png".as_slice()));
        assert_eq!(tel.expire_time, Some(1_900_000_000));
        assert_eq!(tel.qr_status, Some(QrConnectStatus::Scanned));
        assert_eq!(
            tel.qr_status.as_ref().map(QrConnectStatus::as_str),
            Some("scanned")
        );

        buffer.upsert(make(
            "chk2",
            "https://sso.douyin.com/check_qrconnect?aid=6383",
            &json!({"data":{"status":"5"}}),
        ));
        assert_eq!(
            inspect_passport_capture(&buffer).qr_status,
            Some(QrConnectStatus::Expired)
        );
    }

    #[test]
    fn passport_capture_validates_qrcode_index_url_hashes_token_and_resets_on_new_qr() {
        let buffer = NetworkCaptureBuffer::new();
        buffer.upsert(exchange(
            "qr-url-1",
            "get_qrcode",
            &json!({
                "data": {
                    "qrcode_index_url": "https://www.douyin.com/passport/qrcode?token=secret-tok-1",
                    "token": "secret-tok-1",
                    "expire_time": 1_900_000_123_i64
                }
            }),
        ));
        let tel = inspect_passport_capture(&buffer);
        assert_eq!(
            tel.qrcode_index_url.as_deref(),
            Some("https://www.douyin.com/passport/qrcode?token=secret-tok-1")
        );
        assert_eq!(tel.qr_token_sha256, Some(sha256_str("secret-tok-1")));
        assert_ne!(tel.qr_token_sha256.as_deref(), Some("secret-tok-1"));
        assert!(tel.qrcode_png.is_none());

        // New get_qrcode resets previous URL/token and rejects non-https URLs.
        buffer.upsert(exchange(
            "qr-url-2",
            "get_qrcode",
            &json!({
                "data": {
                    "qrcode_index_url": "http://insecure.example.com/qr",
                    "token": "   "
                }
            }),
        ));
        let reset = inspect_passport_capture(&buffer);
        assert!(reset.qrcode_index_url.is_none());
        assert!(reset.qr_token_sha256.is_none());
        assert!(reset.qr_status.is_none());
    }

    #[test]
    fn encode_qr_matrix_terminal_and_png_produce_valid_png_chunks() {
        assert!(encode_qr_matrix("").is_none());
        let url = "https://www.douyin.com/passport/qrcode?token=abc123def456";
        let matrix = encode_qr_matrix(url).expect("valid QR matrix");
        let modules = matrix.len();
        assert!((21..=177).contains(&modules));
        assert!(matrix.iter().all(|row| row.len() == modules));
        assert!(
            matrix
                .iter()
                .all(|row| row.bytes().all(|b| matches!(b, b'0' | b'1')))
        );

        let terminal = render_qr_terminal(&matrix).expect("terminal QR");
        assert_eq!(terminal.modules, modules);
        assert!(terminal.ansi.contains("\x1b[30;47m"));
        assert_ne!(terminal.text, "");

        let png = encode_qr_png(&matrix, 6).expect("valid QR PNG");
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");

        // Parse PNG chunks sequentially and verify IHDR, IDAT, IEND, and CRCs.
        let mut cursor = 8;
        let mut chunks: Vec<([u8; 4], &[u8])> = Vec::new();
        while cursor < png.len() {
            let len = u32::from_be_bytes(png[cursor..cursor + 4].try_into().unwrap()) as usize;
            let ctype: [u8; 4] = png[cursor + 4..cursor + 8].try_into().unwrap();
            let data = &png[cursor + 8..cursor + 8 + len];
            let crc =
                u32::from_be_bytes(png[cursor + 8 + len..cursor + 12 + len].try_into().unwrap());
            assert_eq!(crc, crc32_ieee(ctype, data), "CRC mismatch for {ctype:?}");
            chunks.push((ctype, data));
            cursor += 12 + len;
        }
        assert_eq!(cursor, png.len());
        assert_eq!(chunks.len(), 3);
        assert_eq!(&chunks[0].0, b"IHDR");
        assert_eq!(&chunks[1].0, b"IDAT");
        assert_eq!(&chunks[2].0, b"IEND");
        assert_eq!(chunks[2].1, b"");
        assert_eq!(crc32_ieee(*b"IEND", &[]), 0xAE42_6082);

        let expected_dim = ((modules + 8) * 6) as u32;
        assert_eq!(chunks[0].1.len(), 13);
        assert_eq!(
            u32::from_be_bytes(chunks[0].1[0..4].try_into().unwrap()),
            expected_dim
        );
        assert_eq!(
            u32::from_be_bytes(chunks[0].1[4..8].try_into().unwrap()),
            expected_dim
        );
        assert_eq!(chunks[0].1[8], 8); // 8-bit
        assert_eq!(chunks[0].1[9], 0); // grayscale
        assert_eq!(&chunks[1].1[..2], &[0x78, 0x01]); // valid zlib header

        // Reject invalid matrices.
        assert!(encode_qr_png(&vec!["10".to_owned(); 2], 4).is_none());
        assert!(encode_qr_png(&vec!["1".repeat(20); 21], 4).is_none());
        let mut bad_char = matrix;
        bad_char[0].replace_range(0..1, "x");
        assert!(encode_qr_png(&bad_char, 4).is_none());
    }

    #[test]
    fn classify_auth_state_enforces_exact_priority_table() {
        let base_login = |valid: bool, kind: Option<VerificationKind>| LoginClassification {
            valid,
            status: doudou_cdp::LoginStatus::LoginRequired,
            reason_code: None,
            verification_visible: kind.is_some(),
            verification_kind: kind,
            im_initialized: valid,
            chat_loaded: valid,
            cookie_count: usize::from(valid),
            authenticated_cookie_count: usize::from(valid),
        };
        let empty_panel = || Panel {
            ax: AxAuthControls::default(),
            document_has_content: true,
            recording: Value::Null,
        };

        // 1. Authenticated wins when valid and no secondary verification modal.
        let tel_qr = PassportTelemetry {
            qrcode_index_url: Some("https://www.douyin.com/qr".to_owned()),
            ..Default::default()
        };
        assert_eq!(
            classify_auth_state(true, &base_login(true, None), &empty_panel(), &tel_qr, true),
            AuthSurfaceState::Authenticated
        );

        // 2. Blocking captcha beats secondary SMS, QR, and off-page states.
        let mut sec_panel = empty_panel();
        sec_panel.ax.secondary_verification = true;
        assert_eq!(
            classify_auth_state(
                false,
                &base_login(false, Some(VerificationKind::Slider)),
                &sec_panel,
                &tel_qr,
                true,
            ),
            AuthSurfaceState::CaptchaBlocked(VerificationKind::Slider)
        );
        assert_eq!(
            classify_auth_state(
                true,
                &base_login(false, Some(VerificationKind::Passkey)),
                &empty_panel(),
                &tel_qr,
                true,
            ),
            AuthSurfaceState::CaptchaBlocked(VerificationKind::Passkey)
        );

        // 3. Secondary SMS beats valid session and background QR.
        assert_eq!(
            classify_auth_state(true, &base_login(true, None), &sec_panel, &tel_qr, true),
            AuthSurfaceState::SecondarySmsRequired
        );

        // 4. Off-Douyin page returns LoginRequired even if live QR artifact is passed.
        assert_eq!(
            classify_auth_state(
                false,
                &base_login(false, Some(VerificationKind::QrLogin)),
                &empty_panel(),
                &tel_qr,
                true,
            ),
            AuthSurfaceState::LoginRequired
        );

        // 5. Primary SMS: explicit SmsCode without visible QR wins over stale QR PNG;
        // bare AX code input yields to fresh protocol QR when present.
        let stale_png_tel = PassportTelemetry {
            qrcode_png: Some(b"stale".to_vec()),
            ..Default::default()
        };
        assert_eq!(
            classify_auth_state(
                true,
                &base_login(false, Some(VerificationKind::SmsCode)),
                &empty_panel(),
                &stale_png_tel,
                true,
            ),
            AuthSurfaceState::PrimarySmsRequired
        );
        let mut code_input_panel = empty_panel();
        code_input_panel.ax.code_input = Some(42);
        assert_eq!(
            classify_auth_state(
                true,
                &base_login(false, None),
                &code_input_panel,
                &PassportTelemetry::default(),
                false,
            ),
            AuthSurfaceState::PrimarySmsRequired
        );
        assert_eq!(
            classify_auth_state(
                true,
                &base_login(false, None),
                &code_input_panel,
                &tel_qr,
                true,
            ),
            AuthSurfaceState::QrReady
        );

        // 6. No current QR and no live artifact => LoginRequired.
        assert_eq!(
            classify_auth_state(
                true,
                &base_login(false, None),
                &empty_panel(),
                &PassportTelemetry::default(),
                false,
            ),
            AuthSurfaceState::LoginRequired
        );

        // 7. QrExpired from telemetry or AX (and fresh telemetry status clears stale AX expiry).
        let mut ax_expired_panel = empty_panel();
        ax_expired_panel.ax.has_qr_panel = true;
        ax_expired_panel.ax.qr_expired = true;
        assert_eq!(
            classify_auth_state(
                true,
                &base_login(false, None),
                &ax_expired_panel,
                &PassportTelemetry::default(),
                true,
            ),
            AuthSurfaceState::QrExpired
        );
        let fresh_new_tel = PassportTelemetry {
            qrcode_index_url: Some("https://www.douyin.com/qr".to_owned()),
            qr_status: Some(QrConnectStatus::New),
            ..Default::default()
        };
        assert_eq!(
            classify_auth_state(
                true,
                &base_login(false, None),
                &ax_expired_panel,
                &fresh_new_tel,
                true,
            ),
            AuthSurfaceState::QrReady
        );

        // A fresh poll overrides stale AX text only until the server deadline.
        let expiry = 1_800_000_000;
        let login = base_login(false, None);
        for (status, exp, now, expected) in [
            (
                QrConnectStatus::New,
                expiry,
                expiry - 1,
                AuthSurfaceState::QrReady,
            ),
            (
                QrConnectStatus::New,
                expiry,
                expiry,
                AuthSurfaceState::QrExpired,
            ),
            (
                QrConnectStatus::New,
                expiry,
                expiry + 1,
                AuthSurfaceState::QrExpired,
            ),
            (QrConnectStatus::New, 59, expiry, AuthSurfaceState::QrReady),
            (
                QrConnectStatus::Scanned,
                expiry,
                expiry,
                AuthSurfaceState::QrScanned,
            ),
            (
                QrConnectStatus::Confirmed,
                expiry,
                expiry,
                AuthSurfaceState::QrConfirmed,
            ),
        ] {
            let telemetry = PassportTelemetry {
                expire_time: Some(exp),
                qr_status: Some(status),
                ..Default::default()
            };
            assert_eq!(
                classify_auth_state_at(true, &login, &ax_expired_panel, &telemetry, true, now),
                expected
            );
        }

        // 8 & 9. QrScanned and QrConfirmed.
        let scanned_tel = PassportTelemetry {
            qrcode_index_url: Some("https://www.douyin.com/qr".to_owned()),
            qr_status: Some(QrConnectStatus::Scanned),
            ..Default::default()
        };
        assert_eq!(
            classify_auth_state(
                true,
                &base_login(false, None),
                &empty_panel(),
                &scanned_tel,
                true,
            ),
            AuthSurfaceState::QrScanned
        );
        let confirmed_tel = PassportTelemetry {
            qrcode_index_url: Some("https://www.douyin.com/qr".to_owned()),
            qr_status: Some(QrConnectStatus::Confirmed),
            ..Default::default()
        };
        assert_eq!(
            classify_auth_state(
                true,
                &base_login(false, None),
                &empty_panel(),
                &confirmed_tel,
                true,
            ),
            AuthSurfaceState::QrConfirmed
        );

        // 10 & 11. QrReady requires a live QR artifact; without one, falls back to LoginRequired.
        assert_eq!(
            classify_auth_state(
                true,
                &base_login(false, None),
                &empty_panel(),
                &tel_qr,
                true,
            ),
            AuthSurfaceState::QrReady
        );
        assert_eq!(
            classify_auth_state(
                true,
                &base_login(false, None),
                &empty_panel(),
                &tel_qr,
                false,
            ),
            AuthSurfaceState::LoginRequired
        );
    }

    #[tokio::test]
    async fn passport_url_only_qr_renders_in_pure_rust_without_dom_image() {
        let dir = tempfile::tempdir().unwrap();
        let paths = profile_paths(dir.path(), dir.path(), "url-only-qr").unwrap();
        let page = Arc::new(doudou_cdp::FakeCdpPage::new());
        page.set_url("https://www.douyin.com/chat");
        // No DOM QR image and no data.qrcode PNG — only qrcode_index_url + token.
        page.push_eval_result("qrDataUrl", json!({}));
        let qr_url = "https://www.douyin.com/passport/qrcode?token=url-only-token-999";
        page.push_captured_exchange(exchange(
            "qr-url-only",
            "get_qrcode",
            &json!({
                "data": {
                    "qrcode_index_url": qr_url,
                    "token": "url-only-token-999",
                    "expire_time": Utc::now().timestamp() + 60
                }
            }),
        ));
        let session = Arc::new(AsyncMutex::new(
            doudou_cdp::FakeBrowserSession::from_page(paths, page).into_chrome_session(),
        ));

        let start = auth_start(&session, dir.path(), dir.path(), "url-only-qr", &json!({}))
            .await
            .unwrap();
        assert_eq!(start["status"], "qr_ready");
        assert_eq!(start["qr_source"], "passport_url");
        assert_eq!(start["qr_url"], qr_url);
        assert_eq!(start["qr_token_sha256"], sha256_str("url-only-token-999"));
        assert!(start["qr_modules"].as_u64().is_some_and(|m| m >= 21));
        assert!(
            start["qr_terminal"]
                .as_str()
                .is_some_and(|s| s.contains("\x1b[30;47m"))
        );
        assert!(start["qr_text"].as_str().is_some_and(|s| !s.is_empty()));
        let latest_path = start["qr_latest_path"]
            .as_str()
            .expect("qr_latest_path present");
        let written_png = fs::read(latest_path).unwrap();
        assert_eq!(&written_png[..8], b"\x89PNG\r\n\x1a\n");
        assert!(written_png.windows(4).any(|w| w == b"IHDR"));
        assert!(written_png.windows(4).any(|w| w == b"IDAT"));
        assert!(written_png.windows(4).any(|w| w == b"IEND"));

        // Remove disk file and verify auth_status also regenerates via pure-Rust passport_url path.
        fs::remove_file(latest_path).unwrap();
        let status = auth_status(&session, dir.path(), dir.path(), "url-only-qr")
            .await
            .unwrap();
        assert_eq!(status["status"], "qr_ready");
        assert_eq!(status["qr_source"], "passport_url");
        assert_eq!(status["qr_url"], qr_url);
        assert_eq!(status["qr_token_sha256"], sha256_str("url-only-token-999"));
        assert!(
            status["qr_terminal"]
                .as_str()
                .is_some_and(|s| s.contains("\x1b[30;47m"))
        );
        assert!(status["qr_text"].as_str().is_some_and(|s| !s.is_empty()));
        let regenerated_path = status["qr_latest_path"]
            .as_str()
            .expect("regenerated qr_latest_path");
        let regenerated_png = fs::read(regenerated_path).unwrap();
        assert_eq!(regenerated_png, written_png);
    }

    #[tokio::test]
    async fn auth_status_persists_live_qr_png_when_disk_file_missing() {
        let dir = tempfile::tempdir().unwrap();
        let paths = profile_paths(dir.path(), dir.path(), "persist-test").unwrap();
        let page = Arc::new(doudou_cdp::FakeCdpPage::new());
        page.set_url("https://www.douyin.com/chat");
        page.push_eval_result("Passkey", json!("qr_login"));
        page.push_captured_exchange(exchange(
            "qr-live",
            "get_qrcode",
            &json!({"data":{"qrcode":BASE64.encode(b"\x89PNG\r\n\x1a\nlive-qr")}}),
        ));
        let session = Arc::new(AsyncMutex::new(
            doudou_cdp::FakeBrowserSession::from_page(paths.clone(), page).into_chrome_session(),
        ));
        assert!(
            !paths
                .diagnostics
                .join("auth")
                .join("latest-qr.png")
                .exists()
        );
        let st = auth_status(&session, dir.path(), dir.path(), "persist-test")
            .await
            .unwrap();
        assert_eq!(st["status"], "qr_ready");
        let latest = st["qr_latest_path"]
            .as_str()
            .expect("qr_latest_path must be persisted");
        assert_eq!(fs::read(latest).unwrap(), b"\x89PNG\r\n\x1a\nlive-qr");
    }
}
