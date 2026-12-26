use crate::schema::{EasingType, JumpTerm, SmilAttributes};

/// Calculate the normalized progress (0.0 to 1.0) of an animation at a given time
/// Returns None if animation is not active at this time
pub fn calculate_progress(time_ms: f64, smil: &SmilAttributes, easing: &EasingType) -> Option<f64> {
    let elapsed = time_ms - smil.begin;

    // Before start?
    if elapsed < 0.0 {
        return None;
    }

    let dur = smil.dur;
    if dur <= 0.0 {
        // Per SVG SMIL spec, dur="0" or negative dur is invalid.
        // The animation must not activate — the element keeps its original attributes.
        return None;
    }

    // Per Blink: animations whose entire active interval ended at or before
    // document time 0 are treated as never-active (matching Chrome behavior).
    // Example: begin="-1s" dur="1s" → interval [-1000, 0], never shown.
    {
        let rc = smil.repeat_count.unwrap_or(1.0);
        let total = dur * rc;
        let active_end = smil.begin + total;
        if smil.begin < 0.0 && active_end <= 0.0 {
            return None;
        }
    }

    // Calculate repeating duration with repeatCount
    let rc_dur = match smil.repeat_count {
        Some(c) if c > 0.0 => c * dur,
        _ => dur,
    };

    // Factor in repeatDur: min(repeatCount * dur, repeatDur) per SMIL §3.6.2
    let repeating_dur = match smil.repeat_dur {
        Some(rd) if rd > 0.0 && rd.is_finite() => rc_dur.min(rd),
        Some(rd) if rd.is_infinite() => rc_dur,
        _ => rc_dur,
    };

    // Apply 'end' constraint per SMIL spec: min(repeating_dur, end - begin)
    let preliminary_active_dur = smil.end.map_or(repeating_dur, |end| {
        (end - smil.begin).min(repeating_dur).max(0.0)
    });

    // Apply min/max clamping per SMIL §3.6.5
    let min_raw = smil.min.unwrap_or(0.0);
    let max_raw = smil.max.unwrap_or(f64::INFINITY);
    // Edge case: if min > max, ignore both (per SMIL §3.6.5 MinMax)
    let (min_val, max_val) = if min_raw > max_raw {
        (0.0, f64::INFINITY)
    } else {
        (min_raw, max_raw)
    };
    let active_dur = if preliminary_active_dur.is_finite() {
        preliminary_active_dur.min(max_val).max(min_val)
    } else {
        preliminary_active_dur
    };

    // Past animation end?
    if elapsed >= active_dur {
        if smil.fill == "freeze" {
            if !active_dur.is_finite() || dur <= 0.0 {
                return Some(apply_easing(0.0, easing, smil));
            }
            let simple_time = active_dur % dur;
            let simple_progress = if simple_time.abs() < 1e-9 {
                1.0
            } else {
                (simple_time / dur).clamp(0.0, 1.0)
            };
            return Some(apply_easing(simple_progress, easing, smil));
        } else {
            return None;
        }
    }

    // Calculate simple duration fraction (where we are in current iteration)
    let iteration = (elapsed / dur).floor();
    let local_time = elapsed - (iteration * dur);
    let simple_progress = local_time / dur;

    // Apply easing based on calcMode
    Some(apply_easing(simple_progress, easing, smil))
}

/// Calculate the current repeat iteration count at a given time.
/// Used by accumulate="sum" to add `iteration * end_value` per Blink's ComputeAnimatedNumber.
pub fn calculate_iteration(time_ms: f64, smil: &SmilAttributes) -> u32 {
    let elapsed = time_ms - smil.begin;
    if elapsed < 0.0 || smil.dur <= 0.0 {
        return 0;
    }

    // Mirror active-duration clamping used by progress calculation so
    // accumulate="sum" freezes at the last in-range repeat, instead of
    // continuing to grow after the animation's active interval ended.
    let dur = smil.dur;
    let rc_dur = match smil.repeat_count {
        Some(c) if c > 0.0 => c * dur,
        _ => dur,
    };
    let repeating_dur = match smil.repeat_dur {
        Some(rd) if rd > 0.0 && rd.is_finite() => rc_dur.min(rd),
        Some(rd) if rd.is_infinite() => rc_dur,
        _ => rc_dur,
    };
    let preliminary_active_dur = smil.end.map_or(repeating_dur, |end| {
        (end - smil.begin).min(repeating_dur).max(0.0)
    });
    let min_raw = smil.min.unwrap_or(0.0);
    let max_raw = smil.max.unwrap_or(f64::INFINITY);
    let (min_val, max_val) = if min_raw > max_raw {
        (0.0, f64::INFINITY)
    } else {
        (min_raw, max_raw)
    };
    let active_dur = if preliminary_active_dur.is_finite() {
        preliminary_active_dur.min(max_val).max(min_val)
    } else {
        preliminary_active_dur
    };

    let clamped_elapsed = if active_dur.is_finite() {
        let end_exclusive = (active_dur - (dur.abs() * 1e-9).max(1e-9)).max(0.0);
        elapsed.min(end_exclusive)
    } else {
        elapsed
    };

    (clamped_elapsed / dur).floor() as u32
}

/// Apply easing to raw linear progress
fn apply_easing(progress: f64, easing: &EasingType, smil: &SmilAttributes) -> f64 {
    match easing {
        EasingType::Linear => {
            if let Some(ref key_times) = smil.key_times {
                remap_with_key_times(progress, key_times)
            } else {
                progress
            }
        }
        EasingType::Discrete => {
            // Discrete: using floor to implement step function
            // We return linear progress here, and let the interpolators handle the discrete snap
            progress
        }
        EasingType::Paced => progress,
        EasingType::Spline {
            key_times,
            key_splines,
        } => {
            let segment_idx = find_segment(progress, key_times);
            if segment_idx >= key_splines.len() {
                return remap_with_key_times(progress, key_times);
            }

            let num_segments = key_times.len().saturating_sub(1);
            if num_segments == 0 {
                return progress;
            }

            let spline = &key_splines[segment_idx];
            let t0 = key_times[segment_idx];
            let t1 = key_times[segment_idx + 1];
            let raw_local = if t1 > t0 {
                (progress - t0) / (t1 - t0)
            } else {
                0.0
            };

            let local_progress = if spline.len() >= 4 {
                cubic_bezier(raw_local, spline[0], spline[1], spline[2], spline[3])
            } else {
                raw_local
            };

            (segment_idx as f64 + local_progress) / num_segments as f64
        }
        EasingType::Steps { key_times, steps } => {
            let segment_idx = find_segment(progress, key_times);
            if segment_idx >= steps.len() {
                return remap_with_key_times(progress, key_times);
            }
            let num_segments = key_times.len().saturating_sub(1);
            if num_segments == 0 {
                return progress;
            }
            let t0 = key_times[segment_idx];
            let t1 = key_times[segment_idx + 1];
            let local = if t1 > t0 {
                ((progress - t0) / (t1 - t0)).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let (count, jump) = steps[segment_idx];
            let stepped = stepped_progress(local, count, jump);
            (segment_idx as f64 + stepped) / num_segments as f64
        }
    }
}

/// CSS Easing L1 `steps()` progress quantization.
fn stepped_progress(p: f64, n: u32, jump: JumpTerm) -> f64 {
    if n == 0 {
        return p;
    }
    let n = n as f64;
    match jump {
        JumpTerm::JumpEnd => {
            if p >= 1.0 {
                1.0
            } else {
                (p * n).floor() / n
            }
        }
        JumpTerm::JumpStart => (((p * n).floor() + 1.0) / n).min(1.0),
        JumpTerm::JumpNone => {
            if n < 2.0 {
                if p >= 1.0 {
                    1.0
                } else {
                    (p * n).floor() / n
                }
            } else {
                ((p * n).floor() / (n - 1.0)).min(1.0)
            }
        }
        JumpTerm::JumpBoth => {
            if p >= 1.0 {
                1.0
            } else {
                ((p * n).floor() + 1.0) / (n + 1.0)
            }
        }
    }
}

fn remap_with_key_times(progress: f64, key_times: &[f64]) -> f64 {
    if key_times.len() < 2 {
        return progress;
    }

    let segment_idx = find_segment(progress, key_times);
    let num_segments = key_times.len() - 1;

    if segment_idx >= num_segments {
        return 1.0;
    }

    let t0 = key_times[segment_idx];
    let t1 = key_times[segment_idx + 1];
    let local_progress = if t1 > t0 {
        (progress - t0) / (t1 - t0)
    } else {
        0.0
    };

    (segment_idx as f64 + local_progress) / num_segments as f64
}

pub fn find_segment(progress: f64, key_times: &[f64]) -> usize {
    for (i, window) in key_times.windows(2).enumerate() {
        if progress >= window[0] && progress < window[1] {
            return i;
        }
    }
    // Progress at/after the last key time selects the final segment (so
    // callers interpolating with t=1 land exactly on the last value)
    // instead of falling back to the first one.
    if key_times.len() >= 2 && progress >= key_times[key_times.len() - 1] {
        return key_times.len() - 1;
    }
    key_times.len().saturating_sub(2)
}

pub(crate) fn cubic_bezier(t: f64, x1: f64, y1: f64, x2: f64, y2: f64) -> f64 {
    let t = t.clamp(0.0, 1.0);
    if t < 0.001 {
        return 0.0;
    }
    if t > 0.999 {
        return 1.0;
    }

    let mut s = t;
    for _ in 0..8 {
        let x = bezier_x(s, x1, x2) - t;
        if x.abs() < 0.0001 {
            break;
        }
        let dx = bezier_dx(s, x1, x2);
        if dx.abs() < 0.0001 {
            break;
        }
        s -= x / dx;
        s = s.clamp(0.0, 1.0);
    }
    bezier_y(s, y1, y2)
}

fn bezier_x(s: f64, x1: f64, x2: f64) -> f64 {
    let s2 = s * s;
    let s3 = s2 * s;
    let one_minus_s = 1.0 - s;
    let one_minus_s2 = one_minus_s * one_minus_s;
    3.0 * one_minus_s2 * s * x1 + 3.0 * one_minus_s * s2 * x2 + s3
}

fn bezier_dx(s: f64, x1: f64, x2: f64) -> f64 {
    let s2 = s * s;
    let one_minus_s = 1.0 - s;
    3.0 * one_minus_s * one_minus_s * x1 + 6.0 * one_minus_s * s * (x2 - x1) + 3.0 * s2 * (1.0 - x2)
}

fn bezier_y(s: f64, y1: f64, y2: f64) -> f64 {
    let s2 = s * s;
    let s3 = s2 * s;
    let one_minus_s = 1.0 - s;
    let one_minus_s2 = one_minus_s * one_minus_s;
    3.0 * one_minus_s2 * s * y1 + 3.0 * one_minus_s * s2 * y2 + s3
}

/// Interpolate between numeric values based on progress
pub fn interpolate_number(values: &[f64], progress: f64, discrete: bool) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    if values.len() == 1 {
        return values[0];
    }

    if discrete {
        let count = values.len();
        let i = (progress * count as f64).floor() as usize;
        return values[i.min(count - 1)];
    }

    let segment_count = values.len() - 1;
    let index_f = progress * segment_count as f64;
    let i = (index_f.floor() as usize).min(segment_count - 1);
    let t = index_f - i as f64;
    values[i] + (values[i + 1] - values[i]) * t
}

/// Interpolate a list of numbers (e.g., for stroke-dasharray)
/// Returns Vec<f64> directly instead of String to avoid per-frame allocations
pub fn interpolate_number_list(values: &[Vec<f32>], progress: f64, discrete: bool) -> Vec<f64> {
    if values.is_empty() {
        return Vec::new();
    }
    if values.len() == 1 {
        return values[0].iter().map(|v| *v as f64).collect();
    }

    let count = values.len();
    if discrete {
        let i = (progress * count as f64).floor() as usize;
        return values[i.min(count - 1)].iter().map(|v| *v as f64).collect();
    }

    let segment_count = count - 1;
    let index_f = progress * segment_count as f64;
    let i = (index_f.floor() as usize).min(segment_count - 1);
    let t = index_f - i as f64;

    let v1 = &values[i];
    let v2 = &values[i + 1];

    if v1.len() != v2.len() {
        return if t < 0.5 { v1 } else { v2 }
            .iter()
            .map(|v| *v as f64)
            .collect();
    }

    v1.iter()
        .zip(v2.iter())
        .map(|(n1, n2)| (*n1 + (*n2 - *n1) * t as f32) as f64)
        .collect()
}

/// Returns [u8; 3] RGB directly instead of hex String to avoid per-frame allocations.
/// Blink SMIL color animation interpolates in sRGB for legacy compatibility.
pub fn interpolate_color(values: &[[u8; 3]], progress: f64, discrete: bool) -> [u8; 3] {
    if values.is_empty() {
        return [0, 0, 0];
    }
    if values.len() == 1 {
        return values[0];
    }

    let count = values.len();
    if discrete {
        let i = (progress * count as f64).floor() as usize;
        return values[i.min(count - 1)];
    }

    let segment_count = count - 1;
    let index_f = progress * segment_count as f64;
    let i = (index_f.floor() as usize).min(segment_count - 1);
    let t = index_f - i as f64;

    let c1 = values[i];
    let c2 = values[i + 1];

    let lerp = |a: u8, b: u8| -> u8 {
        (a as f64 + (b as f64 - a as f64) * t)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    [lerp(c1[0], c2[0]), lerp(c1[1], c2[1]), lerp(c1[2], c2[2])]
}

pub fn interpolate_pan(values: &[(f64, f64)], progress: f64, discrete: bool) -> (f64, f64) {
    if values.is_empty() {
        return (0.0, 0.0);
    }
    if values.len() == 1 {
        return values[0];
    }

    let count = values.len();
    if discrete {
        let i = (progress * count as f64).floor() as usize;
        return values[i.min(count - 1)];
    }

    let seg = count - 1;
    let i = ((progress * seg as f64).floor() as usize).min(seg - 1);
    let t = progress * seg as f64 - i as f64;

    let (x1, y1) = values[i];
    let (x2, y2) = values[i + 1];
    (x1 + (x2 - x1) * t, y1 + (y2 - y1) * t)
}

pub fn interpolate_rotate(values: &[f64], progress: f64, discrete: bool) -> f64 {
    interpolate_number(values, progress, discrete)
}

pub fn interpolate_scale(values: &[(f64, f64)], progress: f64, discrete: bool) -> (f64, f64) {
    if values.is_empty() {
        return (1.0, 1.0);
    }
    if values.len() == 1 {
        return values[0];
    }

    let count = values.len();
    if discrete {
        let i = (progress * count as f64).floor() as usize;
        return values[i.min(count - 1)];
    }

    let seg = count - 1;
    let i = ((progress * seg as f64).floor() as usize).min(seg - 1);
    let t = progress * seg as f64 - i as f64;
    (
        values[i].0 + (values[i + 1].0 - values[i].0) * t,
        values[i].1 + (values[i + 1].1 - values[i].1) * t,
    )
}

fn flatten_subpaths(path: &kurbo::BezPath, tolerance: f64) -> Vec<(Vec<kurbo::Point>, bool)> {
    let mut subpaths: Vec<(Vec<kurbo::Point>, bool)> = Vec::new();
    path.flatten(tolerance, |el| match el {
        kurbo::PathEl::MoveTo(p) => subpaths.push((vec![p], false)),
        kurbo::PathEl::LineTo(p) => {
            if let Some(cur) = subpaths.last_mut() {
                cur.0.push(p);
            }
        }
        kurbo::PathEl::ClosePath => {
            if let Some(cur) = subpaths.last_mut() {
                cur.1 = true;
                if let Some(first) = cur.0.first().copied() {
                    cur.0.push(first);
                }
            }
        }
        _ => {}
    });
    subpaths
}

/// Uniform arc-length resampling of a polyline to `n` points.
fn resample_polyline(pts: &[kurbo::Point], n: usize) -> Vec<kurbo::Point> {
    if pts.is_empty() || n == 0 {
        return Vec::new();
    }
    if pts.len() == 1 || n == 1 {
        return vec![pts[0]];
    }
    let mut cum = vec![0.0f64];
    for w in pts.windows(2) {
        cum.push(cum.last().unwrap() + (w[1] - w[0]).hypot());
    }
    let total = *cum.last().unwrap();
    if total <= 0.0 {
        return vec![pts[0]; n];
    }
    let mut out = Vec::with_capacity(n);
    let mut seg = 0usize;
    for i in 0..n {
        let target = total * i as f64 / (n - 1) as f64;
        while seg + 1 < pts.len() - 1 && cum[seg + 1] < target {
            seg += 1;
        }
        let seg_len = (cum[seg + 1] - cum[seg]).max(f64::EPSILON);
        let t = ((target - cum[seg]) / seg_len).clamp(0.0, 1.0);
        out.push(lerp_point(pts[seg], pts[seg + 1], t));
    }
    out
}

/// Promote one element to cubic form, given the current point. Used when
/// the two morph paths have equal segment counts but differing command
/// types (Blink's path blender promotes LineTo/QuadTo to CurveTo rather
/// than flipping discretely). Endpoints are preserved exactly.
fn promote_to_cubic(
    el: &kurbo::PathEl,
    current: kurbo::Point,
) -> (kurbo::PathEl, kurbo::Point) {
    match *el {
        kurbo::PathEl::MoveTo(p) => (kurbo::PathEl::MoveTo(p), p),
        kurbo::PathEl::LineTo(p) => {
            let c1 = kurbo::Point::new(
                current.x + (p.x - current.x) / 3.0,
                current.y + (p.y - current.y) / 3.0,
            );
            let c2 = kurbo::Point::new(
                current.x + 2.0 * (p.x - current.x) / 3.0,
                current.y + 2.0 * (p.y - current.y) / 3.0,
            );
            (kurbo::PathEl::CurveTo(c1, c2, p), p)
        }
        kurbo::PathEl::QuadTo(c, p) => {
            // Degree-elevate the quadratic to a cubic.
            let c1 = kurbo::Point::new(
                current.x + 2.0 * (c.x - current.x) / 3.0,
                current.y + 2.0 * (c.y - current.y) / 3.0,
            );
            // c2 = (2/3)c + (1/3)p (standard degree elevation)
            let c2 = kurbo::Point::new(2.0 * c.x / 3.0 + p.x / 3.0, 2.0 * c.y / 3.0 + p.y / 3.0);
            (kurbo::PathEl::CurveTo(c1, c2, p), p)
        }
        kurbo::PathEl::CurveTo(c1, c2, p) => (kurbo::PathEl::CurveTo(c1, c2, p), p),
        kurbo::PathEl::ClosePath => (kurbo::PathEl::ClosePath, current),
    }
}

/// Distance between two paths for `calcMode="paced"` morph timing:
/// sum of point distances after arc-length resampling.
pub fn path_pair_distance(a: &kurbo::BezPath, b: &kurbo::BezPath) -> f64 {
    let fa = flatten_subpaths(a, 0.5);
    let fb = flatten_subpaths(b, 0.5);
    if fa.len() == fb.len() && !fa.is_empty() {
        fa.iter()
            .zip(fb.iter())
            .map(|((pa, _), (pb, _))| {
                let n = pa.len().max(pb.len());
                let ra = resample_polyline(pa, n);
                let rb = resample_polyline(pb, n);
                ra.iter()
                    .zip(rb.iter())
                    .map(|(x, y)| (*x - *y).hypot())
                    .sum::<f64>()
            })
            .sum()
    } else {
        // Fall back to whole-path resampling ignoring subpath structure.
        let pa: Vec<kurbo::Point> = fa.iter().flat_map(|(p, _)| p.iter().copied()).collect();
        let pb: Vec<kurbo::Point> = fb.iter().flat_map(|(p, _)| p.iter().copied()).collect();
        let n = pa.len().max(pb.len());
        if n < 2 {
            return 0.0;
        }
        let ra = resample_polyline(&pa, n);
        let rb = resample_polyline(&pb, n);
        ra.iter().zip(rb.iter()).map(|(x, y)| (*x - *y).hypot()).sum()
    }
}

pub fn interpolate_path(
    from: &kurbo::BezPath,
    to: &kurbo::BezPath,
    progress: f64,
    discrete: bool,
) -> String {
    if discrete {
        return if progress < 0.5 {
            format_path(from)
        } else {
            format_path(to)
        };
    }

    let from_els: Vec<kurbo::PathEl> = from.elements().to_vec();
    let to_els: Vec<kurbo::PathEl> = to.elements().to_vec();

    let type_mismatch = from_els.len() == to_els.len()
        && from_els
            .iter()
            .zip(to_els.iter())
            .any(|(f, t)| std::mem::discriminant(f) != std::mem::discriminant(t));
    // Blink's SVGPathBlender flips discretely when the segment counts
    // differ (verified against Chrome: triangle→square holds the triangle
    // until the segment midpoint, then jumps). Arc-length resampling was
    // tried here and discarded — it cuts corners and diverges at every
    // progress value, including 0.
    if from_els.len() != to_els.len() {
        return if progress < 0.5 {
            format_path(from)
        } else {
            format_path(to)
        };
    }
    // Equal counts but differing command types: promote both sides to
    // cubics (preserving endpoints/vertices) and blend control points.
    if type_mismatch {
        let mut result = Vec::with_capacity(from_els.len());
        let (mut cur_f, mut cur_t) = (kurbo::Point::ZERO, kurbo::Point::ZERO);
        let mut start_f = kurbo::Point::ZERO;
        let mut start_t = kurbo::Point::ZERO;
        for (f, t) in from_els.iter().zip(to_els.iter()) {
            let (pf, nf) = promote_to_cubic(f, cur_f);
            let (pt, nt) = promote_to_cubic(t, cur_t);
            if let kurbo::PathEl::MoveTo(p) = pf {
                start_f = p;
            }
            if let kurbo::PathEl::MoveTo(p) = pt {
                start_t = p;
            }
            cur_f = nf;
            cur_t = nt;
            if matches!(pf, kurbo::PathEl::ClosePath) {
                cur_f = start_f;
                cur_t = start_t;
            }
            let el = match (pf, pt) {
                (kurbo::PathEl::MoveTo(a), kurbo::PathEl::MoveTo(b)) => {
                    kurbo::PathEl::MoveTo(lerp_point(a, b, progress))
                }
                (kurbo::PathEl::CurveTo(a1, a2, a), kurbo::PathEl::CurveTo(b1, b2, b)) => {
                    kurbo::PathEl::CurveTo(
                        lerp_point(a1, b1, progress),
                        lerp_point(a2, b2, progress),
                        lerp_point(a, b, progress),
                    )
                }
                (kurbo::PathEl::ClosePath, kurbo::PathEl::ClosePath) => kurbo::PathEl::ClosePath,
                // One side closed, the other not (counts matched but
                // structure differs): use the from-side element.
                _ => pf,
            };
            result.push(el);
        }
        return format_path(&kurbo::BezPath::from_vec(result));
    }

    // Interpolate segment by segment
    let mut result = Vec::with_capacity(from_els.len());
    for (f, t) in from_els.iter().zip(to_els.iter()) {
        let el = match (f, t) {
            (kurbo::PathEl::MoveTo(fp), kurbo::PathEl::MoveTo(tp)) => {
                kurbo::PathEl::MoveTo(lerp_point(*fp, *tp, progress))
            }
            (kurbo::PathEl::LineTo(fp), kurbo::PathEl::LineTo(tp)) => {
                kurbo::PathEl::LineTo(lerp_point(*fp, *tp, progress))
            }
            (kurbo::PathEl::QuadTo(fc, fp), kurbo::PathEl::QuadTo(tc, tp)) => {
                kurbo::PathEl::QuadTo(
                    lerp_point(*fc, *tc, progress),
                    lerp_point(*fp, *tp, progress),
                )
            }
            (kurbo::PathEl::CurveTo(fc1, fc2, fp), kurbo::PathEl::CurveTo(tc1, tc2, tp)) => {
                kurbo::PathEl::CurveTo(
                    lerp_point(*fc1, *tc1, progress),
                    lerp_point(*fc2, *tc2, progress),
                    lerp_point(*fp, *tp, progress),
                )
            }
            (kurbo::PathEl::ClosePath, kurbo::PathEl::ClosePath) => kurbo::PathEl::ClosePath,
            // Mismatched segment types: use source
            _ => *f,
        };
        result.push(el);
    }

    let interpolated = kurbo::BezPath::from_vec(result);
    format_path(&interpolated)
}

fn lerp_point(a: kurbo::Point, b: kurbo::Point, t: f64) -> kurbo::Point {
    kurbo::Point::new(a.x + (b.x - a.x) * t, a.y + (b.y - a.y) * t)
}

fn format_path(path: &kurbo::BezPath) -> String {
    use std::fmt::Write;
    let mut s = String::new();
    for el in path.elements() {
        match el {
            kurbo::PathEl::MoveTo(p) => write!(s, "M{:.4},{:.4} ", p.x, p.y).unwrap(),
            kurbo::PathEl::LineTo(p) => write!(s, "L{:.4},{:.4} ", p.x, p.y).unwrap(),
            kurbo::PathEl::QuadTo(c, p) => {
                write!(s, "Q{:.4},{:.4} {:.4},{:.4} ", c.x, c.y, p.x, p.y).unwrap()
            }
            kurbo::PathEl::CurveTo(c1, c2, p) => write!(
                s,
                "C{:.4},{:.4} {:.4},{:.4} {:.4},{:.4} ",
                c1.x, c1.y, c2.x, c2.y, p.x, p.y
            )
            .unwrap(),
            kurbo::PathEl::ClosePath => write!(s, "Z ").unwrap(),
        }
    }
    s.trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::SmilAttributes;

    #[test]
    fn delayed_animation_returns_none_before_begin() {
        let smil = SmilAttributes {
            begin: 1000.0,
            dur: 1000.0,
            fill: "freeze".to_string(),
            ..Default::default()
        };

        assert_eq!(calculate_progress(0.0, &smil, &EasingType::Linear), None);
        assert_eq!(calculate_progress(500.0, &smil, &EasingType::Linear), None);
        assert_eq!(calculate_progress(1000.0, &smil, &EasingType::Linear), Some(0.0));
        assert_eq!(calculate_progress(1500.0, &smil, &EasingType::Linear), Some(0.5));
        assert_eq!(calculate_progress(2000.0, &smil, &EasingType::Linear), Some(1.0));
        assert_eq!(calculate_progress(3000.0, &smil, &EasingType::Linear), Some(1.0));
    }

    #[test]
    fn morph_with_mismatched_segment_counts_flips_discretely() {
        // Blink's SVGPathBlender: differing segment counts flip at the
        // segment midpoint (verified against Chrome on 25_morph:
        // triangle held until midpoint, then square). Resampling by arc
        // length was tried and cut corners — do not revive it here.
        let from = kurbo::BezPath::from_vec(
            crate::utils::parse_svg_path("M200,80 L320,320 L80,320 Z").expect("triangle"),
        );
        let to = kurbo::BezPath::from_vec(
            crate::utils::parse_svg_path("M100,100 L300,100 L300,300 L100,300 Z")
                .expect("square"),
        );
        assert_eq!(interpolate_path(&from, &to, 0.25, false), format_path(&from));
        assert_eq!(interpolate_path(&from, &to, 0.75, false), format_path(&to));
        // Endpoints/progress 0 are exact on the matching side.
        assert_eq!(interpolate_path(&from, &to, 0.0, false), format_path(&from));
    }

    #[test]
    fn morph_with_equal_counts_type_mismatch_promotes_to_cubic() {
        // LineTo vs QuadTo with equal counts: promote both to cubics and
        // blend — endpoints preserved, result differs from both inputs.
        let from = kurbo::BezPath::from_vec(
            crate::utils::parse_svg_path("M0,0 L100,0 L100,100").expect("lines"),
        );
        let to = kurbo::BezPath::from_vec(
            crate::utils::parse_svg_path("M0,0 Q50,50 100,0 L100,100").expect("quad+line"),
        );
        let mid = interpolate_path(&from, &to, 0.25, false);
        assert_ne!(mid, format_path(&from));
        assert_ne!(mid, format_path(&to));
        assert!(crate::utils::parse_svg_path(&mid).is_ok(), "result parses: {mid}");
        // Final endpoint stays (100,100) at any progress.
        assert!(mid.contains("100.0000,100.0000"), "endpoint preserved: {mid}");
    }

    #[test]
    fn fractional_repeat_count_freezes_at_fractional_progress() {
        let smil = SmilAttributes {
            begin: 0.0,
            dur: 2000.0,
            repeat_count: Some(2.5), // Total active dur = 5000ms
            fill: "freeze".to_string(),
            ..Default::default()
        };

        // During run:
        assert_eq!(calculate_progress(0.0, &smil, &EasingType::Linear), Some(0.0));
        assert_eq!(calculate_progress(2000.0, &smil, &EasingType::Linear), Some(0.0));
        assert_eq!(calculate_progress(4000.0, &smil, &EasingType::Linear), Some(0.0));
        assert_eq!(calculate_progress(4500.0, &smil, &EasingType::Linear), Some(0.25));

        // At end (5000ms) and after (6000ms):
        assert_eq!(calculate_progress(5000.0, &smil, &EasingType::Linear), Some(0.5));
        assert_eq!(calculate_progress(6000.0, &smil, &EasingType::Linear), Some(0.5));
    }
}
