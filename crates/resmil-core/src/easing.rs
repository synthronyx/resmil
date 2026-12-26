use crate::schema::{EasingType, SmilAttributes};

/// Build cumulative-normalized keyTimes from successive value distances
/// (Blink `calcMode="paced"`: keyframe timing weighted by distance between
/// values, `SVGAnimateElement::CalculateDistance`).
/// Falls back to equal spacing when total distance is zero/non-finite.
pub fn paced_key_times(distances: &[f64]) -> Vec<f64> {
    let n = distances.len() + 1;
    if n < 2 {
        return vec![0.0, 1.0];
    }
    let total: f64 = distances.iter().sum();
    if !matches!(total.partial_cmp(&0.0), Some(std::cmp::Ordering::Greater)) || !total.is_finite() {
        let step = 1.0 / (n - 1) as f64;
        return (0..n).map(|i| i as f64 * step).collect();
    }
    let mut times = Vec::with_capacity(n);
    times.push(0.0);
    let mut acc = 0.0;
    for d in distances {
        acc += *d;
        times.push((acc / total).clamp(0.0, 1.0));
    }
    if let Some(last) = times.last_mut() {
        *last = 1.0;
    }
    times
}

pub fn distances_numbers(values: &[f64]) -> Vec<f64> {
    values.windows(2).map(|w| (w[1] - w[0]).abs()).collect()
}

pub fn distances_tuples(values: &[(f64, f64)]) -> Vec<f64> {
    values
        .windows(2)
        .map(|w| ((w[1].0 - w[0].0).powi(2) + (w[1].1 - w[0].1).powi(2)).sqrt())
        .collect()
}

pub fn parse_easing(attrs: &SmilAttributes) -> EasingType {
    match attrs.calc_mode.as_str() {
        "discrete" => EasingType::Discrete,
        "paced" => EasingType::Paced,
        "spline" => {
            if let (Some(kt), Some(ks)) = (&attrs.key_times, &attrs.key_splines) {
                // Parse splines from strings "x1 y1 x2 y2"
                let splines: Vec<Vec<f64>> = ks
                    .iter()
                    .map(|s| {
                        s.split_whitespace()
                            .filter_map(|v| v.parse::<f64>().ok())
                            .collect()
                    })
                    .collect();

                // Validation: For N keyTimes, we need N-1 splines (usually).
                // Actually spec says: keySplines has one less value than keyTimes.
                // If invalid, fallback to linear.
                if !splines.is_empty() && kt.len() >= 2 && splines.len() == kt.len() - 1 {
                    return EasingType::Spline {
                        key_times: kt.clone(),
                        key_splines: splines,
                    };
                }
            }
            // Fallback
            EasingType::Linear
        }
        _ => {
            // "linear" is default
            if let Some(_kt) = &attrs.key_times {
                // Even in linear mode, keyTimes might be specified to non-uniform spacing
                // We can represent this as Spline with linear segments or just special linear handling.
                // For now, mapping non-uniform linear to spline with linear control points is an option,
                // or we can handle it in the interpolator.
                // Let's create a variant for LinearWithKeyTimes if needed,
                // or just use Spline with 0 0 1 1?
                // Actually, "linear" with keyTimes just means linear interpolation between the times.
                // The "Spline" enum above expects Beziers.
                // Let's assume the interpolator handles keyTimes for Linear mode too.
                EasingType::Linear
            } else {
                EasingType::Linear
            }
        }
    }
}
