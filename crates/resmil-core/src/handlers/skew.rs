use crate::attributes::extract_smil_attrs;
use crate::easing::parse_easing;
use crate::schema::{Primitive, SkewParams};
use roxmltree::Node;

pub fn handle_skew(
    node: Node,
    target_id: &str,
    axis: &str,
    _start_ms: f64,
    _dur_ms: f64,
    _viewbox: Option<&str>,
) -> Option<Primitive> {
    let smil = extract_smil_attrs(&node);
    let easing = parse_easing(&smil);

    // Underlying skew angle of the target's base transform (implicit `from`
    // for to-only/by-only animations; 0 when absent).
    let base_angle = move || -> f64 {
        let func = if axis == "x" { "skewX" } else { "skewY" };
        super::base_transform_function(node, func)
            .and_then(|a| a.first().copied())
            .unwrap_or(0.0)
    };

    let mut values_str = Vec::new();
    if let Some(ref vals) = smil.values {
        values_str = vals.clone();
    } else if let (Some(from), Some(to)) = (&smil.from, &smil.to) {
        values_str.push(from.clone());
        values_str.push(to.clone());
    } else if let Some(ref by) = smil.by {
        let from_val = smil
            .from
            .as_ref()
            .and_then(|f| f.parse::<f64>().ok())
            .unwrap_or_else(base_angle);
        let by_val = by.parse::<f64>().unwrap_or(0.0);
        values_str.push(from_val.to_string());
        values_str.push((from_val + by_val).to_string());
    } else if let Some(ref to) = smil.to {
        // To-only animation: from is the underlying base skew angle
        // (0 when the target has no skew in its transform).
        values_str.push(base_angle().to_string());
        values_str.push(to.clone());
    }

    let values: Vec<f64> = values_str
        .iter()
        .map(|s| s.parse::<f64>().unwrap_or(0.0))
        .collect();

    let key_times = smil.key_times.clone().unwrap_or_else(|| {
        if values.len() > 1 {
            let step = 1.0 / (values.len() as f64 - 1.0);
            (0..values.len()).map(|i| i as f64 * step).collect()
        } else {
            vec![0.0, 1.0]
        }
    });

    Some(Primitive::Skew(SkewParams {
        target_id: target_id.to_string(),
        axis: axis.to_string(),
        values,
        key_times,
        easing,
        additive_val: smil.additive == "sum",
        accumulate_val: smil.accumulate == "sum",
        smil: Box::new(smil),
    }))
}
