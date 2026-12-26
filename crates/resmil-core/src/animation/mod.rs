//! SMIL condition/time types used by the live resolver (syncbase and
//! multi-begin parsing). The Blink-ported element/container/sandwich
//! evaluator that used to live here was dead code (never wired into
//! the live path) and was removed; `condition` and `time` remain
//! because the live resolver's condition lists are typed with them.

pub mod condition;
pub mod time;
