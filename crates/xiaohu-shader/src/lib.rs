//! Xbox Series shaders to host shaders.
//!
//! An Xbox Series shader is a standard DXBC container ([`dxbc`]). Its `DXIL`
//! part ([`dxil`]) may carry Xbox additions around the LLVM bitcode: an
//! `XDAT` table before it indexing blobs after it, among them `xbop`
//! (compiler options) and the zlib-compressed GFX10 code. The bitcode may use
//! console-only intrinsics, so the GFX10 code is translated in general.

pub mod bvh;
pub mod dxbc;
pub mod dxil;
pub mod emit;
#[doc(hidden)]
pub mod fx;
pub mod gfx10;
pub mod io;
pub mod ir;
pub mod native;
pub mod resource;
pub mod spill;
pub mod structure;

pub use dxbc::{Container, FourCC, Part};
pub use dxil::{DxilProgram, ShaderKind, XboxExtras};
pub use native::{
    HwStage, NativeProgram, ResourceType, RootParam, RootType, UsedResource, native_programs,
};

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ShaderError {
    #[error("not a DXBC container")]
    NotDxbc,
    #[error("malformed shader: {0}")]
    Malformed(&'static str),
    #[error("GFX10 code at {offset:#x}: {reason}")]
    Isa { offset: usize, reason: &'static str },
    /// Valid code the translator cannot handle yet: an opcode name or a construct.
    #[error("GFX10 code at {offset:#x}: {what} is not supported")]
    Unsupported { offset: usize, what: &'static str },
}

/// The translator's own sources, by which translations kept on disk tell
/// whether this translator made them (`xiaohu-gpu` `shader_cache`): a
/// rebuild that changed no file here keeps them (the fork xiaohu-amd,
/// 4436f8f1). Every source file of the crate but the data files of the
/// rules by hash (`emit/by_hash/*.rs` and `emit/sites/table.rs`, the
/// tables read by the code of `emit::by_hash` and `emit::sites`): each
/// translation is kept by what of them applies to its program instead
/// ([`emit::rules_for`]).
pub fn sources() -> &'static [&'static str] {
    &[
        include_str!("bvh.rs"),
        include_str!("dxbc.rs"),
        include_str!("dxil.rs"),
        include_str!("emit/alike.rs"),
        include_str!("emit/bitcode.rs"),
        include_str!("emit/bitcode/opt.rs"),
        include_str!("emit/bitcode/pairs.rs"),
        include_str!("emit/buffer_tests.rs"),
        include_str!("emit/by_hash.rs"),
        include_str!("emit/container.rs"),
        include_str!("emit/counted.rs"),
        include_str!("emit/halves.rs"),
        include_str!("emit/intersect.rs"),
        include_str!("emit/lower.rs"),
        include_str!("emit/lower/perm.rs"),
        include_str!("emit/made.rs"),
        include_str!("emit/mod.rs"),
        include_str!("emit/own_bits.rs"),
        include_str!("emit/rect.rs"),
        include_str!("emit/rayquery.rs"),
        include_str!("emit/sampler.rs"),
        include_str!("emit/shader.rs"),
        include_str!("emit/sites.rs"),
        include_str!("emit/threading.rs"),
        include_str!("emit/wave.rs"),
        include_str!("fx.rs"),
        include_str!("gfx10/fields.rs"),
        include_str!("gfx10/mod.rs"),
        include_str!("gfx10/opcodes.rs"),
        include_str!("gfx10/sp3.rs"),
        include_str!("io.rs"),
        include_str!("ir.rs"),
        include_str!("lib.rs"),
        include_str!("native.rs"),
        include_str!("resource.rs"),
        include_str!("spill.rs"),
        include_str!("structure.rs"),
    ]
}

/// The switches the translation of a shader reads (`XIAOHU_...` / `VICTORY_...`):
/// part of what a kept translation was made with.
pub const SWITCHES: &[&str] = &[
    "XIAOHU_AMD_BVH_FENCES",
    "VICTORY_AMD_BVH_FENCES",
    "XIAOHU_AMD_COHERENT_VIEWS",
    "VICTORY_AMD_COHERENT_VIEWS",
    "XIAOHU_AMD_HEAP_FIRST_LANE",
    "VICTORY_AMD_HEAP_FIRST_LANE",
    "XIAOHU_AMD_HEAP_INDEX_SPLIT",
    "VICTORY_AMD_HEAP_INDEX_SPLIT",
    "XIAOHU_AMD_JOIN_EDGES",
    "VICTORY_AMD_JOIN_EDGES",
    "XIAOHU_AMD_LOOP_EXIT",
    "VICTORY_AMD_LOOP_EXIT",
    "XIAOHU_AMD_NO_LIVE_QUADS",
    "VICTORY_AMD_NO_LIVE_QUADS",
    "XIAOHU_AMD_WAVE32_FALLBACK",
    "VICTORY_AMD_WAVE32_FALLBACK",
    "XIAOHU_AMD_WAVE32_LANE_MASK",
    "VICTORY_AMD_WAVE32_LANE_MASK",
    "XIAOHU_BVH_MISS",
    "XIAOHU_BVH_MISS_SHADE",
    "VICTORY_BVH_MISS_SHADE",
    "XIAOHU_HW_RT",
    "XIAOHU_HW_RT_LIFT",
    "XIAOHU_HWRT_MIN_T",
    "XIAOHU_LOOP_REPORT",
    "XIAOHU_MESH_EDGE_FLAGS",
    "XIAOHU_NAN_SCRUB",
    "VICTORY_NAN_SCRUB",
    "XIAOHU_NVIDIA_USER_ZERO",
    "VICTORY_NVIDIA_USER_ZERO",
    "XIAOHU_SHADER_LOOP_LIMIT",
    "XIAOHU_SHADER_OPT",
    "XIAOHU_TESS_MESH_FIX",
    "VICTORY_TESS_MESH_FIX",
];
