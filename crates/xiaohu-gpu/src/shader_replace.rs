//! Clean-room no-op shader replacement interface (GPL-3.0-or-later).
//!
//! Xiaohu ships zero game-specific shader replacement blobs; every shader is
//! translated generically from console bytecode by `xiaohu-shader`.

use std::path::PathBuf;

use xiaohu_shader::{HwStage, NativeProgram, emit::HostShader};

pub fn open() -> Result<(), String> {
    Ok(())
}

pub fn stage_name(stage: HwStage) -> Option<&'static str> {
    match stage {
        HwStage::Cs => Some("compute"),
        HwStage::Ps => Some("pixel"),
        HwStage::Vs => Some("vertex"),
        HwStage::Ms => Some("mesh"),
        _ => None,
    }
}

pub fn apply(_hash: &str, _stage: &str, _shader: &mut HostShader) -> Option<PathBuf> {
    None
}

pub fn without_translation(_hash: &str, _stage: &str, _native: &NativeProgram) -> Option<HostShader> {
    None
}

pub fn untranslated(_hash: &str, _stage: &str) {}

pub fn counts() -> [usize; 3] {
    [0, 0, 0]
}

pub fn report() {}

pub(crate) fn heap_structures(_hash: &str) -> bool {
    false
}
