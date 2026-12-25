//! Priority classes (D7).

/// The queue a message is sent from. Classes are strictly ordered within a direction: a lower
/// number always goes first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Class {
    C0,
    C1,
    C2,
    /// A READ's reply sent as bulk (separate-flows F5): between C2 and C3.
    C2L,
    C3,
    C4,
    C5,
    U0,
    U1,
    U2,
    U3,
    U4,
}

impl Class {
    pub const ALL: &'static [Class] = &[
        Class::C0,
        Class::C1,
        Class::C2,
        Class::C2L,
        Class::C3,
        Class::C4,
        Class::C5,
        Class::U0,
        Class::U1,
        Class::U2,
        Class::U3,
        Class::U4,
    ];

    /// Local → remote classes are C, remote → local ones U.
    pub fn is_local_to_remote(self) -> bool {
        self < Class::U0
    }

    /// Bulk classes are paced by the bulk window and may use the extra lanes (D4, D8).
    pub fn is_bulk(self) -> bool {
        matches!(
            self,
            Class::C2L | Class::C3 | Class::C4 | Class::C5 | Class::U3 | Class::U4
        )
    }

    pub fn name(self) -> &'static str {
        const NAMES: [&str; 12] = [
            "C0", "C1", "C2", "C2L", "C3", "C4", "C5", "U0", "U1", "U2", "U3", "U4",
        ];
        NAMES[self as usize]
    }

    pub fn description(self) -> &'static str {
        match self {
            Class::C0 => "control: drives the other side's pacing and correctness; tiny",
            Class::C1 => "demand metadata: a process is blocked; metadata unblocks further lookups",
            Class::C2 => "demand data: a process is blocked",
            Class::C2L => {
                "demand data too large to send whole: DATA answering a READ, paced, cut into bulk \
                 frames with PACED_READS (separate-flows F5)"
            }
            Class::C3 => "predicted metadata: cheapest bytes, highest hit value",
            Class::C4 => "predicted data within the horizon (D12)",
            Class::C5 => {
                "speculative: pushes below the confidence threshold, only into idle bandwidth; \
                 the predictor demotes C4 pushes here"
            }
            Class::U0 => "control",
            Class::U1 => "demand: a process is blocked, or the user watches its output (D21)",
            Class::U2 => "hints: steer pushes; worthless when late, harmless when lost",
            Class::U3 => "journal: ordered, small",
            Class::U4 => "result data: drains when demand is idle, and at the end",
        }
    }
}
