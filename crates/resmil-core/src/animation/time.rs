use std::cmp::Ordering;
use std::fmt;

/// A time value in SMIL, measured in milliseconds.
/// Special sentinel values use NaN (UNRESOLVED) and f64::INFINITY (INDEFINITE).
#[derive(Clone, Copy, Default)]
pub struct SmilTime(pub f64);

impl SmilTime {
    pub const EARLIEST: SmilTime = SmilTime(0.0);
    pub const INDEFINITE: SmilTime = SmilTime(f64::INFINITY);
    pub const UNRESOLVED: SmilTime = SmilTime(f64::NAN);

    pub fn is_finite(&self) -> bool {
        self.0.is_finite()
    }

    pub fn is_indefinite(&self) -> bool {
        self.0.is_infinite() && self.0.is_sign_positive()
    }

    pub fn is_unresolved(&self) -> bool {
        self.0.is_nan()
    }
}

impl fmt::Debug for SmilTime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SmilTime({:?})", self.0)
    }
}

impl PartialEq for SmilTime {
    fn eq(&self, other: &Self) -> bool {
        if self.0.is_nan() && other.0.is_nan() {
            return true; // Both unresolved are equal
        }
        self.0 == other.0
    }
}

impl Eq for SmilTime {}

impl PartialOrd for SmilTime {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for SmilTime {
    fn cmp(&self, other: &Self) -> Ordering {
        // NaN (unresolved) sorts after everything
        match (self.0.is_nan(), other.0.is_nan()) {
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Greater,
            (false, true) => Ordering::Less,
            (false, false) => self.0.partial_cmp(&other.0).unwrap_or(Ordering::Equal),
        }
    }
}

impl std::ops::Add for SmilTime {
    type Output = SmilTime;
    fn add(self, rhs: SmilTime) -> SmilTime {
        SmilTime(self.0 + rhs.0)
    }
}

impl std::ops::Sub for SmilTime {
    type Output = SmilTime;
    fn sub(self, rhs: SmilTime) -> SmilTime {
        SmilTime(self.0 - rhs.0)
    }
}

/// Origin of a time entry — used to track whether a time came from
/// an XML attribute or was dynamically resolved via an event/syncbase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SmilTimeOrigin {
    Attribute,
    Event,
    Script,
}

/// A sorted list of instance times (begin or end times).
/// Equivalent to Blink's `SMILInstanceTimeList`.
#[derive(Debug, Clone, Default)]
pub struct SmilInstanceTimeList {
    times: Vec<(SmilTime, SmilTimeOrigin)>,
}

impl SmilInstanceTimeList {
    pub fn append(&mut self, time: SmilTime, origin: SmilTimeOrigin) {
        self.times.push((time, origin));
        self.times.sort_by_key(|a| a.0);
    }

    pub fn times(&self) -> &[(SmilTime, SmilTimeOrigin)] {
        &self.times
    }

    pub fn is_empty(&self) -> bool {
        self.times.is_empty()
    }

    pub fn len(&self) -> usize {
        self.times.len()
    }

    /// Returns the next time strictly after `after`.
    pub fn next_after(&self, after: SmilTime) -> SmilTime {
        for &(t, _) in &self.times {
            if t > after {
                return t;
            }
        }
        SmilTime::UNRESOLVED
    }
}

/// An interval [begin, end).
#[derive(Debug, Clone, Copy)]
pub struct SmilInterval {
    pub begin: SmilTime,
    pub end: SmilTime,
}

impl PartialEq for SmilInterval {
    fn eq(&self, other: &Self) -> bool {
        self.begin == other.begin && self.end == other.end
    }
}

impl SmilInterval {
    pub fn unresolved() -> Self {
        Self {
            begin: SmilTime::UNRESOLVED,
            end: SmilTime::UNRESOLVED,
        }
    }

    pub fn contains(&self, time: SmilTime) -> bool {
        if self.begin.is_unresolved() || self.end.is_unresolved() {
            return false;
        }
        time >= self.begin && time < self.end
    }

    pub fn begins_after(&self, time: SmilTime) -> bool {
        if self.begin.is_unresolved() {
            return false;
        }
        self.begin > time
    }
}
