use crate::schema::SmilAttributes;
use roxmltree::Node;

/// Extract SMIL attributes into the structured format
/// Handles malformed AI-generated SVGs gracefully
pub fn extract_smil_attrs(node: &Node) -> SmilAttributes {
    let begin_str = node.attribute("begin");
    let (resolved_begin, syncbase_str) = parse_begin_time(begin_str);

    let conditions = parse_conditions(begin_str, node.attribute("end"));
    
    let values = parse_values(node.attribute("values"));
    let key_times = parse_key_times(node.attribute("keyTimes"));
    let key_splines = parse_key_splines(node.attribute("keySplines"));
    let key_points = node.attribute("keyPoints").map(|kp| {
        kp.split(';')
            .filter_map(|v| v.trim().parse::<f64>().ok())
            .collect::<Vec<f64>>()
    });

    // Deep validation of SMIL parameters to prevent crashes/unaligned rendering
    let mut invalid = false;
    let calc_mode = node.attribute("calcMode").unwrap_or("linear");
    
    // 1. If calcMode is spline:
    if calc_mode == "spline" {
        if key_splines.is_none() {
            invalid = true;
        } else if let Some(ref splines) = key_splines {
            if splines.is_empty() {
                invalid = true;
            }
            if let Some(ref times) = key_times {
                if splines.len() != times.len().saturating_sub(1) {
                    invalid = true;
                }
                if times.last().map(|&t| (t - 1.0).abs() > 0.001).unwrap_or(true) {
                    invalid = true;
                }
            }
            if let Some(ref pts) = key_points {
                if splines.len() != pts.len().saturating_sub(1) {
                    invalid = true;
                }
            }
        }
    }
    
    // 2. If keyPoints is specified (only valid on animateMotion):
    if key_points.is_some() {
        if key_times.is_none() {
            invalid = true;
        } else if let (Some(ref times), Some(ref pts)) = (&key_times, &key_points) {
            if times.len() != pts.len() || times.len() < 2 {
                invalid = true;
            }
        }
    }
    
    // 3. For values animations:
    if let Some(ref vals) = values {
        if vals.is_empty() {
            invalid = true;
        }
        if calc_mode != "paced" && key_points.is_none() {
            if let Some(ref times) = key_times {
                if vals.len() != times.len() {
                    invalid = true;
                }
                if calc_mode != "discrete" && !times.is_empty()
                    && (times[0].abs() > 0.001 || (times.last().unwrap() - 1.0).abs() > 0.001) {
                        invalid = true;
                    }
            }
        }
        if calc_mode == "spline" {
            if let Some(ref splines) = key_splines {
                if splines.len() != vals.len().saturating_sub(1) {
                    invalid = true;
                }
            }
        }
    }
    
    if has_invalid_key_splines(node.attribute("keySplines")) {
        invalid = true;
    }

    SmilAttributes {
        id: node.attribute("id").unwrap_or("").to_string(),
        attribute_name: node.attribute("attributeName").unwrap_or("").to_string(),
        attribute_type: node.attribute("attributeType").map(|s| s.to_string()),
        begin: resolved_begin.unwrap_or(0.0),
        extra_begins: Vec::new(),
        syncbase_begin: syncbase_str,
        conditions,
        dur: parse_time_ms(node.attribute("dur")).unwrap_or(0.0),
        end: parse_time_ms(node.attribute("end")),
        min: parse_time_ms(node.attribute("min")),
        max: parse_time_ms(node.attribute("max")),

        restart: node.attribute("restart").unwrap_or("always").to_string(),
        repeat_count: parse_repeat_count(node.attribute("repeatCount")),
        repeat_dur: parse_time_ms(node.attribute("repeatDur")),
        fill: node.attribute("fill").unwrap_or("remove").to_string(),

        calc_mode: calc_mode.to_string(),

        values,
        key_times,
        key_splines,
        invalid,

        from: node.attribute("from").map(|s| s.trim().to_string()),
        to: node.attribute("to").map(|s| s.trim().to_string()),
        by: node.attribute("by").map(|s| s.trim().to_string()),

        additive: node.attribute("additive").unwrap_or("replace").to_string(),
        accumulate: node.attribute("accumulate").unwrap_or("none").to_string(),
    }
}

fn has_invalid_key_splines(val: Option<&str>) -> bool {
    let Some(s) = val else {
        return false;
    };

    s.split(';')
        .map(|v| v.trim())
        .filter(|v| !v.is_empty())
        .any(|spline| {
            let nums = parse_spline_numbers(spline);

            nums.len() != 4 || nums.iter().any(|n| !n.is_finite() || *n < 0.0 || *n > 1.0)
        })
}

fn parse_spline_numbers(spline: &str) -> Vec<f64> {
    spline
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|v| !v.is_empty())
        .filter_map(|n| n.parse().ok())
        .collect()
}

/// Parse begin time, separating resolved Ms and Syncbase string
fn parse_begin_time(val: Option<&str>) -> (Option<f64>, Option<String>) {
    let s = match val {
        Some(v) => v.trim(),
        None => return (None, None),
    };

    if s.is_empty() {
        return (None, None);
    }
    if s == "indefinite" {
        return (Some(f64::INFINITY), None);
    }

    // Check for syncbase (contains .end or .begin)
    if (s.contains(".end") || s.contains(".begin"))
        && !s
            .chars()
            .all(|c| c.is_numeric() || c == '.' || c == 's' || c == 'm')
    {
        // It's a syncbase reference like "anim1.end-1s"
        return (None, Some(s.to_string()));
    }

    // Normal clock value parsing
    (parse_time_ms(Some(s)), None)
}

/// Parse SMIL time values with full format support
/// Supports: clock-value (hh:mm:ss), offset (1s, 500ms)
/// Note: Syncbase handling moved to parse_begin_time
fn parse_time_ms(val: Option<&str>) -> Option<f64> {
    let s = val?.trim();
    if s.is_empty() {
        return None;
    }

    // Handle special values
    if s == "indefinite" {
        return Some(f64::INFINITY);
    }

    // Legacy syncbase check removal - now handled in caller
    // Just parse assuming it's a value/offset
    parse_offset_time(s)
}

/// Parse offset time values (without syncbase prefix)
fn parse_offset_time(s: &str) -> Option<f64> {
    let s = s.trim();

    // Clock-value format: hh:mm:ss.fraction or mm:ss.fraction
    if s.contains(':') {
        return parse_clock_value(s);
    }

    // Milliseconds
    if let Some(stripped) = s.strip_suffix("ms") {
        return stripped.trim().parse::<f64>().ok();
    }

    // Seconds
    if let Some(stripped) = s.strip_suffix('s') {
        return stripped.trim().parse::<f64>().map(|v| v * 1000.0).ok();
    }

    // Minutes (rare but valid)
    if let Some(stripped) = s.strip_suffix("min") {
        return stripped.trim().parse::<f64>().map(|v| v * 60000.0).ok();
    }

    // Hours (rare but valid)
    if let Some(stripped) = s.strip_suffix('h') {
        return stripped.trim().parse::<f64>().map(|v| v * 3600000.0).ok();
    }

    // No unit = seconds per SMIL spec
    s.parse::<f64>().map(|v| v * 1000.0).ok()
}

/// Parse clock-value format: "hh:mm:ss.ff" or "mm:ss.ff"
fn parse_clock_value(s: &str) -> Option<f64> {
    let parts: Vec<&str> = s.split(':').collect();

    match parts.len() {
        2 => {
            // mm:ss format
            let minutes: f64 = parts[0].trim().parse().ok()?;
            let seconds: f64 = parts[1].trim().parse().ok()?;
            Some((minutes * 60.0 + seconds) * 1000.0)
        }
        3 => {
            // hh:mm:ss format
            let hours: f64 = parts[0].trim().parse().ok()?;
            let minutes: f64 = parts[1].trim().parse().ok()?;
            let seconds: f64 = parts[2].trim().parse().ok()?;
            Some((hours * 3600.0 + minutes * 60.0 + seconds) * 1000.0)
        }
        _ => None,
    }
}

fn parse_repeat_count(val: Option<&str>) -> Option<f64> {
    let s = val?.trim();
    if s.is_empty() {
        return None; // No repeat specified = 1 cycle
    }
    if s == "indefinite" {
        return Some(f64::INFINITY); // Infinite repeat
    }
    s.parse::<f64>().ok()
}

/// Parse values attribute with robust whitespace handling
fn parse_values(val: Option<&str>) -> Option<Vec<String>> {
    let s = val?;
    let values: Vec<String> = s
        .split(';')
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .collect();

    if values.is_empty() {
        None
    } else {
        Some(values)
    }
}

/// Parse keyTimes with validation
fn parse_key_times(val: Option<&str>) -> Option<Vec<f64>> {
    let s = val?;
    let times: Vec<f64> = s
        .split(';')
        .filter_map(|v| v.trim().parse::<f64>().ok())
        .collect();

    if times.is_empty() {
        return None;
    }

    // Validate: keyTimes should be monotonically increasing, 0.0 to 1.0
    let mut valid = true;
    for i in 1..times.len() {
        if times[i] < times[i - 1] {
            valid = false;
            break;
        }
    }

    if !valid {
        // AI might generate invalid keyTimes - fallback to None
        return None;
    }

    Some(times)
}

/// Parse keySplines with validation
fn parse_key_splines(val: Option<&str>) -> Option<Vec<String>> {
    let s = val?;
    let splines: Vec<String> = s
        .split(';')
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .collect();

    // Validate each spline has 4 numbers
    let valid_splines: Vec<String> = splines
        .into_iter()
        .filter_map(|spline| {
            let nums = parse_spline_numbers(&spline);
            if nums.len() == 4 {
                Some(
                    nums.iter()
                        .map(|n| n.to_string())
                        .collect::<Vec<_>>()
                        .join(" "),
                )
            } else {
                None
            }
        })
        .collect();

    if valid_splines.is_empty() {
        None
    } else {
        Some(valid_splines)
    }
}

/// Parse begin/end attribute strings into a list of SmilConditions.
/// Handles semicolon-separated lists like "2s; anim1.end+200ms; click"
fn parse_conditions(
    begin_str: Option<&str>,
    end_str: Option<&str>,
) -> Vec<crate::animation::condition::SmilCondition> {
    let mut conditions = Vec::new();

    // Process begin conditions
    if let Some(begin) = begin_str {
        for part in begin.split(';') {
            let part = part.trim();
            if part.is_empty() || part == "indefinite" {
                continue;
            }
            if let Some(cond) = parse_single_condition(part, true) {
                conditions.push(cond);
            }
        }
    }

    // Process end conditions
    if let Some(end) = end_str {
        for part in end.split(';') {
            let part = part.trim();
            if part.is_empty() || part == "indefinite" {
                continue;
            }
            if let Some(cond) = parse_single_condition(part, false) {
                conditions.push(cond);
            }
        }
    }

    conditions
}

/// Parse a single condition string like "anim1.end+200ms" or "2s" or "click"
fn parse_single_condition(
    s: &str,
    is_begin: bool,
) -> Option<crate::animation::condition::SmilCondition> {
    use crate::animation::condition::{ConditionType, SmilCondition};
    use crate::animation::time::SmilTime;

    // Check for syncbase: contains ".end" or ".begin"
    if s.contains(".end") || s.contains(".begin") {
        // Parse: "elementId.end+offset" or "elementId.begin-offset"
        let (base_part, event_part) = if let Some(pos) = s.find(".end") {
            (&s[..pos], "end")
        } else {
            let pos = s.find(".begin")?;
            (&s[..pos], "begin")
        };

        let after_event = if event_part == "end" {
            &s[base_part.len() + 4..] // skip ".end"
        } else {
            &s[base_part.len() + 6..] // skip ".begin"
        };

        let offset_ms = if after_event.is_empty() {
            0.0
        } else {
            parse_offset_time(after_event).unwrap_or(0.0)
        };

        return Some(SmilCondition {
            condition_type: ConditionType::Syncbase,
            syncbase_id: base_part.to_string(),
            event_name: event_part.to_string(),
            offset: SmilTime(offset_ms),
            is_begin_condition: is_begin,
        });
    }

    // Check if it's a pure time offset (starts with a digit, +, or -)
    let first_char = s.chars().next()?;
    if first_char.is_ascii_digit() || first_char == '+' || first_char == '-' {
        // Pure offset, not a condition we need to track specially
        return Some(SmilCondition {
            condition_type: ConditionType::Offset,
            syncbase_id: String::new(),
            event_name: String::new(),
            offset: SmilTime(parse_offset_time(s).unwrap_or(0.0)),
            is_begin_condition: is_begin,
        });
    }

    // Otherwise it's an event-based condition (e.g. "click", "mouseover")
    Some(SmilCondition {
        condition_type: ConditionType::EventBase,
        syncbase_id: String::new(),
        event_name: s.to_string(),
        offset: SmilTime(0.0),
        is_begin_condition: is_begin,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_time_ms_seconds() {
        assert_eq!(parse_time_ms(Some("1s")), Some(1000.0));
        assert_eq!(parse_time_ms(Some("0.5s")), Some(500.0));
    }

    #[test]
    fn test_parse_time_ms_milliseconds() {
        assert_eq!(parse_time_ms(Some("500ms")), Some(500.0));
    }

    #[test]
    fn test_parse_time_ms_no_unit() {
        // No unit = seconds per SMIL spec
        assert_eq!(parse_time_ms(Some("2")), Some(2000.0));
    }

    #[test]
    fn test_parse_clock_value() {
        assert_eq!(parse_time_ms(Some("01:30")), Some(90000.0)); // 1min 30sec
        assert_eq!(parse_time_ms(Some("00:01:30")), Some(90000.0)); // 1min 30sec
    }

    #[test]
    fn test_parse_indefinite() {
        assert_eq!(parse_time_ms(Some("indefinite")), Some(f64::INFINITY));
    }

    #[test]
    fn comma_separated_key_splines_are_valid() {
        let doc = roxmltree::Document::parse(
            r#"<animate attributeName="opacity" calcMode="spline" keyTimes="0;1" keySplines="0.4, 0, 0.2, 1"/>"#,
        )
        .unwrap();

        let attrs = extract_smil_attrs(&doc.root_element());
        assert!(!attrs.invalid);
        assert_eq!(attrs.key_splines, Some(vec!["0.4 0 0.2 1".to_string()]));
    }

    #[test]
    fn out_of_range_key_splines_are_invalid() {
        let doc = roxmltree::Document::parse(
            r#"<animate attributeName="opacity" calcMode="spline" keyTimes="0;1" keySplines="0.4 0 0.2 1.2"/>"#,
        )
        .unwrap();

        let attrs = extract_smil_attrs(&doc.root_element());
        assert!(attrs.invalid);
    }

    #[test]
    fn space_separated_key_splines_are_valid() {
        let doc = roxmltree::Document::parse(
            r#"<animate attributeName="opacity" calcMode="spline" keyTimes="0;1" keySplines="0.4 0 0.2 1"/>"#,
        )
        .unwrap();

        let attrs = extract_smil_attrs(&doc.root_element());
        assert!(!attrs.invalid);
        assert_eq!(attrs.key_splines, Some(vec!["0.4 0 0.2 1".to_string()]));
    }
}
