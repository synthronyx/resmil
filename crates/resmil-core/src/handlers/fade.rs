use crate::attributes::extract_smil_attrs;
use crate::easing::parse_easing;
use crate::schema::{OpacityParams, Primitive};
use roxmltree::Node;

pub fn handle_opacity(
    node: Node,
    target_id: &str,
    _start_ms: f64,
    _dur_ms: f64,
    _viewbox: Option<&str>,
) -> Option<Primitive> {
    let smil = extract_smil_attrs(&node);
    let easing = parse_easing(&smil);

    let mut values_floats = Vec::new();

    // Handle 'values' attribute
    if let Some(ref vals) = smil.values {
        for v in vals {
            values_floats.push(v.parse::<f64>().unwrap_or(1.0));
        }
    }
    // Handle 'from/to' attributes
    else if let (Some(from), Some(to)) = (&smil.from, &smil.to) {
        values_floats.push(from.parse::<f64>().unwrap_or(1.0));
        values_floats.push(to.parse::<f64>().unwrap_or(1.0));
    }
    // Handle 'by' attribute (relative animation)
    else if let Some(ref by) = smil.by {
        let from_val = smil
            .from
            .as_ref()
            .and_then(|f| f.parse::<f64>().ok())
            .unwrap_or(1.0);
        let by_val = by.parse::<f64>().unwrap_or(0.0);
        values_floats.push(from_val);
        values_floats.push(from_val + by_val);
    }
    // Handle 'to' only (from underlying/base value to 'to')
    else if let Some(ref to) = smil.to {
        let base = super::target_element_of(node)
            .and_then(|p| p.attribute(smil.attribute_name.as_str()))
            .and_then(|v| v.parse::<f64>().ok())
            .unwrap_or(1.0);
        values_floats.push(base);
        values_floats.push(to.parse::<f64>().unwrap_or(1.0));
    }

    // Generate keyTimes if not specified
    let key_times = smil.key_times.clone().unwrap_or_else(|| {
        if values_floats.len() > 1 {
            let step = 1.0 / (values_floats.len() as f64 - 1.0);
            (0..values_floats.len()).map(|i| i as f64 * step).collect()
        } else {
            vec![0.0, 1.0]
        }
    });

    Some(Primitive::Opacity(OpacityParams {
        target_id: target_id.to_string(),
        attribute_name: smil.attribute_name.clone(),
        values: values_floats,
        key_times,
        easing,
        smil: Box::new(smil),
    }))
}
