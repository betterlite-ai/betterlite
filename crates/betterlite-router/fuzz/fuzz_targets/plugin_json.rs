#![no_main]

use betterlite_router::routing_plugins::parse_plugin_context;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _context = parse_plugin_context(data);
});
