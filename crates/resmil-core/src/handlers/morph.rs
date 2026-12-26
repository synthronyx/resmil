use crate::attributes::extract_smil_attrs;
use crate::easing::parse_easing;
use crate::schema::{MorphParams, Primitive};
use roxmltree::Node;
use std::sync::Arc;

/// Handle `d` attribute animation (path morphing)
pub fn handle_morph(
    node: Node,
    target_id: &str,
    _start_ms: f64,
    _dur_ms: f64,
    _viewbox: Option<&str>,
) -> Option<Primitive> {
    let smil = extract_smil_attrs(&node);
    let easing = parse_easing(&smil);

    let mut path_values: Vec<String> = Vec::new();

    // Handle 'values' attribute
    if let Some(ref vals) = smil.values {
        for v in vals {
            path_values.push(v.trim().to_string());
        }
    }
    // Handle 'from/to'
    else if let (Some(from), Some(to)) = (&smil.from, &smil.to) {
        path_values.push(from.trim().to_string());
        path_values.push(to.trim().to_string());
    }
    // Handle 'to' only (read base from parent)
    else if let Some(ref to) = smil.to {
        let base = node
            .parent_element()
            .and_then(|p| p.attribute("d"))
            .unwrap_or("")
            .to_string();
        path_values.push(base);
        path_values.push(to.trim().to_string());
    }

    if path_values.len() < 2 {
        return None;
    }

    let key_times = smil.key_times.clone().unwrap_or_else(|| {
        if path_values.len() > 1 {
            let step = 1.0 / (path_values.len() as f64 - 1.0);
            (0..path_values.len()).map(|i| i as f64 * step).collect()
        } else {
            vec![0.0, 1.0]
        }
    });

    // Pre-parse once: per-frame morph evaluation must not re-parse `d`.
    let parsed_values = path_values
        .iter()
        .map(|d| crate::utils::parse_svg_path(d).map(kurbo::BezPath::from_vec))
        .collect::<Result<Vec<_>, _>>()
        .ok()
        .map(Arc::new);

    Some(Primitive::Morph(MorphParams {
        target_id: target_id.to_string(),
        values: path_values,
        parsed_values,
        key_times,
        easing,
        smil: Box::new(smil),
    }))
}
