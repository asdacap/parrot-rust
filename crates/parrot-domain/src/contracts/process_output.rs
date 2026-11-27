//! Usefulness assessment of captured process output.

use super::async_ops::{BoxFuture, Cancellation, OperationError};
use std::sync::Arc;

/// Non-overlapping regions of complete captured output, in source order.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProcessOutputRegions {
    pub head: String,
    pub middle: String,
    pub tail: String,
}

impl ProcessOutputRegions {
    pub fn partition(output: &str) -> Self {
        let lines: Vec<_> = output.split_inclusive('\n').collect();
        let head_end = lines.len().min(5);
        let tail_start = lines.len().saturating_sub(5).max(head_end);
        Self {
            head: lines[..head_end].concat(),
            middle: lines[head_end..tail_start].concat(),
            tail: lines[tail_start..].concat(),
        }
    }
}

/// Each answer independently controls inclusion of the corresponding region.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProcessOutputSelection {
    pub head: bool,
    pub middle: bool,
    pub tail: bool,
}

/// Resolves the currently selected assessor before output is materialized.
/// None leaves process output on the existing bounded-preview path.
pub trait ProcessOutputAssessorSource: Send + Sync {
    fn resolve(&self) -> Result<Option<Arc<dyn ProcessOutputAssessor>>, String>;
}

/// Assesses complete output without changing it. Failures permit the existing
/// bounded preview fallback; cancellation remains distinct from failure.
pub trait ProcessOutputAssessor: Send + Sync {
    fn assess<'a>(
        &'a self,
        command: &'a str,
        regions: &'a ProcessOutputRegions,
        cancellation: &'a dyn Cancellation,
    ) -> BoxFuture<'a, Result<ProcessOutputSelection, OperationError<String>>>;
}

/// Resolves one selected provider-qualified model without materializing output.
pub trait ProcessOutputAssessorResolver: Send + Sync {
    fn resolve(&self, model: &str) -> Result<Option<Arc<dyn ProcessOutputAssessor>>, String>;
}
