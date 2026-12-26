//! Skia-based SVG renderer with GPU acceleration
//!
//! Walks a usvg tree and draws to a skia-safe Canvas/Surface.
//! Supports:
//! - CPU raster surface (default)
//! - Skia CPU raster surface
//! - Linear/Radial gradient fills and strokes (with ObjectBoundingBox)
//! - SVG filter primitives (feGaussianBlur, feColorMatrix, feDropShadow, feOffset, feMerge, feFlood)
//! - ClipPaths, Masks, opacity layers, dash arrays, patterns

use crate::timeline::{AttributeValue, SmilState, VisibilityValue};
use crate::usvg::NodeExt;
use skia_safe::{
    color_filters, image_filters, paint, Canvas, ClipOp, Color, ColorType, CubicResampler,
    FilterMode, ImageFilter, ImageInfo, Matrix, Paint, PaintStyle, Path as SkiaPath,
    PathBuilder, PathFillType, Point, Rect, SamplingOptions, Shader, Surface, TileMode,
};
use std::collections::HashMap;

/// Convert an optional crop rectangle to the `CropRect` argument type
/// used by the 0.159 image-filter constructors.
fn crop_or_default(
    crop: Option<skia_safe::IRect>,
) -> skia_safe::image_filters::CropRect {
    crop.map(skia_safe::image_filters::CropRect::from)
        .unwrap_or_default()
}

// ─────────────────────────────────── Public API ───────────────────────────────

type FilterCacheKey = (String, [u32; 4], bool);
type FilterCache = HashMap<FilterCacheKey, Option<ImageFilter>>;
type MorphCache = HashMap<u64, (String, Option<SkiaPath>)>;
type PointsCache = HashMap<u64, (String, bool, Option<SkiaPath>)>;

#[derive(Clone, Default)]
pub struct TreeRenderCache {
    defs_by_id: HashMap<String, usvg::Node>,
    /// Static filter chains keyed by (filter ids, region rect bits).
    /// Retained rendering only reaches here for filters with no
    /// animated primitive parameters (scene classification rejects
    /// those to the XML fallback), so chains are frame-invariant.
    filter_cache: std::cell::RefCell<FilterCache>,
    /// Converted Skia paths for static usvg path data, keyed by the
    /// Rc identity of the shared PathData. Animated overrides build
    /// fresh PathData per frame and miss (correctly) every time.
    path_cache: std::cell::RefCell<HashMap<usize, Option<SkiaPath>>>,
    /// Animated `d`/`points` overrides keyed by content hash (verified
    /// against the full string on hit). Morph interpolation produces a
    /// fresh path string per frame; looping animations repeat strings,
    /// and this avoids re-parsing them every frame.
    morph_cache: std::cell::RefCell<MorphCache>,
    points_cache: std::cell::RefCell<PointsCache>,
}

impl TreeRenderCache {
    pub fn build(tree: &usvg::Tree) -> Self {
        let defs_by_id = tree
            .defs()
            .children()
            .filter_map(|node| {
                let id = node.id().to_string();
                if id.is_empty() {
                    None
                } else {
                    Some((id, node))
                }
            })
            .collect();

        Self {
            defs_by_id,
            filter_cache: Default::default(),
            path_cache: Default::default(),
            morph_cache: Default::default(),
            points_cache: Default::default(),
        }
    }
}

fn lookup_defs_node(
    tree: &usvg::Tree,
    cache: Option<&TreeRenderCache>,
    id: &str,
) -> Option<usvg::Node> {
    cache
        .and_then(|cache| cache.defs_by_id.get(id).cloned())
        .or_else(|| tree.defs_by_id(id))
}

/// Render a usvg tree to BGRA pixels using skia-safe CPU raster surface.
/// Returns raw pixel data matching tiny-skia output format (BGRA8888 premultiplied).
pub fn render_tree_to_pixels(tree: &usvg::Tree, width: u32, height: u32) -> Option<Vec<u8>> {
    render_tree_to_pixels_bg(tree, width, height, Color::WHITE)
}

pub fn render_tree_to_pixels_bg(
    tree: &usvg::Tree,
    width: u32,
    height: u32,
    background: Color,
) -> Option<Vec<u8>> {
    let state = SmilState::default();
    render_tree_to_pixels_with_state_cached_bg(tree, width, height, &state, None, background)
}

/// Render a usvg tree with per-frame state overlays applied at draw time.
/// Used by the retained GPU path to avoid per-frame SVG mutation and usvg reparsing.
pub fn render_tree_to_pixels_with_state(
    tree: &usvg::Tree,
    width: u32,
    height: u32,
    state: &SmilState,
) -> Option<Vec<u8>> {
    render_tree_to_pixels_with_state_cached(tree, width, height, state, None)
}

pub fn render_tree_to_pixels_with_state_cached(
    tree: &usvg::Tree,
    width: u32,
    height: u32,
    state: &SmilState,
    cache: Option<&TreeRenderCache>,
) -> Option<Vec<u8>> {
    render_tree_to_pixels_with_state_cached_bg(tree, width, height, state, cache, Color::WHITE)
}

pub fn render_tree_to_pixels_with_state_cached_bg(
    tree: &usvg::Tree,
    width: u32,
    height: u32,
    state: &SmilState,
    cache: Option<&TreeRenderCache>,
    background: Color,
) -> Option<Vec<u8>> {
    let mut surface = skia_safe::surfaces::raster_n32_premul((width as i32, height as i32))?;
    let mut pixels = Vec::new();
    if render_tree_to_surface_with_state_into_bg(
        &mut surface,
        tree,
        width,
        height,
        state,
        cache,
        &mut pixels,
        background,
    ) {
        Some(pixels)
    } else {
        None
    }
}

pub fn render_tree_to_surface_with_state_into(
    surface: &mut Surface,
    tree: &usvg::Tree,
    width: u32,
    height: u32,
    state: &SmilState,
    cache: Option<&TreeRenderCache>,
    out_pixels: &mut Vec<u8>,
) -> bool {
    render_tree_to_surface_with_state_into_bg(
        surface, tree, width, height, state, cache, out_pixels, Color::WHITE,
    )
}

#[allow(clippy::too_many_arguments)] // render entry point; params are the surface/state/output set
pub fn render_tree_to_surface_with_state_into_bg(
    surface: &mut Surface,
    tree: &usvg::Tree,
    width: u32,
    height: u32,
    state: &SmilState,
    cache: Option<&TreeRenderCache>,
    out_pixels: &mut Vec<u8>,
    background: Color,
) -> bool {
    surface.canvas().clear(background);
    render_to_surface(surface, tree, width, height, Some(state), cache, background);

    let image_info = ImageInfo::new(
        (width as i32, height as i32),
        ColorType::RGBA8888,
        skia_safe::AlphaType::Premul,
        None,
    );
    let row_bytes = width as usize * 4;
    let total_bytes = row_bytes * height as usize;
    if out_pixels.len() != total_bytes {
        out_pixels.resize(total_bytes, 0);
    }
    surface.read_pixels(&image_info, out_pixels, row_bytes, (0, 0))
}

/// Render the usvg tree into an already-created Surface (CPU or GPU).
fn render_to_surface(
    surface: &mut Surface,
    tree: &usvg::Tree,
    width: u32,
    height: u32,
    state: Option<&SmilState>,
    cache: Option<&TreeRenderCache>,
    background: Color,
) {
    surface.canvas().clear(background);

    let svg_node = tree.svg_node();
    let svg_size = svg_node.size;
    let root_view_box = svg_node.view_box;
    drop(svg_node);

    let scale_x = width as f64 / svg_size.width();
    let scale_y = height as f64 / svg_size.height();
    let scale = scale_x.min(scale_y) as f32;

    surface.canvas().save();
    surface.canvas().scale((scale, scale));
    // Center the scaled SVG viewport in the output when aspects differ
    // (root preserveAspectRatio meet semantics), instead of anchoring
    // top-left.
    let off_x = (width as f64 / scale as f64 - svg_size.width()) * 0.5;
    let off_y = (height as f64 / scale as f64 - svg_size.height()) * 0.5;
    if off_x.abs() > 1e-9 || off_y.abs() > 1e-9 {
        surface.canvas().translate((off_x as f32, off_y as f32));
    }

    // Apply root SVG viewBox transform (Blink/resvg behavior).
    let root_rect = animated_root_viewbox_rect(state).unwrap_or(root_view_box.rect);
    let root_ts = usvg::utils::view_box_to_transform(root_rect, root_view_box.aspect, svg_size);
    apply_usvg_transform(surface.canvas(), &root_ts);

    for child in tree.root().children() {
        render_node(surface.canvas(), &child, tree, state, cache);
    }

    surface.canvas().restore();
}

// ────────────────────────────── Tree walker ──────────────────────────────

fn render_node(
    canvas: &Canvas,
    node: &usvg::Node,
    tree: &usvg::Tree,
    state: Option<&SmilState>,
    cache: Option<&TreeRenderCache>,
) {
    match *node.borrow() {
        usvg::NodeKind::Group(ref g) => render_group(canvas, node, g, tree, state, cache),
        usvg::NodeKind::Path(ref p) => render_path(canvas, node, p, tree, state, cache),
        usvg::NodeKind::Image(ref img) => render_image(canvas, node, img, tree, state, cache),
        usvg::NodeKind::Svg(_)
        | usvg::NodeKind::Defs
        | usvg::NodeKind::LinearGradient(_)
        | usvg::NodeKind::RadialGradient(_)
        | usvg::NodeKind::ClipPath(_)
        | usvg::NodeKind::Mask(_)
        | usvg::NodeKind::Pattern(_)
        | usvg::NodeKind::Filter(_) => {}
    }
}

fn lookup_attr<'a>(
    state: Option<&'a SmilState>,
    id: &str,
    attr: &str,
) -> Option<&'a AttributeValue> {
    let state = state?;
    state
        .values
        .get(id)
        .and_then(|attrs| attrs.get(attr))
        .or_else(|| state.frozen.get(id).and_then(|attrs| attrs.get(attr)))
}

fn is_hidden_by_state(state: Option<&SmilState>, id: &str) -> bool {
    if id.is_empty() {
        return false;
    }

    if let Some(AttributeValue::String(display)) = lookup_attr(state, id, "display") {
        if display == "none" {
            return true;
        }
    }

    match lookup_attr(state, id, "visibility") {
        Some(AttributeValue::Visibility(VisibilityValue::Visible)) => false,
        Some(AttributeValue::Visibility(_)) => true,
        Some(AttributeValue::String(v)) if v == "hidden" || v == "collapse" => true,
        _ => false,
    }
}

fn lookup_number(state: Option<&SmilState>, id: &str, attr: &str) -> Option<f64> {
    match lookup_attr(state, id, attr) {
        Some(AttributeValue::Number(n)) => Some(*n),
        _ => None,
    }
}

fn lookup_color(state: Option<&SmilState>, id: &str, attr: &str) -> Option<[u8; 3]> {
    match lookup_attr(state, id, attr) {
        Some(AttributeValue::Color(color)) => Some(*color),
        _ => None,
    }
}

fn lookup_dasharray<'a>(state: Option<&'a SmilState>, id: &str) -> Option<&'a [f64]> {
    match lookup_attr(state, id, "stroke-dasharray") {
        Some(AttributeValue::DashArray(values)) => Some(values.as_slice()),
        _ => None,
    }
}

fn lookup_string_attr<'a>(state: Option<&'a SmilState>, id: &str, attr: &str) -> Option<&'a str> {
    match lookup_attr(state, id, attr) {
        Some(AttributeValue::String(value)) => Some(value.as_str()),
        _ => None,
    }
}

fn animated_root_viewbox_rect(state: Option<&SmilState>) -> Option<usvg::Rect> {
    let state = state?;

    state
        .values
        .values()
        .chain(state.frozen.values())
        .find_map(|attrs| match attrs.get("viewBox") {
            Some(AttributeValue::String(vb)) => parse_viewbox_rect(vb),
            _ => None,
        })
}

fn parse_viewbox_rect(value: &str) -> Option<usvg::Rect> {
    let nums: Vec<f64> = value
        .replace(',', " ")
        .split_whitespace()
        .filter_map(|part| part.parse::<f64>().ok())
        .collect();

    if nums.len() < 4 {
        return None;
    }

    usvg::Rect::new(nums[0], nums[1], nums[2], nums[3])
}

fn is_none_override(state: Option<&SmilState>, id: &str, attr: &str) -> bool {
    match lookup_attr(state, id, attr) {
        Some(AttributeValue::String(value)) => value == "none",
        _ => false,
    }
}

fn effective_transform(
    state: Option<&SmilState>,
    id: &str,
    base: usvg::Transform,
) -> usvg::Transform {
    let Some(state) = state else {
        return base;
    };

    let Some(anim) = state.transforms.get(id).copied() else {
        return base;
    };

    if state.motion_ids.contains(id) {
        // animateMotion is supplemental and outermost: motion * base.
        multiply_transforms(anim, base)
    } else if state.additive_sum_ids.contains(id) {
        multiply_transforms(base, anim)
    } else {
        anim
    }
}

fn multiply_transforms(a: usvg::Transform, b: usvg::Transform) -> usvg::Transform {
    usvg::Transform::new(
        a.a * b.a + a.c * b.b,
        a.b * b.a + a.d * b.b,
        a.a * b.c + a.c * b.d,
        a.b * b.c + a.d * b.d,
        a.a * b.e + a.c * b.f + a.e,
        a.b * b.e + a.d * b.f + a.f,
    )
}

fn is_implicit_opacity_wrapper_group(node: &usvg::Node, group: &usvg::Group) -> bool {
    group.id.is_empty() && group.opacity.value() < 0.9999 && node.children().count() == 1
}

fn implicit_opacity_wrapper_override_id(
    node: &usvg::Node,
    group: &usvg::Group,
    state: Option<&SmilState>,
) -> Option<String> {
    if !is_implicit_opacity_wrapper_group(node, group) {
        return None;
    }

    let child = node.children().next()?;
    let child_id = {
        let child_ref = child.borrow();
        match &*child_ref {
            usvg::NodeKind::Group(child_group) => child_group.id.clone(),
            usvg::NodeKind::Path(path) => path.id.clone(),
            usvg::NodeKind::Image(img) => img.id.clone(),
            _ => return None,
        }
    };

    if child_id.is_empty() || lookup_number(state, &child_id, "opacity").is_none() {
        return None;
    }

    Some(child_id)
}

fn opacity_is_handled_by_parent_wrapper(node: &usvg::Node, state: Option<&SmilState>) -> bool {
    let Some(parent) = node.parent() else {
        return false;
    };

    let child_id = {
        let node_ref = node.borrow();
        match &*node_ref {
            usvg::NodeKind::Group(group) => group.id.clone(),
            usvg::NodeKind::Path(path) => path.id.clone(),
            usvg::NodeKind::Image(img) => img.id.clone(),
            _ => return false,
        }
    };

    if child_id.is_empty() || lookup_number(state, &child_id, "opacity").is_none() {
        return false;
    }

    let handled = match &*parent.borrow() {
        usvg::NodeKind::Group(group) => is_implicit_opacity_wrapper_group(&parent, group),
        _ => false,
    };
    handled
}

// ───────────────────────────── Group rendering ─────────────────────────────

fn render_group(
    canvas: &Canvas,
    node: &usvg::Node,
    group: &usvg::Group,
    tree: &usvg::Tree,
    state: Option<&SmilState>,
    cache: Option<&TreeRenderCache>,
) {
    if is_hidden_by_state(state, &group.id) {
        return;
    }

    canvas.save();
    let transform = effective_transform(state, &group.id, group.transform);
    apply_usvg_transform(canvas, &transform);

    let wrapper_opacity_override = implicit_opacity_wrapper_override_id(node, group, state)
        .and_then(|child_id| lookup_number(state, &child_id, "opacity"));
    let opacity = wrapper_opacity_override
        .or_else(|| lookup_number(state, &group.id, "opacity"))
        .unwrap_or(group.opacity.value())
        .clamp(0.0, 1.0) as f32;
    if opacity <= 0.0 {
        canvas.restore();
        return;
    }

    // Build filter chain if group has filters. The region is computed
    // first because paint-generating primitives (flood/turbulence/
    // lighting) need it as an explicit crop: Skia does not clip
    // image-filter output to save-layer bounds.
    let css_blur = lookup_number(state, &group.id, usvg::CSS_BLUR_ATTRIBUTE).or(group.css_blur);
    let has_filter = css_blur.is_none() && !group.filter.is_empty();
    let filter_bounds = if has_filter {
        // ObjectBoundingBox regions need the source graphic's local bounds.
        // Bounds are resolved against the current SMIL state so animated
        // geometry (moving x/r, morphing d) gets this frame's bbox instead
        // of the static one — Skia would otherwise clip the layer to a
        // stale region. userSpaceOnUse regions are position-independent.
        let source_bounds = if filter_needs_source_bounds(&group.filter, tree, cache) {
            node_content_bounds(node, state, cache)
        } else {
            None
        };
        filter_region_bounds(&group.filter, tree, cache, source_bounds.as_ref())
    } else {
        None
    };
    let filter = if let Some(radius) = css_blur {
        let radius = radius as f32;
        image_filters::blur((radius, radius), TileMode::Decal, None, None)
    } else if has_filter {
        build_filter_chain(&group.filter, tree, cache, filter_bounds)
    } else {
        None
    };

    let has_mask = group.mask.is_some();

    // Isolate opacity/filter/mask effects to this group instead of affecting prior canvas content.
    if opacity < 1.0 || filter.is_some() || has_mask {
        let mut layer_paint = Paint::default();
        layer_paint.set_alpha_f(opacity);
        if let Some(ref f) = filter {
            layer_paint.set_image_filter(f.clone());
        }
        let mut layer_rec = skia_safe::canvas::SaveLayerRec::default().paint(&layer_paint);
        if let Some(ref bounds) = filter_bounds {
            layer_rec = layer_rec.bounds(bounds);
        }
        canvas.save_layer(&layer_rec);
    }

    // Clip path
    if let Some(ref clip_id) = group.clip_path {
        apply_clip_path_by_id(canvas, clip_id, node, tree, state, cache);
    }

    // Render children
    for child in node.children() {
        render_node(canvas, &child, tree, state, cache);
    }

    // Apply mask (if present)
    if let Some(ref mask_id) = group.mask {
        apply_mask_by_id(canvas, mask_id, node, tree, state, cache);
    }

    if opacity < 1.0 || filter.is_some() || has_mask {
        canvas.restore(); // restore layer
    }

    canvas.restore();
}

// ───────────────────────── Filter chain builder ────────────────────────────

fn build_filter_chain(
    filter_ids: &[String],
    tree: &usvg::Tree,
    cache: Option<&TreeRenderCache>,
    region_bounds: Option<Rect>,
) -> Option<ImageFilter> {
    // Static chains (the only kind that reaches the retained renderer;
    // animated filter parameters are rejected to the XML fallback by
    // scene classification) are frame-invariant for a given region.
    let key = cache.map(|_| {
        (
            filter_ids.join("\u{1}"),
            region_bounds
                .map(|r| [r.left.to_bits(), r.top.to_bits(), r.right.to_bits(), r.bottom.to_bits()])
                .unwrap_or([0; 4]),
            region_bounds.is_some(),
        )
    });
    if let (Some(cache_ref), Some(k)) = (cache, key.as_ref()) {
        if let Some(hit) = cache_ref.filter_cache.borrow().get(k) {
            return hit.clone();
        }
    }
    let built = build_filter_chain_uncached(filter_ids, tree, cache, region_bounds);
    if let (Some(cache_ref), Some(k)) = (cache, key) {
        cache_ref.filter_cache.borrow_mut().insert(k, built.clone());
    }
    built
}

fn build_filter_chain_uncached(
    filter_ids: &[String],
    tree: &usvg::Tree,
    cache: Option<&TreeRenderCache>,
    region_bounds: Option<Rect>,
) -> Option<ImageFilter> {
    let region_crop = region_bounds.map(|r| {
        skia_safe::IRect::from_xywh(
            r.left.round() as i32,
            r.top.round() as i32,
            r.width().round() as i32,
            r.height().round() as i32,
        )
    });
    let mut result: Option<ImageFilter> = None;

    for fid in filter_ids {
        if let Some(filter_node) = lookup_defs_node(tree, cache, fid) {
            if let usvg::NodeKind::Filter(ref filter) = *filter_node.borrow() {
                // Named results map: stores each primitive's output by its `result` name
                let mut results: HashMap<String, ImageFilter> = HashMap::new();
                // Subregion of each named result (feTile tiles its input's
                // subregion, so it needs the rect alongside the filter).
                let mut result_rects: HashMap<String, Rect> = HashMap::new();

                let mut filter_result: Option<ImageFilter> = None;
                for primitive in &filter.primitives {
                    let prim_filter = convert_filter_primitive(
                        primitive,
                        &results,
                        &result_rects,
                        tree,
                        cache,
                        region_crop,
                        region_bounds,
                    );
                    if let Some(ref f) = prim_filter {
                        // Store by result name if non-empty
                        if !primitive.result.is_empty() {
                            results.insert(primitive.result.clone(), f.clone());
                            if let Some(r) = primitive_rect(primitive).or(region_bounds) {
                                result_rects.insert(primitive.result.clone(), r);
                            }
                        }
                        filter_result = prim_filter;
                    }
                }
                // Multiple filter ids compose in order (earlier first).
                result = match (result, filter_result) {
                    (None, b) => b,
                    (a, None) => a,
                    (Some(a), Some(b)) => image_filters::compose(b, a),
                };
            }
        }
    }

    // SVG clips filter output to the filter region (Chrome/Blink does this
    // when applying the filter). Save-layer bounds alone no longer clip
    // restored filter output on Skia m159, so crop the chain explicitly.
    match (result, region_bounds) {
        (Some(f), Some(bounds)) => image_filters::crop(bounds, None::<TileMode>, f),
        (f, _) => f,
    }
}

fn filter_needs_source_bounds(
    filter_ids: &[String],
    tree: &usvg::Tree,
    cache: Option<&TreeRenderCache>,
) -> bool {
    filter_ids.iter().any(|fid| {
        lookup_defs_node(tree, cache, fid).is_some_and(|filter_node| {
            matches!(
                &*filter_node.borrow(),
                usvg::NodeKind::Filter(f) if f.units == usvg::Units::ObjectBoundingBox
            )
        })
    })
}

/// Filter region in the group's local (user) space, honoring both
/// userSpaceOnUse and ObjectBoundingBox filter units.
fn filter_region_bounds(
    filter_ids: &[String],
    tree: &usvg::Tree,
    cache: Option<&TreeRenderCache>,
    source_bounds: Option<&Rect>,
) -> Option<Rect> {
    let mut bounds: Option<Rect> = None;

    for fid in filter_ids {
        let filter_node = lookup_defs_node(tree, cache, fid)?;
        let filter_ref = filter_node.borrow();
        let usvg::NodeKind::Filter(ref filter) = *filter_ref else {
            return None;
        };

        let rect = match filter.units {
            usvg::Units::UserSpaceOnUse => Rect::from_xywh(
                filter.rect.x() as f32,
                filter.rect.y() as f32,
                filter.rect.width() as f32,
                filter.rect.height() as f32,
            ),
            usvg::Units::ObjectBoundingBox => {
                let sb = source_bounds?;
                Rect::from_xywh(
                    sb.left + filter.rect.x() as f32 * sb.width(),
                    sb.top + filter.rect.y() as f32 * sb.height(),
                    filter.rect.width() as f32 * sb.width(),
                    filter.rect.height() as f32 * sb.height(),
                )
            }
        };

        bounds = Some(match bounds {
            Some(existing) => Rect::new(
                existing.left.min(rect.left),
                existing.top.min(rect.top),
                existing.right.max(rect.right),
                existing.bottom.max(rect.bottom),
            ),
            None => rect,
        });
    }

    bounds
}

fn transform_rect_bounds(rect: Rect, matrix: &Matrix) -> Rect {
    let corners = [
        (rect.left, rect.top),
        (rect.right, rect.top),
        (rect.left, rect.bottom),
        (rect.right, rect.bottom),
    ];
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for (x, y) in corners {
        let p = matrix.map_point(Point::new(x, y));
        min_x = min_x.min(p.x);
        min_y = min_y.min(p.y);
        max_x = max_x.max(p.x);
        max_y = max_y.max(p.y);
    }
    Rect::new(min_x, min_y, max_x, max_y)
}

/// Local-space bounds of a node's rendered content (fill geometry),
/// used for ObjectBoundingBox filter and mask regions. Per-frame SMIL
/// state is honored (animated `d`/`points`/transforms) so bounds track
/// moving content. The node's own transform is excluded (the canvas
/// transform already accounts for it); descendant transforms are
/// accumulated.
fn node_content_bounds(
    node: &usvg::Node,
    state: Option<&SmilState>,
    cache: Option<&TreeRenderCache>,
) -> Option<Rect> {
    fn union(a: Option<Rect>, b: Rect) -> Option<Rect> {
        Some(match a {
            None => b,
            Some(a) => Rect::new(
                a.left.min(b.left),
                a.top.min(b.top),
                a.right.max(b.right),
                a.bottom.max(b.bottom),
            ),
        })
    }
    fn rec(
        node: &usvg::Node,
        parent: &usvg::Transform,
        state: Option<&SmilState>,
        cache: Option<&TreeRenderCache>,
    ) -> Option<Rect> {
        let mut result: Option<Rect> = None;
        match &*node.borrow() {
            usvg::NodeKind::Group(g) => {
                let ts = {
                    let mut t = *parent;
                    t.append(&effective_transform(state, &g.id, g.transform));
                    t
                };
                for child in node.children() {
                    if let Some(b) = rec(&child, &ts, state, cache) {
                        result = union(result, b);
                    }
                }
            }
            usvg::NodeKind::Path(p) => {
                let skia_path = shape_path(state, &p.id, p, cache)?;
                let mut ts = *parent;
                ts.append(&effective_transform(state, &p.id, p.transform));
                let matrix = usvg_transform_to_matrix(&ts);
                result = union(result, transform_rect_bounds(*skia_path.bounds(), &matrix));
            }
            usvg::NodeKind::Image(img) => {
                let mut ts = *parent;
                ts.append(&effective_transform(state, &img.id, img.transform));
                let matrix = usvg_transform_to_matrix(&ts);
                let vb = &img.view_box.rect;
                let bounds =
                    Rect::from_xywh(vb.x() as f32, vb.y() as f32, vb.width() as f32, vb.height() as f32);
                result = union(result, transform_rect_bounds(bounds, &matrix));
            }
            _ => {}
        }
        result
    }
    // Entry node is the filtered group: bounds in its local space.
    match &*node.borrow() {
        usvg::NodeKind::Group(_) => {
            let identity = usvg::Transform::default();
            let mut result: Option<Rect> = None;
            for child in node.children() {
                if let Some(b) = rec(&child, &identity, state, cache) {
                    result = union(result, b);
                }
            }
            result
        }
        _ => {
            let identity = usvg::Transform::default();
            rec(node, &identity, state, cache)
        }
    }
}

/// Resolve a filter input to an ImageFilter.
/// - SourceGraphic => None (Skia uses None to mean "use the source")
/// - SourceAlpha => color matrix that strips RGB, keeps alpha
/// - Reference(name) => look up in results map
fn resolve_input(
    input: &usvg::filter::Input,
    results: &HashMap<String, ImageFilter>,
) -> Option<ImageFilter> {
    match input {
        usvg::filter::Input::SourceGraphic => None,
        usvg::filter::Input::SourceAlpha => {
            // Create a color filter that sets RGB to 0, keeps alpha
            // Matrix: [0,0,0,0,0, 0,0,0,0,0, 0,0,0,0,0, 0,0,0,1,0]
            let alpha_matrix = [
                0.0f32, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0,
                0.0, 0.0, 1.0, 0.0,
            ];
            let cf = color_filters::matrix_row_major(&alpha_matrix, None::<color_filters::Clamp>);
            image_filters::color_filter(cf, None::<ImageFilter>, None)
        }
        usvg::filter::Input::Reference(name) => results.get(name).cloned(),
        // BackgroundImage, BackgroundAlpha, FillPaint, StrokePaint — fallback to source
        _ => None,
    }
}

fn primitive_crop_rect(p: &usvg::filter::Primitive) -> Option<skia_safe::IRect> {
    match (p.x, p.y, p.width, p.height) {
        (Some(x), Some(y), Some(w), Some(h)) => Some(skia_safe::IRect::from_xywh(
            x.round() as i32,
            y.round() as i32,
            w.round() as i32,
            h.round() as i32,
        )),
        _ => None,
    }
}

fn primitive_rect(p: &usvg::filter::Primitive) -> Option<Rect> {
    match (p.x, p.y, p.width, p.height) {
        (Some(x), Some(y), Some(w), Some(h)) => {
            Some(Rect::from_xywh(x as f32, y as f32, w as f32, h as f32))
        }
        _ => None,
    }
}

/// sRGB byte -> linear byte (Blink adapts the lighting color to the
/// operating interpolation space, linearRGB by default, before handing
/// it to Skia's lighting filters as floats).
fn srgb_byte_to_linear_byte(c: u8) -> u8 {
    let v = c as f32 / 255.0;
    let lin = if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) };
    (lin.clamp(0.0, 1.0) * 255.0).round() as u8
}

fn lighting_color(
    r: u8, g: u8, b: u8,
    interpolation: usvg::filter::ColorInterpolation,
) -> Color {
    if interpolation == usvg::filter::ColorInterpolation::LinearRGB {
        Color::from_argb(255, srgb_byte_to_linear_byte(r), srgb_byte_to_linear_byte(g), srgb_byte_to_linear_byte(b))
    } else {
        Color::from_argb(255, r, g, b)
    }
}

/// Encode a linear-space filter result back to sRGB for our sRGB
/// pipeline (downstream linear wrappers decode it again, matching
/// Blink's single linear operating space).
fn encode_linear_result(
    f: Option<ImageFilter>,
    interpolation: usvg::filter::ColorInterpolation,
) -> Option<ImageFilter> {
    if interpolation != usvg::filter::ColorInterpolation::LinearRGB {
        return f;
    }
    match f {
        Some(filter) => image_filters::color_filter(
            color_filters::linear_to_srgb_gamma(),
            filter,
            None,
        ),
        None => None,
    }
}

/// Decode an inter-primitive (sRGB-encoded) filter input into the
/// primitive's linearRGB working space. Pair with `encode_linear_result`
/// on the output. Used by the arithmetic/compositing primitives (blur,
/// merge, blend, composite, convolve, drop-shadow) which Blink likewise
/// evaluates in linearRGB by default; previously they ran on encoded
/// values, skewing e.g. blur+merge glows.
fn decode_to_linear(
    f: Option<ImageFilter>,
    interpolation: usvg::filter::ColorInterpolation,
) -> Option<ImageFilter> {
    if interpolation != usvg::filter::ColorInterpolation::LinearRGB {
        return f;
    }
    image_filters::color_filter(color_filters::srgb_to_linear_gamma(), f, None)
}

/// Authored color (sRGB bytes) -> linear-space byte for Skia filter
/// generators that take a paint color (flood, drop-shadow), honouring
/// `color-interpolation-filters`.
fn authored_color_linear(
    r: u8,
    g: u8,
    b: u8,
    a: u8,
    interpolation: usvg::filter::ColorInterpolation,
) -> Color {
    if interpolation == usvg::filter::ColorInterpolation::LinearRGB {
        Color::from_argb(
            a,
            srgb_byte_to_linear_byte(r),
            srgb_byte_to_linear_byte(g),
            srgb_byte_to_linear_byte(b),
        )
    } else {
        Color::from_argb(a, r, g, b)
    }
}

fn skia_color_channel(c: usvg::filter::ColorChannel) -> skia_safe::ColorChannel {
    match c {
        usvg::filter::ColorChannel::R => skia_safe::ColorChannel::R,
        usvg::filter::ColorChannel::G => skia_safe::ColorChannel::G,
        usvg::filter::ColorChannel::B => skia_safe::ColorChannel::B,
        usvg::filter::ColorChannel::A => skia_safe::ColorChannel::A,
    }
}

enum LitKind {
    Distant(skia_safe::Point3),
    Point(skia_safe::Point3),
    Spot(skia_safe::Point3, skia_safe::Point3, f32, f32),
}

fn lit_kind(src: &usvg::filter::LightSource, _surface_scale: f64) -> LitKind {
    // Blink passes light positions raw (no z scaling) to Skia's lighting
    // paint filters; surfaceScale is applied inside Skia's normal
    // computation from the alpha surface. (An earlier z*surfaceScale
    // scaling here was an empirical mismatch against an older Skia.)
    use usvg::filter::LightSource;
    match src {
        LightSource::DistantLight(d) => {
            let az = d.azimuth.to_radians();
            let el = d.elevation.to_radians();
            LitKind::Distant(skia_safe::Point3::new(
                (el.cos() * az.cos()) as f32,
                (el.cos() * az.sin()) as f32,
                el.sin() as f32,
            ))
        }
        LightSource::PointLight(p) => {
            LitKind::Point(skia_safe::Point3::new(p.x as f32, p.y as f32, p.z as f32))
        }
        LightSource::SpotLight(s) => {
            // Blink: cone angle missing or outside [-90, 90] becomes 90
            // (degrees; Skia's cutoff angle is in degrees, not radians).
            let cone = match s.limiting_cone_angle {
                Some(a) if (-90.0..=90.0).contains(&a) => a as f32,
                _ => 90.0,
            };
            LitKind::Spot(
                skia_safe::Point3::new(s.x as f32, s.y as f32, s.z as f32),
                skia_safe::Point3::new(
                    s.points_at_x as f32,
                    s.points_at_y as f32,
                    s.points_at_z as f32,
                ),
                s.specular_exponent.value() as f32,
                cone,
            )
        }
    }
}

/// Fit an intrinsic size into `dst` per preserveAspectRatio (feImage).
fn aspect_fit_rect(
    dst: Rect,
    intrinsic_w: f32,
    intrinsic_h: f32,
    aspect: &usvg::AspectRatio,
) -> Rect {
    use usvg::Align;
    if aspect.align == Align::None || intrinsic_w <= 0.0 || intrinsic_h <= 0.0 {
        return dst;
    }
    let scale = if aspect.slice {
        (dst.width() / intrinsic_w).max(dst.height() / intrinsic_h)
    } else {
        (dst.width() / intrinsic_w).min(dst.height() / intrinsic_h)
    };
    let w = intrinsic_w * scale;
    let h = intrinsic_h * scale;
    let (fx, fy) = match aspect.align {
        Align::XMinYMin | Align::XMinYMid | Align::XMinYMax => (0.0, y_frac(aspect.align)),
        Align::XMaxYMin | Align::XMaxYMid | Align::XMaxYMax => (1.0, y_frac(aspect.align)),
        _ => (0.5, y_frac(aspect.align)),
    };
    fn y_frac(a: Align) -> f32 {
        match a {
            Align::XMinYMax | Align::XMidYMax | Align::XMaxYMax => 1.0,
            Align::XMinYMid | Align::XMidYMid | Align::XMaxYMid => 0.5,
            _ => 0.0,
        }
    }
    Rect::from_xywh(
        dst.left + (dst.width() - w) * fx,
        dst.top + (dst.height() - h) * fy,
        w,
        h,
    )
}

#[allow(clippy::too_many_arguments)] // primitive + ctx: named results and their subregions
fn convert_filter_primitive(
    primitive: &usvg::filter::Primitive,
    results: &HashMap<String, ImageFilter>,
    result_rects: &HashMap<String, Rect>,
    tree: &usvg::Tree,
    cache: Option<&TreeRenderCache>,
    region_crop: Option<skia_safe::IRect>,
    region_bounds: Option<Rect>,
) -> Option<ImageFilter> {
    // Paint-generating primitives (flood/turbulence/lighting) generate
    // content over their crop rect: the primitive subregion when given,
    // else the filter region. Intersect when both are present.
    let paint_crop = match (primitive_crop_rect(primitive), region_crop) {
        (Some(a), Some(b)) => {
            let l = a.left.max(b.left); let t = a.top.max(b.top);
            let r = a.right.min(b.right); let bt = a.bottom.min(b.bottom);
            if r > l && bt > t { Some(skia_safe::IRect::from_xywh(l, t, r - l, bt - t)) } else { region_crop }
        }
        (a, b) => a.or(b),
    };
    let kind = &primitive.kind;
    match kind {
        usvg::filter::Kind::GaussianBlur(ref blur) => {
            let sx = blur.std_dev_x.value() as f32;
            let sy = blur.std_dev_y.value() as f32;
            let input = decode_to_linear(
                resolve_input(&blur.input, results),
                primitive.color_interpolation,
            );
            encode_linear_result(
                image_filters::blur((sx, sy), TileMode::Decal, input, None),
                primitive.color_interpolation,
            )
        }
        usvg::filter::Kind::DropShadow(ref ds) => {
            let color = authored_color_linear(
                ds.color.red,
                ds.color.green,
                ds.color.blue,
                (ds.opacity.value() * 255.0) as u8,
                primitive.color_interpolation,
            );
            let input = decode_to_linear(
                resolve_input(&ds.input, results),
                primitive.color_interpolation,
            );
            encode_linear_result(
                image_filters::drop_shadow(
                    (ds.dx as f32, ds.dy as f32),
                    (ds.std_dev_x.value() as f32, ds.std_dev_y.value() as f32),
                    color,
                    None::<skia_safe::ColorSpace>,
                    input,
                    crop_or_default(paint_crop),
                ),
                primitive.color_interpolation,
            )
        }
        usvg::filter::Kind::Offset(ref off) => {
            let input = resolve_input(&off.input, results);
            image_filters::offset((off.dx as f32, off.dy as f32), input, None)
        }
        usvg::filter::Kind::ColorMatrix(ref cm) => {
            let cf = match &cm.kind {
                usvg::filter::ColorMatrixKind::Matrix(values) => {
                    let mut m = [0.0f32; 20];
                    for (i, v) in values.iter().enumerate().take(20) {
                        m[i] = *v as f32;
                    }
                    color_filters::matrix_row_major(&m, None::<color_filters::Clamp>)
                }
                usvg::filter::ColorMatrixKind::Saturate(v) => {
                    let s = v.value() as f32;
                    let m = [
                        0.213 + 0.787 * s,
                        0.715 - 0.715 * s,
                        0.072 - 0.072 * s,
                        0.0,
                        0.0,
                        0.213 - 0.213 * s,
                        0.715 + 0.285 * s,
                        0.072 - 0.072 * s,
                        0.0,
                        0.0,
                        0.213 - 0.213 * s,
                        0.715 - 0.715 * s,
                        0.072 + 0.928 * s,
                        0.0,
                        0.0,
                        0.0,
                        0.0,
                        0.0,
                        1.0,
                        0.0,
                    ];
                    color_filters::matrix_row_major(&m, None::<color_filters::Clamp>)
                }
                usvg::filter::ColorMatrixKind::HueRotate(angle) => {
                    let a = (*angle as f32).to_radians();
                    let (cos_a, sin_a) = (a.cos(), a.sin());
                    let m = [
                        0.213 + cos_a * 0.787 - sin_a * 0.213,
                        0.715 - cos_a * 0.715 - sin_a * 0.715,
                        0.072 - cos_a * 0.072 + sin_a * 0.928,
                        0.0,
                        0.0,
                        0.213 - cos_a * 0.213 + sin_a * 0.143,
                        0.715 + cos_a * 0.285 + sin_a * 0.140,
                        0.072 - cos_a * 0.072 - sin_a * 0.283,
                        0.0,
                        0.0,
                        0.213 - cos_a * 0.213 - sin_a * 0.787,
                        0.715 - cos_a * 0.715 + sin_a * 0.715,
                        0.072 + cos_a * 0.928 + sin_a * 0.072,
                        0.0,
                        0.0,
                        0.0,
                        0.0,
                        0.0,
                        1.0,
                        0.0,
                    ];
                    color_filters::matrix_row_major(&m, None::<color_filters::Clamp>)
                }
                usvg::filter::ColorMatrixKind::LuminanceToAlpha => {
                    let m = [
                        0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0,
                        0.2126, 0.7152, 0.0722, 0.0, 0.0,
                    ];
                    color_filters::matrix_row_major(&m, None::<color_filters::Clamp>)
                }
            };
            // Blink evaluates filter primitives in linearRGB by default
            // (color-interpolation-filters initial value): convert in,
            // apply matrix, convert back. Without this, matrix/saturate/
            // hueRotate results differ visibly (e.g. grayscale of #ff6b6b).
            let cf = apply_filter_interpolation_space(cf, primitive.color_interpolation);
            let input = resolve_input(&cm.input, results);
            image_filters::color_filter(cf, input, None)
        }
        usvg::filter::Kind::Merge(ref merge) => {
            // Each merge node has its own input — resolve individually
            let filters: Vec<Option<ImageFilter>> = merge
                .inputs
                .iter()
                .map(|mi| {
                    decode_to_linear(
                        resolve_input(mi, results),
                        primitive.color_interpolation,
                    )
                })
                .collect();
            if filters.is_empty() {
                None
            } else {
                encode_linear_result(
                    image_filters::merge(filters, None),
                    primitive.color_interpolation,
                )
            }
        }
        usvg::filter::Kind::Flood(ref flood) => {
            // feFlood fills its subregion with flood-color/flood-opacity,
            // independent of any input image.
            let color = authored_color_linear(
                flood.color.red,
                flood.color.green,
                flood.color.blue,
                (flood.opacity.value() * 255.0) as u8,
                primitive.color_interpolation,
            );
            encode_linear_result(
                image_filters::shader(
                    skia_safe::shaders::color(color),
                    crop_or_default(paint_crop),
                ),
                primitive.color_interpolation,
            )
        }
        usvg::filter::Kind::Blend(ref blend) => {
            let mode = match blend.mode {
                usvg::filter::BlendMode::Normal => skia_safe::BlendMode::SrcOver,
                usvg::filter::BlendMode::Multiply => skia_safe::BlendMode::Multiply,
                usvg::filter::BlendMode::Screen => skia_safe::BlendMode::Screen,
                usvg::filter::BlendMode::Overlay => skia_safe::BlendMode::Overlay,
                usvg::filter::BlendMode::Darken => skia_safe::BlendMode::Darken,
                usvg::filter::BlendMode::Lighten => skia_safe::BlendMode::Lighten,
                usvg::filter::BlendMode::ColorDodge => skia_safe::BlendMode::ColorDodge,
                usvg::filter::BlendMode::ColorBurn => skia_safe::BlendMode::ColorBurn,
                usvg::filter::BlendMode::HardLight => skia_safe::BlendMode::HardLight,
                usvg::filter::BlendMode::SoftLight => skia_safe::BlendMode::SoftLight,
                usvg::filter::BlendMode::Difference => skia_safe::BlendMode::Difference,
                usvg::filter::BlendMode::Exclusion => skia_safe::BlendMode::Exclusion,
                usvg::filter::BlendMode::Hue => skia_safe::BlendMode::Hue,
                usvg::filter::BlendMode::Saturation => skia_safe::BlendMode::Saturation,
                usvg::filter::BlendMode::Color => skia_safe::BlendMode::Color,
                usvg::filter::BlendMode::Luminosity => skia_safe::BlendMode::Luminosity,
            };
            // Skia xfermode(mode, background, foreground) draws foreground
            // over background. SVG feBlend blends in (input1, foreground)
            // over in2 (input2, background).
            let bg = decode_to_linear(
                resolve_input(&blend.input2, results),
                primitive.color_interpolation,
            );
            let fg = decode_to_linear(
                resolve_input(&blend.input1, results),
                primitive.color_interpolation,
            );
            encode_linear_result(
                image_filters::blend(mode, bg, fg, crop_or_default(None)),
                primitive.color_interpolation,
            )
        }
        usvg::filter::Kind::Composite(ref comp) => {
            use usvg::filter::CompositeOperator;
            // Porter-Duff: `in` (input1) is the source/foreground,
            // `in2` (input2) is the destination/background for Skia xfermode.
            let bg = decode_to_linear(
                resolve_input(&comp.input2, results),
                primitive.color_interpolation,
            );
            let fg = decode_to_linear(
                resolve_input(&comp.input1, results),
                primitive.color_interpolation,
            );
            let composited = match comp.operator {
                CompositeOperator::Over => {
                    image_filters::blend(skia_safe::BlendMode::SrcOver, bg, fg, crop_or_default(None))
                }
                CompositeOperator::In => {
                    image_filters::blend(skia_safe::BlendMode::SrcIn, bg, fg, crop_or_default(None))
                }
                CompositeOperator::Out => {
                    image_filters::blend(skia_safe::BlendMode::SrcOut, bg, fg, crop_or_default(None))
                }
                CompositeOperator::Atop => {
                    image_filters::blend(skia_safe::BlendMode::SrcATop, bg, fg, crop_or_default(None))
                }
                CompositeOperator::Xor => {
                    image_filters::blend(skia_safe::BlendMode::Xor, bg, fg, crop_or_default(None))
                }
                // Skia arithmetic: k1*bg*fg + k2*bg + k3*fg + k4 with
                // bg=in2, fg=in; SVG: k1*i1*i2 + k2*i1 + k3*i2 + k4 → swap k2/k3.
                CompositeOperator::Arithmetic { k1, k2, k3, k4 } => image_filters::arithmetic(
                    k1 as f32, k3 as f32, k2 as f32, k4 as f32, true, bg, fg, None,
                ),
            };
            encode_linear_result(composited, primitive.color_interpolation)
        }
        usvg::filter::Kind::Morphology(ref morph) => {
            let rx = morph.radius_x.value() as f32;
            let ry = morph.radius_y.value() as f32;
            let input = resolve_input(&morph.input, results);
            match morph.operator {
                usvg::filter::MorphologyOperator::Erode => {
                    image_filters::erode((rx, ry), input, None)
                }
                usvg::filter::MorphologyOperator::Dilate => {
                    image_filters::dilate((rx, ry), input, None)
                }
            }
        }
        usvg::filter::Kind::ComponentTransfer(ref ct) => {
            // Build per-channel 256-byte LUTs for accurate transfer functions
            let r_table = build_transfer_lut(&ct.func_r);
            let g_table = build_transfer_lut(&ct.func_g);
            let b_table = build_transfer_lut(&ct.func_b);
            let a_table = build_transfer_lut(&ct.func_a);
            let cf = color_filters::table_argb(
                Some(&a_table),
                Some(&r_table),
                Some(&g_table),
                Some(&b_table),
            )
            .expect("argb table filter");
            let cf = apply_filter_interpolation_space(cf, primitive.color_interpolation);
            let input = resolve_input(&ct.input, results);
            image_filters::color_filter(cf, input, None)
        }
        usvg::filter::Kind::ConvolveMatrix(ref cv) => {
            let kernel: Vec<f32> = cv
                .matrix
                .data()
                .iter()
                .map(|v| (*v / cv.divisor.value()) as f32)
                .collect();
            let tile_mode = match cv.edge_mode {
                usvg::filter::EdgeMode::None => TileMode::Decal,
                usvg::filter::EdgeMode::Duplicate => TileMode::Clamp,
                usvg::filter::EdgeMode::Wrap => TileMode::Repeat,
            };
            let input = decode_to_linear(
                resolve_input(&cv.input, results),
                primitive.color_interpolation,
            );
            let crop = primitive_crop_rect(primitive);
            encode_linear_result(
                image_filters::matrix_convolution(
                    (cv.matrix.columns() as i32, cv.matrix.rows() as i32),
                    &kernel,
                    1.0,
                    cv.bias as f32,
                    (cv.matrix.target_x() as i32, cv.matrix.target_y() as i32),
                    tile_mode,
                    !cv.preserve_alpha,
                    input,
                    crop_or_default(crop),
                ),
                primitive.color_interpolation,
            )
        }
        usvg::filter::Kind::DisplacementMap(ref dm) => {
            // input1 = color source, input2 = displacement map (SVG In/In2)
            let color = resolve_input(&dm.input1, results);
            let displacement = resolve_input(&dm.input2, results);
            // Blink reads displacement values in linearRGB: our pipeline
            // holds sRGB-encoded values, so decode the map back to linear
            // (skipped for color-interpolation-filters="sRGB").
            let displacement = if primitive.color_interpolation == usvg::filter::ColorInterpolation::LinearRGB {
                match displacement {
                    Some(f) => image_filters::color_filter(
                        color_filters::srgb_to_linear_gamma(),
                        f,
                        None,
                    ),
                    None => {
                        // SourceGraphic as map: decode the source itself.
                        let cf = color_filters::srgb_to_linear_gamma();
                        image_filters::color_filter(cf, None::<ImageFilter>, None)
                    }
                }
            } else {
                displacement
            };
            let crop = primitive_crop_rect(primitive);
            // Skia requires a non-null color input; SourceGraphic (None) is
            // passed through an identity color filter instead.
            let color_filter = match color {
                Some(f) => f,
                None => {
                    let identity = [
                        1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0,
                        0.0, 0.0, 0.0, 1.0, 0.0,
                    ];
                    let cf = color_filters::matrix_row_major(&identity, None::<color_filters::Clamp>);
                    image_filters::color_filter(cf, None::<ImageFilter>, None)
                        .expect("identity color filter")
                }
            };
            image_filters::displacement_map(
                (
                    skia_color_channel(dm.x_channel_selector),
                    skia_color_channel(dm.y_channel_selector),
                ),
                dm.scale as f32,
                displacement,
                color_filter,
                crop_or_default(crop),
            )
        }
        usvg::filter::Kind::DiffuseLighting(ref dl) => {
            let lc = lighting_color(
                dl.lighting_color.red,
                dl.lighting_color.green,
                dl.lighting_color.blue,
                primitive.color_interpolation,
            );
            let input = resolve_input(&dl.input, results);
            let alpha_input = input.clone();
            let crop = paint_crop;
            let lit = match lit_kind(&dl.light_source, dl.surface_scale) {
                LitKind::Distant(dir) => image_filters::distant_lit_diffuse(
                    dir,
                    lc,
                    dl.surface_scale as f32,
                    dl.diffuse_constant as f32,
                    input,
                    crop_or_default(crop),
                ),
                LitKind::Point(loc) => image_filters::point_lit_diffuse(
                    loc,
                    lc,
                    dl.surface_scale as f32,
                    dl.diffuse_constant as f32,
                    input,
                    crop_or_default(crop),
                ),
                LitKind::Spot(loc, target, exp, cutoff) => image_filters::spot_lit_diffuse(
                    loc,
                    target,
                    exp,
                    cutoff,
                    lc,
                    dl.surface_scale as f32,
                    dl.diffuse_constant as f32,
                    input,
                    crop_or_default(crop),
                ),
            };
            // Blink lights the alpha surface even where alpha == 0 (flat
            // plane), so the lit result fills the filter region; the
            // save-layer filter-region bounds provide the clip. (An
            // earlier SrcIn alpha mask here was wrong: Chrome tints the
            // region outside the source shape — see 59_filter_lighting.)
            let _ = alpha_input;
            encode_linear_result(lit, primitive.color_interpolation)
        }
        usvg::filter::Kind::SpecularLighting(ref sl) => {
            let lc = lighting_color(
                sl.lighting_color.red,
                sl.lighting_color.green,
                sl.lighting_color.blue,
                primitive.color_interpolation,
            );
            let input = resolve_input(&sl.input, results);
            let alpha_input = input.clone();
            let crop = paint_crop;
            let lit = match lit_kind(&sl.light_source, sl.surface_scale) {
                LitKind::Distant(dir) => image_filters::distant_lit_specular(
                    dir,
                    lc,
                    sl.surface_scale as f32,
                    sl.specular_constant as f32,
                    sl.specular_exponent as f32,
                    input,
                    crop_or_default(crop),
                ),
                LitKind::Point(loc) => image_filters::point_lit_specular(
                    loc,
                    lc,
                    sl.surface_scale as f32,
                    sl.specular_constant as f32,
                    sl.specular_exponent as f32,
                    input,
                    crop_or_default(crop),
                ),
                LitKind::Spot(loc, target, _exp, cutoff) => image_filters::spot_lit_specular(
                    loc,
                    target,
                    sl.specular_exponent as f32,
                    cutoff,
                    lc,
                    sl.surface_scale as f32,
                    sl.specular_constant as f32,
                    sl.specular_exponent as f32,
                    input,
                    crop_or_default(crop),
                ),
            };
            let _ = alpha_input;
            encode_linear_result(lit, primitive.color_interpolation)
        }
        usvg::filter::Kind::Tile(ref tile) => {
            let input = resolve_input(&tile.input, results);
            // The tile pattern is the input primitive's subregion; the tile
            // is repeated across feTile's own subregion, defaulting to the
            // filter region (Blink behavior).
            let src = match &tile.input {
                usvg::filter::Input::Reference(name) => {
                    result_rects.get(name).copied().or(region_bounds)
                }
                _ => region_bounds,
            };
            let dst = primitive_rect(primitive).or(region_bounds);
            match (src, dst) {
                (Some(s), Some(d)) => image_filters::tile(s, d, input),
                _ => input,
            }
        }
        usvg::filter::Kind::Image(ref fe_image) => {
            fe_image_filter(fe_image, primitive, tree, cache, paint_crop)
        }
        usvg::filter::Kind::Turbulence(ref turb) => {
            // Blink delegates feTurbulence to Skia's own Perlin noise
            // shader (SkPerlinNoiseShader, now TurbulencePaintFilter).
            // Use the identical shader so noise values match Chrome
            // exactly, instead of our previous CPU Perlin tile whose
            // values were unrelated to Blink's.
            let mut fx = turb.base_frequency.x.value() as f32;
            let mut fy = turb.base_frequency.y.value() as f32;
            if fx < 0.0 || fy < 0.0 {
                // Blink: negative frequencies are treated as unspecified (0 0).
                fx = 0.0;
                fy = 0.0;
            }
            // Blink caps octaves at 9 (8-bit detectability + 1).
            let octaves = (turb.num_octaves as usize).min(9);
            let tile_size = if turb.stitch_tiles {
                paint_crop.map(|r| skia_safe::ISize::new(r.width(), r.height()))
            } else {
                None
            };
            let shader = match turb.kind {
                usvg::filter::TurbulenceKind::FractalNoise => {
                    Shader::fractal_perlin_noise((fx, fy), octaves, turb.seed as f32, tile_size)
                }
                usvg::filter::TurbulenceKind::Turbulence => {
                    Shader::turbulence_perlin_noise((fx, fy), octaves, turb.seed as f32, tile_size)
                }
            };
            let shader = shader?;
            let natural = image_filters::shader(shader, crop_or_default(paint_crop));
            // The Skia noise shader emits linear values; Blink displays
            // them through the linearRGB -> sRGB conversion. Encode here
            // so downstream linear-space wrappers (feColorMatrix etc.)
            // decode back to the same linear values Blink operates on.
            if primitive.color_interpolation == usvg::filter::ColorInterpolation::LinearRGB {
                match natural {
                    Some(f) => image_filters::color_filter(
                        color_filters::linear_to_srgb_gamma(),
                        f,
                        None,
                    ),
                    None => None,
                }
            } else {
                natural
            }
        }
    }
}

/// feImage: rasterize the referenced image/node into a Skia image and place
/// it with an image filter. Referenced-node content is rendered without
/// SMIL state (animations inside the referenced subtree are not applied).
fn fe_image_filter(
    fe_image: &usvg::filter::Image,
    primitive: &usvg::filter::Primitive,
    tree: &usvg::Tree,
    cache: Option<&TreeRenderCache>,
    paint_crop: Option<skia_safe::IRect>,
) -> Option<ImageFilter> {
    let quality: SamplingOptions = match fe_image.rendering_mode {
        usvg::ImageRendering::OptimizeSpeed => SamplingOptions::from(FilterMode::Linear),
        usvg::ImageRendering::OptimizeQuality => SamplingOptions::from(CubicResampler {
            b: 1.0 / 3.0,
            c: 1.0 / 3.0,
        }),
    };
    let sub = primitive_rect(primitive);
    let crop = paint_crop.map(|r| {
        Rect::from_xywh(r.left as f32, r.top as f32, r.width() as f32, r.height() as f32)
    });

    // Internal element reference: Blink paints the referenced element at
    // its natural local coordinates translated by the primitive
    // subregion origin (SourceToDestinationTransform), clipped to the
    // crop rect — no bounds fitting and preserveAspectRatio does not
    // apply. (Verified against Chrome: an element at (290,100)
    // referenced with subregion x=20 lands at (310,120) and is culled
    // by the subregion crop, rendering nothing.)
    if let usvg::filter::ImageKind::Use(id) = &fe_image.data {
        let node = lookup_defs_node(tree, cache, id)
            .or_else(|| tree.node_by_id(id))?;
        let origin = sub
            .map(|r| (r.left, r.top))
            .or_else(|| crop.map(|r| (r.left, r.top)))
            .unwrap_or((0.0, 0.0));
        let size_rect = sub.or(crop)?;
        let sw = size_rect.width().ceil().max(1.0) as i32;
        let sh = size_rect.height().ceil().max(1.0) as i32;
        let mut surface = skia_safe::surfaces::raster_n32_premul((sw, sh))?;
        surface.canvas().translate((-origin.0, -origin.1));
        render_node(surface.canvas(), &node, tree, None, cache);
        let image = surface.image_snapshot();
        let crop_rect = crop.unwrap_or(size_rect);
        // Blink clips to cull_rect = crop ∩ transformed repaint rect,
        // where the transformed repaint rect is the element bounds
        // shifted by the subregion origin. Content outside that rect
        // (e.g. element at natural coords far from the subregion) is
        // culled entirely.
        let bounds = node_content_bounds(&node, None, cache)?;
        let dest_bounds = Rect::from_xywh(
            bounds.left + origin.0,
            bounds.top + origin.1,
            bounds.width(),
            bounds.height(),
        );
        let vis = Rect::new(
            dest_bounds.left.max(crop_rect.left),
            dest_bounds.top.max(crop_rect.top),
            dest_bounds.right.min(crop_rect.right),
            dest_bounds.bottom.min(crop_rect.bottom),
        );
        if vis.width() <= 0.0 || vis.height() <= 0.0 {
            // Transparent black over the crop (Blink RecordPaintFilter
            // with an empty cull rect).
            return image_filters::shader(
                skia_safe::shaders::color(Color::TRANSPARENT),
                crop_or_default(paint_crop),
            );
        }
        let src = Rect::from_xywh(
            vis.left - origin.0,
            vis.top - origin.1,
            vis.width(),
            vis.height(),
        );
        return image_filters::image(image, Some(&src), Some(&vis), quality);
    }

    // External image (raster or SVG document): preserveAspectRatio fit
    // into the subregion (or filter region when no subregion is given).
    let (image, intrinsic_w, intrinsic_h) = match &fe_image.data {
        usvg::filter::ImageKind::Image(kind) => match kind {
            usvg::ImageKind::PNG(_)
            | usvg::ImageKind::JPEG(_)
            | usvg::ImageKind::GIF(_)
            | usvg::ImageKind::WEBP(_) => {
                let image = decode_raster_image(kind)?;
                let (w, h) = (image.width() as f32, image.height() as f32);
                (image, w, h)
            }
            usvg::ImageKind::SVG(sub_tree) => {
                let size = sub_tree.svg_node().size;
                let (w, h) = (size.width() as f32, size.height() as f32);
                let sw = w.max(1.0) as i32;
                let sh = h.max(1.0) as i32;
                let mut surface = skia_safe::surfaces::raster_n32_premul((sw, sh))?;
                for child in sub_tree.root().children() {
                    render_node(surface.canvas(), &child, sub_tree, None, None);
                }
                (surface.image_snapshot(), w, h)
            }
        },
        usvg::filter::ImageKind::Use(_) => unreachable!("handled above"),
    };
    let fit_dst = match sub.or(crop) {
        Some(rect) => aspect_fit_rect(rect, intrinsic_w, intrinsic_h, &fe_image.aspect),
        None => Rect::from_xywh(0.0, 0.0, intrinsic_w, intrinsic_h),
    };
    image_filters::image(image, None::<&Rect>, Some(&fit_dst), quality)
}


fn apply_filter_interpolation_space(
    cf: skia_safe::ColorFilter,
    interpolation: usvg::filter::ColorInterpolation,
) -> skia_safe::ColorFilter {
    if interpolation == usvg::filter::ColorInterpolation::SRGB {
        return cf;
    }

    // Blink defaults filter primitives to linearRGB unless explicitly set to sRGB.
    // Approximate that by converting to linear, applying transfer, then converting back.
    let to_linear = color_filters::srgb_to_linear_gamma();
    let to_srgb = color_filters::linear_to_srgb_gamma();

    let Some(in_linear) = color_filters::compose(cf.clone(), to_linear) else {
        return cf;
    };
    color_filters::compose(to_srgb, in_linear).unwrap_or(cf)
}

/// Build a 256-entry look-up table for an SVG feComponentTransfer function.
/// Handles Identity, Linear, Table, Discrete, and Gamma per the SVG spec.
fn build_transfer_lut(func: &usvg::filter::TransferFunction) -> [u8; 256] {
    let mut lut = [0u8; 256];
    match func {
        usvg::filter::TransferFunction::Identity => {
            for (i, entry) in lut.iter_mut().enumerate() {
                *entry = i as u8;
            }
        }
        usvg::filter::TransferFunction::Linear { slope, intercept } => {
            for (i, entry) in lut.iter_mut().enumerate() {
                let c = i as f64 / 255.0;
                let val = (*slope * c + *intercept).clamp(0.0, 1.0);
                *entry = (val * 255.0).round() as u8;
            }
        }
        usvg::filter::TransferFunction::Gamma {
            amplitude,
            exponent,
            offset,
        } => {
            // C' = amplitude * C^exponent + offset
            for (i, entry) in lut.iter_mut().enumerate() {
                let c = i as f64 / 255.0;
                let val = (*amplitude * c.powf(*exponent) + *offset).clamp(0.0, 1.0);
                *entry = (val * 255.0).round() as u8;
            }
        }
        usvg::filter::TransferFunction::Table(table) => {
            // SVG table: n+1 values define n segments. Interpolate linearly.
            if table.is_empty() {
                for (i, entry) in lut.iter_mut().enumerate() {
                    *entry = i as u8;
                }
            } else if table.len() == 1 {
                let val = (table[0].clamp(0.0, 1.0) * 255.0).round() as u8;
                lut.fill(val);
            } else {
                let n = table.len() - 1;
                for (i, entry) in lut.iter_mut().enumerate() {
                    let c = i as f64 / 255.0;
                    let k = (c * n as f64).floor() as usize;
                    let k = k.min(n - 1);
                    let frac = c * n as f64 - k as f64;
                    let val = (table[k] + (table[k + 1] - table[k]) * frac).clamp(0.0, 1.0);
                    *entry = (val * 255.0).round() as u8;
                }
            }
        }
        usvg::filter::TransferFunction::Discrete(table) => {
            // SVG discrete: n values define n step regions
            if table.is_empty() {
                for (i, entry) in lut.iter_mut().enumerate() {
                    *entry = i as u8;
                }
            } else {
                let n = table.len();
                for (i, entry) in lut.iter_mut().enumerate() {
                    let c = i as f64 / 255.0;
                    let k = (c * n as f64).floor() as usize;
                    let k = k.min(n - 1);
                    let val = table[k].clamp(0.0, 1.0);
                    *entry = (val * 255.0).round() as u8;
                }
            }
        }
    }
    lut
}

// ──────────────────────────── Clip path support ───────────────────────────

fn apply_clip_path_by_id(
    canvas: &Canvas,
    clip_id: &str,
    group_node: &usvg::Node,
    tree: &usvg::Tree,
    state: Option<&SmilState>,
    cache: Option<&TreeRenderCache>,
) {
    let Some(clip_node) = lookup_defs_node(tree, cache, clip_id) else {
        return;
    };
    let (units, clip_transform) = {
        let clip_ref = clip_node.borrow();
        let usvg::NodeKind::ClipPath(ref clip) = *clip_ref else {
            return;
        };
        (clip.units, clip.transform)
    };
    let mut clip_matrix = usvg_transform_to_matrix(&clip_transform);
    if units == usvg::Units::ObjectBoundingBox {
        // clipPathUnits=objectBoundingBox: the clip path lives in a
        // coordinate system where the clipped element's bbox maps to the
        // unit square (Blink resolves it per-frame).
        let Some(b) = node_content_bounds(group_node, state, cache) else {
            return;
        };
        if b.width() <= 0.0 || b.height() <= 0.0 {
            return;
        }
        let mut bbox_matrix = Matrix::translate((b.left, b.top));
        bbox_matrix.pre_scale((b.width(), b.height()), None);
        clip_matrix = Matrix::concat(&bbox_matrix, &clip_matrix);
    }
    for child in clip_node.children() {
        apply_clip_child(canvas, &child, &clip_matrix);
    }
}

fn apply_clip_child(canvas: &Canvas, child: &usvg::Node, parent_matrix: &Matrix) {
    match *child.borrow() {
        usvg::NodeKind::Path(ref p) => {
            if let Some(skia_path) = convert_path_data(p) {
                let local_matrix = usvg_transform_to_matrix(&p.transform);
                let matrix = Matrix::concat(parent_matrix, &local_matrix);
                let clip_path = if matrix.is_identity() {
                    skia_path
                } else {
                    skia_path.with_transform(&matrix)
                };
                canvas.clip_path(&clip_path, ClipOp::Intersect, true);
            }
        }
        usvg::NodeKind::Group(ref g) => {
            let local_matrix = usvg_transform_to_matrix(&g.transform);
            let next_matrix = Matrix::concat(parent_matrix, &local_matrix);
            for grandchild in child.children() {
                apply_clip_child(canvas, &grandchild, &next_matrix);
            }
        }
        _ => {}
    }
}

// ──────────────────────────── Mask support ────────────────────────────────

/// Apply an SVG mask by ID: render mask content, convert to luminance alpha
fn apply_mask_by_id(
    canvas: &Canvas,
    mask_id: &str,
    group_node: &usvg::Node,
    tree: &usvg::Tree,
    state: Option<&SmilState>,
    cache: Option<&TreeRenderCache>,
) {
    let Some(mask_node) = lookup_defs_node(tree, cache, mask_id) else {
        return;
    };
    let (units, content_units, rect) = {
        let mask_ref = mask_node.borrow();
        let usvg::NodeKind::Mask(ref mask) = *mask_ref else {
            return;
        };
        (mask.units, mask.content_units, mask.rect)
    };

    // maskUnits / maskContentUnits may both be objectBoundingBox, in which
    // case the region and the content coordinate system are relative to the
    // masked element's bounding box (Blink resolves it per-frame).
    let needs_bbox = units == usvg::Units::ObjectBoundingBox
        || content_units == usvg::Units::ObjectBoundingBox;
    let bbox = if needs_bbox {
        match node_content_bounds(group_node, state, cache) {
            Some(b) if b.width() > 0.0 && b.height() > 0.0 => Some(b),
            // No resolvable bbox: the mask would be empty in Blink as well.
            _ => return,
        }
    } else {
        None
    };

    let region = match units {
        usvg::Units::ObjectBoundingBox => match bbox {
            Some(b) => Rect::from_xywh(
                b.left + rect.x() as f32 * b.width(),
                b.top + rect.y() as f32 * b.height(),
                rect.width() as f32 * b.width(),
                rect.height() as f32 * b.height(),
            ),
            None => return,
        },
        usvg::Units::UserSpaceOnUse => Rect::from_xywh(
            rect.x() as f32,
            rect.y() as f32,
            rect.width() as f32,
            rect.height() as f32,
        ),
    };
    if region.width() <= 0.0 || region.height() <= 0.0 {
        return;
    }

    let canvas_size = canvas.base_layer_size();
    let w = canvas_size.width;
    let h = canvas_size.height;

    if let Some(mut mask_surface) = skia_safe::surfaces::raster_n32_premul((w, h)) {
        mask_surface.canvas().clear(Color::TRANSPARENT);

        // Copy current transform to mask surface, then clip to the mask
        // region (Chrome clips mask content to it) and map the content
        // coordinate system.
        let current_matrix = canvas.local_to_device_as_3x3();
        mask_surface.canvas().reset_matrix();
        mask_surface.canvas().concat(&current_matrix);
        mask_surface
            .canvas()
            .clip_rect(region, skia_safe::ClipOp::Intersect, true);
        if content_units == usvg::Units::ObjectBoundingBox {
            if let Some(b) = bbox {
                mask_surface.canvas().translate((b.left, b.top));
                mask_surface.canvas().scale((b.width(), b.height()));
            }
        }

        // Render mask children
        for child in mask_node.children() {
            render_node(mask_surface.canvas(), &child, tree, state, cache);
        }

        let mask_image = mask_surface.image_snapshot();
        let mut mask_paint = Paint::default();
        mask_paint.set_blend_mode(skia_safe::BlendMode::DstIn);
        // The luma filter uses premultiplied RGB, preserving the source alpha.
        mask_paint.set_color_filter(skia_safe::ColorFilter::luma());

        canvas.save();
        canvas.reset_matrix();
        canvas.draw_image(&mask_image, (0, 0), Some(&mask_paint));
        canvas.restore();
    }
}

// ──────────────────────────── Path rendering ──────────────────────────────

fn render_path(
    canvas: &Canvas,
    node: &usvg::Node,
    path: &usvg::Path,
    tree: &usvg::Tree,
    state: Option<&SmilState>,
    cache: Option<&TreeRenderCache>,
) {
    if path.visibility != usvg::Visibility::Visible || is_hidden_by_state(state, &path.id) {
        return;
    }

    canvas.save();
    let transform = effective_transform(state, &path.id, path.transform);
    apply_usvg_transform(canvas, &transform);

    let object_opacity = if opacity_is_handled_by_parent_wrapper(node, state) {
        1.0
    } else {
        lookup_number(state, &path.id, "opacity")
            .unwrap_or(1.0)
            .clamp(0.0, 1.0) as f32
    };
    if object_opacity <= 0.0 {
        canvas.restore();
        return;
    }
    if object_opacity < 1.0 {
        let mut layer_paint = Paint::default();
        layer_paint.set_alpha_f(object_opacity);
        canvas.save_layer(&skia_safe::canvas::SaveLayerRec::default().paint(&layer_paint));
    }

    let skia_path = match shape_path(state, &path.id, path, cache) {
        Some(p) => p,
        None => {
            if object_opacity < 1.0 {
                canvas.restore();
            }
            canvas.restore();
            return;
        }
    };

    // Respect SVG shape-rendering attribute for anti-aliasing
    let antialias = path.rendering_mode.use_shape_antialiasing();

    // Compute bounding box for ObjectBoundingBox gradient units
    let bbox = skia_path.bounds();

    let fill_color_override = lookup_color(state, &path.id, "fill");
    let fill_none = is_none_override(state, &path.id, "fill");
    let fill_opacity = lookup_number(state, &path.id, "fill-opacity");

    let draw_fill = || {
        if fill_none {
            return;
        }
        if let Some(ref fill) = path.fill {
            let mut paint = Paint::default();
            paint.set_anti_alias(antialias);
            paint.set_style(PaintStyle::Fill);
            let effective_fill_opacity = fill_opacity.unwrap_or_else(|| {
                if fill.opacity.value() == 0.0 {
                    1.0
                } else {
                    fill.opacity.value()
                }
            });
            if let Some([r, g, b]) = fill_color_override {
                paint.set_color(Color::from_argb(
                    (effective_fill_opacity.clamp(0.0, 1.0) * 255.0) as u8,
                    r,
                    g,
                    b,
                ));
            } else {
                set_paint_from_usvg(
                    &mut paint,
                    &fill.paint,
                    effective_fill_opacity,
                    tree,
                    bbox,
                    cache,
                );
            }

            if fill.rule == usvg::FillRule::EvenOdd {
                let mut eo_path = skia_path.clone();
                eo_path.set_fill_type(PathFillType::EvenOdd);
                canvas.draw_path(&eo_path, &paint);
            } else {
                canvas.draw_path(&skia_path, &paint);
            }
        } else if let Some([r, g, b]) = fill_color_override {
            let mut paint = Paint::default();
            paint.set_anti_alias(antialias);
            paint.set_style(PaintStyle::Fill);
            paint.set_color(Color::from_argb(
                (fill_opacity.unwrap_or(1.0).clamp(0.0, 1.0) * 255.0) as u8,
                r,
                g,
                b,
            ));
            canvas.draw_path(&skia_path, &paint);
        }
    };

    // SVG2 §5.2: the author's `pathLength` rescales stroke dashes (Blink:
    // `ApplyStrokeStyleToStrokeData(..., PathLengthScaleFactor())`).
    let path_length_scale = path.path_length_scale_factor();

    let stroke_color_override = lookup_color(state, &path.id, "stroke");
    let stroke_none = is_none_override(state, &path.id, "stroke");
    let draw_stroke = || {
        if stroke_none {
            return;
        }
        let stroke_opacity = lookup_number(state, &path.id, "stroke-opacity");
        let dasharray_override = lookup_dasharray(state, &path.id);
        let dasharray_overridden = dasharray_override.is_some();
        let dashoffset_override = lookup_number(state, &path.id, "stroke-dashoffset");

        if let Some(ref stroke) = path.stroke {
            render_stroke(
                canvas,
                &skia_path,
                stroke,
                tree,
                bbox,
                antialias,
                cache,
                stroke_color_override,
                stroke_opacity,
                dasharray_override,
                dasharray_overridden,
                dashoffset_override,
                path_length_scale,
            );
        } else if stroke_color_override.is_some() {
            let stroke = usvg::Stroke::default();
            render_stroke(
                canvas,
                &skia_path,
                &stroke,
                tree,
                bbox,
                antialias,
                cache,
                stroke_color_override,
                stroke_opacity,
                dasharray_override,
                dasharray_overridden,
                dashoffset_override,
                path_length_scale,
            );
        }
    };

    if path.stroke_first {
        draw_stroke();
        draw_fill();
    } else {
        draw_fill();
        draw_stroke();
    }

    if object_opacity < 1.0 {
        canvas.restore();
    }

    canvas.restore();
}

// ──────────────────────── Gradient / Paint resolution ─────────────────────

/// Set paint from usvg Paint — resolves gradients/patterns from defs
/// `bbox` is the path bounding box for ObjectBoundingBox gradient units
fn set_paint_from_usvg(
    paint: &mut Paint,
    usvg_paint: &usvg::Paint,
    opacity: f64,
    tree: &usvg::Tree,
    bbox: &Rect,
    cache: Option<&TreeRenderCache>,
) {
    match usvg_paint {
        usvg::Paint::Color(c) => {
            paint.set_color(Color::from_argb(
                (opacity * 255.0) as u8,
                c.red,
                c.green,
                c.blue,
            ));
        }
        usvg::Paint::Link(ref id) => {
            if let Some(node) = lookup_defs_node(tree, cache, id) {
                match *node.borrow() {
                    usvg::NodeKind::LinearGradient(ref lg) => {
                        if let Some(shader) = create_linear_gradient(lg, bbox) {
                            paint.set_shader(shader);
                            paint.set_alpha_f(opacity as f32);
                        }
                    }
                    usvg::NodeKind::RadialGradient(ref rg) => {
                        if let Some(shader) = create_radial_gradient(rg, bbox) {
                            paint.set_shader(shader);
                            paint.set_alpha_f(opacity as f32);
                        }
                    }
                    usvg::NodeKind::Pattern(ref pattern) => {
                        if let Some(shader) =
                            create_pattern_shader(&node, pattern, tree, bbox, cache)
                        {
                            paint.set_shader(shader);
                            if opacity < 1.0 {
                                paint.set_alpha_f(opacity as f32);
                            }
                        } else {
                            paint.set_color(Color::from_argb(
                                (opacity * 255.0) as u8,
                                128,
                                128,
                                128,
                            ));
                        }
                    }
                    _ => {
                        paint.set_color(Color::from_argb((opacity * 255.0) as u8, 0, 0, 0));
                    }
                }
            } else {
                paint.set_color(Color::from_argb((opacity * 255.0) as u8, 0, 0, 0));
            }
        }
    }
}

/// Create a skia linear gradient Shader from usvg LinearGradient.
/// Handles ObjectBoundingBox coordinate system.
fn create_linear_gradient(lg: &usvg::LinearGradient, bbox: &Rect) -> Option<Shader> {
    let (colors, positions) = collect_gradient_stops(&lg.base.stops);
    let tile_mode = spread_to_tile_mode(lg.base.spread_method);

    // Apply ObjectBoundingBox transform: scale gradient coordinates by element bbox
    let local_matrix = if lg.base.units == usvg::Units::ObjectBoundingBox {
        let mut ts = usvg::Transform::new(
            bbox.width() as f64,
            0.0,
            0.0,
            bbox.height() as f64,
            bbox.left() as f64,
            bbox.top() as f64,
        );
        ts.append(&lg.base.transform);
        usvg_transform_to_matrix(&ts)
    } else {
        usvg_transform_to_matrix(&lg.base.transform)
    };

    let colors4f: Vec<skia_safe::Color4f> = colors.iter().map(|&c| c.into()).collect();
    let gradient = skia_safe::gradient::Gradient::new(
        skia_safe::gradient::Colors::new(
            &colors4f,
            Some(positions.as_slice()),
            tile_mode,
            None::<skia_safe::ColorSpace>,
        ),
        skia_safe::gradient::Interpolation::default(),
    );
    skia_safe::gradient::shaders::linear_gradient(
        (
            Point::new(lg.x1 as f32, lg.y1 as f32),
            Point::new(lg.x2 as f32, lg.y2 as f32),
        ),
        &gradient,
        &local_matrix,
    )
}

/// Create a skia radial gradient Shader from usvg RadialGradient.
/// Always uses two-point conical (focal point support).
fn create_radial_gradient(rg: &usvg::RadialGradient, bbox: &Rect) -> Option<Shader> {
    let (colors, positions) = collect_gradient_stops(&rg.base.stops);
    let tile_mode = spread_to_tile_mode(rg.base.spread_method);

    let local_matrix = if rg.base.units == usvg::Units::ObjectBoundingBox {
        let mut ts = usvg::Transform::new(
            bbox.width() as f64,
            0.0,
            0.0,
            bbox.height() as f64,
            bbox.left() as f64,
            bbox.top() as f64,
        );
        ts.append(&rg.base.transform);
        usvg_transform_to_matrix(&ts)
    } else {
        usvg_transform_to_matrix(&rg.base.transform)
    };

    // SVG radialGradient always uses two-point conical: focal (fx,fy,0) → center (cx,cy,r)
    let colors4f: Vec<skia_safe::Color4f> = colors.iter().map(|&c| c.into()).collect();
    let gradient = skia_safe::gradient::Gradient::new(
        skia_safe::gradient::Colors::new(
            &colors4f,
            Some(positions.as_slice()),
            tile_mode,
            None::<skia_safe::ColorSpace>,
        ),
        skia_safe::gradient::Interpolation::default(),
    );
    skia_safe::gradient::shaders::two_point_conical_gradient(
        (Point::new(rg.fx as f32, rg.fy as f32), 0.0),
        (Point::new(rg.cx as f32, rg.cy as f32), rg.r.value() as f32),
        &gradient,
        &local_matrix,
    )
}

/// Collect gradient stops into (colors, positions) vectors
fn collect_gradient_stops(stops: &[usvg::Stop]) -> (Vec<Color>, Vec<f32>) {
    let colors: Vec<Color> = stops
        .iter()
        .map(|s| {
            Color::from_argb(
                (s.opacity.value() * 255.0) as u8,
                s.color.red,
                s.color.green,
                s.color.blue,
            )
        })
        .collect();

    let positions: Vec<f32> = stops.iter().map(|s| s.offset.value() as f32).collect();

    (colors, positions)
}

fn spread_to_tile_mode(spread: usvg::SpreadMethod) -> TileMode {
    match spread {
        usvg::SpreadMethod::Pad => TileMode::Clamp,
        usvg::SpreadMethod::Reflect => TileMode::Mirror,
        usvg::SpreadMethod::Repeat => TileMode::Repeat,
    }
}

/// Render a pattern's content to a subsurface and create a tiled image shader.
/// Based on resvg-old's `prepare_pattern` approach.
fn create_pattern_shader(
    pattern_node: &usvg::Node,
    pattern: &usvg::Pattern,
    tree: &usvg::Tree,
    bbox: &Rect,
    cache: Option<&TreeRenderCache>,
) -> Option<Shader> {
    // Resolve pattern rect (ObjectBoundingBox scales by element bbox)
    let r = if pattern.units == usvg::Units::ObjectBoundingBox {
        let x = pattern.rect.x() * bbox.width() as f64 + bbox.left() as f64;
        let y = pattern.rect.y() * bbox.height() as f64 + bbox.top() as f64;
        let w = pattern.rect.width() * bbox.width() as f64;
        let h = pattern.rect.height() * bbox.height() as f64;
        (x, y, w, h)
    } else {
        (
            pattern.rect.x(),
            pattern.rect.y(),
            pattern.rect.width(),
            pattern.rect.height(),
        )
    };

    // Rasterize the tile at an integer pixel size. Fractional tile sizes
    // (e.g. 37.5px) are supersampled and rescaled by the shader's local
    // matrix so the repeat period stays exact instead of drifting across
    // the shape the way a truncated tile does (Chrome tiles in device
    // space at the true period).
    let w0 = r.2.max(0.01);
    let h0 = r.3.max(0.01);
    let fractional = (w0 - w0.round()).abs() > 0.001 || (h0 - h0.round()).abs() > 0.001;
    let ss: f64 = if fractional && w0 * h0 <= 300_000.0 { 4.0 } else { 1.0 };
    let pw = ((w0 * ss).ceil() as i32).max(1);
    let ph = ((h0 * ss).ceil() as i32).max(1);

    // Create a subsurface for the pattern tile
    let mut pat_surface = skia_safe::surfaces::raster_n32_premul((pw, ph))?;
    pat_surface.canvas().clear(Color::TRANSPARENT);
    if ss != 1.0 {
        pat_surface.canvas().scale((ss as f32, ss as f32));
    }

    // Apply viewBox transform if specified
    if let Some(vbox) = pattern.view_box {
        let sx = r.2 / vbox.rect.width();
        let sy = r.3 / vbox.rect.height();
        pat_surface.canvas().scale((sx as f32, sy as f32));
        pat_surface
            .canvas()
            .translate((-vbox.rect.x() as f32, -vbox.rect.y() as f32));
    } else if pattern.content_units == usvg::Units::ObjectBoundingBox {
        pat_surface
            .canvas()
            .scale((bbox.width(), bbox.height()));
    }

    // Render pattern children
    for child in pattern_node.children() {
        render_node(pat_surface.canvas(), &child, tree, None, cache);
    }

    // Build a local matrix: translate to pattern origin + apply pattern transform
    let ts = pattern.transform;
    let offset_ts = usvg::Transform::new(1.0, 0.0, 0.0, 1.0, r.0, r.1);
    let mut combined = offset_ts;
    combined.append(&ts);

    let mut local_matrix = usvg_transform_to_matrix(&combined);
    // Map tile pixels back to their exact user-space footprint so the
    // repeat period matches the authored width/height exactly.
    if ss != 1.0 {
        local_matrix.pre_scale(
            ((w0 / pw as f64) as f32, (h0 / ph as f64) as f32),
            None,
        );
    }

    // Create tiled shader from the pattern surface image
    let image = pat_surface.image_snapshot();
    let sampling = if ss != 1.0 {
        SamplingOptions::from(FilterMode::Linear)
    } else {
        SamplingOptions::default()
    };
    image.to_shader((TileMode::Repeat, TileMode::Repeat), sampling, &local_matrix)
}

// ──────────────────────────── Stroke rendering ───────────────────────────

#[allow(clippy::too_many_arguments)] // paint-building helper; params are stroke + override set
fn render_stroke(
    canvas: &Canvas,
    skia_path: &SkiaPath,
    stroke: &usvg::Stroke,
    tree: &usvg::Tree,
    bbox: &Rect,
    antialias: bool,
    cache: Option<&TreeRenderCache>,
    color_override: Option<[u8; 3]>,
    opacity_override: Option<f64>,
    dasharray_override: Option<&[f64]>,
    dasharray_overridden: bool,
    dashoffset_override: Option<f64>,
    path_length_scale: f64,
) {
    let mut paint = Paint::default();
    paint.set_anti_alias(antialias);
    paint.set_style(PaintStyle::Stroke);
    paint.set_stroke_width(stroke.width.value() as f32);

    paint.set_stroke_cap(match stroke.linecap {
        usvg::LineCap::Butt => paint::Cap::Butt,
        usvg::LineCap::Round => paint::Cap::Round,
        usvg::LineCap::Square => paint::Cap::Square,
    });

    paint.set_stroke_join(match stroke.linejoin {
        usvg::LineJoin::Miter => paint::Join::Miter,
        usvg::LineJoin::Round => paint::Join::Round,
        usvg::LineJoin::Bevel => paint::Join::Bevel,
    });

    paint.set_stroke_miter(stroke.miterlimit.value() as f32);

    let dash = if dasharray_overridden {
        dasharray_override
    } else {
        stroke.dasharray.as_deref()
    };
    let dashoffset = dashoffset_override.unwrap_or(stroke.dashoffset as f64) as f32;

    // SVG2 §5.2, as Blink does it: an author `pathLength` rescales dashes only
    // (`ApplyStrokeStyleToStrokeData(..., PathLengthScaleFactor())`). Without
    // this, `pathLength="100" stroke-dasharray="100 100"` — one dash covering
    // the whole path — is read as literal user units and renders as a dotted
    // line.
    let scale_dash = |v: f64| (v * path_length_scale) as f32;
    if let Some(dash) = dash {
        // A zero or infinite scale means "no visible dash" (author length 0),
        // which matches Blink's clamped behaviour for that degenerate case.
        if !path_length_scale.is_finite() {
            paint.set_style(PaintStyle::Stroke);
        } else {
            let intervals: Vec<f32> = dash.iter().map(|d| scale_dash(*d)).collect();
            if !intervals.is_empty() {
                if let Some(effect) = skia_safe::PathEffect::dash(&intervals, scale_dash(dashoffset as f64)) {
                    paint.set_path_effect(effect);
                }
            }
        }
    }

    let effective_opacity = opacity_override.unwrap_or_else(|| {
        if stroke.opacity.value() == 0.0 {
            1.0
        } else {
            stroke.opacity.value()
        }
    });
    if let Some([r, g, b]) = color_override {
        paint.set_color(Color::from_argb(
            (effective_opacity.clamp(0.0, 1.0) * 255.0) as u8,
            r,
            g,
            b,
        ));
    } else {
        set_paint_from_usvg(
            &mut paint,
            &stroke.paint,
            effective_opacity,
            tree,
            bbox,
            cache,
        );
    }
    canvas.draw_path(skia_path, &paint);
}

// ──────────────────────────── Path conversion ────────────────────────────

/// Resolve the path to draw for `path`, honoring animated `d`/`points` and
/// baking any animated *size* (width/height/r) into the geometry.
///
/// Size animations are re-laid out by Blink; scaling the canvas instead would
/// also scale pattern tiles and stroke widths, so those transforms live in
/// `SmilState::geometry_transforms` and are applied to the outline here.
fn shape_path(
    state: Option<&SmilState>,
    id: &str,
    path: &usvg::Path,
    cache: Option<&TreeRenderCache>,
) -> Option<SkiaPath> {
    let override_path = animated_path_override(state, id, cache)
        .or_else(|| points_override_path(state, id, path, cache));
    let from_base = override_path.is_none();
    let base = override_path
        .or_else(|| convert_path_data_cached(path, cache))?;
    match state.and_then(|s| s.geometry_transforms.get(id)) {
        Some(ts) if *ts != usvg::Transform::default() => {
            // Blink re-lays the rect out when its size animates: corner
            // radii keep their authored values (clamped to half the new
            // size), they do not stretch with the scale. Rebuilding the
            // rounded rect reproduces that; everything else (circles,
            // ellipses, morphs) keeps the plain outline transform.
            if from_base {
                if let Some(rebuilt) = rounded_rect_rebuild(path, ts) {
                    return Some(rebuilt);
                }
            }
            Some(base.make_transform(&usvg_transform_to_matrix(ts)))
        }
        _ => Some(base),
    }
}

/// Extract `(x, y, w, h, rx, ry)` if `segments` are exactly usvg's rounded
/// rect outline (move/line/cubic×4/close), else `None`.
fn rounded_rect_params(
    segments: &[usvg::PathSegment],
) -> Option<(f64, f64, f64, f64, f64, f64)> {
    let mut bounds = (f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY);
    let mut eat = |x: f64, y: f64| {
        bounds.0 = bounds.0.min(x);
        bounds.1 = bounds.1.min(y);
        bounds.2 = bounds.2.max(x);
        bounds.3 = bounds.3.max(y);
    };
    for seg in segments {
        match *seg {
            usvg::PathSegment::MoveTo { x, y } | usvg::PathSegment::LineTo { x, y } => eat(x, y),
            usvg::PathSegment::CurveTo { x1, y1, x2, y2, x, y } => {
                eat(x1, y1);
                eat(x2, y2);
                eat(x, y);
            }
            usvg::PathSegment::ClosePath => {}
        }
    }
    let (left, top, right, bottom) = bounds;
    let (w, h) = (right - left, bottom - top);
    if !(w > 0.0 && h > 0.0) {
        return None;
    }
    let eps = 1e-3 * w.max(h).max(1.0);
    let near = |a: f64, b: f64| (a - b).abs() <= eps;

    let mut i = 0usize;
    let take_move = |i: &mut usize| -> Option<(f64, f64)> {
        match segments.get(*i) {
            Some(usvg::PathSegment::MoveTo { x, y }) => {
                *i += 1;
                Some((*x, *y))
            }
            _ => None,
        }
    };
    let take_line = |i: &mut usize| -> Option<(f64, f64)> {
        match segments.get(*i) {
            Some(usvg::PathSegment::LineTo { x, y }) => {
                *i += 1;
                Some((*x, *y))
            }
            _ => None,
        }
    };
    let take_curves_end = |i: &mut usize| -> Option<(f64, f64)> {
        let mut end = None;
        while let Some(usvg::PathSegment::CurveTo { x, y, .. }) = segments.get(*i) {
            end = Some((*x, *y));
            *i += 1;
        }
        end
    };

    let (mx, my) = take_move(&mut i)?;
    if !near(my, top) {
        return None;
    }
    let rx = mx - left;
    if rx <= eps {
        return None;
    }
    let l1 = take_line(&mut i)?;
    if !near(l1.0, right - rx) || !near(l1.1, top) {
        return None;
    }
    let a1 = take_curves_end(&mut i)?;
    let ry = a1.1 - top;
    if ry <= eps || !near(a1.0, right) {
        return None;
    }
    let l2 = take_line(&mut i)?;
    if !near(l2.0, right) || !near(l2.1, bottom - ry) {
        return None;
    }
    let a2 = take_curves_end(&mut i)?;
    if !near(a2.0, right - rx) || !near(a2.1, bottom) {
        return None;
    }
    let l3 = take_line(&mut i)?;
    if !near(l3.0, left + rx) || !near(l3.1, bottom) {
        return None;
    }
    let a3 = take_curves_end(&mut i)?;
    if !near(a3.0, left) || !near(a3.1, bottom - ry) {
        return None;
    }
    let l4 = take_line(&mut i)?;
    if !near(l4.0, left) || !near(l4.1, top + ry) {
        return None;
    }
    let a4 = take_curves_end(&mut i)?;
    if !near(a4.0, mx) || !near(a4.1, my) {
        return None;
    }
    match segments.get(i) {
        Some(usvg::PathSegment::ClosePath) if i + 1 == segments.len() => {}
        _ => return None,
    }
    Some((left, top, w, h, rx, ry))
}

/// Rebuild a rounded rect under an axis-aligned geometry scale with
/// authored radii clamped to the new half-size (Blink re-layout).
fn rounded_rect_rebuild(path: &usvg::Path, ts: &usvg::Transform) -> Option<SkiaPath> {
    if ts.b.abs() > 1e-12 || ts.c.abs() > 1e-12 || ts.a <= 0.0 || ts.d <= 0.0 {
        return None;
    }
    let (x, y, w, h, rx, ry) = rounded_rect_params(&path.data.0)?;
    let nx = ts.a * x + ts.e;
    let ny = ts.d * y + ts.f;
    let nw = w * ts.a;
    let nh = h * ts.d;
    if !(nw > 0.0 && nh > 0.0) {
        return None;
    }
    let nrx = rx.min(nw / 2.0);
    let nry = ry.min(nh / 2.0);
    // Cubic approximation of the quarter-ellipse corners (same kappa
    // usvg's arc conversion uses for 90-degree arcs).
    const KAPPA: f64 = 0.552_284_749_830_793_6;
    let mut b = PathBuilder::new();
    let pt = |x: f64, y: f64| (x as f32, y as f32);
    b.move_to(pt(nx + nrx, ny));
    b.line_to(pt(nx + nw - nrx, ny));
    b.cubic_to(
        pt(nx + nw - nrx + KAPPA * nrx, ny),
        pt(nx + nw, ny + nry - KAPPA * nry),
        pt(nx + nw, ny + nry),
    );
    b.line_to(pt(nx + nw, ny + nh - nry));
    b.cubic_to(
        pt(nx + nw, ny + nh - nry + KAPPA * nry),
        pt(nx + nw - nrx + KAPPA * nrx, ny + nh),
        pt(nx + nw - nrx, ny + nh),
    );
    b.line_to(pt(nx + nrx, ny + nh));
    b.cubic_to(
        pt(nx + nrx - KAPPA * nrx, ny + nh),
        pt(nx, ny + nh - nry + KAPPA * nry),
        pt(nx, ny + nh - nry),
    );
    b.line_to(pt(nx, ny + nry));
    b.cubic_to(
        pt(nx, ny + nry - KAPPA * nry),
        pt(nx + nrx - KAPPA * nrx, ny),
        pt(nx + nrx, ny),
    );
    b.close();
    Some(SkiaPath::from(b))
}

fn convert_path_data_cached(
    path: &usvg::Path,
    cache: Option<&TreeRenderCache>,
) -> Option<SkiaPath> {
    let Some(cache) = cache else {
        return convert_path_data(path);
    };
    let key = std::rc::Rc::as_ptr(&path.data) as usize;
    if let Some(hit) = cache.path_cache.borrow().get(&key) {
        return hit.clone();
    }
    let converted = convert_path_data(path);
    cache
        .path_cache
        .borrow_mut()
        .insert(key, converted.clone());
    converted
}

fn convert_path_data(path: &usvg::Path) -> Option<SkiaPath> {
    let segments = &path.data.0;
    if segments.is_empty() {
        return None;
    }

    let mut skia_path = PathBuilder::new();
    for seg in segments.iter() {
        match *seg {
            usvg::PathSegment::MoveTo { x, y } => {
                skia_path.move_to((x as f32, y as f32));
            }
            usvg::PathSegment::LineTo { x, y } => {
                skia_path.line_to((x as f32, y as f32));
            }
            usvg::PathSegment::CurveTo {
                x1,
                y1,
                x2,
                y2,
                x,
                y,
            } => {
                skia_path.cubic_to(
                    (x1 as f32, y1 as f32),
                    (x2 as f32, y2 as f32),
                    (x as f32, y as f32),
                );
            }
            usvg::PathSegment::ClosePath => {
                skia_path.close();
            }
        }
    }

    Some(SkiaPath::from(skia_path))
}

fn fnv1a_str(s: &str, extra: bool) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h ^ (extra as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15)
}

fn animated_path_override(
    state: Option<&SmilState>,
    id: &str,
    cache: Option<&TreeRenderCache>,
) -> Option<SkiaPath> {
    let d = lookup_string_attr(state, id, "d")?;
    if let Some(cache) = cache {
        let key = fnv1a_str(d, false);
        if let Some((stored, hit)) = cache.morph_cache.borrow().get(&key) {
            if stored == d {
                return hit.clone();
            }
        }
        let converted = crate::utils::parse_svg_path(d)
            .ok()
            .and_then(|els| convert_kurbo_path(&els));
        cache
            .morph_cache
            .borrow_mut()
            .insert(key, (d.to_string(), converted.clone()));
        return converted;
    }
    let path_els = crate::utils::parse_svg_path(d).ok()?;
    convert_kurbo_path(&path_els)
}

fn convert_kurbo_path(path_els: &[kurbo::PathEl]) -> Option<SkiaPath> {
    if path_els.is_empty() {
        return None;
    }

    let mut skia_path = PathBuilder::new();
    for el in path_els {
        match *el {
            kurbo::PathEl::MoveTo(p) => {
                skia_path.move_to((p.x as f32, p.y as f32));
            }
            kurbo::PathEl::LineTo(p) => {
                skia_path.line_to((p.x as f32, p.y as f32));
            }
            kurbo::PathEl::QuadTo(c, p) => {
                skia_path.quad_to((c.x as f32, c.y as f32), (p.x as f32, p.y as f32));
            }
            kurbo::PathEl::CurveTo(c1, c2, p) => {
                skia_path.cubic_to(
                    (c1.x as f32, c1.y as f32),
                    (c2.x as f32, c2.y as f32),
                    (p.x as f32, p.y as f32),
                );
            }
            kurbo::PathEl::ClosePath => {
                skia_path.close();
            }
        }
    }

    Some(SkiaPath::from(skia_path))
}

fn points_override_path(
    state: Option<&SmilState>,
    id: &str,
    path: &usvg::Path,
    cache: Option<&TreeRenderCache>,
) -> Option<SkiaPath> {
    let points = lookup_string_attr(state, id, "points")?;
    let is_closed = path
        .data
        .0
        .iter()
        .any(|seg| matches!(seg, usvg::PathSegment::ClosePath));
    if let Some(cache) = cache {
        let key = fnv1a_str(points, is_closed);
        if let Some((stored, closed, hit)) = cache.points_cache.borrow().get(&key) {
            if stored == points && *closed == is_closed {
                return hit.clone();
            }
        }
        let converted = parse_points_path(points, is_closed);
        cache
            .points_cache
            .borrow_mut()
            .insert(key, (points.to_string(), is_closed, converted.clone()));
        return converted;
    }
    parse_points_path(points, is_closed)
}

fn parse_points_path(points: &str, is_closed: bool) -> Option<SkiaPath> {
    let nums: Vec<f64> = points
        .replace(',', " ")
        .split_whitespace()
        .filter_map(|part| part.parse::<f64>().ok())
        .collect();

    if nums.len() < 2 {
        return None;
    }

    let mut skia_path = PathBuilder::new();
    // `as_chunks` (Rust 1.88+) also keeps newer clippy's
    // `chunks_exact_to_as_chunks` lint quiet.
    let (pairs, _) = nums.as_chunks::<2>();
    let mut iter = pairs.iter();
    let first = iter.next()?;
    skia_path.move_to((first[0] as f32, first[1] as f32));

    for pair in iter {
        skia_path.line_to((pair[0] as f32, pair[1] as f32));
    }

    if is_closed {
        skia_path.close();
    }

    Some(SkiaPath::from(skia_path))
}

// ──────────────────────────── Image rendering ────────────────────────────


/// Decode an embedded WebP image with the pure-Rust decoder (the prebuilt
/// skia binary lacks the libwebp decode feature).
fn decode_webp_image(data: &[u8]) -> Option<skia_safe::Image> {
    let cursor = std::io::Cursor::new(data);
    let mut decoder = image_webp::WebPDecoder::new(cursor).ok()?;
    let (w, h) = decoder.dimensions();
    if w == 0 || h == 0 {
        return None;
    }
    let has_alpha = decoder.has_alpha();
    let buf_len = decoder.output_buffer_size()?;
    let mut buf = vec![0u8; buf_len];
    decoder.read_image(&mut buf).ok()?;
    let mut rgba = Vec::with_capacity(w as usize * h as usize * 4);
    if has_alpha {
        // WebP outputs straight (unpremultiplied) RGBA; Skia premul images
        // require premultiplied channels.
        for px in buf.chunks_exact(4) {
            let a = px[3] as u32;
            rgba.push(((px[0] as u32 * a + 127) / 255) as u8);
            rgba.push(((px[1] as u32 * a + 127) / 255) as u8);
            rgba.push(((px[2] as u32 * a + 127) / 255) as u8);
            rgba.push(px[3]);
        }
    } else {
        for px in buf.chunks_exact(3) {
            rgba.extend_from_slice(&[px[0], px[1], px[2], 255]);
        }
    }
    let info = ImageInfo::new(
        (w as i32, h as i32),
        ColorType::RGBA8888,
        skia_safe::AlphaType::Premul,
        None,
    );
    skia_safe::images::raster_from_data(
        &info,
        skia_safe::Data::new_copy(&rgba),
        w as usize * 4,
    )
}

fn decode_raster_image(kind: &usvg::ImageKind) -> Option<skia_safe::Image> {
    match kind {
        usvg::ImageKind::WEBP(data) => decode_webp_image(data),
        usvg::ImageKind::PNG(data)
        | usvg::ImageKind::JPEG(data)
        | usvg::ImageKind::GIF(data) => {
            let sk_data = skia_safe::Data::new_copy(data);
            skia_safe::Image::from_encoded(sk_data)
        }
        usvg::ImageKind::SVG(_) => None,
    }
}

fn render_image(
    canvas: &Canvas,
    node: &usvg::Node,
    img: &usvg::Image,
    _tree: &usvg::Tree,
    state: Option<&SmilState>,
    _cache: Option<&TreeRenderCache>,
) {
    if img.visibility != usvg::Visibility::Visible || is_hidden_by_state(state, &img.id) {
        return;
    }

    canvas.save();
    let transform = effective_transform(state, &img.id, img.transform);
    apply_usvg_transform(canvas, &transform);

    let object_opacity = if opacity_is_handled_by_parent_wrapper(node, state) {
        1.0
    } else {
        lookup_number(state, &img.id, "opacity")
            .unwrap_or(1.0)
            .clamp(0.0, 1.0) as f32
    };
    if object_opacity <= 0.0 {
        canvas.restore();
        return;
    }
    if object_opacity < 1.0 {
        let mut layer_paint = Paint::default();
        layer_paint.set_alpha_f(object_opacity);
        canvas.save_layer(&skia_safe::canvas::SaveLayerRec::default().paint(&layer_paint));
    }

    let vb = &img.view_box;
    let viewport = Rect::from_xywh(
        vb.rect.x() as f32,
        vb.rect.y() as f32,
        vb.rect.width() as f32,
        vb.rect.height() as f32,
    );

    // Chrome honors preserveAspectRatio for <image> (meet letterboxes,
    // slice crops). Draw into the fitted rect, clipped to the viewport.
    let sampling = match img.rendering_mode {
        usvg::ImageRendering::OptimizeSpeed => SamplingOptions::from(FilterMode::Nearest),
        usvg::ImageRendering::OptimizeQuality => SamplingOptions::from(FilterMode::Linear),
    };

    match &img.kind {
        usvg::ImageKind::PNG(_)
        | usvg::ImageKind::JPEG(_)
        | usvg::ImageKind::GIF(_)
        | usvg::ImageKind::WEBP(_) => {
            if let Some(image) = decode_raster_image(&img.kind) {
                let dst = aspect_fit_rect(
                    viewport,
                    image.width() as f32,
                    image.height() as f32,
                    &vb.aspect,
                );
                canvas.save();
                canvas.clip_rect(viewport, ClipOp::Intersect, true);
                canvas.draw_image_rect_with_sampling_options(
                    &image,
                    None,
                    dst,
                    sampling,
                    &Paint::default(),
                );
                canvas.restore();
            }
        }
        usvg::ImageKind::SVG(sub_tree) => {
            let sub_size = sub_tree.svg_node().size;
            let (sw, sh) = (sub_size.width() as f32, sub_size.height() as f32);
            let dst = aspect_fit_rect(viewport, sw, sh, &vb.aspect);
            canvas.save();
            canvas.clip_rect(viewport, ClipOp::Intersect, true);
            let sx = dst.width() / sw.max(0.001);
            let sy = dst.height() / sh.max(0.001);
            canvas.translate((dst.left, dst.top));
            canvas.scale((sx, sy));
            for child in sub_tree.root().children() {
                render_node(canvas, &child, sub_tree, None, None);
            }
            canvas.restore();
        }
    }

    if object_opacity < 1.0 {
        canvas.restore();
    }
    canvas.restore();
}

// ─────────────────────────── Transform helpers ───────────────────────────

fn apply_usvg_transform(canvas: &Canvas, ts: &usvg::Transform) {
    if ts.is_default() {
        return;
    }
    canvas.concat(&usvg_transform_to_matrix(ts));
}

fn usvg_transform_to_matrix(ts: &usvg::Transform) -> Matrix {
    Matrix::new_all(
        ts.a as f32,
        ts.c as f32,
        ts.e as f32,
        ts.b as f32,
        ts.d as f32,
        ts.f as f32,
        0.0,
        0.0,
        1.0,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_webp_decodes_with_alpha() {
        use base64::Engine;
        let mut bytes = Vec::new();
        image_webp::WebPEncoder::new(&mut bytes)
            .encode(&[240, 100, 20, 128], 1, 1, image_webp::ColorType::Rgba8)
            .unwrap();
        // An omitted MIME type exercises usvg's byte signature detection.
        let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
        let svg = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="1" height="1">
            <image width="1" height="1" xlink:href="data:;base64,{encoded}"/>
            </svg>"#
        );
        let options = usvg::Options::default();
        let tree = usvg::Tree::from_str(&svg, &options.to_ref()).unwrap();
        let pixels = render_tree_to_pixels_bg(&tree, 1, 1, Color::TRANSPARENT).unwrap();
        assert_eq!(pixels[3], 128);
        assert!(pixels[0] >= 120 && pixels[0] > pixels[1] && pixels[1] > pixels[2]);
    }

    #[test]
    fn gradient_fill_opacity_applies_once() {
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="4" height="2">
          <defs><linearGradient id="g"><stop stop-color="red"/><stop offset="1" stop-color="red"/></linearGradient></defs>
          <rect width="2" height="2" fill="url(#g)" fill-opacity=".5"/>
          <rect x="2" width="2" height="2" fill="red" fill-opacity=".5"/>
        </svg>"##;
        let options = usvg::Options::default();
        let tree = usvg::Tree::from_str(svg, &options.to_ref()).unwrap();
        let pixels = render_tree_to_pixels_bg(&tree, 4, 2, Color::TRANSPARENT).unwrap();
        assert!((127..=128).contains(&pixels[3]));
        assert!(pixels[3].abs_diff(pixels[11]) <= 1);
    }

    #[test]
    fn luminance_mask_respects_source_alpha() {
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="4">
          <defs><mask id="m"><rect width="8" height="4" fill="white" opacity=".5"/></mask></defs>
          <rect width="8" height="4" fill="red" mask="url(#m)"/>
        </svg>"##;
        let options = usvg::Options::default();
        let tree = usvg::Tree::from_str(svg, &options.to_ref()).unwrap();
        let pixels = render_tree_to_pixels_bg(&tree, 8, 4, Color::TRANSPARENT).unwrap();
        assert!((127..=128).contains(&pixels[(2 * 8 + 4) * 4 + 3]));
    }

    #[test]
    fn inherited_stroke_first_paints_fill_over_stroke() {
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="12" height="12">
          <g style="paint-order: stroke fill">
            <rect x="3" y="3" width="6" height="6" fill="red" stroke="blue" stroke-width="4"/>
          </g>
        </svg>"#;
        let options = usvg::Options::default();
        let tree = usvg::Tree::from_str(svg, &options.to_ref()).unwrap();
        let pixels = render_tree_to_pixels(&tree, 12, 12).unwrap();
        assert_eq!(&pixels[(6 * 12 + 3) * 4..][..4], &[255, 0, 0, 255]);
        assert_eq!(&pixels[(6 * 12 + 2) * 4..][..4], &[0, 0, 255, 255]);
    }

    #[test]
    fn animated_css_blur_matches_retained_and_xml_rendering() {
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="20" height="20">
          <style>
            #g { animation: soft 2s linear }
            @keyframes soft { from { filter: blur(0px) } to { filter: blur(4px) } }
          </style>
          <g id="g"><rect x="6" y="6" width="8" height="8"/></g>
        </svg>"#;
        let state = crate::SmilTimeline::parse(svg).unwrap().get_state(1000.0);
        let options = usvg::Options {
            keep_named_groups: true,
            ..Default::default()
        };
        let tree = usvg::Tree::from_str(svg, &options.to_ref()).unwrap();
        let retained = render_tree_to_pixels_with_state(&tree, 20, 20, &state).unwrap();
        let xml = crate::xml_mutator::apply_state_to_svg(svg, &state);
        let tree = usvg::Tree::from_str(&xml, &options.to_ref()).unwrap();
        let reparsed = render_tree_to_pixels(&tree, 20, 20).unwrap();
        assert_eq!(retained, reparsed);
        assert!(retained[(10 * 20 + 5) * 4] < 245, "blur extends beyond the rect");
    }

    #[test]
    fn parse_points_path_builds_closed_shape() {
        let path = parse_points_path("10,10 90,10 50,90", true).expect("points path");
        let bounds = path.bounds();
        assert_eq!(bounds.left(), 10.0);
        assert_eq!(bounds.top(), 10.0);
        assert_eq!(bounds.right(), 90.0);
        assert_eq!(bounds.bottom(), 90.0);
    }

    #[test]
    fn parse_points_path_builds_open_shape() {
        let path = parse_points_path("10,10 50,50 90,10", false).expect("points path");
        let bounds = path.bounds();
        assert_eq!(bounds.left(), 10.0);
        assert_eq!(bounds.top(), 10.0);
        assert_eq!(bounds.right(), 90.0);
        assert_eq!(bounds.bottom(), 50.0);
    }

    #[test]
    fn convert_kurbo_path_handles_quadratic_segments() {
        let path_els = crate::utils::parse_svg_path("M0,0 Q50,100 100,0").expect("svg path");
        let path = convert_kurbo_path(&path_els).expect("skia path");
        let bounds = path.bounds();
        assert_eq!(bounds.left(), 0.0);
        assert_eq!(bounds.right(), 100.0);
        assert!(bounds.bottom() > 0.0);
    }

    #[test]
    fn convert_kurbo_path_handles_closed_cubic_segments() {
        let path_els =
            crate::utils::parse_svg_path("M10,10 C20,40 80,40 90,10 Z").expect("svg path");
        let path = convert_kurbo_path(&path_els).expect("skia path");
        let bounds = path.bounds();
        assert_eq!(bounds.left(), 10.0);
        assert_eq!(bounds.right(), 90.0);
        assert_eq!(bounds.top(), 10.0);
    }

    #[test]
    fn rounded_rect_rebuild_keeps_authored_radius() {
        // Rect 25x30 rx=12 with width scaled x2 about its left edge:
        // Blink re-lays out, so rx stays 12 (not stretched to 24).
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100">
          <rect id="r" x="10" y="35" width="25" height="30" rx="12" fill="#000000"/>
        </svg>"##;
        let opt = usvg::Options {
            keep_named_groups: true,
            ..Default::default()
        };
        let tree = usvg::Tree::from_str(svg, &opt.to_ref()).unwrap();
        let path_node = tree
            .root()
            .descendants()
            .find_map(|n| match &*n.borrow() {
                usvg::NodeKind::Path(p) if p.id == "r" => Some(p.clone()),
                _ => None,
            })
            .expect("rect path with id r");
        let params = rounded_rect_params(&path_node.data.0).expect("rounded rect detected");
        assert!(
            (params.0 - 10.0).abs() < 1e-6
                && (params.1 - 35.0).abs() < 1e-6
                && (params.2 - 25.0).abs() < 1e-6
                && (params.3 - 30.0).abs() < 1e-6
                && (params.4 - 12.0).abs() < 1e-6
                && (params.5 - 12.0).abs() < 1e-6,
            "unexpected rect params {params:?}"
        );

        let mut state = SmilState::default();
        state.geometry_transforms.insert(
            "r".to_string(),
            usvg::Transform::new(2.0, 0.0, 0.0, 1.0, -10.0, 0.0),
        );
        let cache = TreeRenderCache::build(&tree);
        let pixels =
            render_tree_to_pixels_with_state_cached(&tree, 100, 100, &state, Some(&cache))
                .unwrap();
        let px = |x: u32, y: u32| pixels[((y * 100 + x) * 4) as usize];
        // Top edge at (30,35): inside with authored rx=12 (straight edge
        // starts at x=22), outside with stretched rx=24 (arc starts x=34).
        assert!(px(30, 35) < 128, "top-edge pixel should be filled (authored rx kept)");
        // Right edge now at x=60.
        assert!(px(59, 50) < 128, "right part should be filled at new width");
        assert!(px(61, 50) > 128, "beyond new width should be empty");
    }

    #[test]
    fn test_text_opacity_animation_renders_visible() {
        let svg_path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../resmil-core/test_svgs/13_text.svg"
        );
        let svg_data = std::fs::read_to_string(svg_path).unwrap();
        let timeline = crate::SmilTimeline::parse(&svg_data).unwrap();
        let state = timeline.get_state(2000.0);
        // Mirror the production render path (`render_usvg_options`):
        // shared system fontdb + a font-family that is actually present
        // on this host. usvg's default family ("Times New Roman") is
        // absent on stock CI runners, which silently drops all text.
        let fontdb = crate::utils::system_fontdb().clone();
        let opt = usvg::Options {
            keep_named_groups: true,
            font_family: crate::utils::preferred_serif_family(),
            fontdb,
            ..Default::default()
        };
        let tree = usvg::Tree::from_str(&svg_data, &opt.to_ref()).unwrap();
        let cache = TreeRenderCache::build(&tree);
        let pixels = render_tree_to_pixels_with_state_cached(&tree, 400, 300, &state, Some(&cache)).unwrap();
        
        // At 2000ms, text1 (#3498db -> rgb(52, 152, 219)) around (100, 80) must be visible (not blank white/background).
        let mut blue_pixels = 0;
        for i in 0..(400 * 300) {
            let r = pixels[i * 4];
            let _g = pixels[i * 4 + 1];
            let b = pixels[i * 4 + 2];
            if b > 200 && r < 100 {
                blue_pixels += 1;
            }
        }
        assert!(blue_pixels > 20, "text1 blue glyph pixels should be rendered when opacity is 1.0; found {}", blue_pixels);
    }

    #[test]
    fn test_mixed_script_text_latin_glyphs_not_tofu() {
        // Mixed Latin + Devanagari in one text run: usvg's whole-string
        // fallback abandons the Latin face when glyph counts differ
        // (usvg shaper.rs: "We assume shaping with any font will produce
        // the same amount of glyphs. This is incorrect"), leaving Latin
        // glyphs as .notdef boxes. prepare_svg_for_rendering splits runs
        // into per-script tspans. Oracle: the prepared render must
        // pixel-match a hand-authored per-script-tspan reference in the
        // Latin region (real glyphs at the right weight), and ink the
        // Devanagari region.
        let db = crate::utils::system_fontdb();
        let covers = |family: &str, c: char| {
            db.faces().iter().any(|f| {
                f.family.eq_ignore_ascii_case(family)
                    && db.with_face_data(f.id, |d, i| {
                        ttf_parser::Face::from_slice(d, i)
                            .map(|t| t.glyph_index(c).is_some())
                            .unwrap_or(false)
                    })
                    .unwrap_or(false)
            })
        };
        if !covers("Noto Sans", 'F') || !covers("Noto Sans Devanagari", 'म') {
            eprintln!("skipping: Noto Sans / Noto Sans Devanagari not present on this host");
            return;
        }
        let render = |svg_str: &str| -> Vec<u8> {
            let timeline = crate::SmilTimeline::parse(svg_str).unwrap();
            let state = timeline.get_state(0.0);
            let opt = usvg::Options {
                keep_named_groups: true,
                font_family: crate::utils::preferred_serif_family(),
                fontdb: crate::utils::system_fontdb().clone(),
                ..Default::default()
            };
            let tree = usvg::Tree::from_str(svg_str, &opt.to_ref()).unwrap();
            let cache = TreeRenderCache::build(&tree);
            render_tree_to_pixels_with_state_cached(&tree, 1200, 180, &state, Some(&cache))
                .unwrap()
        };
        let wrap = |inner: &str| {
            format!(
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="1200" height="180" viewBox="0 0 1200 180">
          <rect width="1200" height="180" fill="#ffffff"/>
          <text x="40" y="115" font-family="Noto Sans Devanagari, Noto Sans, sans-serif" font-size="72" font-weight="700" fill="#000000">{inner}</text>
        </svg>"##
            )
        };
        let mixed = wrap("Frame में क़ैद Light");
        let explicit = wrap(
            r##"<tspan font-family="Noto Sans, sans-serif">Frame </tspan><tspan font-family="Noto Sans Devanagari, Noto Sans, sans-serif">में क़ैद</tspan><tspan font-family="Noto Sans, sans-serif"> Light</tspan>"##,
        );
        assert_ne!(mixed, explicit);
        let prepared = crate::utils::prepare_svg_for_rendering(&mixed);
        assert!(
            prepared.contains("<tspan"),
            "expected per-script tspans in prepared output: {prepared}"
        );
        let px_prepared = render(&prepared);
        let px_ref = render(&explicit);
        let (mut same, mut total) = (0usize, 0usize);
        let mut deva_ink = 0usize;
        for y in 0..180 {
            for x in 40..260 {
                let i = (y * 1200 + x) * 4;
                total += 1;
                if px_prepared[i..i + 3] == px_ref[i..i + 3] {
                    same += 1;
                }
            }
            for x in 300..560 {
                let i = (y * 1200 + x) * 4;
                if px_prepared[i] < 96 && px_prepared[i + 1] < 96 && px_prepared[i + 2] < 96 {
                    deva_ink += 1;
                }
            }
        }
        let latin_match = same as f64 / total as f64;
        assert!(
            latin_match > 0.97,
            "prepared mixed render should match hand-split reference in Latin region (real glyphs, correct weight): {latin_match:.3}"
        );
        assert!(
            deva_ink > 1000,
            "devanagari glyphs should render in prepared output; ink={deva_ink}"
        );
    }

    #[test]
    fn test_css_transform_animation_preserves_scaled_ancestor() {
        // An animated element nested under an anonymous scaled <g> must keep
        // the ancestor scale: usvg flattens anonymous transform groups into
        // their children, so an unprefixed ancestor id would fold scale(2)
        // into the animated group's own transform, which the CSS transform
        // animation replaces. Regression for C01 (hands/cup shrinking).
        let raw = r##"<svg xmlns="http://www.w3.org/2000/svg" width="200" height="200" viewBox="0 0 200 200">
<style>.m{animation:k 5s linear forwards}@keyframes k{0%{transform:translate(0px,0px)}100%{transform:translate(0px,20px)}}</style>
<g transform="scale(2,2)">
  <g class="m"><rect x="10" y="10" width="20" height="20" fill="#ff0000"/></g>
</g>
</svg>"##;
        let prepared = crate::utils::prepare_svg_for_rendering(raw);
        let timeline = crate::SmilTimeline::parse(&prepared).unwrap();
        let state = timeline.get_state(0.0);
        let opt = usvg::Options {
            keep_named_groups: true,
            font_family: crate::utils::preferred_serif_family(),
            fontdb: crate::utils::system_fontdb().clone(),
            ..Default::default()
        };
        let tree = usvg::Tree::from_str(&prepared, &opt.to_ref()).unwrap();
        let cache = TreeRenderCache::build(&tree);
        let pixels = render_tree_to_pixels_with_state_cached(&tree, 200, 200, &state, Some(&cache)).unwrap();
        let (mut min_x, mut min_y, mut max_x, mut max_y) = (usize::MAX, usize::MAX, 0usize, 0usize);
        for y in 0..200 {
            for x in 0..200 {
                let i = (y * 200 + x) * 4;
                if pixels[i] > 200 && pixels[i + 1] < 80 && pixels[i + 2] < 80 {
                    min_x = min_x.min(x);
                    min_y = min_y.min(y);
                    max_x = max_x.max(x);
                    max_y = max_y.max(y);
                }
            }
        }
        assert_eq!(
            (min_x, min_y, max_x, max_y),
            (20, 20, 59, 59),
            "animated child lost its scaled ancestor transform"
        );
    }
}
