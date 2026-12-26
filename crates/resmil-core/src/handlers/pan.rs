use crate::attributes::extract_smil_attrs;
use crate::easing::parse_easing;
use crate::schema::{PanParams, Primitive};
use roxmltree::Node;

pub fn handle_pan(
    node: Node,
    target_id: &str,
    _start_ms: f64,
    _dur_ms: f64,
    _viewbox: Option<&str>,
) -> Option<Primitive> {
    let smil = extract_smil_attrs(&node);
    let easing = parse_easing(&smil);

    // Underlying translate() of the target's base transform — the implicit
    // `from` for to-only/by-only animations (Blink uses the underlying value).
    let base_translate = move || -> String {
        match super::base_transform_function(node, "translate") {
            Some(args) if !args.is_empty() => {
                format!("{},{}", args[0], args.get(1).copied().unwrap_or(0.0))
            }
            _ => "0,0".to_string(),
        }
    };

    let values = if let Some(ref vals) = smil.values {
        crate::utils::parse_xy_list(vals)
    } else if let (Some(from), Some(to)) = (&smil.from, &smil.to) {
        crate::utils::parse_xy_list(&[from.as_str(), to.as_str()])
    } else if let Some(ref by) = smil.by {
        let from = smil.from.clone().unwrap_or_else(base_translate);
        let from_xy = crate::utils::parse_xy_list(std::slice::from_ref(&from));
        let by_xy = crate::utils::parse_xy_list(std::slice::from_ref(by));
        if let (Some(&f), Some(&b)) = (from_xy.first(), by_xy.first()) {
            vec![f, (f.0 + b.0, f.1 + b.1)]
        } else {
            Vec::new()
        }
    } else if let Some(ref to) = smil.to {
        // To-only animation: from is the underlying base translate()
        // (identity 0,0 when the target has no translate in its transform).
        crate::utils::parse_xy_list(&[base_translate(), to.clone()])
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

    Some(Primitive::Pan(PanParams {
        target_id: target_id.to_string(),
        values,
        key_times,
        easing,
        additive_val: smil.additive == "sum",
        accumulate_val: smil.accumulate == "sum",
        smil: Box::new(smil),
    }))
}
