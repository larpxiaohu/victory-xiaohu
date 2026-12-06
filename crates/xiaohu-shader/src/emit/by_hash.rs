//! Clean-room no-op per-hash shader rules interface (GPL-3.0-or-later).
//!
//! No hardcoded per-title shader hash patches or machine-code replacements are
//! carried; all shaders go through the generic translator.
#![allow(dead_code)]

use crate::dxbc::Container;
use crate::ir::Reg;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Rule {
    LocalWaves,
    LanePairs,
    WaveWide,
    WaveWideMade,
    ConsoleBranches,
}

#[derive(Clone, Copy, Debug)]
pub struct Unread {
    pub join: usize,
    pub from: usize,
    pub regs: &'static [Reg],
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Rules {
    pub swizzle_exec: bool,
    pub unread: &'static [Unread],
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Lowering {
    pub alike: bool,
    pub batch: bool,
    pub chosen_samplers: bool,
    pub counted: bool,
    pub exchanged_adds: bool,
    pub halves: bool,
    pub ordered_views: bool,
    pub own_barriers: Option<u32>,
}

pub struct Guard;

pub fn hash(c: &Container<'_>) -> u64 {
    let d = c.digest;
    u64::from_le_bytes([d[0], d[1], d[2], d[3], d[4], d[5], d[6], d[7]])
}

pub fn rules(_c: &Container<'_>) -> Rules {
    Rules::default()
}

pub fn rule(_c: &Container<'_>) -> Option<Rule> {
    None
}

pub fn lowering(_c: &Container<'_>) -> Lowering {
    Lowering::default()
}

pub fn stripped_gone(_c: &Container<'_>) -> bool {
    false
}

pub fn idle_lds_reads(_c: &Container<'_>) -> bool {
    false
}

pub fn enter(_rules: Rules) -> Guard {
    Guard
}

pub fn enter_hash(_hash: u64) -> Guard {
    Guard
}

pub fn enter_lowering(_lowering: Lowering) -> Guard {
    Guard
}

pub fn current() -> Rules {
    Rules::default()
}

pub fn current_hash() -> u64 {
    0
}

pub fn current_lowering() -> Lowering {
    Lowering::default()
}

pub fn replace_code(_code: &mut Vec<u8>) {}

pub fn code_key(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

pub fn rules_for(_container: &[u8]) -> [u8; 32] {
    [0u8; 32]
}
