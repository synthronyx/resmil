use crate::attributes::extract_smil_attrs;
use crate::easing::parse_easing;
use crate::schema::{Primitive, ViewBoxParams};
use roxmltree::Node;

/// Handle `viewBox` attribute animation
pub fn handle_viewbox(
    node: Node,
    target_id: &str,
    _start_ms: f64,
    _dur_ms: f64,
    _viewbox: Option<&str>,
) -> Option<Primitive> {
    let smil = extract_smil_attrs(&node);
    let easing = parse_easing(&smil);

    let mut vb_values: Vec<[f64; 4]> = Vec::new();

    // Handle 'values' attribute
    if let Some(ref vals) = smil.values {
        for v in vals {
            if let Some(vb) = parse_viewbox(v.trim()) {
                vb_values.push(vb);
            }
        }
    }
    // Handle 'from/to'
    else if let (Some(from), Some(to)) = (&smil.from, &smil.to) {
        if let (Some(f), Some(t)) = (parse_viewbox(from), parse_viewbox(to)) {
            vb_values.push(f);
            vb_values.push(t);
        }
    }
    // Handle 'to' only (read base from parent)
    else if let Some(ref to) = smil.to {
        let base_str = node
            .parent_element()
            .and_then(|p| p.attribute("viewBox"))
            .unwrap_or("0 0 100 100");
        if let (Some(f), Some(t)) = (parse_viewbox(base_str), parse_viewbox(to)) {
            vb_values.push(f);
            vb_values.push(t);
        }
    }

    if vb_values.len() < 2 {
        return None;
    }

    let key_times = smil.key_times.clone().unwrap_or_else(|| {
        let step = 1.0 / (vb_values.len() as f64 - 1.0);
        (0..vb_values.len()).map(|i| i as f64 * step).collect()
    });

    Some(Primitive::ViewBox(ViewBoxParams {
        target_id: target_id.to_string(),
        values: vb_values,
        key_times,
        easing,
        smil: Box::new(smil),
    }))
}

/// Parse a viewBox string like "0 0 100 100" into [min-x, min-y, width, height]
fn parse_viewbox(s: &str) -> Option<[f64; 4]> {
    let nums: Vec<f64> = s
        .replace(',', " ")
        .split_whitespace()
        .filter_map(|v| v.parse::<f64>().ok())
        .collect();
    if nums.len() >= 4 {
        Some([nums[0], nums[1], nums[2], nums[3]])
    } else {
        None
    }
}
