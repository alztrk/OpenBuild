//! Test discovery and execution for OpenBuild.
//!
//! Will provide a parallel, process-isolated test runner (nextest model),
//! doctest support and content-based test-result caching. Depends on
//! `openbuild-engine`.

use openbuild_engine::Session;

/// Aggregated result of a test run.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TestSummary {
    /// Number of passing tests.
    pub passed: u32,
    /// Number of failing tests.
    pub failed: u32,
}

impl TestSummary {
    /// Collects the result of running the tests attached to a session.
    ///
    /// Phase 0 stub: test execution is not implemented yet, so the summary is
    /// always empty.
    #[must_use]
    pub fn collect(_session: &Session<'_>) -> Self {
        Self::default()
    }
}

#[cfg(test)]
mod tests {
    use super::TestSummary;

    #[test]
    fn starts_empty() {
        let summary = TestSummary::default();

        assert_eq!(summary.passed, 0);
        assert_eq!(summary.failed, 0);
    }
}
