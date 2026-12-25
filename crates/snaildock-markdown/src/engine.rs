//! Native headless Math (RaTeX), Diagram (Merman), safe SVG rasterizer (resvg 0.45),
//! resource security resolver, and bounded artifact cache.

use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use snaildock_document::{
    CacheBudgetTracker, CancellationToken, Diagnostic, ResourceBudget, SourceSpan,
};
use merman::model::SemanticDiagramModel;
use merman::svg::SvgPipeline;
use merman::theme::{Appearance, BuiltinPreset};
use merman::{OperationControl, Renderer};
use parking_lot::Mutex;
use ratex_layout::LayoutOptions;
use ratex_svg::SvgOptions;
use ratex_types::color::Color as RatexColor;
use ratex_types::math_style::MathStyle;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use url::Url;

/// Exact typographic metrics for baseline-aligned inline objects (Doc 05 §8.4 & §8.5).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct InlineMetrics {
    pub advance: f32,
    pub ascent: f32,
    pub descent: f32,
}

impl InlineMetrics {
    pub fn total_height(self) -> f32 {
        (self.ascent + self.descent).max(1.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedSvg {
    pub svg: String,
    pub width: u32,
    pub height: u32,
}

/// Premultiplied/straight BGRA8 pixel buffer ready for `gpui::RenderImage` upload on main thread.
#[derive(Debug, Clone)]
pub struct RasterData {
    pub width_px: u32,
    pub height_px: u32,
    pub logical_width: f32,
    pub logical_height: f32,
    pub scale_factor: f32,
    /// BGRA8 pixels (`width_px * height_px * 4` bytes).
    pub bgra_pixels: Arc<Vec<u8>>,
}

impl RasterData {
    pub fn byte_len(&self) -> usize {
        self.bgra_pixels.len()
    }
}

#[derive(Debug, Clone)]
pub struct MathRenderOutput {
    pub metrics: InlineMetrics,
    pub svg: ValidatedSvg,
    pub raster: RasterData,
    pub latex: String,
}

/// Semantic summary verified directly from Merman's typed AST (never "looks like an SVG").
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MermaidSemantics {
    pub family: String,
    pub node_count: usize,
    pub edge_count: usize,
    pub participant_count: usize,
    pub task_count: usize,
}

#[derive(Debug, Clone)]
pub struct DiagramRenderOutput {
    pub semantics: MermaidSemantics,
    pub svg: ValidatedSvg,
    pub raster: RasterData,
    pub source: String,
}

#[derive(Debug, Clone)]
pub enum RenderArtifact {
    Math(Arc<MathRenderOutput>),
    Diagram(Arc<DiagramRenderOutput>),
    VectorSvg(Arc<ValidatedSvg>),
    Raster(Arc<RasterData>),
    Fallback {
        raw: SourceSpan,
        diagnostic: Diagnostic,
    },
}

impl RenderArtifact {
    pub fn approx_bytes(&self) -> usize {
        match self {
            Self::Math(m) => m.svg.svg.len() + m.raster.byte_len() + m.latex.len() + 128,
            Self::Diagram(d) => d.svg.svg.len() + d.raster.byte_len() + d.source.len() + 128,
            Self::VectorSvg(s) => s.svg.len() + 64,
            Self::Raster(r) => r.byte_len() + 64,
            Self::Fallback { diagnostic, .. } => diagnostic.message.len() + 64,
        }
    }
}

/// Compile-time extension registry traits (Doc 05 §8.4 — no untrusted runtime plugins).
pub trait FenceExtension: Send + Sync {
    fn kind(&self) -> &'static str;
    fn recognize(&self, info_token: &str) -> bool;
}

pub trait RenderBackend: Send + Sync {
    fn id(&self) -> &'static str;
    fn engine_version(&self) -> &'static str;
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum RenderError {
    #[error("input exceeds budget ({actual} > {limit} bytes)")]
    InputTooLarge { actual: usize, limit: usize },
    #[error("cancelled")]
    Cancelled,
    #[error("math parse error: {0}")]
    MathParse(String),
    #[error("mermaid error: {0}")]
    Mermaid(String),
    #[error("SVG security validation rejected: {0}")]
    UnsafeSvg(String),
    #[error("rasterization error: {0}")]
    Rasterize(String),
    #[error("raster dimensions {width}x{height} exceed budget")]
    RasterBudgetExceeded { width: u32, height: u32 },
}

fn is_last_resort_face(face: &usvg::fontdb::FaceInfo) -> bool {
    let ps = face.post_script_name.to_ascii_lowercase();
    if ps.contains("lastresort") || ps.contains("notdef") {
        return true;
    }
    if face.families.iter().any(|(name, _)| {
        let low = name.to_ascii_lowercase();
        low.contains("lastresort") || low.contains("last resort") || low.contains("notdef")
    }) {
        return true;
    }
    if let usvg::fontdb::Source::File(path) = &face.source {
        if path
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|n| n.to_ascii_lowercase().contains("lastresort"))
        {
            return true;
        }
    }
    false
}

fn first_available_family(db: &usvg::fontdb::Database, candidates: &[&str]) -> Option<String> {
    for &family in candidates {
        let q = usvg::fontdb::Query {
            families: &[usvg::fontdb::Family::Name(family)],
            ..Default::default()
        };
        if db.query(&q).is_some() {
            return Some(family.to_string());
        }
    }
    None
}

fn is_emoji_presentation_char(c: char) -> bool {
    matches!(
        c as u32,
        0x1F000..=0x1FAFF
            | 0x2600..=0x26FF
            | 0x2700..=0x27BF
            | 0x23E9..=0x23FA
            | 0x25AA..=0x25AB
            | 0x25B6
            | 0x25C0
            | 0x25FB..=0x25FE
            | 0x2934..=0x2935
            | 0x2B05..=0x2B07
            | 0x2B1B..=0x2B1C
            | 0x2B50
            | 0x2B55
            | 0x3030
            | 0x303D
            | 0x3297
            | 0x3299
    )
}

fn face_has_family(face: &usvg::fontdb::FaceInfo, target: &str) -> bool {
    face.families
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case(target))
}

fn face_has_char(fontdb: &usvg::fontdb::Database, id: usvg::fontdb::ID, c: char) -> bool {
    let res = fontdb.with_face_data(id, |font_data, face_index| -> Option<bool> {
        let font = ttf_parser::Face::parse(font_data, face_index).ok()?;
        let gid = font.glyph_index(c)?;
        Some(gid.0 != 0)
    });
    res == Some(Some(true))
}

fn pick_fallback_face(
    c: char,
    exclude_fonts: &[usvg::fontdb::ID],
    fontdb: &mut Arc<usvg::fontdb::Database>,
) -> Option<usvg::fontdb::ID> {
    let base_face = exclude_fonts.first().and_then(|&id| fontdb.face(id));
    let preferred: &[&str] = if is_emoji_presentation_char(c) {
        &[
            "Apple Color Emoji",
            "Apple Symbols",
            "Zapf Dingbats",
            "PingFang SC",
            "Hiragino Sans GB",
            "STHeiti",
            "Menlo",
            "Arial Unicode MS",
            "Symbol",
            "STIXGeneral",
        ]
    } else {
        &[
            "PingFang SC",
            "Hiragino Sans GB",
            "STHeiti",
            "Heiti SC",
            "Songti SC",
            "Noto Sans CJK SC",
            "Helvetica Neue",
            "Apple Symbols",
            "Menlo",
            "Arial Unicode MS",
            "Apple Color Emoji",
        ]
    };

    // 1. Curated family priority: exact style+weight match first, then any face in that family.
    for &family in preferred {
        let mut relaxed: Option<usvg::fontdb::ID> = None;
        for face in fontdb.faces() {
            if exclude_fonts.contains(&face.id)
                || is_last_resort_face(face)
                || !face_has_family(face, family)
                || !face_has_char(fontdb, face.id, c)
            {
                continue;
            }
            let style_ok =
                base_face.is_none_or(|b| b.style == face.style && b.weight == face.weight);
            if style_ok {
                return Some(face.id);
            }
            if relaxed.is_none() {
                relaxed = Some(face.id);
            }
        }
        if relaxed.is_some() {
            return relaxed;
        }
    }

    // 2. Remaining system fonts (never LastResort): style-matched first, then any match.
    let mut relaxed: Option<usvg::fontdb::ID> = None;
    for face in fontdb.faces() {
        if exclude_fonts.contains(&face.id)
            || is_last_resort_face(face)
            || !face_has_char(fontdb, face.id, c)
        {
            continue;
        }
        let style_ok = base_face.is_none_or(|b| {
            b.style == face.style || b.weight == face.weight || b.stretch == face.stretch
        });
        if style_ok {
            return Some(face.id);
        }
        if relaxed.is_none() {
            relaxed = Some(face.id);
        }
    }
    relaxed
}

fn build_svg_font_resolver() -> usvg::FontResolver<'static> {
    let default_select = usvg::FontResolver::default_font_selector();
    usvg::FontResolver {
        select_font: Box::new(move |font, fontdb| {
            let id = default_select(font, fontdb)?;
            if fontdb.face(id).is_some_and(is_last_resort_face) {
                return None;
            }
            Some(id)
        }),
        select_fallback: Box::new(pick_fallback_face),
    }
}

/// Strip Unicode emoji/text variation selectors (`U+FE0E` / `U+FE0F`) inside SVG before `usvg`
/// shaping. `usvg 0.45` aborts per-span font fallback whenever a fallback font ligates a
/// `<char, U+FE0F>` pair into fewer glyphs than the base font (`glyphs.len() != fallback_glyphs.len()`),
/// which otherwise leaves symbols like `⚠️` as missing glyphs.
fn sanitize_svg_text_variation_selectors(svg: &str) -> std::borrow::Cow<'_, str> {
    if !svg.contains('\u{FE0F}') && !svg.contains('\u{FE0E}') {
        return std::borrow::Cow::Borrowed(svg);
    }
    let cleaned: String = svg
        .chars()
        .filter(|&c| c != '\u{FE0F}' && c != '\u{FE0E}')
        .collect();
    std::borrow::Cow::Owned(cleaned)
}

/// Shared system font database for `usvg` / `resvg` text layout (loaded once per process; CJK-capable on macOS).
///
/// Explicitly strips macOS `LastResort.otf` / `.notdef` catch-all fonts: `LastResort` maps every
/// Unicode code point to a `[?]` box glyph, which causes `usvg 0.45`'s `all_matched` fallback
/// branch to replace an entire `<tspan>` (ASCII + CJK + emoji) with `[?]` whenever any single
/// character (such as `✅`) is missing from the base font.
fn shared_fontdb() -> &'static Arc<usvg::fontdb::Database> {
    static DB: OnceLock<Arc<usvg::fontdb::Database>> = OnceLock::new();
    DB.get_or_init(|| {
        let mut db = usvg::fontdb::Database::new();
        db.load_system_fonts();
        let bad_ids: Vec<usvg::fontdb::ID> = db
            .faces()
            .filter(|face| is_last_resort_face(face))
            .map(|face| face.id)
            .collect();
        for id in bad_ids {
            db.remove_face(id);
        }
        let sans = first_available_family(
            &db,
            &[
                "PingFang SC",
                "Hiragino Sans GB",
                "STHeiti",
                "Heiti SC",
                "Noto Sans CJK SC",
                "Helvetica Neue",
            ],
        )
        .unwrap_or_else(|| "PingFang SC".to_string());
        let serif = first_available_family(
            &db,
            &["Songti SC", "PingFang SC", "Hiragino Sans GB", "STHeiti"],
        )
        .unwrap_or_else(|| sans.clone());
        let mono = first_available_family(&db, &["Menlo", "Monaco", "Courier New"])
            .unwrap_or_else(|| "Menlo".to_string());
        db.set_sans_serif_family(sans);
        db.set_serif_family(serif);
        db.set_monospace_family(mono);
        Arc::new(db)
    })
}

/// Strictly validate passive SVG before parsing with `usvg` (blocks script, entity expansion,
/// event handlers, external references, and foreignObject per Doc 05 §10.4).
pub fn validate_passive_svg(svg: &str) -> Result<(), RenderError> {
    if svg.len() > 8 * 1024 * 1024 {
        return Err(RenderError::UnsafeSvg("SVG exceeds 8 MiB limit".into()));
    }
    let lower = svg.to_ascii_lowercase();
    for forbidden in [
        "<!doctype",
        "<!entity",
        "<script",
        "javascript:",
        "<iframe",
        "<object",
        "<embed",
        "<foreignobject",
        "@import",
    ] {
        if lower.contains(forbidden) {
            return Err(RenderError::UnsafeSvg(format!(
                "forbidden active/foreign SVG construct `{forbidden}`"
            )));
        }
    }
    // Reject any inline XML/HTML event handler attribute (`on<letters> =`) across whitespace.
    let bytes = lower.as_bytes();
    let mut i = 0usize;
    while i + 3 < bytes.len() {
        if bytes[i] == b'o'
            && bytes[i + 1] == b'n'
            && (i == 0
                || bytes[i - 1].is_ascii_whitespace()
                || matches!(bytes[i - 1], b'<' | b'/' | b'"' | b'\''))
        {
            let mut j = i + 2;
            while j < bytes.len() && bytes[j].is_ascii_alphabetic() {
                j += 1;
            }
            if j > i + 2 {
                let mut k = j;
                while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                    k += 1;
                }
                if k < bytes.len() && bytes[k] == b'=' {
                    let attr = &lower[i..j];
                    return Err(RenderError::UnsafeSvg(format!(
                        "forbidden SVG event handler attribute `{attr}`"
                    )));
                }
            }
        }
        i += 1;
    }

    // Reject external `href`/`xlink:href` and CSS `url(...)` references (allow standard `xmlns` URIs).
    let compact: String = lower.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    for forbidden_ref in [
        "href=\"http:",
        "href='http:",
        "href=\"https:",
        "href='https:",
        "href=\"file:",
        "href='file:",
        "href=\"//",
        "href='//",
        "href=\"data:",
        "href='data:",
        "url(http:",
        "url('http:",
        "url(\"http:",
        "url(https:",
        "url('https:",
        "url(\"https:",
        "url(file:",
        "url('file:",
        "url(\"file:",
        "url(//",
        "url('//",
        "url(\"//",
    ] {
        if compact.contains(forbidden_ref) {
            return Err(RenderError::UnsafeSvg(format!(
                "external resource reference `{forbidden_ref}` forbidden in offline passive SVG"
            )));
        }
    }
    Ok(())
}

/// Rasterize a validated SVG string into BGRA8 pixels via `resvg 0.45` respecting pixel budgets.
pub fn rasterize_validated_svg(
    svg: &str,
    scale_factor: f32,
    max_logical_width: Option<f32>,
    budget: &ResourceBudget,
) -> Result<(ValidatedSvg, RasterData), RenderError> {
    validate_passive_svg(svg)?;
    let scale = scale_factor.clamp(1.0, 4.0);

    let fontdb = Arc::clone(shared_fontdb());
    let default_family = first_available_family(
        &fontdb,
        &[
            "PingFang SC",
            "Hiragino Sans GB",
            "STHeiti",
            "Heiti SC",
            "Helvetica Neue",
        ],
    )
    .unwrap_or_else(|| "Helvetica Neue".to_string());

    let opts = usvg::Options {
        fontdb,
        font_family: default_family,
        font_resolver: build_svg_font_resolver(),
        ..Default::default()
    };

    let sanitized_svg = sanitize_svg_text_variation_selectors(svg);
    let tree = usvg::Tree::from_str(&sanitized_svg, &opts)
        .map_err(|e| RenderError::Rasterize(format!("usvg parse failed: {e}")))?;

    let tree_size = tree.size();
    let nat_w = tree_size.width().max(1.0);
    let nat_h = tree_size.height().max(1.0);

    let fit_scale = match max_logical_width {
        Some(max_w) if max_w > 32.0 && nat_w > max_w => max_w / nat_w,
        _ => 1.0,
    };
    let logical_w = (nat_w * fit_scale).max(1.0);
    let logical_h = (nat_h * fit_scale).max(1.0);

    let mut px_w = (logical_w * scale).ceil().max(1.0) as u32;
    let mut px_h = (logical_h * scale).ceil().max(1.0) as u32;

    // Enforce hard raster pixel budget cleanly by scaling down proportionally if needed.
    let mut effective_scale = fit_scale * scale;
    if px_w > budget.max_raster_edge_px || px_h > budget.max_raster_edge_px {
        let down = (budget.max_raster_edge_px as f32 / px_w.max(px_h) as f32).min(1.0);
        effective_scale *= down;
        px_w = ((nat_w * effective_scale).ceil() as u32).clamp(1, budget.max_raster_edge_px);
        px_h = ((nat_h * effective_scale).ceil() as u32).clamp(1, budget.max_raster_edge_px);
    }
    if (px_w as u64) * (px_h as u64) > budget.max_raster_total_pixels {
        let ratio = ((budget.max_raster_total_pixels as f64)
            / ((px_w as u64) * (px_h as u64)) as f64)
            .sqrt() as f32;
        effective_scale *= ratio;
        px_w = ((nat_w * effective_scale).ceil() as u32).max(1);
        px_h = ((nat_h * effective_scale).ceil() as u32).max(1);
    }

    let mut pixmap =
        tiny_skia::Pixmap::new(px_w, px_h).ok_or(RenderError::RasterBudgetExceeded {
            width: px_w,
            height: px_h,
        })?;
    let transform = tiny_skia::Transform::from_scale(effective_scale, effective_scale);
    resvg::render(&tree, transform, &mut pixmap.as_mut());

    // Convert RGBA premultiplied bytes from tiny_skia to BGRA8 for `gpui::RenderImage`.
    let mut bgra = pixmap.take();
    for px in bgra.chunks_exact_mut(4) {
        px.swap(0, 2);
    }

    let validated = ValidatedSvg {
        svg: svg.to_string(),
        width: nat_w.ceil() as u32,
        height: nat_h.ceil() as u32,
    };
    let raster = RasterData {
        width_px: px_w,
        height_px: px_h,
        logical_width: logical_w,
        logical_height: logical_h,
        scale_factor: scale,
        bgra_pixels: Arc::new(bgra),
    };
    Ok((validated, raster))
}

/// Native RaTeX mathematical typesetting engine (real 2D layout + embedded KaTeX glyph outlines).
pub struct MathEngine;

impl RenderBackend for MathEngine {
    fn id(&self) -> &'static str {
        "ratex"
    }

    fn engine_version(&self) -> &'static str {
        "ratex-0.1.16"
    }
}

impl MathEngine {
    pub fn render(
        latex: &str,
        display_mode: bool,
        font_size_px: f32,
        color_rgb: u32,
        scale_factor: f32,
        budget: &ResourceBudget,
        cancel: &CancellationToken,
    ) -> Result<MathRenderOutput, RenderError> {
        if cancel.is_cancelled() {
            return Err(RenderError::Cancelled);
        }
        if latex.len() > budget.math_max_source_bytes {
            return Err(RenderError::InputTooLarge {
                actual: latex.len(),
                limit: budget.math_max_source_bytes,
            });
        }
        let trimmed = latex.trim();
        if trimmed.is_empty() {
            return Err(RenderError::MathParse("empty math expression".into()));
        }

        let ast =
            ratex_parser::parse(trimmed).map_err(|e| RenderError::MathParse(e.to_string()))?;

        let r = ((color_rgb >> 16) & 0xFF) as f32 / 255.0;
        let g = ((color_rgb >> 8) & 0xFF) as f32 / 255.0;
        let b = (color_rgb & 0xFF) as f32 / 255.0;
        let style = if display_mode {
            MathStyle::Display
        } else {
            MathStyle::Text
        };
        let layout_opts = LayoutOptions::default()
            .with_style(style)
            .with_color(RatexColor::rgb(r, g, b));

        let layout_box = ratex_layout::layout(&ast, &layout_opts);
        let display_list = ratex_layout::to_display_list(&layout_box);

        let em_px = font_size_px.clamp(10.0, 48.0) as f64;
        let padding = if display_mode { 6.0 } else { 1.5 };
        let svg_opts = SvgOptions {
            font_size: em_px,
            padding,
            stroke_width: (em_px * 0.045).max(0.8),
            embed_glyphs: true,
            font_dir: String::new(),
        };
        let svg_str = ratex_svg::render_to_svg(&display_list, &svg_opts);

        let (validated, raster) = rasterize_validated_svg(&svg_str, scale_factor, None, budget)?;

        // Compute exact baseline ascent/descent in logical pixels matching RaTeX layout coordinates.
        let ascent = (display_list.height * em_px + padding) as f32;
        let descent = (display_list.depth * em_px + padding) as f32;
        let advance =
            (display_list.width * em_px + 2.0 * padding).max(raster.logical_width as f64) as f32;

        Ok(MathRenderOutput {
            metrics: InlineMetrics {
                advance,
                ascent: ascent.max(1.0),
                descent: descent.max(0.0),
            },
            svg: validated,
            raster,
            latex: trimmed.to_string(),
        })
    }

    pub fn render_cached(
        latex: &str,
        display_mode: bool,
        font_size_px: f32,
        color_rgb: u32,
        scale_factor: f32,
        budget: &ResourceBudget,
        cancel: &CancellationToken,
    ) -> Result<Arc<MathRenderOutput>, RenderError> {
        let theme_tag = ((display_mode as u64) << 32) | (color_rgb as u64);
        let key = ArtifactCacheKey::new(
            if display_mode {
                "math-display"
            } else {
                "math-inline"
            },
            "ratex-0.1.16",
            latex.trim(),
            theme_tag,
            font_size_px,
            scale_factor,
        );
        if let Some(RenderArtifact::Math(hit)) = shared_artifact_cache().get(&key) {
            return Ok(hit);
        }
        let out = Arc::new(Self::render(
            latex,
            display_mode,
            font_size_px,
            color_rgb,
            scale_factor,
            budget,
            cancel,
        )?);
        shared_artifact_cache().insert(key, RenderArtifact::Math(Arc::clone(&out)));
        Ok(out)
    }
}

/// Native pure-Rust Merman Mermaid engine supporting Flowchart, Sequence, Class, State, ER, Gantt.
pub struct MermaidEngine;

impl RenderBackend for MermaidEngine {
    fn id(&self) -> &'static str {
        "merman"
    }

    fn engine_version(&self) -> &'static str {
        "merman-0.13.1"
    }
}

impl MermaidEngine {
    fn build_renderer(dark_mode: bool) -> Renderer {
        let appearance = if dark_mode {
            Appearance::Dark
        } else {
            Appearance::Light
        };
        let preset = BuiltinPreset::from_id(if dark_mode { "dark" } else { "default" })
            .or_else(|| BuiltinPreset::ALL.first().copied())
            .expect("merman builtin presets non-empty");

        Renderer::builder()
            .with_theme_preset(preset, Some(appearance))
            .with_svg_pipeline(SvgPipeline::resvg_safe())
            .build()
            .unwrap_or_else(|_| Renderer::new())
    }

    /// Parse semantic diagram structure first (for semantic verification & complexity budgets),
    /// then render compact resvg-safe SVG and rasterize for GPUI presentation.
    pub fn render(
        source: &str,
        dark_mode: bool,
        scale_factor: f32,
        max_logical_width: Option<f32>,
        budget: &ResourceBudget,
        cancel: &CancellationToken,
    ) -> Result<DiagramRenderOutput, RenderError> {
        if cancel.is_cancelled() {
            return Err(RenderError::Cancelled);
        }
        if source.len() > budget.diagram_max_source_bytes {
            return Err(RenderError::InputTooLarge {
                actual: source.len(),
                limit: budget.diagram_max_source_bytes,
            });
        }
        let trimmed = source.trim();
        if trimmed.is_empty() {
            return Err(RenderError::Mermaid("empty Mermaid diagram source".into()));
        }

        let renderer = Self::build_renderer(dark_mode);

        // 1. Semantic parse & structural verification (reject error models and enforce node/edge budgets).
        let semantic_opt = renderer
            .parse_semantic(trimmed, OperationControl::default())
            .map_err(|e| RenderError::Mermaid(e.to_string()))?;
        let Some(semantic) = semantic_opt else {
            return Err(RenderError::Mermaid(
                "no supported Mermaid diagram detected".into(),
            ));
        };

        let semantics = inspect_merman_semantics(semantic.model())?;
        if semantics.node_count > budget.diagram_max_nodes {
            return Err(RenderError::Mermaid(format!(
                "diagram node count ({}) exceeds budget ({})",
                semantics.node_count, budget.diagram_max_nodes
            )));
        }
        if semantics.edge_count > budget.diagram_max_edges {
            return Err(RenderError::Mermaid(format!(
                "diagram edge count ({}) exceeds budget ({})",
                semantics.edge_count, budget.diagram_max_edges
            )));
        }

        if cancel.is_cancelled() {
            return Err(RenderError::Cancelled);
        }
        // 2. Render compact resvg-safe SVG.
        let svg_output = renderer
            .render_svg(trimmed)
            .map_err(|e| RenderError::Mermaid(e.to_string()))?;
        let svg_str = svg_output.svg();

        if cancel.is_cancelled() {
            return Err(RenderError::Cancelled);
        }
        // 3. Validate passive SVG and rasterize at device DPI.
        let (validated, raster) =
            rasterize_validated_svg(svg_str, scale_factor, max_logical_width, budget)?;

        Ok(DiagramRenderOutput {
            semantics,
            svg: validated,
            raster,
            source: trimmed.to_string(),
        })
    }

    pub fn render_cached(
        source: &str,
        dark_mode: bool,
        scale_factor: f32,
        max_logical_width: Option<f32>,
        budget: &ResourceBudget,
        cancel: &CancellationToken,
    ) -> Result<Arc<DiagramRenderOutput>, RenderError> {
        let max_w_tag = max_logical_width.unwrap_or(0.0).round() as u64;
        let theme_tag = ((dark_mode as u64) << 32) | (max_w_tag & 0xFFFF_FFFF);
        let key = ArtifactCacheKey::new(
            "mermaid",
            "merman-0.13.1",
            source.trim(),
            theme_tag,
            14.0,
            scale_factor,
        );
        if let Some(RenderArtifact::Diagram(hit)) = shared_artifact_cache().get(&key) {
            return Ok(hit);
        }
        let out = Arc::new(Self::render(
            source,
            dark_mode,
            scale_factor,
            max_logical_width,
            budget,
            cancel,
        )?);
        shared_artifact_cache().insert(key, RenderArtifact::Diagram(Arc::clone(&out)));
        Ok(out)
    }
}

fn inspect_merman_semantics(model: &SemanticDiagramModel) -> Result<MermaidSemantics, RenderError> {
    match model {
        SemanticDiagramModel::Error(err) => Err(RenderError::Mermaid(format!("{err:?}"))),
        SemanticDiagramModel::Flowchart(fc) => Ok(MermaidSemantics {
            family: "flowchart".into(),
            node_count: fc.nodes.len(),
            edge_count: fc.edges.len(),
            participant_count: 0,
            task_count: 0,
        }),
        SemanticDiagramModel::Sequence(seq) => Ok(MermaidSemantics {
            family: "sequence".into(),
            node_count: seq.actors.len(),
            edge_count: seq.messages.len(),
            participant_count: seq.actors.len(),
            task_count: 0,
        }),
        SemanticDiagramModel::Class(cls) => Ok(MermaidSemantics {
            family: "class".into(),
            node_count: cls.classes.len(),
            edge_count: cls.relations.len(),
            participant_count: 0,
            task_count: 0,
        }),
        SemanticDiagramModel::State(st) => Ok(MermaidSemantics {
            family: "state".into(),
            node_count: st.states.len(),
            edge_count: st.edges.len(),
            participant_count: 0,
            task_count: 0,
        }),
        SemanticDiagramModel::Er(er) => Ok(MermaidSemantics {
            family: "er".into(),
            node_count: er.entities.len(),
            edge_count: er.relationships.len(),
            participant_count: 0,
            task_count: 0,
        }),
        SemanticDiagramModel::Gantt(gt) => {
            let tasks = gt.tasks.len();
            Ok(MermaidSemantics {
                family: "gantt".into(),
                node_count: tasks,
                edge_count: 0,
                participant_count: 0,
                task_count: tasks,
            })
        }
        other => Err(RenderError::Mermaid(format!(
            "unsupported Mermaid diagram family (P0 supports flowchart, sequence, class, state, ER, gantt; got {:?})",
            std::mem::discriminant(other)
        ))),
    }
}

/// Security-enforced resource resolver for local Markdown links/images and optional remote URLs.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ResourceSecurityError {
    #[error("path escapes authorized root boundary: {0}")]
    EscapesAuthorizedRoot(String),
    #[error("forbidden or unsupported URL scheme: {0}")]
    ForbiddenScheme(String),
    #[error("blocked private, loopback, or link-local remote host: {0}")]
    BlockedPrivateHost(String),
    #[error("local resource does not exist or is not a regular file: {0}")]
    NotFound(String),
}

pub fn resolve_safe_local_resource(
    raw_ref: &str,
    markdown_file: Option<&Path>,
    authorized_root: Option<&Path>,
) -> Result<(PathBuf, Option<String>), ResourceSecurityError> {
    let trimmed = raw_ref.trim();
    let lower = trimmed.to_ascii_lowercase();
    // Reject any URI scheme other than `file://` (case-insensitive; blocks http/https/javascript/data/etc.).
    if let Some(colon_pos) = lower.find(':') {
        let prefix = &lower[..colon_pos];
        let looks_like_scheme = !prefix.is_empty()
            && prefix
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'));
        if looks_like_scheme && !lower.starts_with("file://") {
            return Err(ResourceSecurityError::ForbiddenScheme(trimmed.to_string()));
        }
    }
    let stripped = if lower.starts_with("file://") {
        &trimmed[7..]
    } else {
        trimmed
    };
    let (path_str, fragment) = match stripped.split_once('#') {
        Some((p, f)) => (p, Some(f.to_string())),
        None => (stripped, None),
    };
    let decoded = percent_encoding::percent_decode_str(path_str)
        .decode_utf8_lossy()
        .into_owned();
    let candidate = Path::new(&decoded);
    let joined = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else if let Some(parent) = markdown_file.and_then(Path::parent) {
        parent.join(candidate)
    } else if let Some(root) = authorized_root {
        root.join(candidate)
    } else {
        return Err(ResourceSecurityError::NotFound(decoded));
    };

    let canonical = std::fs::canonicalize(&joined)
        .map_err(|_| ResourceSecurityError::NotFound(joined.display().to_string()))?;

    if !canonical.is_file() {
        return Err(ResourceSecurityError::NotFound(
            canonical.display().to_string(),
        ));
    }

    // Strict fail-closed containment check defeating `../../` and symlink escapes!
    // When no project root is configured (standalone file), confine strictly to the Markdown file's parent dir.
    let effective_root = authorized_root.or_else(|| markdown_file.and_then(Path::parent));
    let Some(root) = effective_root else {
        return Err(ResourceSecurityError::EscapesAuthorizedRoot(
            canonical.display().to_string(),
        ));
    };
    let canon_root = std::fs::canonicalize(root)
        .map_err(|_| ResourceSecurityError::EscapesAuthorizedRoot(root.display().to_string()))?;
    if !canonical.starts_with(&canon_root) {
        return Err(ResourceSecurityError::EscapesAuthorizedRoot(
            canonical.display().to_string(),
        ));
    }

    Ok((canonical, fragment))
}

/// Validate a remote image URL before opt-in host download (blocks SSRF / loopback / private IPs).
pub fn validate_remote_image_url(raw_url: &str) -> Result<Url, ResourceSecurityError> {
    let url = Url::parse(raw_url.trim())
        .map_err(|_| ResourceSecurityError::ForbiddenScheme(raw_url.to_string()))?;
    if !matches!(url.scheme(), "https" | "http") {
        return Err(ResourceSecurityError::ForbiddenScheme(
            url.scheme().to_string(),
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(ResourceSecurityError::ForbiddenScheme(
            "credentials in remote image URL are forbidden".into(),
        ));
    }
    let host = url
        .host_str()
        .ok_or_else(|| ResourceSecurityError::ForbiddenScheme("missing host".into()))?;
    let lower_host = host.trim_end_matches('.').to_ascii_lowercase();
    if lower_host == "localhost"
        || lower_host.ends_with(".localhost")
        || lower_host.ends_with(".local")
        || lower_host.ends_with(".internal")
        || lower_host == "metadata.google.internal"
    {
        return Err(ResourceSecurityError::BlockedPrivateHost(host.to_string()));
    }
    if let Ok(ip) = host.trim_matches(['[', ']']).parse::<IpAddr>() {
        if is_private_or_loopback_ip(ip) {
            return Err(ResourceSecurityError::BlockedPrivateHost(host.to_string()));
        }
    }
    Ok(url)
}

pub fn is_private_or_loopback_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || (o[0] == 100 && (o[1] & 0xC0) == 64) // CGNAT 100.64.0.0/10
                || (o[0] == 192 && o[1] == 0 && o[2] == 0) // IETF protocol assignments 192.0.0.0/24
                || (o[0] == 198 && (o[1] == 18 || o[1] == 19)) // Benchmarking 198.18.0.0/15
                || o[0] >= 240 // Reserved 240.0.0.0/4
        }
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_private_or_loopback_ip(IpAddr::V4(mapped));
            }
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (v6.segments()[0] & 0xfe00) == 0xfc00 // ULA fc00::/7
                || (v6.segments()[0] & 0xffc0) == 0xfe80 // Link-local fe80::/10
        }
    }
}

/// Process-wide bounded LRU artifact cache for RaTeX math & Merman diagrams (128 MiB sub-budget).
pub fn shared_artifact_cache() -> &'static ArtifactCache {
    static CACHE: OnceLock<ArtifactCache> = OnceLock::new();
    CACHE.get_or_init(|| {
        ArtifactCache::new(
            Arc::new(CacheBudgetTracker::new(ResourceBudget::default())),
            256,
        )
    })
}

/// Content-addressed artifact cache key incorporating engine version, theme, font size, and DPI scale.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ArtifactCacheKey {
    pub kind: &'static str,
    pub engine_version: &'static str,
    pub content_hash: [u8; 32],
    pub theme_tag: u64,
    pub font_size_tenths: u32,
    pub scale_hundredths: u32,
}

impl ArtifactCacheKey {
    pub fn new(
        kind: &'static str,
        engine_version: &'static str,
        source: &str,
        theme_tag: u64,
        font_size_px: f32,
        scale_factor: f32,
    ) -> Self {
        let mut h = Sha256::new();
        h.update(source.as_bytes());
        let digest = h.finalize();
        let mut content_hash = [0u8; 32];
        content_hash.copy_from_slice(&digest);
        Self {
            kind,
            engine_version,
            content_hash,
            theme_tag,
            font_size_tenths: (font_size_px * 10.0).round() as u32,
            scale_hundredths: (scale_factor * 100.0).round() as u32,
        }
    }
}

struct ArtifactEntry {
    artifact: RenderArtifact,
    bytes: usize,
}

/// Bounded LRU artifact cache charging into the shared `CacheBudgetTracker` (128 MiB Markdown sub-budget).
pub struct ArtifactCache {
    tracker: Arc<CacheBudgetTracker>,
    max_entries: usize,
    inner: Mutex<ArtifactCacheInner>,
}

#[derive(Default)]
struct ArtifactCacheInner {
    map: HashMap<ArtifactCacheKey, ArtifactEntry>,
    order: VecDeque<ArtifactCacheKey>,
}

impl ArtifactCache {
    pub fn new(tracker: Arc<CacheBudgetTracker>, max_entries: usize) -> Self {
        Self {
            tracker,
            max_entries: max_entries.max(16),
            inner: Mutex::new(ArtifactCacheInner::default()),
        }
    }

    pub fn get(&self, key: &ArtifactCacheKey) -> Option<RenderArtifact> {
        let mut g = self.inner.lock();
        let hit = g.map.get(key).map(|e| e.artifact.clone())?;
        g.order.retain(|k| k != key);
        g.order.push_back(key.clone());
        Some(hit)
    }

    pub fn insert(&self, key: ArtifactCacheKey, artifact: RenderArtifact) {
        let bytes = artifact.approx_bytes();
        let mut g = self.inner.lock();
        if let Some(prev) = g.map.remove(&key) {
            self.tracker.record_free(prev.bytes, true);
            g.order.retain(|k| k != &key);
        }
        g.map.insert(key.clone(), ArtifactEntry { artifact, bytes });
        g.order.push_back(key);
        self.tracker.record_alloc(bytes, true);

        while g.map.len() > self.max_entries || self.tracker.exceeds_markdown() {
            let Some(oldest) = g.order.pop_front() else {
                break;
            };
            if let Some(evicted) = g.map.remove(&oldest) {
                self.tracker.record_free(evicted.bytes, true);
            }
            if g.map.len() <= 1 {
                break;
            }
        }
    }

    pub fn len(&self) -> usize {
        self.inner.lock().map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_fontdb_excludes_last_resort_and_resolves_cjk_and_emoji_fallbacks() {
        let mut db = Arc::clone(shared_fontdb());
        assert!(
            !db.faces().any(is_last_resort_face),
            "LastResort/NotDef faces must be stripped from shared_fontdb so usvg never turns entire tspans into [?]"
        );

        let base_id = db
            .query(&usvg::fontdb::Query {
                families: &[usvg::fontdb::Family::SansSerif],
                ..Default::default()
            })
            .expect("sans-serif base font should exist");

        let cjk_id = pick_fallback_face('递', &[base_id], &mut db);
        if let Some(id) = cjk_id {
            let face = db.face(id).unwrap();
            assert!(!is_last_resort_face(face));
        }

        let emoji_id = pick_fallback_face('✅', &[base_id], &mut db)
            .expect("macOS system fonts should provide a fallback glyph for U+2705");
        let emoji_face = db.face(emoji_id).unwrap();
        assert!(!is_last_resort_face(emoji_face));
    }

    #[test]
    fn mermaid_roadmap_cjk_emoji_and_variation_selectors_render_without_tofu() {
        let src = r#"flowchart TD
    A1["A1: 审查语义与投递保护 ✅"] --> A2["A2: 定价精度与未定价展示 ✅"]
    A2 --> A3["A3: 快捷键 / 焦点栈 / 手动未读 / 交接时间线 / 侧栏排序 ✅"]
    A3 --> A4["A4: 全局提示词检索 ⇧⌘F 与 ⌘L 原文关联 ✅"]
    A4 --> B1["B1: 会话与 PTY 解耦 / 多窗持久化 / 忙碌退出保护 ✅"]
    B1 --> B2["B2: 项目内 1-4 格实时交互矩阵 ✅"]
    B1 --> C1["C1: Window 菜单 / 常驻文件窗 / 多窗 WebView ✅"]
    C1 --> C2["C2: 双栏 Split Diff / Markdown 分屏 / 图表 / 废纸篓 ✅"]
    B1 --> C3["C3: 明暗双套主题 / 跟随系统 / 分屏缩放 / 权限实探 ✅"]
    B1 --> D2["D2: 受管 Git Worktree 全生命周期 ✅"]
    B2 --> E["E: 主控编排与本地 PR 评审看板 ✅"]
    D2 --> E
    E --> R3["R3–R6: 三层无感热更新 & Ed25519 签名 & CI 发布 ✅"]
    R3 --> W1["Workflow 流程 ✅"]
    W1 --> W2["Config ⚠️ 警告 ❌ 失败 🚀"]
"#;
        let budget = ResourceBudget::default();
        let cancel = CancellationToken::new();
        let out = MermaidEngine::render(src, true, 2.0, Some(1200.0), &budget, &cancel).unwrap();
        assert_eq!(out.semantics.family, "flowchart");
        assert!(out.raster.width_px > 200 && out.raster.height_px > 200);
        // Verify variation selector U+FE0F is stripped cleanly before usvg shaping.
        assert!(!sanitize_svg_text_variation_selectors("A⚠️B").contains('\u{FE0F}'));
        assert!(sanitize_svg_text_variation_selectors("A⚠️B").contains('⚠'));
        // Confirm at least one green pixel exists from the rendered ✅ emoji bitmap!
        let has_green_emoji_px = out.raster.bgra_pixels.chunks_exact(4).any(|px| {
            let (b, g, r, a) = (px[0], px[1], px[2], px[3]);
            a > 180 && g > 140 && g > r.saturating_add(40) && g > b.saturating_add(40)
        });
        assert!(
            has_green_emoji_px,
            "color emoji ✅ should render as green pixels via resvg raster-images + Apple Color Emoji"
        );
    }
}
