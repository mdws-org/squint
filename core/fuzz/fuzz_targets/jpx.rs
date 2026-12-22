//! A JPEG 2000 picture as one inside a PDF is read: the JP2 box walk, the
//! codestream's main header, and the decoder behind them. A picture that
//! comes back has the size its header gave.
#![no_main]
use libfuzzer_sys::fuzz_target;
use squint_core::pdf;

fuzz_target!(|data: &[u8]| {
    if let Some((width, height, pixels)) = pdf::fuzz_jpx(data) {
        assert_eq!(pixels, width * height);
    }
});
