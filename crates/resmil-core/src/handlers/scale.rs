use crate::attributes::extract_smil_attrs;
use crate::easing::parse_easing;
use crate::schema::{Primitive, ScaleParams};
use roxmltree::Node;

pub fn handle_scale(
    node: Node,
    target_id: &str,
    _start_ms: f64,
    _dur_ms: f64,
    _viewbox: Option<&str>,
) -> Option<Primitive> {
    let smil = extract_smil_attrs(&node);
    let easing = parse_easing(&smil);

    // Underlying scale() of the target's base transform (implicit `from`).
    let base_scale = move || -> String {
        match super::base_transform_function(node, "scale") {
            Some(args) if !args.is_empty() => {
                format!("{},{}", args[0], args.get(1).copied().unwrap_or(args[0]))
            }
            _ => "1,1".to_string(),
        }
    };

    let values = if let Some(ref vals) = smil.values {
        crate::utils::parse_xy_list(vals)
    } else if let (Some(from), Some(to)) = (&smil.from, &smil.to) {
        crate::utils::parse_xy_list(&[from.as_str(), to.as_str()])
    } else if let Some(ref by) = smil.by {
        let from = smil.from.clone().unwrap_or_else(base_scale);
        let from_xy = crate::utils::parse_xy_list(std::slice::from_ref(&from));
        let by_xy = crate::utils::parse_xy_list(std::slice::from_ref(by));
        if let (Some(&f), Some(&b)) = (from_xy.first(), by_xy.first()) {
            vec![f, (f.0 + b.0, f.1 + b.1)]
        } else {
            Vec::new()
        }
    } else if let Some(ref to) = smil.to {
        // To-only animation: from is the underlying base scale()
        // (identity 1,1 when the target has no scale in its transform).
        crate::utils::parse_xy_list(&[base_scale(), to.clone()])
    } else {
        Vec::new()
    };

    let key_times = smil.key_times.clone().unwrap_or_else(|| {
        if values.len() > 1 {
            let step = 1.0 / (values.len() as f64 - 1.0);
            (0..values.len()).map(|i| i as f64 * step).collect()
        } else {
            vec![0.0, 1.0]
        }
    });

    // These are not extracted from animateTransform, but are present in animate/set
    let from_opacity = None;
    let to_opacity = None;

    Some(Primitive::Scale(ScaleParams {
        target_id: target_id.to_string(),
        values,
        key_times,
        easing,
        additive_val: smil.additive == "sum",
        accumulate_val: smil.accumulate == "sum",
        from_opacity,
        to_opacity,
        smil: Box::new(smil),
    }))
}
