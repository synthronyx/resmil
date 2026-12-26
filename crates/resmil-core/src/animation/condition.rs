use crate::animation::time::SmilTime;

/// Represents a parsed SMIL timing condition from `begin` or `end` attributes.
/// E.g. "anim1.end+200ms", "click", "2s"
#[derive(Debug, Clone)]
pub struct SmilCondition {
    pub condition_type: ConditionType,
    /// The base element ID for syncbase conditions (e.g. "anim1")
    pub syncbase_id: String,
    /// The event name: "begin", "end", or an event like "click"
    pub event_name: String,
    /// Offset in ms
    pub offset: SmilTime,
    /// Whether this condition applies to the begin list (true) or end list (false)
    pub is_begin_condition: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ConditionType {
    /// A syncbase reference like "anim1.end+200ms"
    Syncbase,
    /// An event-based reference like "click"
    EventBase,
    /// A simple time offset like "2s"
    Offset,
}
