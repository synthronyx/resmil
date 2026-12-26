use crate::attributes::extract_smil_attrs;
use crate::easing::parse_easing;
use crate::schema::{ColorParams, Primitive};
use roxmltree::Node;

pub fn handle_highlight(
    node: Node,
    target_id: &str,
    _start_ms: f64,
    _dur_ms: f64,
    _viewbox: Option<&str>,
) -> Option<Primitive> {
    let smil = extract_smil_attrs(&node);
    let easing = parse_easing(&smil);

    let values = if let Some(ref vals) = smil.values {
        crate::utils::parse_color_list(vals)
    } else if let (Some(from), Some(to)) = (&smil.from, &smil.to) {
        crate::utils::parse_color_list(&[from.clone(), to.clone()])
    } else if let Some(ref by) = smil.by {
        // For colors, 'by' acts as the target color; 'from' defaults to base or black
        let from = smil.from.clone().unwrap_or_else(|| {
            super::target_element_of(node)
                .and_then(|p| p.attribute(smil.attribute_name.as_str()))
                .map(|s| s.to_string())
                .unwrap_or_else(|| "#000000".to_string())
        });
        crate::utils::parse_color_list(&[from, by.clone()])
    } else if let Some(ref to) = smil.to {
        let from = super::target_element_of(node)
            .and_then(|p| p.attribute(smil.attribute_name.as_str()))
            .map(|s| s.to_string())
            .unwrap_or_else(|| "#000000".to_string());
        crate::utils::parse_color_list(&[from, to.clone()])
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

    Some(Primitive::Color(ColorParams {
        target_id: target_id.to_string(),
        attribute_name: smil.attribute_name.clone(),
        values,
        key_times,
        easing,
        smil: Box::new(smil),
    }))
}
