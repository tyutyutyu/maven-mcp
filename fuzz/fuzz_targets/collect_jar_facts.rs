#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| maven_mcp::index::fuzzing::collect_jar_facts(bytes));
