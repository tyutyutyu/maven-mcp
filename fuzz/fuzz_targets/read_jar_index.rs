#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| maven_mcp::index::fuzzing::read_jar_index(bytes));
