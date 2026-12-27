#![no_main]

use libfuzzer_sys::fuzz_target;

// Exercise the parent's exact decoder without linking a JavaScript runtime.
#[path = "../../crates/splinterm-mcp/src/code/frame.rs"]
mod frame;

fuzz_target!(|bytes: &[u8]| {
    match frame::decode(bytes) {
        Some(frame::Frame::Call { id, op, args }) => {
            std::hint::black_box(op);
            assert!(id != 0 && args.is_object());
        }
        Some(frame::Frame::Done { result }) => drop(result),
        Some(frame::Frame::Uncaught { id }) => {
            std::hint::black_box(id);
        }
        Some(frame::Frame::Fault { fault }) => {
            std::hint::black_box(fault);
        }
        None => {}
    }
});
