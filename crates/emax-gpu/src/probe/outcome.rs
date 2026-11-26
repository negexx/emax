use std::error::Error;
use std::fmt;
use std::str::FromStr;

use super::context::Halt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProbeName {
    HeapFromAddress,
    HeapFromFileMapping,
    GpuUploadHeap,
    AgsLoadDwordAtAddr,
    WaveSize64,
    FeatureMatrix,
    FileMappingCommitLeak,
}

impl ProbeName {
    pub const ALL: [ProbeName; 7] = [
        ProbeName::HeapFromAddress,
        ProbeName::HeapFromFileMapping,
        ProbeName::GpuUploadHeap,
        ProbeName::AgsLoadDwordAtAddr,
        ProbeName::WaveSize64,
        ProbeName::FeatureMatrix,
        ProbeName::FileMappingCommitLeak,
    ];

    /// Probes a plain `cargo xtask probe` runs.
    pub const DEFAULT: [ProbeName; 5] = [
        ProbeName::HeapFromAddress,
        ProbeName::GpuUploadHeap,
        ProbeName::AgsLoadDwordAtAddr,
        ProbeName::WaveSize64,
        ProbeName::FeatureMatrix,
    ];

    /// Destructive probes, run only on request.
    pub const OPT_IN: [ProbeName; 2] = [
        ProbeName::HeapFromFileMapping,
        ProbeName::FileMappingCommitLeak,
    ];

    /// True for probes that leave commit charge behind until the next reboot: opened
    /// file-mapping heaps keep roughly their size after the process exits.
    pub fn is_destructive(self) -> bool {
        self.estimated_commit_loss_mib().is_some()
    }

    /// Upper estimate of the commit a destructive probe loses, in MiB. For
    /// `heap_from_file_mapping` that is the 64 MiB and 256 MiB search opens, the 64 MiB copy
    /// heap and the 64 MiB `SEC_RESERVE` trial; for the leak probe, its one 256 MiB heap.
    pub fn estimated_commit_loss_mib(self) -> Option<u64> {
        match self {
            ProbeName::HeapFromFileMapping => Some(448),
            ProbeName::FileMappingCommitLeak => Some(256),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            ProbeName::HeapFromAddress => "heap_from_address",
            ProbeName::HeapFromFileMapping => "heap_from_file_mapping",
            ProbeName::GpuUploadHeap => "gpu_upload_heap",
            ProbeName::AgsLoadDwordAtAddr => "ags_load_dword_at_addr",
            ProbeName::WaveSize64 => "wave_size_64",
            ProbeName::FeatureMatrix => "feature_matrix",
            ProbeName::FileMappingCommitLeak => "file_mapping_commit_leak",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseProbeNameError(pub String);

impl fmt::Display for ParseProbeNameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "unknown probe {:?}", self.0)
    }
}

impl Error for ParseProbeNameError {}

impl FromStr for ProbeName {
    type Err = ParseProbeNameError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        ProbeName::ALL
            .into_iter()
            .find(|name| name.as_str() == s)
            .ok_or_else(|| ParseProbeNameError(s.to_owned()))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeStatus {
    Supported,
    Unsupported {
        reason: String,
    },
    Failed {
        stage: String,
        hresult: i32,
    },
    DeviceRemoved {
        reason_hresult: i32,
    },
    /// Not run, on purpose: for example because the commit headroom was below the safety
    /// margin. Says nothing about whether the feature works.
    Skipped {
        reason: String,
    },
}

/// How a probe that ran to its end turned out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Verdict {
    Supported,
    Unsupported(String),
    Skipped(String),
}

/// `0x80070057`-style text for an HRESULT.
pub fn hresult_hex(hresult: i32) -> String {
    format!("{:#010X}", hresult as u32)
}

#[derive(Debug, Clone, PartialEq)]
pub enum MeasuredValue {
    Bool(bool),
    U64(u64),
    Bytes(u64),
    Millis(f64),
    Text(String),
    Hresult(i32),
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProbeOutcome {
    pub name: ProbeName,
    pub status: ProbeStatus,
    pub debug_layer: bool,
    pub measurements: Vec<(String, MeasuredValue)>,
}

impl ProbeOutcome {
    pub fn measurement(&self, key: &str) -> Option<&MeasuredValue> {
        self.measurements
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MachineInfo {
    pub adapter_name: String,
    pub vendor_id: u32,
    pub device_id: u32,
    /// User-mode driver version from `IDXGIAdapter::CheckInterfaceSupport`, as `a.b.c.d`.
    pub driver_version: String,
    pub dedicated_vram: u64,
    pub os_build: String,
    /// Which D3D12 runtime is loaded: `"os"` or `"agility <version>"`.
    pub runtime: String,
}

pub(crate) type Measurements = Vec<(String, MeasuredValue)>;

pub(crate) trait Record {
    fn record(&mut self, key: &str, value: MeasuredValue);
}

impl Record for Measurements {
    fn record(&mut self, key: &str, value: MeasuredValue) {
        self.push((key.to_owned(), value));
    }
}

/// Turns a probe's internal result into the outcome the runner reports.
pub(crate) fn conclude(
    name: ProbeName,
    debug_layer: bool,
    measurements: Measurements,
    result: Result<Verdict, Halt>,
) -> ProbeOutcome {
    let status = match result {
        Ok(Verdict::Supported) => ProbeStatus::Supported,
        Ok(Verdict::Unsupported(reason)) => ProbeStatus::Unsupported { reason },
        Ok(Verdict::Skipped(reason)) => ProbeStatus::Skipped { reason },
        Err(Halt::Failed { stage, hresult }) => ProbeStatus::Failed {
            stage: stage.to_owned(),
            hresult,
        },
        Err(Halt::Removed(reason_hresult)) => ProbeStatus::DeviceRemoved { reason_hresult },
    };
    ProbeOutcome {
        name,
        status,
        debug_layer,
        measurements,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_names_round_trip() {
        for name in ProbeName::ALL {
            assert_eq!(name.as_str().parse::<ProbeName>(), Ok(name));
        }
        assert_eq!(ProbeName::HeapFromAddress.as_str(), "heap_from_address");
        assert_eq!(
            ProbeName::HeapFromFileMapping.as_str(),
            "heap_from_file_mapping"
        );
        assert_eq!(ProbeName::GpuUploadHeap.as_str(), "gpu_upload_heap");
        assert_eq!(
            ProbeName::AgsLoadDwordAtAddr.as_str(),
            "ags_load_dword_at_addr"
        );
        assert_eq!(ProbeName::WaveSize64.as_str(), "wave_size_64");
        assert_eq!(ProbeName::FeatureMatrix.as_str(), "feature_matrix");
        assert_eq!(
            ProbeName::FileMappingCommitLeak.as_str(),
            "file_mapping_commit_leak"
        );
    }

    #[test]
    fn unknown_probe_name_is_rejected() {
        assert_eq!(
            "heap".parse::<ProbeName>(),
            Err(ParseProbeNameError("heap".to_owned()))
        );
    }

    #[test]
    fn conclude_maps_each_result_to_its_status() {
        let failed = conclude(
            ProbeName::FeatureMatrix,
            true,
            Vec::new(),
            Err(Halt::Failed {
                stage: "open",
                hresult: -5,
            }),
        );
        assert_eq!(
            failed.status,
            ProbeStatus::Failed {
                stage: "open".to_owned(),
                hresult: -5
            }
        );
        let removed = conclude(
            ProbeName::FeatureMatrix,
            true,
            Vec::new(),
            Err(Halt::Removed(-7)),
        );
        assert_eq!(
            removed.status,
            ProbeStatus::DeviceRemoved { reason_hresult: -7 }
        );
        let unsupported = conclude(
            ProbeName::FeatureMatrix,
            true,
            Vec::new(),
            Ok(Verdict::Unsupported("nope".to_owned())),
        );
        assert_eq!(
            unsupported.status,
            ProbeStatus::Unsupported {
                reason: "nope".to_owned()
            }
        );
        let skipped = conclude(
            ProbeName::HeapFromAddress,
            true,
            Vec::new(),
            Ok(Verdict::Skipped("margin".to_owned())),
        );
        assert_eq!(
            skipped.status,
            ProbeStatus::Skipped {
                reason: "margin".to_owned()
            }
        );
    }

    #[test]
    fn conclude_keeps_the_debug_layer_flag() {
        let outcome = conclude(
            ProbeName::FeatureMatrix,
            false,
            Vec::new(),
            Ok(Verdict::Supported),
        );
        assert!(!outcome.debug_layer);
    }

    #[test]
    fn destructive_probes_are_exactly_the_opt_in_set() {
        for name in ProbeName::OPT_IN {
            assert!(name.is_destructive(), "{name:?}");
            assert!(name.estimated_commit_loss_mib().is_some());
        }
        for name in ProbeName::DEFAULT {
            assert!(!name.is_destructive(), "{name:?}");
        }
        assert!(ProbeName::HeapFromFileMapping.is_destructive());
        assert!(ProbeName::FileMappingCommitLeak.is_destructive());
    }

    #[test]
    fn default_and_opt_in_probes_partition_all_probes() {
        let mut combined: Vec<ProbeName> = ProbeName::DEFAULT
            .into_iter()
            .chain(ProbeName::OPT_IN)
            .collect();
        assert_eq!(combined.len(), ProbeName::ALL.len());
        for name in ProbeName::ALL {
            let count = combined.iter().filter(|n| **n == name).count();
            assert_eq!(count, 1, "{name:?} must be in exactly one list");
        }
        combined.dedup();
        assert_eq!(combined.len(), ProbeName::ALL.len());
    }

    #[test]
    fn hresult_hex_prints_the_unsigned_value() {
        assert_eq!(hresult_hex(0x8007_0057_u32 as i32), "0x80070057");
        assert_eq!(hresult_hex(0), "0x00000000");
    }
}
