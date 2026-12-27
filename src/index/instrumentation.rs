//! Counters through which unit tests observe what a search does.

#[cfg(test)]
thread_local! {
    /// Number of `ClassArchive::open` calls on this thread, for open-count regressions.
    pub(super) static ARCHIVE_OPENS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
thread_local! {
    /// Number of units (class files, class facts or hierarchy edges) the full-scan searches
    /// visited on this thread, for scan-free and cancellation regressions.
    pub(super) static SCANNED_UNITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// The job to cancel once [`SCANNED_UNITS`] reaches the given count.
    pub(super) static CANCEL_AT_UNIT: std::cell::RefCell<Option<(usize, tokio_util::sync::CancellationToken)>> =
        const { std::cell::RefCell::new(None) };
    /// Number of result JAR summaries built on this thread, for materialization regressions.
    pub(super) static SUMMARIES_BUILT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// The most candidates a member search retained on this thread, for retention
    /// regressions.
    pub(super) static MEMBER_CANDIDATES_PEAK: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Marks one unit of a full-scan search as visited; does nothing outside unit tests.
pub(super) fn note_scanned_unit() {
    #[cfg(test)]
    {
        let visited = SCANNED_UNITS.with(|units| {
            units.set(units.get() + 1);
            units.get()
        });
        CANCEL_AT_UNIT.with(|cancel| {
            if let Some((unit, token)) = cancel.borrow().as_ref()
                && visited == *unit
            {
                token.cancel();
            }
        });
    }
}
