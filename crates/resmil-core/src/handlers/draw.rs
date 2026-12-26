use crate::attributes::extract_smil_attrs;
use crate::easing::parse_easing;
use crate::schema::{DrawParams, Primitive};
use roxmltree::Node;

pub fn handle_draw(
    node: Node,
    target_id: &str,
    _start_ms: f64,
    _dur_ms: f64,
    _viewbox: Option<&str>,
) -> Option<Primitive> {
    let smil = extract_smil_attrs(&node);
    let easing = parse_easing(&smil);

    let attr_name = smil.attribute_name.clone();

    let values = if let Some(ref vals) = smil.values {
        vals.iter()
            .map(|s| {
                crate::utils::parse_numbers_f64(s)
                    .into_iter()
                    .map(|n| n as f32)
                    .collect::<Vec<f32>>()
            })
            .collect()
    } else if let (Some(from), Some(to)) = (&smil.from, &smil.to) {
        vec![
            crate::utils::parse_numbers_f64(from)
                .into_iter()
                .map(|n| n as f32)
                .collect(),
            crate::utils::parse_numbers_f64(to)
                .into_iter()
                .map(|n| n as f32)
                .collect(),
        ]
    } else if let Some(ref by) = smil.by {
        let from_vals: Vec<f32> = smil
            .from
            .as_ref()
            .map(|f| {
                crate::utils::parse_numbers_f64(f)
                    .into_iter()
                    .map(|n| n as f32)
                    .collect()
            })
            .unwrap_or_else(|| vec![0.0]);
        let by_vals: Vec<f32> = crate::utils::parse_numbers_f64(by)
            .into_iter()
            .map(|n| n as f32)
            .collect();
        let to_vals: Vec<f32> = from_vals
            .iter()
            .zip(by_vals.iter().chain(std::iter::repeat(&0.0f32)))
            .map(|(f, b)| f + b)
            .collect();
        vec![from_vals, to_vals]
    } else if let Some(ref to) = smil.to {
        // SMIL allows `to`-only animations. In that case, start value should come
        // from the underlying/base value on the target element.
        let from_vals: Vec<f32> = if let Some(parent) = node.parent_element() {
            parent
                .attribute(smil.attribute_name.as_str())
                .map(crate::utils::parse_numbers_f64)
                .unwrap_or_default()
                .into_iter()
                .map(|n| n as f32)
                .collect()
        } else {
            Vec::new()
        };

        let to_vals: Vec<f32> = crate::utils::parse_numbers_f64(to)
            .into_iter()
            .map(|n| n as f32)
            .collect();

        let from_vals = if from_vals.is_empty() {
            // Default base for dash offset/array when missing.
            vec![0.0]
        } else {
            from_vals
        };

        vec![from_vals, to_vals]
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

    Some(Primitive::Draw(DrawParams {
        target_id: target_id.to_string(),
        attribute_name: attr_name,
        values,
        key_times,
        easing,
        smil: Box::new(smil),
    }))
}
