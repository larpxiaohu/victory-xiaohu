//! Clean-room no-op ray-query site substitution interface (GPL-3.0-or-later).
//!
//! Retains the host root-signature slot constants used by `xiaohu-gpu` without
//! shipping any hardcoded per-title shader site tables.

use crate::dxbc::Container;
use crate::gfx10::Instruction;
use crate::ir::{Program, Reg};
use crate::native::NativeProgram;

pub const USER_RTAS: u32 = 0x110;
pub const USER_RTAS_HEAP: u32 = 0x11C;
pub const RTAS_VIEWS: u8 = 12;
pub const SLOT_RTAS: u8 = 232;
pub const SLOT_RT_COUNTS: u8 = 244;
pub const PROGRAMS: usize = 1;
pub const RT_COUNTS: u32 = 16;
pub const SAMPLE_DWORDS: u32 = 16;
pub const SAMPLE_SITES: u32 = 1;
pub const SAMPLES_KEPT: u32 = 4;
pub const SITE_SAMPLES: u32 = 1 + SAMPLES_KEPT * SAMPLE_DWORDS;
pub const SAMPLES_AT: u32 = RT_COUNTS + 16;
pub const SAMPLES: u32 = SAMPLE_SITES * SITE_SAMPLES;
pub const SPARES: u8 = 12;

#[inline]
pub const fn is_rtas_slot(slot: u8) -> bool {
    slot >= SLOT_RTAS && slot < SLOT_RTAS + RTAS_VIEWS
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Init,
    Query,
    Trace,
    Proceed,
    Candidate,
    Commit,
    Committed,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Meaning {
    Hit,
    Zero,
    T,
    HitKind,
    Instance,
    BaryI,
    BaryJ,
    CommittedTOrEntry,
}

#[derive(Clone, Copy, Debug)]
pub enum Tmin {
    Const(f32),
    Reg { reg: u8 },
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Commit {
    Eq(u32),
    Ne(u32),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Field {
    InstanceId,
    Contribution,
    InstanceIndex,
    GeometryIndex,
    PrimitiveIndex,
}

impl Field {
    pub const fn slot(self) -> usize {
        self as usize
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Body {
    pub candidates: &'static [(u8, Meaning)],
    pub decision: u8,
    pub commit: Commit,
}

#[derive(Clone, Copy, Debug)]
pub struct Site {
    pub view: usize,
    pub ray: [u8; 7],
    pub tmin: Tmin,
    pub flags: u32,
    pub mask: u32,
    pub outputs: &'static [(u8, Meaning)],
    pub body: Option<Body>,
}

impl Site {
    pub fn needs_t(&self) -> bool {
        self.outputs.iter().any(|o| matches!(o.1, Meaning::CommittedTOrEntry | Meaning::T))
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Synthetic {
    pub site: u32,
    pub kind: Kind,
    pub spare: u8,
}

impl Synthetic {
    pub fn of(_inst: &Instruction) -> Option<Self> {
        None
    }

    pub fn operand_reads(self, _lanes: u8) -> Vec<Reg> {
        Vec::new()
    }

    pub fn proceed(self) -> Reg {
        Reg::V(self.spare)
    }

    pub fn candidate_fields(self) -> [Reg; 5] {
        [
            Reg::V(self.spare + 1),
            Reg::V(self.spare + 2),
            Reg::V(self.spare + 3),
            Reg::V(self.spare + 4),
            Reg::V(self.spare + 5),
        ]
    }

    pub fn committed_fields(self) -> [Reg; 5] {
        [
            Reg::V(self.spare + 6),
            Reg::V(self.spare + 7),
            Reg::V(self.spare + 8),
            Reg::V(self.spare + 9),
            Reg::V(self.spare + 10),
        ]
    }
}

pub fn site(_id: u32) -> Option<&'static Site> {
    None
}

pub fn substituted(_c: &Container<'_>, _native: &NativeProgram, _p: &Program) -> Option<Program> {
    None
}

pub fn note(_hash: u64, _msg: &str) {}

pub fn counted() -> bool {
    false
}

pub fn has_bodies(_hash: u64) -> bool {
    false
}

pub fn has_body(_site: usize) -> bool {
    false
}

pub fn listed(_hash: u64) -> bool {
    false
}

pub fn program(_hash: u64) -> Option<usize> {
    None
}

pub fn program_hash(_idx: usize) -> Option<u64> {
    None
}

pub fn sites_listed() -> usize {
    0
}

pub fn counter_site(_idx: usize) -> Option<(u64, u32, u32, usize)> {
    None
}

pub fn view_slot(_site: u32) -> Option<u32> {
    None
}
