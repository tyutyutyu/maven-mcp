//! What the server reads from Maven's console output: plain text without terminal escape
//! sequences, the compiler diagnostics and the Surefire and Failsafe test counters.

use std::borrow::Cow;

use super::{CompilerDiagnostic, maven_log_message};

/// Indented lines that one compiler diagnostic keeps at most.
const MAX_CONTINUATION_LINES: usize = 16;

/// `text` without ANSI escape sequences. The structured runs disable Maven's colors, but
/// plugins and forked processes may still write them.
pub(crate) fn strip_ansi(text: &str) -> Cow<'_, str> {
    if !text.contains('\x1b') {
        return Cow::Borrowed(text);
    }
    let mut plain = String::with_capacity(text.len());
    let mut characters = text.chars().peekable();
    while let Some(character) = characters.next() {
        if character != '\x1b' {
            plain.push(character);
        } else if characters.next_if_eq(&'[').is_some() {
            // Parameter and intermediate bytes, then the one byte that ends the sequence.
            while characters
                .next_if(|next| (' '..='?').contains(next))
                .is_some()
            {}
            characters.next_if(|next| ('@'..='~').contains(next));
        }
    }
    Cow::Owned(plain)
}

/// Whether a `Tests run:` summary line of Surefire or Failsafe counts a failure or an error.
pub(super) fn reports_test_failures(output: &str) -> bool {
    output
        .lines()
        .filter_map(|line| maven_log_message(line).strip_prefix("Tests run: "))
        .any(|counts| {
            let mut counters = counts.split(',');
            let counts_tests = counters
                .next()
                .is_some_and(|run| run.trim().parse::<u64>().is_ok());
            counts_tests
                && counters
                    .filter_map(|counter| counter.split_once(':'))
                    .filter(|(name, _)| matches!(name.trim(), "Failures" | "Errors"))
                    .filter_map(|(_, count)| count.split_whitespace().next()?.parse::<u64>().ok())
                    .any(|count| count > 0)
        })
}

/// The compiler error lines, each with the indented lines that continue it, such as the
/// `symbol:` and `location:` lines of javac.
pub(super) fn compiler_diagnostics(output: &str) -> Vec<CompilerDiagnostic> {
    let mut diagnostics = Vec::<CompilerDiagnostic>::new();
    let mut continuation_room = 0;
    for line in output.lines() {
        if continuation_room > 0
            && let Some(continuation) = continuation_line(line)
            && let Some(diagnostic) = diagnostics.last_mut()
        {
            diagnostic.message.push('\n');
            diagnostic.message.push_str(continuation);
            continuation_room -= 1;
            continue;
        }
        continuation_room = 0;
        if !line.contains("[ERROR]") {
            continue;
        }
        let in_source = line.contains(".java:[") || line.contains(".kt:[");
        if in_source || line.to_lowercase().contains("compilation") {
            diagnostics.push(CompilerDiagnostic {
                message: line.trim().to_owned(),
            });
            if in_source {
                continuation_room = MAX_CONTINUATION_LINES;
            }
        }
    }
    diagnostics
}

/// The text of an indented line, which Maven writes with or without its `[ERROR]` level.
fn continuation_line(line: &str) -> Option<&str> {
    let text = if line.starts_with("[ERROR]") {
        maven_log_message(line)
    } else {
        line.trim_end()
    };
    (text.starts_with([' ', '\t']) && !text.trim_start().is_empty()).then_some(text)
}
