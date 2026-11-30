//! Bounded device-removal diagnostics from DRED's auto breadcrumbs.
//!
//! Auto breadcrumbs are enabled process-wide before the smoke device is created. After a
//! removal the runtime owns the breadcrumb list, so it is read only while the device is alive,
//! traversal stops after [`MAX_NODES`] nodes, and only the count and last-value pointer of each
//! node are read. Object names and the command-history array are never copied.

use std::fmt;

use windows::Win32::Graphics::Direct3D12::{
    D3D12_AUTO_BREADCRUMB_NODE, D3D12_DRED_ENABLEMENT_FORCED_ON, D3D12GetDebugInterface,
    ID3D12Device, ID3D12DeviceRemovedExtendedData, ID3D12DeviceRemovedExtendedDataSettings,
};
use windows::core::{HRESULT, Interface};

use super::FirstFrameFailure;

/// The most breadcrumb nodes a summary keeps; a longer runtime list is reported as truncated.
pub(super) const MAX_NODES: usize = 8;

/// The fixed label every bounded breadcrumb entry carries. Object names and command history are
/// deliberately not part of the summary.
const LABEL: &str = "breadcrumb";

/// Why the DRED diagnostics could not be collected. Diagnostics never replace the device error
/// that prompted them; this type is only logged.
#[derive(Debug)]
pub(super) enum DredError {
    /// The debug interface or the device's DRED interface is unavailable.
    Unavailable(windows::core::Error),
    /// `D3D12GetDebugInterface` succeeded without returning the settings interface.
    MissingInterface,
    /// Reading the auto-breadcrumb output failed.
    Query(windows::core::Error),
}

impl fmt::Display for DredError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DredError::Unavailable(error) => write!(f, "DRED is unavailable: {error}"),
            DredError::MissingInterface => {
                f.write_str("D3D12GetDebugInterface returned no DRED settings")
            }
            DredError::Query(error) => {
                write!(f, "reading DRED auto breadcrumbs failed: {error}")
            }
        }
    }
}

impl std::error::Error for DredError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            DredError::Unavailable(error) | DredError::Query(error) => Some(error),
            DredError::MissingInterface => None,
        }
    }
}

/// One node's bounded DRED progress.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct NodeProgress {
    pub(super) breadcrumbs: u32,
    pub(super) progress: Option<u32>,
}

/// One fixed-label entry of a bounded DRED summary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct BreadcrumbEntry {
    pub(super) label: &'static str,
    pub(super) breadcrumbs: u32,
    pub(super) progress: Option<u32>,
}

/// The bounded summary of the runtime's auto-breadcrumb list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct BreadcrumbSummary {
    pub(super) entries: Vec<BreadcrumbEntry>,
    pub(super) truncated: bool,
}

/// Enables DRED auto breadcrumbs process-wide. This must run before the device is created.
pub(super) fn enable() -> Result<(), DredError> {
    let mut settings: Option<ID3D12DeviceRemovedExtendedDataSettings> = None;
    // SAFETY: `settings` is a live out slot for the requested interface and no other arguments
    // are passed.
    unsafe { D3D12GetDebugInterface(&mut settings) }.map_err(DredError::Unavailable)?;
    let settings = settings.ok_or(DredError::MissingInterface)?;
    // SAFETY: the settings interface is live and belongs to this process; the call only stores
    // the auto-breadcrumb enablement. Page-fault collection is not used, so it stays at its
    // system-controlled default.
    unsafe {
        settings.SetAutoBreadcrumbsEnablement(D3D12_DRED_ENABLEMENT_FORCED_ON);
    }
    Ok(())
}

/// Reads the device's bounded auto-breadcrumb list. The device must still be alive.
pub(super) fn collect(device: &ID3D12Device) -> Result<BreadcrumbSummary, DredError> {
    let dred: ID3D12DeviceRemovedExtendedData = device.cast().map_err(DredError::Unavailable)?;
    // SAFETY: the device owns `dred` and is alive, so the runtime-owned output and the nodes it
    // heads remain valid for the whole traversal below.
    let output = unsafe { dred.GetAutoBreadcrumbsOutput() }.map_err(DredError::Query)?;
    // SAFETY: the head is null or a runtime-owned node reachable while the device is alive.
    Ok(unsafe { read_nodes(output.pHeadAutoBreadcrumbNode) })
}

/// Walks at most [`MAX_NODES`] + 1 runtime-owned nodes, checking every pointer, and summarizes
/// their progress. Only `BreadcrumbCount`, `pLastBreadcrumbValue` and `pNext` are read.
///
/// # Safety
///
/// `head` must be null or point at a live runtime-owned `D3D12_AUTO_BREADCRUMB_NODE` list owned
/// by a device that is still alive.
pub(super) unsafe fn read_nodes(head: *const D3D12_AUTO_BREADCRUMB_NODE) -> BreadcrumbSummary {
    let mut nodes = Vec::new();
    let mut current = head;
    for _ in 0..=MAX_NODES {
        // SAFETY: the caller guarantees `current` is null or a live runtime-owned node.
        let Some(node) = (unsafe { current.as_ref() }) else {
            break;
        };
        let progress = if node.pLastBreadcrumbValue.is_null() {
            None
        } else {
            // SAFETY: a non-null last-value pointer points at one readable `u32` owned by the
            // live runtime list.
            Some(unsafe { *node.pLastBreadcrumbValue })
        };
        nodes.push(NodeProgress {
            breadcrumbs: node.BreadcrumbCount,
            progress,
        });
        current = node.pNext;
    }
    summarize(nodes)
}

/// Keeps at most [`MAX_NODES`] entries and reports whether more were available.
pub(super) fn summarize(nodes: impl IntoIterator<Item = NodeProgress>) -> BreadcrumbSummary {
    let mut entries = Vec::new();
    let mut truncated = false;
    for node in nodes {
        if entries.len() == MAX_NODES {
            truncated = true;
            break;
        }
        entries.push(BreadcrumbEntry {
            label: LABEL,
            breadcrumbs: node.breadcrumbs,
            progress: node.progress,
        });
    }
    BreadcrumbSummary { entries, truncated }
}

/// The logged removal diagnostic: the device's own removal HRESULT, the run's first failure, and
/// either the bounded breadcrumbs or why they are unavailable.
pub(super) struct RemovalDiagnostic<'a> {
    pub(super) device_hresult: HRESULT,
    pub(super) first_failure: Option<&'a FirstFrameFailure>,
    pub(super) breadcrumbs: Result<BreadcrumbSummary, DredError>,
}

impl RemovalDiagnostic<'_> {
    /// Emits the device HRESULT before the first failure and the breadcrumbs, so an unavailable
    /// DRED interface can never hide why the device went away.
    fn log(&self) {
        tracing::error!(
            device_hresult = %self.device_hresult,
            "the device was removed"
        );
        match self.first_failure {
            Some(failure) => {
                let hresult = failure.hresult().map(HRESULT);
                tracing::error!(
                    operation = ?failure.operation,
                    hresult = ?hresult,
                    accepted = failure.accepted,
                    "the run's first failure"
                );
            }
            None => tracing::warn!("the device removal has no recorded first failure"),
        }
        match &self.breadcrumbs {
            Ok(summary) => {
                tracing::error!(
                    nodes = summary.entries.len(),
                    truncated = summary.truncated,
                    "DRED auto breadcrumb summary"
                );
                for entry in &summary.entries {
                    tracing::error!(
                        label = entry.label,
                        breadcrumbs = entry.breadcrumbs,
                        progress = ?entry.progress,
                        "DRED auto breadcrumb"
                    );
                }
            }
            Err(error) => tracing::warn!(%error, "DRED auto breadcrumbs unavailable"),
        }
    }
}

/// Logs the removal diagnostic and returns it unchanged. The device HRESULT is emitted first,
/// before anything that can fail, and the first failure keeps its operation, HRESULT and accepted
/// count. A failed collection is a warning, never a replacement for the errors that prompted it.
pub(super) fn log_removal<'a>(
    device_hresult: HRESULT,
    first_failure: Option<&'a FirstFrameFailure>,
    collected: Result<BreadcrumbSummary, DredError>,
) -> RemovalDiagnostic<'a> {
    let diagnostic = RemovalDiagnostic {
        device_hresult,
        first_failure,
        breadcrumbs: collected,
    };
    diagnostic.log();
    diagnostic
}
