use crate::attributes::extract_smil_attrs;
use crate::easing::parse_easing;
use crate::schema::{Primitive, RotateParams};
use roxmltree::Node;

pub fn handle_rotate(
    node: Node,
    target_id: &str,
    _start_ms: f64,
    _dur_ms: f64,
    _viewbox: Option<&str>,
) -> Option<Primitive> {
    let smil = extract_smil_attrs(&node);
    let easing = parse_easing(&smil);

    // Parse rotate values - each can be "angle" or "angle cx cy"
    // We need to extract angles for interpolation, and cx/cy for center point
    let mut cx = 0.0;
    let mut cy = 0.0;

    let values = if let Some(ref vals) = smil.values {
        vals.iter()
            .enumerate()
            .map(|(i, s)| {
                let nums = crate::utils::parse_numbers_f64(s);
                // Extract cx/cy from first value if present
                if i == 0 && nums.len() >= 3 {
                    cx = nums[1];
                    cy = nums[2];
                }
                nums.first().copied().unwrap_or(0.0)
            })
            .collect()
    } else if let Some(ref from) = smil.from {
        let from_nums = crate::utils::parse_numbers_f64(from);
        let from_val = from_nums.first().copied().unwrap_or(0.0);
        // Extract cx/cy from "from" value
        if from_nums.len() >= 3 {
            cx = from_nums[1];
            cy = from_nums[2];
        }
        if let Some(ref to) = smil.to {
            let to_nums = crate::utils::parse_numbers_f64(to);
            vec![from_val, to_nums.first().copied().unwrap_or(0.0)]
        } else if let Some(ref by) = smil.by {
            vec![
                from_val,
                from_val
                    + crate::utils::parse_numbers_f64(by)
                        .first()
                        .copied()
                        .unwrap_or(0.0),
            ]
        } else {
            vec![from_val]
        }
    } else if let Some(ref to) = smil.to {
        let to_nums = crate::utils::parse_numbers_f64(to);
        // To-only: from is the underlying base rotate() (angle 0 if none);
        // center from "to" if present, else from the base rotate().
        let base_args = super::base_transform_function(node, "rotate");
        let from_val = base_args
            .as_ref()
            .and_then(|a| a.first().copied())
            .unwrap_or(0.0);
        if to_nums.len() >= 3 {
            cx = to_nums[1];
            cy = to_nums[2];
        } else if let Some(base) = &base_args {
            if base.len() >= 3 {
                cx = base[1];
                cy = base[2];
            }
        }
        vec![from_val, to_nums.first().copied().unwrap_or(0.0)]
    } else if let Some(ref by) = smil.by {
        // By-only: from is the underlying base rotate() (angle 0 if none).
        let base_args = super::base_transform_function(node, "rotate");
        let from_val = base_args
            .as_ref()
            .and_then(|a| a.first().copied())
            .unwrap_or(0.0);
        if let Some(base) = &base_args {
            if base.len() >= 3 {
                cx = base[1];
                cy = base[2];
            }
        }
        let by_val = crate::utils::parse_numbers_f64(by)
            .first()
            .copied()
            .unwrap_or(0.0);
        vec![from_val, from_val + by_val]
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

    Some(Primitive::Rotate(RotateParams {
        target_id: target_id.to_string(),
        values,
        cx,
        cy,
        key_times,
        easing,
        additive_val: smil.additive == "sum",
        accumulate_val: smil.accumulate == "sum",
        smil: Box::new(smil),
    }))
}
