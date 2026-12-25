//! Sound devices where the game gives a mod none (a WebAssembly build): voice chat stays
//! silent there. The native build, which players run, uses `audio.rs`.

use crate::voice::Shared;
use std::sync::Arc;

pub fn device_names() -> (Vec<String>, Vec<String>) {
    (Vec::new(), Vec::new())
}

pub struct AudioIo;

impl AudioIo {
    pub fn start(_: Arc<Shared>) -> Self {
        AudioIo
    }

    pub fn stop(&mut self) {}
}
