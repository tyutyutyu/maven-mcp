#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|bytes: &[u8]| maven_mcp::index::fuzzing::preflight_archive(bytes));
