//! The frame of reference decoder of T1.3.2 on arbitrary bytes, and its round
//! trip; the input and the oracle are in `codec_common.rs`.

#![no_main]

#[path = "codec_common.rs"]
mod common;

use granite_columnar::codec::Codec;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| common::run(Codec::FrameOfReference, data));
