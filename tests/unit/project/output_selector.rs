//! The `output` selector.

use super::*;

#[test]
fn the_default_output_keeps_the_whole_lines_at_the_end_of_a_successful_run() {
    let long = format!("start\n{}end", "őőő\n".repeat(MAVEN_OUTPUT_TAIL_BYTES));
    let mut run = run_with_output(MavenRunStatus::Success, &long, "short");

    run.apply_output(MavenOutputMode::default());

    assert!(run.stdout.len() <= MAVEN_OUTPUT_TAIL_BYTES);
    assert!(run.stdout.len() > MAVEN_OUTPUT_TAIL_BYTES - "őőő\n".len());
    assert!(run.stdout.starts_with("őőő\n"), "starts a line");
    assert!(run.stdout.ends_with("end"));
    assert!(long.ends_with(&run.stdout));
    assert!(run.stdout_truncated, "a shortened stream is reported");
    assert_eq!(run.stderr, "short");
    assert!(!run.stderr_truncated);
}

#[test]
fn failures_keep_the_full_bounded_output_unless_none_is_requested() {
    let long = "x".repeat(MAVEN_OUTPUT_TAIL_BYTES * 3);
    for status in [
        MavenRunStatus::BuildFailure,
        MavenRunStatus::Timeout,
        MavenRunStatus::RunnerError,
    ] {
        let mut tail = run_with_output(status.clone(), &long, &long);
        tail.apply_output(MavenOutputMode::Tail);
        assert_eq!(tail.stdout, long);
        assert_eq!(tail.stderr, long);
        assert!(!tail.stdout_truncated && !tail.stderr_truncated);

        let mut none = run_with_output(status, &long, &long);
        none.apply_output(MavenOutputMode::Omit);
        assert!(none.stdout.is_empty() && none.stderr.is_empty());
        assert!(none.stdout_truncated && none.stderr_truncated);
    }
}

#[test]
fn full_keeps_everything_and_none_leaves_empty_streams_accurate() {
    let long = "x".repeat(MAVEN_OUTPUT_TAIL_BYTES * 2);
    let mut full = run_with_output(MavenRunStatus::Success, &long, &long);
    full.apply_output(MavenOutputMode::Full);
    assert_eq!(full.stdout, long);
    assert!(!full.stdout_truncated);

    let mut none = run_with_output(MavenRunStatus::Success, &long, "");
    none.apply_output(MavenOutputMode::Omit);
    assert!(none.stdout.is_empty());
    assert!(none.stdout_truncated);
    assert!(!none.stderr_truncated, "an empty stream lost nothing");
}

#[test]
fn an_already_truncated_stream_stays_truncated_after_the_selector() {
    let mut run = run_with_output(MavenRunStatus::Success, "short", "");
    run.stdout_truncated = true;

    run.apply_output(MavenOutputMode::Tail);

    assert!(run.stdout_truncated);
}

#[test]
fn the_selector_keeps_the_classification_derived_from_the_full_output() {
    let stdout = format!(
        "[ERROR] Foo.java:[1,1] COMPILATION ERROR{}",
        "x".repeat(10_000)
    );
    let mut build =
        MavenBuildResult::from_run(run_with_output(MavenRunStatus::BuildFailure, &stdout, ""));
    let outcome = build.outcome.clone();
    let diagnostics = build.compiler_diagnostics.clone();

    build.apply_output(MavenOutputMode::Omit);

    assert_eq!(build.outcome, outcome);
    assert_eq!(build.compiler_diagnostics, diagnostics);
    assert!(build.run.stdout.is_empty());
}
