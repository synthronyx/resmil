//! Parse SMIL animation elements from SVG XML using roxmltree

use crate::easing::{distances_numbers, distances_tuples, paced_key_times};
use crate::handlers::route_animation;
use crate::schema::{EasingType, Primitive};
use crate::{ResmilError, Result};
use roxmltree::Document;

pub const ROOT_SVG_TARGET_ID: &str = "__resmil_root_svg__";

/// Statistics about parsing (for logging/debugging)
#[derive(Debug, Default)]
pub struct ParseStats {
    pub total_elements: usize,
    pub animations_found: usize,
    pub animations_parsed: usize,
    pub skipped_no_target: usize,
    pub skipped_invalid: usize,
}

pub fn extract_primitives(svg_data: &str) -> Result<Vec<Primitive>> {
    let (primitives, _stats) = extract_primitives_with_stats(svg_data)?;
    Ok(primitives)
}

pub fn extract_primitives_with_stats(svg_data: &str) -> Result<(Vec<Primitive>, ParseStats)> {
    let doc = Document::parse(svg_data).map_err(|e| ResmilError::ParseError(e.to_string()))?;
    let mut primitives = Vec::new();
    let mut stats = ParseStats::default();

    // First pass: collect all element IDs for reference resolution
    let mut id_map: std::collections::HashMap<String, bool> = std::collections::HashMap::new();
    for node in doc.descendants() {
        if node.is_element() {
            stats.total_elements += 1;
            if let Some(id) = node.attribute("id") {
                id_map.insert(id.to_string(), true);
            }
        }
    }

    // Second pass: extract animations
    for node in doc.descendants() {
        if !node.is_element() {
            continue;
        }

        let tag = node.tag_name().name();

        // Check for animation tags
        if matches!(
            tag,
            "animate" | "animateTransform" | "animateMotion" | "set" | "animateColor"
        ) {
            stats.animations_found += 1;

            // Find target element
            // 1. Check for `href` or `xlink:href` on the animation element
            let href = node
                .attribute("href")
                .or_else(|| node.attribute(("http://www.w3.org/1999/xlink", "href")));

            let target_id = if let Some(h) = href {
                let id = h.trim_start_matches('#').to_string();
                // Validate target exists
                if !id.is_empty() && !id_map.contains_key(&id) {
                    // Target doesn't exist - AI might have referenced wrong ID
                    // Try to use parent as fallback
                    node.parent_element()
                        .and_then(|p| p.attribute("id"))
                        .map(|id| id.to_string())
                        .unwrap_or_default()
                } else {
                    id
                }
            } else {
                // 2. Parent element ID
                node.parent_element()
                    .and_then(|p| p.attribute("id"))
                    .map(|id| id.to_string())
                    .unwrap_or_default()
            };

            let attr_name = node.attribute("attributeName");

            // If no explicit target ID, allow root-SVG viewBox animation fallback.
            let final_target_id = if target_id.is_empty() {
                let is_root_viewbox = attr_name == Some("viewBox")
                    && node
                        .parent_element()
                        .map(|p| p.tag_name().name() == "svg")
                        .unwrap_or(false);
                if is_root_viewbox {
                    ROOT_SVG_TARGET_ID.to_string()
                } else {
                    stats.skipped_no_target += 1;
                    continue;
                }
            } else {
                target_id
            };

            match route_animation(node, tag, attr_name, &final_target_id) {
                Some(Primitive::None) => {
                    stats.skipped_invalid += 1;
                }
                Some(mut primitive) => {
                    apply_paced_timing(&mut primitive);
                    stats.animations_parsed += 1;
                    primitives.push(primitive);
                }
                None => {
                    stats.skipped_invalid += 1;
                }
            }
        }
    }

    // CSS Animations (@keyframes compiled to the same Primitive model).
    crate::css_animation::extract_css_animations(&doc, &mut primitives);

    Ok((primitives, stats))
}

/// Blink `calcMode="paced"`: rewrite timing as distance-weighted keyTimes
/// and downgrade easing to Linear (the linear keyTimes remap in
/// `apply_easing` then reproduces paced interpolation exactly).
/// Motion is exempt — it is already arc-length parametrized.
/// Morph path-distance weighting is not implemented yet (TODO Phase 3);
/// it keeps equal-spaced linear timing.
fn apply_paced_timing(primitive: &mut Primitive) {
    use crate::schema::Primitive as P;

    fn finish(times: Vec<f64>, smil: &mut crate::schema::SmilAttributes) {
        smil.key_times = Some(times);
    }

    match primitive {
        P::Pan(x) if matches!(x.easing, EasingType::Paced) && x.values.len() > 1 => {
            let kt = paced_key_times(&distances_tuples(&x.values));
            x.key_times = kt.clone();
            finish(kt, &mut x.smil);
            x.easing = EasingType::Linear;
        }
        P::Scale(x) if matches!(x.easing, EasingType::Paced) && x.values.len() > 1 => {
            let kt = paced_key_times(&distances_tuples(&x.values));
            x.key_times = kt.clone();
            finish(kt, &mut x.smil);
            x.easing = EasingType::Linear;
        }
        P::Rotate(x) if matches!(x.easing, EasingType::Paced) && x.values.len() > 1 => {
            let kt = paced_key_times(&distances_numbers(&x.values));
            x.key_times = kt.clone();
            finish(kt, &mut x.smil);
            x.easing = EasingType::Linear;
        }
        P::Skew(x) if matches!(x.easing, EasingType::Paced) && x.values.len() > 1 => {
            let kt = paced_key_times(&distances_numbers(&x.values));
            x.key_times = kt.clone();
            finish(kt, &mut x.smil);
            x.easing = EasingType::Linear;
        }
        P::Opacity(x) if matches!(x.easing, EasingType::Paced) && x.values.len() > 1 => {
            let kt = paced_key_times(&distances_numbers(&x.values));
            finish(kt, &mut x.smil);
            x.easing = EasingType::Linear;
        }
        P::Color(x) if matches!(x.easing, EasingType::Paced) && x.values.len() > 1 => {
            let distances: Vec<f64> = x
                .values
                .windows(2)
                .map(|w| {
                    ((0..3).map(|i| (w[1][i] as f64 - w[0][i] as f64).powi(2)).sum::<f64>()).sqrt()
                })
                .collect();
            let kt = paced_key_times(&distances);
            finish(kt, &mut x.smil);
            x.easing = EasingType::Linear;
        }
        P::Dimension(x) if matches!(x.easing, EasingType::Paced) && x.values.len() > 1 => {
            let kt = paced_key_times(&distances_numbers(&x.values));
            x.key_times = kt.clone();
            finish(kt, &mut x.smil);
            x.easing = EasingType::Linear;
        }
        P::Draw(x) if matches!(x.easing, EasingType::Paced) && x.values.len() > 1 => {
            let distances: Vec<f64> = x
                .values
                .windows(2)
                .map(|w| {
                    let (a, b) = (&w[0], &w[1]);
                    let shared = a
                        .iter()
                        .zip(b.iter())
                        .map(|(u, v)| (*u as f64 - *v as f64).powi(2))
                        .sum::<f64>();
                    let tail_a: f64 = a.iter().skip(b.len()).map(|v| (*v as f64).powi(2)).sum();
                    let tail_b: f64 = b.iter().skip(a.len()).map(|v| (*v as f64).powi(2)).sum();
                    (shared + tail_a + tail_b).sqrt()
                })
                .collect();
            let kt = paced_key_times(&distances);
            finish(kt, &mut x.smil);
            x.easing = EasingType::Linear;
        }
        P::Points(x) if matches!(x.easing, EasingType::Paced) && x.values.len() > 1 => {
            let distances: Vec<f64> = x
                .values
                .windows(2)
                .map(|w| {
                    w[0]
                        .iter()
                        .zip(w[1].iter())
                        .map(|(a, b)| (b.0 - a.0).powi(2) + (b.1 - a.1).powi(2))
                        .sum::<f64>()
                        .sqrt()
                })
                .collect();
            let kt = paced_key_times(&distances);
            x.key_times = kt.clone();
            finish(kt, &mut x.smil);
            x.easing = EasingType::Linear;
        }
        P::ViewBox(x) if matches!(x.easing, EasingType::Paced) && x.values.len() > 1 => {
            let distances: Vec<f64> = x
                .values
                .windows(2)
                .map(|w| {
                    (0..4).map(|i| (w[1][i] - w[0][i]).powi(2)).sum::<f64>().sqrt()
                })
                .collect();
            let kt = paced_key_times(&distances);
            x.key_times = kt.clone();
            finish(kt, &mut x.smil);
            x.easing = EasingType::Linear;
        }
        P::GenericNumber(x) if matches!(x.easing, EasingType::Paced) && x.values.len() > 1 => {
            let kt = paced_key_times(&distances_numbers(&x.values));
            x.key_times = kt.clone();
            finish(kt, &mut x.smil);
            x.easing = EasingType::Linear;
        }
        // NOTE: Morph (path `d`) paced is deliberately NOT distance-weighted
        // here. Measured against Chrome on 76_paced_morph, Blink spaces
        // paced morph keyframes equally (value 2 reached at the midpoint
        // of the timeline), whereas arc-length-resampled path distances
        // gave keyTime ~= 0.15 and visibly wrong morph timing. Other
        // primitive types above keep true paced weighting (Phase 2
        // verified). Revisit if a W3C paced-morph case contradicts this.
        P::GenericColor(x) if matches!(x.easing, EasingType::Paced) && x.values.len() > 1 => {
            let distances: Vec<f64> = x
                .values
                .windows(2)
                .map(|w| {
                    ((0..3).map(|i| (w[1][i] as f64 - w[0][i] as f64).powi(2)).sum::<f64>()).sqrt()
                })
                .collect();
            let kt = paced_key_times(&distances);
            x.key_times = kt.clone();
            finish(kt, &mut x.smil);
            x.easing = EasingType::Linear;
        }
        _ => {}
    }
}

/// Validate SVG contains SMIL animations
pub fn has_animations(svg_data: &str) -> bool {
    let s = svg_data;
    // Simple substring checks are fast but can be false positives.
    // However, given SMIL context, checking for tags is reasonable.
    // Add animateColor and ensure tag syntax to avoid comments/content.
    s.contains("<animate ")
        || s.contains("<animate>")
        || s.contains("<animateTransform")
        || s.contains("<animateMotion")
        || s.contains("<animateColor")
        || s.contains("<set ")
        || s.contains("<set>")
}

/// Estimate animation duration from SVG (max end time of all animations)
pub fn estimate_duration(primitives: &[Primitive]) -> f64 {
    let mut max_end = 0.0f64;

    for prim in primitives {
        let (begin, dur, repeat) = match prim {
            Primitive::Pan(p) if !p.smil.invalid => (p.smil.begin, p.smil.dur, p.smil.repeat_count),
            Primitive::Scale(p) if !p.smil.invalid => {
                (p.smil.begin, p.smil.dur, p.smil.repeat_count)
            }
            Primitive::Rotate(p) if !p.smil.invalid => {
                (p.smil.begin, p.smil.dur, p.smil.repeat_count)
            }
            Primitive::Opacity(p) if !p.smil.invalid => {
                (p.smil.begin, p.smil.dur, p.smil.repeat_count)
            }
            Primitive::Skew(p) if !p.smil.invalid => {
                (p.smil.begin, p.smil.dur, p.smil.repeat_count)
            }
            Primitive::Color(p) if !p.smil.invalid => {
                (p.smil.begin, p.smil.dur, p.smil.repeat_count)
            }
            Primitive::Motion(p) if !p.smil.invalid => {
                (p.smil.begin, p.smil.dur, p.smil.repeat_count)
            }
            Primitive::Draw(p) if !p.smil.invalid => {
                (p.smil.begin, p.smil.dur, p.smil.repeat_count)
            }
            Primitive::Set(p) if !p.smil.invalid => (p.smil.begin, p.smil.dur, None),
            Primitive::Dimension(p) if !p.smil.invalid => {
                (p.smil.begin, p.smil.dur, p.smil.repeat_count)
            }
            Primitive::Morph(p) if !p.smil.invalid => {
                (p.smil.begin, p.smil.dur, p.smil.repeat_count)
            }
            Primitive::Points(p) if !p.smil.invalid => {
                (p.smil.begin, p.smil.dur, p.smil.repeat_count)
            }
            Primitive::ViewBox(p) if !p.smil.invalid => {
                (p.smil.begin, p.smil.dur, p.smil.repeat_count)
            }
            Primitive::None => continue,
            _ => continue,
        };

        let repeat_count = repeat.unwrap_or(1.0);
        if !begin.is_finite() || !dur.is_finite() || !repeat_count.is_finite() {
            continue;
        }

        let active_dur = dur * repeat_count;
        let end = begin + active_dur;

        if end.is_finite() && end > max_end {
            max_end = end;
        }
    }

    max_end
}
