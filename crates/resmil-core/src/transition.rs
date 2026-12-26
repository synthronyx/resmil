//! CSS Transitions — the observable subset.
//!
//! A `transition` is **not** inert in a headless render, contrary to the
//! usual intuition that it needs a hover/focus trigger. Measured in
//! Chrome 159:
//!
//! | Trigger | Blink behaviour |
//! |---|---|
//! | SMIL `<set>`/`<animate>` on the transitioned property | the transition re-runs on every sample, so the rendered value lags the SMIL value by roughly the transition duration |
//! | SMIL `<set attributeName="class">` → rule changes the property | one transition from the old to the new value |
//! | `@keyframes` animation of the property | no transition (animation-origin changes do not start one) |
//! | `<script>` mutating style/class | one transition (scripts are not executed here at all) |
//!
//! Implemented here:
//!
//! * Properties animated directly by SMIL (`<animate>`/`<animateColor>`/
//!   `<set attributeName="opacity">` …): Blink (re)starts a transition on
//!   every change of the animated value, so the rendered value lags the
//!   target by roughly the transition duration. This engine reproduces that
//!   lag by restarting the transition from the currently displayed value
//!   whenever the target moves.
//! * SMIL `<set attributeName="class">` flips: the class-driven computed
//!   value becomes the target and transitions over the declared duration.
//! * `transform` (including `all`): SMIL `animateTransform` final matrices
//!   and class-driven `transform:` declarations transition via matrix
//!   decomposition interpolation (translate/rotate/skew/scale), converted
//!   to and from the renderer's absolute / additive-delta / motion modes.
//!
//! Not implemented (reported by
//! [`crate::utils::unsupported_feature_warnings`], rejected by `--strict`):
//!
//! * `<script>`-driven changes (scripts are not executed at all);
//! * transitioned properties outside [`is_supported_property`]
//!   (e.g. `width`/`height` geometry properties);
//!
//! SMIL animation of the `style` attribute itself is dropped by the parser
//! (Blink ignores `attributeName="style"` entirely — measured: computed
//! style does not change), so it never becomes a transition source.
//!
//! `@keyframes` animations never start transitions in Blink, so properties
//! driven by compiled CSS animations are excluded (the CLI registers them
//! via [`TransitionEngine::note_primitives`]).
//!
//! State is inherently sequential (each frame compares against the previous
//! one), so a caller must step frames in ascending time order — the CLI's
//! render loop already does, and [`TransitionEngine::advance`] fills in
//! intermediate frames for sparse (PNG-timestamp) rendering. Stepping the
//! same timestamp twice is idempotent; stepping backwards resets the
//! in-flight transitions.

use crate::css_animation::{
    parse_decls, parse_stylesheet, parse_timing, selector_matches, split_top_commas,
    split_ws_parens, TimingSpec,
};
use crate::schema::Primitive;
use crate::timeline::{primitive_attribute_name, primitive_target_id, AttributeValue, SmilState};
use std::collections::{HashMap, HashSet};

/// Properties a transition can interpolate. Anything else (e.g. `transform`,
/// `width`) is reported by the preflight validator.
const INTERPOLABLE: &[&str] = &[
    "opacity",
    "fill-opacity",
    "stroke-opacity",
    "stop-opacity",
    "flood-opacity",
    "fill",
    "stroke",
    "color",
    "stop-color",
    "flood-color",
    "lighting-color",
    "stroke-width",
    "letter-spacing",
    "word-spacing",
    "font-size",
];

#[derive(Clone, Debug)]
struct TransitionSpec {
    /// `all` or a concrete property name.
    property: String,
    duration_ms: f64,
    delay_ms: f64,
    timing: TimingSpec,
}

/// A transition currently in flight for one (element, property) pair.
#[derive(Clone, Debug)]
struct Running {
    from: AttributeValue,
    to: AttributeValue,
    start_ms: f64,
    duration_ms: f64,
    delay_ms: f64,
    timing: TimingSpec,
}

impl Running {
    /// Value at `time_ms`, or `None` once the transition has finished (the
    /// caller then falls back to the animated target itself).
    fn value_at(&self, time_ms: f64) -> Option<AttributeValue> {
        let elapsed = time_ms - self.start_ms - self.delay_ms;
        if elapsed < 0.0 {
            // During the delay the property holds its pre-transition value.
            return Some(self.from.clone());
        }
        if self.duration_ms <= 0.0 {
            return None;
        }
        let p = elapsed / self.duration_ms;
        if p >= 1.0 {
            return None;
        }
        Some(interpolate(
            &self.from,
            &self.to,
            self.timing.eval(p),
        ))
    }
}

/// Static per-element data needed to recompute cascaded values when a
/// SMIL `<set attributeName="class">` flips the element's class.
#[derive(Clone, Default)]
struct ElementInfo {
    tag: String,
    id: String,
    class_attr: String,
    style_attr: String,
    /// Presentation attributes present on the element, by property name.
    presentation: HashMap<String, String>,
    /// raw `transform` attribute (lowest cascade priority for `transform`)
    transform_attr: String,
}

/// A transform transition in flight. Endpoints are kept both raw and
/// decomposed; interpolation uses the decomposition (CSS Transforms
/// algorithm) and falls back to discrete when either endpoint is singular.
#[derive(Clone, Debug)]
struct RunningTf {
    from: usvg::Transform,
    to: usvg::Transform,
    from_parts: Option<TfParts>,
    to_parts: Option<TfParts>,
    start_ms: f64,
    duration_ms: f64,
    delay_ms: f64,
    timing: TimingSpec,
}

impl RunningTf {
    fn value_at(&self, time_ms: f64) -> Option<usvg::Transform> {
        let elapsed = time_ms - self.start_ms - self.delay_ms;
        if elapsed < 0.0 {
            return Some(self.from);
        }
        if self.duration_ms <= 0.0 {
            return None;
        }
        let p = elapsed / self.duration_ms;
        if p >= 1.0 {
            return None;
        }
        let eased = self.timing.eval(p);
        match (&self.from_parts, &self.to_parts) {
            (Some(_), Some(_)) => Some(interpolate_tf(self.from, self.to, eased)),
            _ => Some(self.from),
        }
    }
}

/// Per-render transition state. Cheap when the document declares none.
#[derive(Default)]
pub struct TransitionEngine {
    /// element id → specs
    specs: HashMap<String, Vec<TransitionSpec>>,
    /// stylesheet rules (selector, declarations), in document order
    rules: Vec<(String, Vec<(String, String)>)>,
    /// element id → static info for cascade recomputation
    elements: HashMap<String, ElementInfo>,
    /// (element id, property) driven by a CSS `@keyframes` animation —
    /// animation-origin changes never start transitions, so these are
    /// excluded even when a transition is declared on the same property.
    css_driven: HashSet<(String, String)>,
    /// (element id, property) → last target value seen
    last: HashMap<(String, String), AttributeValue>,
    /// (element id, property) → transition in flight
    running: HashMap<(String, String), Running>,
    /// element id → last final-transform target seen
    last_tf: HashMap<String, usvg::Transform>,
    /// element id → transform transition in flight
    running_tf: HashMap<String, RunningTf>,
    /// last timestamp stepped to (for dense stepping in `advance`)
    last_ms: Option<f64>,
}

impl TransitionEngine {
    /// Collect `transition*` declarations from `<style>` rules and inline
    /// `style` attributes. Only elements with an `id` can be transitioned —
    /// the same requirement SMIL targets have. The CLI parses the prepared
    /// SVG (auto-ids assigned), so id-less SMIL targets are covered there.
    pub fn parse(svg: &str) -> Self {
        let Ok(doc) = roxmltree::Document::parse(svg) else {
            return Self::default();
        };

        let mut rules: Vec<(String, Vec<(String, String)>)> = Vec::new();
        for node in doc.descendants() {
            if node.is_element() && node.tag_name().name() == "style" {
                if let Some(text) = node.text() {
                    rules.extend(parse_stylesheet(text).1);
                }
            }
        }

        if rules.is_empty() && !svg.contains("style=") {
            return Self::default();
        }

        let mut specs: HashMap<String, Vec<TransitionSpec>> = HashMap::new();
        let mut elements: HashMap<String, ElementInfo> = HashMap::new();

        for node in doc.descendants().filter(|n| n.is_element()) {
            let Some(id) = node.attribute("id") else {
                continue;
            };
            if node.tag_name().name() == "style" {
                continue;
            }
            let mut decls: Vec<(String, String)> = Vec::new();
            for (selector, rule_decls) in &rules {
                if selector_matches(selector, node) {
                    decls.extend(rule_decls.iter().cloned());
                }
            }
            if let Some(style) = node.attribute("style") {
                decls.extend(parse_decls(style));
            }
            let parsed = specs_from_decls(&decls);
            if parsed.is_empty() {
                continue;
            }

            let mut presentation: HashMap<String, String> = HashMap::new();
            for prop in INTERPOLABLE {
                if let Some(v) = node.attribute(*prop) {
                    presentation.insert(prop.to_string(), v.to_string());
                }
            }
            elements.insert(
                id.to_string(),
                ElementInfo {
                    tag: node.tag_name().name().to_string(),
                    id: id.to_string(),
                    class_attr: node.attribute("class").unwrap_or("").to_string(),
                    style_attr: node.attribute("style").unwrap_or("").to_string(),
                    presentation,
                    transform_attr: node.attribute("transform").unwrap_or("").to_string(),
                },
            );
            specs.insert(id.to_string(), parsed);
        }

        Self {
            specs,
            rules,
            elements,
            ..Self::default()
        }
    }

    /// Register properties driven by compiled CSS `@keyframes` animations
    /// (primitive ids `css:<name>:<prop>`). Blink never starts a transition
    /// from an animation-origin change, so these are excluded.
    pub fn note_primitives(&mut self, primitives: &[Primitive]) {
        for primitive in primitives {
            let Some(smil) = crate::timeline::get_smil(primitive) else {
                continue;
            };
            if !smil.id.starts_with("css:") {
                continue;
            }
            if let Some(target) = primitive_target_id(primitive) {
                self.css_driven
                    .insert((target.to_string(), primitive_attribute_name(primitive)));
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.specs.is_empty()
    }

    /// Does any element declare a transition on `property` (or `all`)?
    pub fn covers(&self, property: &str) -> bool {
        self.specs.values().flatten().any(|s| {
            s.property == "all" || s.property == property
        })
    }

    /// Advance the state machine to `time_ms`, rewriting the animated targets
    /// in `state.values` with their eased values.
    ///
    /// The effective target of a transitioned property is, in order:
    /// 1. the SMIL/CSS-animated value in `state` (normalized to a typed
    ///    value for the property),
    /// 2. the cascaded value for the element's current class (this is what
    ///    makes SMIL `<set attributeName="class">` flips transition).
    ///
    /// Before any animation starts the target is the base computed value, so
    /// a `<set>` beginning at 500ms transitions from the base displayed value
    /// instead of snapping — exactly Blink's behaviour.
    pub fn step(&mut self, state: &mut SmilState, time_ms: f64) {
        if self.specs.is_empty() {
            return;
        }

        let mut injections: Vec<((String, String), AttributeValue)> = Vec::new();
        let mut finished: Vec<(String, String)> = Vec::new();

        let elem_ids: Vec<String> = self.specs.keys().cloned().collect();
        for elem_id in elem_ids {
            let Some(info) = self.elements.get(&elem_id).cloned() else {
                continue;
            };
            // Current class: SMIL may animate it via <set attributeName="class">.
            let current_class = state
                .values
                .get(&elem_id)
                .and_then(|m| m.get("class"))
                .or_else(|| state.frozen.get(&elem_id).and_then(|m| m.get("class")))
                .and_then(|v| match v {
                    AttributeValue::String(s) => Some(s.clone()),
                    _ => None,
                })
                .unwrap_or_else(|| info.class_attr.clone());
            let computed = computed_values(&self.rules, &info, &current_class, &info.style_attr);

            // Candidate properties: the union of what the specs cover.
            let mut props: Vec<String> = Vec::new();
            for spec in &self.specs[&elem_id] {
                if spec.property == "all" {
                    for prop in INTERPOLABLE {
                        if !props.iter().any(|p| p == prop) {
                            props.push(prop.to_string());
                        }
                    }
                } else if INTERPOLABLE.contains(&spec.property.as_str())
                    && !props.contains(&spec.property)
                {
                    props.push(spec.property.clone());
                }
            }

            for prop in props {
                let key = (elem_id.clone(), prop.clone());
                if self.css_driven.contains(&key) {
                    continue;
                }
                let direct = state
                    .values
                    .get(&elem_id)
                    .and_then(|m| m.get(&prop))
                    .or_else(|| state.frozen.get(&elem_id).and_then(|m| m.get(&prop)))
                    .and_then(|v| normalize_value(&prop, v));
                let target = direct.or_else(|| computed.get(&prop).cloned());

                let Some(target) = target else {
                    // No interpolable target (e.g. fill: none): drop the ramp.
                    self.running.remove(&key);
                    self.last.remove(&key);
                    continue;
                };

                // Last covering spec wins (shorthand + longhand cascade).
                let spec = self.specs[&elem_id]
                    .iter()
                    .rev()
                    .find(|sp| sp.property == "all" || sp.property == prop)
                    .cloned()
                    .expect("candidate props come from specs");

                match self.last.get(&key).cloned() {
                    None => {
                        // First sighting: adopt the target as-is (the element
                        // starts there; no transition runs from load). With
                        // the computed-value fallback above, a later
                        // animation begin is seen as a target *change* from
                        // the base value and ramps correctly.
                        self.last.insert(key, target);
                    }
                    // Same target: keep easing towards it.
                    Some(prev) if prev == target => {
                        if let Some(running) = self.running.get(&key).cloned() {
                            match running.value_at(time_ms) {
                                Some(v) => injections.push((key.clone(), v)),
                                None => finished.push(key.clone()),
                            }
                        }
                    }
                    // New target: Blink restarts the transition from the
                    // currently displayed value, over the full duration.
                    Some(_) => {
                        let from = self
                            .running
                            .get(&key)
                            .and_then(|r| r.value_at(time_ms))
                            .or_else(|| self.last.get(&key).cloned())
                            .unwrap_or_else(|| target.clone());
                        let running = Running {
                            from: from.clone(),
                            to: target.clone(),
                            start_ms: time_ms,
                            duration_ms: spec.duration_ms,
                            delay_ms: spec.delay_ms,
                            timing: spec.timing.clone(),
                        };
                        self.last.insert(key.clone(), target);
                        self.running.insert(key.clone(), running);
                        injections.push((key, from));
                    }
                }
            }
            self.step_transform(state, &elem_id, &info, &current_class, time_ms);
        }

        for key in finished {
            self.running.remove(&key);
        }
        let mut by_elem: HashMap<String, Vec<(String, AttributeValue)>> = HashMap::new();
        for ((elem, prop), value) in injections {
            state
                .values
                .entry(elem.clone())
                .or_default()
                .insert(prop.clone(), value.clone());
            by_elem.entry(elem).or_default().push((prop, value));
        }
        // XML-fallback rendering re-parses mutated XML, where a presentation
        // attribute loses to stylesheet rules; carry the eased values in an
        // inline style as well so they win there too. The retained renderer
        // reads the typed values above and ignores `style`.
        for (elem, list) in by_elem {
            let existing_style = state
                .values
                .get(&elem)
                .and_then(|m| m.get("style"))
                .and_then(|v| match v {
                    AttributeValue::String(s) => Some(s.clone()),
                    _ => None,
                })
                .unwrap_or_else(|| {
                    self.elements
                        .get(&elem)
                        .map(|i| i.style_attr.clone())
                        .unwrap_or_default()
                });
            let mut decls = parse_decls(&existing_style);
            for (prop, value) in list {
                decls.retain(|(n, _)| n != &prop);
                decls.push((prop, format_value(&value)));
            }
            let style = decls
                .iter()
                .map(|(n, v)| format!("{n}:{v}"))
                .collect::<Vec<_>>()
                .join(";");
            state
                .values
                .entry(elem)
                .or_default()
                .insert("style".to_string(), AttributeValue::String(style));
        }
    }

    /// Transition handling for `transform`, whose animated values live in
    /// `state.transforms` (final matrices) rather than `state.values`.
    ///
    /// The renderer composes entries three ways — absolute replacement,
    /// additive delta (`base * entry`) and motion (`entry * base`) — so the
    /// target is first converted to a *final* matrix, transitioned there,
    /// then converted back for injection.
    fn step_transform(
        &mut self,
        state: &mut SmilState,
        elem_id: &str,
        info: &ElementInfo,
        current_class: &str,
        time_ms: f64,
    ) {
        let covered = self
            .specs
            .get(elem_id)
            .is_some_and(|specs| {
                specs
                    .iter()
                    .any(|sp| sp.property == "all" || sp.property == "transform")
            });
        if !covered || self.css_driven.contains(&(elem_id.to_string(), "transform".to_string())) {
            return;
        }
        let spec = self.specs[elem_id]
            .iter()
            .rev()
            .find(|sp| sp.property == "all" || sp.property == "transform")
            .cloned()
            .expect("covered check above");

        let base = computed_transform(&self.rules, info, &info.class_attr, &info.style_attr)
            .unwrap_or_default();
        let entry = state.transforms.get(elem_id).copied();
        let mode = if entry.is_some() && state.motion_ids.contains(elem_id) {
            TfMode::Motion
        } else if entry.is_some() && state.additive_sum_ids.contains(elem_id) {
            TfMode::Additive
        } else {
            TfMode::Absolute
        };
        let target = match entry {
            Some(e) => match mode {
                TfMode::Absolute => e,
                TfMode::Additive => multiply_tf(base, e),
                TfMode::Motion => multiply_tf(e, base),
            },
            None => computed_transform(&self.rules, info, current_class, &info.style_attr)
                .unwrap_or(base),
        };

        let write_back = |state: &mut SmilState, displayed: usvg::Transform| {
            let out = match mode {
                TfMode::Absolute => displayed,
                TfMode::Additive => match invert_tf(base) {
                    Some(inv) => multiply_tf(inv, displayed),
                    None => return,
                },
                TfMode::Motion => match invert_tf(base) {
                    Some(inv) => multiply_tf(displayed, inv),
                    None => return,
                },
            };
            state.transforms.insert(elem_id.to_string(), out);
            // XML-fallback rendering re-parses mutated XML: usvg ignores
            // stylesheet `transform:` declarations, and their presence
            // suppresses the presentation attribute — but an inline
            // `style="transform: matrix(…)"` wins. Carry the eased matrix
            // there too (the retained renderer reads `transforms` above
            // and ignores `style`).
            let existing_style = state
                .values
                .get(elem_id)
                .and_then(|m| m.get("style"))
                .and_then(|v| match v {
                    AttributeValue::String(s) => Some(s.clone()),
                    _ => None,
                })
                .unwrap_or_else(|| info.style_attr.clone());
            let mut decls = parse_decls(&existing_style);
            decls.retain(|(n, _)| n != "transform");
            decls.push((
                "transform".to_string(),
                format!(
                    "matrix({},{},{},{},{},{})",
                    displayed.a, displayed.b, displayed.c, displayed.d, displayed.e, displayed.f
                ),
            ));
            let style = decls
                .iter()
                .map(|(n, v)| format!("{n}:{v}"))
                .collect::<Vec<_>>()
                .join(";");
            state
                .values
                .entry(elem_id.to_string())
                .or_default()
                .insert("style".to_string(), AttributeValue::String(style));
        };

        match self.last_tf.get(elem_id).copied() {
            None => {
                self.last_tf.insert(elem_id.to_string(), target);
            }
            Some(prev) if tf_close(prev, target) => {
                if let Some(running) = self.running_tf.get(elem_id).cloned() {
                    match running.value_at(time_ms) {
                        Some(v) => write_back(state, v),
                        None => {
                            self.running_tf.remove(elem_id);
                            // Class-flip targets have no timeline entry to
                            // fall back on (and usvg ignores the stylesheet
                            // transform), so keep injecting the final value.
                            if entry.is_none() && !tf_close(target, base) {
                                write_back(state, target);
                            }
                        }
                    }
                } else if entry.is_none() && !tf_close(target, base) {
                    write_back(state, target);
                }
            }
            Some(_) => {
                let from = self
                    .running_tf
                    .get(elem_id)
                    .and_then(|r| r.value_at(time_ms))
                    .or_else(|| self.last_tf.get(elem_id).copied())
                    .unwrap_or(target);
                self.running_tf.insert(
                    elem_id.to_string(),
                    RunningTf {
                        from_parts: decompose(from),
                        to_parts: decompose(target),
                        from,
                        to: target,
                        start_ms: time_ms,
                        duration_ms: spec.duration_ms,
                        delay_ms: spec.delay_ms,
                        timing: spec.timing.clone(),
                    },
                );
                self.last_tf.insert(elem_id.to_string(), target);
                write_back(state, from);
            }
        }
    }

    /// Step to `time_ms`, first stepping intermediate frames (at `fps`)
    /// between the last stepped timestamp and `time_ms` so transition start
    /// times are detected at frame granularity even when only sparse
    /// timestamps are rendered (PNG output). The intermediate states are
    /// evaluated but discarded — only `state` (at `time_ms`) is rewritten.
    pub fn advance(
        &mut self,
        timeline: &crate::timeline::SmilTimeline,
        fps: f64,
        state: &mut SmilState,
        time_ms: f64,
    ) {
        if self.specs.is_empty() {
            return;
        }
        if let Some(last) = self.last_ms {
            if time_ms < last - 1e-9 {
                // Non-sequential stepping: drop in-flight transitions.
                self.last.clear();
                self.running.clear();
                self.last_tf.clear();
                self.running_tf.clear();
                self.last_ms = None;
            }
        }
        let start = self.last_ms.unwrap_or(0.0);
        if time_ms > start && fps.is_finite() && fps > 0.0 {
            let step_ms = 1000.0 / fps;
            let steps = ((time_ms - start) / step_ms).floor();
            // Bound the dense stepping work (same 1h@60fps cap as the CLI).
            if (1.0..=216_000.0).contains(&steps) {
                let mut i = 1.0;
                while i <= steps {
                    let t = start + i * step_ms;
                    if t >= time_ms - 1e-9 {
                        break;
                    }
                    let mut intermediate = timeline.get_state(t);
                    self.step(&mut intermediate, t);
                    i += 1.0;
                }
            }
        }
        self.step(state, time_ms);
        self.last_ms = Some(time_ms);
    }
}

fn specs_from_decls(decls: &[(String, String)]) -> Vec<TransitionSpec> {
    let mut shorthand: Option<Vec<TransitionSpec>> = None;
    let mut properties: Option<Vec<String>> = None;
    let mut durations: Option<Vec<Option<f64>>> = None;
    let mut delays: Option<Vec<Option<f64>>> = None;
    let mut timings: Option<Vec<TimingSpec>> = None;

    for (name, value) in decls {
        match name.as_str() {
            "transition" => shorthand = Some(parse_shorthand(value)),
            "transition-property" => {
                properties = Some(
                    split_top_commas(value)
                        .into_iter()
                        .map(|p| p.to_ascii_lowercase())
                        .collect(),
                )
            }
            "transition-duration" => {
                durations = Some(split_top_commas(value).iter().map(|v| parse_time_ms(v)).collect())
            }
            "transition-delay" => {
                delays = Some(split_top_commas(value).iter().map(|v| parse_time_ms(v)).collect())
            }
            "transition-timing-function" => {
                timings = Some(
                    split_top_commas(value)
                        .iter()
                        .map(|v| parse_timing(v))
                        .collect(),
                )
            }
            _ => {}
        }
    }

    // Longhands override the shorthand component-wise (CSS cascade).
    let mut base = shorthand.unwrap_or_default();
    if base.is_empty() && (properties.is_some() || durations.is_some()) {
        base.push(TransitionSpec {
            property: "all".to_string(),
            duration_ms: 0.0,
            delay_ms: 0.0,
            timing: TimingSpec::Linear,
        });
    }
    if let Some(props) = properties {
        let durs = durations.unwrap_or_default();
        let dls = delays.unwrap_or_default();
        let tms = timings.unwrap_or_default();
        base = props
            .iter()
            .enumerate()
            .filter(|(_, p)| p.as_str() != "none")
            .map(|(i, p)| TransitionSpec {
                property: p.clone(),
                duration_ms: pick(durs.get(i).and_then(|d| *d), 0.0),
                delay_ms: pick(dls.get(i).and_then(|d| *d), 0.0),
                timing: tms
                    .get(i)
                    .or_else(|| tms.last())
                    .cloned()
                    .unwrap_or(TimingSpec::Linear),
            })
            .collect();
    } else if !base.is_empty() {
        // Shorthand forms: apply longhand components where given.
        for spec in base.iter_mut() {
            if let Some(dur) = durations.as_ref().and_then(|d| d.first().copied().flatten()) {
                spec.duration_ms = dur;
            }
            if let Some(delay) = delays.as_ref().and_then(|d| d.first().copied().flatten()) {
                spec.delay_ms = delay;
            }
            if let Some(timing) = timings.as_ref().and_then(|t| t.first()).cloned() {
                spec.timing = timing;
            }
        }
    }

    base.retain(|s| s.property != "none");
    base
}

fn pick(opt: Option<f64>, default: f64) -> f64 {
    opt.unwrap_or(default)
}

fn parse_shorthand(value: &str) -> Vec<TransitionSpec> {
    split_top_commas(value)
        .into_iter()
        .filter(|item| !item.trim().is_empty())
        .filter_map(|item| {
            let tokens = split_ws_parens(&item);
            let mut property: Option<String> = None;
            let mut times: Vec<f64> = Vec::new();
            let mut timing: Option<TimingSpec> = None;
            for token in tokens {
                let lower = token.to_ascii_lowercase();
                if let Some(ms) = parse_time_ms(&lower) {
                    times.push(ms);
                    continue;
                }
                if lower == "linear"
                    || lower.starts_with("ease")
                    || lower.starts_with("cubic-bezier(")
                    || lower.starts_with("steps(")
                    || lower.starts_with("step-")
                {
                    timing = Some(parse_timing(&lower));
                    continue;
                }
                if property.is_none() {
                    property = Some(lower);
                }
            }
            let property = property?;
            if property == "none" {
                return None;
            }
            Some(TransitionSpec {
                property,
                duration_ms: times.first().copied().unwrap_or(0.0),
                delay_ms: times.get(1).copied().unwrap_or(0.0),
                timing: timing.unwrap_or(TimingSpec::Linear),
            })
        })
        .collect()
}

fn parse_time_ms(value: &str) -> Option<f64> {
    let v = value.trim();
    if let Some(ms) = v.strip_suffix("ms") {
        ms.trim().parse::<f64>().ok()
    } else if let Some(s) = v.strip_suffix('s') {
        s.trim().parse::<f64>().ok().map(|x| x * 1000.0)
    } else {
        None
    }
}

/// Interpolate two animated values. Non-interpolable pairs hold `from` until
/// the transition completes (Blink uses discrete interpolation for those too).
fn interpolate(from: &AttributeValue, to: &AttributeValue, p: f64) -> AttributeValue {
    let p = p.clamp(0.0, 1.0);
    if p >= 1.0 {
        return to.clone();
    }
    match (from, to) {
        (AttributeValue::Number(a), AttributeValue::Number(b)) => {
            AttributeValue::number(a + (b - a) * p)
        }
        (AttributeValue::Color(a), AttributeValue::Color(b)) => {
            let mix = |x: u8, y: u8| {
                (x as f64 + (y as f64 - x as f64) * p).round().clamp(0.0, 255.0) as u8
            };
            AttributeValue::Color([mix(a[0], b[0]), mix(a[1], b[1]), mix(a[2], b[2])])
        }
        (AttributeValue::DashArray(a), AttributeValue::DashArray(b)) if a.len() == b.len() => {
            AttributeValue::dash_array(
                a.iter()
                    .zip(b.iter())
                    .map(|(x, y)| x + (y - x) * p)
                    .collect(),
            )
        }
        _ => from.clone(),
    }
}

/// Compound-selector match against stored element parts (tag/id/class),
/// mirroring `css_animation::selector_matches` for elements that can no
/// longer borrow the roxmltree document. Combinators are unsupported.
fn selector_matches_parts(selector: &str, tag: &str, id: &str, class_attr: &str) -> bool {
    let sel = selector.trim();
    if sel.is_empty() || sel.contains(|c: char| c.is_whitespace() || matches!(c, '>' | '+' | '~')) {
        return false;
    }
    let classes: HashSet<&str> = class_attr.split_whitespace().collect();
    for alt in sel.split(',') {
        let alt = alt.trim();
        let mut rest = alt;
        let mut wanted_tag: Option<&str> = None;
        if let Some(idx) = rest.find(['.', '#']) {
            if idx > 0 {
                wanted_tag = Some(&rest[..idx]);
            }
            rest = &rest[idx..];
        } else if !rest.is_empty() {
            wanted_tag = Some(rest);
            rest = "";
        }
        if let Some(t) = wanted_tag {
            if t != "*" && t != tag {
                continue;
            }
        }
        let mut ok = true;
        while !rest.is_empty() {
            let (is_id, body) = if let Some(b) = rest.strip_prefix('.') {
                (false, b)
            } else if let Some(b) = rest.strip_prefix('#') {
                (true, b)
            } else {
                ok = false;
                break;
            };
            let end = body.find(['.', '#']).unwrap_or(body.len());
            let (name, next) = body.split_at(end);
            if is_id {
                if id != name {
                    ok = false;
                    break;
                }
            } else if !classes.contains(name) {
                ok = false;
                break;
            }
            rest = next;
        }
        if ok {
            return true;
        }
    }
    false
}

fn default_underlying(prop: &str) -> Option<&'static str> {
    match prop {
        "opacity" | "fill-opacity" | "stroke-opacity" | "stop-opacity" => Some("1"),
        "flood-opacity" => Some("0"),
        "stroke-width" => Some("1"),
        "letter-spacing" | "word-spacing" => Some("0"),
        "font-size" => Some("16"),
        "fill" | "stroke" | "color" | "stop-color" | "flood-color" => Some("black"),
        "lighting-color" => Some("white"),
        _ => None,
    }
}

/// Cascaded values of every interpolable property for one class/style
/// combination. Thin cascade: default → presentation attribute → matching
/// stylesheet rules (document order) → inline style. Specificity is not
/// modelled (same simplification as the CSS-animation compiler).
fn computed_values(
    rules: &[(String, Vec<(String, String)>)],
    info: &ElementInfo,
    class_attr: &str,
    style_attr: &str,
) -> HashMap<String, AttributeValue> {
    let inline = parse_decls(style_attr);
    let mut out: HashMap<String, AttributeValue> = HashMap::new();
    for prop in INTERPOLABLE {
        let mut raw: Option<String> = default_underlying(prop).map(|s| s.to_string());
        if let Some(v) = info.presentation.get(*prop) {
            raw = Some(v.clone());
        }
        for (selector, decls) in rules {
            if selector_matches_parts(selector, &info.tag, &info.id, class_attr) {
                for (name, value) in decls {
                    if name == prop {
                        raw = Some(value.clone());
                    }
                }
            }
        }
        for (name, value) in &inline {
            if name == prop {
                raw = Some(value.clone());
            }
        }
        if let Some(raw) = raw {
            if let Some(value) = value_for_property(prop, &raw) {
                out.insert(prop.to_string(), value);
            }
        }
    }
    out
}

const NUMBER_PROPS: &[&str] = &[
    "opacity",
    "fill-opacity",
    "stroke-opacity",
    "stop-opacity",
    "flood-opacity",
    "stroke-width",
    "letter-spacing",
    "word-spacing",
    "font-size",
];

const COLOR_PROPS: &[&str] = &[
    "fill", "stroke", "color", "stop-color", "flood-color", "lighting-color",
];

fn value_for_property(prop: &str, raw: &str) -> Option<AttributeValue> {
    if NUMBER_PROPS.contains(&prop) {
        parse_number_value(prop, raw).map(AttributeValue::number)
    } else if COLOR_PROPS.contains(&prop) {
        parse_color_value(raw).map(AttributeValue::Color)
    } else {
        None
    }
}

fn parse_number_value(prop: &str, raw: &str) -> Option<f64> {
    let v = raw.trim().to_ascii_lowercase();
    if v == "normal" && (prop == "letter-spacing" || prop == "word-spacing") {
        return Some(0.0);
    }
    if let Some(pct) = v.strip_suffix('%') {
        let n: f64 = pct.trim().parse().ok()?;
        return match prop {
            "font-size" => Some(n * 16.0 / 100.0),
            "opacity" | "fill-opacity" | "stroke-opacity" | "stop-opacity" | "flood-opacity" => {
                Some(n / 100.0)
            }
            _ => None,
        };
    }
    let v = v.strip_suffix("px").unwrap_or(&v).trim();
    v.parse::<f64>().ok()
}

fn parse_color_value(raw: &str) -> Option<[u8; 3]> {
    let v = raw.trim();
    let lower = v.to_ascii_lowercase();
    if lower == "none" || lower == "currentcolor" || lower == "transparent" {
        return None;
    }
    crate::utils::parse_color(v)
}

/// Normalize an animated value for `prop` into typed form (SMIL `<set>`
/// already types opacity/colors; string forms are parsed here). Returns
/// `None` for values this engine cannot interpolate.
fn normalize_value(prop: &str, value: &AttributeValue) -> Option<AttributeValue> {
    match value {
        AttributeValue::Number(_) | AttributeValue::Color(_) | AttributeValue::DashArray(_) => {
            Some(value.clone())
        }
        AttributeValue::String(s) => value_for_property(prop, s),
        AttributeValue::Visibility(_) => None,
    }
}

fn format_value(value: &AttributeValue) -> String {
    match value {
        AttributeValue::Number(v) => format!("{v}"),
        AttributeValue::Color([r, g, b]) => format!("#{r:02x}{g:02x}{b:02x}"),
        AttributeValue::DashArray(vals) => vals
            .iter()
            .map(|v| format!("{v}"))
            .collect::<Vec<_>>()
            .join(" "),
        AttributeValue::String(s) => s.clone(),
        AttributeValue::Visibility(v) => match v {
            crate::timeline::VisibilityValue::Visible => "visible".to_string(),
            crate::timeline::VisibilityValue::Hidden => "hidden".to_string(),
            crate::timeline::VisibilityValue::Collapse => "collapse".to_string(),
        },
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum TfMode {
    Absolute,
    Additive,
    Motion,
}

/// Decomposed affine parts: M = T(tx,ty) * R(theta) * SkewX(k) * Scale(sx,sy).
#[derive(Clone, Copy, Debug)]
struct TfParts {
    tx: f64,
    ty: f64,
    theta: f64,
    sx: f64,
    sy: f64,
    k: f64,
}

impl TfParts {
    fn compose(self) -> usvg::Transform {
        let (sin, cos) = self.theta.sin_cos();
        usvg::Transform::new(
            cos * self.sx,
            sin * self.sx,
            (cos * self.k - sin) * self.sy,
            (sin * self.k + cos) * self.sy,
            self.tx,
            self.ty,
        )
    }
}

/// CSS Transforms decomposition of the linear part. `None` when singular.
fn decompose(m: usvg::Transform) -> Option<TfParts> {
    let det = m.a * m.d - m.b * m.c;
    if det == 0.0 || !det.is_finite() {
        return None;
    }
    let mag = (m.a * m.a + m.b * m.b).sqrt();
    let (sx, theta) = if det < 0.0 {
        (-mag, (-m.b).atan2(-m.a))
    } else {
        (mag, m.b.atan2(m.a))
    };
    if sx == 0.0 {
        return None;
    }
    let (sin, cos) = theta.sin_cos();
    // R(-theta) * M == SkewX(k) * Scale(sx, sy)
    let sy = -sin * m.c + cos * m.d;
    let k = if sy.abs() > 1e-12 {
        (cos * m.c + sin * m.d) / sy
    } else {
        0.0
    };
    Some(TfParts {
        tx: m.e,
        ty: m.f,
        theta,
        sx,
        sy,
        k,
    })
}

fn interpolate_parts(a: &TfParts, b: &TfParts, p: f64) -> TfParts {
    // Shortest-path angle interpolation.
    let two_pi = std::f64::consts::TAU;
    let theta_b = b.theta + two_pi * ((a.theta - b.theta) / two_pi).round();
    let mix = |x: f64, y: f64| x + (y - x) * p;
    TfParts {
        tx: mix(a.tx, b.tx),
        ty: mix(a.ty, b.ty),
        theta: mix(a.theta, theta_b),
        sx: mix(a.sx, b.sx),
        sy: mix(a.sy, b.sy),
        k: mix(a.k, b.k),
    }
}

fn is_rigid(p: &TfParts) -> bool {
    (p.sx - 1.0).abs() < 1e-3 && (p.sy - 1.0).abs() < 1e-3 && p.k.abs() < 1e-3
}

/// Interpolate two matrices. Rigid endpoints (pure rotation/translation —
/// the common `rotate(a cx cy)` authoring form) interpolate as a rotation
/// about the fixed centre of the relative transform, matching CSS
/// transform-list interpolation; linearly interpolating the decomposed
/// translation would shortcut the arc. Everything else interpolates the
/// decomposed parts.
fn interpolate_tf(a_m: usvg::Transform, b_m: usvg::Transform, p: f64) -> usvg::Transform {
    let (Some(pa), Some(pb)) = (decompose(a_m), decompose(b_m)) else {
        return a_m;
    };
    if is_rigid(&pa) && is_rigid(&pb) {
        let two_pi = std::f64::consts::TAU;
        let d_theta = pb.theta - pa.theta;
        let d_theta = d_theta - two_pi * (d_theta / two_pi).round();
        if d_theta.abs() > 1e-9 {
            if let Some(inv_a) = invert_tf(a_m) {
                let d = multiply_tf(b_m, inv_a);
                let ang = d.b.atan2(d.a);
                let (sin_t, cos_t) = ang.sin_cos();
                let u = 1.0 - cos_t;
                let det2 = u * u + sin_t * sin_t;
                if det2 > 1e-12 {
                    // Centre c: (I - R) c = t_d
                    let cx = (u * d.e - sin_t * d.f) / det2;
                    let cy = (sin_t * d.e + u * d.f) / det2;
                    let part = p * d_theta;
                    let (sin_p, cos_p) = part.sin_cos();
                    let dp = usvg::Transform::new(
                        cos_p,
                        sin_p,
                        -sin_p,
                        cos_p,
                        cx - (cos_p * cx - sin_p * cy),
                        cy - (sin_p * cx + cos_p * cy),
                    );
                    return multiply_tf(dp, a_m);
                }
            }
        }
    }
    interpolate_parts(&pa, &pb, p).compose()
}

/// Column-vector composition: result = a ∘ b (b applied to points first).
pub(crate) fn multiply_tf(a: usvg::Transform, b: usvg::Transform) -> usvg::Transform {
    usvg::Transform::new(
        a.a * b.a + a.c * b.b,
        a.b * b.a + a.d * b.b,
        a.a * b.c + a.c * b.d,
        a.b * b.c + a.d * b.d,
        a.a * b.e + a.c * b.f + a.e,
        a.b * b.e + a.d * b.f + a.f,
    )
}

fn invert_tf(m: usvg::Transform) -> Option<usvg::Transform> {
    let det = m.a * m.d - m.b * m.c;
    if det == 0.0 || !det.is_finite() {
        return None;
    }
    Some(usvg::Transform::new(
        m.d / det,
        -m.b / det,
        -m.c / det,
        m.a / det,
        (m.c * m.f - m.d * m.e) / det,
        (m.b * m.e - m.a * m.f) / det,
    ))
}

fn tf_close(a: usvg::Transform, b: usvg::Transform) -> bool {
    [a.a, a.b, a.c, a.d, a.e, a.f]
        .iter()
        .zip([b.a, b.b, b.c, b.d, b.e, b.f])
        .all(|(x, y)| (x - y).abs() < 1e-6)
}

/// Cascaded `transform` value: presentation attribute → stylesheet rules →
/// inline style. `None` when the winning value cannot be parsed (percent
/// translations, unknown functions) — those simply do not transition.
fn computed_transform(
    rules: &[(String, Vec<(String, String)>)],
    info: &ElementInfo,
    class_attr: &str,
    style_attr: &str,
) -> Option<usvg::Transform> {
    let mut raw: Option<String> = if info.transform_attr.trim().is_empty() {
        None
    } else {
        Some(info.transform_attr.clone())
    };
    for (selector, decls) in rules {
        if selector_matches_parts(selector, &info.tag, &info.id, class_attr) {
            for (name, value) in decls {
                if name == "transform" {
                    raw = Some(value.clone());
                }
            }
        }
    }
    for (name, value) in parse_decls(style_attr) {
        if name == "transform" {
            raw = Some(value);
        }
    }
    match raw {
        None => Some(usvg::Transform::default()),
        Some(r) => parse_css_transform(&r),
    }
}

/// Parse a CSS/SVG transform list into a matrix. Supports translate,
/// translateX/Y, scale, scaleX/Y, rotate, skewX/Y and matrix(), with
/// px/deg/rad/grad/turn units. Percentages return `None`.
pub(crate) fn parse_css_transform(raw: &str) -> Option<usvg::Transform> {
    let raw = raw.trim();
    if raw.is_empty() || raw.eq_ignore_ascii_case("none") {
        return Some(usvg::Transform::default());
    }
    let chars: Vec<char> = raw.chars().collect();
    let mut i = 0usize;
    let mut result = usvg::Transform::default();
    let mut any = false;
    while i < chars.len() {
        while i < chars.len() && (chars[i].is_whitespace() || chars[i] == ',') {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }
        let start = i;
        while i < chars.len() && (chars[i].is_ascii_alphabetic() || chars[i] == '-') {
            i += 1;
        }
        if start == i {
            return None;
        }
        let name: String = chars[start..i].iter().collect::<String>().to_ascii_lowercase();
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= chars.len() || chars[i] != '(' {
            return None;
        }
        i += 1;
        let arg_start = i;
        let mut depth = 1;
        while i < chars.len() && depth > 0 {
            match chars[i] {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                _ => {}
            }
            i += 1;
        }
        if depth != 0 {
            return None;
        }
        let args_str: String = chars[arg_start..i].iter().collect();
        i += 1;
        let args: Vec<String> = args_str
            .split(|c: char| c == ',' || c.is_whitespace())
            .filter(|p| !p.trim().is_empty())
            .map(|p| p.trim().to_string())
            .collect();
        let num = |s: &str| parse_plain_number(s);
        let m = match name.as_str() {
            "translate" => {
                let tx = num(args.first()?)?;
                let ty = match args.get(1) {
                    None => 0.0,
                    Some(s) => num(s)?,
                };
                usvg::Transform::new_translate(tx, ty)
            }
            "translatex" => usvg::Transform::new_translate(num(args.first()?)?, 0.0),
            "translatey" => usvg::Transform::new_translate(0.0, num(args.first()?)?),
            "scale" => {
                let sx = num(args.first()?)?;
                let sy = match args.get(1) {
                    None => sx,
                    Some(s) => num(s)?,
                };
                usvg::Transform::new_scale(sx, sy)
            }
            "scalex" => usvg::Transform::new_scale(num(args.first()?)?, 1.0),
            "scaley" => usvg::Transform::new_scale(1.0, num(args.first()?)?),
            "rotate" => usvg::Transform::new_rotate(parse_angle_deg(args.first()?)?),
            "skewx" => {
                let a = parse_angle_deg(args.first()?)?.to_radians();
                usvg::Transform::new(1.0, 0.0, a.tan(), 1.0, 0.0, 0.0)
            }
            "skewy" => {
                let a = parse_angle_deg(args.first()?)?.to_radians();
                usvg::Transform::new(1.0, a.tan(), 0.0, 1.0, 0.0, 0.0)
            }
            "matrix" => {
                if args.len() != 6 {
                    return None;
                }
                let v: Vec<f64> = args.iter().map(|s| num(s)).collect::<Option<Vec<_>>>()?;
                usvg::Transform::new(v[0], v[1], v[2], v[3], v[4], v[5])
            }
            _ => return None,
        };
        result = multiply_tf(result, m);
        any = true;
    }
    if any {
        Some(result)
    } else {
        None
    }
}

fn parse_plain_number(s: &str) -> Option<f64> {
    let v = s.trim().to_ascii_lowercase();
    if v.ends_with('%') {
        return None;
    }
    let v = v.strip_suffix("px").unwrap_or(&v).trim();
    v.parse::<f64>().ok()
}

fn parse_angle_deg(s: &str) -> Option<f64> {
    let v = s.trim().to_ascii_lowercase();
    if let Some(n) = v.strip_suffix("turn") {
        return n.trim().parse::<f64>().ok().map(|x| x * 360.0);
    }
    if let Some(n) = v.strip_suffix("grad") {
        return n.trim().parse::<f64>().ok().map(|x| x * 0.9);
    }
    if let Some(n) = v.strip_suffix("rad") {
        return n.trim().parse::<f64>().ok().map(|x| x.to_degrees());
    }
    if let Some(n) = v.strip_suffix("deg") {
        return n.trim().parse::<f64>().ok();
    }
    v.parse::<f64>().ok()
}

/// Is `property` a transition target this engine can interpolate?
pub fn is_supported_property(property: &str) -> bool {
    property == "all" || property == "transform" || INTERPOLABLE.contains(&property)
}

/// Properties named by a `transition*` declaration, for the preflight
/// validator (`all` expands to the interpolable set).
pub fn declared_properties(svg: &str) -> Vec<String> {
    let engine = TransitionEngine::parse(svg);
    let mut out: Vec<String> = engine
        .specs
        .values()
        .flatten()
        .map(|s| s.property.clone())
        .filter(|p| !is_supported_property(p))
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Step easing helper used by tests and the class-flip diagnostic.
pub fn easing_at(timing: &str, p: f64) -> f64 {
    parse_timing(timing).eval(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state_with(elem: &str, prop: &str, value: AttributeValue) -> SmilState {
        let mut state = SmilState::default();
        state
            .values
            .entry(elem.to_string())
            .or_default()
            .insert(prop.to_string(), value);
        state
    }

    fn number(state: &SmilState, elem: &str, prop: &str) -> f64 {
        match state.values[elem][prop] {
            AttributeValue::Number(v) => v,
            ref other => panic!("expected number, got {other:?}"),
        }
    }

    const SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100">
        <style>#r { transition: opacity 1s linear; }</style>
        <rect id="r" width="10" height="10"/>
    </svg>"##;

    #[test]
    fn parses_inline_and_stylesheet_transitions() {
        let engine = TransitionEngine::parse(SVG);
        assert!(!engine.is_empty());
        assert!(engine.covers("opacity"));

        let inline = r##"<svg xmlns="http://www.w3.org/2000/svg">
            <rect id="a" style="transition: fill 500ms ease-in 100ms"/>
        </svg>"##;
        let engine = TransitionEngine::parse(inline);
        assert!(engine.covers("fill"));
    }

    #[test]
    fn no_transitions_means_empty_engine() {
        let engine = TransitionEngine::parse(
            r##"<svg xmlns="http://www.w3.org/2000/svg"><rect id="a" width="1"/></svg>"##,
        );
        assert!(engine.is_empty());
    }

    #[test]
    fn first_frame_is_not_ramped() {
        let mut engine = TransitionEngine::parse(SVG);
        let mut state = state_with("r", "opacity", AttributeValue::number(1.0));
        engine.step(&mut state, 0.0);
        assert_eq!(number(&state, "r", "opacity"), 1.0);
    }

    #[test]
    fn set_snaps_in_one_frame_and_transition_fades() {
        // 0 → 1 starts at 500ms and eases over 1000ms.
        let mut engine = TransitionEngine::parse(SVG);
        let mut state = state_with("r", "opacity", AttributeValue::number(0.0));
        engine.step(&mut state, 400.0);
        assert_eq!(number(&state, "r", "opacity"), 0.0);

        let mut state = state_with("r", "opacity", AttributeValue::number(1.0));
        engine.step(&mut state, 500.0);
        assert_eq!(number(&state, "r", "opacity"), 0.0, "starts from the old value");

        let mut state = state_with("r", "opacity", AttributeValue::number(1.0));
        engine.step(&mut state, 1000.0);
        let mid = number(&state, "r", "opacity");
        assert!((mid - 0.5).abs() < 0.02, "midpoint should be ~0.5, got {mid}");

        let mut state = state_with("r", "opacity", AttributeValue::number(1.0));
        engine.step(&mut state, 1600.0);
        assert_eq!(number(&state, "r", "opacity"), 1.0);
    }

    #[test]
    fn eases_to_the_end() {
        let mut engine = TransitionEngine::parse(SVG);
        let mut state = state_with("r", "opacity", AttributeValue::number(0.0));
        engine.step(&mut state, 0.0);
        let mut state = state_with("r", "opacity", AttributeValue::number(1.0));
        engine.step(&mut state, 500.0);
        for t in [700.0, 900.0, 1100.0] {
            let mut state = state_with("r", "opacity", AttributeValue::number(1.0));
            engine.step(&mut state, t);
            let v = number(&state, "r", "opacity");
            assert!((0.0..=1.0).contains(&v), "out of range at {t}: {v}");
        }
    }

    #[test]
    fn interpolates_colors() {
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg">
            <style>#r { transition: fill 1s linear; }</style>
            <rect id="r" width="10" height="10"/>
        </svg>"##;
        let mut engine = TransitionEngine::parse(svg);
        let mut state = state_with("r", "fill", AttributeValue::Color([0, 0, 0]));
        engine.step(&mut state, 0.0);
        let mut state = state_with("r", "fill", AttributeValue::Color([255, 255, 255]));
        engine.step(&mut state, 100.0);
        let mut state = state_with("r", "fill", AttributeValue::Color([255, 255, 255]));
        engine.step(&mut state, 600.0);
        match state.values["r"]["fill"] {
            AttributeValue::Color([r, g, b]) => {
                assert!((100..=155).contains(&r), "expected mid-grey, got {r}");
                assert_eq!((r, g, b), (r, r, r));
            }
            ref other => panic!("expected color, got {other:?}"),
        }
    }

    #[test]
    fn delay_holds_the_old_value() {
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg">
            <style>#r { transition: opacity 1s linear 1s; }</style>
            <rect id="r" width="10" height="10"/>
        </svg>"##;
        let mut engine = TransitionEngine::parse(svg);
        let mut state = state_with("r", "opacity", AttributeValue::number(0.0));
        engine.step(&mut state, 0.0);
        let mut state = state_with("r", "opacity", AttributeValue::number(1.0));
        engine.step(&mut state, 100.0);
        let mut state = state_with("r", "opacity", AttributeValue::number(1.0));
        engine.step(&mut state, 900.0);
        assert_eq!(number(&state, "r", "opacity"), 0.0);
        let mut state = state_with("r", "opacity", AttributeValue::number(1.0));
        engine.step(&mut state, 1600.0);
        let v = number(&state, "r", "opacity");
        assert!((v - 0.5).abs() < 0.05, "expected ~0.5 after delay, got {v}");
    }

    #[test]
    fn unsupported_properties_are_reported() {
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg">
            <style>#r { transition: width 1s linear; }</style>
            <rect id="r" width="10" height="10"/>
        </svg>"##;
        assert_eq!(declared_properties(svg), vec!["width".to_string()]);
        assert!(declared_properties(SVG).is_empty());
    }

    #[test]
    fn transform_is_supported() {
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg">
            <style>#r { transition: transform 1s linear; }</style>
            <rect id="r" width="10" height="10"/>
        </svg>"##;
        assert!(declared_properties(svg).is_empty());
        assert!(is_supported_property("transform"));
    }

    #[test]
    fn decompose_compose_roundtrip() {
        let m = multiply_tf(
            usvg::Transform::new_translate(30.0, -12.0),
            multiply_tf(
                usvg::Transform::new_rotate(33.0),
                usvg::Transform::new_scale(2.0, 0.5),
            ),
        );
        let parts = decompose(m).expect("decomposes");
        let back = parts.compose();
        for (x, y) in [(m.a, back.a), (m.b, back.b), (m.c, back.c), (m.d, back.d), (m.e, back.e), (m.f, back.f)] {
            assert!((x - y).abs() < 1e-9, "roundtrip mismatch {x} vs {y}");
        }
        // Angle interpolation takes the shortest path: 350deg -> 10deg
        // passes through 0/360, not backwards through 180.
        let a = decompose(usvg::Transform::new_rotate(350.0)).unwrap();
        let b = decompose(usvg::Transform::new_rotate(10.0)).unwrap();
        let mid = interpolate_parts(&a, &b, 0.5).compose();
        assert!(mid.a > 0.99, "midpoint should be ~identity rotation, got a={}", mid.a);
    }

    #[test]
    fn rigid_interpolation_rotates_about_centre() {
        // rotate(0 50 50) -> rotate(90 50 50): midpoint is rotate(45)
        // about the same centre, not a translation shortcut.
        let a = usvg::Transform::new_rotate(0.0);
        let (s90, c90) = 90f64.to_radians().sin_cos();
        let b = usvg::Transform::new(
            c90, s90, -s90, c90,
            50.0 - (c90 * 50.0 - s90 * 50.0),
            50.0 - (s90 * 50.0 + c90 * 50.0),
        );
        let mid = interpolate_tf(a, b, 0.5);
        let (s45, c45) = 45f64.to_radians().sin_cos();
        assert!((mid.a - c45).abs() < 1e-9 && (mid.b - s45).abs() < 1e-9, "angle: {mid:?}");
        assert!((mid.e - 50.0).abs() < 1e-6, "tx should be 50, got {}", mid.e);
        assert!((mid.f - (50.0 - (s45 * 50.0 + c45 * 50.0))).abs() < 1e-6, "ty: {}", mid.f);
        // Endpoints are reproduced.
        let end = interpolate_tf(a, b, 1.0);
        assert!((end.a - b.a).abs() < 1e-9 && (end.e - b.e).abs() < 1e-9 && (end.f - b.f).abs() < 1e-9);
    }

    #[test]
    fn animate_transform_target_transitions() {
        // SMIL animateTransform appearing at 500ms (rotate 0 -> 90) with a
        // 1s linear transition: displayed rotation lags the target.
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg">
            <style>#r { transition: transform 1s linear; }</style>
            <rect id="r" width="10" height="10"/>
        </svg>"##;
        let mut engine = TransitionEngine::parse(svg);
        let mut state = SmilState::default();
        engine.step(&mut state, 0.0);

        let rot90 = usvg::Transform::new_rotate(90.0);
        let mut state = SmilState::default();
        state.transforms.insert("r".to_string(), rot90);
        engine.step(&mut state, 500.0);
        let start = state.transforms["r"];
        assert!((start.a - 1.0).abs() < 1e-6 && start.b.abs() < 1e-6, "starts at identity, got {start:?}");

        let mut state = SmilState::default();
        state.transforms.insert("r".to_string(), rot90);
        engine.step(&mut state, 1000.0);
        let mid = state.transforms["r"];
        let sqrt2_over_2 = std::f64::consts::FRAC_1_SQRT_2;
        assert!((mid.a - sqrt2_over_2).abs() < 1e-3 && (mid.b - sqrt2_over_2).abs() < 1e-3, "midpoint should be rotate(45), got {mid:?}");
    }

    #[test]
    fn class_flip_transform_transitions() {
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg">
            <style>#r { transform: translateX(0px); transition: transform 1s linear; }
                   #r.on { transform: translateX(100px); }</style>
            <rect id="r" class="off" width="10" height="10"/>
        </svg>"##;
        let mut engine = TransitionEngine::parse(svg);
        let mut state = SmilState::default();
        engine.step(&mut state, 0.0);

        let class_state = |class: &str| {
            let mut st = SmilState::default();
            st.values
                .entry("r".to_string())
                .or_default()
                .insert("class".to_string(), AttributeValue::String(class.to_string()));
            st
        };
        let mut state = class_state("on");
        engine.step(&mut state, 500.0);
        assert!((state.transforms["r"].e).abs() < 1e-6, "starts at translateX(0)");

        let mut state = class_state("on");
        engine.step(&mut state, 1000.0);
        let mid = state.transforms["r"].e;
        assert!((mid - 50.0).abs() < 0.5, "midpoint should be ~50px, got {mid}");
    }

    #[test]
    fn set_begin_ramps_from_base_value() {
        // Before the <set> begins there is no animated value in state; the
        // computed base (stylesheet opacity 0) is the pre-transition target.
        // When the set activates, the transition runs from the base.
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg">
            <style>#r { opacity: 0; transition: opacity 1s linear; }</style>
            <rect id="r" width="10" height="10"/>
        </svg>"##;
        let mut engine = TransitionEngine::parse(svg);
        let mut state = SmilState::default();
        engine.step(&mut state, 0.0);
        let mut state = SmilState::default();
        engine.step(&mut state, 400.0);
        assert!(
            !state.values.contains_key("r"),
            "no injection before the target changes"
        );

        let mut state = state_with("r", "opacity", AttributeValue::number(1.0));
        engine.step(&mut state, 500.0);
        assert_eq!(number(&state, "r", "opacity"), 0.0, "starts from base value");

        let mut state = state_with("r", "opacity", AttributeValue::number(1.0));
        engine.step(&mut state, 1000.0);
        let mid = number(&state, "r", "opacity");
        assert!((mid - 0.5).abs() < 0.02, "midpoint should be ~0.5, got {mid}");
    }

    #[test]
    fn class_flip_transitions() {
        // SMIL <set attributeName="class"> → the class-driven computed value
        // becomes the transition target.
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg">
            <style>#r { opacity: 0; transition: opacity 1s linear; }
                   #r.on { opacity: 1; }</style>
            <rect id="r" class="off" width="10" height="10"/>
        </svg>"##;
        let mut engine = TransitionEngine::parse(svg);
        let mut state = SmilState::default();
        engine.step(&mut state, 0.0);

        let class_state = |class: &str| {
            let mut st = SmilState::default();
            st.values
                .entry("r".to_string())
                .or_default()
                .insert("class".to_string(), AttributeValue::String(class.to_string()));
            st
        };
        let mut state = class_state("on");
        engine.step(&mut state, 500.0);
        assert_eq!(number(&state, "r", "opacity"), 0.0, "starts from old class value");

        let mut state = class_state("on");
        engine.step(&mut state, 1000.0);
        let mid = number(&state, "r", "opacity");
        assert!((mid - 0.5).abs() < 0.02, "midpoint should be ~0.5, got {mid}");

        let mut state = class_state("on");
        engine.step(&mut state, 1600.0);
        // Transition finished: no injection — the flipped class itself
        // carries the final value (opacity 1) in the rendered output.
        assert!(
            !state.values["r"].contains_key("opacity"),
            "finished transition should stop injecting"
        );
    }

    #[test]
    fn css_animation_driven_property_is_excluded() {
        // Blink never starts a transition from a @keyframes change.
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10">
            <style>#r { opacity: 0; transition: opacity 1s linear;
                        animation: fade 1s linear 0.5s forwards; }
                   @keyframes fade { from { opacity: 0.2 } to { opacity: 0.8 } }</style>
            <rect id="r" width="5" height="5"/>
        </svg>"##;
        let timeline = crate::timeline::SmilTimeline::parse(svg).expect("timeline parses");
        let mut engine = TransitionEngine::parse(svg);
        engine.note_primitives(&timeline.primitives);

        let mut state = SmilState::default();
        engine.step(&mut state, 0.0);
        let mut state = state_with("r", "opacity", AttributeValue::number(0.8));
        engine.step(&mut state, 500.0);
        assert_eq!(
            number(&state, "r", "opacity"),
            0.8,
            "CSS-animation values must not be transitioned"
        );
    }

    #[test]
    fn easing_keywords_match_css() {
        assert!((easing_at("linear", 0.5) - 0.5).abs() < 1e-6);
        assert!(easing_at("ease-in", 0.5) < 0.5);
        assert!(easing_at("ease-out", 0.5) > 0.5);
        assert!((easing_at("step-end", 0.5) - 0.0).abs() < 1e-6);
        assert!((easing_at("step-start", 0.5) - 1.0).abs() < 1e-6);
    }
}
