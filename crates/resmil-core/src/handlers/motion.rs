use crate::attributes::extract_smil_attrs;
use crate::easing::parse_easing;
use crate::schema::{MotionParams, Primitive};
use roxmltree::Node;
use std::sync::Arc;

pub fn handle_motion(
    node: Node,
    target_id: &str,
    _start_ms: f64,
    _dur_ms: f64,
    _viewbox: Option<&str>,
) -> Option<Primitive> {
    let smil = extract_smil_attrs(&node);
    let easing = parse_easing(&smil);

    // Get path from 'path' attribute or mpath child
    let mut path = node.attribute("path").unwrap_or("").to_string();

    // If no direct path attribute, check for mpath child with href
    if path.is_empty() {
        for child in node.children() {
            if child.tag_name().name() == "mpath" {
                if let Some(href) = child
                    .attribute("href")
                    .or_else(|| child.attribute(("http://www.w3.org/1999/xlink", "href")))
                {
                    // href is like "#path1", we need to find the element with that id
                    let id = href.trim_start_matches('#');
                    // Search the document for the element with this id
                    if let Some(doc) = node
                        .document()
                        .root()
                        .descendants()
                        .find(|n| n.attribute("id") == Some(id))
                    {
                        if let Some(d) = doc.attribute("d") {
                            path = d.to_string();
                        }
                    }
                }
                break;
            }
        }
    }

    let mut path_els = None;
    let mut path_arc = None;
    if !path.is_empty() {
        if let Ok(els) = crate::utils::parse_svg_path(&path) {
            path_arc = Some(Arc::new(crate::utils::MotionPathData::new(&els)));
            path_els = Some(Arc::new(els));
        }
    }

    // Parse keyPoints
    let key_points: Vec<f64> = node
        .attribute("keyPoints")
        .map(|kp| {
            kp.split(';')
                .filter_map(|v| v.trim().parse::<f64>().ok())
                .collect()
        })
        .unwrap_or_default();

    let rotate = node.attribute("rotate").unwrap_or("0").to_string();

    let key_times = smil.key_times.clone().unwrap_or_else(|| {
        if key_points.len() > 1 {
            let step = 1.0 / (key_points.len() as f64 - 1.0);
            (0..key_points.len()).map(|i| i as f64 * step).collect()
        } else {
            vec![0.0, 1.0]
        }
    });

    Some(Primitive::Motion(MotionParams {
        target_id: target_id.to_string(),
        path,
        path_els,
        path_arc,
        key_points,
        rotate,
        key_times,
        easing,
        smil: Box::new(smil),
    }))
}
