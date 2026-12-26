//! Animation Handlers Router

pub mod dimension;
pub mod draw;
pub mod fade;
pub mod highlight;
pub mod morph;
pub mod motion;
pub mod pan;
pub mod points;
pub mod rotate;
pub mod scale;
pub mod set;
pub mod skew;
pub mod viewbox;

use crate::attributes::extract_smil_attrs;
use crate::easing::parse_easing;
use crate::schema::{
    GenericColorParams, GenericNumberParams, GenericStringParams, Primitive,
};
use roxmltree::Node;

/// Cache-friendly keyTimes when the animation does not specify any.
fn default_key_times(n: usize) -> Vec<f64> {
    if n > 1 {
        let step = 1.0 / (n - 1) as f64;
        (0..n).map(|i| i as f64 * step).collect()
    } else {
        vec![0.0, 1.0]
    }
}

const GENERIC_NUMBER_ATTRS: &[&str] = &[
    "stroke-width",
    "letter-spacing",
    "word-spacing",
    "stop-opacity",
    "flood-opacity",
    "x1",
    "y1",
    "x2",
    "y2",
    "fx",
    "fy",
    // filter primitive parameters
    "stdDeviation",
    "radius",
    "scale",
    "bias",
    "dx",
    "dy",
    "seed",
    "numOctaves",
    "surfaceScale",
    "diffuseConstant",
    "specularConstant",
    "specularExponent",
    "azimuth",
    "elevation",
    "limitingConeAngle",
    "pointsAtX",
    "pointsAtY",
    "pointsAtZ",
    // marker geometry
    "refX",
    "refY",
    "markerWidth",
    "markerHeight",
];
const GENERIC_COLOR_ATTRS: &[&str] = &["stop-color", "flood-color", "lighting-color"];
const GENERIC_STRING_ATTRS: &[&str] = &["href", "xlink:href", "kernelMatrix", "startOffset"];

fn generic_default_number(attr: &str) -> f64 {
    match attr {
        "stroke-width" | "stop-opacity" | "flood-opacity" => 1.0,
        _ => 0.0,
    }
}

/// Generic attribute routing: any attribute Blink can animate that the
/// specialized handlers don't cover. These primitives are applied via the
/// XML-mutation fallback (scene classification rejects retained rendering),
/// where usvg re-parses the mutated attribute — correct for arbitrary
/// presentation attributes, gradient geometry, and filter parameters.
fn route_generic(
    node: Node,
    attr_name: &str,
    target_id: &str,
) -> Option<Primitive> {
    let smil = extract_smil_attrs(&node);
    let easing = parse_easing(&smil);
    let key_times_of = |n: usize| smil.key_times.clone().unwrap_or_else(|| default_key_times(n));
    let target = target_element_of(node);
    if GENERIC_NUMBER_ATTRS.contains(&attr_name) {
        let parse_num = |v: &str| v.trim().trim_end_matches("px").parse::<f64>().ok();
        let mut values: Vec<f64> = Vec::new();
        if let Some(vals) = &smil.values {
            values = vals.iter().map(|v| parse_num(v).unwrap_or(0.0)).collect();
        } else if let (Some(from), Some(to)) = (&smil.from, &smil.to) {
            values = vec![
                parse_num(from).unwrap_or(0.0),
                parse_num(to).unwrap_or(0.0),
            ];
        } else if let Some(by) = &smil.by {
            let from_v = smil
                .from
                .as_ref()
                .and_then(|f| parse_num(f))
                .or_else(|| {
                    target
                        .and_then(|t| t.attribute(attr_name))
                        .and_then(&parse_num)
                })
                .unwrap_or_else(|| generic_default_number(attr_name));
            values = vec![from_v, from_v + parse_num(by).unwrap_or(0.0)];
        } else if let Some(to) = &smil.to {
            let base = target
                .and_then(|t| t.attribute(attr_name))
                .and_then(&parse_num)
                .unwrap_or_else(|| generic_default_number(attr_name));
            values = vec![base, parse_num(to).unwrap_or(0.0)];
        }
        if values.len() < 2 {
            return None;
        }
        let n = values.len();
        return Some(Primitive::GenericNumber(GenericNumberParams {
            target_id: target_id.to_string(),
            attribute_name: attr_name.to_string(),
            values,
            key_times: key_times_of(n),
            easing,
            additive_val: smil.additive == "sum",
            accumulate_val: smil.accumulate == "sum",
            smil: Box::new(smil),
        }));
    }
    if GENERIC_COLOR_ATTRS.contains(&attr_name) {
        let mut values: Vec<[u8; 3]> = Vec::new();
        if let Some(vals) = &smil.values {
            values = crate::utils::parse_color_list(vals);
        } else if let (Some(from), Some(to)) = (&smil.from, &smil.to) {
            values = crate::utils::parse_color_list(&[from.clone(), to.clone()]);
        } else if let Some(to) = &smil.to {
            let base = target
                .and_then(|t| t.attribute(attr_name))
                .map(|s| s.to_string())
                .unwrap_or_else(|| "#000000".to_string());
            values = crate::utils::parse_color_list(&[base, to.clone()]);
        } else if let Some(by) = &smil.by {
            let base = smil.from.clone().unwrap_or_else(|| {
                target
                    .and_then(|t| t.attribute(attr_name))
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| "#000000".to_string())
            });
            values = crate::utils::parse_color_list(&[base, by.clone()]);
        }
        if values.len() < 2 {
            return None;
        }
        let n = values.len();
        return Some(Primitive::GenericColor(GenericColorParams {
            target_id: target_id.to_string(),
            attribute_name: attr_name.to_string(),
            values,
            key_times: key_times_of(n),
            easing,
            smil: Box::new(smil),
        }));
    }
    if GENERIC_STRING_ATTRS.contains(&attr_name) {
        let mut values: Vec<String> = Vec::new();
        if let Some(vals) = &smil.values {
            values = vals.clone();
        } else if let (Some(from), Some(to)) = (&smil.from, &smil.to) {
            values = vec![from.clone(), to.clone()];
        } else if let Some(to) = &smil.to {
            let base = target
                .and_then(|t| t.attribute(attr_name))
                .unwrap_or("")
                .to_string();
            values = vec![base, to.clone()];
        } else if let Some(from) = &smil.from {
            values = vec![from.clone()];
        }
        if values.is_empty() {
            return None;
        }
        let n = values.len();
        return Some(Primitive::GenericString(GenericStringParams {
            target_id: target_id.to_string(),
            attribute_name: attr_name.to_string(),
            values,
            key_times: key_times_of(n),
            easing,
            smil: Box::new(smil),
        }));
    }
    None
}

/// Parent elements whose animated attributes are not geometry of a rendered
/// shape: gradient/filter/stop/pattern primitives. For these, even
/// otherwise-specialized attributes (width, x, cx…) must go generic so the
/// XML fallback writes the attribute itself instead of a transform delta.
fn parent_is_generic_context(node: Node) -> bool {
    node.parent_element().is_some_and(|p| {
        let tag = p.tag_name().name();
        tag.contains("Gradient")
            || tag == "stop"
            || tag == "pattern"
            || tag == "filter"
            || tag == "marker"
            || tag.starts_with("fe")
    })
}

/// The element an animation node targets: its href/xlink:href target when
/// present, otherwise its parent element.
pub(crate) fn target_element_of<'a>(node: Node<'a, 'a>) -> Option<Node<'a, 'a>> {
    let href = node
        .attribute("href")
        .or_else(|| node.attribute(("http://www.w3.org/1999/xlink", "href")));
    if let Some(h) = href {
        let id = h.trim_start_matches('#');
        if !id.is_empty() {
            if let Some(t) = node
                .document()
                .root()
                .descendants()
                .find(|n| n.is_element() && n.attribute("id") == Some(id))
            {
                return Some(t);
            }
        }
    }
    node.parent_element()
}

/// Args of `func(...)` in the target element's base `transform` attribute,
/// for to-only/by-only animations whose `from` is the underlying value.
pub(crate) fn base_transform_function(
    node: Node,
    func: &str,
) -> Option<Vec<f64>> {
    let target = target_element_of(node)?;
    let transform = target.attribute("transform")?;
    crate::utils::transform_function_args(transform, func)
}

/// Route an animation element to the appropriate handler
pub fn route_animation(
    node: Node,
    tag_name: &str,
    attr_name: Option<&str>,
    target_id: &str,
) -> Option<Primitive> {
    // Blink ignores SMIL animation of the `style` attribute entirely
    // (measured in Chrome 159: computed style does not change for
    // <set>/<animate attributeName="style">). Match it instead of applying
    // the value through the XML fallback.
    if attr_name == Some("style") {
        return None;
    }

    // 1. SET
    if tag_name == "set" {
        return set::handle_set(node, target_id, 0.0, 0.0, None);
    }

    // 2. AnimateTransform
    if tag_name == "animateTransform" {
        let type_attr = node.attribute("type").unwrap_or("translate");
        return match type_attr {
            "scale" => scale::handle_scale(node, target_id, 0.0, 0.0, None),
            "rotate" => rotate::handle_rotate(node, target_id, 0.0, 0.0, None),
            "skewX" => skew::handle_skew(node, target_id, "x", 0.0, 0.0, None),
            "skewY" => skew::handle_skew(node, target_id, "y", 0.0, 0.0, None),
            "translate" => pan::handle_pan(node, target_id, 0.0, 0.0, None),
            _ => None,
        };
    }

    // 3. Attribute animations via <animate>
    if let Some(name) = attr_name {
        // Gradient/filter/stop targets: generic (XML-fallback) routing wins
        // over specialized handlers (transform-delta tricks are meaningless
        // for paint-server/filter geometry attributes).
        if parent_is_generic_context(node) {
            if let Some(p) = route_generic(node, name, target_id) {
                return Some(p);
            }
        }
        match name {
            "opacity" | "fill-opacity" | "stroke-opacity" => {
                return fade::handle_opacity(node, target_id, 0.0, 0.0, None);
            }
            "fill" | "stroke" | "color" => {
                return highlight::handle_highlight(node, target_id, 0.0, 0.0, None);
            }
            "stroke-dashoffset" | "stroke-dasharray" => {
                return draw::handle_draw(node, target_id, 0.0, 0.0, None);
            }
            "width" | "height" | "x" | "y" | "cx" | "cy" | "r" | "rx" | "ry" | "font-size"
            | "textLength" => {
                return dimension::handle_dimension(node, target_id, 0.0, 0.0, None);
            }
            "d" => {
                return morph::handle_morph(node, target_id, 0.0, 0.0, None);
            }
            "points" => {
                return points::handle_points(node, target_id, 0.0, 0.0, None);
            }
            "viewBox" => {
                return viewbox::handle_viewbox(node, target_id, 0.0, 0.0, None);
            }
            _ => {
                // Generic fallback: stroke-width, stop-color, filter
                // parameters (stdDeviation/dx/dy/…), href, gradient
                // geometry (x1/y1/…), light attributes, etc.
                // attributeType="CSS" properties share these names and are
                // routed identically (Blink resolves them to the same
                // presentation attributes for the supported subset).
                return route_generic(node, name, target_id);
            }
        }
    }

    // 4. AnimateMotion
    if tag_name == "animateMotion" {
        return motion::handle_motion(node, target_id, 0.0, 0.0, None);
    }

    None
}
