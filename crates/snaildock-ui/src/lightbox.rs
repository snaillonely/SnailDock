use std::fs;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use gpui::{
    div, img, prelude::*, px, rgb, App, ClickEvent, Context as Cx, IntoElement as Ie, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, ObjectFit, ParentElement, Pixels, Point,
    ScrollDelta, ScrollWheelEvent, SharedString as Ss, Styled, Window,
};
use snaildock_platform::app_data_dir;

use crate::deck_view::ProjectDeckView as Deck;
use crate::document_host::{
    invalidate_image_dimensions_cache, read_image_dimensions, read_image_dimensions_and_size,
};
use crate::theme::ThemePalette as Pal;
use crate::ui_kit::{on_click_cx, pick, pill_btn, Ui, UiExt};

type Dims = Option<(u32, u32)>;
type Lb = ImageLightboxState;
type Metrics = LightboxLayoutMetrics;

pub const MAX_REMOTE_IMAGE_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_LOCAL_IMAGE_BYTES: u64 = 64 * 1024 * 1024;
/// Unified image raster texture caps (Doc 05 §10.4 / ResourceBudget: 4096px edge, 16 MP total).
pub const MAX_IMAGE_EDGE_PX: u32 = 4096;
pub const MAX_IMAGE_TOTAL_PIXELS: u64 = 16_777_216;
pub const LIGHTBOX_MIN_ZOOM: f32 = 0.25;
pub const LIGHTBOX_MAX_ZOOM: f32 = 5.0;

const DL_ERR: &str = "远端图片下载失败或超出大小限制";
const MIN_Z: f32 = LIGHTBOX_MIN_ZOOM;
const MAX_Z: f32 = LIGHTBOX_MAX_ZOOM;
const LB_BTNS: &[(&str, &str, u8)] = &[
    ("lb-bg-dark", "深色", 0),
    ("lb-bg-light", "浅色", 1),
    ("lb-bg-check", "中性灰", 2),
    ("lb-zoom-out", "−", 3),
    ("lb-zoom-reset", "", 4),
    ("lb-zoom-in", "+", 5),
    ("lb-zoom-native", "1:1", 6),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LightboxBackdrop {
    #[default]
    Dark,
    Light,
    Checkerboard,
}
#[derive(Debug, Clone)]
pub struct ImageLightboxState {
    pub path: PathBuf,
    pub caption: String,
    pub natural_dims: Option<(u32, u32)>,
    pub zoom: f32,
    pub pan_x: f32,
    pub pan_y: f32,
    pub dragging: bool,
    pub drag_last_pos: Option<(f32, f32)>,
    pub backdrop: LightboxBackdrop,
}
impl ImageLightboxState {
    pub fn open_with_dims(path: PathBuf, caption: String, natural_dims: Dims) -> Self {
        Self {
            path,
            caption,
            natural_dims,
            zoom: 1.0,
            pan_x: 0.0,
            pan_y: 0.0,
            dragging: false,
            drag_last_pos: None,
            backdrop: LightboxBackdrop::Dark,
        }
    }

    pub fn try_open(path: PathBuf, caption: String) -> Result<Self, String> {
        let d = validate_local_image_texture_budget(&path)?;
        Ok(Self::open_with_dims(path, caption, d))
    }

    pub fn open(path: PathBuf, caption: String) -> Self {
        let d = read_image_dimensions(&path);
        Self::open_with_dims(path, caption, d)
    }

    pub fn zoom_by_factor(&mut self, factor: f32) {
        let next = (self.zoom * factor).clamp(MIN_Z, MAX_Z);
        let r = pick(self.zoom > 0.01, next / self.zoom, 1.0);
        self.zoom = next;
        (self.pan_x, self.pan_y) =
            pick(next <= 1.001, (0.0, 0.0), (self.pan_x * r, self.pan_y * r));
    }

    pub fn reset_fit(&mut self) {
        (self.zoom, self.pan_x, self.pan_y) = (1.0, 0.0, 0.0);
        (self.dragging, self.drag_last_pos) = (false, None);
    }

    pub fn toggle_native_or_2x(&mut self, vw: f32, vh: f32) {
        let lay = compute_lightbox_layout(self.natural_dims, vw, vh, 1.0);
        let tgt = self.natural_dims.map_or(2.0, |(w, _)| {
            let n = (w.max(1) as f32 / lay.base_w.max(1.0)).clamp(MIN_Z, MAX_Z);
            pick((n - 1.0).abs() > 0.15, n, 2.0)
        });
        if (self.zoom - tgt).abs() < 0.08 {
            self.reset_fit();
        } else {
            (self.zoom, self.pan_x, self.pan_y) = (tgt, 0.0, 0.0);
        }
    }

    fn end_drag(&mut self) -> bool {
        let w = self.dragging;
        (self.dragging, self.drag_last_pos) = (false, None);
        w
    }

    fn pan_by(&mut self, dx: f32, dy: f32, m: Metrics) {
        self.pan_x = (self.pan_x + dx).clamp(-m.max_pan_x, m.max_pan_x);
        self.pan_y = (self.pan_y + dy).clamp(-m.max_pan_y, m.max_pan_y);
    }

    fn zoom_clamped(&mut self, f: f32, vw: f32, vh: f32) {
        self.zoom_by_factor(f);
        let m = compute_lightbox_layout(self.natural_dims, vw, vh, self.zoom);
        self.pan_by(0.0, 0.0, m);
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LightboxLayoutMetrics {
    pub stage_w: f32,
    pub stage_h: f32,
    pub base_w: f32,
    pub base_h: f32,
    pub disp_w: f32,
    pub disp_h: f32,
    pub max_pan_x: f32,
    pub max_pan_y: f32,
}

pub fn compute_lightbox_layout(dims: Dims, vw: f32, vh: f32, zoom: f32) -> Metrics {
    let (vp_w, vp_h) = (
        pick(vw.is_finite() && vw > 240.0, vw, 1280.0),
        pick(vh.is_finite() && vh > 200.0, vh, 800.0),
    );
    let (stage_w, stage_h) = ((vp_w - 40.0).max(280.0), (vp_h - 108.0).max(200.0));
    let (fw, fh) = ((stage_w - 16.0).max(240.0), (stage_h - 16.0).max(180.0));
    let (base_w, base_h) = match dims {
        Some((nw, nh)) if nw > 0 && nh > 0 => {
            let (w, h) = (nw as f32, nh as f32);
            let s = (fw / w).min(fh / h).min(pick(nw.max(nh) >= 160, 2.0, 1.0));
            ((w * s).max(48.0).round(), (h * s).max(32.0).round())
        }
        _ => ((fw * 0.88).round(), (fh * 0.88).round()),
    };
    let z = zoom.clamp(MIN_Z, MAX_Z);
    let (disp_w, disp_h) = (
        (base_w * z).clamp(16.0, 14_000.0).round(),
        (base_h * z).clamp(16.0, 14_000.0).round(),
    );
    let pan =
        |d: f32, st: f32| ((d + 16.0 - st) * 0.5 + 24.0).max(0.0) * f32::from(d + 16.0 > st + 1.0);
    let (max_pan_x, max_pan_y) = (pan(disp_w, stage_w), pan(disp_h, stage_h));
    Metrics {
        stage_w,
        stage_h,
        base_w,
        base_h,
        disp_w,
        disp_h,
        max_pan_x,
        max_pan_y,
    }
}

fn is_public_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        || a == 0
        || (a == 100 && (b & 0xc0) == 64)
        || (a == 192 && b == 0 && c == 0)
        || (a == 198 && (b == 18 || b == 19))
        || a >= 240)
}

fn is_public_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_public_ipv4(v4);
    }
    if let Some(v4) = ip.to_ipv4() {
        return is_public_ipv4(v4);
    }
    let s0 = ip.segments()[0];
    let is_ula = (s0 & 0xfe00) == 0xfc00;
    let is_link_local = (s0 & 0xffc0) == 0xfe80;
    !(ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() || is_ula || is_link_local)
}

pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_ipv4(v4),
        IpAddr::V6(v6) => is_public_ipv6(v6),
    }
}

pub fn is_allowed_remote_image_url(url: &str) -> bool {
    let t = url.trim();
    if t.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return false;
    }
    let Ok(parsed) = zed_reqwest::Url::parse(t) else {
        return false;
    };
    if !matches!(parsed.scheme(), "https" | "http")
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let host_clean = host.trim_matches(|c| c == '[' || c == ']');
    if let Ok(ip) = host_clean.parse::<IpAddr>() {
        return is_public_ip(ip);
    }
    let d = host.trim_end_matches('.').to_ascii_lowercase();
    !d.is_empty()
        && d != "localhost"
        && !d.ends_with(".localhost")
        && !d.ends_with(".local")
        && !d.ends_with(".internal")
        && snaildock_markdown::validate_remote_image_url(t).is_ok()
}

/// Resolve DNS for `url` and verify EVERY returned IP address is strictly public before
/// opening any TCP connection (prevents DNS rebinding & internal-hostname SSRF).
pub fn resolve_and_validate_remote_host(
    url: &zed_reqwest::Url,
) -> Result<(String, Vec<SocketAddr>), String> {
    let host = url
        .host_str()
        .ok_or_else(|| "远端图片缺少有效主机名".to_string())?;
    let host_clean = host.trim_matches(|c| c == '[' || c == ']').to_string();
    let port = url
        .port_or_known_default()
        .ok_or_else(|| "远端图片缺少有效端口".to_string())?;
    let addrs: Vec<SocketAddr> = (host_clean.as_str(), port)
        .to_socket_addrs()
        .map_err(|e| format!("DNS 解析失败：{e}"))?
        .collect();
    if addrs.is_empty() {
        return Err("DNS 未返回任何有效地址".into());
    }
    for addr in &addrs {
        if !is_public_ip(addr.ip()) {
            return Err(format!(
                "出于 SSRF 安全策略，已阻止解析到私有/回环地址 {}",
                addr.ip()
            ));
        }
    }
    Ok((host_clean, addrs))
}

fn prune_remote_image_cache(dir: &Path) {
    const MAX_FILES: usize = 64;
    const MAX_BYTES: u64 = 128 * 1024 * 1024;
    let Ok(rd) = fs::read_dir(dir) else { return };
    let mut entries: Vec<(PathBuf, u64, std::time::SystemTime)> = rd
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            let m = e.metadata().ok()?;
            m.is_file()
                .then(|| (p, m.len(), m.modified().unwrap_or(std::time::UNIX_EPOCH)))
        })
        .collect();
    let mut total_bytes: u64 = entries.iter().map(|(_, len, _)| *len).sum();
    if entries.len() <= MAX_FILES && total_bytes <= MAX_BYTES {
        return;
    }
    entries.sort_by_key(|(_, _, mt)| *mt);
    let mut remaining = entries.len();
    for (p, len, _) in entries {
        if remaining <= MAX_FILES && total_bytes <= MAX_BYTES {
            break;
        }
        if fs::remove_file(&p).is_ok() {
            remaining = remaining.saturating_sub(1);
            total_bytes = total_bytes.saturating_sub(len);
        }
    }
}

fn check_dims(w: u32, h: u32, local: bool) -> Result<(), String> {
    let (lim, tot) = (MAX_IMAGE_EDGE_PX, (w as u64).saturating_mul(h as u64));
    let (pre, sfx) = pick(
        local,
        ("", "单边纹理上限，已阻止直接解码"),
        ("单边", "纹理上限"),
    );
    if w > lim || h > lim {
        return Err(format!("图片{pre}尺寸 {w}×{h} 超过 {lim}px {sfx}"));
    }
    let lo = format!(
        "安全纹理预算（{} MP），已阻止直接解码",
        MAX_IMAGE_TOTAL_PIXELS / 1_000_000
    );
    if tot > MAX_IMAGE_TOTAL_PIXELS {
        return Err(format!(
            "图片总像素 {tot} 超过{}",
            pick(local, lo, "安全纹理上限".into())
        ));
    }
    Ok(())
}

pub fn validate_image_dimensions_and_size(bytes_len: usize, w: u32, h: u32) -> Result<(), String> {
    if bytes_len == 0 {
        return Err("图片数据为空".into());
    }
    if bytes_len > MAX_REMOTE_IMAGE_BYTES {
        return Err(format!(
            "图片超过 {} MiB 安全上限",
            MAX_REMOTE_IMAGE_BYTES / 1_048_576
        ));
    }
    if w == 0 || h == 0 {
        return Err("无法解析有效图片尺寸".into());
    }
    check_dims(w, h, false)
}

pub fn validate_local_image_texture_budget(path: &Path) -> Result<Dims, String> {
    let (len, dims) = read_image_dimensions_and_size(path).ok_or("无法读取图片元数据")?;
    let (mib, lim) = (len as f64 / 1_048_576.0, MAX_LOCAL_IMAGE_BYTES / 1_048_576);
    if len > MAX_LOCAL_IMAGE_BYTES {
        return Err(format!(
            "本地图片大小 ({mib:.1} MiB) 超过 {lim} MiB 安全预览上限"
        ));
    }
    if path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("svg"))
    {
        if len > MAX_REMOTE_IMAGE_BYTES as u64 {
            return Err("本地 SVG 文件超出安全体积上限".into());
        }
        let svg_text =
            fs::read_to_string(path).map_err(|e| format!("读取本地 SVG 失败：{e}"))?;
        snaildock_markdown::validate_passive_svg(&svg_text)
            .map_err(|e| format!("已阻止不安全的本地 SVG：{e}"))?;
    }
    if let Some((w, h)) = dims {
        check_dims(w, h, true)?;
    } else if len > MAX_REMOTE_IMAGE_BYTES as u64 {
        return Err(format!(
            "图片较大（{mib:.1} MiB）且无法解析头部分辨率，已阻止直接解码以防 GPU 纹理超限"
        ));
    }
    Ok(dims)
}

pub fn remote_image_cache_path(url: &str) -> PathBuf {
    let digest = snaildock_document::ContentDigest::from_bytes(url.as_bytes()).hex();
    let ext = Path::new(url.split('?').next().unwrap_or(""))
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .filter(|e| matches!(e.as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp"));
    let dir = app_data_dir().join("cache/md-images");
    let _ = fs::create_dir_all(&dir);
    dir.join(format!(
        "{}.{}",
        &digest[..32],
        ext.as_deref().unwrap_or("img")
    ))
}

fn close_lb(v: &mut Deck, cx: &mut Cx<Deck>) {
    (v.image_lightbox, v.lightbox_request_gen) = (None, v.lightbox_request_gen.wrapping_add(1));
    v.notify_host_if_embedded(cx);
}

fn pt(p: Point<Pixels>) -> (f32, f32) {
    (f32::from(p.x), f32::from(p.y))
}

fn apply_act(c: &mut Lb, act: u8, vw: f32, vh: f32) {
    use LightboxBackdrop as Bg;
    match act {
        0..=2 => c.backdrop = [Bg::Dark, Bg::Light, Bg::Checkerboard][act as usize],
        3 => c.zoom_by_factor(0.8),
        4 => c.reset_fit(),
        5 => c.zoom_by_factor(1.25),
        _ => c.toggle_native_or_2x(vw, vh),
    }
}

pub fn fetch_remote_image_to_cache(url: &str) -> Result<PathBuf, String> {
    if !is_allowed_remote_image_url(url) {
        return Err("仅支持公网 HTTP/HTTPS 远端图片链接".into());
    }
    let cache = remote_image_cache_path(url);
    if let (Ok(m), Some((w, h))) = (fs::metadata(&cache), read_image_dimensions(&cache)) {
        if validate_image_dimensions_and_size(m.len() as usize, w, h).is_ok() {
            return Ok(cache);
        }
    }
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let tmp = cache.with_extension(format!(
        "part.{}.{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    fn dl_e(e: impl std::fmt::Display) -> String {
        format!("拉取图片失败：{e}")
    }
    let wr_e = |e: std::io::Error| format!("写入图片缓存失败：{e}");

    // Hardened hop-by-hop redirect loop (max 5 hops):
    // - No system proxy leakage (`.no_proxy()`)
    // - No Referer leakage (`.referer(false)`)
    // - Pre-connect DNS validation + IP pinning (`.resolve_to_addrs`) against DNS rebinding
    // - Post-connect `remote_addr()` public IP verification
    let mut current_url =
        zed_reqwest::Url::parse(url.trim()).map_err(|_| "远端图片链接格式无效".to_string())?;
    let mut resp = {
        let mut final_resp = None;
        for hop in 0..=5usize {
            if !is_allowed_remote_image_url(current_url.as_str()) {
                return Err("出于 SSRF 安全策略，已阻止跳转到受限地址".into());
            }
            let (host, pinned_addrs) = resolve_and_validate_remote_host(&current_url)?;
            let cli = zed_reqwest::blocking::Client::builder()
                .timeout(Duration::from_secs(8))
                .no_proxy()
                .referer(false)
                .redirect(zed_reqwest::redirect::Policy::none())
                .resolve_to_addrs(&host, &pinned_addrs)
                .build()
                .map_err(dl_e)?;
            let r = cli.get(current_url.clone()).send().map_err(dl_e)?;
            if let Some(peer) = r.remote_addr() {
                if !is_public_ip(peer.ip()) {
                    return Err("出于 SSRF 安全策略，已断开非公网连接".into());
                }
            }
            if r.status().is_redirection() {
                if hop >= 5 {
                    return Err("远端图片重定向次数超出安全上限（5 次）".into());
                }
                let loc = r
                    .headers()
                    .get(zed_reqwest::header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| "远端图片重定向缺少 Location 头".to_string())?;
                current_url = current_url
                    .join(loc)
                    .map_err(|_| "远端图片重定向地址无效".to_string())?;
                continue;
            }
            let ok_resp = r.error_for_status().map_err(|_| DL_ERR.to_string())?;
            final_resp = Some(ok_resp);
            break;
        }
        final_resp.ok_or_else(|| DL_ERR.to_string())?
    };

    if resp
        .content_length()
        .is_some_and(|n| n > MAX_REMOTE_IMAGE_BYTES as u64)
    {
        return Err(DL_ERR.into());
    }
    let res = (|| -> Result<PathBuf, String> {
        let (mut f, mut tot, mut buf) =
            (fs::File::create(&tmp).map_err(wr_e)?, 0usize, [0u8; 16384]);
        loop {
            let n = resp.read(&mut buf).map_err(dl_e)?;
            if n == 0 {
                break;
            }
            tot += n;
            if tot > MAX_REMOTE_IMAGE_BYTES {
                return Err(DL_ERR.into());
            }
            f.write_all(&buf[..n]).map_err(wr_e)?;
        }
        let (w, h) = read_image_dimensions(&tmp)
            .ok_or("远端内容不是受支持的位图格式（PNG/JPEG/GIF/WebP）")?;
        invalidate_image_dimensions_cache(&tmp);
        validate_image_dimensions_and_size(tot, w, h)?;
        fs::rename(&tmp, &cache).map_err(wr_e)?;
        invalidate_image_dimensions_cache(&cache);
        if let Some(dir) = cache.parent() {
            prune_remote_image_cache(dir);
        }
        Ok(cache)
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

fn lb_down(c: &mut Lb, ev: &MouseDownEvent, vw: f32, vh: f32, can: bool) -> bool {
    if ev.click_count >= 2 {
        c.toggle_native_or_2x(vw, vh);
    } else if can {
        (c.dragging, c.drag_last_pos) = (true, Some(pt(ev.position)));
    }
    true
}

fn lb_move(c: &mut Lb, ev: &MouseMoveEvent, vw: f32, vh: f32) -> bool {
    if !c.dragging {
        return false;
    }
    let pos = pt(ev.position);
    if let Some((lx, ly)) = c.drag_last_pos.replace(pos) {
        c.pan_by(
            pos.0 - lx,
            pos.1 - ly,
            compute_lightbox_layout(c.natural_dims, vw, vh, c.zoom),
        );
    }
    true
}

fn lb_wheel(c: &mut Lb, ev: &ScrollWheelEvent, vw: f32, vh: f32) -> bool {
    let (m, fz) = (
        compute_lightbox_layout(c.natural_dims, vw, vh, c.zoom),
        ev.modifiers.platform || ev.modifiers.control,
    );
    match ev.delta {
        ScrollDelta::Pixels(p) if (m.max_pan_x > 0.5 || m.max_pan_y > 0.5) && !fz => {
            let (dx, dy) = pt(p);
            c.pan_by(dx, dy, m);
        }
        ScrollDelta::Pixels(p) if f32::from(p.y).abs() > 0.5 => {
            c.zoom_clamped((1.0 + f32::from(p.y) * 0.0045).clamp(0.85, 1.18), vw, vh)
        }
        ScrollDelta::Lines(l) if l.y.abs() > 0.01 => {
            c.zoom_clamped(pick(l.y > 0.0, 1.14, 1.0 / 1.14), vw, vh)
        }
        _ => {}
    }
    true
}

fn lb_scrim(v: &mut Deck, cx: &mut Cx<Deck>) {
    if !v.image_lightbox.as_mut().is_some_and(|c| c.end_drag()) {
        close_lb(v, cx);
    }
}

fn on_lb<Ev: 'static>(
    cx: &Cx<Deck>,
    stop: bool,
    f: impl Fn(&mut Lb, &Ev) -> bool + 'static,
) -> impl Fn(&Ev, &mut Window, &mut App) + 'static {
    let weak = cx.entity().downgrade();
    move |ev, _, app| {
        if stop {
            app.stop_propagation();
        }
        let _ = weak.update(app, |v, cx| {
            if v.image_lightbox.as_mut().is_some_and(|c| f(c, ev)) {
                cx.notify();
            }
        });
    }
}

pub fn render_image_lightbox_overlay(l: &Lb, w: f32, h: f32, p: &Pal, c: &mut Cx<Deck>) -> impl Ie {
    use LightboxBackdrop as Bg;
    let (cx, u, vw, vh) = (&*c, Ui::new(1.0, p), w, h);
    let lay = compute_lightbox_layout(l.natural_dims, vw, vh, l.zoom);
    let can = lay.max_pan_x > 0.5 || lay.max_pan_y > 0.5;
    let px0 = l.pan_x.clamp(-lay.max_pan_x, lay.max_pan_x);
    let py0 = l.pan_y.clamp(-lay.max_pan_y, lay.max_pan_y);
    let (bg_hex, bg_idx) = match l.backdrop {
        Bg::Dark => (p.lightbox.canvas_dark, 0),
        Bg::Light => (p.lightbox.canvas_light, 1),
        Bg::Checkerboard => (p.lightbox.canvas_checker, 2),
    };
    let im = img(l.path.clone()).flex_shrink_0();
    let im = im.wh(lay.disp_w, lay.disp_h).rounded(px(5.0));
    let im = im.object_fit(ObjectFit::Contain);
    let on_dn = on_lb(cx, true, move |c, ev| lb_down(c, ev, vw, vh, can));
    let f = div().id("image-lightbox-frame").flex_shrink_0();
    let f = f.relative().left(px(px0)).top(px(py0)).p(px(6.0));
    let f = f.surface_a(rgb(bg_hex).into(), u.a(p.border_active, 0.72), 10.0);
    let f = f.when(can && !l.dragging, |e| e.cursor_grab());
    let f = f.when(can && l.dragging, |e| e.cursor_grabbing());
    let f = f.when(!can, |e| e.cursor_pointer());
    let f = f.on_click(|_, _, a| a.stop_propagation());
    let frame = f.on_mouse_down(MouseButton::Left, on_dn).child(im);
    let fname = l.path.file_name();
    let fname = fname.map_or_else(|| "图片预览".into(), |n| n.to_string_lossy().into_owned());
    let title = pick(l.caption.is_empty(), fname, l.caption.clone());
    let zp = format!("{}%", (l.zoom * 100.0).round() as i32);
    let zlbl = pick((l.zoom - 1.0).abs() < 0.01, "适配".into(), zp);
    let dchip = l.natural_dims.map(|(w, h)| {
        let d = u.m(format!("{w} × {h}"), 10.5).flex_shrink_0();
        d.pad(6.0, 2.0).rounded(px(4.0)).bg(u.a(p.card_bg, 0.85))
    });
    let left = u.row(8.0).min_w(px(0.0)).flex_1();
    let left = left.child(u.t(title, 12.5).truncate()).children(dchip);
    let cl_bg = u.a(p.danger, 0.22);
    let cl = u
        .btn("lb-close", "✕", p.text_primary, cl_bg)
        .on_click(on_click_cx(cx, close_lb));
    let btns = LB_BTNS.iter().map(|&(id, txt, act)| {
        let lbl: Ss = pick(txt.is_empty(), zlbl.clone(), txt.into()).into();
        let cb = on_lb(cx, false, move |c, _: &ClickEvent| {
            apply_act(c, act, vw, vh);
            true
        });
        pill_btn(id, lbl, 1.0, act == bg_idx, p).on_click(cb)
    });
    let right = u.row(6.0).flex_shrink_0().children(btns).child(cl);
    let bw = (vw - 40.0).clamp(480.0, 1180.0);
    let bar = u.between().id("image-lightbox-bar").w_full();
    let bar = bar.max_w(px(bw)).pad(12.0, 6.0).gap(px(10.0));
    let bar = bar.surface_a(u.a(p.modal_bg, 0.94), rgb(p.border_subtle).into(), 9.0);
    let bar = bar.on_click(|_, _, a| a.stop_propagation());
    let bar = bar.children([left, right]);
    let stg = u.center().id("image-lightbox-stage").flex_1();
    let stg = stg.w_full().my(px(10.0)).overflow_hidden().child(frame);
    let hint = u.m(
        "滚轮缩放 · 放大后拖拽/双指/方向键平移 · 双击切换 1:1/2× · Esc 或点击空白关闭",
        11.0,
    );
    let on_mv = on_lb(cx, false, move |c, ev| lb_move(c, ev, vw, vh));
    let on_up = on_lb(cx, false, |c, _: &MouseUpEvent| c.end_drag());
    let on_wh = on_lb(cx, true, move |c, ev| lb_wheel(c, ev, vw, vh));
    let on_sc = on_click_cx(cx, lb_scrim);
    let s = div().id("image-lightbox-scrim").absolute().inset_0();
    let s = s.bg(u.a(p.scrim, 0.90)).col(0.0).items_center();
    let s = s.justify_between().pad(20.0, 14.0).on_click(on_sc);
    let s = s.on_mouse_move(on_mv).on_scroll_wheel(on_wh);
    let s = s.on_mouse_up(MouseButton::Left, on_up);
    s.child(bar).child(stg).child(hint)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document_host::fit_markdown_image_size;

    #[test]
    fn test_lightbox_guards_layout_and_local_texture_budget() {
        let urls = [
            ("https://example.com/a.png", true),
            ("http://cdn.example.org/b.webp", true),
            ("http://127.0.0.1:8080/b.webp", false),
            ("http://localhost:8080/b.webp", false),
            ("http://169.254.169.254/latest/meta-data", false),
            ("http://10.0.0.1/secret.png", false),
            ("http://[::1]:8080/x.png", false),
            ("http://user:pass@example.com/a.png", false),
            ("file:///etc/passwd", false),
            ("javascript:alert(1)", false),
            ("https://example.com/a b.png", false),
        ];
        for (url, ok) in urls {
            assert_eq!(is_allowed_remote_image_url(url), ok);
        }
        assert!(validate_image_dimensions_and_size(2048, 1920, 1080).is_ok());
        let bad = [
            (0, 100, 100),
            (MAX_REMOTE_IMAGE_BYTES + 1, 100, 100),
            (1024, 9000, 100),
            (1024, 8000, 8000),
        ];
        for (b, w, h) in bad {
            assert!(validate_image_dimensions_and_size(b, w, h).is_err());
        }
        let (md_w, md_h) = fit_markdown_image_size(2880, 1800, 1080.0);
        let fit = compute_lightbox_layout(Some((2880, 1800)), 1728.0, 1117.0, 1.0);
        assert!(fit.disp_w > md_w && fit.disp_h > md_h);
        assert_eq!((fit.max_pan_x, fit.max_pan_y), (0.0, 0.0));
        let z = compute_lightbox_layout(Some((2880, 1800)), 1728.0, 1117.0, 2.0);
        assert!(z.disp_w > 2800.0 && z.max_pan_x > 400.0 && z.max_pan_y > 300.0);
        let ic = compute_lightbox_layout(Some((48, 48)), 1728.0, 1117.0, 1.0);
        assert_eq!((ic.disp_w, ic.disp_h), (48.0, 48.0));
        let dir = std::env::temp_dir().join(format!("snaildock-b6-img-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let hdr = &b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR"[..];
        let png = |w: u32, h: u32| [hdr, &w.to_be_bytes(), &h.to_be_bytes()].concat();
        let (ok_p, huge) = (dir.join("ok.png"), dir.join("huge.png"));
        fs::write(&ok_p, png(1920, 1080)).unwrap();
        assert_eq!(read_image_dimensions(&ok_p), Some((1920, 1080)));
        assert_eq!(read_image_dimensions(&ok_p), Some((1920, 1080)));
        assert_eq!(
            validate_local_image_texture_budget(&ok_p).unwrap(),
            Some((1920, 1080))
        );
        fs::write(&huge, png(MAX_IMAGE_EDGE_PX + 100, 1000)).unwrap();
        assert!(validate_local_image_texture_budget(&huge).is_err());

        // Extended SSRF IP/hostname checks & passive local SVG validation (Doc 05 §10.4)
        for bad_url in [
            "http://192.0.0.1/a.png",
            "http://198.18.0.1/a.png",
            "http://240.0.0.1/a.png",
            "http://100.64.0.1/a.png",
            "http://[::ffff:127.0.0.1]/a.png",
            "http://[fe80::1]/a.png",
            "http://[fc00::1]/a.png",
            "http://metadata.google.internal/a.png",
        ] {
            assert!(
                !is_allowed_remote_image_url(bad_url),
                "expected SSRF URL to be rejected: {bad_url}"
            );
        }
        let local_url = zed_reqwest::Url::parse("http://127.0.0.1/a.png").unwrap();
        assert!(resolve_and_validate_remote_host(&local_url).is_err());
        let c1 = remote_image_cache_path("https://example.com/pic.png");
        let c2 = remote_image_cache_path("https://example.com/pic.png");
        assert_eq!(c1, c2);
        assert!(c1.file_stem().unwrap().to_string_lossy().len() == 32);

        let bad_svg = dir.join("evil.svg");
        fs::write(&bad_svg, "<svg onload=\"alert(1)\"><script>x()</script></svg>").unwrap();
        assert!(validate_local_image_texture_budget(&bad_svg).is_err());
        let good_svg = dir.join("ok.svg");
        fs::write(
            &good_svg,
            "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 10 10\"><rect width=\"10\" height=\"10\"/></svg>",
        )
        .unwrap();
        assert!(validate_local_image_texture_budget(&good_svg).is_ok());
        let _ = fs::remove_dir_all(&dir);
    }
}
