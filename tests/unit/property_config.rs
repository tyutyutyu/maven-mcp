//! Case count and persistence shared by the property tests of the unit test modules.

use proptest::test_runner::Config;

/// `cases` generated inputs per property, so the gate stays fast; `PROPTEST_CASES` overrides
/// it for a deeper local run. No seed file is written: a counterexample that is worth keeping
/// becomes an ordinary example test.
pub(crate) fn config(cases: u32) -> Config {
    let default = Config::default();
    Config {
        cases: if std::env::var_os("PROPTEST_CASES").is_some() {
            default.cases
        } else {
            cases
        },
        failure_persistence: None,
        ..default
    }
}
