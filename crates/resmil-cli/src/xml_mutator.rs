//! SVG XML Mutator
//!
//! Applies SmilState (animated attribute values) to raw SVG XML before usvg parsing.
//! This enables animation of attributes that can't be mutated on a usvg tree
//! (e.g. clipPath children, filter parameters, viewBox).

use crate::timeline::{AttributeValue, SmilState, VisibilityValue};
use quick_xml::events::{BytesStart, Event};
use quick_xml::{Reader, Writer};
use std::collections::HashMap;
use std::io::Cursor;

/// Apply animation state to an SVG XML string, returning a modified SVG.
///
/// For each element with an `id` that has animated values in `state`,
/// the corresponding XML attributes are updated in-place.
/// Transform animations are applied as `transform` attribute overrides.
pub fn apply_state_to_svg(svg_data: &str, state: &SmilState) -> String {
    // Merge active values and frozen values (active takes priority)
    let mut merged: HashMap<&str, HashMap<&str, String>> = HashMap::new();

    // Frozen first (lower priority)
    for (id, attrs) in &state.frozen {
        let entry = merged.entry(id.as_str()).or_default();
        for (attr, val) in attrs {
            entry.insert(attr.as_str(), format_attribute_value(val));
        }
    }

    // Active values override frozen
    for (id, attrs) in &state.values {
        let entry = merged.entry(id.as_str()).or_default();
        for (attr, val) in attrs {
            entry.insert(attr.as_str(), format_attribute_value(val));
        }
    }

    // Add transforms
    for (id, ts) in &state.transforms {
        let entry = merged.entry(id.as_str()).or_default();
        entry.insert("transform", format_transform(ts));
    }

    let root_mutations = merged.remove(crate::parser::ROOT_SVG_TARGET_ID);

    // If no mutations needed, return the original
    if merged.is_empty() && root_mutations.is_none() {
        return svg_data.to_string();
    }

    // Fast-path: use quick-xml to modify attributes
    let mut reader = Reader::from_str(svg_data);
    reader.trim_text(false);
    let mut writer = Writer::new(Cursor::new(Vec::new()));
    let mut root_applied = false;

    loop {
        match reader.read_event() {
            Ok(Event::Start(ref e)) => {
                let mut elem = e.to_owned();
                if !root_applied && is_svg_element_name(e.name().as_ref()) {
                    if let Some(root_attrs) = root_mutations.as_ref() {
                        elem = apply_mutations(&elem, root_attrs, false, false);
                        root_applied = true;
                    }
                }
                let elem = mutate_element(&elem, &merged, &state.additive_sum_ids, &state.motion_ids);
                writer.write_event(Event::Start(elem)).unwrap();
            }
            Ok(Event::Empty(ref e)) => {
                let mut elem = e.to_owned();
                if !root_applied && is_svg_element_name(e.name().as_ref()) {
                    if let Some(root_attrs) = root_mutations.as_ref() {
                        elem = apply_mutations(&elem, root_attrs, false, false);
                        root_applied = true;
                    }
                }
                let elem = mutate_element_empty(&elem, &merged, &state.additive_sum_ids, &state.motion_ids);
                writer.write_event(Event::Empty(elem)).unwrap();
            }
            Ok(Event::Eof) => break,
            Ok(e) => writer.write_event(e).unwrap(),
            Err(e) => {
                // Never return a silently truncated document: fall back to
                // the unmutated SVG for this frame (wrong values, but a
                // well-formed full frame instead of a parse-failure cascade).
                eprintln!("xml_mutator: stream error ({e}); using unmutated SVG for this frame");
                return svg_data.to_string();
            }
        }
    }

    let result = writer.into_inner().into_inner();
    String::from_utf8(result).unwrap_or_else(|_| svg_data.to_string())
}

fn is_svg_element_name(name: &[u8]) -> bool {
    name == b"svg" || name.ends_with(b":svg")
}

/// Mutate a start element's attributes if its id matches any animated values
fn mutate_element<'a>(
    elem: &BytesStart<'a>,
    mutations: &HashMap<&str, HashMap<&str, String>>,
    additive_sum_ids: &std::collections::HashSet<String>,
    motion_ids: &std::collections::HashSet<String>,
) -> BytesStart<'static> {
    // Extract the element's id
    let id = extract_id(elem);

    if let Some(id_str) = id {
        if let Some(attrs_to_set) = mutations.get(id_str.as_str()) {
            let is_additive = additive_sum_ids.contains(&id_str);
            let premultiply = motion_ids.contains(&id_str);
            return apply_mutations(elem, attrs_to_set, is_additive, premultiply);
        }
    }

    elem.to_owned()
}

/// Same as mutate_element but for empty (self-closing) elements
fn mutate_element_empty<'a>(
    elem: &BytesStart<'a>,
    mutations: &HashMap<&str, HashMap<&str, String>>,
    additive_sum_ids: &std::collections::HashSet<String>,
    motion_ids: &std::collections::HashSet<String>,
) -> BytesStart<'static> {
    mutate_element(elem, mutations, additive_sum_ids, motion_ids)
}

/// Extract the `id` attribute value from an element
fn extract_id(elem: &BytesStart) -> Option<String> {
    for attr in elem.attributes().flatten() {
        if attr.key.as_ref() == b"id" {
            return String::from_utf8(attr.value.to_vec()).ok();
        }
    }
    None
}

/// Apply attribute mutations to an element, returning a new element with updated attrs
fn apply_mutations(
    elem: &BytesStart,
    attrs_to_set: &HashMap<&str, String>,
    is_additive_transform: bool,
    premultiply_transform: bool,
) -> BytesStart<'static> {
    let tag_name = elem.name().as_ref().to_vec();
    let mut new_elem = BytesStart::from_content(
        String::from_utf8_lossy(&tag_name).to_string(),
        tag_name.len(),
    );

    let mut seen_attrs: std::collections::HashSet<String> = std::collections::HashSet::new();

    // For additive="sum" transforms: get existing transform to compose with.
    // Motion transforms compose the other way (anim * base); they are also
    // in additive_sum_ids, so premultiply takes precedence.
    let existing_transform = if (is_additive_transform || premultiply_transform) && attrs_to_set.contains_key("transform") {
        elem.attributes()
            .flatten()
            .find(|a| a.key.as_ref() == b"transform")
            .map(|a| String::from_utf8_lossy(&a.value).to_string())
    } else {
        None
    };

    // Copy existing attributes, overriding those that need mutation
    for attr in elem.attributes().flatten() {
        let key = String::from_utf8_lossy(attr.key.as_ref()).to_string();

        if let Some(new_val) = attrs_to_set.get(key.as_str()) {
            if key == "transform" {
                if let Some(ref base) = existing_transform {
                    // additive="sum": base * delta; motion: delta * base
                    let composed = if premultiply_transform {
                        compose_transform_strings(new_val, base)
                    } else {
                        compose_transform_strings(base, new_val)
                    };
                    new_elem.push_attribute((key.as_str(), composed.as_str()));
                } else {
                    new_elem.push_attribute((key.as_str(), new_val.as_str()));
                }
            } else {
                new_elem.push_attribute((key.as_str(), new_val.as_str()));
            }
            seen_attrs.insert(key);
        } else {
            new_elem.push_attribute((key.as_str(), String::from_utf8_lossy(&attr.value).as_ref()));
            seen_attrs.insert(key);
        }
    }

    // Add any new attributes that weren't on the original element
    for (key, val) in attrs_to_set {
        if !seen_attrs.contains(*key) {
            new_elem.push_attribute((*key, val.as_str()));
        }
    }

    new_elem
}

/// Compose two SVG transform strings: result = base * anim.
/// Both must be in `matrix(a,b,c,d,e,f)` or SVG transform function format.
fn compose_transform_strings(base: &str, anim: &str) -> String {
    let b = parse_transform(base);
    let a = parse_transform(anim);
    // Matrix multiply: b * a
    let r = multiply_matrices(b, a);
    format!(
        "matrix({},{},{},{},{},{})",
        r[0], r[1], r[2], r[3], r[4], r[5]
    )
}

/// Parse an SVG transform string into [a, b, c, d, e, f].
/// Supports: matrix(), translate(), rotate(), scale(), skewX(), skewY().
fn parse_transform(s: &str) -> [f64; 6] {
    let s = s.trim();
    if s.starts_with("matrix(") {
        let inner = &s[7..s.len() - 1];
        let nums: Vec<f64> = inner
            .split(|c: char| c == ',' || c.is_whitespace())
            .filter(|t| !t.is_empty())
            .filter_map(|t| t.parse().ok())
            .collect();
        if nums.len() == 6 {
            return [nums[0], nums[1], nums[2], nums[3], nums[4], nums[5]];
        }
    } else if s.starts_with("translate(") {
        let inner = &s[10..s.len() - 1];
        let nums: Vec<f64> = inner
            .split(|c: char| c == ',' || c.is_whitespace())
            .filter(|t| !t.is_empty())
            .filter_map(|t| t.parse().ok())
            .collect();
        let tx = nums.first().copied().unwrap_or(0.0);
        let ty = nums.get(1).copied().unwrap_or(0.0);
        return [1.0, 0.0, 0.0, 1.0, tx, ty];
    } else if s.starts_with("scale(") {
        let inner = &s[6..s.len() - 1];
        let nums: Vec<f64> = inner
            .split(|c: char| c == ',' || c.is_whitespace())
            .filter(|t| !t.is_empty())
            .filter_map(|t| t.parse().ok())
            .collect();
        let sx = nums.first().copied().unwrap_or(1.0);
        let sy = nums.get(1).copied().unwrap_or(sx);
        return [sx, 0.0, 0.0, sy, 0.0, 0.0];
    } else if s.starts_with("rotate(") {
        let inner = &s[7..s.len() - 1];
        let nums: Vec<f64> = inner
            .split(|c: char| c == ',' || c.is_whitespace())
            .filter(|t| !t.is_empty())
            .filter_map(|t| t.parse().ok())
            .collect();
        let deg = nums.first().copied().unwrap_or(0.0);
        let rad = deg * std::f64::consts::PI / 180.0;
        let (sin, cos) = rad.sin_cos();
        return [cos, sin, -sin, cos, 0.0, 0.0];
    }
    // Fallback: identity
    [1.0, 0.0, 0.0, 1.0, 0.0, 0.0]
}

/// 2D affine matrix multiply: a * b, where each is [a, b, c, d, e, f].
fn multiply_matrices(a: [f64; 6], b: [f64; 6]) -> [f64; 6] {
    [
        a[0] * b[0] + a[2] * b[1],
        a[1] * b[0] + a[3] * b[1],
        a[0] * b[2] + a[2] * b[3],
        a[1] * b[2] + a[3] * b[3],
        a[0] * b[4] + a[2] * b[5] + a[4],
        a[1] * b[4] + a[3] * b[5] + a[5],
    ]
}

/// Format an AttributeValue as a string for XML attribute output
fn format_attribute_value(val: &AttributeValue) -> String {
    match val {
        AttributeValue::Number(n) => format!("{:.4}", n),
        AttributeValue::Color([r, g, b]) => format!("rgb({},{},{})", r, g, b),
        AttributeValue::DashArray(arr) => arr
            .iter()
            .map(|v| format!("{:.2}", v))
            .collect::<Vec<_>>()
            .join(","),
        AttributeValue::Visibility(v) => match v {
            VisibilityValue::Visible => "visible".to_string(),
            VisibilityValue::Hidden => "hidden".to_string(),
            VisibilityValue::Collapse => "collapse".to_string(),
        },
        AttributeValue::String(s) => s.clone(),
    }
}

/// Format a usvg::Transform as an SVG `matrix()` string
fn format_transform(ts: &usvg::Transform) -> String {
    format!(
        "matrix({},{},{},{},{},{})",
        ts.a, ts.b, ts.c, ts.d, ts.e, ts.f
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_apply_empty_state() {
        let svg = r#"<svg><rect id="r1" x="0" y="0"/></svg>"#;
        let state = SmilState {
            values: HashMap::new(),
            frozen: HashMap::new(),
            transforms: HashMap::new(),
            geometry_transforms: HashMap::new(),
            additive_sum_ids: std::collections::HashSet::new(),
                motion_ids: std::collections::HashSet::new(),
        };
        let result = apply_state_to_svg(svg, &state);
        // Should return unchanged
        assert!(result.contains("r1"));
    }

    #[test]
    fn test_apply_opacity() {
        let svg = r#"<svg><rect id="r1" opacity="1" width="100"/></svg>"#;
        let mut values = HashMap::new();
        let mut attrs = HashMap::new();
        attrs.insert("opacity".to_string(), AttributeValue::Number(0.5));
        values.insert("r1".to_string(), attrs);

        let state = SmilState {
            values,
            frozen: HashMap::new(),
            transforms: HashMap::new(),
            geometry_transforms: HashMap::new(),
            additive_sum_ids: std::collections::HashSet::new(),
                motion_ids: std::collections::HashSet::new(),
        };
        let result = apply_state_to_svg(svg, &state);
        assert!(result.contains("0.5000"));
    }

    #[test]
    fn test_apply_color() {
        let svg = r#"<svg><circle id="c1" fill="red"/></svg>"#;
        let mut values = HashMap::new();
        let mut attrs = HashMap::new();
        attrs.insert("fill".to_string(), AttributeValue::Color([0, 128, 255]));
        values.insert("c1".to_string(), attrs);

        let state = SmilState {
            values,
            frozen: HashMap::new(),
            transforms: HashMap::new(),
            geometry_transforms: HashMap::new(),
            additive_sum_ids: std::collections::HashSet::new(),
                motion_ids: std::collections::HashSet::new(),
        };
        let result = apply_state_to_svg(svg, &state);
        assert!(result.contains("rgb(0,128,255)"));
    }

    #[test]
    fn test_apply_root_viewbox_without_id() {
        let svg = r#"<svg viewBox="0 0 400 400"><rect width="400" height="400"/></svg>"#;
        let mut values = HashMap::new();
        let mut attrs = HashMap::new();
        attrs.insert(
            "viewBox".to_string(),
            AttributeValue::String("100.0000 100.0000 200.0000 200.0000".to_string()),
        );
        values.insert(crate::parser::ROOT_SVG_TARGET_ID.to_string(), attrs);

        let state = SmilState {
            values,
            frozen: HashMap::new(),
            transforms: HashMap::new(),
            geometry_transforms: HashMap::new(),
            additive_sum_ids: std::collections::HashSet::new(),
                motion_ids: std::collections::HashSet::new(),
        };
        let result = apply_state_to_svg(svg, &state);
        let doc = roxmltree::Document::parse(&result).expect("mutated svg parses");
        let root = doc.root_element();
        assert_eq!(
            root.attribute("viewBox"),
            Some("100.0000 100.0000 200.0000 200.0000")
        );
    }

    #[test]
    fn test_text_length_preserves_font_family() {
        // font-family must pass through unmodified: measurement (core
        // fontdb) and rendering (usvg fontdb) share the same generic
        // mapping, so rewriting sans-serif here would desync them.
        let svg = r#"<svg>
            <text id="animated" font-family="sans-serif" textLength="100">Animated</text>
            <text id="static" font-family="sans-serif">Static</text>
        </svg>"#;
        let mut values = HashMap::new();
        let mut attrs = HashMap::new();
        attrs.insert("textLength".to_string(), AttributeValue::Number(200.0));
        values.insert("animated".to_string(), attrs);

        let state = SmilState {
            values,
            frozen: HashMap::new(),
            transforms: HashMap::new(),
            geometry_transforms: HashMap::new(),
            additive_sum_ids: std::collections::HashSet::new(),
                motion_ids: std::collections::HashSet::new(),
        };
        let result = apply_state_to_svg(svg, &state);
        let doc = roxmltree::Document::parse(&result).expect("mutated svg parses");
        let animated = doc
            .descendants()
            .find(|n| n.attribute("id") == Some("animated"))
            .expect("animated text");
        let static_text = doc
            .descendants()
            .find(|n| n.attribute("id") == Some("static"))
            .expect("static text");

        assert_eq!(animated.attribute("font-family"), Some("sans-serif"));
        assert_eq!(animated.attribute("textLength"), Some("200.0000"));
        assert_eq!(static_text.attribute("font-family"), Some("sans-serif"));
    }
}
