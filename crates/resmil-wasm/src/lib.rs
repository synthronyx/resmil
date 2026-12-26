//! Live preview boundary: frame state as JSON over a handle slab.
//!
//! Transport is a JSON **string** (`tl_json`) — bulletproof across the
//! WASM boundary (proven after `serde-wasm-bindgen` direct values arrived
//! empty in the prototype). `tl_state` is kept for shape-compatible callers.

use resmil_core::timeline::{AttributeValue, VisibilityValue};
use resmil_core::SmilTimeline;
use std::collections::HashMap;
use std::sync::Mutex;

#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
static TIMELINES: Mutex<Vec<Option<SmilTimeline>>> = Mutex::new(Vec::new());

fn attr_to_json(v: &AttributeValue) -> serde_json::Value {
    match v {
        AttributeValue::Number(n) => serde_json::json!(n),
        AttributeValue::Color([r, g, b]) => {
            serde_json::json!(format!("#{:02x}{:02x}{:02x}", r, g, b))
        }
        AttributeValue::DashArray(d) => serde_json::json!(d),
        AttributeValue::Visibility(vis) => serde_json::json!(match vis {
            VisibilityValue::Visible => "visible",
            VisibilityValue::Hidden => "hidden",
            VisibilityValue::Collapse => "collapse",
        }),
        AttributeValue::String(s) => serde_json::json!(s),
    }
}

/// Pure evaluation: (timeline, t_ms) → JSON state. Shared shape with the
/// native parity test — preview math MUST equal render math.
pub fn state_json(tl: &SmilTimeline, t_ms: f64) -> serde_json::Value {
    let state = tl.get_state(t_ms);
    let mut values: HashMap<&str, HashMap<&str, serde_json::Value>> = HashMap::new();
    for (id, attrs) in state.values.iter().chain(state.frozen.iter()) {
        let entry = values.entry(id.as_str()).or_default();
        for (attr, v) in attrs {
            entry.insert(attr.as_str(), attr_to_json(v));
        }
    }
    let mut transforms = HashMap::new();
    for (id, ts) in &state.transforms {
        // usvg::Transform → SVG matrix(a b c d e f). Additive-sum deltas are
        // flagged by the core; the player composes them over cached bases.
        transforms.insert(id.as_str(), [ts.a, ts.b, ts.c, ts.d, ts.e, ts.f]);
    }
    let additive: Vec<&str> = state.additive_sum_ids.iter().map(|s| s.as_str()).collect();
    let motion: Vec<&str> = state.motion_ids.iter().map(|s| s.as_str()).collect();
    serde_json::json!({
        "t": t_ms,
        "values": values,
        "transforms": transforms,
        "additive": additive,
        "motion": motion,
    })
}

#[cfg(target_arch = "wasm32")]
use wasm_bindgen::prelude::*;

/// Parse once. Returns a handle; u32::MAX = parse error.
#[cfg(target_arch = "wasm32")]
#[wasm_bindgen]
pub fn tl_parse(svg: &str) -> u32 {
    match SmilTimeline::parse(svg) {
        Ok(tl) => {
            let mut tls = TIMELINES.lock().unwrap();
            // Reuse a freed slot so repeated parses do not grow the slab
            // without bound in a long-lived WASM instance.
            if let Some(idx) = tls.iter().position(|s| s.is_none()) {
                tls[idx] = Some(tl);
                idx as u32
            } else {
                tls.push(Some(tl));
                (tls.len() - 1) as u32
            }
        }
        Err(_) => u32::MAX,
    }
}

/// Release a timeline handle (slot becomes reusable by `tl_parse`).
/// Handles are plain indices: freeing one does not invalidate others,
/// but a freed handle must not be used again (a later parse may reuse it).
#[cfg(target_arch = "wasm32")]
#[wasm_bindgen]
pub fn tl_free(handle: u32) {
    if let Ok(mut tls) = TIMELINES.lock() {
        if let Some(slot) = tls.get_mut(handle as usize) {
            *slot = None;
        }
    }
}

/// Frame state as JSON string. "null" = bad handle.
#[cfg(target_arch = "wasm32")]
#[wasm_bindgen]
pub fn tl_json(handle: u32, t_ms: f64) -> String {
    let tls = TIMELINES.lock().unwrap();
    match tls.get(handle as usize) {
        Some(Some(tl)) => {
            serde_json::to_string(&state_json(tl, t_ms)).unwrap_or_else(|_| "null".into())
        }
        _ => "null".into(),
    }
}

/// Total animation duration in ms (drives the player clock range).
#[cfg(target_arch = "wasm32")]
#[wasm_bindgen]
pub fn tl_duration(handle: u32) -> f64 {
    TIMELINES
        .lock()
        .unwrap()
        .get(handle as usize)
        .and_then(|slot| slot.as_ref())
        .map(|tl| tl.duration_ms)
        .unwrap_or(0.0)
}
