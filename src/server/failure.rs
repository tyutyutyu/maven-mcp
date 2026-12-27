//! How failures of heavy jobs, reads and lookups become MCP errors.

use rmcp::ErrorData;

use crate::blocking::HeavyWorkError;
use crate::index::{
    AmbiguousClassName, ArchiveLimit, ArtifactOutsideRepository, MemoryBudgetExceeded,
};

pub(super) fn heavy_work_error(error: HeavyWorkError) -> ErrorData {
    ErrorData::internal_error(error.to_string(), None)
}

/// An archive limit is a configuration boundary, not a server fault: its message names the
/// archive file and the limit. Anything else is a read failure.
pub(super) fn read_error(error: anyhow::Error) -> ErrorData {
    if let Some(limit) = error.downcast_ref::<ArchiveLimit>() {
        ErrorData::invalid_params(limit.to_string(), None)
    } else if let Some(exceeded) = error.downcast_ref::<MemoryBudgetExceeded>() {
        ErrorData::invalid_params(exceeded.to_string(), None)
    } else {
        ErrorData::internal_error(error.to_string(), None)
    }
}

/// An ambiguous class name is the caller's to fix.
pub(super) fn class_lookup_error(error: anyhow::Error) -> ErrorData {
    if error.is::<AmbiguousClassName>() {
        ErrorData::invalid_params(error.to_string(), None)
    } else {
        read_error(error)
    }
}

pub(super) fn artifact_lookup_error(error: anyhow::Error) -> ErrorData {
    if error.is::<ArtifactOutsideRepository>() {
        ErrorData::invalid_params(error.to_string(), None)
    } else {
        read_error(error)
    }
}
