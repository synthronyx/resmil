//! CSS Animations subset: `@keyframes` + `animation` shorthand/longhands
//! from `<style>` rules and inline `style` attributes, compiled down to the
//! same Primitive model as SMIL so timeline/render paths are shared.
//!
//! Supported: simple selectors (tag/.class/#id compounds), keyframes with
//! from/to/% selectors, linear/ease*/cubic-bezier()/steps() timing,
//! iteration-count (incl. infinite), direction (normal/reverse/alternate/
//! alternate-reverse), fill-mode forwards (backwards approximated as none),
//! properties: opacity, fill/stroke/color, stroke-width, letter-spacing,
//! font-size, stop-color/opacity, flood-*, visibility/display, and
//! single-function transforms (translate/scale/rotate/skewX/skewY).
//! Unsupported (skipped): combinator selectors, multi-animation cascade
//! subtleties beyond list zipping, per-property endpoint synthesis beyond
//! presentation attributes + defaults, matrix() transforms.

use crate::schema::{
    EasingType, GenericColorParams, GenericNumberParams, GenericStringParams, JumpTerm,
    PanParams, Primitive, RotateParams, ScaleParams, SkewParams, SmilAttributes,
};
use roxmltree::{Document, Node};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum TimingSpec {
    Linear,
    Cubic(f64, f64, f64, f64),
    Steps { count: u32, jump: JumpTerm },
}

impl TimingSpec {
    fn invert(&self) -> TimingSpec {
        match self {
            TimingSpec::Linear => TimingSpec::Linear,
            TimingSpec::Cubic(a, b, c, d) => TimingSpec::Cubic(1.0 - c, 1.0 - d, 1.0 - a, 1.0 - b),
            TimingSpec::Steps { count, jump } => TimingSpec::Steps {
                count: *count,
                // Time-reversing a steps() function swaps the start/end
                // jumps; jump-none/jump-both are self-inverse.
                jump: match jump {
                    JumpTerm::JumpStart => JumpTerm::JumpEnd,
                    JumpTerm::JumpEnd => JumpTerm::JumpStart,
                    other => *other,
                },
            },
        }
    }
    /// Evaluate a *unit* easing at progress `p` (0..=1). Used by CSS
    /// transitions, which have no keyframe list.
    pub(crate) fn eval(&self, p: f64) -> f64 {
        let p = p.clamp(0.0, 1.0);
        match self {
            TimingSpec::Linear => p,
            TimingSpec::Cubic(a, b, c, d) => crate::interpolate::cubic_bezier(p, *a, *b, *c, *d),
            TimingSpec::Steps { count, jump } => {
                let n = (*count).max(1) as f64;
                let raw = (p * n).floor();
                let v = match jump {
                    JumpTerm::JumpStart => (raw + 1.0) / n,
                    JumpTerm::JumpNone => raw / (n - 1.0).max(1.0),
                    JumpTerm::JumpBoth => (raw + 1.0) / (n + 1.0),
                    JumpTerm::JumpEnd => raw / n,
                };
                v.clamp(0.0, 1.0)
            }
        }
    }

    fn bezier(&self) -> [f64; 4] {
        match self {
            TimingSpec::Linear => [0.0, 0.0, 1.0, 1.0],
            TimingSpec::Cubic(a, b, c, d) => [*a, *b, *c, *d],
            TimingSpec::Steps { .. } => [0.0, 0.0, 1.0, 1.0],
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Direction {
    Normal,
    Reverse,
    Alternate,
    AlternateReverse,
}

#[derive(Debug, Clone)]
struct AnimSpec {
    name: String,
    duration_ms: f64,
    delay_ms: f64,
    timing: TimingSpec,
    iteration: Option<f64>, // None = 1, Some(inf) = infinite
    direction: Direction,
    fill_forwards: bool,
}

#[derive(Debug, Clone)]
struct Seg {
    t0: f64,
    t1: f64,
    v0: String,
    v1: String,
    timing: TimingSpec,
}

fn strip_comments(css: &str) -> String {
    let mut out = String::with_capacity(css.len());
    let mut chars = css.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '/' && chars.peek() == Some(&'*') {
            chars.next();
            let mut prev = '\0';
            for c2 in chars.by_ref() {
                if prev == '*' && c2 == '/' {
                    break;
                }
                prev = c2;
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Split on commas that are not inside parentheses.
pub(crate) fn split_top_commas(s: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut depth = 0i32;
    let mut cur = String::new();
    for c in s.chars() {
        match c {
            '(' | '[' => depth += 1,
            ')' | ']' => depth -= 1,
            ',' if depth == 0 => {
                parts.push(cur.trim().to_string());
                cur = String::new();
                continue;
            }
            _ => {}
        }
        cur.push(c);
    }
    if !cur.trim().is_empty() || !parts.is_empty() {
        parts.push(cur.trim().to_string());
    }
    parts
}

/// Split on whitespace that is not inside parentheses.
pub(crate) fn split_ws_parens(s: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut depth = 0i32;
    let mut cur = String::new();
    for c in s.chars() {
        match c {
            '(' | '[' => {
                depth += 1;
                cur.push(c);
            }
            ')' | ']' => {
                depth -= 1;
                cur.push(c);
            }
            c if c.is_whitespace() && depth == 0 => {
                if !cur.is_empty() {
                    parts.push(cur.clone());
                    cur.clear();
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        parts.push(cur);
    }
    parts
}

pub(crate) fn parse_decls(body: &str) -> Vec<(String, String)> {
    body.split(';')
        .filter_map(|decl| {
            let (name, value) = decl.split_once(':')?;
            let name = name.trim().to_ascii_lowercase();
            let mut value = value.trim();
            // Strip the CSS `!important` flag for value parsing; cascade
            // ordering in generated SVG already lists overrides after the
            // declarations they replace.
            if let Some(pos) = value.rfind('!') {
                if value[pos + 1..].trim().eq_ignore_ascii_case("important") {
                    value = value[..pos].trim();
                }
            }
            let value = value.to_string();
            if name.is_empty() || value.is_empty() {
                None
            } else {
                Some((name, value))
            }
        })
        .collect()
}

fn matching_brace(chars: &[char], open_idx: usize) -> Option<usize> {
    let mut depth = 0i32;
    for (i, c) in chars.iter().enumerate().skip(open_idx) {
        match c {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

type Keyframes = HashMap<String, Vec<(f64, Vec<(String, String)>)>>;
pub(crate) type CssRules = Vec<(String, Vec<(String, String)>)>;

pub(crate) fn parse_stylesheet(css: &str) -> (Keyframes, CssRules) {
    let css = strip_comments(css);
    let chars: Vec<char> = css.chars().collect();
    let mut keyframes: Keyframes = HashMap::new();
    let mut rules: CssRules = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        // find next '{'
        let Some(open) = (i..chars.len()).find(|&j| chars[j] == '{') else {
            break;
        };
        let prelude: String = chars[i..open].iter().collect::<String>().trim().to_string();
        let Some(close) = matching_brace(&chars, open) else {
            break;
        };
        let body: String = chars[open + 1..close].iter().collect();
        if let Some(name) = prelude
            .strip_prefix("@keyframes")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        {
            // parse inner blocks: selectors { decls }
            let inner: Vec<char> = body.chars().collect();
            let mut j = 0;
            let mut blocks = Vec::new();
            while j < inner.len() {
                let Some(bopen) = (j..inner.len()).find(|&k| inner[k] == '{') else {
                    break;
                };
                let sel: String = inner[j..bopen].iter().collect::<String>().trim().to_string();
                let Some(bclose) = matching_brace(&inner, bopen) else {
                    break;
                };
                let bdecls: String = inner[bopen + 1..bclose].iter().collect();
                for one in sel.split(',') {
                    let pct = match one.trim().to_ascii_lowercase().as_str() {
                        "from" => Some(0.0),
                        "to" => Some(1.0),
                        other => other.strip_suffix('%').and_then(|n| {
                            n.trim().parse::<f64>().ok().map(|v| v / 100.0)
                        }),
                    };
                    if let Some(pct) = pct {
                        blocks.push((pct, parse_decls(&bdecls)));
                    }
                }
                j = bclose + 1;
            }
            keyframes.insert(name, blocks);
        } else if !prelude.starts_with('@') && !prelude.is_empty() {
            rules.push((prelude, parse_decls(&body)));
        }
        i = close + 1;
    }
    (keyframes, rules)
}

fn parse_time_ms(v: &str) -> Option<f64> {
    let v = v.trim();
    if let Some(ms) = v.strip_suffix("ms") {
        ms.trim().parse::<f64>().ok()
    } else if let Some(s) = v.strip_suffix('s') {
        s.trim().parse::<f64>().ok().map(|x| x * 1000.0)
    } else {
        None
    }
}

pub(crate) fn parse_timing(v: &str) -> TimingSpec {
    let l = v.trim().to_ascii_lowercase();
    match l.as_str() {
        "linear" => TimingSpec::Linear,
        "ease" => TimingSpec::Cubic(0.25, 0.1, 0.25, 1.0),
        "ease-in" => TimingSpec::Cubic(0.42, 0.0, 1.0, 1.0),
        "ease-out" => TimingSpec::Cubic(0.0, 0.0, 0.58, 1.0),
        "ease-in-out" => TimingSpec::Cubic(0.42, 0.0, 0.58, 1.0),
        "step-start" => TimingSpec::Steps {
            count: 1,
            jump: JumpTerm::JumpStart,
        },
        "step-end" => TimingSpec::Steps {
            count: 1,
            jump: JumpTerm::JumpEnd,
        },
        other => {
            if other.starts_with("steps(") {
                let inner = other.trim_start_matches("steps(").trim_end_matches(')');
                let mut parts = inner.split(',');
                let count = parts
                    .next()
                    .and_then(|p| p.trim().parse::<u32>().ok())
                    .filter(|n| *n >= 1)
                    .unwrap_or(1);
                let mut jump = match parts.next().map(|p| p.trim()) {
                    Some("jump-start" | "start") => JumpTerm::JumpStart,
                    Some("jump-none") => JumpTerm::JumpNone,
                    Some("jump-both") => JumpTerm::JumpBoth,
                    _ => JumpTerm::JumpEnd,
                };
                if jump == JumpTerm::JumpNone && count < 2 {
                    jump = JumpTerm::JumpEnd;
                }
                TimingSpec::Steps { count, jump }
            } else if other.starts_with("cubic-bezier(") {
                let inner = other.trim_start_matches("cubic-bezier(").trim_end_matches(')');
                let nums: Vec<f64> = split_top_commas(inner)
                    .iter()
                    .map(|p| p.trim().parse::<f64>().unwrap_or(0.0))
                    .collect();
                if nums.len() == 4 && (0.0..=1.0).contains(&nums[0]) && (0.0..=1.0).contains(&nums[2])
                {
                    TimingSpec::Cubic(nums[0], nums[1], nums[2], nums[3])
                } else {
                    TimingSpec::Linear
                }
            } else {
                TimingSpec::Linear
            }
        }
    }
}

fn is_time_token(t: &str) -> bool {
    parse_time_ms(t).is_some()
        && (t.ends_with('s') || t.ends_with("ms"))
        && t.chars().next().is_some_and(|c| c.is_ascii_digit() || c == '.' || c == '-')
}

fn specs_from_decls(decls: &[(String, String)]) -> Vec<AnimSpec> {
    let get = |name: &str| -> Option<String> {
        decls.iter().rev().find(|(n, _)| n == name).map(|(_, v)| v.clone())
    };
    let mut specs = Vec::new();
    let pick = |i: usize, lists_len: usize| i % lists_len.max(1);

    if let Some(shorthand) = get("animation") {
        for part in split_top_commas(&shorthand) {
            let mut spec = AnimSpec {
                name: String::new(),
                duration_ms: 0.0,
                delay_ms: 0.0,
                timing: TimingSpec::Linear,
                iteration: None,
                direction: Direction::Normal,
                fill_forwards: false,
            };
            let mut time_seen = 0;
            for token in split_ws_parens(&part) {
                let lower = token.to_ascii_lowercase();
                if is_time_token(&lower) {
                    let ms = parse_time_ms(&lower).unwrap_or(0.0);
                    if time_seen == 0 {
                        spec.duration_ms = ms;
                    } else if time_seen == 1 {
                        spec.delay_ms = ms;
                    }
                    time_seen += 1;
                } else if matches!(lower.as_str(), "linear" | "ease" | "ease-in" | "ease-out" | "ease-in-out" | "step-start" | "step-end")
                    || lower.starts_with("cubic-bezier(")
                    || lower.starts_with("steps(")
                {
                    spec.timing = parse_timing(&lower);
                } else if lower == "infinite" {
                    spec.iteration = Some(f64::INFINITY);
                } else if let Ok(n) = lower.parse::<f64>() {
                    spec.iteration = Some(n);
                } else if lower == "reverse" {
                    spec.direction = Direction::Reverse;
                } else if lower == "alternate" {
                    spec.direction = Direction::Alternate;
                } else if lower == "alternate-reverse" {
                    spec.direction = Direction::AlternateReverse;
                } else if matches!(lower.as_str(), "forwards" | "both") {
                    spec.fill_forwards = true;
                } else if matches!(lower.as_str(), "none" | "backwards") {
                    // fill backwards approximated as none (documented)
                } else if spec.name.is_empty() {
                    spec.name = token;
                }
            }
            if !spec.name.is_empty() && spec.duration_ms > 0.0 {
                specs.push(spec);
            }
        }
        // Longhands that appear after the shorthand override its fields
        // (e.g. a scoped `animation-delay: -2.75s !important` rule after a
        // tile's `animation: … 5s linear infinite` shorthand).
        let shorthand_idx = decls.iter().rposition(|(n, _)| n == "animation").unwrap_or(0);
        let longhand_after = |name: &str| -> Option<String> {
            decls[shorthand_idx + 1..]
                .iter()
                .rfind(|(key, _)| key == name)
                .map(|(_, value)| value.clone())
        };
        let time_list = |v: &str| -> Vec<f64> {
            split_top_commas(v)
                .iter()
                .map(|t| parse_time_ms(t.trim()).unwrap_or(0.0))
                .collect()
        };
        let durations_after = longhand_after("animation-duration").map(|v| time_list(&v));
        let delays_after = longhand_after("animation-delay").map(|v| time_list(&v));
        let timings_after = longhand_after("animation-timing-function")
            .map(|v| split_top_commas(&v).iter().map(|t| parse_timing(t)).collect::<Vec<_>>());
        let iterations_after = longhand_after("animation-iteration-count").map(|v| {
            split_top_commas(&v)
                .iter()
                .map(|t| {
                    if t.trim() == "infinite" {
                        Some(f64::INFINITY)
                    } else {
                        t.trim().parse::<f64>().ok()
                    }
                })
                .collect::<Vec<_>>()
        });
        let directions_after = longhand_after("animation-direction").map(|v| {
            split_top_commas(&v)
                .iter()
                .map(|t| match t.trim() {
                    "reverse" => Direction::Reverse,
                    "alternate" => Direction::Alternate,
                    "alternate-reverse" => Direction::AlternateReverse,
                    _ => Direction::Normal,
                })
                .collect::<Vec<_>>()
        });
        let fills_after = longhand_after("animation-fill-mode").map(|v| {
            split_top_commas(&v)
                .iter()
                .map(|t| matches!(t.trim(), "forwards" | "both"))
                .collect::<Vec<_>>()
        });
        let names_after = longhand_after("animation-name")
            .map(|v| split_top_commas(&v))
            .filter(|v| !(v.is_empty() || v.len() == 1 && v[0] == "none"));
        for (idx, spec) in specs.iter_mut().enumerate() {
            if let Some(d) = &durations_after {
                spec.duration_ms = d[pick(idx, d.len())];
            }
            if let Some(d) = &delays_after {
                spec.delay_ms = d[pick(idx, d.len())];
            }
            if let Some(t) = &timings_after {
                spec.timing = t[pick(idx, t.len())].clone();
            }
            if let Some(it) = &iterations_after {
                spec.iteration = it[pick(idx, it.len())];
            }
            if let Some(d) = &directions_after {
                spec.direction = d[pick(idx, d.len())].clone();
            }
            if let Some(f) = &fills_after {
                spec.fill_forwards = f[pick(idx, f.len())];
            }
            if let Some(n) = &names_after {
                spec.name = n[pick(idx, n.len())].trim().to_string();
            }
        }
        specs.retain(|spec| !spec.name.is_empty() && spec.duration_ms > 0.0);
        return specs;
    }

    // Longhands (lists zip-cycled).
    let names = get("animation-name")
        .map(|v| split_top_commas(&v))
        .unwrap_or_default();
    if names.is_empty() {
        return specs;
    }
    let durations: Vec<f64> = get("animation-duration")
        .map(|v| split_top_commas(&v).iter().map(|t| parse_time_ms(t).unwrap_or(0.0)).collect())
        .unwrap_or_else(|| vec![0.0]);
    let delays: Vec<f64> = get("animation-delay")
        .map(|v| split_top_commas(&v).iter().map(|t| parse_time_ms(t).unwrap_or(0.0)).collect())
        .unwrap_or_else(|| vec![0.0]);
    let timings: Vec<TimingSpec> = get("animation-timing-function")
        .map(|v| split_top_commas(&v).iter().map(|t| parse_timing(t)).collect())
        .unwrap_or_else(|| vec![TimingSpec::Linear]);
    let iterations: Vec<Option<f64>> = get("animation-iteration-count")
        .map(|v| {
            split_top_commas(&v)
                .iter()
                .map(|t| {
                    if t.trim() == "infinite" {
                        Some(f64::INFINITY)
                    } else {
                        t.trim().parse::<f64>().ok()
                    }
                })
                .collect()
        })
        .unwrap_or_else(|| vec![None]);
    let directions: Vec<Direction> = get("animation-direction")
        .map(|v| {
            split_top_commas(&v)
                .iter()
                .map(|t| match t.trim() {
                    "reverse" => Direction::Reverse,
                    "alternate" => Direction::Alternate,
                    "alternate-reverse" => Direction::AlternateReverse,
                    _ => Direction::Normal,
                })
                .collect()
        })
        .unwrap_or_else(|| vec![Direction::Normal]);
    let fills: Vec<bool> = get("animation-fill-mode")
        .map(|v| {
            split_top_commas(&v)
                .iter()
                .map(|t| matches!(t.trim(), "forwards" | "both"))
                .collect()
        })
        .unwrap_or_else(|| vec![false]);
    for (idx, name) in names.iter().enumerate() {
        let name = name.trim().to_string();
        if name.is_empty() || name == "none" {
            continue;
        }
        let duration_ms = durations[pick(idx, durations.len())];
        if duration_ms <= 0.0 {
            continue;
        }
        specs.push(AnimSpec {
            name,
            duration_ms,
            delay_ms: delays[pick(idx, delays.len())],
            timing: timings[pick(idx, timings.len())].clone(),
            iteration: iterations[pick(idx, iterations.len())],
            direction: directions[pick(idx, directions.len())].clone(),
            fill_forwards: fills[pick(idx, fills.len())],
        });
    }
    specs
}

/// CSS selector match for the subset used by generated SVG animations:
/// compound selectors (`tag`, `*`, `.class`, `#id`, `[attr]`), descendant
/// and child combinators, and `:is()` / `:where()` / `:not()`.
pub(crate) fn selector_matches(selector: &str, elem: Node) -> bool {
    split_top_commas(selector)
        .iter()
        .any(|alt| complex_matches(alt.trim(), elem))
}

#[derive(Clone, Copy)]
enum Combinator {
    Descendant,
    Child,
}

fn complex_matches(selector: &str, elem: Node) -> bool {
    let chars: Vec<char> = selector.chars().collect();
    let mut tokens: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut depth = 0i32;
    let mut quote: Option<char> = None;
    for &c in &chars {
        if let Some(q) = quote {
            cur.push(c);
            if c == q {
                quote = None;
            }
            continue;
        }
        match c {
            '\'' | '"' => {
                quote = Some(c);
                cur.push(c);
            }
            '(' | '[' => {
                depth += 1;
                cur.push(c);
            }
            ')' | ']' => {
                depth -= 1;
                if depth < 0 {
                    return false;
                }
                cur.push(c);
            }
            c if depth == 0 && c.is_whitespace() => {
                if !cur.is_empty() {
                    tokens.push(std::mem::take(&mut cur));
                }
            }
            '>' if depth == 0 => {
                if !cur.is_empty() {
                    tokens.push(std::mem::take(&mut cur));
                }
                tokens.push(">".to_string());
            }
            '+' | '~' if depth == 0 => return false,
            _ => cur.push(c),
        }
    }
    if quote.is_some() || depth != 0 {
        return false;
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    if tokens.is_empty() {
        return false;
    }
    let mut compounds: Vec<String> = Vec::new();
    let mut combinators: Vec<Combinator> = Vec::new();
    let mut pending_child = false;
    for token in tokens {
        if token == ">" {
            if compounds.is_empty() || pending_child {
                return false;
            }
            pending_child = true;
        } else {
            if !compounds.is_empty() {
                combinators.push(if pending_child {
                    Combinator::Child
                } else {
                    Combinator::Descendant
                });
            } else if pending_child {
                return false;
            }
            compounds.push(token);
            pending_child = false;
        }
    }
    if pending_child || compounds.is_empty() {
        return false;
    }
    match_complex_from(&compounds, &combinators, compounds.len() - 1, elem)
}

fn match_complex_from(
    compounds: &[String],
    combinators: &[Combinator],
    idx: usize,
    elem: Node,
) -> bool {
    if !compound_matches(&compounds[idx], elem) {
        return false;
    }
    if idx == 0 {
        return true;
    }
    match combinators[idx - 1] {
        Combinator::Child => elem.parent_element().is_some_and(|parent| {
            match_complex_from(compounds, combinators, idx - 1, parent)
        }),
        Combinator::Descendant => elem
            .ancestors()
            .skip(1)
            .filter(|n| n.is_element())
            .any(|ancestor| match_complex_from(compounds, combinators, idx - 1, ancestor)),
    }
}

fn read_css_ident(chars: &[char], i: &mut usize) -> Option<String> {
    let mut out = String::new();
    while *i < chars.len() {
        let c = chars[*i];
        if c == '\\' && *i + 1 < chars.len() {
            out.push(chars[*i + 1]);
            *i += 2;
            continue;
        }
        if c.is_alphanumeric() || c == '_' || c == '-' || !c.is_ascii() {
            out.push(c);
            *i += 1;
        } else {
            break;
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

fn find_matching_paren(chars: &[char], open: usize) -> Option<usize> {
    let mut depth = 0i32;
    let mut quote: Option<char> = None;
    for (j, &c) in chars.iter().enumerate().skip(open) {
        if let Some(q) = quote {
            if c == q {
                quote = None;
            }
            continue;
        }
        match c {
            '\'' | '"' => quote = Some(c),
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(j);
                }
            }
            _ => {}
        }
    }
    None
}

fn attribute_matches(inner: &str, elem: Node) -> bool {
    let inner = inner.trim();
    let ops = ["~=", "|=", "^=", "$=", "*=", "="];
    let mut found: Option<(usize, &str)> = None;
    for op in ops {
        if let Some(idx) = inner.find(op) {
            if found.is_none_or(|(best, _)| idx < best) {
                found = Some((idx, op));
            }
        }
    }
    let Some((idx, op)) = found else {
        let name = inner.trim();
        return elem.attributes().iter().any(|a| a.name() == name);
    };
    let name = inner[..idx].trim();
    let expected = inner[idx + op.len()..]
        .trim()
        .trim_matches(|c| c == '\'' || c == '"');
    let Some(attr) = elem.attributes().iter().find(|a| a.name() == name) else {
        return false;
    };
    let value = attr.value();
    match op {
        "=" => value == expected,
        "~=" => value.split_whitespace().any(|v| v == expected),
        "|=" => value == expected || value.starts_with(&format!("{expected}-")),
        "^=" => value.starts_with(expected),
        "$=" => value.ends_with(expected),
        "*=" => value.contains(expected),
        _ => false,
    }
}

fn compound_matches(alt: &str, elem: Node) -> bool {
    let chars: Vec<char> = alt.trim().chars().collect();
    if chars.is_empty() {
        return false;
    }
    let classes: HashSet<&str> = elem
        .attribute("class")
        .map(|c| c.split_whitespace().collect())
        .unwrap_or_default();
    let mut i = 0usize;
    match chars[0] {
        '*' => i = 1,
        '.' | '#' | ':' | '[' => {}
        _ => {
            let Some(tag) = read_css_ident(&chars, &mut i) else {
                return false;
            };
            if !elem.tag_name().name().eq_ignore_ascii_case(&tag) {
                return false;
            }
        }
    }
    while i < chars.len() {
        match chars[i] {
            '.' => {
                i += 1;
                let Some(name) = read_css_ident(&chars, &mut i) else {
                    return false;
                };
                if !classes.contains(name.as_str()) {
                    return false;
                }
            }
            '#' => {
                i += 1;
                let Some(name) = read_css_ident(&chars, &mut i) else {
                    return false;
                };
                if elem.attribute("id") != Some(name.as_str()) {
                    return false;
                }
            }
            '[' => {
                let Some(end) = chars[i + 1..].iter().position(|&c| c == ']') else {
                    return false;
                };
                let inner: String = chars[i + 1..i + 1 + end].iter().collect();
                if !attribute_matches(&inner, elem) {
                    return false;
                }
                i += end + 2;
            }
            ':' => {
                if chars.get(i + 1) == Some(&':') {
                    return false;
                }
                i += 1;
                let Some(name) = read_css_ident(&chars, &mut i) else {
                    return false;
                };
                if chars.get(i) != Some(&'(') {
                    return false;
                }
                let Some(close) = find_matching_paren(&chars, i) else {
                    return false;
                };
                let inner: String = chars[i + 1..close].iter().collect();
                let matched = match name.to_ascii_lowercase().as_str() {
                    "is" | "where" | "matches" | "any" => split_top_commas(&inner)
                        .iter()
                        .any(|s| selector_matches(s, elem)),
                    "not" => !split_top_commas(&inner)
                        .iter()
                        .any(|s| selector_matches(s, elem)),
                    _ => false,
                };
                if !matched {
                    return false;
                }
                i = close + 1;
            }
            _ => return false,
        }
    }
    true
}

fn underlying_value(elem: Node, prop: &str) -> Option<String> {
    if let Some(style) = elem.attribute("style") {
        for (n, v) in parse_decls(style) {
            if n == prop {
                return Some(v);
            }
        }
    }
    elem.attribute(prop).map(|s| s.to_string())
}

fn default_underlying(prop: &str) -> Option<&'static str> {
    match prop {
        "opacity" | "fill-opacity" | "stroke-opacity" | "stop-opacity" | "flood-opacity" => {
            Some("1")
        }
        "stroke-width" => Some("1"),
        "letter-spacing" | "word-spacing" => Some("0"),
        "fill" => Some("black"),
        _ => None,
    }
}

fn parse_num(v: &str) -> Option<f64> {
    v.trim().trim_end_matches("px").parse::<f64>().ok()
}

/// Apply direction to a segment list; returns (segments, cycle_repeat).
fn apply_direction(
    segments: Vec<Seg>,
    direction: &Direction,
    iteration: Option<f64>,
) -> (Vec<Seg>, Option<f64>) {
    let reversed = |segs: &[Seg]| -> Vec<Seg> {
        segs.iter()
            .rev()
            .map(|s| Seg {
                t0: 1.0 - s.t1,
                t1: 1.0 - s.t0,
                v0: s.v1.clone(),
                v1: s.v0.clone(),
                timing: s.timing.invert(),
            })
            .collect()
    };
    match direction {
        Direction::Normal => (segments, iteration),
        Direction::Reverse => (reversed(&segments), iteration),
        Direction::Alternate => {
            let mut both = segments.clone();
            for s in reversed(&segments) {
                both.push(Seg {
                    t0: s.t0 + 1.0,
                    t1: s.t1 + 1.0,
                    ..s
                });
            }
            let n = iteration.unwrap_or(1.0);
            let rep = if n.is_infinite() { Some(n) } else { Some(n / 2.0) };
            (both, rep)
        }
        Direction::AlternateReverse => {
            let mut both = reversed(&segments);
            for s in &segments {
                both.push(Seg {
                    t0: s.t0 + 1.0,
                    t1: s.t1 + 1.0,
                    ..s.clone()
                });
            }
            let n = iteration.unwrap_or(1.0);
            let rep = if n.is_infinite() { Some(n) } else { Some(n / 2.0) };
            (both, rep)
        }
    }
}

fn smil_for(
    spec: &AnimSpec,
    anim_name: &str,
    prop: &str,
    key_times: &[f64],
    easing: &EasingType,
    repeat_override: Option<f64>,
) -> SmilAttributes {
    SmilAttributes {
        id: format!("css:{anim_name}:{prop}"),
        attribute_name: prop.to_string(),
        begin: spec.delay_ms,
        dur: spec.duration_ms,
        repeat_count: repeat_override.or(spec.iteration),
        fill: if spec.fill_forwards {
            "freeze".to_string()
        } else {
            "remove".to_string()
        },
        calc_mode: match easing {
            EasingType::Spline { .. } => "spline".to_string(),
            EasingType::Discrete => "discrete".to_string(),
            _ => "linear".to_string(),
        },
        key_times: Some(key_times.to_vec()),
        ..Default::default()
    }
}

fn easing_for(segments: &[Seg], global: &TimingSpec, key_times: &[f64]) -> EasingType {
    if segments.is_empty() {
        return EasingType::Linear;
    }
    let any_steps = segments
        .iter()
        .any(|s| matches!(s.timing, TimingSpec::Steps { .. }));
    if any_steps {
        // Uniform steps() across all segments compiles to a true
        // stepped easing. Mixed per-segment timings involving steps()
        // keep the legacy SMIL-discrete approximation (documented
        // limitation; steps() in keyframes is rare).
        let uniform_steps = segments.first().and_then(|first| match &first.timing {
            TimingSpec::Steps { count, jump } => Some((*count, *jump)),
            _ => None,
        });
        if let Some((count, jump)) = uniform_steps {
            if segments
                .iter()
                .all(|s| s.timing == TimingSpec::Steps { count, jump })
            {
                return EasingType::Steps {
                    key_times: key_times.to_vec(),
                    steps: vec![(count, jump); segments.len()],
                };
            }
        }
        return EasingType::Discrete;
    }
    let all_same = segments.iter().all(|s| &s.timing == global);
    if all_same {
        return match global {
            TimingSpec::Linear => EasingType::Linear,
            TimingSpec::Cubic(a, b, c, d) => EasingType::Spline {
                key_times: key_times.to_vec(),
                key_splines: vec![vec![*a, *b, *c, *d]; segments.len()],
            },
            TimingSpec::Steps { .. } => EasingType::Discrete,
        };
    }
    EasingType::Spline {
        key_times: key_times.to_vec(),
        key_splines: segments.iter().map(|s| s.timing.bezier().to_vec()).collect(),
    }
}

fn build_primitives_for_property(
    elem: Node,
    target_id: &str,
    spec: &AnimSpec,
    blocks: &[(f64, Vec<(String, String)>)],
    prop: &str,
    out: &mut Vec<Primitive>,
) {
    // Collect (pct, value, timing_at_block) for this property.
    let mut points: Vec<(f64, String, TimingSpec)> = Vec::new();
    for (pct, decls) in blocks {
        let block_timing = decls
            .iter()
            .find(|(n, _)| n == "animation-timing-function")
            .map(|(_, v)| parse_timing(v))
            .unwrap_or_else(|| spec.timing.clone());
        if let Some((_, v)) = decls.iter().rev().find(|(n, _)| n == prop) {
            // later block at same pct wins
            if let Some(existing) = points.iter_mut().find(|(p, _, _)| (*p - *pct).abs() < f64::EPSILON)
            {
                existing.1 = v.clone();
                existing.2 = block_timing;
            } else {
                points.push((*pct, v.clone(), block_timing));
            }
        }
    }
    if points.is_empty() {
        return;
    }
    points.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());

    // Synthesize missing endpoints from the underlying value.
    let need_start = points.first().is_some_and(|p| p.0 > 0.0);
    let need_end = points.last().is_some_and(|p| p.0 < 1.0);
    if need_start || need_end {
        let underlying = underlying_value(elem, prop).or_else(|| default_underlying(prop).map(|s| s.to_string()));
        let Some(underlying) = underlying else { return };
        if need_start {
            points.insert(0, (0.0, underlying.clone(), spec.timing.clone()));
        }
        if need_end {
            points.push((1.0, underlying, spec.timing.clone()));
        }
    }
    if points.len() < 2 {
        return;
    }

    let mut segments: Vec<Seg> = points
        .windows(2)
        .map(|w| Seg {
            t0: w[0].0,
            t1: w[1].0,
            v0: w[0].1.clone(),
            v1: w[1].1.clone(),
            timing: w[0].2.clone(),
        })
        .collect();
    let (repeat_override, total_span) = match spec.direction {
        Direction::Alternate | Direction::AlternateReverse => {
            let (segs, rep) = apply_direction(std::mem::take(&mut segments), &spec.direction, spec.iteration);
            segments = segs;
            (rep, 2.0)
        }
        _ => (None, 1.0),
    };
    if matches!(spec.direction, Direction::Reverse) {
        let (segs, _) = apply_direction(std::mem::take(&mut segments), &Direction::Reverse, spec.iteration);
        segments = segs;
    }

    // Flatten segment endpoints into value/time lists (dedupe junctions).
    let mut key_times: Vec<f64> = Vec::new();
    let mut values_str: Vec<String> = Vec::new();
    for (i, seg) in segments.iter().enumerate() {
        if i == 0 {
            key_times.push(seg.t0 / total_span);
            values_str.push(seg.v0.clone());
        }
        key_times.push(seg.t1 / total_span);
        values_str.push(seg.v1.clone());
    }
    if let Some(last) = key_times.last_mut() {
        *last = 1.0;
    }
    let easing = easing_for(&segments, &spec.timing, &key_times);
    let smil = smil_for(spec, &spec.name, prop, &key_times, &easing, repeat_override);

    let dur_scale = total_span;
    let smil = {
        let mut s = smil;
        s.dur = spec.duration_ms * dur_scale;
        s
    };

    match prop {
        "opacity" | "fill-opacity" | "stroke-opacity" => {
            let values: Option<Vec<f64>> = values_str.iter().map(|v| parse_num(v)).collect();
            if let Some(values) = values {
                out.push(Primitive::Opacity(crate::schema::OpacityParams {
                    target_id: target_id.to_string(),
                    attribute_name: prop.to_string(),
                    values,
                    key_times,
                    easing,
                    smil: Box::new(smil),
                }));
            }
        }
        "fill" | "stroke" | "color" => {
            let values: Option<Vec<[u8; 3]>> = values_str
                .iter()
                .map(|v| crate::utils::parse_color(v))
                .collect();
            if let Some(values) = values {
                out.push(Primitive::Color(crate::schema::ColorParams {
                    target_id: target_id.to_string(),
                    attribute_name: prop.to_string(),
                    values,
                    key_times,
                    easing,
                    smil: Box::new(smil),
                }));
            }
        }
        "transform" => {
            build_transform_primitive(target_id, spec, &values_str, key_times, easing, smil, out);
        }
        "visibility" | "display" => {
            out.push(Primitive::GenericString(GenericStringParams {
                target_id: target_id.to_string(),
                attribute_name: prop.to_string(),
                values: values_str,
                key_times,
                easing: EasingType::Discrete,
                smil: Box::new(smil),
            }));
        }
        "stop-color" | "flood-color" | "lighting-color" => {
            let values: Option<Vec<[u8; 3]>> = values_str
                .iter()
                .map(|v| crate::utils::parse_color(v))
                .collect();
            if let Some(values) = values {
                out.push(Primitive::GenericColor(GenericColorParams {
                    target_id: target_id.to_string(),
                    attribute_name: prop.to_string(),
                    values,
                    key_times,
                    easing,
                    smil: Box::new(smil),
                }));
            }
        }
        "d" => {
            let parsed: Option<Vec<String>> = values_str
                .iter()
                .map(|value| crate::utils::parse_css_path_data(value))
                .collect();
            if let Some(values) = parsed {
                let parsed_values = values
                    .iter()
                    .map(|d| crate::utils::parse_svg_path(d).map(kurbo::BezPath::from_vec))
                    .collect::<Result<Vec<_>, _>>()
                    .ok()
                    .map(std::sync::Arc::new);
                // Easing maps authored CSS offsets into uniform value-index
                // space. The morph sampler must not apply the offsets again.
                let key_times = if matches!(easing, EasingType::Discrete) {
                    key_times
                } else {
                    let last = values.len() - 1;
                    (0..=last).map(|index| index as f64 / last as f64).collect()
                };
                out.push(Primitive::Morph(crate::schema::MorphParams {
                    target_id: target_id.to_string(),
                    values,
                    parsed_values,
                    key_times,
                    easing,
                    smil: Box::new(smil),
                }));
            }
        }
        "filter" if elem.has_tag_name("g") => {
            let values: Option<Vec<f64>> = values_str.iter().map(|value| {
                let value = value.trim();
                if value == "none" {
                    return Some(0.0);
                }
                parse_num(value.strip_prefix("blur(")?.strip_suffix(')')?)
                    .filter(|radius| radius.is_finite() && *radius >= 0.0)
            }).collect();
            if let Some(values) = values {
                out.push(Primitive::GenericNumber(GenericNumberParams {
                    target_id: target_id.to_string(),
                    attribute_name: usvg::CSS_BLUR_ATTRIBUTE.to_string(),
                    values,
                    key_times,
                    easing,
                    additive_val: false,
                    accumulate_val: false,
                    smil: Box::new(smil),
                }));
            }
        }
        // numeric generic (stroke-width, letter-spacing, font-size, …)
        _ => {
            let values: Option<Vec<f64>> = values_str.iter().map(|v| parse_num(v)).collect();
            if let Some(values) = values {
                out.push(Primitive::GenericNumber(GenericNumberParams {
                    target_id: target_id.to_string(),
                    attribute_name: prop.to_string(),
                    values,
                    key_times,
                    easing,
                    additive_val: false,
                    accumulate_val: false,
                    smil: Box::new(smil),
                }));
            }
        }
    }
}

/// Parse one CSS `transform` value into an ordered list of functions.
/// Returns `None` for unsupported functions (`matrix`, `perspective`, …)
/// or malformed input. An empty list represents `none`.
fn parse_transform_list(value: &str) -> Option<Vec<(String, Vec<f64>)>> {
    let v = value.trim();
    if v.eq_ignore_ascii_case("none") {
        return Some(Vec::new());
    }
    let mut out = Vec::new();
    let mut rest = v;
    while !rest.trim().is_empty() {
        let rest_trim = rest.trim_start();
        let open = rest_trim.find('(')?;
        let name = rest_trim[..open].trim().to_ascii_lowercase();
        if name.is_empty()
            || !name
                .chars()
                .all(|c| c.is_ascii_alphabetic())
        {
            return None;
        }
        let after_open = &rest_trim[open + 1..];
        let close = after_open.find(')')?;
        let inner = &after_open[..close];
        let tokens: Vec<String> = if inner.contains(',') {
            split_top_commas(inner)
                .into_iter()
                .filter(|p| !p.trim().is_empty())
                .collect()
        } else {
            inner.split_whitespace().map(|s| s.to_string()).collect()
        };
        let args: Vec<f64> = tokens
            .iter()
            .map(|p| parse_css_transform_number(p.trim()))
            .collect::<Option<Vec<f64>>>()?;
        if args.is_empty() {
            return None;
        }
        match name.as_str() {
            "translate" | "translatex" | "translatey" | "scale" | "scalex" | "scaley"
            | "rotate" | "skewx" | "skewy" => {}
            _ => return None,
        }
        out.push((name, args));
        rest = &after_open[close + 1..];
        if !rest.trim().is_empty() && !rest.starts_with(char::is_whitespace) && !rest.starts_with(',') {
            return None;
        }
        if rest.starts_with(',') {
            rest = &rest[1..];
        }
    }
    Some(out)
}

fn parse_css_transform_number(token: &str) -> Option<f64> {
    let t = token.trim();
    if t.is_empty() {
        return None;
    }
    let lower = t.to_ascii_lowercase();
    for (suffix, factor) in [
        ("deg", 1.0),
        ("rad", 180.0 / std::f64::consts::PI),
        ("grad", 0.9),
        ("turn", 360.0),
        ("px", 1.0),
        ("%", 1.0),
    ] {
        if let Some(num) = lower.strip_suffix(suffix) {
            return num.trim().parse::<f64>().ok().map(|n| n * factor);
        }
    }
    lower.parse::<f64>().ok()
}

fn build_transform_primitive(
    target_id: &str,
    _spec: &AnimSpec,
    values_str: &[String],
    key_times: Vec<f64>,
    easing: EasingType,
    smil: SmilAttributes,
    out: &mut Vec<Primitive>,
) {
    // Parse each keyframe into a function list. CSS transform lists with the
    // same function sequence interpolate per-function; emit one Primitive per
    // function position (composed in order by the timeline), with the first
    // replacing the base transform and the rest additive.
    let mut per_key: Vec<Vec<(String, Vec<f64>)>> = Vec::with_capacity(values_str.len());
    for v in values_str {
        let Some(list) = parse_transform_list(v) else { return };
        per_key.push(list);
    }
    // Matrix interpolation between rotate(a) and translate(x,y) rotate(b)
    // reduces to interpolating the translation and rotation separately
    // when the segment doesn't cross the 180-degree decomposition seam.
    let translate_rotate = |list: &[(String, Vec<f64>)]| {
        matches!(list, [translation, rotation] if translation.0 == "translate" && rotation.0 == "rotate")
    };
    let simple_rotate = |list: &[(String, Vec<f64>)]| {
        matches!(list, [rotation] if rotation.0 == "rotate")
    };
    if per_key.iter().any(|list| translate_rotate(list))
        && per_key.iter().all(|list| {
            list.is_empty() || ((translate_rotate(list) || simple_rotate(list))
                && list.last().is_some_and(|rotation| rotation.1[0].abs() < 90.0))
        })
    {
        for list in &mut per_key {
            if simple_rotate(list) {
                list.insert(0, ("translate".to_string(), vec![0.0, 0.0]));
            }
        }
    }
    let Some(seq_list) = per_key.iter().max_by_key(|list| list.len()) else { return };
    let seq: Vec<&str> = seq_list.iter().map(|(n, _)| n.as_str()).collect();
    for list in &per_key {
        if list.iter().zip(&seq).any(|((n, _), s)| n != s) {
            // Mismatched function lists need matrix decomposition in Blink;
            // not supported here (skip rather than emit a wrong path).
            return;
        }
    }

    for (idx, &name) in seq.iter().enumerate() {
        let mut x_values: Vec<(f64, f64)> = Vec::with_capacity(per_key.len());
        let mut angle_values: Vec<f64> = Vec::with_capacity(per_key.len());
        for list in &per_key {
            let identity: Vec<f64> = match name {
                "translate" | "translatex" | "translatey" => vec![0.0, 0.0],
                "scale" | "scalex" | "scaley" => vec![1.0, 1.0],
                _ => vec![0.0],
            };
            // CSS extends shorter lists with the corresponding identity functions.
            let args = list.get(idx).map_or(identity.as_slice(), |(_, args)| args);
            let name_norm = match name {
                "translatex" => "translateX",
                "translatey" => "translateY",
                "scalex" => "scaleX",
                "scaley" => "scaleY",
                "skewx" => "skewX",
                "skewy" => "skewY",
                other => other,
            };
            match name_norm {
                "translate" => {
                    let x = args.first().copied().unwrap_or(0.0);
                    let y = args.get(1).copied().unwrap_or(0.0);
                    x_values.push((x, y));
                }
                "translateX" => x_values.push((args.first().copied().unwrap_or(0.0), 0.0)),
                "translateY" => x_values.push((0.0, args.first().copied().unwrap_or(0.0))),
                "scale" => {
                    let sx = args.first().copied().unwrap_or(1.0);
                    let sy = args.get(1).copied().unwrap_or(sx);
                    x_values.push((sx, sy));
                }
                "scaleX" => x_values.push((args.first().copied().unwrap_or(1.0), 1.0)),
                "scaleY" => x_values.push((1.0, args.first().copied().unwrap_or(1.0))),
                "rotate" | "skewX" | "skewY" => {
                    angle_values.push(args.first().copied().unwrap_or(0.0))
                }
                _ => return,
            }
        }
        let additive_val = idx > 0;
        let kt = key_times.clone();
        let smil_box = Box::new(smil.clone());
        match name {
            "translate" | "translatex" | "translatey" => {
                out.push(Primitive::Pan(PanParams {
                    target_id: target_id.to_string(),
                    values: x_values,
                    key_times: kt,
                    easing: easing.clone(),
                    additive_val,
                    accumulate_val: false,
                    smil: smil_box,
                }));
            }
            "scale" | "scalex" | "scaley" => {
                out.push(Primitive::Scale(ScaleParams {
                    target_id: target_id.to_string(),
                    values: x_values,
                    key_times: kt,
                    easing: easing.clone(),
                    additive_val,
                    accumulate_val: false,
                    from_opacity: None,
                    to_opacity: None,
                    smil: smil_box,
                }));
            }
            "rotate" => {
                out.push(Primitive::Rotate(RotateParams {
                    target_id: target_id.to_string(),
                    values: angle_values,
                    cx: 0.0,
                    cy: 0.0,
                    key_times: kt,
                    easing: easing.clone(),
                    additive_val,
                    accumulate_val: false,
                    smil: smil_box,
                }));
            }
            "skewx" => {
                out.push(Primitive::Skew(SkewParams {
                    target_id: target_id.to_string(),
                    axis: "x".to_string(),
                    values: angle_values,
                    key_times: kt,
                    easing: easing.clone(),
                    additive_val,
                    accumulate_val: false,
                    smil: smil_box,
                }));
            }
            "skewy" => {
                out.push(Primitive::Skew(SkewParams {
                    target_id: target_id.to_string(),
                    axis: "y".to_string(),
                    values: angle_values,
                    key_times: kt,
                    easing: easing.clone(),
                    additive_val,
                    accumulate_val: false,
                    smil: smil_box,
                }));
            }
            _ => {}
        }
    }
}

/// Extract CSS-animation primitives from `<style>` rules + inline styles.
/// Elements without an `id` are skipped (the CLI's prepare pass assigns
/// ids to animation/class targets; core unit tests use explicit ids).
pub fn extract_css_animations(doc: &Document, out: &mut Vec<Primitive>) {
    let mut css_text = String::new();
    for node in doc.descendants() {
        if node.is_element() && node.tag_name().name() == "style" {
            for text_node in node.descendants() {
                if text_node.is_text() {
                    if let Some(t) = text_node.text() {
                        css_text.push_str(t);
                        css_text.push('\n');
                    }
                }
            }
        }
    }
    if css_text.is_empty() {
        return;
    }
    let (keyframes, rules) = parse_stylesheet(&css_text);
    if keyframes.is_empty() {
        return;
    }

    let anim_tags = ["animate", "animateTransform", "animateMotion", "animateColor", "set"];
    for elem in doc.descendants() {
        if !elem.is_element() {
            continue;
        }
        let tag = elem.tag_name().name();
        if tag == "style" || anim_tags.contains(&tag) {
            continue;
        }
        let Some(id) = elem.attribute("id") else {
            continue;
        };
        if id.is_empty() {
            continue;
        }
        // Cascade: matching rules in document order, then inline style.
        let mut decls: Vec<(String, String)> = Vec::new();
        for (selector, rule_decls) in &rules {
            if selector_matches(selector, elem) {
                decls.extend(rule_decls.iter().cloned());
            }
        }
        if let Some(style) = elem.attribute("style") {
            decls.extend(parse_decls(style));
        }
        let specs = specs_from_decls(&decls);
        for spec in &specs {
            let Some(blocks) = keyframes.get(&spec.name) else {
                continue;
            };
            // properties animated by this keyframes rule (in first-seen order)
            let mut props: Vec<String> = Vec::new();
            for (_, bdecls) in blocks {
                for (n, _) in bdecls {
                    if n != "animation-timing-function" && !props.contains(n) {
                        props.push(n.clone());
                    }
                }
            }
            for prop in &props {
                build_primitives_for_property(elem, id, spec, blocks, prop, out);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::timeline::{AttributeValue, SmilTimeline};

    #[test]
    fn scoped_animation_delay_applies_to_anonymous_descendant() {
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg">
          <style>
            .tile { animation: fade 4s linear both }
            .wall > :where(g, svg) :is(.tile, .other)[data-live]:not(.off) {
              animation-delay: -2s !important
            }
            @keyframes fade { from { opacity: 0 } to { opacity: 1 } }
          </style>
          <g class="wall"><g><rect class="tile" data-live="yes"/></g></g>
        </svg>"#;
        let prepared = crate::utils::prepare_svg_for_rendering(svg);
        let timeline = SmilTimeline::parse(&prepared).unwrap();
        let state = timeline.get_state(0.0);
        assert_eq!(state.values.len(), 1);
        let opacity = state.values.values().next().unwrap().get("opacity");
        assert!(matches!(opacity, Some(AttributeValue::Number(value)) if *value == 0.5));
    }

    #[test]
    fn transform_lists_compose_and_pad_missing_scale_with_identity() {
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg">
          <style>
            #tile { animation: move 2s linear }
            @keyframes move {
              from { transform: translate(10px, 20px) scale(3) }
              to { transform: translate(30px, 40px) }
            }
          </style>
          <rect id="tile"/>
        </svg>"#;
        let timeline = SmilTimeline::parse(svg).unwrap();
        let state = timeline.get_state(1000.0);
        let transform = &state.transforms["tile"];
        assert_eq!((transform.a, transform.d, transform.e, transform.f), (2.0, 2.0, 20.0, 30.0));
    }

    #[test]
    fn uneven_css_path_keyframes_apply_timing_once() {
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg">
          <style>
            #shape { animation: morph 1s linear both }
            @keyframes morph {
              0% { d: path('M0 0 H10') }
              20% { d: path("M0 0 H30") }
              100% { d: path("M0 0 H50") }
            }
          </style>
          <path id="shape" d="M0 0 H10"/>
        </svg>"#;
        let timeline = SmilTimeline::parse(svg).unwrap();
        let state = timeline.get_state(600.0);
        let AttributeValue::String(path) = &state.values["shape"]["d"] else {
            panic!("expected animated path");
        };
        let elements = crate::utils::parse_svg_path(path).unwrap();
        assert_eq!(elements.last(), Some(&kurbo::PathEl::LineTo((40.0, 0.0).into())));
    }

    #[test]
    fn rotate_and_translate_rotate_interpolate_together() {
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg">
          <style>
            #head { animation: turn 2s linear }
            @keyframes turn {
              from { transform: rotate(0deg) }
              to { transform: translate(0px, 10px) rotate(20deg) }
            }
          </style>
          <g id="head"/>
        </svg>"#;
        let timeline = SmilTimeline::parse(svg).unwrap();
        let state = timeline.get_state(1000.0);
        let transform = &state.transforms["head"];
        assert_eq!(transform.f, 5.0);
        assert!((transform.b - 10.0_f64.to_radians().sin()).abs() < 1e-9);
    }
}
