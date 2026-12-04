use serde::{Deserialize, Serialize};

/// Version of the JSON Lines record schema in this module.
pub const SCHEMA_VERSION: u32 = 1;

/// One frame, as one line in the log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameRecord {
    pub schema: u32,
    pub frame: u64,
    pub cpu: CpuTotals,
    pub queues: QueueSet,
    pub copy_bytes: u64,
    pub dropped_records: u64,
    pub error: Option<FrameError>,
}

/// CPU time attributed to one frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CpuTotals {
    /// Time spent on the title thread in `Spine::submit`.
    pub submit_ns: u64,
    /// Number of `Spine::submit` calls.
    pub submits: u64,
    /// Time the title thread spent in `wait_frames_ahead`.
    pub wait_ahead_ns: u64,
}

/// Per-frame totals for every queue. All three keys are always present.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueSet {
    pub direct: QueueTotals,
    pub compute: QueueTotals,
    pub copy: QueueTotals,
}

/// Submission counts and GPU durations for one queue.
///
/// `busy_ns` and `span_ns` are `Some(0)` when the queue ran nothing, and `None` when it
/// ran work that could not be timed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueTotals {
    /// Batches that reached `ExecuteCommandLists` on this queue.
    pub submissions: u64,
    pub timed: u64,
    pub untimed: u64,
    pub busy_ns: Option<u64>,
    pub span_ns: Option<u64>,
}

/// Why the log stopped on its final record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FrameError {
    DeviceRemoved,
    SpineFailed,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_record() -> FrameRecord {
        FrameRecord {
            schema: SCHEMA_VERSION,
            frame: 3,
            cpu: CpuTotals {
                submit_ns: 41200,
                submits: 5,
                wait_ahead_ns: 0,
            },
            queues: QueueSet {
                direct: QueueTotals {
                    submissions: 4,
                    timed: 4,
                    untimed: 0,
                    busy_ns: Some(182000),
                    span_ns: Some(240500),
                },
                compute: QueueTotals {
                    submissions: 0,
                    timed: 0,
                    untimed: 0,
                    busy_ns: Some(0),
                    span_ns: Some(0),
                },
                copy: QueueTotals {
                    submissions: 2,
                    timed: 0,
                    untimed: 2,
                    busy_ns: None,
                    span_ns: None,
                },
            },
            copy_bytes: 262144,
            dropped_records: 0,
            error: None,
        }
    }

    #[test]
    fn record_serializes_to_the_documented_shape() {
        let json = serde_json::to_string(&sample_record()).expect("the record serialises");
        insta::assert_snapshot!(json);
    }

    #[test]
    fn record_round_trips_through_json() {
        let record = sample_record();
        let json = serde_json::to_string(&record).expect("the record serialises");
        let decoded: FrameRecord = serde_json::from_str(&json).expect("the record deserialises");
        assert_eq!(decoded, record);
    }
}
