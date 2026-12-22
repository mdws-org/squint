//! The recipe validator: any bytes at all are either a recipe or a list of
//! what is wrong with them, never a panic and never an empty list.
#![no_main]
use libfuzzer_sys::fuzz_target;
use squint_core::recipe;

fuzz_target!(|data: &[u8]| {
    if let Err(problems) = recipe::parse(data) {
        assert!(!problems.is_empty());
    }
});
