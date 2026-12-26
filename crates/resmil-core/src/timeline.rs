use crate::parser::extract_primitives;
use crate::schema::{EasingType, Primitive, SmilAttributes};
use crate::Result;
use serde::Serialize;
use std::collections::{HashMap, HashSet};

/// Typed attribute values - avoids String allocations and parsing per frame
#[derive(Clone, PartialEq, Debug)]
pub enum AttributeValue {
    Number(f64),
    Color([u8; 3]),
    DashArray(Vec<f64>),
    Visibility(VisibilityValue),
    String(String), // fallback for Set animations
}

impl AttributeValue {
    /// Create a Number variant rounded to 4 decimal places for frame dedup consistency
    pub fn number(val: f64) -> Self {
        AttributeValue::Number((val * 10000.0).round() / 10000.0)
    }

    /// Create a DashArray variant with values rounded to 4 decimal places
    pub fn dash_array(vals: Vec<f64>) -> Self {
        AttributeValue::DashArray(
            vals.into_iter()
                .map(|v| (v * 10000.0).round() / 10000.0)
                .collect(),
        )
    }
}

#[derive(Clone, PartialEq, Copy, Debug)]
pub enum VisibilityValue {
    Visible,
    Hidden,
    Collapse,
}

/// Holds the parsed animation state
pub struct SmilTimeline {
    pub primitives: Vec<Primitive>,
    pub by_target: HashMap<String, Vec<Primitive>>,
    pub duration_ms: f64,
}

fn is_set_active_at(time_ms: f64, smil: &crate::schema::SmilAttributes) -> bool {
    if time_ms < smil.begin {
        return false;
    }

    // <set> with no explicit duration/end behaves as indefinite after begin.
    if smil.dur <= 0.0 && smil.end.is_none() {
        return true;
    }

    let repeat = smil.repeat_count.unwrap_or(1.0);
    let active_dur = smil.dur * repeat;
    let effective_end = smil.end.map_or(active_dur, |end| {
        (end - smil.begin).min(active_dur).max(0.0)
    });

    if effective_end <= 0.0 {
        return smil.fill == "freeze";
    }

    if time_ms - smil.begin < effective_end {
        true
    } else {
        smil.fill == "freeze"
    }
}

/// Compute the active end time for a primitive, factoring in repeatDur, min, max.
/// Used by the frozen-check in get_state() to match calculate_progress() behavior.
fn compute_active_end(smil: &SmilAttributes) -> f64 {
    // Per Blink: dur <= 0 is treated as Unresolved — animation never activates or freezes.
    if smil.dur <= 0.0 {
        return f64::INFINITY;
    }
    // Animations whose entire interval ended at or before document time 0
    // are treated as never-active (matching Chrome behavior).
    {
        let rc = smil.repeat_count.unwrap_or(1.0);
        let total = smil.dur * rc;
        let active_end = smil.begin + total;
        if smil.begin < 0.0 && active_end <= 0.0 {
            return f64::INFINITY;
        }
    }
    let rc_dur = smil.dur * smil.repeat_count.unwrap_or(1.0);
    let repeating = match smil.repeat_dur {
        Some(rd) if rd > 0.0 && rd.is_finite() => rc_dur.min(rd),
        _ => rc_dur,
    };
    let pad = smil
        .end
        .map_or(repeating, |end| (end - smil.begin).min(repeating).max(0.0));
    let min_raw = smil.min.unwrap_or(0.0);
    let max_raw = smil.max.unwrap_or(f64::INFINITY);
    let (min_v, max_v) = if min_raw > max_raw {
        (0.0, f64::INFINITY)
    } else {
        (min_raw, max_raw)
    };
    smil.begin
        + if pad.is_finite() {
            pad.min(max_v).max(min_v)
        } else {
            pad
        }
}

/// Effective begin instance for `time_ms` under restart semantics.
/// Returns Some(begin) when a later instance start has taken over by
/// `time_ms`, None when the primary begin still governs.
fn restarted_begin(smil: &SmilAttributes, time_ms: f64) -> Option<f64> {
    if smil.extra_begins.is_empty() || smil.restart == "never" {
        return None;
    }
    let mut begins: Vec<f64> = Vec::with_capacity(smil.extra_begins.len() + 1);
    begins.push(smil.begin);
    begins.extend(smil.extra_begins.iter().copied());
    begins.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let mut current = begins[0];
    for &b in &begins[1..] {
        if b > time_ms {
            break;
        }
        let should_restart = match smil.restart.as_str() {
            "whenNotActive" => {
                let mut prev = smil.clone();
                prev.begin = current;
                b >= compute_active_end(&prev)
            }
            _ => true, // "always" (default) and any unrecognized value
        };
        if should_restart {
            current = b;
        }
    }
    if (current - smil.begin).abs() > 0.001 {
        Some(current)
    } else {
        None
    }
}

/// Holds the animation state at a given time - comparable for frame deduplication
#[derive(Clone, PartialEq, Default)]
pub struct SmilState {
    pub values: HashMap<String, HashMap<String, AttributeValue>>, // Active values (typed)
    pub frozen: HashMap<String, HashMap<String, AttributeValue>>, // Frozen values (typed)
    pub transforms: HashMap<String, usvg::Transform>,
    /// Per-frame *geometry* transforms for shape elements whose size is
    /// animated (`width`/`height`/`r`). Blink re-lays the shape out, so the
    /// fill (patterns, gradients) and any stroke keep their authored metrics.
    /// Emulating the change with a canvas CTM would instead scale the pattern
    /// tiles and the stroke with the shape. The renderer therefore bakes this
    /// transform into the path itself and keeps it out of `transforms`.
    pub geometry_transforms: HashMap<String, usvg::Transform>,
    /// IDs of elements whose `transforms` entry is a DELTA that must be
    /// composed over the element's existing base transform
    /// (final = base * delta), not an absolute replacement.
    ///
    /// Per-frame semantics, computed from the *active* primitives:
    /// - Dimension (width/x/r…) and Motion deltas always compose — they are
    ///   not transform-attribute animations at all (Blink's animateMotion is
    ///   supplemental to the element transform).
    /// - Skew with additive="sum" composes; additive="replace" does not.
    /// - Pan/Scale/Rotate: compose iff every active one is additive="sum".
    ///   If any active replace-mode animateTransform contributes, the composed
    ///   result already replaces the base and must be used as-is.
    ///
    /// (Field name kept for API/WASM compatibility.)
    pub additive_sum_ids: std::collections::HashSet<String>,
    /// IDs whose `transforms` entry comes from `<animateMotion>` (with no
    /// active replace-mode animateTransform): Blink applies the motion
    /// transform OUTERMOST, i.e. final = motion * base — the motion path
    /// is in parent user space, not in the element's rotated/scaled
    /// local frame. Verified against Chrome (54_motion_transform:
    /// base translate+rotate with a vertical motion path). These IDs
    /// also appear in `additive_sum_ids`; renderers must check this set
    /// first.
    pub motion_ids: std::collections::HashSet<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PrimitiveRuntimeStatus {
    Active,
    Frozen,
}

#[derive(Debug, Clone, Serialize)]
pub struct PrimitiveInspection {
    pub doc_order: usize,
    pub primitive_type: String,
    pub target_id: String,
    pub animation_id: String,
    pub attribute_name: String,
    pub begin_ms: f64,
    pub dur_ms: f64,
    pub active_end_ms: Option<f64>,
    pub fill: String,
    pub additive: String,
    pub accumulate: String,
    pub status: PrimitiveRuntimeStatus,
    pub progress: Option<f64>,
    pub affects_state: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct TimelineInspection {
    pub time_ms: f64,
    pub active: Vec<PrimitiveInspection>,
    pub frozen: Vec<PrimitiveInspection>,
}

impl SmilTimeline {
    pub fn new(primitives: Vec<Primitive>) -> Self {
        let mut by_target = HashMap::new();
        let mut max_end = 0.0;
        let mut max_single_cycle = 0.0;
        for p in &primitives {
            if let Some(smil) = get_smil(p) {
                if smil.invalid {
                    continue;
                }
                if smil.dur.is_finite() && smil.dur > 0.0 {
                    let single_end = smil.begin + smil.dur;
                    if single_end > max_single_cycle && single_end < 3600000.0 {
                        max_single_cycle = single_end;
                    }
                }
                let rc_dur = smil.dur * smil.repeat_count.unwrap_or(1.0);
                // Factor in repeatDur: min(repeatCount * dur, repeatDur)
                let repeating = match smil.repeat_dur {
                    Some(rd) if rd > 0.0 && rd.is_finite() => rc_dur.min(rd),
                    _ => rc_dur,
                };
                let end = smil.begin + repeating;
                if end > max_end && end < 3600000.0 {
                    max_end = end;
                }
            }
            let id = match p {
                Primitive::Pan(x) => x.target_id.clone(),
                Primitive::Scale(x) => x.target_id.clone(),
                Primitive::Rotate(x) => x.target_id.clone(),
                Primitive::Skew(x) => x.target_id.clone(),
                Primitive::Opacity(x) => x.target_id.clone(),
                Primitive::Set(x) => x.target_id.clone(),
                Primitive::Color(x) => x.target_id.clone(),
                Primitive::Dimension(x) => x.target_id.clone(),
                Primitive::Draw(x) => x.target_id.clone(),
                Primitive::Motion(x) => x.target_id.clone(),
                Primitive::Morph(x) => x.target_id.clone(),
                Primitive::Points(x) => x.target_id.clone(),
                Primitive::ViewBox(x) => x.target_id.clone(),
                Primitive::GenericNumber(x) => x.target_id.clone(),
                Primitive::GenericColor(x) => x.target_id.clone(),
                Primitive::GenericString(x) => x.target_id.clone(),
                Primitive::None => continue,
            };
            by_target.entry(id).or_insert_with(Vec::new).push(p.clone());
        }
        let duration_ms = if max_end > 0.0 {
            max_end
        } else {
            max_single_cycle
        };
        SmilTimeline {
            primitives,
            by_target,
            duration_ms,
        }
    }

    pub fn parse(svg: &str) -> Result<Self> {
        let primitives = extract_primitives(svg)?;
        let mut timeline = Self::new(primitives);
        timeline.resolve_syncbase_references();
        Ok(timeline)
    }

    /// Resolve begin/end condition lists (offset times, syncbase
    /// `id.begin±off` / `id.end±off`) to fixed point. Event conditions
    /// (click, accessKey, wallclock, …) cannot fire in offline rendering:
    /// a primitive whose begin conditions are all events resolves to
    /// `begin = INFINITY` (never starts). Additional begin instances are
    /// kept in `extra_begins` for restart handling in `get_state`.
    pub fn resolve_syncbase_references(&mut self) {
        use crate::animation::condition::ConditionType;
        for _ in 0..256 {
            let mut changed = false;
            // id -> (begin, effective_end) using current resolved values.
            let mut anim_map: HashMap<String, (f64, f64)> = HashMap::new();
            for p in &self.primitives {
                if let Some(smil) = get_smil(p) {
                    // `id.end` refers to the end of the element's *last*
                    // interval. A begin list (`begin="0s;1s"`) creates several
                    // intervals — but `restart` decides which begin instances
                    // actually take effect, so simulate them.
                    let active_dur = compute_active_end(smil) - smil.begin;
                    let end = if active_dur.is_finite() {
                        let restart = smil.restart.as_str();
                        let mut last_begin: Option<f64> = None;
                        let mut cur_end = f64::NEG_INFINITY;
                        for b in std::iter::once(smil.begin).chain(
                            smil.extra_begins.iter().copied(),
                        ) {
                            let starts = match restart {
                                "never" => last_begin.is_none(),
                                "whenNotActive" => b >= cur_end,
                                _ => true,
                            };
                            if starts {
                                last_begin = Some(b);
                                cur_end = b + active_dur;
                            }
                        }
                        last_begin.unwrap_or(smil.begin) + active_dur
                    } else {
                        compute_active_end(smil)
                    };
                    if !smil.id.is_empty() {
                        anim_map.insert(smil.id.clone(), (smil.begin, end));
                    }
                    // Blink also accepts the *target element* id in a
                    // syncbase reference (`begin="r1.end"` on a sibling),
                    // which authors use far more often than animation ids.
                    if let Some(target) = primitive_target_id(p) {
                        if !target.is_empty() && !smil.id.eq(target) {
                            anim_map
                                .entry(target.to_string())
                                .and_modify(|(b, e)| {
                                    *b = b.min(smil.begin);
                                    *e = e.max(end);
                                })
                                .or_insert((smil.begin, end));
                        }
                    }
                }
            }

            for p in &mut self.primitives {
                let Some(smil) = get_smil_mut(p) else { continue };
                if smil.conditions.is_empty() {
                    // Legacy single syncbase string (whole-string form):
                    // conditions are normally also parsed for it, but keep
                    // the old path as a safety net.
                    if let Some(sync_str) = smil.syncbase_begin.clone() {
                        if let Some((base_id, rest)) = sync_str.split_once('.') {
                            let is_end = rest.starts_with("end");
                            let offset_idx =
                                rest.find(['+', '-']).unwrap_or(rest.len());
                            let offset_ms = parse_offset_time_helper(&rest[offset_idx..]);
                            if let Some(&(base_begin, base_end)) = anim_map.get(base_id) {
                                let new_begin =
                                    if is_end { base_end } else { base_begin } + offset_ms;
                                if (smil.begin - new_begin).abs() > 0.001 {
                                    smil.begin = new_begin;
                                    changed = true;
                                }
                            }
                        }
                    }
                    continue;
                }
                let resolve_cond = |cond: &crate::animation::condition::SmilCondition| {
                    match cond.condition_type {
                        ConditionType::Offset => Some(cond.offset.0),
                        ConditionType::Syncbase => anim_map.get(&cond.syncbase_id).map(
                            |(base_begin, base_end)| {
                                let base = if cond.event_name == "end" {
                                    *base_end
                                } else {
                                    *base_begin
                                };
                                base + cond.offset.0
                            },
                        ),
                        ConditionType::EventBase => None,
                    }
                };

                // --- begin instances ---
                let begin_conds: Vec<_> = smil
                    .conditions
                    .iter()
                    .filter(|c| c.is_begin_condition)
                    .collect();
                if !begin_conds.is_empty() {
                    let mut begins: Vec<f64> = begin_conds
                        .iter()
                        .filter_map(|c| resolve_cond(c))
                        .filter(|t| t.is_finite())
                        .collect();
                    begins.sort_by(|a, b| a.partial_cmp(b).unwrap());
                    begins.dedup_by(|a, b| (*a - *b).abs() <= 0.001);
                    if !begins.is_empty() {
                        if (smil.begin - begins[0]).abs() > 0.001 {
                            smil.begin = begins[0];
                            changed = true;
                        }
                        let extras: Vec<f64> = begins[1..].to_vec();
                        if smil.extra_begins != extras {
                            smil.extra_begins = extras;
                            changed = true;
                        }
                    } else if begin_conds
                        .iter()
                        .all(|c| c.condition_type == ConditionType::EventBase)
                        && smil.begin.is_finite() {
                            smil.begin = f64::INFINITY;
                            changed = true;
                        }
                    // Syncbase conditions referencing not-yet-resolved bases
                    // settle over iterations (changed is already tracked via
                    // begin/extra updates on the base primitives themselves).
                }

                // --- end instances (earliest wins) ---
                let end_conds: Vec<_> = smil
                    .conditions
                    .iter()
                    .filter(|c| !c.is_begin_condition)
                    .collect();
                if !end_conds.is_empty() {
                    let mut ends: Vec<f64> = end_conds
                        .iter()
                        .filter_map(|c| resolve_cond(c))
                        .filter(|t| t.is_finite())
                        .collect();
                    if !ends.is_empty() {
                        ends.sort_by(|a, b| a.partial_cmp(b).unwrap());
                        if smil.end != Some(ends[0]) {
                            smil.end = Some(ends[0]);
                            changed = true;
                        }
                    }
                }
            }
            if !changed {
                break;
            }
        }

        self.by_target.clear();
        for p in &self.primitives {
            let id = match p {
                Primitive::Pan(x) => x.target_id.clone(),
                Primitive::Scale(x) => x.target_id.clone(),
                Primitive::Rotate(x) => x.target_id.clone(),
                Primitive::Skew(x) => x.target_id.clone(),
                Primitive::Opacity(x) => x.target_id.clone(),
                Primitive::Set(x) => x.target_id.clone(),
                Primitive::Color(x) => x.target_id.clone(),
                Primitive::Dimension(x) => x.target_id.clone(),
                Primitive::Draw(x) => x.target_id.clone(),
                Primitive::Motion(x) => x.target_id.clone(),
                Primitive::Morph(x) => x.target_id.clone(),
                Primitive::Points(x) => x.target_id.clone(),
                Primitive::ViewBox(x) => x.target_id.clone(),
                Primitive::GenericNumber(x) => x.target_id.clone(),
                Primitive::GenericColor(x) => x.target_id.clone(),
                Primitive::GenericString(x) => x.target_id.clone(),
                Primitive::None => continue,
            };
            self.by_target
                .entry(id)
                .or_default()
                .push(p.clone());
        }
    }

    pub fn get_animated_ids(&self) -> HashSet<String> {
        self.by_target.keys().cloned().collect()
    }

    /// Returns only the IDs of elements with animateMotion (path-following) animations.
    /// Used to restrict t=0 position pre-baking to motion-path elements only.
    pub fn get_motion_ids(&self) -> HashSet<String> {
        self.by_target
            .iter()
            .filter(|(_, prims)| prims.iter().any(|p| matches!(p, Primitive::Motion(_))))
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// Static approximation of the per-state `additive_sum_ids` semantics:
    /// targets whose transform animations are all additive="sum"
    /// (Pan/Scale/Rotate/Skew), or which have only delta-style
    /// Dimension/Motion animations. Prefer the per-frame
    /// `SmilState::additive_sum_ids`, which reflects what is *active*
    /// at the sampled time.
    #[deprecated(
        since = "3.0.0",
        note = "static approximation; use per-frame SmilState::additive_sum_ids / motion_ids from get_state()"
    )]
    pub fn get_additive_sum_ids(&self) -> HashSet<String> {
        self.by_target
            .iter()
            .filter(|(_, prims)| {
                let has_replace = prims.iter().any(|p| match p {
                    crate::schema::Primitive::Pan(pan) => !pan.additive_val,
                    crate::schema::Primitive::Scale(s) => !s.additive_val,
                    crate::schema::Primitive::Rotate(r) => !r.additive_val,
                    crate::schema::Primitive::Skew(s) => !s.additive_val,
                    _ => false,
                });
                let has_delta = prims.iter().any(|p| {
                    matches!(
                        p,
                        crate::schema::Primitive::Pan(_)
                            | crate::schema::Primitive::Scale(_)
                            | crate::schema::Primitive::Rotate(_)
                            | crate::schema::Primitive::Skew(_)
                            | crate::schema::Primitive::Motion(_)
                            | crate::schema::Primitive::Dimension(_)
                    )
                });
                has_delta && !has_replace
            })
            .map(|(id, _)| id.clone())
            .collect()
    }

    pub fn get_state(&self, time_ms: f64) -> SmilState {
        let mut values: HashMap<String, HashMap<String, AttributeValue>> =
            HashMap::with_capacity(self.by_target.len());
        let mut frozen: HashMap<String, HashMap<String, AttributeValue>> =
            HashMap::with_capacity(self.by_target.len());
        let mut transforms = HashMap::with_capacity(self.by_target.len());
        let mut geometry_transforms = HashMap::with_capacity(self.by_target.len());
        let mut compose_with_base_ids: HashSet<String> = HashSet::new();
        let mut motion_ids: HashSet<String> = HashSet::new();

        let mut attr_priority: HashMap<&str, (f64, usize)> = HashMap::new();

        for (target_id, prims) in &self.by_target {
            let mut ts = usvg::Transform::default();
            let mut geom_ts = usvg::Transform::default();
            let mut has_geom_transform = false;
            let mut has_transform = false;
            let mut active_transforms = Vec::new();
            let mut target_values = HashMap::new();
            let mut target_frozen = HashMap::new();
            attr_priority.clear();
            for (doc_order, p) in prims.iter().enumerate() {
                let smil = get_smil(p).unwrap();
                if smil.invalid {
                    continue;
                }
                // Restart semantics: if a later begin instance has restarted
                // this animation by `time_ms`, evaluate against that
                // instance's begin instead of the primary begin.
                let restarted_begin = restarted_begin(smil, time_ms);
                let restarted_owner;
                let smil = match restarted_begin {
                    Some(b) => {
                        restarted_owner = {
                            let mut cloned = smil.clone();
                            cloned.begin = b;
                            cloned
                        };
                        &restarted_owner
                    }
                    None => smil,
                };

                // Special handling for <set> elements with duration/end/fill semantics.
                if let Primitive::Set(s) = p {
                    // Per SVG spec, only <animateTransform> may animate the transform
                    // attribute. <set attributeName="transform"> is invalid and must be
                    // ignored. (Blink: svg_animate_element.cc:270-275)
                    if s.attribute_name == "transform" {
                        continue;
                    }
                    if is_set_active_at(time_ms, smil) {
                        // Sandwich priority check for <set>
                        let sandwich_key = s.attribute_name.as_str();
                        let this_priority = (smil.begin, doc_order);
                        if let Some(&prev) = attr_priority.get(sandwich_key) {
                            if this_priority < prev {
                                continue; // Lower priority, skip
                            }
                        }
                        attr_priority.insert(sandwich_key, this_priority);

                        // Parse the value based on attribute type for consistency
                        let typed_value = match s.attribute_name.as_str() {
                            "opacity" | "stroke-opacity" | "fill-opacity" => {
                                if let Ok(num) = s.to_value.parse::<f64>() {
                                    AttributeValue::number(num)
                                } else {
                                    AttributeValue::String(s.to_value.clone())
                                }
                            }
                            "visibility" => match s.to_value.as_str() {
                                "visible" => AttributeValue::Visibility(VisibilityValue::Visible),
                                "hidden" => AttributeValue::Visibility(VisibilityValue::Hidden),
                                "collapse" => AttributeValue::Visibility(VisibilityValue::Collapse),
                                _ => AttributeValue::String(s.to_value.clone()),
                            },
                            "fill" | "stroke" => {
                                // Try to parse as color
                                if let Some(color) = crate::utils::parse_color(&s.to_value) {
                                    AttributeValue::Color(color)
                                } else {
                                    AttributeValue::String(s.to_value.clone())
                                }
                            }
                            _ => AttributeValue::String(s.to_value.clone()),
                        };
                        target_values.insert(s.attribute_name.clone(), typed_value);
                    }
                    continue;
                }

                let easing = match p {
                    Primitive::Opacity(x) => &x.easing,
                    Primitive::Pan(x) => &x.easing,
                    Primitive::Scale(x) => &x.easing,
                    Primitive::Rotate(x) => &x.easing,
                    Primitive::Skew(x) => &x.easing,
                    Primitive::Color(x) => &x.easing,
                    Primitive::Dimension(x) => &x.easing,
                    Primitive::Draw(x) => &x.easing,
                    Primitive::Motion(x) => &x.easing,
                    Primitive::Morph(x) => &x.easing,
                    Primitive::Points(x) => &x.easing,
                    Primitive::ViewBox(x) => &x.easing,
                    Primitive::GenericNumber(x) => &x.easing,
                    Primitive::GenericColor(x) => &x.easing,
                    Primitive::GenericString(x) => &x.easing,
                    _ => &EasingType::Linear,
                };
                let is_discrete = matches!(easing, EasingType::Discrete);

                if let Some(progress) =
                    crate::interpolate::calculate_progress(time_ms, smil, easing)
                {
                    match p {
                        Primitive::Opacity(o) => {
                            let mut val = crate::interpolate::interpolate_number(
                                &o.values,
                                progress,
                                is_discrete,
                            );
                            // accumulate="sum": add iteration * end_value per Blink's ComputeAnimatedNumber
                            if smil.accumulate == "sum" {
                                let iteration =
                                    crate::interpolate::calculate_iteration(time_ms, smil);
                                if iteration > 0 {
                                    let end_val = o.values.last().copied().unwrap_or(0.0);
                                    val += iteration as f64 * end_val;
                                }
                            }
                            let sandwich_key = o.attribute_name.as_str();
                            let this_priority = (smil.begin, doc_order);
                            if smil.additive == "sum" {
                                // Additive: accumulate on top of existing value
                                if let Some(AttributeValue::Number(existing)) =
                                    target_values.get(sandwich_key)
                                {
                                    target_values.insert(
                                        o.attribute_name.clone(),
                                        AttributeValue::number(existing + val),
                                    );
                                } else {
                                    target_values.insert(
                                        o.attribute_name.clone(),
                                        AttributeValue::number(val),
                                    );
                                }
                                attr_priority
                                    .entry(sandwich_key)
                                    .and_modify(|e| {
                                        if this_priority > *e {
                                            *e = this_priority;
                                        }
                                    })
                                    .or_insert(this_priority);
                            } else {
                                // Replace mode: only write if higher or equal priority
                                if let Some(&prev) = attr_priority.get(sandwich_key) {
                                    if this_priority >= prev {
                                        attr_priority.insert(sandwich_key, this_priority);
                                        target_values.insert(
                                            o.attribute_name.clone(),
                                            AttributeValue::number(val),
                                        );
                                    }
                                } else {
                                    attr_priority.insert(sandwich_key, this_priority);
                                    target_values.insert(
                                        o.attribute_name.clone(),
                                        AttributeValue::number(val),
                                    );
                                }
                            }
                        }
                        Primitive::GenericNumber(g) => {
                            let mut val = crate::interpolate::interpolate_number(
                                &g.values,
                                progress,
                                is_discrete,
                            );
                            if smil.accumulate == "sum" {
                                let iteration =
                                    crate::interpolate::calculate_iteration(time_ms, smil);
                                if iteration > 0 {
                                    let end_val = g.values.last().copied().unwrap_or(0.0);
                                    val += iteration as f64 * end_val;
                                }
                            }
                            let sandwich_key = g.attribute_name.as_str();
                            let this_priority = (smil.begin, doc_order);
                            if smil.additive == "sum" {
                                if let Some(AttributeValue::Number(existing)) =
                                    target_values.get(sandwich_key)
                                {
                                    target_values.insert(
                                        g.attribute_name.clone(),
                                        AttributeValue::number(existing + val),
                                    );
                                } else {
                                    target_values.insert(
                                        g.attribute_name.clone(),
                                        AttributeValue::number(val),
                                    );
                                }
                                attr_priority
                                    .entry(sandwich_key)
                                    .and_modify(|e| {
                                        if this_priority > *e {
                                            *e = this_priority;
                                        }
                                    })
                                    .or_insert(this_priority);
                            } else if attr_priority
                                .get(sandwich_key)
                                .is_none_or(|&prev| this_priority >= prev)
                            {
                                attr_priority.insert(sandwich_key, this_priority);
                                target_values.insert(
                                    g.attribute_name.clone(),
                                    AttributeValue::number(val),
                                );
                            }
                        }
                        Primitive::GenericColor(g) => {
                            let mut val = crate::interpolate::interpolate_color(
                                &g.values,
                                progress,
                                is_discrete,
                            );
                            if smil.accumulate == "sum" {
                                let iteration =
                                    crate::interpolate::calculate_iteration(time_ms, smil);
                                if iteration > 0 {
                                    let end = g.values.last().copied().unwrap_or([0, 0, 0]);
                                    val[0] =
                                        (val[0] as u32 + iteration * end[0] as u32).min(255) as u8;
                                    val[1] =
                                        (val[1] as u32 + iteration * end[1] as u32).min(255) as u8;
                                    val[2] =
                                        (val[2] as u32 + iteration * end[2] as u32).min(255) as u8;
                                }
                            }
                            let sandwich_key = g.attribute_name.as_str();
                            let this_priority = (smil.begin, doc_order);
                            if attr_priority
                                .get(sandwich_key)
                                .is_none_or(|&prev| this_priority >= prev)
                            {
                                attr_priority.insert(sandwich_key, this_priority);
                                target_values.insert(
                                    g.attribute_name.clone(),
                                    AttributeValue::Color(val),
                                );
                            }
                        }
                        Primitive::GenericString(g) => {
                            let value = interpolate_generic_string(
                                &g.values,
                                progress,
                                is_discrete,
                                &g.key_times,
                            );
                            let sandwich_key = g.attribute_name.as_str();
                            let this_priority = (smil.begin, doc_order);
                            if attr_priority
                                .get(sandwich_key)
                                .is_none_or(|&prev| this_priority >= prev)
                            {
                                attr_priority.insert(sandwich_key, this_priority);
                                target_values.insert(
                                    g.attribute_name.clone(),
                                    AttributeValue::String(value),
                                );
                            }
                        }
                        Primitive::Pan(_)
                        | Primitive::Scale(_)
                        | Primitive::Rotate(_)
                        | Primitive::Skew(_)
                        | Primitive::Motion(_)
                        | Primitive::Dimension(_) => {
                            active_transforms.push((smil.begin, doc_order, p, progress, smil.clone()));
                        }
                        Primitive::Morph(m) => {
                            // Path morphing — interpolate between d paths.
                            // Uses pre-parsed Bézier paths when available
                            // (built once in the morph handler).
                            let idx = crate::interpolate::find_segment(progress, &m.key_times);
                            let to_idx = (idx + 1).min(m.values.len() - 1);
                            let seg_start = m.key_times[idx];
                            let seg_end = m.key_times[to_idx.min(m.key_times.len() - 1)];
                            // Discrete calcMode holds the segment's start value.
                            let seg_progress = if is_discrete {
                                0.0
                            } else if (seg_end - seg_start).abs() > f64::EPSILON {
                                ((progress - seg_start) / (seg_end - seg_start)).clamp(0.0, 1.0)
                            } else {
                                1.0
                            };
                            let result = if let Some(parsed) = &m.parsed_values {
                                Some(crate::interpolate::interpolate_path(
                                    &parsed[idx],
                                    &parsed[to_idx],
                                    seg_progress,
                                    is_discrete,
                                ))
                            } else if let (Ok(from_els), Ok(to_els)) = (
                                crate::utils::parse_svg_path(&m.values[idx]),
                                crate::utils::parse_svg_path(&m.values[to_idx]),
                            ) {
                                Some(crate::interpolate::interpolate_path(
                                    &kurbo::BezPath::from_vec(from_els),
                                    &kurbo::BezPath::from_vec(to_els),
                                    seg_progress,
                                    is_discrete,
                                ))
                            } else {
                                None
                            };
                            if let Some(result) = result {
                                target_values
                                    .insert("d".to_string(), AttributeValue::String(result));
                            }
                        }
                        Primitive::Points(pts) => {
                            // Interpolate polygon/polyline points
                            let interpolated = interpolate_points(
                                &pts.values,
                                progress,
                                is_discrete,
                                &pts.key_times,
                            );
                            target_values
                                .insert("points".to_string(), AttributeValue::String(interpolated));
                        }
                        Primitive::ViewBox(vb) => {
                            // Interpolate viewBox 4-value list
                            let interpolated = interpolate_viewbox(
                                &vb.values,
                                progress,
                                is_discrete,
                                &vb.key_times,
                            );
                            target_values.insert(
                                "viewBox".to_string(),
                                AttributeValue::String(interpolated),
                            );
                        }
                        Primitive::Color(c) => {
                            let mut val = crate::interpolate::interpolate_color(
                                &c.values,
                                progress,
                                is_discrete,
                            );
                            // accumulate="sum": add iteration * end_color per channel
                            if smil.accumulate == "sum" {
                                let iteration =
                                    crate::interpolate::calculate_iteration(time_ms, smil);
                                if iteration > 0 {
                                    let end = c.values.last().copied().unwrap_or([0, 0, 0]);
                                    val[0] =
                                        (val[0] as u32 + iteration * end[0] as u32).min(255) as u8;
                                    val[1] =
                                        (val[1] as u32 + iteration * end[1] as u32).min(255) as u8;
                                    val[2] =
                                        (val[2] as u32 + iteration * end[2] as u32).min(255) as u8;
                                }
                            }
                            let sandwich_key = c.attribute_name.as_str();
                            let this_priority = (smil.begin, doc_order);
                            if let Some(&prev) = attr_priority.get(sandwich_key) {
                                if this_priority >= prev {
                                    attr_priority.insert(sandwich_key, this_priority);
                                    target_values.insert(
                                        c.attribute_name.clone(),
                                        AttributeValue::Color(val),
                                    );
                                }
                            } else {
                                attr_priority.insert(sandwich_key, this_priority);
                                target_values
                                    .insert(c.attribute_name.clone(), AttributeValue::Color(val));
                            }
                        }
                        Primitive::Draw(d) => {
                            let val = if d.attribute_name == "stroke-dasharray" {
                                let arr = crate::interpolate::interpolate_number_list(
                                    &d.values,
                                    progress,
                                    is_discrete,
                                );
                                AttributeValue::dash_array(arr)
                            } else {
                                let numeric_values: Vec<f64> = d
                                    .values
                                    .iter()
                                    .map(|v| v.first().copied().unwrap_or(0.0) as f64)
                                    .collect();
                                AttributeValue::number(crate::interpolate::interpolate_number(
                                    &numeric_values,
                                    progress,
                                    is_discrete,
                                ))
                            };
                            let sandwich_key = d.attribute_name.as_str();
                            let this_priority = (smil.begin, doc_order);
                            if let Some(&prev) = attr_priority.get(sandwich_key) {
                                if this_priority >= prev {
                                    attr_priority.insert(sandwich_key, this_priority);
                                    target_values.insert(d.attribute_name.clone(), val);
                                }
                            } else {
                                attr_priority.insert(sandwich_key, this_priority);
                                target_values.insert(d.attribute_name.clone(), val);
                            }
                        }
                        Primitive::Set(s) => {
                            target_values.insert(
                                s.attribute_name.clone(),
                                AttributeValue::String(s.to_value.clone()),
                            );
                        }
                        _ => {}
                    }
                } else if time_ms >= compute_active_end(smil) && smil.fill == "freeze" {
                    // Animation finished and is frozen
                    match p {
                        Primitive::Opacity(o) => {
                            let val = o.values.last().copied().unwrap_or(1.0);
                            target_frozen
                                .insert(o.attribute_name.clone(), AttributeValue::number(val));
                        }
                        Primitive::GenericNumber(g) => {
                            let val = g.values.last().copied().unwrap_or(0.0);
                            target_frozen.insert(
                                g.attribute_name.clone(),
                                AttributeValue::number(val),
                            );
                        }
                        Primitive::GenericColor(g) => {
                            let val =
                                crate::interpolate::interpolate_color(&g.values, 1.0, is_discrete);
                            target_frozen.insert(
                                g.attribute_name.clone(),
                                AttributeValue::Color(val),
                            );
                        }
                        Primitive::GenericString(g) => {
                            let val = g.values.last().cloned().unwrap_or_default();
                            target_frozen.insert(
                                g.attribute_name.clone(),
                                AttributeValue::String(val),
                            );
                        }
                        Primitive::Color(c) => {
                            let val =
                                crate::interpolate::interpolate_color(&c.values, 1.0, is_discrete);
                            target_frozen
                                .insert(c.attribute_name.clone(), AttributeValue::Color(val));
                        }
                        Primitive::Draw(d) => {
                            let val = if d.attribute_name == "stroke-dasharray" {
                                let arr = crate::interpolate::interpolate_number_list(
                                    &d.values,
                                    1.0,
                                    is_discrete,
                                );
                                AttributeValue::dash_array(arr)
                            } else {
                                let numeric_values: Vec<f64> = d
                                    .values
                                    .iter()
                                    .map(|v| v.first().copied().unwrap_or(0.0) as f64)
                                    .collect();
                                AttributeValue::number(crate::interpolate::interpolate_number(
                                    &numeric_values,
                                    1.0,
                                    is_discrete,
                                ))
                            };
                            target_frozen.insert(d.attribute_name.clone(), val);
                        }
                        Primitive::Set(s) => {
                            target_frozen.insert(
                                s.attribute_name.clone(),
                                AttributeValue::String(s.to_value.clone()),
                            );
                        }
                        Primitive::Pan(_)
                        | Primitive::Scale(_)
                        | Primitive::Rotate(_)
                        | Primitive::Skew(_)
                        | Primitive::Motion(_)
                        | Primitive::Dimension(_) => {
                            active_transforms.push((smil.begin, doc_order, p, 1.0, smil.clone()));
                        }
                        Primitive::Morph(m) => {
                            // Freeze at last path value
                            let last = m.values.last().cloned().unwrap_or_default();
                            target_frozen.insert("d".to_string(), AttributeValue::String(last));
                        }
                        Primitive::Points(pts) => {
                            // Freeze at last points value
                            let last = pts
                                .values
                                .last()
                                .map(|p| format_points(p))
                                .unwrap_or_default();
                            target_frozen
                                .insert("points".to_string(), AttributeValue::String(last));
                        }
                        Primitive::ViewBox(vb) => {
                            // Freeze at last viewBox value
                            let last = vb
                                .values
                                .last()
                                .map(format_viewbox)
                                .unwrap_or_default();
                            target_frozen
                                .insert("viewBox".to_string(), AttributeValue::String(last));
                        }
                        _ => {}
                    }
                } else if let Primitive::Dimension(d) = p {
                    if d.attribute_name != "textLength" {
                        if let Some(orig) = d.original_base {
                            if dimension_is_geometry_scale(d) {
                                has_geom_transform =
                                    apply_dimension_transform(&mut geom_ts, d, orig)
                                        || has_geom_transform;
                            } else {
                                has_transform =
                                    apply_dimension_transform(&mut ts, d, orig) || has_transform;
                            }
                        }
                    }
                }
            }

            if !target_values.is_empty() {
                values.insert(target_id.clone(), target_values);
            }
            if !target_frozen.is_empty() {
                frozen.insert(target_id.clone(), target_frozen);
            }

            // Compose-over-base determination (see SmilState::additive_sum_ids):
            // the composed `ts` is a delta over the element's base transform
            // unless an active replace-mode animateTransform contributed.
            // Dimension/Motion entries are always deltas, never replacements.
            let has_motion = active_transforms
                .iter()
                .any(|(_, _, p, _, _)| matches!(p, crate::schema::Primitive::Motion(_)));
            let has_replace_transform = active_transforms.iter().any(|(_, _, p, _, _)| match p {
                crate::schema::Primitive::Pan(x) => !x.additive_val,
                crate::schema::Primitive::Scale(x) => !x.additive_val,
                crate::schema::Primitive::Rotate(x) => !x.additive_val,
                crate::schema::Primitive::Skew(x) => !x.additive_val,
                _ => false,
            });

            active_transforms
                .sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap().then_with(|| a.1.cmp(&b.1)));
            for (_, _, p, progress, smil) in active_transforms {
                let easing = match p {
                    crate::schema::Primitive::Pan(x) => &x.easing,
                    crate::schema::Primitive::Scale(x) => &x.easing,
                    crate::schema::Primitive::Rotate(x) => &x.easing,
                    crate::schema::Primitive::Skew(x) => &x.easing,
                    crate::schema::Primitive::Dimension(x) => &x.easing,
                    crate::schema::Primitive::Motion(x) => &x.easing,
                    _ => &crate::schema::EasingType::Linear,
                };
                let is_discrete = matches!(easing, crate::schema::EasingType::Discrete);

                match p {
                    crate::schema::Primitive::Pan(pan) => {
                        let (mut x, mut y) =
                            crate::interpolate::interpolate_pan(&pan.values, progress, is_discrete);
                        if smil.accumulate == "sum" {
                            let iteration = crate::interpolate::calculate_iteration(time_ms, &smil);
                            if iteration > 0 {
                                let end = pan.values.last().copied().unwrap_or((0.0, 0.0));
                                x += iteration as f64 * end.0;
                                y += iteration as f64 * end.1;
                            }
                        }
                        let step_ts = usvg::Transform::new(1.0, 0.0, 0.0, 1.0, x, y);
                        if !pan.additive_val {
                            ts = step_ts;
                        } else {
                            ts = transform_multiply(ts, step_ts);
                        }
                        has_transform = true;
                    }
                    crate::schema::Primitive::Scale(s) => {
                        let (mut sx, mut sy) =
                            crate::interpolate::interpolate_scale(&s.values, progress, is_discrete);
                        if smil.accumulate == "sum" {
                            let iteration = crate::interpolate::calculate_iteration(time_ms, &smil);
                            if iteration > 0 {
                                let end = s.values.last().copied().unwrap_or((1.0, 1.0));
                                sx += iteration as f64 * end.0;
                                sy += iteration as f64 * end.1;
                            }
                        }
                        let step_ts = usvg::Transform::new(sx, 0.0, 0.0, sy, 0.0, 0.0);
                        if !s.additive_val {
                            ts = step_ts;
                        } else {
                            ts = transform_multiply(ts, step_ts);
                        }
                        has_transform = true;
                        if let (Some(from_op), Some(to_op)) = (s.from_opacity, s.to_opacity) {
                            let val = from_op + (to_op - from_op) * progress;
                            values
                                .entry(target_id.clone())
                                .or_default()
                                .insert("opacity".to_string(), AttributeValue::number(val));
                        }
                    }
                    crate::schema::Primitive::Rotate(r) => {
                        let mut angle = crate::interpolate::interpolate_rotate(
                            &r.values,
                            progress,
                            is_discrete,
                        );
                        if smil.accumulate == "sum" {
                            let iteration = crate::interpolate::calculate_iteration(time_ms, &smil);
                            if iteration > 0 {
                                let end_angle = r.values.last().copied().unwrap_or(0.0);
                                angle += iteration as f64 * end_angle;
                            }
                        }
                        let (sin, cos) = (angle.to_radians().sin(), angle.to_radians().cos());
                        let rotate_ts = usvg::Transform::new(cos, sin, -sin, cos, 0.0, 0.0);
                        let pre_translate = usvg::Transform::new(1.0, 0.0, 0.0, 1.0, -r.cx, -r.cy);
                        let post_translate = usvg::Transform::new(1.0, 0.0, 0.0, 1.0, r.cx, r.cy);
                        let center_rotate = transform_multiply(
                            transform_multiply(post_translate, rotate_ts),
                            pre_translate,
                        );
                        if !r.additive_val {
                            ts = center_rotate;
                        } else {
                            ts = transform_multiply(ts, center_rotate);
                        }
                        has_transform = true;
                    }
                    crate::schema::Primitive::Skew(skew) => {
                        let mut angle = crate::interpolate::interpolate_number(
                            &skew.values,
                            progress,
                            is_discrete,
                        );
                        if smil.accumulate == "sum" {
                            let iteration = crate::interpolate::calculate_iteration(time_ms, &smil);
                            if iteration > 0 {
                                let end_angle = skew.values.last().copied().unwrap_or(0.0);
                                angle += iteration as f64 * end_angle;
                            }
                        }
                        let tan_angle = angle.to_radians().tan();
                        let skew_ts = if skew.axis == "y" {
                            usvg::Transform::new(1.0, tan_angle, 0.0, 1.0, 0.0, 0.0)
                        } else {
                            usvg::Transform::new(1.0, 0.0, tan_angle, 1.0, 0.0, 0.0)
                        };
                        ts = transform_multiply(ts, skew_ts);
                        has_transform = true;
                    }
                    crate::schema::Primitive::Motion(m) => {
                        if m.path_arc.is_some() || m.path_els.is_some() {
                            // Support keyPoints for path-following progress decoupling
                            let path_progress = if !m.key_points.is_empty() {
                                let idx = crate::interpolate::find_segment(progress, &m.key_times);
                                let t0 = m.key_times[idx];
                                let t1 = m.key_times[(idx + 1).min(m.key_times.len() - 1)];
                                let p0 = m.key_points[idx];
                                let p1 = m.key_points[(idx + 1).min(m.key_points.len() - 1)];
                                
                                let factor = if (t1 - t0).abs() > f64::EPSILON {
                                    ((progress - t0) / (t1 - t0)).clamp(0.0, 1.0)
                                } else {
                                    1.0
                                };
                                p0 + (p1 - p0) * factor
                            } else {
                                progress
                            };

                            let (x, y, angle) = match &m.path_arc {
                                Some(pd) => pd.sample(path_progress),
                                None => crate::utils::sample_point_on_path(
                                    m.path_els.as_deref().expect("motion path elements"),
                                    path_progress,
                                ),
                            };
                            let translate_ts = usvg::Transform::new(1.0, 0.0, 0.0, 1.0, x, y);
                            
                            // Support rotate="auto", rotate="auto-reverse", and rotate="<number>"
                            let step_ts = if m.rotate == "auto" {
                                let rad = angle.to_radians();
                                let (sin, cos) = (rad.sin(), rad.cos());
                                let rotate_ts = usvg::Transform::new(cos, sin, -sin, cos, 0.0, 0.0);
                                transform_multiply(translate_ts, rotate_ts)
                            } else if m.rotate == "auto-reverse" {
                                let rad = (angle + 180.0).to_radians();
                                let (sin, cos) = (rad.sin(), rad.cos());
                                let rotate_ts = usvg::Transform::new(cos, sin, -sin, cos, 0.0, 0.0);
                                transform_multiply(translate_ts, rotate_ts)
                            } else if let Ok(deg) = m.rotate.parse::<f64>() {
                                let rad = deg.to_radians();
                                let (sin, cos) = (rad.sin(), rad.cos());
                                let rotate_ts = usvg::Transform::new(cos, sin, -sin, cos, 0.0, 0.0);
                                transform_multiply(translate_ts, rotate_ts)
                            } else {
                                translate_ts
                            };
                            ts = transform_multiply(ts, step_ts);
                            has_transform = true;
                        }
                    }
                    crate::schema::Primitive::Dimension(d) => {
                        let mut current_val = crate::interpolate::interpolate_number(
                            &d.values,
                            progress,
                            is_discrete,
                        );
                        if smil.accumulate == "sum" {
                            let iteration = crate::interpolate::calculate_iteration(time_ms, &smil);
                            if iteration > 0 {
                                let end_val = d.values.last().copied().unwrap_or(0.0);
                                current_val += iteration as f64 * end_val;
                            }
                        }
                        if d.attribute_name == "textLength" {
                            let applied = apply_text_length_core(
                                &mut ts,
                                &mut values,
                                target_id,
                                d,
                                current_val,
                            );
                            if applied {
                                has_transform = true;
                            }
                            continue;
                        }
                        let geometry_scale = dimension_is_geometry_scale(d);
                        let applied = if geometry_scale {
                            let applied = apply_dimension_transform(&mut geom_ts, d, current_val);
                            if applied {
                                has_geom_transform = true;
                            }
                            applied
                        } else {
                            let applied = apply_dimension_transform(&mut ts, d, current_val);
                            if applied {
                                has_transform = true;
                            }
                            applied
                        };
                        // Geometry-scaled sizes still publish their numeric
                        // value: documents that cannot be drawn from the parsed
                        // tree fall back to rewriting the XML, which needs it.
                        if geometry_scale || !applied {
                            values.entry(target_id.clone()).or_default().insert(
                                d.attribute_name.clone(),
                                AttributeValue::number(current_val),
                            );
                        }
                    }
                    _ => {}
                }
            }
            if has_geom_transform {
                geometry_transforms.insert(target_id.clone(), geom_ts);
            }
            if has_transform {
                transforms.insert(target_id.clone(), ts);
                if !has_replace_transform {
                    compose_with_base_ids.insert(target_id.clone());
                    if has_motion {
                        motion_ids.insert(target_id.clone());
                    }
                }
            }
        }
        SmilState {
            values,
            frozen,
            geometry_transforms,
            transforms,
            additive_sum_ids: compose_with_base_ids,
            motion_ids,
        }
    }

    pub fn inspect_time(&self, time_ms: f64) -> TimelineInspection {
        let state = self.get_state(time_ms);
        let mut active = Vec::new();
        let mut frozen = Vec::new();

        for (doc_order, primitive) in self.primitives.iter().enumerate() {
            let Some(smil) = get_smil(primitive) else {
                continue;
            };
            if smil.invalid {
                continue;
            }

            let easing = primitive_easing(primitive);
            let status = if let Primitive::Set(_) = primitive {
                inspect_set_status(time_ms, smil)
            } else if let Some(progress) =
                crate::interpolate::calculate_progress(time_ms, smil, easing)
            {
                Some((PrimitiveRuntimeStatus::Active, Some(progress)))
            } else if time_ms >= compute_active_end(smil) && smil.fill == "freeze" {
                Some((PrimitiveRuntimeStatus::Frozen, None))
            } else {
                None
            };

            let Some((status, progress)) = status else {
                continue;
            };

            let inspection = PrimitiveInspection {
                doc_order,
                primitive_type: primitive_type_name(primitive).to_string(),
                target_id: primitive_target_id(primitive)
                    .unwrap_or_default()
                    .to_string(),
                animation_id: smil.id.clone(),
                attribute_name: primitive_attribute_name(primitive),
                begin_ms: smil.begin,
                dur_ms: smil.dur,
                active_end_ms: finite_ms(compute_active_end(smil)),
                fill: smil.fill.clone(),
                additive: smil.additive.clone(),
                accumulate: smil.accumulate.clone(),
                status: status.clone(),
                progress,
                affects_state: primitive_affects_state(primitive, &state),
            };

            match status {
                PrimitiveRuntimeStatus::Active => active.push(inspection),
                PrimitiveRuntimeStatus::Frozen => frozen.push(inspection),
            }
        }

        TimelineInspection {
            time_ms,
            active,
            frozen,
        }
    }
}

fn finite_ms(value: f64) -> Option<f64> {
    if value.is_finite() {
        Some(value)
    } else {
        None
    }
}

fn inspect_set_status(
    time_ms: f64,
    smil: &crate::schema::SmilAttributes,
) -> Option<(PrimitiveRuntimeStatus, Option<f64>)> {
    if time_ms < smil.begin {
        return None;
    }

    if smil.dur <= 0.0 && smil.end.is_none() {
        return Some((PrimitiveRuntimeStatus::Active, None));
    }

    let repeat = smil.repeat_count.unwrap_or(1.0);
    let active_dur = smil.dur * repeat;
    let effective_end = smil.end.map_or(active_dur, |end| {
        (end - smil.begin).min(active_dur).max(0.0)
    });

    if effective_end <= 0.0 {
        if smil.fill == "freeze" {
            return Some((PrimitiveRuntimeStatus::Frozen, None));
        }
        return None;
    }

    if time_ms - smil.begin < effective_end {
        Some((PrimitiveRuntimeStatus::Active, None))
    } else if smil.fill == "freeze" {
        Some((PrimitiveRuntimeStatus::Frozen, None))
    } else {
        None
    }
}

fn transform_multiply(a: usvg::Transform, b: usvg::Transform) -> usvg::Transform {
    // usvg 0.23 uses a,b,c,d,e,f field names (standard affine matrix)
    usvg::Transform::new(
        a.a * b.a + a.c * b.b,
        a.b * b.a + a.d * b.b,
        a.a * b.c + a.c * b.d,
        a.b * b.c + a.d * b.d,
        a.a * b.e + a.c * b.f + a.e,
        a.b * b.e + a.d * b.f + a.f,
    )
}

fn apply_text_length_core(
    ts: &mut usvg::Transform,
    attr_store: &mut HashMap<String, HashMap<String, AttributeValue>>,
    target_id: &str,
    d: &crate::schema::DimensionParams,
    current_val: f64,
) -> bool {
    let adjust = d.text_length_adjust.as_deref().unwrap_or("spacing");

    if adjust == "spacingAndGlyphs" {
        let reference_len = d.text_glyph_length.unwrap_or(d.base_width);
        return apply_text_length_scale_transform(ts, d, current_val, reference_len);
    }

    // Blink default is lengthAdjust="spacing". Emulate in core by driving
    // letter-spacing from animated textLength delta.
    let gaps = d.text_char_gaps.unwrap_or(0);
    let glyph_length = d.text_glyph_length.unwrap_or(d.base_width);
    if glyph_length > 0.0 && gaps > 0 {
        let letter_spacing = (current_val - glyph_length) / gaps as f64;
        attr_store.entry(target_id.to_string()).or_default().insert(
            "letter-spacing".to_string(),
            AttributeValue::number(letter_spacing),
        );
    }

    // Keep textLength in mutated XML for renderers that support it.
    attr_store.entry(target_id.to_string()).or_default().insert(
        "textLength".to_string(),
        AttributeValue::number(current_val),
    );

    false
}

fn apply_text_length_scale_transform(
    ts: &mut usvg::Transform,
    d: &crate::schema::DimensionParams,
    current_val: f64,
    reference_len: f64,
) -> bool {
    if reference_len <= 0.0 {
        return false;
    }

    let scale = current_val / reference_len;
    let (anchor_x, anchor_y) = (d.base_x, d.base_y);

    let pre_translate = usvg::Transform::new(1.0, 0.0, 0.0, 1.0, -anchor_x, -anchor_y);
    let scale_ts = usvg::Transform::new(scale, 0.0, 0.0, 1.0, 0.0, 0.0);
    let post_translate = usvg::Transform::new(1.0, 0.0, 0.0, 1.0, anchor_x, anchor_y);

    let anchored_scale =
        transform_multiply(transform_multiply(post_translate, scale_ts), pre_translate);
    *ts = transform_multiply(*ts, anchored_scale);
    true
}

/// Shape elements whose animated size is emulated by a geometry transform
/// (baked into the path) rather than a canvas transform, so fills and strokes
/// keep their authored metrics the way Blink's re-layout does.
fn dimension_is_geometry_scale(d: &crate::schema::DimensionParams) -> bool {
    matches!(
        d.element_name.as_str(),
        "rect" | "circle" | "ellipse" | "path"
    ) && matches!(
        d.attribute_name.as_str(),
        "width" | "height" | "r" | "rx" | "ry"
    )
}

fn apply_dimension_transform(
    ts: &mut usvg::Transform,
    d: &crate::schema::DimensionParams,
    current_val: f64,
) -> bool {
    if d.element_name == "rect" && matches!(d.attribute_name.as_str(), "rx" | "ry") {
        return false;
    }

    match d.attribute_name.as_str() {
        "x" | "cx" => {
            let delta = current_val - d.base_x;
            *ts = transform_multiply(*ts, usvg::Transform::new(1.0, 0.0, 0.0, 1.0, delta, 0.0));
            true
        }
        "y" | "cy" => {
            let delta = current_val - d.base_y;
            *ts = transform_multiply(*ts, usvg::Transform::new(1.0, 0.0, 0.0, 1.0, 0.0, delta));
            true
        }
        "width" | "height" | "r" | "rx" | "ry" | "font-size" | "textLength" => {
            let base_val = match d.attribute_name.as_str() {
                "width" | "textLength" => d.base_width,
                "height" => d.base_height,
                "r" => d.base_width * 0.5,
                "rx" => d.base_width * 0.5,
                "ry" => d.base_height * 0.5,
                "font-size" => d.base_height, // use height as proxy
                _ => d.base_width,
            };

            if base_val <= 0.0 {
                return false;
            }

            let scale = current_val / base_val;
            let (anchor_x, anchor_y) = (d.base_x, d.base_y);

            let pre_translate = usvg::Transform::new(1.0, 0.0, 0.0, 1.0, -anchor_x, -anchor_y);
            let scale_ts = match d.attribute_name.as_str() {
                "r" => usvg::Transform::new(scale, 0.0, 0.0, scale, 0.0, 0.0),
                "width" | "rx" | "textLength" => {
                    usvg::Transform::new(scale, 0.0, 0.0, 1.0, 0.0, 0.0)
                }
                _ => usvg::Transform::new(1.0, 0.0, 0.0, scale, 0.0, 0.0),
            };
            let post_translate = usvg::Transform::new(1.0, 0.0, 0.0, 1.0, anchor_x, anchor_y);

            let anchored_scale =
                transform_multiply(transform_multiply(post_translate, scale_ts), pre_translate);
            *ts = transform_multiply(*ts, anchored_scale);
            true
        }
        _ => false,
    }
}

fn primitive_type_name(p: &Primitive) -> &'static str {
    match p {
        Primitive::Pan(_) => "pan",
        Primitive::Scale(_) => "scale",
        Primitive::Rotate(_) => "rotate",
        Primitive::Skew(_) => "skew",
        Primitive::Opacity(_) => "opacity",
        Primitive::Set(_) => "set",
        Primitive::Color(_) => "color",
        Primitive::Dimension(_) => "dimension",
        Primitive::Draw(_) => "draw",
        Primitive::Motion(_) => "motion",
        Primitive::Morph(_) => "morph",
        Primitive::Points(_) => "points",
        Primitive::ViewBox(_) => "view_box",
        Primitive::GenericNumber(_) => "generic_number",
        Primitive::GenericColor(_) => "generic_color",
        Primitive::GenericString(_) => "generic_string",
        Primitive::None => "none",
    }
}

pub(crate) fn primitive_target_id(p: &Primitive) -> Option<&str> {
    match p {
        Primitive::Pan(x) => Some(&x.target_id),
        Primitive::Scale(x) => Some(&x.target_id),
        Primitive::Rotate(x) => Some(&x.target_id),
        Primitive::Skew(x) => Some(&x.target_id),
        Primitive::Opacity(x) => Some(&x.target_id),
        Primitive::Set(x) => Some(&x.target_id),
        Primitive::Color(x) => Some(&x.target_id),
        Primitive::Dimension(x) => Some(&x.target_id),
        Primitive::Draw(x) => Some(&x.target_id),
        Primitive::Motion(x) => Some(&x.target_id),
        Primitive::Morph(x) => Some(&x.target_id),
        Primitive::Points(x) => Some(&x.target_id),
        Primitive::ViewBox(x) => Some(&x.target_id),
        Primitive::GenericNumber(x) => Some(&x.target_id),
        Primitive::GenericColor(x) => Some(&x.target_id),
        Primitive::GenericString(x) => Some(&x.target_id),
        Primitive::None => None,
    }
}

pub(crate) fn primitive_attribute_name(p: &Primitive) -> String {
    match p {
        Primitive::Pan(_) | Primitive::Scale(_) | Primitive::Rotate(_) | Primitive::Skew(_) => {
            "transform".to_string()
        }
        Primitive::Opacity(x) => x.attribute_name.clone(),
        Primitive::Set(x) => x.attribute_name.clone(),
        Primitive::Color(x) => x.attribute_name.clone(),
        Primitive::Dimension(x) => x.attribute_name.clone(),
        Primitive::Draw(x) => x.attribute_name.clone(),
        Primitive::Motion(_) => "motion".to_string(),
        Primitive::Morph(_) => "d".to_string(),
        Primitive::Points(_) => "points".to_string(),
        Primitive::ViewBox(_) => "viewBox".to_string(),
        Primitive::GenericNumber(x) => x.attribute_name.clone(),
        Primitive::GenericColor(x) => x.attribute_name.clone(),
        Primitive::GenericString(x) => x.attribute_name.clone(),
        Primitive::None => String::new(),
    }
}

fn primitive_easing(p: &Primitive) -> &EasingType {
    match p {
        Primitive::Opacity(x) => &x.easing,
        Primitive::Pan(x) => &x.easing,
        Primitive::Scale(x) => &x.easing,
        Primitive::Rotate(x) => &x.easing,
        Primitive::Skew(x) => &x.easing,
        Primitive::Color(x) => &x.easing,
        Primitive::Dimension(x) => &x.easing,
        Primitive::Draw(x) => &x.easing,
        Primitive::Motion(x) => &x.easing,
        Primitive::Morph(x) => &x.easing,
        Primitive::Points(x) => &x.easing,
        Primitive::ViewBox(x) => &x.easing,
        Primitive::GenericNumber(x) => &x.easing,
        Primitive::GenericColor(x) => &x.easing,
        Primitive::GenericString(x) => &x.easing,
        _ => &EasingType::Linear,
    }
}

fn primitive_affects_state(p: &Primitive, state: &SmilState) -> bool {
    let Some(target_id) = primitive_target_id(p) else {
        return false;
    };

    match p {
        Primitive::Pan(_)
        | Primitive::Scale(_)
        | Primitive::Rotate(_)
        | Primitive::Skew(_)
        | Primitive::Motion(_) => state.transforms.contains_key(target_id),
        Primitive::Dimension(d) => {
            state.transforms.contains_key(target_id)
                || state
                    .values
                    .get(target_id)
                    .and_then(|attrs| attrs.get(&d.attribute_name))
                    .is_some()
                || state
                    .frozen
                    .get(target_id)
                    .and_then(|attrs| attrs.get(&d.attribute_name))
                    .is_some()
        }
        Primitive::ViewBox(_) => {
            state
                .values
                .get(target_id)
                .and_then(|attrs| attrs.get("viewBox"))
                .is_some()
                || state
                    .frozen
                    .get(target_id)
                    .and_then(|attrs| attrs.get("viewBox"))
                    .is_some()
        }
        Primitive::Morph(_) => {
            state
                .values
                .get(target_id)
                .and_then(|attrs| attrs.get("d"))
                .is_some()
                || state
                    .frozen
                    .get(target_id)
                    .and_then(|attrs| attrs.get("d"))
                    .is_some()
        }
        Primitive::Points(_) => {
            state
                .values
                .get(target_id)
                .and_then(|attrs| attrs.get("points"))
                .is_some()
                || state
                    .frozen
                    .get(target_id)
                    .and_then(|attrs| attrs.get("points"))
                    .is_some()
        }
        Primitive::Opacity(x) => primitive_attr_present(state, target_id, &x.attribute_name),
        Primitive::Set(x) => primitive_attr_present(state, target_id, &x.attribute_name),
        Primitive::Color(x) => primitive_attr_present(state, target_id, &x.attribute_name),
        Primitive::Draw(x) => primitive_attr_present(state, target_id, &x.attribute_name),
        Primitive::GenericNumber(x) => primitive_attr_present(state, target_id, &x.attribute_name),
        Primitive::GenericColor(x) => primitive_attr_present(state, target_id, &x.attribute_name),
        Primitive::GenericString(x) => primitive_attr_present(state, target_id, &x.attribute_name),
        Primitive::None => false,
    }
}

fn primitive_attr_present(state: &SmilState, target_id: &str, attr: &str) -> bool {
    state
        .values
        .get(target_id)
        .and_then(|attrs| attrs.get(attr))
        .is_some()
        || state
            .frozen
            .get(target_id)
            .and_then(|attrs| attrs.get(attr))
            .is_some()
}

pub fn get_smil(p: &Primitive) -> Option<&crate::schema::SmilAttributes> {
    match p {
        Primitive::Pan(x) => Some(&x.smil),
        Primitive::Scale(x) => Some(&x.smil),
        Primitive::Rotate(x) => Some(&x.smil),
        Primitive::Skew(x) => Some(&x.smil),
        Primitive::Opacity(x) => Some(&x.smil),
        Primitive::Set(x) => Some(&x.smil),
        Primitive::Color(x) => Some(&x.smil),
        Primitive::Dimension(x) => Some(&x.smil),
        Primitive::Draw(x) => Some(&x.smil),
        Primitive::Motion(x) => Some(&x.smil),
        Primitive::Morph(x) => Some(&x.smil),
        Primitive::Points(x) => Some(&x.smil),
        Primitive::ViewBox(x) => Some(&x.smil),
        Primitive::GenericNumber(x) => Some(&x.smil),
        Primitive::GenericColor(x) => Some(&x.smil),
        Primitive::GenericString(x) => Some(&x.smil),
        Primitive::None => None,
    }
}

pub fn get_smil_mut(p: &mut Primitive) -> Option<&mut crate::schema::SmilAttributes> {
    match p {
        Primitive::Pan(x) => Some(&mut x.smil),
        Primitive::Scale(x) => Some(&mut x.smil),
        Primitive::Rotate(x) => Some(&mut x.smil),
        Primitive::Skew(x) => Some(&mut x.smil),
        Primitive::Opacity(x) => Some(&mut x.smil),
        Primitive::Set(x) => Some(&mut x.smil),
        Primitive::Color(x) => Some(&mut x.smil),
        Primitive::Dimension(x) => Some(&mut x.smil),
        Primitive::Draw(x) => Some(&mut x.smil),
        Primitive::Motion(x) => Some(&mut x.smil),
        Primitive::Morph(x) => Some(&mut x.smil),
        Primitive::Points(x) => Some(&mut x.smil),
        Primitive::ViewBox(x) => Some(&mut x.smil),
        Primitive::GenericNumber(x) => Some(&mut x.smil),
        Primitive::GenericColor(x) => Some(&mut x.smil),
        Primitive::GenericString(x) => Some(&mut x.smil),
        Primitive::None => None,
    }
}

fn parse_offset_time_helper(s: &str) -> f64 {
    let s = s.trim();
    if s.is_empty() {
        return 0.0;
    }
    let (is_neg, val_str) = if let Some(rest) = s.strip_prefix('-') {
        (true, rest)
    } else if let Some(rest) = s.strip_prefix('+') {
        (false, rest)
    } else {
        (false, s)
    };
    let ms = if val_str.contains(':') {
        let parts: Vec<&str> = val_str.split(':').collect();
        match parts.len() {
            2 => {
                let m = parts[0].trim().parse::<f64>().unwrap_or(0.0);
                let sec = parts[1].trim().parse::<f64>().unwrap_or(0.0);
                (m * 60.0 + sec) * 1000.0
            }
            3 => {
                let h = parts[0].trim().parse::<f64>().unwrap_or(0.0);
                let m = parts[1].trim().parse::<f64>().unwrap_or(0.0);
                let sec = parts[2].trim().parse::<f64>().unwrap_or(0.0);
                (h * 3600.0 + m * 60.0 + sec) * 1000.0
            }
            _ => 0.0,
        }
    } else if let Some(stripped) = val_str.strip_suffix("ms") {
        stripped.trim().parse::<f64>().unwrap_or(0.0)
    } else if let Some(stripped) = val_str.strip_suffix("min") {
        stripped.trim().parse::<f64>().unwrap_or(0.0) * 60000.0
    } else if let Some(stripped) = val_str.strip_suffix('h') {
        stripped.trim().parse::<f64>().unwrap_or(0.0) * 3600000.0
    } else if let Some(stripped) = val_str.strip_suffix('s') {
        stripped.trim().parse::<f64>().unwrap_or(0.0) * 1000.0
    } else {
        val_str.parse::<f64>().unwrap_or(0.0) * 1000.0
    };
    if is_neg {
        -ms
    } else {
        ms
    }
}

/// Interpolate polygon/polyline points between keyframes
fn interpolate_points(
    values: &[Vec<(f64, f64)>],
    progress: f64,
    discrete: bool,
    key_times: &[f64],
) -> String {
    if values.is_empty() {
        return String::new();
    }
    if values.len() == 1 {
        return format_points(&values[0]);
    }

    let seg = crate::interpolate::find_segment(progress, key_times);
    let from = &values[seg];
    let to = &values[(seg + 1).min(values.len() - 1)];
    let seg_start = key_times[seg];
    let seg_end = key_times[(seg + 1).min(key_times.len() - 1)];
    let t = if (seg_end - seg_start).abs() > f64::EPSILON {
        ((progress - seg_start) / (seg_end - seg_start)).clamp(0.0, 1.0)
    } else {
        1.0
    };

    // Blink behavior: when adjacent point-list lengths differ, animation
    // falls back to a discrete step at the segment midpoint.
    if discrete || from.len() != to.len() {
        return if t < 0.5 {
            format_points(from)
        } else {
            format_points(to)
        };
    }

    let interpolated: Vec<(f64, f64)> = from
        .iter()
        .zip(to.iter())
        .map(|((x1, y1), (x2, y2))| (x1 + (x2 - x1) * t, y1 + (y2 - y1) * t))
        .collect();
    format_points(&interpolated)
}

/// Format a list of (x, y) pairs into an SVG points string
fn format_points(pts: &[(f64, f64)]) -> String {
    pts.iter()
        .map(|(x, y)| format!("{:.4},{:.4}", x, y))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Interpolate a string-valued generic attribute. Values that are all
/// "number + shared unit" (e.g. `startOffset="5%";"35%"`) interpolate
/// numerically like Blink does for lengths; anything else steps at key
/// frames.
fn interpolate_generic_string(
    values: &[String],
    progress: f64,
    discrete: bool,
    key_times: &[f64],
) -> String {
    let step = || {
        let idx = crate::interpolate::find_segment(progress, key_times);
        values[idx.min(values.len().saturating_sub(1))]
            .clone()
    };
    if values.len() < 2 {
        return values.first().cloned().unwrap_or_default();
    }
    if discrete {
        return step();
    }
    fn parse(s: &str) -> Option<(f64, &str)> {
        let s = s.trim();
        let idx = s
            .find(|c: char| {
                !(c.is_ascii_digit() || c == '.' || c == '-' || c == '+' || c == 'e' || c == 'E')
            })
            .unwrap_or(s.len());
        let (num, unit) = s.split_at(idx);
        let n = num.parse::<f64>().ok()?;
        Some((n, unit))
    }
    let Some((first, first_unit)) = parse(&values[0]) else {
        return step();
    };
    let mut nums = Vec::with_capacity(values.len());
    nums.push(first);
    for v in &values[1..] {
        match parse(v) {
            Some((n, unit)) if unit == first_unit => nums.push(n),
            _ => return step(),
        }
    }
    let seg = crate::interpolate::find_segment(progress, key_times);
    let i = seg.min(nums.len() - 2);
    let t0 = key_times[i.min(key_times.len() - 1)];
    let t1 = key_times[(i + 1).min(key_times.len() - 1)];
    let t = if (t1 - t0).abs() > f64::EPSILON {
        ((progress - t0) / (t1 - t0)).clamp(0.0, 1.0)
    } else {
        1.0
    };
    let v = nums[i] + (nums[i + 1] - nums[i]) * t;
    format!("{}{}", v, first_unit)
}

/// Interpolate viewBox values between keyframes
fn interpolate_viewbox(
    values: &[[f64; 4]],
    progress: f64,
    discrete: bool,
    key_times: &[f64],
) -> String {
    if values.is_empty() {
        return String::new();
    }
    if values.len() == 1 || discrete {
        let idx = if discrete {
            let i = (progress * values.len() as f64) as usize;
            i.min(values.len() - 1)
        } else {
            0
        };
        return format_viewbox(&values[idx]);
    }

    let seg = crate::interpolate::find_segment(progress, key_times);
    let from = &values[seg];
    let to = &values[(seg + 1).min(values.len() - 1)];
    let seg_start = key_times[seg];
    let seg_end = key_times[(seg + 1).min(key_times.len() - 1)];
    let t = if (seg_end - seg_start).abs() > f64::EPSILON {
        ((progress - seg_start) / (seg_end - seg_start)).clamp(0.0, 1.0)
    } else {
        1.0
    };

    let interpolated: [f64; 4] = [
        from[0] + (to[0] - from[0]) * t,
        from[1] + (to[1] - from[1]) * t,
        from[2] + (to[2] - from[2]) * t,
        from[3] + (to[3] - from[3]) * t,
    ];
    format_viewbox(&interpolated)
}

/// Format a viewBox [min-x, min-y, width, height] into an SVG viewBox string
fn format_viewbox(vb: &[f64; 4]) -> String {
    format!("{:.4} {:.4} {:.4} {:.4}", vb[0], vb[1], vb[2], vb[3])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interpolate_points_mismatch_falls_back_to_discrete_step() {
        let values = vec![
            vec![(0.0, 0.0), (10.0, 0.0), (0.0, 10.0)],
            vec![
                (0.0, 0.0),
                (10.0, 0.0),
                (12.0, 6.0),
                (5.0, 12.0),
                (-2.0, 6.0),
            ],
        ];
        let key_times = vec![0.0, 1.0];

        let before_mid = interpolate_points(&values, 0.49, false, &key_times);
        let after_mid = interpolate_points(&values, 0.51, false, &key_times);

        assert_eq!(before_mid, format_points(&values[0]));
        assert_eq!(after_mid, format_points(&values[1]));
    }

    #[test]
    fn interpolate_points_equal_lengths_stays_linear() {
        let values = vec![
            vec![(0.0, 0.0), (10.0, 0.0)],
            vec![(10.0, 10.0), (20.0, 10.0)],
        ];
        let key_times = vec![0.0, 1.0];

        let mid = interpolate_points(&values, 0.5, false, &key_times);
        assert_eq!(mid, "5.0000,5.0000 15.0000,5.0000");
    }

    #[test]
    fn color_interpolation_matches_blink_srgb_behavior() {
        let values = vec![[255, 0, 0], [0, 255, 0]];
        let mid = crate::interpolate::interpolate_color(&values, 0.5, false);
        assert_eq!(mid, [128, 128, 0]);
    }

    #[test]
    fn text_length_animation_generates_transform_state() {
        let svg = r#"
        <svg xmlns="http://www.w3.org/2000/svg" width="400" height="200">
          <text id="t1" x="200" y="100" font-size="24" textLength="100" lengthAdjust="spacingAndGlyphs">HELLO
            <animate attributeName="textLength" from="100" to="200" dur="2s"/>
          </text>
        </svg>
        "#;

        let timeline = SmilTimeline::parse(svg).expect("timeline parses");
        let state = timeline.get_state(1000.0);
        let ts = state
            .transforms
            .get("t1")
            .expect("transform for textLength");

        assert!(ts.a > 1.0);
    }

    #[test]
    fn text_length_spacing_mode_generates_letter_spacing() {
        let svg = r#"
        <svg xmlns="http://www.w3.org/2000/svg" width="400" height="200">
          <text id="t1" x="200" y="100" font-size="24" textLength="100" lengthAdjust="spacing">HELLO
            <animate attributeName="textLength" from="100" to="200" dur="2s"/>
          </text>
        </svg>
        "#;

        let timeline = SmilTimeline::parse(svg).expect("timeline parses");
        let state = timeline.get_state(1000.0);

        assert!(!state.transforms.contains_key("t1"));

        let attr_val = state
            .values
            .get("t1")
            .and_then(|attrs| attrs.get("letter-spacing"))
            .expect("letter-spacing animated value");
        match attr_val {
            AttributeValue::Number(n) => assert!(*n > 0.0),
            _ => panic!("expected numeric letter-spacing value"),
        }
    }

    #[test]
    fn text_length_spacing_compress_not_overlapping_extremely() {
        let svg = r#"
        <svg xmlns="http://www.w3.org/2000/svg" width="400" height="200">
          <text id="t2" x="200" y="100" font-size="24" textLength="350" lengthAdjust="spacing">COMPRESS
            <animate attributeName="textLength" from="350" to="80" dur="2.5s"/>
          </text>
        </svg>
        "#;

        let timeline = SmilTimeline::parse(svg).expect("timeline parses");
        let state = timeline.get_state(2400.0);
        let attr_val = state
            .values
            .get("t2")
            .and_then(|attrs| attrs.get("letter-spacing"))
            .expect("letter-spacing animated value");

        match attr_val {
            AttributeValue::Number(n) => {
                assert!(*n < 0.0);
                assert!(*n > -15.0);
            }
            _ => panic!("expected numeric letter-spacing value"),
        }
    }

    #[test]
    fn scale_accumulate_sum_matches_blink_transform_addition() {
        let svg = r#"
        <svg xmlns="http://www.w3.org/2000/svg" width="200" height="200">
          <rect id="s1" x="0" y="0" width="20" height="20">
            <animateTransform attributeName="transform" type="scale"
                              from="1" to="1.2" dur="1s" repeatCount="5"
                              accumulate="sum" fill="freeze"/>
          </rect>
        </svg>
        "#;

        let timeline = SmilTimeline::parse(svg).expect("timeline parses");
        let state = timeline.get_state(1000.0);
        let ts = state.transforms.get("s1").expect("scale transform exists");

        // Blink accumulates using transform-value addition for scale lists.
        // At t=1s (second iteration start): 1.0 + 1 * 1.2 = 2.2
        assert!((ts.a - 2.2).abs() < 0.01);
        assert!((ts.d - 2.2).abs() < 0.01);
    }

    #[test]
    fn scale_accumulate_freeze_does_not_overgrow_after_active_end() {
        let svg = r#"
        <svg xmlns="http://www.w3.org/2000/svg" width="200" height="200">
          <rect id="s2" x="0" y="0" width="20" height="20">
            <animateTransform attributeName="transform" type="scale"
                              from="1" to="1.2" dur="1s" repeatCount="5"
                              accumulate="sum" fill="freeze"/>
          </rect>
        </svg>
        "#;

        let timeline = SmilTimeline::parse(svg).expect("timeline parses");
        let state = timeline.get_state(8000.0);
        let ts = state.transforms.get("s2").expect("scale transform exists");

        // Active duration is 5s. At freeze, Blink keeps the last in-range value:
        // 1.2 + 4 * 1.2 = 6.0 (not 10.8 from unbounded iteration growth).
        assert!((ts.a - 6.0).abs() < 0.01, "unexpected sx={}", ts.a);
        assert!((ts.d - 6.0).abs() < 0.01, "unexpected sy={}", ts.d);
    }

    #[test]
    fn root_viewbox_animation_without_svg_id_is_parsed() {
        let svg = r##"
        <svg xmlns="http://www.w3.org/2000/svg" width="400" height="400" viewBox="0 0 400 400">
          <rect width="400" height="400" fill="#1a1a2e"/>
          <animate attributeName="viewBox" dur="6s" repeatCount="indefinite"
                   values="0 0 400 400;100 100 200 200;0 0 400 400"
                   keyTimes="0;0.5;1"/>
        </svg>
        "##;

        let timeline = SmilTimeline::parse(svg).expect("timeline parses");
        let state = timeline.get_state(3000.0);

        let value = state
            .values
            .get(crate::parser::ROOT_SVG_TARGET_ID)
            .and_then(|attrs| attrs.get("viewBox"))
            .expect("root viewBox animated value");
        match value {
            AttributeValue::String(s) => assert_eq!(s, "100.0000 100.0000 200.0000 200.0000"),
            _ => panic!("expected string viewBox value"),
        }
    }

    #[test]
    fn clippath_circle_radius_is_animated() {
        let raw = include_str!("../test_svgs/34_large_2.svg");
        let svg = crate::utils::normalize_zero_dimension_bases(
            &crate::utils::assign_animation_target_ids(raw),
        );
        let timeline = SmilTimeline::parse(&svg).expect("timeline parses");

        let s_early = timeline.get_state(100.0);
        let s_later = timeline.get_state(600.0);

        let r_vals_early: Vec<f64> = s_early
            .values
            .values()
            .filter_map(|attrs| match attrs.get("r") {
                Some(AttributeValue::Number(v)) => Some(*v),
                _ => None,
            })
            .collect();

        let r_vals_later: Vec<f64> = s_later
            .values
            .values()
            .filter_map(|attrs| match attrs.get("r") {
                Some(AttributeValue::Number(v)) => Some(*v),
                _ => None,
            })
            .collect();

        assert!(
            !r_vals_early.is_empty(),
            "expected at least one animated clipPath circle radius"
        );
        assert_ne!(r_vals_early, r_vals_later);
    }

    // Phase 2a: a transform entry that is a delta over the element's base
    // transform must be flagged in additive_sum_ids at render time.
    fn composes_with_base(svg: &str, id: &str, t_ms: f64) -> bool {
        let timeline = SmilTimeline::parse(svg).expect("timeline parses");
        let state = timeline.get_state(t_ms);
        assert!(state.transforms.contains_key(id), "expected transform for {id}");
        state.additive_sum_ids.contains(id)
    }

    #[test]
    fn motion_animation_is_flagged_premultiply() {
        // animateMotion is supplemental and outermost in Blink
        // (final = motion * base), unlike dimension deltas (base * delta).
        // Verified against Chrome on 54_motion_transform (base
        // translate+rotate, vertical motion path).
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="400" height="300">
          <rect id="m" x="-10" y="-10" width="20" height="20" transform="translate(60 60) rotate(30)">
            <animateMotion dur="2s" repeatCount="indefinite" path="M0 0 L0 120"/>
          </rect>
        </svg>"##;
        let timeline = SmilTimeline::parse(svg).expect("timeline parses");
        let state = timeline.get_state(600.0);
        assert!(state.transforms.contains_key("m"), "expected motion transform");
        assert!(state.motion_ids.contains("m"), "motion must be flagged premultiply");
        assert!(state.additive_sum_ids.contains("m"), "motion is also a compose-over-base delta");
    }

    // Phase 2a: animated shape *size* must land in the geometry channel,
    // not the canvas-transform channel (patterns keep authored metrics).
    #[test]
    fn ellipse_rx_goes_to_geometry() {
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="400" height="400">
          <ellipse id="e1" cx="130" cy="150" rx="30" ry="60">
            <animate attributeName="rx" from="30" to="90" dur="2s"/>
          </ellipse>
        </svg>"##;
        let timeline = SmilTimeline::parse(svg).expect("timeline parses");
        let state = timeline.get_state(1000.0);
        assert!(state.geometry_transforms.contains_key("e1"));
    }

    #[test]
    fn dimension_animation_composes_with_base_transform() {
        // Animated *size* is re-laid out by Blink, so it is reported as a
        // geometry transform (baked into the outline) instead of a canvas
        // transform: fills/strokes keep their authored metrics.
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="400" height="300">
          <rect id="r" x="10" y="10" width="20" height="20" transform="translate(150 100)">
            <animate attributeName="width" values="20;60" dur="1s"/>
          </rect>
        </svg>"##;
        let timeline = SmilTimeline::parse(svg).expect("timeline parses");
        let state = timeline.get_state(500.0);
        let ts = state
            .geometry_transforms
            .get("r")
            .expect("expected geometry transform for r");
        // width 20 -> 60, halfway = 40 => scale 2 about x=10.
        assert!((ts.a - 2.0).abs() < 1e-6, "scale x = {}", ts.a);
        assert!((ts.d - 1.0).abs() < 1e-6, "scale y = {}", ts.d);
        assert!((ts.e + 10.0).abs() < 1e-6, "translate x = {}", ts.e);
        assert!(!state.transforms.contains_key("r"));
    }

    #[test]
    fn motion_animation_composes_with_base_transform() {
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="400" height="300">
          <rect id="m" x="-10" y="-10" width="20" height="20" transform="translate(50 200)">
            <animateMotion dur="1s" path="M0 0 L100 0"/>
          </rect>
        </svg>"##;
        assert!(composes_with_base(svg, "m", 500.0));
    }

    #[test]
    fn skew_additive_composes_but_replace_does_not() {
        let mk = |add: &str| {
            format!(
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="200" height="200">
                  <rect id="s" width="10" height="10" transform="translate(50 0)">
                    <animateTransform attributeName="transform" type="skewX"
                                      values="0;45" dur="1s" additive="{add}"/>
                  </rect>
                </svg>"##
            )
        };
        assert!(composes_with_base(&mk("sum"), "s", 500.0));
        assert!(!composes_with_base(&mk("replace"), "s", 500.0));
    }

    #[test]
    fn pan_additive_composes_but_replace_does_not() {
        let mk = |add: &str| {
            format!(
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="200" height="200">
                  <rect id="p" width="10" height="10" transform="translate(50 0)">
                    <animateTransform attributeName="transform" type="translate"
                                      values="0 0;10 0" dur="1s" additive="{add}"/>
                  </rect>
                </svg>"##
            )
        };
        assert!(composes_with_base(&mk("sum"), "p", 500.0));
        assert!(!composes_with_base(&mk("replace"), "p", 500.0));
    }

    #[test]
    fn replace_pan_wins_over_dimension_delta() {
        // Dimension is a delta, but an active replace-mode animateTransform
        // means the combined transform replaces the base entirely.
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="400" height="300">
          <rect id="r" x="10" y="10" width="20" height="20" transform="translate(150 100)">
            <animate attributeName="width" values="20;60" dur="1s"/>
            <animateTransform attributeName="transform" type="translate" values="0 0;5 0" dur="1s"/>
          </rect>
        </svg>"##;
        assert!(!composes_with_base(svg, "r", 500.0));
    }

    #[test]
    fn paced_opacity_is_distance_weighted() {
        // Distances: 0.9 then 0.1 → at t=250ms paced value is 0.25 of the
        // total range (linear equal-spacing would give 0.45).
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100">
          <rect id="r" width="10" height="10">
            <animate attributeName="opacity" values="0;0.9;1" dur="1s" calcMode="paced"/>
          </rect>
        </svg>"##;
        let timeline = SmilTimeline::parse(svg).expect("timeline parses");
        let state = timeline.get_state(250.0);
        match state.values.get("r").and_then(|a| a.get("opacity")) {
            Some(AttributeValue::Number(v)) => {
                assert!((v - 0.25).abs() < 0.001, "paced opacity at 250ms = {v}, want 0.25")
            }
            _ => panic!("expected numeric opacity value"),
        }
    }

    #[test]
    fn to_only_pan_starts_from_base_transform_translate() {
        // Blink: to-only animateTransform interpolates from the underlying
        // base transform value, not from identity.
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="300" height="200">
          <rect id="r" width="10" height="10" transform="translate(100 20)">
            <animateTransform attributeName="transform" type="translate" to="50 0" dur="1s"/>
          </rect>
        </svg>"##;
        let timeline = SmilTimeline::parse(svg).expect("timeline parses");
        let start = timeline.get_state(0.0);
        let ts0 = start.transforms.get("r").expect("pan at t=0");
        assert!((ts0.e - 100.0).abs() < 0.01 && (ts0.f - 20.0).abs() < 0.01,
            "t=0 transform should equal base translate(100 20), got e={} f={}", ts0.e, ts0.f);
        let mid = timeline.get_state(500.0);
        let ts5 = mid.transforms.get("r").expect("pan at t=500");
        assert!((ts5.e - 75.0).abs() < 0.01 && (ts5.f - 10.0).abs() < 0.01,
            "t=500 midway (100,20)->(50,0) = (75,10), got e={} f={}", ts5.e, ts5.f);
    }

    #[test]
    fn by_only_rotate_starts_from_base_transform_angle() {
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="200" height="200">
          <rect id="r" width="10" height="10" transform="rotate(30)">
            <animateTransform attributeName="transform" type="rotate" by="60" dur="1s"/>
          </rect>
        </svg>"##;
        let timeline = SmilTimeline::parse(svg).expect("timeline parses");
        let start = timeline.get_state(0.0);
        let ts0 = start.transforms.get("r").expect("rotate at t=0");
        // rotate(30): a=cos30, b=sin30
        assert!((ts0.b - 0.5).abs() < 0.01, "t=0 should be base rotate(30), b={}", ts0.b);
        let mid = timeline.get_state(500.0);
        let ts5 = mid.transforms.get("r").expect("rotate at t=500");
        // midway rotate(60): b=sin60≈0.866
        assert!((ts5.b - 0.8660).abs() < 0.01, "t=500 should be rotate(60), b={}", ts5.b);
    }

    fn opacity_at(timeline: &SmilTimeline, id: &str, t_ms: f64) -> Option<f64> {
        let state = timeline.get_state(t_ms);
        match state.values.get(id).and_then(|a| a.get("opacity")) {
            Some(AttributeValue::Number(v)) => Some(*v),
            _ => None,
        }
    }

    #[test]
    fn multi_begin_restarts_when_always() {
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100">
          <rect id="r" width="10" height="10">
            <animate attributeName="opacity" values="0;1" dur="1s" begin="0s;2s" fill="remove"/>
          </rect>
        </svg>"##;
        let timeline = SmilTimeline::parse(svg).expect("timeline parses");
        assert_eq!(opacity_at(&timeline, "r", 500.0), Some(0.5));
        assert_eq!(opacity_at(&timeline, "r", 1500.0), None, "gap between instances");
        assert_eq!(opacity_at(&timeline, "r", 2500.0), Some(0.5), "second instance");
    }

    #[test]
    fn multi_begin_never_restarts() {
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100">
          <rect id="r" width="10" height="10">
            <animate attributeName="opacity" values="0;1" dur="1s" begin="0s;2s" restart="never" fill="remove"/>
          </rect>
        </svg>"##;
        let timeline = SmilTimeline::parse(svg).expect("timeline parses");
        assert_eq!(opacity_at(&timeline, "r", 2500.0), None);
    }

    #[test]
    fn restart_when_not_active_ignores_begin_while_active() {
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100">
          <rect id="r" width="10" height="10">
            <animate attributeName="opacity" values="0;1" dur="3s" begin="0s;1s" restart="whenNotActive"/>
          </rect>
        </svg>"##;
        let timeline = SmilTimeline::parse(svg).expect("timeline parses");
        // At 2500ms the first instance is still running: progress 2.5/3.
        let v = opacity_at(&timeline, "r", 2500.0).expect("active");
        assert!((v - 2.5 / 3.0).abs() < 0.001, "whenNotActive progress {v}, want 0.8333");
    }

    #[test]
    fn syncbase_in_begin_list_resolves() {
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100">
          <rect id="r" width="10" height="10">
            <animate id="base" attributeName="opacity" values="0;1" dur="1s"/>
            <animate attributeName="opacity" values="0;1" dur="2s" begin="5s; base.end+0.5s" fill="remove"/>
          </rect>
        </svg>"##;
        let timeline = SmilTimeline::parse(svg).expect("timeline parses");
        // Earliest begin instance is base.end+0.5s = 1500ms.
        assert_eq!(opacity_at(&timeline, "r", 2000.0), Some(0.25));
        assert_eq!(opacity_at(&timeline, "r", 4000.0), None, "between instances");
        assert_eq!(opacity_at(&timeline, "r", 6000.0), Some(0.5), "second instance at 5s");
    }

    #[test]
    fn syncbase_end_condition_terminates() {
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100">
          <rect id="r" width="10" height="10">
            <animate id="base" attributeName="opacity" values="0;1" dur="1s"/>
            <animate attributeName="opacity" values="0;1" dur="10s" end="base.end"/>
          </rect>
        </svg>"##;
        let timeline = SmilTimeline::parse(svg).expect("timeline parses");
        assert!(opacity_at(&timeline, "r", 500.0).is_some());
        // Second animation (same attribute, later doc order) wins while
        // active; after base.end both are done → no opacity value.
        assert_eq!(opacity_at(&timeline, "r", 2000.0), None);
    }

    #[test]
    fn css_keyframes_opacity_animation_evaluates() {
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100">
          <style>
            @keyframes fade { from { opacity: 1; } to { opacity: 0; } }
            .a { animation: fade 2s linear forwards; }
          </style>
          <rect id="r" class="a" width="10" height="10"/>
        </svg>"##;
        let timeline = SmilTimeline::parse(svg).expect("timeline parses");
        assert_eq!(opacity_at(&timeline, "r", 0.0), Some(1.0));
        assert_eq!(opacity_at(&timeline, "r", 1000.0), Some(0.5));
        assert_eq!(opacity_at(&timeline, "r", 3000.0), Some(0.0), "forwards holds end");
    }

    #[test]
    fn css_steps_timing_quantizes_progress() {
        // CSS steps(4) (jump-end): progress 0.5 -> stepped 0.5 -> opacity 0.5.
        // (Previously compiled to SMIL discrete, which gave opacity 0 at
        // progress >= 0.5 for a 1->0 ramp — see 64_css_animation.)
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100">
          <style>
            @keyframes blink { from { opacity: 1; } to { opacity: 0; } }
            .d { animation: blink 1s steps(4) infinite; }
          </style>
          <rect id="r" class="d" width="10" height="10"/>
        </svg>"##;
        let timeline = SmilTimeline::parse(svg).expect("timeline parses");
        assert_eq!(opacity_at(&timeline, "r", 0.0), Some(1.0));
        assert_eq!(opacity_at(&timeline, "r", 250.0), Some(0.75));
        assert_eq!(opacity_at(&timeline, "r", 500.0), Some(0.5));
        assert_eq!(opacity_at(&timeline, "r", 750.0), Some(0.25));
        assert_eq!(opacity_at(&timeline, "r", 1250.0), Some(0.75), "second iteration");
    }

    #[test]
    fn css_alternate_direction_mirrors() {
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100">
          <style>
            @keyframes slide { from { opacity: 0; } to { opacity: 1; } }
            #r { animation: slide 1s linear infinite alternate; }
          </style>
          <rect id="r" width="10" height="10"/>
        </svg>"##;
        let timeline = SmilTimeline::parse(svg).expect("timeline parses");
        assert_eq!(opacity_at(&timeline, "r", 500.0), Some(0.5));
        assert_eq!(opacity_at(&timeline, "r", 1500.0), Some(0.5), "return leg midpoint");
        assert_eq!(opacity_at(&timeline, "r", 1250.0), Some(0.75), "return leg from the end");
    }

    #[test]
    fn generic_stroke_width_animation_evaluates() {
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100">
          <line id="l" x1="0" y1="0" x2="10" y2="0" stroke="#000" stroke-width="2">
            <animate attributeName="stroke-width" values="2;10" dur="2s"/>
          </line>
        </svg>"##;
        let timeline = SmilTimeline::parse(svg).expect("timeline parses");
        let state = timeline.get_state(1000.0);
        match state.values.get("l").and_then(|a| a.get("stroke-width")) {
            Some(AttributeValue::Number(v)) => assert_eq!(*v, 6.0),
            _ => panic!("expected stroke-width number at midpoint"),
        }
    }

    #[test]
    fn paced_translate_is_distance_weighted() {
        // Distances: 90 then 10 → at t=250ms x=25 (linear would give 45).
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="200" height="100">
          <rect id="r" width="10" height="10">
            <animateTransform attributeName="transform" type="translate"
                              values="0 0;90 0;100 0" dur="1s" calcMode="paced"/>
          </rect>
        </svg>"##;
        let timeline = SmilTimeline::parse(svg).expect("timeline parses");
        let state = timeline.get_state(250.0);
        let ts = state.transforms.get("r").expect("pan transform");
        assert!((ts.e - 25.0).abs() < 0.01, "paced x at 250ms = {}, want 25", ts.e);
    }
}
