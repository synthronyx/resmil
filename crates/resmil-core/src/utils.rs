//! Utility functions for path and transform parsing

use crate::Result;
use kurbo::PathEl;
use svgtypes::PathSegment;

/// Process-wide shared system font database (loaded once). Callers that
/// need an owned `fontdb::Database` (e.g. usvg Options) should `.clone()`
/// this — face data is shared, so cloning is cheap compared to re-loading
/// system fonts per subsystem.
pub fn system_fontdb() -> &'static fontdb::Database {
    use once_cell::sync::Lazy;
    static DB: Lazy<fontdb::Database> = Lazy::new(|| {
        let mut db = fontdb::Database::new();
        db.load_system_fonts();
        // Generic-family mapping aligned with Blink/fontconfig resolution
        // (measured against headless Chrome on Linux: sans-serif resolves
        // to Liberation Sans metrics, serif to Times New Roman). Pick the
        // first preference actually present so text never drops on hosts
        // without a particular face (fontdb query has no further fallback).
        if let Some(f) = pick_available_family(&db, SANS_PREFS) {
            db.set_sans_serif_family(f);
        }
        if let Some(f) = pick_available_family(&db, SERIF_PREFS) {
            db.set_serif_family(f);
        }
        if let Some(f) = pick_available_family(&db, MONO_PREFS) {
            db.set_monospace_family(f);
        }
        db
    });
    &DB
}

const SANS_PREFS: &[&str] = &["Liberation Sans", "Arial", "Noto Sans", "DejaVu Sans"];
const SERIF_PREFS: &[&str] = &["Times New Roman", "Liberation Serif", "Noto Serif", "DejaVu Serif"];
const MONO_PREFS: &[&str] = &["Liberation Mono", "DejaVu Sans Mono", "Courier New"];

fn pick_available_family(db: &fontdb::Database, prefs: &[&str]) -> Option<String> {
    prefs
        .iter()
        .find(|p| db.faces().iter().any(|f| f.family == **p))
        .map(|s| s.to_string())
}

/// Blink's initial `font-family` (inherited value when an SVG specifies
/// none) is the UA standard font — a serif face. Resmil's usvg
/// `opt.font_family` is exactly that initial value; defaulting it to a
/// sans face made family-less text render ~13% wider than Chrome's.
/// Load `@font-face` fonts declared in the SVG's `<style>` elements into
/// `db` (data: URLs and files relative to `base_dir`; no network).
/// Registers an alias face under the CSS family name when it differs from
/// the font's internal family, honoring font-weight/font-style descriptors.
/// Returns the number of font sources loaded.
pub fn load_font_faces_from_svg(
    svg: &str,
    db: &mut fontdb::Database,
    base_dir: Option<&std::path::Path>,
) -> usize {
    use base64::Engine;
    let doc = match roxmltree::Document::parse(svg) {
        Ok(d) => d,
        Err(_) => return 0,
    };
    let mut css = String::new();
    for node in doc.descendants() {
        if node.is_element() && node.tag_name().name() == "style" {
            for t in node.descendants().filter(|n| n.is_text()) {
                if let Some(text) = t.text() {
                    css.push_str(text);
                    css.push('\n');
                }
            }
        }
    }
    if css.is_empty() || !css.contains("@font-face") {
        return 0;
    }
    let mut loaded = 0usize;
    let mut rest = css.as_str();
    while let Some(pos) = rest.find("@font-face") {
        let after = &rest[pos + "@font-face".len()..];
        let Some(open) = after.find('{') else { break };
        let Some(close) = after[open..].find('}') else { break };
        let body = &after[open + 1..open + close];
        rest = &after[open + close + 1..];

        // Split declarations on ';' but reassemble fragments of data: URLs
        // (which contain ';' before the base64 payload).
        let mut decl_frags: Vec<String> = Vec::new();
        for frag in body.split(';') {
            if let Some(last) = decl_frags.last_mut() {
                let last: &mut String = last;
                if last.contains("url(data:")
                    && !last[last.find("url(").unwrap()..].contains(')')
                {
                    last.push(';');
                    last.push_str(frag);
                    continue;
                }
            }
            decl_frags.push(frag.to_string());
        }
        let decls: Vec<(String, String)> = decl_frags
            .iter()
            .filter_map(|d| d.split_once(':').map(|(n, v)| (n.trim().to_ascii_lowercase(), v.trim().to_string())))
            .collect();
        let get = |name: &str| decls.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str());
        let Some(family_raw) = get("font-family") else { continue };
        let family = family_raw
            .split(',')
            .next()
            .unwrap_or("")
            .trim()
            .trim_matches('"')
            .trim_matches('\'')
            .to_string();
        if family.is_empty() {
            continue;
        }
        let Some(src) = get("src") else { continue };
        // first url(...) that we can load
        let mut data_bytes: Option<Vec<u8>> = None;
        for part in src.split("url(").skip(1) {
            let Some(end) = part.find(')') else { continue };
            let url = part[..end].trim().trim_matches('"').trim_matches('\'');
            if let Some(data) = url.strip_prefix("data:") {
                if let Some((_, b64data)) = data.split_once(',') {
                    if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64data.trim()) {
                        data_bytes = Some(bytes);
                        break;
                    }
                }
            } else if !url.contains("://") {
                if let Some(dir) = base_dir {
                    if let Ok(bytes) = std::fs::read(dir.join(url)) {
                        data_bytes = Some(bytes);
                        break;
                    }
                }
            }
        }
        let Some(bytes) = data_bytes else { continue };

        let before: std::collections::HashSet<fontdb::ID> =
            db.faces().iter().map(|f| f.id).collect();
        db.load_font_data(bytes);
        let new_faces: Vec<fontdb::FaceInfo> = db
            .faces()
            .iter()
            .filter(|f| !before.contains(&f.id))
            .cloned()
            .collect();
        if new_faces.is_empty() {
            continue;
        }
        loaded += 1;
        let weight = get("font-weight").and_then(|w| match w {
            "bold" | "bolder" => Some(fontdb::Weight::BOLD),
            "normal" => Some(fontdb::Weight::NORMAL),
            other => other.parse::<u16>().ok().map(fontdb::Weight),
        });
        let style = get("font-style").and_then(|s| match s {
            "italic" | "oblique" => Some(fontdb::Style::Italic),
            _ => None,
        });
        for face in new_faces {
            if face.family != family || weight.is_some() || style.is_some() {
                let mut alias = face.clone();
                alias.family = family.clone();
                if let Some(w) = weight {
                    alias.weight = w;
                }
                if let Some(s) = style {
                    alias.style = s;
                }
                db.push_face_info(alias);
            }
        }
    }
    loaded
}

pub fn preferred_serif_family() -> String {
    pick_available_family(system_fontdb(), SERIF_PREFS)
        .unwrap_or_else(|| "Times New Roman".to_string())
}

/// Parse SVG path `d` attribute into Bézier path
pub fn parse_svg_path(d: &str) -> Result<Vec<PathEl>> {
    use svgtypes::PathParser;

    let mut path = Vec::new();
    let mut current_point = kurbo::Point::ZERO;
    let mut subpath_start = kurbo::Point::ZERO;
    let mut last_quadratic_ctrl: Option<kurbo::Point> = None;
    let mut last_cubic_ctrl: Option<kurbo::Point> = None;

    for segment in PathParser::from(d) {
        let segment = segment.map_err(|e| crate::ResmilError::ParseError(e.to_string()))?;

        // reset controls unless updated
        let mut next_quad_ctrl = None;
        let mut next_cubic_ctrl = None;

        match segment {
            PathSegment::MoveTo { abs, x, y } => {
                let p = if abs {
                    kurbo::Point::new(x, y)
                } else {
                    current_point + kurbo::Vec2::new(x, y)
                };
                path.push(PathEl::MoveTo(p));
                current_point = p;
                subpath_start = p;
            }
            PathSegment::LineTo { abs, x, y } => {
                let p = if abs {
                    kurbo::Point::new(x, y)
                } else {
                    current_point + kurbo::Vec2::new(x, y)
                };
                path.push(PathEl::LineTo(p));
                current_point = p;
            }
            PathSegment::HorizontalLineTo { abs, x } => {
                let p = if abs {
                    kurbo::Point::new(x, current_point.y)
                } else {
                    kurbo::Point::new(current_point.x + x, current_point.y)
                };
                path.push(PathEl::LineTo(p));
                current_point = p;
            }
            PathSegment::VerticalLineTo { abs, y } => {
                let p = if abs {
                    kurbo::Point::new(current_point.x, y)
                } else {
                    kurbo::Point::new(current_point.x, current_point.y + y)
                };
                path.push(PathEl::LineTo(p));
                current_point = p;
            }
            PathSegment::CurveTo {
                abs,
                x1,
                y1,
                x2,
                y2,
                x,
                y,
            } => {
                let (p1, p2, p) = if abs {
                    (
                        kurbo::Point::new(x1, y1),
                        kurbo::Point::new(x2, y2),
                        kurbo::Point::new(x, y),
                    )
                } else {
                    (
                        current_point + kurbo::Vec2::new(x1, y1),
                        current_point + kurbo::Vec2::new(x2, y2),
                        current_point + kurbo::Vec2::new(x, y),
                    )
                };
                path.push(PathEl::CurveTo(p1, p2, p));
                current_point = p;
                next_cubic_ctrl = Some(p2);
            }
            PathSegment::SmoothCurveTo { abs, x2, y2, x, y } => {
                // S/s: Reflect last cubic control point (or use current if None)
                let ctrl1 = if let Some(last) = last_cubic_ctrl {
                    current_point + (current_point - last)
                } else {
                    current_point
                };

                let (p2, p) = if abs {
                    (kurbo::Point::new(x2, y2), kurbo::Point::new(x, y))
                } else {
                    (
                        current_point + kurbo::Vec2::new(x2, y2),
                        current_point + kurbo::Vec2::new(x, y),
                    )
                };

                path.push(PathEl::CurveTo(ctrl1, p2, p));
                current_point = p;
                next_cubic_ctrl = Some(p2);
            }
            PathSegment::Quadratic { abs, x1, y1, x, y } => {
                let (p1, p) = if abs {
                    (kurbo::Point::new(x1, y1), kurbo::Point::new(x, y))
                } else {
                    (
                        current_point + kurbo::Vec2::new(x1, y1),
                        current_point + kurbo::Vec2::new(x, y),
                    )
                };
                path.push(PathEl::QuadTo(p1, p));
                current_point = p;
                next_quad_ctrl = Some(p1);
            }
            PathSegment::SmoothQuadratic { abs, x, y } => {
                // T/t: Reflect last quadratic control point
                let ctrl = if let Some(last) = last_quadratic_ctrl {
                    current_point + (current_point - last)
                } else {
                    current_point
                };

                let p = if abs {
                    kurbo::Point::new(x, y)
                } else {
                    current_point + kurbo::Vec2::new(x, y)
                };

                path.push(PathEl::QuadTo(ctrl, p));
                current_point = p;
                next_quad_ctrl = Some(ctrl);
            }
            PathSegment::EllipticalArc {
                abs,
                rx,
                ry,
                x_axis_rotation,
                large_arc,
                sweep,
                x,
                y,
            } => {
                // Convert elliptical arc to bezier curves using kurbo's Arc
                let end_point = if abs {
                    kurbo::Point::new(x, y)
                } else {
                    current_point + kurbo::Vec2::new(x, y)
                };

                // Use kurbo's SvgArc for proper conversion
                let svg_arc = kurbo::SvgArc {
                    from: current_point,
                    to: end_point,
                    radii: kurbo::Vec2::new(rx, ry),
                    x_rotation: x_axis_rotation.to_radians(),
                    large_arc,
                    sweep,
                };

                // Convert to Arc and then to path elements
                if let Some(arc) = kurbo::Arc::from_svg_arc(&svg_arc) {
                    use kurbo::Shape;
                    for el in arc.path_elements(0.1) {
                        // Skip MoveTo since we're continuing the path
                        match el {
                            kurbo::PathEl::MoveTo(_) => {}
                            other => path.push(other),
                        }
                    }
                } else {
                    // Fallback to line for degenerate arcs
                    path.push(PathEl::LineTo(end_point));
                }

                current_point = end_point;
            }
            PathSegment::ClosePath { .. } => {
                path.push(PathEl::ClosePath);
                current_point = subpath_start;
            }
        }

        last_quadratic_ctrl = next_quad_ctrl;
        last_cubic_ctrl = next_cubic_ctrl;
    }
    Ok(path)
}

/// Extract numeric args of the first `name(...)` function in an SVG
/// transform list, e.g. `("translate(10 20) scale(2)", "translate")` -> [10, 20].
pub fn transform_function_args(transform: &str, name: &str) -> Option<Vec<f64>> {
    let needle = format!("{name}(");
    let start = transform.find(&needle)?;
    let rest = &transform[start + needle.len()..];
    let end = rest.find(')')?;
    Some(
        extract_numbers(&rest[..end])
            .into_iter()
            .map(|n| n as f64)
            .collect(),
    )
}

/// Convert transform string to affine matrix
pub fn parse_transform(transform: &str) -> Result<kurbo::Affine> {
    if transform.starts_with("translate") {
        let nums: Vec<f32> = extract_numbers(transform);
        if nums.is_empty() {
            return Err(crate::ResmilError::ParseError(
                "translate missing args".into(),
            ));
        }
        return Ok(kurbo::Affine::translate((
            nums[0] as f64,
            nums.get(1).copied().unwrap_or(0.0) as f64,
        )));
    }
    if transform.starts_with("rotate") {
        let nums: Vec<f32> = extract_numbers(transform);
        if nums.is_empty() {
            return Err(crate::ResmilError::ParseError("rotate missing args".into()));
        }
        let angle = nums[0].to_radians() as f64;

        if nums.len() >= 3 {
            let cx = nums[1] as f64;
            let cy = nums[2] as f64;
            return Ok(kurbo::Affine::translate((cx, cy))
                * kurbo::Affine::rotate(angle)
                * kurbo::Affine::translate((-cx, -cy)));
        } else {
            return Ok(kurbo::Affine::rotate(angle));
        }
    }
    if transform.starts_with("scale")
        || transform.starts_with("matrix")
        || transform.starts_with("skew")
    {
        return Err(crate::ResmilError::ParseError(format!(
            "Unsupported transform: {}",
            transform
        )));
    }

    Ok(kurbo::Affine::default())
}

pub fn parse_numbers_f64(s: &str) -> Vec<f64> {
    extract_numbers(s).into_iter().map(|n| n as f64).collect()
}

pub fn parse_xy_list(values: &[impl AsRef<str>]) -> Vec<(f64, f64)> {
    values
        .iter()
        .map(|s| {
            let nums = parse_numbers_f64(s.as_ref());
            match nums.len() {
                0 => (0.0, 0.0),
                1 => (nums[0], nums[0]),
                _ => (nums[0], nums[1]),
            }
        })
        .collect()
}

pub fn parse_color_list(values: &[String]) -> Vec<[u8; 3]> {
    values
        .iter()
        .map(|s| {
            if let Ok(c) = s.parse::<svgtypes::Color>() {
                [c.red, c.green, c.blue]
            } else {
                [0, 0, 0]
            }
        })
        .collect()
}

/// Parse a single color string to [u8; 3] RGB
pub fn parse_color(s: &str) -> Option<[u8; 3]> {
    s.parse::<svgtypes::Color>()
        .ok()
        .map(|c| [c.red, c.green, c.blue])
}

/// Resolve a solid CSS background on the outer SVG viewport.
pub fn svg_background_color(svg: &str) -> Option<svgtypes::Color> {
    let doc = roxmltree::Document::parse(svg).ok()?;
    let root = doc.root_element();
    let mut best = None;
    for style in doc.descendants().filter(|node| node.has_tag_name("style")) {
        let text: String = style.children().filter_map(|node| node.text()).collect();
        for (selector, declarations) in crate::css_animation::parse_stylesheet(&text).1 {
            let Some(specificity) = selector_match_specificity(
                &selector,
                root.tag_name().name(),
                root.attribute("id").unwrap_or_default(),
                root.attribute("class").unwrap_or_default(),
            ) else {
                continue;
            };
            for (name, value) in declarations {
                if matches!(name.as_str(), "background" | "background-color")
                    && best.as_ref().is_none_or(|(rank, _)| specificity >= *rank)
                {
                    best = Some((specificity, value.parse().ok()));
                }
            }
        }
    }
    if let Some(style) = root.attribute("style") {
        for (name, value) in crate::css_animation::parse_decls(style).into_iter().rev() {
            if matches!(name.as_str(), "background" | "background-color") {
                return value.parse().ok();
            }
        }
    }
    best.and_then(|(_, color)| color)
}

fn extract_numbers(s: &str) -> Vec<f32> {
    use once_cell::sync::Lazy;
    use regex::Regex;
    use std::str::FromStr;

    static RE: Lazy<Regex> =
        Lazy::new(|| Regex::new(r"[-+]?(?:\d*\.\d+|\d+)(?:[eE][-+]?\d+)?").unwrap());

    RE.find_iter(s)
        .filter_map(|m| f32::from_str(m.as_str()).ok())
        .collect()
}

/// Assign IDs to elements that need to survive usvg normalization.
///
/// This ensures all inline animated elements can be targeted by the animation
/// system, and keeps anonymous transformed ancestors of animated targets from
/// being flattened into the animated element's own transform.
///
/// Uses roxmltree for proper parent detection.
pub fn assign_animation_target_ids(svg: &str) -> String {
    use roxmltree::Document;
    use std::collections::HashSet;

    // Parse the SVG document
    let doc = match Document::parse(svg) {
        Ok(d) => d,
        Err(_) => return svg.to_string(),
    };

    // Animation tag names
    let animation_tags: HashSet<&str> = [
        "animate",
        "animateTransform",
        "animateMotion",
        "animateColor",
        "set",
    ]
    .into_iter()
    .collect();

    // Collect byte positions of elements that need IDs
    let mut parents_needing_ids: Vec<(usize, usize)> = Vec::new(); // (start_pos, tag_name_end_pos)

    fn add_id_insertion(pending: &mut Vec<(usize, usize)>, elem: roxmltree::Node) {
        if elem.attribute("id").is_some() {
            return;
        }

        let range = elem.range();
        let start = range.start;
        let tag_name = elem.tag_name().name();
        let tag_end = start + 1 + tag_name.len();

        if !pending.iter().any(|(pos, _)| *pos == start) {
            pending.push((start, tag_end));
        }
    }

    fn target_for_animation<'a>(
        doc: &'a Document,
        animation: roxmltree::Node<'a, 'a>,
    ) -> Option<roxmltree::Node<'a, 'a>> {
        let href = animation
            .attribute("href")
            .or_else(|| animation.attribute(("http://www.w3.org/1999/xlink", "href")));

        if let Some(href) = href {
            let target_id = href.trim_start_matches('#');
            if target_id.is_empty() {
                return None;
            }
            return doc
                .descendants()
                .find(|node| node.is_element() && node.attribute("id") == Some(target_id));
        }

        animation.parent_element()
    }

    for node in doc.descendants() {
        if !node.is_element() {
            continue;
        }

        let tag_name = node.tag_name().name();
        if !animation_tags.contains(tag_name) {
            continue;
        }

        // Check if this animation has an href/xlink:href - if so, it targets a specific element
        let has_href = node.attribute("href").is_some()
            || node
                .attribute(("http://www.w3.org/1999/xlink", "href"))
                .is_some();

        if !has_href {
            if let Some(parent) = node.parent_element() {
                add_id_insertion(&mut parents_needing_ids, parent);
            }
        }

        if let Some(target) = target_for_animation(&doc, node) {
            for ancestor in target.ancestors().skip(1).filter(|n| n.is_element()) {
                if ancestor.tag_name().name() == "svg" {
                    break;
                }
                if ancestor.attribute("transform").is_some() {
                    add_id_insertion(&mut parents_needing_ids, ancestor);
                }
            }
        }
    }

    // CSS animation targets: elements with `animation` in their inline
    // style, or whose class is selected by a style rule using animation.
    {
        let mut animated_classes: HashSet<String> = HashSet::new();
        for node in doc.descendants() {
            if node.is_element() && node.tag_name().name() == "style" {
                let text: String = node
                    .descendants()
                    .filter(|n| n.is_text())
                    .filter_map(|n| n.text())
                    .collect();
                let bytes = text.as_bytes();
                let mut i = 0;
                while i < bytes.len() {
                    if bytes[i] == b'.' {
                        let start = i + 1;
                        let mut j = start;
                        while j < bytes.len()
                            && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_' || bytes[j] == b'-')
                        {
                            j += 1;
                        }
                        if j > start {
                            if let Some(open) = text[j..].find('{') {
                                let brace = j + open;
                                if let Some(close) = text[brace..].find('}') {
                                    let body = &text[brace..brace + close];
                                    if body.contains("animation") {
                                        animated_classes
                                            .insert(text[start..j].to_string());
                                    }
                                }
                            }
                        }
                        i = j.max(i + 1);
                    } else {
                        i += 1;
                    }
                }
            }
        }
        // Tag selectors (`rect { animation: … }`): the CSS-animation
        // compiler needs an id to target the element, so assign one to
        // elements whose tag is selected by an animation-bearing rule.
        let mut animated_tags: HashSet<String> = HashSet::new();
        let mut animation_rules = Vec::new();
        for node in doc.descendants() {
            if node.is_element() && node.tag_name().name() == "style" {
                let text: String = node
                    .descendants()
                    .filter(|n| n.is_text())
                    .filter_map(|n| n.text())
                    .collect();
                for (selector, decls) in crate::css_animation::parse_stylesheet(&text).1 {
                    let has_animation = decls
                        .iter()
                        .any(|(n, _)| n == "animation" || n == "animation-name");
                    if !has_animation {
                        continue;
                    }
                    for alt in selector.split(',') {
                        let alt = alt.trim();
                        if !alt.is_empty()
                            && alt
                                .chars()
                                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
                        {
                            animated_tags.insert(alt.to_string());
                        }
                    }
                    animation_rules.push(selector);
                }
            }
        }
        for node in doc.descendants() {
            if !node.is_element() {
                continue;
            }
            let inline = node
                .attribute("style")
                .is_some_and(|s| s.contains("animation"));
            let class_hit = node.attribute("class").is_some_and(|c| {
                c.split_whitespace().any(|cl| animated_classes.contains(cl))
            });
            let tag_hit = animated_tags.contains(node.tag_name().name());
            let rule_hit = animation_rules.iter().any(|selector| {
                crate::css_animation::selector_matches(selector, node)
            });
            if inline || class_hit || tag_hit || rule_hit {
                add_id_insertion(&mut parents_needing_ids, node);
                // Keep anonymous transformed ancestors from being flattened
                // into the animated element's own transform: a CSS transform
                // animation replaces that transform, which would otherwise
                // drop the ancestor's scale/translate/rotate. Matches the
                // SMIL ancestor handling above.
                for ancestor in node.ancestors().skip(1).filter(|n| n.is_element()) {
                    if ancestor.tag_name().name() == "svg" {
                        break;
                    }
                    if ancestor.attribute("transform").is_some() {
                        add_id_insertion(&mut parents_needing_ids, ancestor);
                    }
                }
            }
        }
    }

    // Sort by position descending
    parents_needing_ids.sort_by_key(|a| std::cmp::Reverse(a.0));

    let mut result = svg.to_string();

    for (id_counter, (_, tag_end)) in parents_needing_ids.into_iter().enumerate() {
        let new_id = format!("_resmil_auto_{id_counter}");
        let id_attr = format!(r#" id="{}""#, new_id);
        result.insert_str(tag_end, &id_attr);
    }

    result
}

/// Content ranges (start..end) of every `<style>…</style>` block.
fn style_segments(svg: &str) -> Vec<(usize, usize)> {
    let lower = svg.to_ascii_lowercase();
    let mut out = Vec::new();
    let mut i = 0;
    while let Some(open) = lower[i..].find("<style") {
        let open = i + open;
        let Some(gt) = lower[open..].find('>') else { break };
        let content_start = open + gt + 1;
        let Some(close) = lower[content_start..].find("</style") else { break };
        out.push((content_start, content_start + close));
        i = content_start + close + 8;
    }
    out
}

/// Remove `@property … { … }` blocks. usvg's CSS parser hard-fails on these
/// rules, which would otherwise reject the whole document.
fn strip_property_blocks(css: &str) -> String {
    let chars: Vec<char> = css.chars().collect();
    let mut out = String::with_capacity(css.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '/' && i + 1 < chars.len() && chars[i + 1] == '*' {
            let start = i;
            i += 2;
            while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            i = (i + 2).min(chars.len());
            out.extend(&chars[start..i]);
            continue;
        }
        if c == '"' || c == '\'' {
            let start = i;
            i += 1;
            while i < chars.len() {
                if chars[i] == '\\' {
                    i += 2;
                    continue;
                }
                if chars[i] == c {
                    i += 1;
                    break;
                }
                i += 1;
            }
            out.extend(&chars[start..i.min(chars.len())]);
            continue;
        }
        if c == '@' {
            let mut j = i + 1;
            while j < chars.len() && (chars[j].is_ascii_alphabetic() || chars[j] == '-') {
                j += 1;
            }
            let name: String = chars[i + 1..j].iter().collect::<String>().to_ascii_lowercase();
            if name == "property" {
                // Skip prelude to '{', then the balanced block.
                while j < chars.len() && chars[j] != '{' {
                    j += 1;
                }
                if j < chars.len() {
                    let mut depth = 0i32;
                    while j < chars.len() {
                        match chars[j] {
                            '{' => depth += 1,
                            '}' => {
                                depth -= 1;
                                if depth == 0 {
                                    j += 1;
                                    break;
                                }
                            }
                            _ => {}
                        }
                        j += 1;
                    }
                }
                i = j;
                continue;
            }
        }
        out.push(c);
        i += 1;
    }
    out
}

fn substitute_vars_once(
    text: &str,
    vars: &std::collections::HashMap<String, String>,
) -> (String, bool) {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut changed = false;
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == 'v'
            && i + 4 <= chars.len()
            && chars[i..i + 4].iter().collect::<String>() == "var("
        {
            // Find the matching close paren.
            let mut depth = 0i32;
            let mut j = i + 3;
            let mut close = None;
            while j < chars.len() {
                match chars[j] {
                    '(' => depth += 1,
                    ')' => {
                        depth -= 1;
                        if depth == 0 {
                            close = Some(j);
                            break;
                        }
                    }
                    _ => {}
                }
                j += 1;
            }
            if let Some(close) = close {
                let inner: String = chars[i + 4..close].iter().collect();
                // Split on the first top-level comma.
                let mut split_at = None;
                let mut d = 0i32;
                for (k, ch) in inner.char_indices() {
                    match ch {
                        '(' => d += 1,
                        ')' => d -= 1,
                        ',' if d == 0 => {
                            split_at = Some(k);
                            break;
                        }
                        _ => {}
                    }
                }
                let (name, fallback) = match split_at {
                    Some(k) => (
                        inner[..k].trim().to_string(),
                        Some(inner[k + 1..].trim().to_string()),
                    ),
                    None => (inner.trim().to_string(), None),
                };
                let replacement = vars.get(&name).cloned().or(fallback);
                if let Some(value) = replacement {
                    out.push_str(&value);
                    changed = true;
                    i = close + 1;
                    continue;
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    (out, changed)
}

fn substitute_vars(
    text: &str,
    vars: &std::collections::HashMap<String, String>,
) -> String {
    let mut current = text.to_string();
    for _ in 0..8 {
        let (next, changed) = substitute_vars_once(&current, vars);
        current = next;
        if !changed {
            break;
        }
    }
    current
}

/// Value of the first `style="…"`/`style='…'` attribute inside the tag that
/// starts at byte `tag_start` (which must point at `>`-terminated tag).
fn find_style_attr_in_tag(svg: &str, tag_start: usize, tag_end: usize) -> Option<String> {
    let tag = &svg[tag_start..tag_end];
    let lower = tag.to_ascii_lowercase();
    let mut from = 0;
    while let Some(rel) = lower[from..].find("style") {
        let at = from + rel;
        let before_ok = at == 0 || !lower.as_bytes()[at - 1].is_ascii_alphanumeric();
        let mut j = at + 5;
        while j < tag.len() && tag.as_bytes()[j].is_ascii_whitespace() {
            j += 1;
        }
        if before_ok && j < tag.len() && tag.as_bytes()[j] == b'=' {
            j += 1;
            while j < tag.len() && tag.as_bytes()[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < tag.len() && (tag.as_bytes()[j] == b'"' || tag.as_bytes()[j] == b'\'') {
                let quote = tag.as_bytes()[j];
                let val_start = j + 1;
                if let Some(end_rel) = tag[val_start..].find(quote as char) {
                    return Some(tag[val_start..val_start + end_rel].to_string());
                }
            }
        }
        from = at + 5;
    }
    None
}

/// Substitute `var(--…)` in every `style="…"` attribute. Variables defined
/// in the same inline style apply locally on top of the globals.
fn substitute_vars_in_style_attrs(
    svg: &str,
    vars: &std::collections::HashMap<String, String>,
) -> String {
    let bytes = svg.as_bytes();
    let mut out = String::with_capacity(svg.len());
    let mut i = 0;
    while i < svg.len() {
        if bytes[i] == b's'
            && i + 5 <= svg.len()
            && bytes[i..i + 5].eq_ignore_ascii_case(b"style")
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
        {
            let mut j = i + 5;
            while j < svg.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < svg.len() && bytes[j] == b'=' {
                j += 1;
                while j < svg.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < svg.len() && (bytes[j] == b'"' || bytes[j] == b'\'') {
                    let quote = bytes[j];
                    if let Some(end_rel) = svg[j + 1..].find(quote as char) {
                        let value = &svg[j + 1..j + 1 + end_rel];
                        let mut local = vars.clone();
                        for (n, v) in crate::css_animation::parse_decls(value) {
                            if n.starts_with("--") {
                                local.insert(n, v);
                            }
                        }
                        out.push_str(&svg[i..j + 1]);
                        out.push_str(&substitute_vars(value, &local));
                        out.push(quote as char);
                        i = j + 1 + end_rel + 1;
                        continue;
                    }
                }
            }
        }
        // Push one full UTF-8 char.
        let ch_len = utf8_len(bytes[i]);
        out.push_str(&svg[i..i + ch_len]);
        i += ch_len;
    }
    out
}

fn utf8_len(b: u8) -> usize {
    if b < 0x80 {
        1
    } else if b >> 5 == 0b110 {
        2
    } else if b >> 4 == 0b1110 {
        3
    } else {
        4
    }
}

/// Strip `@property` rules (usvg hard-fails on them) and substitute
/// `var(--…)` references defined by global rules (`:root`/`svg`/`*`) or by
/// the same element's inline style. Scoped/inherited custom properties are
/// not resolved; unresolved references are left for the downstream parser
/// to drop, as before.
pub fn strip_property_rules_and_substitute_vars(svg: &str) -> String {
    use std::collections::HashMap;
    let segments = style_segments(svg);
    let mut vars: HashMap<String, String> = HashMap::new();
    let mut cleaned: Vec<String> = Vec::with_capacity(segments.len());
    for &(s, e) in &segments {
        let text = strip_property_blocks(&svg[s..e]);
        for (selector, decls) in crate::css_animation::parse_stylesheet(&text).1 {
            if selector
                .split(',')
                .any(|a| matches!(a.trim(), ":root" | "svg" | "*" | "html"))
            {
                for (n, v) in decls {
                    if n.starts_with("--") {
                        vars.insert(n, v);
                    }
                }
            }
        }
        cleaned.push(text);
    }
    // Custom properties on the root element's inline style are global.
    if let Some(root_start) = svg.to_ascii_lowercase().find("<svg") {
        if let Some(rel_end) = svg[root_start..].find('>') {
            if let Some(style) = find_style_attr_in_tag(svg, root_start, root_start + rel_end) {
                for (n, v) in crate::css_animation::parse_decls(&style) {
                    if n.starts_with("--") {
                        vars.insert(n, v);
                    }
                }
            }
        }
    }
    let mut out = String::with_capacity(svg.len());
    let mut pos = 0;
    for (idx, &(s, e)) in segments.iter().enumerate() {
        out.push_str(&svg[pos..s]);
        out.push_str(&substitute_vars(&cleaned[idx], &vars));
        pos = e;
    }
    out.push_str(&svg[pos..]);
    substitute_vars_in_style_attrs(&out, &vars)
}

/// Remove `transform:` / `transform-origin:` declarations from stylesheet
/// text, except inside `@keyframes` blocks (those are animations, handled
/// by the CSS-animation compiler). Used after materializing static CSS
/// transforms into attributes: usvg ignores stylesheet transform
/// declarations and their presence suppresses the presentation attribute.
fn strip_css_transform_decls(css: &str) -> String {
    fn is_transform_decl(buf: &str) -> bool {
        let t = buf.trim_start().to_ascii_lowercase();
        t.starts_with("transform:")
            || t.starts_with("transform :")
            || t.starts_with("transform-origin:")
            || t.starts_with("transform-origin :")
            || t.starts_with("-webkit-transform:")
            || t.starts_with("-webkit-transform :")
    }
    let chars: Vec<char> = css.chars().collect();
    let mut out = String::with_capacity(css.len());
    let mut buf = String::new();
    // Stack of block kinds: true = @keyframes block.
    let mut stack: Vec<bool> = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '/' && i + 1 < chars.len() && chars[i + 1] == '*' {
            let start = i;
            i += 2;
            while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            i = (i + 2).min(chars.len());
            buf.extend(&chars[start..i]);
            continue;
        }
        if c == '"' || c == '\'' {
            let start = i;
            i += 1;
            while i < chars.len() {
                if chars[i] == '\\' {
                    i += 2;
                    continue;
                }
                if chars[i] == c {
                    i += 1;
                    break;
                }
                i += 1;
            }
            buf.extend(&chars[start..i.min(chars.len())]);
            continue;
        }
        match c {
            '{' => {
                let prelude = buf.trim_start().to_ascii_lowercase();
                let is_keyframes =
                    prelude.starts_with('@') && prelude.contains("keyframes");
                out.push_str(&buf);
                out.push('{');
                stack.push(is_keyframes);
                buf.clear();
            }
            '}' => {
                let in_keyframes = stack.iter().any(|k| *k);
                if in_keyframes || !is_transform_decl(&buf) {
                    out.push_str(&buf);
                }
                out.push('}');
                stack.pop();
                buf.clear();
            }
            ';' => {
                let in_keyframes = stack.iter().any(|k| *k);
                if in_keyframes || !is_transform_decl(&buf) {
                    out.push_str(&buf);
                    out.push(';');
                }
                buf.clear();
            }
            _ => buf.push(c),
        }
        i += 1;
    }
    out.push_str(&buf);
    out
}

/// Specificity (ids, classes, tags) of the best-matching selector
/// alternative for a compound selector; `None` if no alternative matches.
/// Combinators and pseudo-classes are unsupported (same subset as the
/// CSS-animation compiler).
fn selector_match_specificity(
    selector: &str,
    tag: &str,
    id: &str,
    class_attr: &str,
) -> Option<(u32, u32, u32)> {
    use std::collections::HashSet;
    let classes: HashSet<&str> = class_attr.split_whitespace().collect();
    let mut best: Option<(u32, u32, u32)> = None;
    for alt_raw in selector.split(',') {
        let alt = alt_raw.trim();
        if alt.is_empty()
            || alt.contains(|c: char| {
                c.is_whitespace() || matches!(c, '>' | '+' | '~' | ':')
            })
        {
            continue;
        }
        let mut rest = alt;
        let mut spec = (0u32, 0u32, 0u32);
        let mut wanted_tag: Option<&str> = None;
        if let Some(idx) = rest.find(['.', '#']) {
            if idx > 0 {
                wanted_tag = Some(&rest[..idx]);
            }
            rest = &rest[idx..];
        } else if !rest.is_empty() {
            wanted_tag = Some(rest);
            rest = "";
        }
        if let Some(t) = wanted_tag {
            if t != "*" {
                spec.2 += 1;
                if t != tag {
                    continue;
                }
            }
        }
        let mut ok = true;
        while !rest.is_empty() {
            let (is_id, body) = if let Some(b) = rest.strip_prefix('.') {
                (false, b)
            } else if let Some(b) = rest.strip_prefix('#') {
                (true, b)
            } else {
                ok = false;
                break;
            };
            let end = body.find(['.', '#']).unwrap_or(body.len());
            let (name, next) = body.split_at(end);
            if is_id {
                spec.0 += 1;
                if id != name {
                    ok = false;
                    break;
                }
            } else {
                spec.1 += 1;
                if !classes.contains(name) {
                    ok = false;
                    break;
                }
            }
            rest = next;
        }
        if ok && best.is_none_or(|b| spec > b) {
            best = Some(spec);
        }
    }
    best
}

fn parse_origin_pair(raw: &str) -> Option<(f64, f64)> {
    let tokens: Vec<&str> = raw
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|t| !t.is_empty())
        .collect();
    let parse_one = |t: &str| -> Option<f64> {
        let v = t.trim().to_ascii_lowercase();
        if v.ends_with('%') {
            return None;
        }
        let v = v.strip_suffix("px").unwrap_or(&v).trim();
        v.parse::<f64>().ok()
    };
    match tokens.as_slice() {
        [x] => Some((parse_one(x)?, 0.0)),
        [x, y] => Some((parse_one(x)?, parse_one(y)?)),
        _ => None,
    }
}

/// Parse a CSS `d` property value (`path("…")`, `path('…')`, or a raw
/// path string) into an SVG path-data string.
pub(crate) fn parse_css_path_data(raw: &str) -> Option<String> {
    let t = raw.trim();
    if t.is_empty() || t.eq_ignore_ascii_case("none") {
        return None;
    }
    let lower = t.to_ascii_lowercase();
    let body = if lower.starts_with("path(") && t.ends_with(')') {
        t[5..t.len() - 1].trim()
    } else {
        t
    };
    let body = body
        .strip_prefix('"')
        .and_then(|b| b.strip_suffix('"'))
        .or_else(|| body.strip_prefix('\'').and_then(|b| b.strip_suffix('\'')))
        .unwrap_or(body)
        .trim();
    if body.is_empty() {
        None
    } else {
        Some(body.to_string())
    }
}

/// Materialize static CSS `transform:` declarations into `transform`
/// attributes. usvg ignores stylesheet/inline `transform:` declarations
/// (and a matching declaration suppresses the presentation attribute), so
/// browsers' static CSS transforms used to render untransformed. The
/// winning declaration per element is resolved with a specificity-aware
/// cascade (presentation < stylesheet < inline; `transform-origin` in px
/// is folded into the matrix), written as a `matrix(…)` attribute, and
/// the declarations are removed from styles/inline styles. Keyframe
/// blocks are untouched. Percentage/keyword origins are left alone
/// (cannot be resolved without layout).
pub fn materialize_css_transforms(svg: &str) -> String {
    use xmltree::{Element, XMLNode};

    let Ok(mut root) = Element::parse(svg.as_bytes()) else {
        return svg.to_string();
    };

    type Rules = Vec<(String, Vec<(String, String)>)>;
    fn collect_rules(elem: &Element, rules: &mut Rules) {
        if elem.name == "style" {
            let text: String = elem
                .children
                .iter()
                .filter_map(|n| match n {
                    XMLNode::Text(t) | XMLNode::CData(t) => Some(t.as_str()),
                    _ => None,
                })
                .collect();
            rules.extend(crate::css_animation::parse_stylesheet(&text).1);
        }
        for child in &elem.children {
            if let XMLNode::Element(child) = child {
                collect_rules(child, rules);
            }
        }
    }
    let mut rules: Rules = Vec::new();
    collect_rules(&root, &mut rules);

    fn winning_decl(
        rules: &Rules,
        tag: &str,
        id: &str,
        class_attr: &str,
        inline_style: &str,
        prop: &str,
    ) -> Option<String> {
        // (origin rank, specificity, order)
        type CandKey = (u8, (u32, u32, u32), usize);
        let mut best: Option<(CandKey, String)> = None;
        for (idx, (selector, decls)) in rules.iter().enumerate() {
            let Some(spec) = selector_match_specificity(selector, tag, id, class_attr)
            else {
                continue;
            };
            for (n, v) in decls {
                if n == prop {
                    let key = (1u8, spec, idx);
                    if best.as_ref().is_none_or(|(k, _)| key >= *k) {
                        best = Some((key, v.clone()));
                    }
                }
            }
        }
        for (n, v) in crate::css_animation::parse_decls(inline_style) {
            if n == prop {
                let key = (2u8, (0, 0, 0), usize::MAX);
                if best.as_ref().is_none_or(|(k, _)| key >= *k) {
                    best = Some((key, v));
                }
            }
        }
        best.map(|(_, v)| v)
    }

    fn process(elem: &mut Element, rules: &Rules, is_root: bool) {
        if elem.name == "style" {
            let text: String = elem
                .children
                .iter()
                .filter_map(|n| match n {
                    XMLNode::Text(t) | XMLNode::CData(t) => Some(t.as_str()),
                    _ => None,
                })
                .collect();
            let stripped = strip_css_transform_decls(&text);
            if stripped != text {
                elem.children = vec![XMLNode::Text(stripped)];
            }
        } else if !(is_root && elem.name == "svg") {
            let tag = elem.name.clone();
            let id = elem.attributes.get("id").cloned().unwrap_or_default();
            let class_attr = elem.attributes.get("class").cloned().unwrap_or_default();
            let inline_style = elem.attributes.get("style").cloned().unwrap_or_default();
            if let Some(raw) = winning_decl(rules, &tag, &id, &class_attr, &inline_style, "transform") {
                if let Some(mut m) = crate::transition::parse_css_transform(&raw) {
                    let mut ok = true;
                    if let Some(origin_raw) =
                        winning_decl(rules, &tag, &id, &class_attr, &inline_style, "transform-origin")
                    {
                        match parse_origin_pair(&origin_raw) {
                            Some((ox, oy)) if ox != 0.0 || oy != 0.0 => {
                                let to_origin =
                                    usvg::Transform::new_translate(ox, oy);
                                let from_origin =
                                    usvg::Transform::new_translate(-ox, -oy);
                                m = crate::transition::multiply_tf(
                                    to_origin,
                                    crate::transition::multiply_tf(m, from_origin),
                                );
                            }
                            Some(_) => {}
                            None => ok = false,
                        }
                    }
                    if ok {
                        elem.attributes.insert(
                            "transform".to_string(),
                            format!(
                                "matrix({},{},{},{},{},{})",
                                m.a, m.b, m.c, m.d, m.e, m.f
                            ),
                        );
                    }
                }
            }
            // Static CSS geometry `d: path("…")` overrides the d attribute
            // in browsers; usvg ignores the CSS property, so materialize it.
            let mut d_applied = false;
            if let Some(raw) = winning_decl(rules, &tag, &id, &class_attr, &inline_style, "d") {
                if let Some(path) = parse_css_path_data(&raw) {
                    elem.attributes.insert("d".to_string(), path);
                    d_applied = true;
                }
            }
            if let Some(style) = elem.attributes.get("style").cloned() {
                let stripped = style;
                let kept: Vec<(String, String)> =
                    crate::css_animation::parse_decls(&stripped)
                        .into_iter()
                        .filter(|(n, _)| {
                            if n == "d" {
                                return !d_applied;
                            }
                            // transform/transform-origin are always consumed
                            // once materialized above (even if parsing failed,
                            // usvg cannot use them) — but keep them if no
                            // transform attribute was materialized.
                            if n == "transform" || n == "transform-origin" {
                                return false;
                            }
                            true
                        })
                        .collect();
                let missing_transform = !elem.attributes.contains_key("transform");
                let mut kept = kept;
                if missing_transform {
                    for (n, v) in crate::css_animation::parse_decls(&stripped) {
                        if n == "transform" || n == "transform-origin" {
                            kept.push((n, v));
                        }
                    }
                }
                if kept.is_empty() {
                    elem.attributes.remove("style");
                } else {
                    elem.attributes.insert(
                        "style".to_string(),
                        kept.iter()
                            .map(|(n, v)| format!("{n}:{v}"))
                            .collect::<Vec<_>>()
                            .join(";"),
                    );
                }
            }
        }
        for child in &mut elem.children {
            if let XMLNode::Element(child) = child {
                process(child, rules, false);
            }
        }
    }
    process(&mut root, &rules, true);

    let mut out = Vec::new();
    if root.write(&mut out).is_err() {
        return svg.to_string();
    }
    String::from_utf8(out).unwrap_or_else(|_| svg.to_string())
}

/// Script bucket for a character in mixed-script text splitting.
/// Neutral characters (spaces, punctuation, digits, combining marks
/// outside a script block) return `None` and attach to the previous run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunScript {
    Latin,
    Devanagari,
    Han,
    /// Other Indic block (bucket = block base codepoint).
    Indic(u32),
    /// Any other script (bucket = coarse block base).
    Other(u32),
}

fn char_script(c: char) -> Option<RunScript> {
    let cp = c as u32;
    if matches!(cp, 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF | 0x20000..=0x323AF) {
        return Some(RunScript::Han);
    }
    // Latin: ASCII letters, Latin-1 letters, IPA/extensions, fullwidth.
    if matches!(cp, 0x41..=0x5A | 0x61..=0x7A | 0xAA | 0xBA | 0xC0..=0x24F | 0x1E00..=0x1EFF
        | 0x2C60..=0x2C7F | 0xA720..=0xA7FF | 0xAB30..=0xAB6F | 0xFF21..=0xFF3A | 0xFF41..=0xFF5A)
    {
        return Some(RunScript::Latin);
    }
    // Devanagari block + extensions + Vedic extensions.
    if matches!(cp, 0x900..=0x97F | 0xA8E0..=0xA8FF | 0x1CD0..=0x1CFF) {
        return Some(RunScript::Devanagari);
    }
    // Other Indic blocks (bucketed by 0x80-aligned block base).
    if matches!(cp, 0x980..=0xDFF | 0x1000..=0x109F | 0x1780..=0x17FF | 0x1A00..=0x1BFF
        | 0x1C00..=0x1C4F | 0x11000..=0x11FFF | 0x16A00..=0x16A5F | 0x16F00..=0x16F9F)
    {
        return Some(RunScript::Indic(cp & !0x7F));
    }
    // Neutral: ASCII non-letters, common punctuation/symbols, combining
    // diacritical blocks, variation selectors, ZWJ/ZWNJ.
    if cp < 0x100
        || matches!(cp, 0x200..=0x2FF | 0x300..=0x36F | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF
            | 0x20D0..=0x20FF | 0xFE00..=0xFE0F | 0xFE20..=0xFE2F | 0x2000..=0x206F
            | 0x2070..=0x209F | 0x20A0..=0x20BF | 0x2100..=0x214F | 0x2190..=0x21FF
            | 0x2200..=0x22FF | 0x3000..=0x303F | 0xFE30..=0xFE6F | 0xFF00..=0xFF20
            | 0xFF3B..=0xFF40 | 0xFF5B..=0xFF65)
    {
        return None;
    }
    // Major scripts bucketed coarsely; everything else falls back to a
    // per-0x100 bucket so distinct blocks still split (rare scripts).
    let bucket = match cp {
        0x370..=0x3FF => 0x370,
        0x400..=0x4FF => 0x400,
        0x530..=0x58F => 0x530,
        0x590..=0x5FF => 0x590,
        0x600..=0x6FF | 0x750..=0x77F | 0x8A0..=0x8FF | 0xFB50..=0xFDFF | 0xFE70..=0xFEFF => 0x600,
        0x10A0..=0x10FF => 0x10A0,
        0xE00..=0xE7F => 0xE00,
        0x3040..=0x309F => 0x3040,
        0x30A0..=0x30FF => 0x30A0,
        0xAC00..=0xD7AF => 0xAC00,
        0xFFA0..=0xFFDC => 0xFFA0,
        _ => cp & !0xFF,
    };
    Some(RunScript::Other(bucket))
}

/// Split a text run into per-script runs; neutrals attach to the previous
/// run (leading neutrals to the first run). Returns runs in order.
fn split_script_runs(text: &str) -> Vec<(RunScript, String)> {
    let mut runs: Vec<(RunScript, String)> = Vec::new();
    let mut pending_neutral = String::new();
    for c in text.chars() {
        match char_script(c) {
            None => pending_neutral.push(c),
            Some(s) => {
                if runs.last().map(|(ls, _)| *ls) == Some(s) {
                    runs.last_mut().unwrap().1.push_str(&pending_neutral);
                    pending_neutral.clear();
                    runs.last_mut().unwrap().1.push(c);
                } else {
                    let mut run_text = std::mem::take(&mut pending_neutral);
                    run_text.push(c);
                    runs.push((s, run_text));
                }
            }
        }
    }
    if !pending_neutral.is_empty() {
        match runs.last_mut() {
            Some((_, t)) => t.push_str(&pending_neutral),
            None => runs.push((RunScript::Other(0), pending_neutral)),
        }
    }
    runs
}

fn parse_family_list(value: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    for c in value.chars() {
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                } else {
                    cur.push(c);
                }
            }
            None if c == '"' || c == '\'' => quote = Some(c),
            None if c == ',' => {
                let t = cur.trim().to_string();
                if !t.is_empty() {
                    out.push(t);
                }
                cur.clear();
            }
            None => cur.push(c),
        }
    }
    let t = cur.trim().to_string();
    if !t.is_empty() {
        out.push(t);
    }
    out
}

fn font_family_attr_value(families: &[String]) -> String {
    // Single-quote multi-word families: usvg's font-family parser strips
    // only single quotes (double-quoted names never match fontdb faces).
    families
        .iter()
        .map(|f| {
            if f.chars().any(|c| c.is_whitespace() || matches!(c, ',' | '"' | '\'')) {
                format!("'{}'", f.replace('\'', ""))
            } else {
                f.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Does any face of `family` in the system fontdb contain a glyph for `c`?
/// Generic families resolve through the db's generic mapping (fontdb's
/// `family_name`), mirroring usvg's own resolution.
fn family_covers(db: &fontdb::Database, family: &str, c: char) -> bool {
    let lower = family.to_ascii_lowercase();
    let resolved: &str = match lower.as_str() {
        "cursive" => db.family_name(&fontdb::Family::Cursive),
        "fantasy" => db.family_name(&fontdb::Family::Fantasy),
        "sans-serif" | "system-ui" | "ui-sans-serif" | "-apple-system"
        | "blinkmacsystemfont" => {
            db.family_name(&fontdb::Family::SansSerif)
        }
        "serif" => db.family_name(&fontdb::Family::Serif),
        "monospace" | "ui-monospace" => db.family_name(&fontdb::Family::Monospace),
        _ => family,
    };
    db.faces()
        .iter()
        .filter(|f| f.family.eq_ignore_ascii_case(resolved) || f.family.eq_ignore_ascii_case(family))
        .any(|face| {
            db.with_face_data(face.id, |data, idx| {
                ttf_parser::Face::from_slice(data, idx)
                    .map(|f| f.glyph_index(c).map(|g| g.0 != 0).unwrap_or(false))
                    .unwrap_or(false)
            })
            .unwrap_or(false)
        })
}

/// First family present in the system fontdb covering `c` (for synthesized
/// font-family lists when the element declares none).
fn first_covering_family(db: &fontdb::Database, c: char) -> Option<String> {
    let mut seen = std::collections::HashSet::new();
    for face in db.faces() {
        if !seen.insert(face.family.clone()) {
            continue;
        }
        if family_covers(db, &face.family, c) {
            return Some(face.family.clone());
        }
    }
    None
}

/// Effective `font-family` list for a text/tspan node: nearest inline
/// style / presentation attribute up the ancestor chain, then a matching
/// stylesheet rule, else `None`.
fn inherited_font_families(
    node: roxmltree::Node,
    rules: &[(String, Vec<(String, String)>)],
) -> Option<Vec<String>> {
    for elem in node.ancestors().filter(|n| n.is_element()) {
        if let Some(style) = elem.attribute("style") {
            for (n, v) in crate::css_animation::parse_decls(style) {
                if n == "font-family" {
                    let fams = parse_family_list(&v);
                    if !fams.is_empty() {
                        return Some(fams);
                    }
                }
            }
        }
        if let Some(v) = elem.attribute("font-family") {
            let fams = parse_family_list(v);
            if !fams.is_empty() {
                return Some(fams);
            }
        }
        // Stylesheet rules matching this ancestor (nearest first).
        let tag = elem.tag_name().name();
        let id = elem.attribute("id").unwrap_or("");
        let class = elem.attribute("class").unwrap_or("");
        let mut best: Option<((u32, u32, u32), usize, String)> = None;
        for (idx, (selector, decls)) in rules.iter().enumerate() {
            let Some(spec) = selector_match_specificity(selector, tag, id, class) else {
                continue;
            };
            for (n, v) in decls {
                if n == "font-family"
                    && best.as_ref().is_none_or(|(bs, bi, _)| (spec, idx) >= (*bs, *bi))
                {
                    best = Some((spec, idx, v.clone()));
                }
            }
        }
        if let Some((_, _, v)) = best {
            let fams = parse_family_list(&v);
            if !fams.is_empty() {
                return Some(fams);
            }
        }
    }
    None
}

fn xml_escape_text(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// Split mixed-script text runs in `<text>`/`<tspan>` into generated
/// `<tspan>`s whose font-family leads with a face covering the run.
///
/// usvg's per-character fallback reshapes the whole string with a fallback
/// font and abandons it when glyph counts differ — which mixed
/// Latin+Devanagari text always does (conjunct clusters merge under the
/// Devanagari face, not the Latin one) — leaving Latin glyphs as .notdef
/// boxes. Isolating each script run in its own tspan lets usvg shape each
/// run under a covering face. Han text also needs a regional fallback
/// when the authored fonts lack Han glyphs. Presentation attrs, nested tspans, SMIL children,
/// xml:space) is preserved by splicing only text-node ranges.
pub fn normalize_mixed_script_text(svg: &str) -> String {
    use roxmltree::Document;
    let Ok(doc) = Document::parse(svg) else {
        return svg.to_string();
    };
    // Stylesheet rules (for inherited font-family via CSS).
    let mut rules: Vec<(String, Vec<(String, String)>)> = Vec::new();
    for node in doc.descendants() {
        if node.is_element() && node.tag_name().name() == "style" {
            let text: String = node
                .descendants()
                .filter(|n| n.is_text())
                .filter_map(|n| n.text())
                .collect();
            rules.extend(crate::css_animation::parse_stylesheet(&text).1);
        }
    }
    let db = system_fontdb();
    let mut replacements: Vec<(usize, usize, String)> = Vec::new();
    for node in doc.descendants() {
        if !node.is_text() || node.parent_element().is_none() {
            continue;
        }
        let parent = node.parent_element().unwrap();
        if !matches!(parent.tag_name().name(), "text" | "tspan") {
            continue;
        }
        let range = node.range();
        if svg[range.start..].starts_with("<![CDATA[") {
            continue;
        }
        let Some(text) = node.text() else { continue };
        let runs = split_script_runs(text);
        if runs.len() < 2 && runs.first().is_none_or(|(script, _)| *script != RunScript::Han) {
            continue;
        }
        let inherited = inherited_font_families(parent, &rules);
        let preserve_space = parent.ancestors().filter(|n| n.is_element()).any(|n| {
            n.attribute(("http://www.w3.org/XML/1998/namespace", "space"))
                .map(|v| v == "preserve")
                .unwrap_or(false)
                || n.attribute("xml:space").map(|v| v == "preserve").unwrap_or(false)
        });
        let mut replacement = String::new();
        for (script, run_text) in &runs {
            let sample = run_text
                .chars()
                .find(|c| char_script(*c).is_some())
                .unwrap_or('?');
            let mut families: Vec<String> = match &inherited {
                Some(fams) => {
                    // Stable partition: covering families first.
                    let mut ordered: Vec<String> = fams
                        .iter()
                        .filter(|f| family_covers(db, f, sample))
                        .cloned()
                        .collect();
                    let rest: Vec<String> =
                        fams.iter().filter(|f| !ordered.contains(f)).cloned().collect();
                    ordered.extend(rest);
                    ordered
                }
                None => {
                    let mut fams = Vec::new();
                    if let Some(f) = first_covering_family(db, sample) {
                        fams.push(f);
                    }
                    fams.push("sans-serif".to_string());
                    fams
                }
            };
            if *script == RunScript::Han
                && inherited.as_ref().is_none_or(|fams| !fams.iter().any(|f| family_covers(db, f, sample)))
            {
                let lang = parent
                    .ancestors()
                    .find_map(|node| node.attribute(("http://www.w3.org/XML/1998/namespace", "lang"))
                        .or_else(|| node.attribute("lang")))
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let region = match lang.as_str() {
                    "zh-hk" | "zh-hant-hk" => "HK",
                    "zh-tw" | "zh-hant" | "zh-hant-tw" => "TC",
                    tag if tag == "zh" || tag.starts_with("zh-") => "SC",
                    tag if tag == "ko" || tag.starts_with("ko-") => "KR",
                    _ => "JP",
                };
                let fallback = format!("Noto Sans CJK {region}");
                if family_covers(db, &fallback, sample) {
                    families.insert(0, fallback);
                }
            }
            replacement.push_str("<tspan font-family=\"");
            replacement
                .push_str(&font_family_attr_value(&families).replace('&', "&amp;").replace('"', "&quot;"));
            replacement.push('"');
            if preserve_space
                || run_text.starts_with(char::is_whitespace)
                || run_text.ends_with(char::is_whitespace)
            {
                replacement.push_str(" xml:space=\"preserve\"");
            }
            replacement.push('>');
            replacement.push_str(&xml_escape_text(run_text));
            replacement.push_str("</tspan>");
        }
        replacements.push((range.start, range.end, replacement));
    }
    if replacements.is_empty() {
        return svg.to_string();
    }
    replacements.sort_by_key(|a| std::cmp::Reverse(a.0));
    let mut out = svg.to_string();
    for (start, end, text) in replacements {
        out.replace_range(start..end, &text);
    }
    out
}

pub fn prepare_svg_for_rendering(svg: &str) -> String {
    normalize_mixed_script_text(&normalize_font_family_aliases(
        &normalize_zero_dimension_bases(&materialize_css_transforms(
            &strip_property_rules_and_substitute_vars(&assign_animation_target_ids(svg)),
        )),
    ))
}

/// Normalize CSS system-font aliases that Chrome resolves through fontconfig.
/// Keep generic `sans-serif` untouched: existing tests depend on the renderer's
/// default generic-family behavior for plain sans-serif content.
pub fn normalize_font_family_aliases(svg: &str) -> String {
    use once_cell::sync::Lazy;
    use regex::{Captures, Regex};

    static FONT_FAMILY_ATTR_RE: Lazy<Regex> =
        Lazy::new(|| Regex::new(r#"font-family\s*=\s*("([^"]*)"|'([^']*)')"#).unwrap());
    static FONT_FAMILY_STYLE_RE: Lazy<Regex> =
        Lazy::new(|| Regex::new(r#"font-family\s*:\s*([^;]+)"#).unwrap());

    fn normalize_value(value: &str) -> Option<String> {
        let mut changed = false;
        let mut dropped_unavailable = false;
        let mut normalized = Vec::new();
        let mut seen = std::collections::HashSet::new();

        let families: Vec<&str> = value.split(',').collect();
        for (idx, family) in families.iter().enumerate() {
            let raw = family.trim();
            if raw.is_empty() {
                continue;
            }
            let unquoted = raw.trim_matches('"').trim_matches('\'');
            let has_later_helvetica = families[idx + 1..].iter().any(|family| {
                family
                    .trim()
                    .trim_matches('"')
                    .trim_matches('\'')
                    .eq_ignore_ascii_case("helvetica")
            });
            let canonical = match unquoted.to_ascii_lowercase().as_str() {
                "segoe ui" if idx + 1 < families.len() => {
                    changed = true;
                    dropped_unavailable = true;
                    continue;
                }
                "roboto" if has_later_helvetica => {
                    changed = true;
                    dropped_unavailable = true;
                    continue;
                }
                "helvetica" => {
                    changed = true;
                    "Arial"
                }
                "ui-sans-serif" | "system-ui" | "-apple-system" | "blinkmacsystemfont" => {
                    changed = true;
                    "Noto Sans"
                }
                "ui-monospace" | "sf mono" | "cascadia code" | "menlo" => {
                    changed = true;
                    "DejaVu Sans Mono"
                }
                _ => raw,
            };
            let key = canonical.to_ascii_lowercase();
            if seen.insert(key) {
                normalized.push(canonical.to_string());
            }
        }

        if dropped_unavailable {
            if let Some(family) = normalized.iter().find(|family| {
                !matches!(
                    family.to_ascii_lowercase().as_str(),
                    "serif" | "sans-serif" | "monospace" | "cursive" | "fantasy"
                )
            }) {
                return Some(family.clone());
            }
        }

        if changed && !normalized.is_empty() {
            Some(normalized.join(", "))
        } else {
            None
        }
    }

    let attr_replaced = FONT_FAMILY_ATTR_RE.replace_all(svg, |caps: &Captures| {
        let quoted = caps.get(1).map(|m| m.as_str()).unwrap_or_default();
        let value = caps
            .get(2)
            .or_else(|| caps.get(3))
            .map(|m| m.as_str())
            .unwrap_or_default();
        let quote = quoted.chars().next().unwrap_or('"');
        if let Some(value) = normalize_value(value) {
            format!("font-family={quote}{value}{quote}")
        } else {
            caps.get(0).unwrap().as_str().to_string()
        }
    });

    FONT_FAMILY_STYLE_RE
        .replace_all(&attr_replaced, |caps: &Captures| {
            let value = caps.get(1).map(|m| m.as_str()).unwrap_or_default();
            if let Some(value) = normalize_value(value) {
                format!("font-family: {value}")
            } else {
                caps.get(0).unwrap().as_str().to_string()
            }
        })
        .to_string()
}

/// Preflight diagnostics: features the renderer cannot honor, which would
/// otherwise produce silently-wrong frames. Used by the CLI (warnings,
/// `--strict` hard failure). String-level heuristics by design — cheap and
/// conservative (false positives possible from text content).
pub fn unsupported_feature_warnings(svg: &str) -> Vec<String> {
    let mut warnings = Vec::new();
    // Filter primitives (incl. feTurbulence/feImage/lighting) are implemented;
    // feTurbulence noise values may differ slightly from Blink's.
    if svg.contains("@keyframes") || svg.contains("animation:") || svg.contains("animation-name") {
        warnings.push(
            "CSS animations (@keyframes/animation) are only partially supported (subset); SMIL is fully evaluated"
                .to_string(),
        );
    }
    if svg.contains("foreignObject") {
        warnings.push("<foreignObject> content is dropped by the SVG converter".to_string());
    }
    // CSS transitions triggered by SMIL-driven value changes (direct
    // property animation and <set attributeName="class"> flips) ARE
    // evaluated by the transition engine. What still cannot be honored:
    let unsupported_transition_props = crate::transition::declared_properties(svg);
    if !unsupported_transition_props.is_empty() {
        warnings.push(format!(
            "CSS transitions on {} are not interpolable by the transition engine (supported: opacity/fill/stroke colors and widths, letter/word spacing, font-size, stop/flood properties, transform)",
            unsupported_transition_props.join(", ")
        ));
    }
    if svg.contains("<script")
        && !crate::transition::TransitionEngine::parse(svg).is_empty()
    {
        warnings.push(
            "CSS transitions driven by <script> are not evaluated (scripts are not executed)"
                .to_string(),
        );
    }
    for pat in [
        "accessKey(",
        "wallclock(",
        ".click",
        ".mouseover",
        ".mousedown",
        ".mouseup",
        "\"click\"",
        "\"mouseover\"",
        "\"mousedown\"",
        "\"mouseup\"",
        "\"focusin\"",
        "\"focusout\"",
    ] {
        if svg.contains(pat) {
            warnings.push(format!(
                "event-based SMIL condition \"{pat}\" cannot fire in offline rendering"
            ));
        }
    }
    warnings
}


/// Normalize zero-sized geometry bases for dimension animations.
///
/// Some SVGs animate `width`/`height`/`r` from 0 to a positive value.
/// In our transform-based runtime this can become non-renderable because
/// geometry with a zero base can collapse during path conversion.
///
/// This pass rewrites the element's base attribute to a positive reference
/// value inferred from animation targets, so frame-time scaling has a usable base.
pub fn normalize_zero_dimension_bases(svg: &str) -> String {
    use xmltree::{Element, XMLNode};

    fn parse_len(v: &str) -> Option<f64> {
        let s = v.trim();
        if s.is_empty() || s.ends_with('%') {
            return None;
        }
        let s = s.strip_suffix("px").unwrap_or(s).trim();
        s.parse::<f64>().ok()
    }

    fn infer_positive_target(anim: &Element) -> Option<f64> {
        let mut best = 0.0f64;

        if let Some(to) = anim.attributes.get("to").and_then(|v| parse_len(v)) {
            if to.is_finite() && to > best {
                best = to;
            }
        }

        if let Some(values) = anim.attributes.get("values") {
            for v in values.split(';') {
                if let Some(num) = parse_len(v) {
                    if num.is_finite() && num > best {
                        best = num;
                    }
                }
            }
        }

        if let Some(by) = anim.attributes.get("by").and_then(|v| parse_len(v)) {
            let from = anim
                .attributes
                .get("from")
                .and_then(|v| parse_len(v))
                .unwrap_or(0.0);
            let target = from + by;
            if target.is_finite() && target > best {
                best = target;
            }
        }

        if best > 0.0 {
            Some(best)
        } else {
            None
        }
    }

    fn has_target_href(anim: &Element) -> bool {
        if anim.attributes.contains_key("href") || anim.attributes.contains_key("xlink:href") {
            return true;
        }
        anim.attributes.keys().any(|k| k.ends_with(":href"))
    }

    fn normalize_element(elem: &mut Element, in_non_rendering_context: bool) {
        let is_non_rendering_context = in_non_rendering_context
            || matches!(
                elem.name.as_str(),
                "defs" | "clipPath" | "mask" | "pattern" | "marker"
            );

        for child in &mut elem.children {
            if let XMLNode::Element(child_elem) = child {
                normalize_element(child_elem, is_non_rendering_context);
            }
        }

        if is_non_rendering_context {
            return;
        }

        let mut max_targets: std::collections::HashMap<&'static str, (f64, f64)> =
            std::collections::HashMap::new();

        for child in &elem.children {
            let XMLNode::Element(anim) = child else {
                continue;
            };
            if anim.name != "animate" || has_target_href(anim) {
                continue;
            }

            let Some(attr_name) = anim.attributes.get("attributeName") else {
                continue;
            };

            let key: &'static str = match attr_name.as_str() {
                "width" => "width",
                "height" => "height",
                "r" => "r",
                _ => continue,
            };

            let Some(base_val) = elem.attributes.get(key).and_then(|v| parse_len(v)) else {
                continue;
            };
            if base_val.abs() > f64::EPSILON {
                continue;
            }

            let Some(target) = infer_positive_target(anim) else {
                continue;
            };

            max_targets
                .entry(key)
                .and_modify(|v| {
                    if target > v.0 {
                        v.0 = target;
                    }
                })
                .or_insert((target, base_val));
        }

        for (attr, (target, base_val)) in max_targets {
            elem.attributes.insert(attr.to_string(), target.to_string());
            elem.attributes
                .insert(format!("data-resmil-orig-{}", attr), base_val.to_string());
        }
    }

    let mut root = match Element::parse(svg.as_bytes()) {
        Ok(doc) => doc,
        Err(_) => return svg.to_string(),
    };

    normalize_element(&mut root, false);

    let mut out = Vec::new();
    if root.write(&mut out).is_err() {
        return svg.to_string();
    }
    String::from_utf8(out).unwrap_or_else(|_| svg.to_string())
}

#[cfg(test)]
mod tests {

    #[test]
    fn warns_about_unsupported_transition_property() {
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10">
          <style>#r { transition: width 1s linear; }</style>
          <rect id="r" width="5" height="5"/>
        </svg>"##;
        let warnings = super::unsupported_feature_warnings(svg);
        assert!(
            warnings.iter().any(|w| w.contains("width")),
            "expected an unsupported-property warning, got {warnings:?}"
        );
    }

    #[test]
    fn no_warning_for_supported_transition() {
        // SMIL-driven transitions on interpolable properties are evaluated
        // by the transition engine, so no diagnostic is owed.
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10">
          <style>#r { transition: opacity 1s linear; }</style>
          <rect id="r" width="5" height="5"/>
        </svg>"##;
        let warnings = super::unsupported_feature_warnings(svg);
        assert!(
            !warnings.iter().any(|w| w.contains("transition")),
            "supported transition should not warn, got {warnings:?}"
        );
    }

    #[test]
    fn warns_when_script_drives_transition() {
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10">
          <style>#r { transition: opacity 1s linear; }</style>
          <rect id="r" width="5" height="5"/>
          <script><![CDATA[document.querySelector('rect').style.opacity = 1;]]></script>
        </svg>"##;
        let warnings = super::unsupported_feature_warnings(svg);
        assert!(
            warnings.iter().any(|w| w.contains("<script>")),
            "expected a script-transition warning, got {warnings:?}"
        );
    }

    #[test]
    fn no_transition_warning_for_plain_svg() {
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10">
          <rect width="5" height="5"/>
        </svg>"##;
        assert!(super::unsupported_feature_warnings(svg).is_empty());
    }
    #[test]
    fn materializes_static_css_transform() {
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100">
          <style>#r { transform: translateX(40px); }</style>
          <rect id="r" x="10" y="40" width="20" height="20" fill="#000"/>
        </svg>"##;
        let out = super::prepare_svg_for_rendering(svg);
        assert!(
            out.contains(r#"transform="matrix(1,0,0,1,40,0)""#),
            "expected materialized matrix attribute, got: {out}"
        );
        assert!(
            !out.contains("translateX"),
            "stylesheet transform declaration should be removed: {out}"
        );
    }

    #[test]
    fn materializes_css_transform_with_origin() {
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100">
          <style>#r { transform: rotate(90deg); transform-origin: 50px 50px; }</style>
          <rect id="r" x="40" y="10" width="20" height="20" fill="#000"/>
        </svg>"##;
        let out = super::prepare_svg_for_rendering(svg);
        let start = out.find("matrix(").expect("matrix attribute present");
        let nums: Vec<f64> = out[start + 7..]
            .split(')')
            .next()
            .unwrap()
            .split(',')
            .map(|p| p.trim().parse().unwrap())
            .collect();
        assert_eq!(nums.len(), 6, "matrix values: {nums:?}");
        assert!((nums[4] - 100.0).abs() < 1e-6, "e should be 100, got {}", nums[4]);
        assert!(nums[5].abs() < 1e-6, "f should be 0, got {}", nums[5]);
    }

    #[test]
    fn keyframe_transforms_are_not_stripped() {
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100">
          <style>@keyframes slide { from { transform: translateX(0px); } to { transform: translateX(frame40px); } }
                 #r { animation: slide 1s linear; }</style>
          <rect id="r" x="10" y="40" width="20" height="20" fill="#000"/>
        </svg>"##;
        // Fix the deliberate placeholder above to a real length.
        let svg = svg.replace("frame40px", "40px");
        let out = super::prepare_svg_for_rendering(&svg);
        assert!(
            out.contains("transform: translateX(40px)"),
            "keyframe transform declarations must survive: {out}"
        );
    }

    #[test]
    fn property_rules_stripped_and_vars_substituted() {
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100">
          <style>@property --o { syntax: '<number>'; inherits: false; initial-value: 1; }
                 :root { --c: #0000ff; }
                 #r { fill: var(--c); }</style>
          <rect id="r" x="10" y="40" width="80" height="20"/>
        </svg>"##;
        let out = super::prepare_svg_for_rendering(svg);
        assert!(!out.contains("@property"), "@property must be stripped: {out}");
        assert!(out.contains("#0000ff"), "var() should be substituted: {out}");
        assert!(!out.contains("var(--c)"), "no var() should remain: {out}");
    }

    #[test]
    fn inline_style_vars_substituted() {
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10">
          <rect id="r" width="5" height="5" style="--c:#00ff00; fill:var(--c)"/>
        </svg>"##;
        let out = super::prepare_svg_for_rendering(svg);
        assert!(out.contains("fill:#00ff00"), "inline var() should resolve: {out}");
    }

    use super::*;

    #[test]
    fn normalize_zero_dimension_bases_skips_clippath_defs() {
        let svg = r#"
        <svg xmlns="http://www.w3.org/2000/svg">
          <defs>
            <clipPath id="c1">
              <circle cx="10" cy="10" r="0">
                <animate attributeName="r" to="20" dur="1s"/>
              </circle>
            </clipPath>
          </defs>
        </svg>
        "#;

        let out = normalize_zero_dimension_bases(svg);
        let doc = roxmltree::Document::parse(&out).expect("normalized svg parses");
        let circle = doc
            .descendants()
            .find(|n| n.is_element() && n.tag_name().name() == "circle")
            .expect("circle exists");
        assert_eq!(circle.attribute("r"), Some("0"));
        assert!(!out.contains("data-resmil-orig-r"));
    }

    #[test]
    fn normalize_zero_dimension_bases_keeps_regular_geometry_fix() {
        let svg = r#"
        <svg xmlns="http://www.w3.org/2000/svg">
          <rect x="0" y="0" width="0" height="10">
            <animate attributeName="width" to="120" dur="1s"/>
          </rect>
        </svg>
        "#;

        let out = normalize_zero_dimension_bases(svg);
        assert!(out.contains("width=\"120\""));
        assert!(out.contains("data-resmil-orig-width=\"0\""));
    }

    #[test]
    fn normalize_font_family_aliases_maps_system_ui_only() {
        let svg = r#"<svg>
          <text font-family="system-ui, -apple-system, sans-serif">System</text>
          <text font-family="Segoe UI, Arial, sans-serif">Segoe Fallback</text>
          <text style="font-family: 'Segoe UI', 'Roboto', 'Helvetica', sans-serif;">Code</text>
          <text font-family="sans-serif">Generic</text>
          <text style="font-family: system-ui, monospace; font-size: 12px">Styled</text>
        </svg>"#;

        let out = normalize_font_family_aliases(svg);
        assert!(out.contains("font-family=\"Noto Sans, sans-serif\""));
        assert!(out.contains("font-family=\"Arial\""));
        assert!(out.contains("font-family: Arial"));
        assert!(out.contains("font-family=\"sans-serif\""));
        assert!(out.contains("font-family: Noto Sans, monospace"));
    }

    #[test]
    fn mixed_script_runs_split_by_script() {
        let runs = super::split_script_runs("Frame में क़ैद Light");
        let scripts: Vec<_> = runs.iter().map(|(s, _)| *s).collect();
        assert_eq!(
            scripts,
            vec![
                super::RunScript::Latin,
                super::RunScript::Devanagari,
                super::RunScript::Latin,
            ],
            "runs: {runs:?}"
        );
        // Latin+digits and pure scripts stay single-run.
        assert_eq!(super::split_script_runs("Frame 123").len(), 1);
        assert_eq!(super::split_script_runs("में क़ैद").len(), 1);
        assert_eq!(super::split_script_runs("plain").len(), 1);
    }

    #[test]
    fn mixed_script_text_wrapped_in_tspans_preserving_siblings() {
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="400" height="100">
          <text x="10" y="50" font-family="Noto Sans Devanagari, Noto Sans, sans-serif" font-size="40" fill="#000">Frame में<animate attributeName="opacity" values="0;1" dur="1s"/></text>
        </svg>"##;
        let out = super::normalize_mixed_script_text(svg);
        // Latin and Devanagari runs are now in separate generated tspans.
        assert!(out.matches("<tspan").count() >= 2, "expected split tspans: {out}");
        assert!(out.contains("Frame"), "latin run preserved: {out}");
        assert!(out.contains("में"), "devanagari run preserved: {out}");
        // SMIL sibling untouched.
        assert!(out.contains("<animate attributeName=\"opacity\""), "animate preserved: {out}");
        // Parent presentation attributes untouched.
        assert!(out.contains(r#"font-size="40""#), "parent attrs preserved: {out}");
        // Reordering: whichever families this host has, a covering family
        // must lead each run's list if one was declared. On hosts with
        // Noto Sans Devanagari + Noto Sans both installed, the Devanagari
        // run leads with Noto Sans Devanagari and the Latin run does not.
        let db = super::system_fontdb();
        if super::family_covers(db, "Noto Sans Devanagari", 'म')
            && super::family_covers(db, "Noto Sans", 'F')
        {
            assert!(
                out.contains("font-family=\"'Noto Sans Devanagari', 'Noto Sans', sans-serif\""),
                "devanagari run should lead with its covering family: {out}"
            );
            assert!(
                out.contains("font-family=\"'Noto Sans'")
                    && out.contains(", sans-serif, 'Noto Sans Devanagari'\""),
                "latin run should lead with latin-covering families: {out}"
            );
        }
        // Idempotent: generated tspans are single-script, second pass is a no-op.
        assert_eq!(super::normalize_mixed_script_text(&out), out);
    }

    #[test]
    fn single_script_text_is_byte_identical() {
        for svg in [
            r##"<svg xmlns="http://www.w3.org/2000/svg"><text font-family="Noto Sans Devanagari, Noto Sans">में क़ैद</text></svg>"##,
            r##"<svg xmlns="http://www.w3.org/2000/svg"><text>Frame Light 123</text></svg>"##,
            r##"<svg xmlns="http://www.w3.org/2000/svg"><text><tspan>Frame</tspan><tspan>में</tspan></text></svg>"##,
        ] {
            assert_eq!(super::normalize_mixed_script_text(svg), svg);
        }
    }

    #[test]
    fn mixed_script_in_nested_tspan_and_no_family() {
        // No declared font-family: synthesized list still isolates the runs.
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="400" height="100"><text x="10" y="50" font-size="40">Frame <tspan font-weight="700">में Light</tspan></text></svg>"##;
        let out = super::normalize_mixed_script_text(svg);
        assert!(out.matches("<tspan").count() >= 3, "expected nested + generated tspans: {out}");
        assert!(out.contains(r#"font-weight="700""#), "nested tspan attrs preserved: {out}");
        assert!(out.contains("font-family="), "synthesized font-family expected: {out}");
    }
}

/// Helper to set opacity of a node (Group or Path) in usvg 0.45
pub fn set_node_opacity(_node: &mut crate::usvg::Node, _opacity: f64) {}

/// Precomputed arc-length parametrization of a motion path.
/// Building this once at parse time avoids rebuilding the BezPath and
/// re-measuring every segment on every frame (the old per-frame cost of
/// `sample_point_on_path`).
#[derive(Debug)]
pub struct MotionPathData {
    pub bez: kurbo::BezPath,
    pub seg_lens: Vec<f64>,
    pub total_len: f64,
}

impl MotionPathData {
    pub fn new(path_els: &[kurbo::PathEl]) -> Self {
        use kurbo::ParamCurveArclen;
        let bez = kurbo::BezPath::from_vec(path_els.to_vec());
        let seg_lens: Vec<f64> = bez.segments().map(|seg| seg.arclen(0.1)).collect();
        let total_len = seg_lens.iter().sum();
        Self {
            bez,
            seg_lens,
            total_len,
        }
    }

    /// Sample (x, y, tangent_angle_degrees) at arc-length progress 0.0..=1.0.
    pub fn sample(&self, progress: f64) -> (f64, f64, f64) {
        use kurbo::{ParamCurve, ParamCurveArclen};
        if self.total_len <= 0.0 {
            return (0.0, 0.0, 0.0);
        }
        let target_len = progress.clamp(0.0, 1.0) * self.total_len;
        let mut accumulated = 0.0;
        for (seg, &seg_len) in self.bez.segments().zip(self.seg_lens.iter()) {
            if accumulated + seg_len >= target_len {
                let local_len = target_len - accumulated;
                let local_progress = if seg_len > 0.0 {
                    seg.inv_arclen(local_len.clamp(0.0, seg_len), 0.01)
                } else {
                    0.0
                };
                let point = seg.eval(local_progress);
                let t0 = (local_progress - 0.001).max(0.0);
                let t1 = (local_progress + 0.001).min(1.0);
                let tangent = seg.eval(t1) - seg.eval(t0);
                let angle = tangent.y.atan2(tangent.x).to_degrees();
                return (point.x, point.y, angle);
            }
            accumulated += seg_len;
        }
        if let Some(last_seg) = self.bez.segments().last() {
            let point = last_seg.eval(1.0);
            return (point.x, point.y, 0.0);
        }
        (0.0, 0.0, 0.0)
    }
}

/// Sample a point on a path at a given progress (0.0 to 1.0)
/// Returns (x, y, tangent_angle) where tangent_angle is the direction of travel.
/// Prefer `MotionPathData` for per-frame use; this rebuilds lengths each call.
pub fn sample_point_on_path(path_els: &[kurbo::PathEl], progress: f64) -> (f64, f64, f64) {
    MotionPathData::new(path_els).sample(progress)
}
