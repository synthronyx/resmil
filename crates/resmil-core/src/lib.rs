//! # resmil-core
//!
//! SMIL timeline evaluation for SVG-to-video and live preview.
//! Parse once (`SmilTimeline::parse`), evaluate per frame (`get_state(t)` —
//! pure function of time, no I/O, no clock). WASM-safe by construction.

pub mod animation;
pub mod attributes;
pub mod css_animation;
pub mod easing;
pub mod error;
pub mod handlers;
pub mod interpolate;
pub mod parser;
pub mod schema;
pub mod timeline;
pub mod transition;
pub mod utils;

// Re-export key items for convenience
pub use error::{ResmilError, Result};
pub use parser::{extract_primitives, extract_primitives_with_stats};
pub use schema::Primitive;
pub use timeline::SmilTimeline;

// Re-export usvg for convenience so users use the same version
pub use usvg;
