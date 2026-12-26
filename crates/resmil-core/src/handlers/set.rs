use crate::attributes::extract_smil_attrs;
use crate::schema::{Primitive, SetParams};
use roxmltree::Node;

pub fn handle_set(
    node: Node,
    target_id: &str,
    _start_ms: f64,
    _dur_ms: f64,
    _viewbox: Option<&str>,
) -> Option<Primitive> {
    let smil = extract_smil_attrs(&node);
    let to_value = node.attribute("to").unwrap_or("").to_string();

    Some(Primitive::Set(SetParams {
        target_id: target_id.to_string(),
        attribute_name: smil.attribute_name.clone(),
        to_value,
        smil: Box::new(smil),
    }))
}
