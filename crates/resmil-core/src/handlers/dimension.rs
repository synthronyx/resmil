use crate::attributes::extract_smil_attrs;
use crate::easing::parse_easing;
use crate::schema::{DimensionParams, Primitive};
use roxmltree::Node;

/// Parse an SVG length: bare number, `px`, or `%` of `percent_base`.
/// Other units (em/rem/…) return None — font-relative resolution needs
/// font-size context the handler does not have (tracked in TODO Phase 3).
fn parse_length_value(v: &str, percent_base: Option<f64>) -> Option<f64> {
    let s = v.trim();
    if let Some(p) = s.strip_suffix('%') {
        let n: f64 = p.trim().parse().ok()?;
        return percent_base.map(|b| n / 100.0 * b);
    }
    let s = s.strip_suffix("px").unwrap_or(s).trim();
    s.parse::<f64>().ok()
}

fn viewport_size(node: Node) -> (Option<f64>, Option<f64>) {
    let root = node.document().root_element();
    if let Some(vb) = root.attribute("viewBox") {
        let parts: Vec<f64> = vb
            .split(|c: char| c == ',' || c.is_whitespace())
            .filter_map(|p| p.parse::<f64>().ok())
            .collect();
        if parts.len() == 4 && parts[2] > 0.0 && parts[3] > 0.0 {
            return (Some(parts[2]), Some(parts[3]));
        }
    }
    (
        root.attribute("width")
            .and_then(|v| parse_length_value(v, None)),
        root.attribute("height")
            .and_then(|v| parse_length_value(v, None)),
    )
}

pub fn handle_dimension(
    node: Node,
    target_id: &str,
    _start_ms: f64,
    _dur_ms: f64,
    _viewbox: Option<&str>,
) -> Option<Primitive> {
    let smil = extract_smil_attrs(&node);
    let easing = parse_easing(&smil);

    let target_elem = super::target_element_of(node);
    let (vp_w, vp_h) = viewport_size(node);
    let percent_base = |attr: &str| -> Option<f64> {
        match attr {
            "width" | "x" => vp_w,
            "height" | "y" => vp_h,
            _ => match (vp_w, vp_h) {
                (Some(w), Some(h)) => Some(((w * w + h * h) / 2.0).sqrt()),
                _ => None,
            },
        }
    };
    let parse_len = |v: &str, attr: &str| parse_length_value(v, percent_base(attr));
    let attr_name = smil.attribute_name.as_str();

    let mut values_floats = Vec::new();

    // Handle 'values' attribute
    if let Some(ref vals) = smil.values {
        for v in vals {
            values_floats.push(parse_len(v, attr_name).unwrap_or(0.0));
        }
    }
    // Handle 'from/to' attributes
    else if let (Some(from), Some(to)) = (&smil.from, &smil.to) {
        values_floats.push(parse_len(from, attr_name).unwrap_or(0.0));
        values_floats.push(parse_len(to, attr_name).unwrap_or(0.0));
    }
    // Handle 'by' attribute (relative animation)
    else if let Some(ref by) = smil.by {
        let from_val = smil
            .from
            .as_ref()
            .and_then(|f| parse_len(f, attr_name))
            .unwrap_or(0.0);
        let by_val = parse_len(by, attr_name).unwrap_or(0.0);
        values_floats.push(from_val);
        values_floats.push(from_val + by_val);
    }
    // Handle 'to' only (from underlying/base value)
    else if let Some(ref to) = smil.to {
        // Check for data-resmil-orig-{attr} first (set by normalize_zero_dimension_bases
        // when the original value was 0 and was overwritten for transform scaling)
        let orig_attr = format!("data-resmil-orig-{}", smil.attribute_name);
        let base = target_elem
            .and_then(|p| {
                p.attribute(orig_attr.as_str())
                    .and_then(|v| parse_len(v, attr_name))
                    .or_else(|| {
                        p.attribute(smil.attribute_name.as_str())
                            .and_then(|v| parse_len(v, attr_name))
                    })
            })
            .unwrap_or(0.0);
        values_floats.push(base);
        values_floats.push(parse_len(to, attr_name).unwrap_or(0.0));
    }

    let key_times = smil.key_times.clone().unwrap_or_else(|| {
        if values_floats.len() > 1 {
            let step = 1.0 / (values_floats.len() as f64 - 1.0);
            (0..values_floats.len()).map(|i| i as f64 * step).collect()
        } else {
            vec![0.0, 1.0]
        }
    });

    // Extract base position from parent element (needed for scale anchor)
    let (
        base_x,
        base_y,
        base_width,
        base_height,
        original_base,
        text_length_adjust,
        text_char_gaps,
        text_glyph_length,
    ) = if let Some(parent) = target_elem {
        let is_text_length = smil.attribute_name == "textLength";
        let text_length_adjust = if is_text_length {
            Some(
                parent
                    .attribute("lengthAdjust")
                    .unwrap_or("spacing")
                    .to_string(),
            )
        } else {
            None
        };
        let (text_char_gaps, text_glyph_length) = if is_text_length {
            let (gaps, glyph_len) = infer_text_metrics(parent);
            (Some(gaps), Some(glyph_len))
        } else {
            (None, None)
        };
        let len_attr = |name: &str, base_attr: &str| {
            parent
                .attribute(name)
                .and_then(|v| parse_len(v, base_attr))
        };
        let x = len_attr("x", "x")
            .or_else(|| len_attr("cx", "cx"))
            .unwrap_or(0.0);
        let y = len_attr("y", "y")
            .or_else(|| len_attr("cy", "cy"))
            .unwrap_or(0.0);
        let w = len_attr("width", "width")
            .or_else(|| len_attr("rx", "rx").map(|rx| rx * 2.0))
            .or_else(|| {
                if is_text_length {
                    len_attr("textLength", "textLength")
                } else {
                    None
                }
            })
            .or_else(|| len_attr("r", "r").map(|r| r * 2.0))
            .unwrap_or(0.0);
        let h = len_attr("height", "height")
            .or_else(|| len_attr("ry", "ry").map(|ry| ry * 2.0))
            .or_else(|| len_attr("r", "r").map(|r| r * 2.0))
            .unwrap_or(0.0);
        let original_attr = format!("data-resmil-orig-{}", smil.attribute_name);
        let original_base = len_attr(&original_attr, &smil.attribute_name);
        (
            x,
            y,
            w,
            h,
            original_base,
            text_length_adjust,
            text_char_gaps,
            text_glyph_length,
        )
    } else {
        (0.0, 0.0, 0.0, 0.0, None, None, None, None)
    };

    Some(Primitive::Dimension(DimensionParams {
        target_id: target_id.to_string(),
        element_name: target_elem
            .filter(|n| n.is_element())
            .map(|n| n.tag_name().name().to_string())
            .unwrap_or_default(),
        attribute_name: smil.attribute_name.clone(),
        values: values_floats,
        key_times,
        easing,
        base_x,
        base_y,
        base_width,
        base_height,
        original_base,
        text_length_adjust,
        text_char_gaps,
        text_glyph_length,
        smil: Box::new(smil),
    }))
}

fn infer_text_metrics(parent: Node) -> (usize, f64) {
    let text = normalize_text(
        &parent
            .descendants()
            .filter(|n| n.is_text())
            .filter_map(|n| n.text())
            .collect::<Vec<_>>()
            .join(""),
    );
    let chars: Vec<char> = text.chars().collect();
    let gaps = chars.len().saturating_sub(1);

    let font_size = parent
        .attribute("font-size")
        .and_then(parse_css_length)
        .or_else(|| {
            parent
                .attribute("style")
                .and_then(|s| parse_style_number(s, "font-size"))
        })
        .unwrap_or(16.0);

    let glyph_length = measure_text_advance(parent, &text, font_size).unwrap_or_else(|| {
        let units: f64 = chars
            .iter()
            .map(|ch| {
                if ch.is_whitespace() {
                    0.33
                } else if ch.is_uppercase() {
                    0.62
                } else if ch.is_lowercase() {
                    0.52
                } else if ch.is_ascii_digit() {
                    0.56
                } else {
                    0.45
                }
            })
            .sum();
        units * font_size
    });

    (gaps, glyph_length)
}

fn measure_text_advance(parent: Node, text: &str, font_size: f64) -> Option<f64> {
    let db = crate::utils::system_fontdb();
    let family_attr = parent
        .attribute("font-family")
        .or_else(|| {
            parent
                .attribute("style")
                .and_then(|s| parse_style_value(s, "font-family"))
        })
        .unwrap_or("Times New Roman");
    let family_names = parse_font_family_names(family_attr);
    let mut families = Vec::new();
    for family in &family_names {
        families.push(match family.as_str() {
            "serif" => fontdb::Family::Serif,
            "sans-serif" => fontdb::Family::SansSerif,
            "cursive" => fontdb::Family::Cursive,
            "fantasy" => fontdb::Family::Fantasy,
            "monospace" => fontdb::Family::Monospace,
            _ => fontdb::Family::Name(family.as_str()),
        });
    }
    if families.is_empty() {
        families.push(fontdb::Family::Name("Times New Roman"));
    }

    let query = fontdb::Query {
        families: &families,
        weight: parse_font_weight(parent).unwrap_or(fontdb::Weight::NORMAL),
        stretch: fontdb::Stretch::Normal,
        style: parse_font_style(parent).unwrap_or(fontdb::Style::Normal),
    };
    let id = db.query(&query)?;

    db.with_face_data(id, |data, face_index| {
        let face = ttf_parser::Face::from_slice(data, face_index).ok()?;
        let units_per_em = face.units_per_em() as f64;
        if units_per_em <= 0.0 {
            return None;
        }
        let scale = font_size / units_per_em;
        // Shape with HarfBuzz (same engine usvg lays text out with) so
        // kerning/ligature adjustments are included: raw advance sums
        // overestimate the natural width by a few px (e.g. "WAVE TEXT"
        // measured 3px wider than the rendered ink box), which skewed
        // the letter-spacing derived from textLength deltas.
        if let Some(hb_face) = rustybuzz::Face::from_slice(data, face_index) {
            let mut buffer = rustybuzz::UnicodeBuffer::new();
            buffer.push_str(text);
            let glyphs = rustybuzz::shape(&hb_face, &[], buffer);
            let positions = glyphs.glyph_positions();
            if !positions.is_empty() {
                let advance: f64 =
                    positions.iter().map(|p| p.x_advance as f64).sum::<f64>() * scale;
                return Some(advance);
            }
        }
        let mut advance = 0.0;
        for ch in text.chars() {
            let glyph = face.glyph_index(ch)?;
            advance += face.glyph_hor_advance(glyph).unwrap_or(0) as f64 * scale;
        }
        Some(advance)
    })?
}

fn parse_font_family_names(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(|family| family.trim().trim_matches('"').trim_matches('\''))
        .filter(|family| !family.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn parse_font_weight(parent: Node) -> Option<fontdb::Weight> {
    let raw = parent.attribute("font-weight").or_else(|| {
        parent
            .attribute("style")
            .and_then(|s| parse_style_value(s, "font-weight"))
    })?;
    match raw.trim() {
        "normal" => Some(fontdb::Weight::NORMAL),
        "bold" => Some(fontdb::Weight::BOLD),
        "bolder" => Some(fontdb::Weight::BOLD),
        "lighter" => Some(fontdb::Weight::LIGHT),
        value => value.parse::<u16>().ok().map(fontdb::Weight),
    }
}

fn parse_font_style(parent: Node) -> Option<fontdb::Style> {
    let raw = parent.attribute("font-style").or_else(|| {
        parent
            .attribute("style")
            .and_then(|s| parse_style_value(s, "font-style"))
    })?;
    match raw.trim() {
        "italic" => Some(fontdb::Style::Italic),
        "oblique" => Some(fontdb::Style::Oblique),
        "normal" => Some(fontdb::Style::Normal),
        _ => None,
    }
}

fn normalize_text(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn parse_css_length(v: &str) -> Option<f64> {
    let s = v.trim();
    if s.is_empty() || s.ends_with('%') {
        return None;
    }
    let s = s.strip_suffix("px").unwrap_or(s).trim();
    s.parse::<f64>().ok()
}

fn parse_style_number(style: &str, property: &str) -> Option<f64> {
    parse_style_value(style, property).and_then(parse_css_length)
}

fn parse_style_value<'a>(style: &'a str, property: &str) -> Option<&'a str> {
    style.split(';').find_map(|decl| {
        let (name, value) = decl.split_once(':')?;
        if name.trim().eq_ignore_ascii_case(property) {
            Some(value.trim())
        } else {
            None
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::Primitive;

    #[test]
    fn handle_text_length_uses_text_length_as_base_width() {
        let svg = r#"
        <svg xmlns="http://www.w3.org/2000/svg">
          <text id="t1" x="200" y="100" textLength="100">A
            <animate attributeName="textLength" from="100" to="350" dur="3s"/>
          </text>
        </svg>
        "#;

        let doc = roxmltree::Document::parse(svg).expect("valid svg");
        let animate = doc
            .descendants()
            .find(|n| n.is_element() && n.tag_name().name() == "animate")
            .expect("animate element");

        let prim = handle_dimension(animate, "t1", 0.0, 0.0, None).expect("dimension primitive");
        let Primitive::Dimension(params) = prim else {
            panic!("expected dimension primitive");
        };

        assert_eq!(params.attribute_name, "textLength");
        assert_eq!(params.base_width, 100.0);
        assert_eq!(params.text_length_adjust.as_deref(), Some("spacing"));
        assert_eq!(params.text_char_gaps, Some(0));
        assert!(params.text_glyph_length.unwrap_or(0.0) > 0.0);
    }

    #[test]
    fn handle_text_length_extracts_spacing_and_gaps() {
        let svg = r#"
        <svg xmlns="http://www.w3.org/2000/svg">
          <text id="t1" x="200" y="100" textLength="120" lengthAdjust="spacingAndGlyphs">HELLO
            <animate attributeName="textLength" from="120" to="240" dur="3s"/>
          </text>
        </svg>
        "#;

        let doc = roxmltree::Document::parse(svg).expect("valid svg");
        let animate = doc
            .descendants()
            .find(|n| n.is_element() && n.tag_name().name() == "animate")
            .expect("animate element");

        let prim = handle_dimension(animate, "t1", 0.0, 0.0, None).expect("dimension primitive");
        let Primitive::Dimension(params) = prim else {
            panic!("expected dimension primitive");
        };

        assert_eq!(
            params.text_length_adjust.as_deref(),
            Some("spacingAndGlyphs")
        );
        assert_eq!(params.text_char_gaps, Some(4));
        assert!(params.text_glyph_length.unwrap_or(0.0) > 0.0);
    }

    #[test]
    fn dimension_values_parse_px_and_percent_lengths() {
        let svg = r#"
        <svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 400 200">
          <rect id="r" x="0" y="0" width="20px" height="10">
            <animate attributeName="width" values="20px;50%" dur="1s"/>
          </rect>
        </svg>
        "#;
        let doc = roxmltree::Document::parse(svg).expect("valid svg");
        let animate = doc
            .descendants()
            .find(|n| n.is_element() && n.tag_name().name() == "animate")
            .expect("animate element");
        let prim = handle_dimension(animate, "r", 0.0, 0.0, None).expect("dimension primitive");
        let Primitive::Dimension(params) = prim else {
            panic!("expected dimension primitive");
        };
        // 20px -> 20; 50% of viewport width 400 -> 200 (previously both via
        // parse::<f64> gave 20 and 0).
        assert_eq!(params.values, vec![20.0, 200.0]);
        assert_eq!(params.base_width, 20.0);
    }

    #[test]
    fn dimension_href_target_reads_base_geometry_from_target() {
        let svg = r##"
        <svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 400 200">
          <rect id="victim" x="30" y="40" width="25" height="15"/>
          <animate href="#victim" attributeName="width" to="80" dur="1s"/>
        </svg>
        "##;
        let doc = roxmltree::Document::parse(svg).expect("valid svg");
        let animate = doc
            .descendants()
            .find(|n| n.is_element() && n.tag_name().name() == "animate")
            .expect("animate element");
        let prim = handle_dimension(animate, "victim", 0.0, 0.0, None)
            .expect("dimension primitive");
        let Primitive::Dimension(params) = prim else {
            panic!("expected dimension primitive");
        };
        assert_eq!(params.element_name, "rect");
        assert_eq!(params.base_x, 30.0);
        assert_eq!(params.base_y, 40.0);
        assert_eq!(params.base_width, 25.0);
        // to-only: from the target's underlying width.
        assert_eq!(params.values, vec![25.0, 80.0]);
    }
}
