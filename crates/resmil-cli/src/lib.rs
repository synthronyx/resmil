//! # resmil (server renderer)
//!
//! CLI + Skia rasterizer. Timeline evaluation lives in `resmil-core`
//! (shared verbatim with the WASM live-preview core — preview/render
//! parity is structural, not promised).

pub mod scene;
pub mod skia_renderer;
pub mod xml_mutator;

// Re-export the evaluator so existing `resmil::…` paths keep working.
pub use resmil_core::{
    animation, attributes, css_animation, easing, error, handlers, interpolate, parser, schema,
    timeline, transition, utils, usvg, ResmilError, Result, SmilTimeline,
};
