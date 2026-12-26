use crate::parser::ROOT_SVG_TARGET_ID;
use crate::schema::Primitive;
use crate::usvg;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetainedRenderPlan {
    pub eligible: bool,
    pub reason: Option<String>,
}

impl RetainedRenderPlan {
    pub fn eligible() -> Self {
        Self {
            eligible: true,
            reason: None,
        }
    }

    pub fn ineligible(reason: impl Into<String>) -> Self {
        Self {
            eligible: false,
            reason: Some(reason.into()),
        }
    }
}

pub fn classify_retained_render(primitives: &[Primitive], tree: &usvg::Tree) -> RetainedRenderPlan {
    for primitive in primitives {
        if let Err(reason) = validate_primitive(primitive, tree) {
            return RetainedRenderPlan::ineligible(reason);
        }
    }

    RetainedRenderPlan::eligible()
}

fn primitive_target_and_label(primitive: &Primitive) -> (&str, &'static str) {
    match primitive {
        Primitive::Pan(p) => (&p.target_id, "translate"),
        Primitive::Scale(p) => (&p.target_id, "scale"),
        Primitive::Rotate(p) => (&p.target_id, "rotate"),
        Primitive::Skew(p) => (&p.target_id, "skew"),
        Primitive::Motion(p) => (&p.target_id, "motion"),
        Primitive::Opacity(p) => (&p.target_id, "opacity"),
        Primitive::Color(p) => (&p.target_id, "color"),
        Primitive::Draw(p) => (&p.target_id, "draw"),
        Primitive::Set(p) => (&p.target_id, "set"),
        Primitive::Dimension(p) => (&p.target_id, "dimension"),
        Primitive::Morph(p) => (&p.target_id, "morph"),
        Primitive::Points(p) => (&p.target_id, "points"),
        Primitive::ViewBox(p) => (&p.target_id, "viewBox"),
        Primitive::GenericNumber(p) => (&p.target_id, "generic-number"),
        Primitive::GenericColor(p) => (&p.target_id, "generic-color"),
        Primitive::GenericString(p) => (&p.target_id, "generic-string"),
        Primitive::None => ("", "none"),
    }
}

/// Animations targeting content inside <clipPath>/<mask>/<pattern>/<filter>
/// cannot be honored by the retained renderer (clip/pattern children are
/// rendered from static usvg data, pattern children with no state), so the
/// whole render must fall back to XML mutation + reparse.
fn defs_context_of(tree: &usvg::Tree, target_id: &str) -> Option<&'static str> {
    // NOTE: tree.node_by_id() skips defs nodes, so search descendants
    // directly — this finds clip/mask/pattern/filter children too (which
    // then also reject with an accurate reason instead of "missing target",
    // and closes the root-viewBox alias edge for defs-resident ids).
    use usvg::NodeExt;
    let node = tree
        .root()
        .descendants()
        .find(|n| !target_id.is_empty() && &*n.id() == target_id)?;
    let mut current = node.parent();
    while let Some(ancestor) = current {
        let label = match &*ancestor.borrow() {
            usvg::NodeKind::ClipPath(_) => Some("clipPath"),
            usvg::NodeKind::Mask(_) => Some("mask"),
            usvg::NodeKind::Pattern(_) => Some("pattern"),
            usvg::NodeKind::Filter(_) => Some("filter"),
            _ => None,
        };
        if label.is_some() {
            return label;
        }
        current = ancestor.parent();
    }
    None
}

fn validate_primitive(primitive: &Primitive, tree: &usvg::Tree) -> Result<(), String> {
    let (target_id, label) = primitive_target_and_label(primitive);
    if !target_id.is_empty() {
        if let Some(context) = defs_context_of(tree, target_id) {
            return Err(format!(
                "unsupported retained {} target #{} inside <{}>",
                label, target_id, context
            ));
        }
    }
    match primitive {
        Primitive::Pan(p) => require_transform_target(tree, &p.target_id, "translate"),
        Primitive::Scale(p) => require_transform_target(tree, &p.target_id, "scale"),
        Primitive::Rotate(p) => require_transform_target(tree, &p.target_id, "rotate"),
        Primitive::Skew(p) => require_transform_target(tree, &p.target_id, "skew"),
        Primitive::Motion(p) => require_transform_target(tree, &p.target_id, "motion"),
        Primitive::Opacity(p) => validate_opacity_target(tree, &p.target_id, &p.attribute_name),
        Primitive::Color(p) => validate_color_target(tree, &p.target_id, &p.attribute_name),
        Primitive::Draw(p) => validate_draw_target(tree, &p.target_id, &p.attribute_name),
        Primitive::Set(p) => {
            validate_set_target(tree, &p.target_id, &p.attribute_name, &p.to_value)
        }
        Primitive::Dimension(p) => validate_dimension_target(tree, p),
        Primitive::Morph(p) => validate_morph_target(tree, &p.target_id),
        Primitive::Points(p) => validate_points_target(tree, &p.target_id),
        Primitive::ViewBox(vb) => validate_viewbox_target(tree, &vb.target_id, &vb.values),
        // Generic attributes (stroke-width, stop-color, filter parameters,
        // gradient geometry, href…) are applied by mutating the XML and
        // re-parsing, which honors arbitrary presentation attributes.
        Primitive::GenericNumber(g)
            if g.attribute_name == usvg::CSS_BLUR_ATTRIBUTE
                && matches!(target_kind(tree, &g.target_id), TargetKind::Group) => Ok(()),
        Primitive::GenericNumber(g) => Err(format!(
            "unsupported retained generic-number attribute '{}' on #{}",
            g.attribute_name, g.target_id
        )),
        Primitive::GenericColor(g) => Err(format!(
            "unsupported retained generic-color attribute '{}' on #{}",
            g.attribute_name, g.target_id
        )),
        Primitive::GenericString(g) => Err(format!(
            "unsupported retained generic-string attribute '{}' on #{}",
            g.attribute_name, g.target_id
        )),
        Primitive::None => Ok(()),
    }
}

fn validate_morph_target(tree: &usvg::Tree, target_id: &str) -> Result<(), String> {
    match target_kind(tree, target_id) {
        TargetKind::Path => Ok(()),
        other => Err(format!(
            "unsupported retained morph target #{} ({})",
            target_id,
            other.label()
        )),
    }
}

fn validate_points_target(tree: &usvg::Tree, target_id: &str) -> Result<(), String> {
    match target_kind(tree, target_id) {
        TargetKind::Path => Ok(()),
        other => Err(format!(
            "unsupported retained points target #{} ({})",
            target_id,
            other.label()
        )),
    }
}

fn validate_dimension_target(
    tree: &usvg::Tree,
    params: &crate::schema::DimensionParams,
) -> Result<(), String> {
    let target_kind = target_kind(tree, &params.target_id);
    if !matches!(
        target_kind,
        TargetKind::Group | TargetKind::Path | TargetKind::Image
    ) {
        return Err(format!(
            "unsupported retained {} target #{} ({})",
            params.attribute_name,
            params.target_id,
            target_kind.label()
        ));
    }

    match params.attribute_name.as_str() {
        "x" | "y" | "cx" | "cy" => Ok(()),
        "width" | "height" | "r" | "rx" | "ry" | "font-size" => {
            if params.element_name == "rect"
                && matches!(params.attribute_name.as_str(), "rx" | "ry")
            {
                return Err(format!(
                    "unsupported retained {} rounded-rect target #{}",
                    params.attribute_name, params.target_id
                ));
            }

            let base = match params.attribute_name.as_str() {
                "width" => params.base_width,
                "height" => params.base_height,
                "r" | "rx" => params.base_width * 0.5,
                "ry" | "font-size" => params.base_height,
                _ => 0.0,
            };

            if base > 0.0 {
                Ok(())
            } else {
                Err(format!(
                    "unsupported retained {} on #{} with non-positive base",
                    params.attribute_name, params.target_id
                ))
            }
        }
        "textLength" => {
            let adjust = params.text_length_adjust.as_deref().unwrap_or("spacing");
            if adjust != "spacingAndGlyphs" {
                return Err(format!(
                    "unsupported retained textLength spacing mode on #{}",
                    params.target_id
                ));
            }

            let reference_len = params.text_glyph_length.unwrap_or(params.base_width);
            if reference_len > 0.0 {
                Ok(())
            } else {
                Err(format!(
                    "unsupported retained textLength on #{} with non-positive glyph length",
                    params.target_id
                ))
            }
        }
        other => Err(format!(
            "unsupported retained attribute '{}' on #{}",
            other, params.target_id
        )),
    }
}

fn validate_viewbox_target(
    tree: &usvg::Tree,
    target_id: &str,
    values: &[[f64; 4]],
) -> Result<(), String> {
    if !is_root_viewbox_target_alias(tree, target_id) {
        return Err(format!(
            "unsupported retained non-root viewBox target #{}",
            target_id
        ));
    }

    if values
        .iter()
        .all(|vb| usvg::Rect::new(vb[0], vb[1], vb[2], vb[3]).is_some())
    {
        Ok(())
    } else {
        Err("unsupported retained invalid root viewBox values".to_string())
    }
}

fn require_transform_target(tree: &usvg::Tree, target_id: &str, label: &str) -> Result<(), String> {
    match target_kind(tree, target_id) {
        TargetKind::Group | TargetKind::Path | TargetKind::Image => Ok(()),
        other => Err(format!(
            "unsupported retained {} target #{} ({})",
            label,
            target_id,
            other.label()
        )),
    }
}

fn validate_opacity_target(tree: &usvg::Tree, target_id: &str, attr: &str) -> Result<(), String> {
    let Some(node) = target_node(tree, target_id) else {
        return Err(format!("missing retained opacity target #{}", target_id));
    };

    match attr {
        "opacity" => match target_kind_from_node(&node) {
            TargetKind::Group => Ok(()),
            TargetKind::Path | TargetKind::Image => Ok(()),
            other => Err(format!(
                "unsupported retained opacity target #{} ({})",
                target_id,
                other.label()
            )),
        },
        "fill-opacity" | "stroke-opacity" => match target_kind_from_node(&node) {
            TargetKind::Path => Ok(()),
            other => Err(format!(
                "unsupported retained {} target #{} ({})",
                attr,
                target_id,
                other.label()
            )),
        },
        _ => Err(format!("unsupported retained opacity attribute '{}'", attr)),
    }
}

fn validate_color_target(tree: &usvg::Tree, target_id: &str, attr: &str) -> Result<(), String> {
    if !matches!(attr, "fill" | "stroke") {
        return Err(format!("unsupported retained color attribute '{}'", attr));
    }

    match target_kind(tree, target_id) {
        TargetKind::Path => Ok(()),
        other => Err(format!(
            "unsupported retained {} target #{} ({})",
            attr,
            target_id,
            other.label()
        )),
    }
}

fn validate_draw_target(tree: &usvg::Tree, target_id: &str, attr: &str) -> Result<(), String> {
    if !matches!(attr, "stroke-dasharray" | "stroke-dashoffset") {
        return Err(format!("unsupported retained draw attribute '{}'", attr));
    }

    match target_kind(tree, target_id) {
        TargetKind::Path => Ok(()),
        other => Err(format!(
            "unsupported retained {} target #{} ({})",
            attr,
            target_id,
            other.label()
        )),
    }
}

fn validate_set_target(
    tree: &usvg::Tree,
    target_id: &str,
    attr: &str,
    value: &str,
) -> Result<(), String> {
    if attr == "viewBox" {
        if !is_root_viewbox_target_alias(tree, target_id) {
            return Err(format!(
                "unsupported retained non-root viewBox target #{}",
                target_id
            ));
        }

        return parse_viewbox_rect(value)
            .map(|_| ())
            .ok_or_else(|| format!("unsupported retained viewBox value '{}'", value));
    }

    let Some(node) = target_node(tree, target_id) else {
        return Err(format!("missing retained set target #{}", target_id));
    };

    match attr {
        "opacity" => validate_opacity_target(tree, target_id, attr),
        "fill-opacity" | "stroke-opacity" => {
            value
                .parse::<f64>()
                .map_err(|_| format!("unsupported retained {} value '{}'", attr, value))?;
            validate_opacity_target(tree, target_id, attr)
        }
        "fill" | "stroke" => {
            if value != "none" && crate::utils::parse_color(value).is_none() {
                return Err(format!(
                    "unsupported retained {} value '{}' on #{}",
                    attr, value, target_id
                ));
            }

            validate_color_target(tree, target_id, attr)
        }
        "visibility" => {
            if !matches!(value, "visible" | "hidden" | "collapse") {
                return Err(format!(
                    "unsupported retained visibility value '{}' on #{}",
                    value, target_id
                ));
            }

            match target_kind_from_node(&node) {
                TargetKind::Group | TargetKind::Path | TargetKind::Image => Ok(()),
                other => Err(format!(
                    "unsupported retained visibility target #{} ({})",
                    target_id,
                    other.label()
                )),
            }
        }
        "display" => match target_kind_from_node(&node) {
            TargetKind::Group | TargetKind::Path | TargetKind::Image => Ok(()),
            other => Err(format!(
                "unsupported retained display target #{} ({})",
                target_id,
                other.label()
            )),
        },
        _ => Err(format!(
            "unsupported retained set attribute '{}' on #{}",
            attr, target_id
        )),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TargetKind {
    Root,
    Group,
    Path,
    Image,
    Unsupported,
    Missing,
}

impl TargetKind {
    fn label(self) -> &'static str {
        match self {
            TargetKind::Root => "root",
            TargetKind::Group => "group",
            TargetKind::Path => "path",
            TargetKind::Image => "image",
            TargetKind::Unsupported => "unsupported node",
            TargetKind::Missing => "missing target",
        }
    }
}

fn target_kind(tree: &usvg::Tree, target_id: &str) -> TargetKind {
    if target_id == ROOT_SVG_TARGET_ID {
        return TargetKind::Root;
    }

    target_node(tree, target_id)
        .map(|node| target_kind_from_node(&node))
        .unwrap_or(TargetKind::Missing)
}

fn target_node(tree: &usvg::Tree, target_id: &str) -> Option<usvg::Node> {
    if target_id == ROOT_SVG_TARGET_ID {
        return None;
    }

    tree.node_by_id(target_id)
}

fn target_kind_from_node(node: &usvg::Node) -> TargetKind {
    match *node.borrow() {
        usvg::NodeKind::Group(_) => TargetKind::Group,
        usvg::NodeKind::Path(_) => TargetKind::Path,
        usvg::NodeKind::Image(_) => TargetKind::Image,
        _ => TargetKind::Unsupported,
    }
}

fn is_root_viewbox_target_alias(tree: &usvg::Tree, target_id: &str) -> bool {
    if target_id == ROOT_SVG_TARGET_ID {
        return true;
    }

    // usvg 0.23 drops the root SVG element id from the tree, so root viewBox
    // animations targeting the actual <svg id="..."> appear as an unresolved id.
    !target_id.is_empty() && tree.node_by_id(target_id).is_none()
}

fn parse_viewbox_rect(value: &str) -> Option<usvg::Rect> {
    let nums: Vec<f64> = value
        .replace(',', " ")
        .split_whitespace()
        .filter_map(|part| part.parse::<f64>().ok())
        .collect();

    if nums.len() < 4 {
        return None;
    }

    usvg::Rect::new(nums[0], nums[1], nums[2], nums[3])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SmilTimeline;

    fn parse_plan(svg: &str) -> RetainedRenderPlan {
        let timeline = SmilTimeline::parse(svg).expect("timeline");
        let tree = usvg::Tree::from_str(svg, &usvg::Options::default().to_ref()).expect("tree");
        classify_retained_render(&timeline.primitives, &tree)
    }

    #[test]
    fn retained_plan_accepts_safe_subset() {
        let svg = r##"
        <svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 100">
          <rect id="box" x="10" y="10" width="20" height="20" fill="#f00">
            <animate attributeName="fill" values="#f00;#0f0" dur="1s" />
            <animateTransform attributeName="transform" type="translate" values="0 0;40 0" dur="1s" />
          </rect>
        </svg>
        "##;

        let plan = parse_plan(svg);
        assert!(plan.eligible, "{plan:?}");
    }

    #[test]
    fn retained_plan_accepts_morph_path_target() {
        let svg = r#"
        <svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 100">
          <path id="p" d="M0 0 L10 0 L10 10 Z">
            <animate attributeName="d" values="M0 0 L10 0 L10 10 Z;M0 0 L20 0 L20 20 Z" dur="1s" />
          </path>
        </svg>
        "#;

        let plan = parse_plan(svg);
        assert!(plan.eligible, "{plan:?}");
    }

    #[test]
    fn retained_plan_accepts_root_viewbox() {
        let svg = r##"
        <svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 100">
          <animate attributeName="viewBox" values="0 0 100 100;25 25 50 50" dur="1s" />
          <rect width="100" height="100" fill="#f00"/>
        </svg>
        "##;

        let plan = parse_plan(svg);
        assert!(plan.eligible, "{plan:?}");
    }

    #[test]
    fn retained_plan_accepts_dimension_transform_subset() {
        let svg = r##"
        <svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 100">
          <rect id="box" x="10" y="10" width="20" height="20" fill="#f00">
            <animate attributeName="width" values="20;40" dur="1s" />
            <animate attributeName="x" values="10;30" dur="1s" />
          </rect>
        </svg>
        "##;

        let plan = parse_plan(svg);
        assert!(plan.eligible, "{plan:?}");
    }

    #[test]
    fn retained_plan_rejects_text_length_spacing_mode() {
        let svg = r##"
        <svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 100">
          <text id="t1" x="10" y="20" textLength="40">TEST
            <animate attributeName="textLength" values="40;80" dur="1s" />
          </text>
        </svg>
        "##;

        let plan = parse_plan(svg);
        assert!(!plan.eligible, "{plan:?}");
        assert!(plan.reason.unwrap().contains("textLength"));
    }

    #[test]
    fn retained_plan_accepts_points_path_target() {
        let svg = r##"
        <svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 100">
          <polygon id="poly" points="10,10 90,10 50,90">
            <animate attributeName="points" values="10,10 90,10 50,90;20,20 80,20 50,80" dur="1s" />
          </polygon>
        </svg>
        "##;

        let plan = parse_plan(svg);
        assert!(plan.eligible, "{plan:?}");
    }

    #[test]
    fn retained_plan_rejects_animation_inside_clippath() {
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 100">
          <defs>
            <clipPath id="clip">
              <circle id="cc" cx="50" cy="50" r="10">
                <animate attributeName="r" values="10;40" dur="1s"/>
              </circle>
            </clipPath>
          </defs>
          <rect width="100" height="100" fill="#f00" clip-path="url(#clip)"/>
        </svg>"##;
        let plan = parse_plan(svg);
        assert!(!plan.eligible, "{plan:?}");
        let reason = plan.reason.unwrap();
        assert!(
            reason.contains("clipPath"),
            "reason should name the clipPath context, got: {reason}"
        );
    }

    #[test]
    fn retained_plan_accepts_static_opacity_wrapper_case() {
        let svg = r##"
        <svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 100">
          <circle id="dot" cx="50" cy="50" r="10" fill="#f00" opacity="0">
            <animate attributeName="opacity" values="0;1;0" dur="1s" />
          </circle>
        </svg>
        "##;

        let plan = parse_plan(svg);
        assert!(plan.eligible, "{plan:?}");
    }
}
