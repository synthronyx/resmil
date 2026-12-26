use crate::attributes::extract_smil_attrs;
use crate::easing::parse_easing;
use crate::schema::{PointsParams, Primitive};
use roxmltree::Node;

/// Handle `points` attribute animation (polygon/polyline vertex animation)
pub fn handle_points(
    node: Node,
    target_id: &str,
    _start_ms: f64,
    _dur_ms: f64,
    _viewbox: Option<&str>,
) -> Option<Primitive> {
    let smil = extract_smil_attrs(&node);
    let easing = parse_easing(&smil);

    let mut point_values: Vec<String> = Vec::new();

    // Handle 'values' attribute
    if let Some(ref vals) = smil.values {
        for v in vals {
            point_values.push(v.trim().to_string());
        }
    }
    // Handle 'from/to'
    else if let (Some(from), Some(to)) = (&smil.from, &smil.to) {
        point_values.push(from.trim().to_string());
        point_values.push(to.trim().to_string());
    }
    // Handle 'to' only (read base from parent)
    else if let Some(ref to) = smil.to {
        let base = node
            .parent_element()
            .and_then(|p| p.attribute("points"))
            .unwrap_or("")
            .to_string();
        point_values.push(base);
        point_values.push(to.trim().to_string());
    }

    if point_values.len() < 2 {
        return None;
    }

    // Parse each value string into coordinate pairs
    let parsed: Vec<Vec<(f64, f64)>> = point_values.iter().map(|s| parse_point_list(s)).collect();

    // Keep per-keyframe point counts as-is.
    // Blink falls back to discrete behavior when adjacent point-list lengths
    // differ, so we should not force-resample the geometry here.
    if parsed.len() < 2 {
        return None;
    }
    if parsed.iter().any(|frame| frame.is_empty()) {
        return None;
    }

    let key_times = smil.key_times.clone().unwrap_or_else(|| {
        let step = 1.0 / (parsed.len() as f64 - 1.0);
        (0..parsed.len()).map(|i| i as f64 * step).collect()
    });

    Some(Primitive::Points(PointsParams {
        target_id: target_id.to_string(),
        values: parsed,
        key_times,
        easing,
        smil: Box::new(smil),
    }))
}

/// Parse a points attribute string like "100,200 300,400 500,600"
fn parse_point_list(s: &str) -> Vec<(f64, f64)> {
    let mut result = Vec::new();
    // Split by whitespace, commas, or semicolons — handle "100,200 300,400" format
    let cleaned = s.replace(',', " ");
    let nums: Vec<f64> = cleaned
        .split_whitespace()
        .filter_map(|v| v.parse::<f64>().ok())
        .collect();
    for pair in nums.chunks(2) {
        if pair.len() == 2 {
            result.push((pair[0], pair[1]));
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::Primitive;

    #[test]
    fn handle_points_preserves_mismatched_polygon_frames() {
        let svg = r#"
        <svg xmlns="http://www.w3.org/2000/svg">
          <polygon id="poly" points="200,60 340,260 60,260">
            <animate attributeName="points" dur="3s"
              values="200,60 340,260 60,260;200,40 360,160 300,340 100,340 40,160"/>
          </polygon>
        </svg>
        "#;

        let doc = roxmltree::Document::parse(svg).expect("valid test SVG");
        let animate = doc
            .descendants()
            .find(|n| n.is_element() && n.tag_name().name() == "animate")
            .expect("animate element exists");

        let primitive = handle_points(animate, "poly", 0.0, 0.0, None).expect("points primitive");
        let Primitive::Points(params) = primitive else {
            panic!("expected points primitive");
        };

        assert_eq!(params.values.len(), 2);
        assert_eq!(params.values[0].len(), 3);
        assert_eq!(params.values[1].len(), 5);
    }
}
