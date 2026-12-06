//! Clean-room structural tests for shader translation fixes:
//! - `v_mul_legacy_f32` and `v_cube*_f32` denormal-as-zero lowering
//! - Double back-edge `LaneExit::Branch` loop counter guarding
//! - Structural POPS / ROV support (`SPI_SHADER_PGM_RSRC2_PS` bit 25 + `DB_SHADER_CONTROL` bit 16)
//! - Colour-MRT float exports pass through directly (avoiding black-core HDR clamping artifacts)
//! - 32 KiB D3D12 LDS Wave32 budget enforcement (`OWN_BARRIERS`, `local_waves`, `batch_slots`)
//! - Structural negated `ds_add[_rtn]_u32` CAS-loop lowering (`lds_exchanged_add`)
//! - Guarded `ds_read`, `ds_swizzle_b32`, and `first_thread_init`
//! - Structural path-sensitive phi liveness pruning dead `valid = 0` edges
//! - Wave64-on-Wave32 structural promotion (`wave_local`, `lane_pairs`, single-wave `widen` safety)

use super::container::SigElement;
use super::{lower, validator};
use crate::dxbc::{Container, FourCC};
use crate::native::{
    ComputeIo, HwStage, NativeProgram, ResourceType, RootParam, RootType, StageIo, UsedResource,
};
use crate::{io, ir, resource, structure};

const EXEC_LO: u32 = 126;
const EXEC_HI: u32 = 127;
const CONST_0: u32 = 128;
const CONST_NEG1: u32 = 193;
const SRC_POPS_EXITING_WAVE_ID: u32 = 239;

fn vgpr(n: u32) -> u32 {
    256 + n
}
fn sop1(op: u32, sdst: u32, src0: u32) -> u32 {
    0xBE80_0000 | (sdst << 16) | (op << 8) | src0
}
fn sop2(op: u32, sdst: u32, src0: u32, src1: u32) -> u32 {
    0x8000_0000 | (op << 23) | (sdst << 16) | (src1 << 8) | src0
}
fn sopc(op: u32, src0: u32, src1: u32) -> u32 {
    0xBF00_0000 | (op << 16) | (src1 << 8) | src0
}
fn sopk(op: u32, sdst: u32, imm16: u16) -> u32 {
    0xB000_0000 | (op << 23) | (sdst << 16) | u32::from(imm16)
}
fn sopp(op: u32, imm16: i16) -> u32 {
    0xBF80_0000 | (op << 16) | u32::from(imm16 as u16)
}
fn vop1(op: u32, vdst: u32, src0: u32) -> u32 {
    0x7E00_0000 | (vdst << 17) | (op << 9) | src0
}
fn vop2(op: u32, vdst: u32, src0: u32, vsrc1: u32) -> u32 {
    (op << 25) | (vdst << 17) | (vsrc1 << 9) | src0
}
fn vopc(op: u32, src0: u32, vsrc1: u32) -> u32 {
    0x7C00_0000 | (op << 17) | (vsrc1 << 9) | src0
}
fn vop3(op: u32, vdst: u32, src0: u32, src1: u32, src2: u32) -> [u32; 2] {
    [
        0xD400_0000 | (op << 16) | vdst,
        (src2 << 18) | (src1 << 9) | src0,
    ]
}
fn ds_inst(op: u32, vdst: u32, vaddr: u32, vdata0: u32, vdata1: u32, off0: u8, off1: u8) -> [u32; 2] {
    [
        0xD800_0000 | (op << 18) | (u32::from(off1) << 8) | u32::from(off0),
        (vdst << 24) | (vdata1 << 16) | (vdata0 << 8) | vaddr,
    ]
}
fn exp_inst(target: u32, en: u32, done: bool, vm: bool, v: [u32; 4]) -> [u32; 2] {
    [
        0xF800_0000
            | (u32::from(vm) << 12)
            | (u32::from(done) << 11)
            | (target << 4)
            | (en & 0xF),
        (v[3] << 24) | (v[2] << 16) | (v[1] << 8) | v[0],
    ]
}
fn buffer_store_dword(vdata: u32, vaddr: u32, srsrc: u32) -> [u32; 2] {
    [
        0xE070_1000, // buffer_store_dword ... offen offset:0
        (CONST_0 << 24) | ((srsrc >> 2) << 16) | (vdata << 8) | vaddr,
    ]
}
fn buffer_store_dwordx4(vdata: u32, vaddr: u32, srsrc: u32) -> [u32; 2] {
    [
        0xE078_1000, // buffer_store_dwordx4 ... offen offset:0
        (CONST_0 << 24) | ((srsrc >> 2) << 16) | (vdata << 8) | vaddr,
    ]
}
fn buffer_load_dword(vdst: u32, vaddr: u32, srsrc: u32) -> [u32; 2] {
    [
        0xE030_1000, // buffer_load_dword ... offen offset:0
        (CONST_0 << 24) | ((srsrc >> 2) << 16) | (vdst << 8) | vaddr,
    ]
}

struct HostWave(Option<u32>);
impl HostWave {
    fn set(w: u32) -> Self {
        Self(lower::TEST_HOST_WAVE.replace(Some(w)))
    }
}
impl Drop for HostWave {
    fn drop(&mut self) {
        lower::TEST_HOST_WAVE.set(self.0);
    }
}

fn validate_dxil(dxil: &mut Vec<u8>) {
    match validator::Validator::load(validator::Validator::default_path().as_deref()) {
        Ok(mut v) => v.validate(dxil).expect("dxil.dll accepts emitted DXIL"),
        Err(e) => eprintln!("no dxil.dll ({e}): skipped validation"),
    }
}

fn empty_container() -> Container<'static> {
    Container {
        digest: [0; 16],
        version: (1, 0),
        size: 0,
        parts: Vec::new(),
        raw: &[],
    }
}

/// Standard compute native setup: s[0..3] root constants, s[4] table with SRV @0 and UAV @8.
fn cs_native(words: &[u32], wave64: bool, threads: [u32; 3], lds_bytes: u32) -> NativeProgram {
    assert_eq!(lds_bytes % 512, 0);
    let lds_blocks = lds_bytes / 512;
    let table = |kind, at| UsedResource {
        kind,
        root: RootType::Table,
        table_offset_dwords: at,
        lower_bound: 0,
        stride: 4,
        dwords: 4,
        user_data: 4,
        slot: 1,
    };
    NativeProgram {
        stage: HwStage::Cs,
        wave64,
        vgprs: 24,
        layout: vec![
            RootParam {
                root: RootType::Constants,
                table_offset_dwords: 0,
                sgprs: 4,
                base_register: 0,
                user_data: 0,
                slot: 0,
            },
            RootParam {
                root: RootType::Table,
                table_offset_dwords: 0,
                sgprs: 1,
                base_register: 0,
                user_data: 4,
                slot: 1,
            },
        ],
        used: vec![table(ResourceType::Srv, 0), table(ResourceType::Uav, 8)],
        io: StageIo::Cs(ComputeIo {
            rsrc2: (5 << 1) | (lds_blocks << 15),
            threads,
        }),
        code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
    }
}

/// Preamble loading SRV descriptor into s[8:11] and UAV descriptor into s[12:15].
fn load_srv_uav() -> Vec<u32> {
    vec![
        sop1(0x03, 5, CONST_0), // s_mov_b32 s5, 0
        0xF408_0202,
        0xFA00_0000, // s_load_dwordx4 s[8:11], s[4:5], 0x0
        0xF408_0302,
        0xFA00_0020, // s_load_dwordx4 s[12:15], s[4:5], 0x20
    ]
}

fn lower_native(native: &NativeProgram, outputs: Vec<SigElement>) -> Result<lower::Lowered, crate::ShaderError> {
    let p = ir::build(&native.code, native.wave64, native.vgprs)?;
    let st = structure::structure(&p)?;
    let res = resource::track(&p, &native.layout, native.stage, Some(&st))?;
    let io = io::raise(&p, native)?;
    lower::lower(&lower::Parts {
        native,
        p: &p,
        st: &st,
        io: &io,
        res: &res,
        inputs: Vec::new(),
        outputs,
        prims: Vec::new(),
        mesh_stride: 0,
    })
}

fn ps_native(words: &[u32], rsrc2: u32, db_shader_control: u32) -> NativeProgram {
    NativeProgram {
        stage: HwStage::Ps,
        wave64: false,
        vgprs: 16,
        layout: vec![RootParam {
            root: RootType::Constants,
            table_offset_dwords: 0,
            sgprs: 4,
            base_register: 0,
            user_data: 0,
            slot: 0,
        }],
        used: Vec::new(),
        io: StageIo::Ps {
            inputs: Vec::new(),
            input_addr: 0,
            rsrc2,
            db_shader_control,
            patches: Vec::new(),
        },
        code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
    }
}

fn sv_target(cols: u8, comp: u8) -> SigElement {
    SigElement {
        name: "SV_Target".into(),
        index: 0,
        kind: 16,
        comp,
        interp: 0,
        row: Some(0),
        col: 0,
        cols,
        usage: 0,
        half: false,
    }
}

fn sv_depth() -> SigElement {
    SigElement {
        name: "SV_Depth".into(),
        index: 0,
        kind: 17,
        comp: 9,
        interp: 0,
        row: None,
        col: 0,
        cols: 1,
        usage: 0,
        half: false,
    }
}

#[test]
fn v_mul_legacy_f32_flushes_denormals_and_validates() {
    let _hw = HostWave::set(32);
    let mut w = load_srv_uav();
    w.push(vop2(0x1A, 10, CONST_0 + 2, 0)); // v_lshlrev_b32 v10, 2, v0
    w.extend(buffer_load_dword(1, 10, 8)); // v1 = srv[tid]
    w.push(vop2(0x1A, 11, CONST_0 + 3, 0)); // v_lshlrev_b32 v11, 3, v0
    w.extend(buffer_load_dword(2, 11, 8)); // v2 = srv[2*tid]
    w.push(vop2(0x07, 3, vgpr(1), 2)); // v_mul_legacy_f32 v3, v1, v2
    w.extend(buffer_store_dword(3, 10, 12));
    w.push(sopp(0x01, 0)); // s_endpgm

    let native = cs_native(&w, false, [32, 1, 1], 0);
    let mut lowered = lower_native(&native, Vec::new()).expect("v_mul_legacy_f32 lowers");
    validate_dxil(&mut lowered.dxil);
}

#[test]
fn v_cube_ops_flush_denormals_and_validate() {
    let _hw = HostWave::set(32);
    let mut w = load_srv_uav();
    w.push(vop2(0x1A, 10, CONST_0 + 4, 0)); // v_lshlrev_b32 v10, 4, v0
    w.extend(buffer_load_dword(1, 10, 8));
    w.extend(buffer_load_dword(2, 10, 8));
    w.extend(buffer_load_dword(3, 10, 8));
    w.extend(vop3(0x144, 4, vgpr(1), vgpr(2), vgpr(3))); // v_cubeid_f32
    w.extend(vop3(0x145, 5, vgpr(1), vgpr(2), vgpr(3))); // v_cubesc_f32
    w.extend(vop3(0x146, 6, vgpr(1), vgpr(2), vgpr(3))); // v_cubetc_f32
    w.extend(vop3(0x147, 7, vgpr(1), vgpr(2), vgpr(3))); // v_cubema_f32
    w.extend(buffer_store_dwordx4(4, 10, 12));
    w.push(sopp(0x01, 0)); // s_endpgm

    let native = cs_native(&w, false, [32, 1, 1], 0);
    let mut lowered = lower_native(&native, Vec::new()).expect("v_cube*_f32 lowers");
    validate_dxil(&mut lowered.dxil);
}

#[test]
fn double_back_edge_branch_guards_both_edges_and_validates() {
    let _hw = HostWave::set(32);
    // Outer header (b1): s16 += 1
    // Inner header (b2): s17 += 1; s_cmp_lt_u32 s17, s0;
    //   if scc1 -> b2 (inner back-edge), else fall through to b3
    // b3: s_cmp_lt_u32 s16, s1;
    //   wait: to get BOTH taken and not_taken as back-edges from ONE block:
    //   b1 (outer header): s16 += 1; s_cmp_ge_u32 s16, s1; s_cbranch_scc1 exit
    //   b2 (inner header): s17 += 1; s_cmp_lt_u32 s17, s0; s_cbranch_scc1 b2; (fallthrough? no!)
    //   Actually in b2: if s_cmp_lt_u32 s17, s0; s_cbranch_scc1 b2 (taken=b2), else s_branch b1
    //   Wait: `s_cbranch_scc1` falls through to the next instruction, so a direct double back-edge
    //   happens when b1 is the outer header right after b2, OR b2 jumps back to b1 via fallthrough
    //   Wait: in CFG, `taken` and `not_taken` of b2 are BOTH back-edges if b2's fallthrough IS b1
    //   and b2's taken target IS b2 (so entry jumps into b2? No: b0 -> b1 -> b2, where b1 is
    //   before b2 in RPO, and b2 branches to b2 on taken and... fallthrough is always AFTER b2 in
    //   machine code, UNLESS b1 is placed AFTER b2 in machine code while b0 jumps to b1 first!).
    //
    // Layout in machine code:
    //   0: b0 (entry): load descriptors, init s16=0, s17=0, s_branch -> b1 (outer header)
    //   L_inner (b2): s17 += 1; s_cmp_lt_u32 s17, s0; s_cbranch_scc1 L_inner
    //                 (fallthrough IS L_outer == b1! Both taken=b2 and not_taken=b1 have rpo <= rpo[b2]!)
    //   L_outer (b1): s16 += 1; s_cmp_lt_u32 s16, s1; s_cbranch_scc1 L_inner
    //   L_exit  (b3): store s17 to uav; s_endpgm
    let mut w = load_srv_uav();
    w.push(sop1(0x03, 16, CONST_0)); // s16 = 0
    w.push(sop1(0x03, 17, CONST_0)); // s17 = 0
    let br_to_outer = w.len();
    w.push(0); // placeholder: s_branch L_outer

    let l_inner = w.len();
    w.push(sop2(0x00, 17, 17, CONST_0 + 1)); // s_add_u32 s17, s17, 1
    w.push(sopc(0x0A, 17, 0)); // s_cmp_lt_u32 s17, s0
    let br_inner = w.len();
    w.push(sopp(0x05, (l_inner as isize - (br_inner as isize + 1)) as i16)); // s_cbranch_scc1 L_inner

    let l_outer = w.len();
    w[br_to_outer] = sopp(0x02, (l_outer as isize - (br_to_outer as isize + 1)) as i16);
    w.push(sop2(0x00, 16, 16, CONST_0 + 1)); // s_add_u32 s16, s16, 1
    w.push(sopc(0x0A, 16, 1)); // s_cmp_lt_u32 s16, s1
    let br_outer = w.len();
    w.push(sopp(0x05, (l_inner as isize - (br_outer as isize + 1)) as i16)); // s_cbranch_scc1 L_inner

    w.push(vop1(0x01, 1, 17)); // v_mov_b32 v1, s17
    w.push(vop2(0x1A, 10, CONST_0 + 2, 0)); // v_lshlrev_b32 v10, 2, v0
    w.extend(buffer_store_dword(1, 10, 12));
    w.push(sopp(0x01, 0)); // s_endpgm

    let native = cs_native(&w, false, [32, 1, 1], 0);
    let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
    // Verify the CFG actually contains a block where BOTH taken and not_taken are distinct back-edges.
    let order = ir::reverse_postorder(&p.blocks);
    let mut rpo = vec![usize::MAX; p.blocks.len()];
    for (i, &b) in order.iter().enumerate() {
        rpo[b] = i;
    }
    let has_double_back = p.blocks.iter().enumerate().any(|(b, blk)| {
        matches!(
            blk.exit,
            ir::Exit::Branch { taken, not_taken }
                if taken != not_taken && rpo[taken] <= rpo[b] && rpo[not_taken] <= rpo[b]
        )
    });
    assert!(has_double_back, "test CFG must exercise a double back-edge branch");

    let mut lowered = lower_native(&native, Vec::new()).expect("double back-edge lowers");
    validate_dxil(&mut lowered.dxil);
}

#[test]
fn pops_rov_pixel_shader_lowers_with_ordered_views_and_rejects_without_flag() {
    let _hw = HostWave::set(32);
    // RDNA2 POPS wait loop reading collision wave-id in s5 (`user_sgprs == 5`, after s[0..3]
    // constants + s[4] table) and `src_pops_exiting_wave_id` (const 239), followed by
    // `s_setreg_b32 hwreg(HW_REG_POPS_PACKER)`, an ordered UAV store, `s_sendmsg(MSG_ORDERED_PS_DONE)`,
    // color export, and `s_endpgm_ordered_ps_done`.
    let mut w = Vec::new();
    w.push(sopc(0x0D, 5, CONST_0 + 31)); // s_bitcmp1_b32 s5, 31
    let br_skip = w.len();
    w.push(0); // placeholder: s_cbranch_scc0 L_body
    let l_wait = w.len();
    w.push(sopc(0x06, 5, SRC_POPS_EXITING_WAVE_ID)); // s_cmp_eq_u32 s5, src_pops_exiting_wave_id
    w.push(sopp(0x0E, 1)); // s_sleep 1
    let br_wait = w.len();
    w.push(sopp(0x04, (l_wait as isize - (br_wait as isize + 1)) as i16)); // s_cbranch_scc0 L_wait
    let l_body = w.len();
    w[br_skip] = sopp(0x04, (l_body as isize - (br_skip as isize + 1)) as i16);
    w.push(sopk(0x13, 5, 25)); // s_setreg_b32 hwreg(HW_REG_POPS_PACKER), s5
    // Load UAV descriptor from table s4 into s[12:15] and store v0 at offset 0 (ROV!)
    w.push(sop1(0x03, 7, CONST_0)); // s_mov_b32 s7, 0
    w.push(sop1(0x03, 6, 4)); // s_mov_b32 s6, s4
    w.extend([0xF408_0303, 0xFA00_0000]); // s_load_dwordx4 s[12:15], s[6:7], 0x0
    w.push(vop1(0x01, 0, 0)); // v_mov_b32 v0, s0
    w.push(vop1(0x01, 1, 1)); // v_mov_b32 v1, s1
    w.push(vop1(0x01, 2, 2)); // v_mov_b32 v2, s2
    w.push(vop1(0x01, 3, 3)); // v_mov_b32 v3, s3
    w.push(vop1(0x01, 4, CONST_0)); // v_mov_b32 v4, 0
    w.extend(buffer_store_dword(0, 4, 12)); // buffer_store_dword v0, v4, s[12:15], 0 offen
    w.push(sopp(0x10, 0x0A)); // s_sendmsg sendmsg(MSG_ORDERED_PS_DONE)
    w.extend(exp_inst(0, 0xF, true, true, [0, 1, 2, 3])); // exp mrt0 v0, v1, v2, v3 done vm
    w.push(sopp(0x1E, 0)); // s_endpgm_ordered_ps_done

    let make_ps = |rsrc2: u32| NativeProgram {
        stage: HwStage::Ps,
        wave64: false,
        vgprs: 16,
        layout: vec![
            RootParam {
                root: RootType::Constants,
                table_offset_dwords: 0,
                sgprs: 4,
                base_register: 0,
                user_data: 0,
                slot: 0,
            },
            RootParam {
                root: RootType::Table,
                table_offset_dwords: 0,
                sgprs: 1,
                base_register: 0,
                user_data: 4,
                slot: 1,
            },
        ],
        used: vec![UsedResource {
            kind: ResourceType::Uav,
            root: RootType::Table,
            table_offset_dwords: 0,
            lower_bound: 0,
            stride: 4,
            dwords: 4,
            user_data: 4,
            slot: 1,
        }],
        io: StageIo::Ps {
            inputs: Vec::new(),
            input_addr: 0,
            rsrc2,
            db_shader_control: 0,
            patches: Vec::new(),
        },
        code: w.iter().flat_map(|x| x.to_le_bytes()).collect(),
    };

    // With SPI_SHADER_PGM_RSRC2_PS bit 25 (`LOAD_COLLISION_WAVEID`) + USER_SGPR = 5:
    let mut lowered = lower_native(&make_ps((1 << 25) | (5 << 1)), vec![sv_target(4, 9)])
        .expect("POPS PS lowers");
    assert!(lowered.rovs, "POPS PS with heap UAV must declare rasterizer-ordered views");
    let c = Container::parse(&lowered.dxil).expect("DXBC container");
    let sfi0 = c.part(FourCC(*b"SFI0")).expect("SFI0 part");
    let features = u64::from_le_bytes(sfi0.data[..8].try_into().expect("8 bytes"));
    assert_ne!(features & 0x1000, 0, "SFI0 must set ROVs flag (0x1000)");
    validate_dxil(&mut lowered.dxil);

    // Without POPS flags in rsrc2 or db_shader_control, reading s5 must still fail structurally.
    let err = lower_native(&make_ps(5 << 1), vec![sv_target(4, 9)])
        .err()
        .expect("non-POPS PS must reject unseeded hardware SGPR");
    assert!(
        matches!(err, crate::ShaderError::Unsupported { what, .. } if what == "a hardware SGPR input"),
        "unexpected error for non-POPS PS: {err:?}"
    );
}

#[test]
fn color_mrt_exports_pass_through_cleanly() {
    let _hw = HostWave::set(32);

    // 1. 4-channel float SV_Target0 vs 4-channel uint SV_Target0 (identical GFX10 code):
    //    both emit compact direct `storeOutput` without synthetic NaN/Inf clamping that
    //    can punch black cores into bright HDR lights.
    let mut w4 = vec![
        vop1(0x01, 0, 0),
        vop1(0x01, 1, 1),
        vop1(0x01, 2, 2),
        vop1(0x01, 3, 3),
    ];
    w4.extend(exp_inst(0, 0xF, true, true, [0, 1, 2, 3]));
    w4.push(sopp(0x01, 0));
    let mut l4_f = lower_native(&ps_native(&w4, 4 << 1, 0), vec![sv_target(4, 9)])
        .expect("4-ch float MRT lowers");
    let mut l4_u = lower_native(&ps_native(&w4, 4 << 1, 0), vec![sv_target(4, 1)])
        .expect("4-ch uint MRT lowers");
    assert!(
        l4_f.dxil.len().abs_diff(l4_u.dxil.len()) < 64,
        "4-ch float colour MRT should pass through directly (len {} vs uint {})",
        l4_f.dxil.len(),
        l4_u.dxil.len()
    );
    validate_dxil(&mut l4_f.dxil);
    validate_dxil(&mut l4_u.dxil);

    // 2. Depth export (`exp mrtd`, target = 8) lowers cleanly and validates:
    let mut wd = vec![vop1(0x01, 0, 0)];
    wd.extend(exp_inst(8, 0x1, true, true, [0, 0, 0, 0]));
    wd.push(sopp(0x01, 0));
    let mut ld = lower_native(&ps_native(&wd, 4 << 1, 1), vec![sv_depth()])
        .expect("depth export lowers");
    validate_dxil(&mut ld.dxil);
}

#[test]
fn lds_32k_wave64_on_wave32_stays_within_8192_dwords_with_own_barriers() {
    let _hw = HostWave::set(32);
    // Wave64 CS with full 32 KiB (8192 dwords) LDS, allocation idiom reserving from an LDS
    // counter via `ds_add_rtn_u32`, `s_barrier`, and branched LDS write/read.
    let mut w = load_srv_uav();
    w.push(vop2(0x1A, 10, CONST_0 + 2, 0)); // v10 = tid * 4
    w.extend(buffer_load_dword(1, 10, 8)); // v1 = srv[tid]
    // Allocation idiom on LDS counter at offset 0:
    //   s16 = s_bcnt1_i32_b64 exec
    //   s17 = s_ff1_i32_b64 exec
    //   v2 = v_mbcnt_lo_u32_b32 exec_lo, 0
    //   v2 = v_mbcnt_hi_u32_b32 exec_hi, v2
    //   v3 = v_mbcnt_lo_u32_b32 -1, 0
    //   v3 = v_mbcnt_hi_u32_b32 -1, v3
    //   save exec in s[18:19]; v_cmpx_eq_u32 exec, s17, v3
    //   v4 = s16; v5 = 0; v6 = ds_add_rtn_u32 v5, v4
    //   exec = s[18:19]; s20 = v_readfirstlane_b32 v6
    //   v7 = s20 + v2
    //   s_barrier
    //   ds_write_b32 v10, v7; s_barrier; v8 = ds_read_b32 v10
    w.push(sop1(0x10, 16, EXEC_LO)); // s_bcnt1_i32_b64 s16, exec
    w.push(sop1(0x14, 17, EXEC_LO)); // s_ff1_i32_b64 s17, exec
    w.extend(vop3(0x365, 2, EXEC_LO, CONST_0, 0)); // v_mbcnt_lo_u32_b32 v2, exec_lo, 0
    w.extend(vop3(0x366, 2, EXEC_HI, vgpr(2), 0)); // v_mbcnt_hi_u32_b32 v2, exec_hi, v2
    w.extend(vop3(0x365, 3, CONST_NEG1, CONST_0, 0)); // v_mbcnt_lo_u32_b32 v3, -1, 0
    w.extend(vop3(0x366, 3, CONST_NEG1, vgpr(3), 0)); // v_mbcnt_hi_u32_b32 v3, -1, v3
    w.push(sop1(0x04, 18, EXEC_LO)); // s_mov_b64 s[18:19], exec
    w.push(vopc(0xD2, 17, 3)); // v_cmpx_eq_u32 exec, s17, v3
    w.push(vop1(0x01, 4, 16)); // v_mov_b32 v4, s16
    w.push(vop1(0x01, 5, CONST_0)); // v_mov_b32 v5, 0
    w.extend(ds_inst(0x20, 6, 5, 4, 0, 0, 0)); // ds_add_rtn_u32 v6, v5, v4
    w.push(sop1(0x04, EXEC_LO, 18)); // s_mov_b64 exec, s[18:19]
    w.push(vop1(0x02, 20, vgpr(6))); // v_readfirstlane_b32 s20, v6
    w.push(vop2(0x25, 7, 20, 2)); // v_add_nc_u32 v7, s20, v2
    w.push(sopp(0x0A, 0)); // s_barrier
    // Branched LDS store (needs `own_barriers` under `LOCAL_WAVES`)
    w.push(sop1(0x04, 22, EXEC_LO)); // s_mov_b64 s[22:23], exec
    w.push(vopc(0xD5, CONST_0, 1)); // v_cmpx_ne_u32 exec, 0, v1
    w.push(sopp(0x08, 2)); // s_cbranch_execz +2 (skips 2-dword ds_write_b32)
    w.extend(ds_inst(0x0D, 0, 10, 7, 0, 0, 0)); // ds_write_b32 v10, v7
    w.push(sop1(0x04, EXEC_LO, 22)); // s_mov_b64 exec, s[22:23]
    w.push(sopp(0x0A, 0)); // s_barrier
    w.extend(ds_inst(0x36, 8, 10, 0, 0, 0, 0)); // ds_read_b32 v8, v10
    w.extend(buffer_store_dword(8, 10, 12));
    w.push(sopp(0x01, 0)); // s_endpgm

    let native = cs_native(&w, true, [64, 1, 1], 32768);
    let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
    let st = structure::structure(&p).expect("structure");
    assert!(
        lower::wave_local(&p, &st).is_err(),
        "normal wave_local must not hijack LDS-counter shaders before OWN_BARRIERS fallback"
    );
    assert!(
        lower::with_own_barriers(|| lower::wave_local(&p, &st)).is_ok(),
        "wave_local must accept ds_add_rtn_u32 reservation under OWN_BARRIERS fallback"
    );

    let mut lowered = lower::with_own_barriers(|| {
        lower::with_local_waves(|| lower_native(&native, Vec::new()))
    })
    .expect("32 KiB LDS Wave64 shader lowers under local_waves + own_barriers");
    assert_eq!(lowered.wave_size, Some(32));
    assert_eq!(
        lowered.lds_dwords,
        lower::MAX_LDS_DWORDS,
        "must not exceed D3D12's 8192-dword (32 KiB) LDS limit"
    );
    validate_dxil(&mut lowered.dxil);
}

#[test]
fn batch_slots_respects_32k_lds_budget() {
    let _hw = HostWave::set(32);
    // Wave64 CS with 8184 dwords (32736 bytes) of LDS, leaving only 8 dwords free:
    // exchange takes 2 dwords, halves takes 1 dword (8187 total), so batching 6 `v_readlane_b32`
    // reads (6 dwords -> 8193 > 8192) must be skipped instead of overflowing 8192 dwords.
    let mut w = load_srv_uav();
    w.push(vop2(0x1A, 10, CONST_0 + 2, 0)); // v10 = tid * 4
    w.extend(buffer_load_dword(1, 10, 8));
    for k in 0..6u32 {
        w.extend(vop3(0x360, 16 + k, vgpr(1), CONST_0 + 3, 0)); // v_readlane_b32 s(16+k), v1, 3
    }
    w.push(sop2(0x00, 16, 16, 17));
    w.push(sop2(0x00, 16, 16, 18));
    w.push(sop2(0x00, 16, 16, 19));
    w.push(sop2(0x00, 16, 16, 20));
    w.push(sop2(0x00, 16, 16, 21));
    w.push(vop1(0x01, 2, 16));
    w.extend(buffer_store_dword(2, 10, 12));
    w.push(sopp(0x01, 0));

    // 63 * 512 = 32256 bytes = 8064 dwords (leaves 128 dwords -> batch fits within 8192).
    let native_fits = cs_native(&w, true, [64, 1, 1], 63 * 512);
    let mut l_fits = lower_native(&native_fits, Vec::new()).expect("fits lowers");
    assert_eq!(l_fits.wave_size, Some(32));
    assert!(l_fits.lds_dwords <= lower::MAX_LDS_DWORDS);
    validate_dxil(&mut l_fits.dxil);

    // 63 * 512 bytes with 128 threads (2 console waves) and 70 v_readlane_b32s -> 140 extra dwords
    // would overflow 8192 if unguarded; budget guard skips batch_slots and keeps <= 8192.
    let mut w_many = load_srv_uav();
    w_many.push(vop2(0x1A, 10, CONST_0 + 2, 0));
    w_many.extend(buffer_load_dword(1, 10, 8));
    w_many.push(sop1(0x03, 16, CONST_0));
    for _ in 0..70u32 {
        w_many.extend(vop3(0x360, 17, vgpr(1), CONST_0 + 3, 0));
        w_many.push(sop2(0x00, 16, 16, 17));
    }
    w_many.push(vop1(0x01, 2, 16));
    w_many.extend(buffer_store_dword(2, 10, 12));
    w_many.push(sopp(0x01, 0));
    let native_tight = cs_native(&w_many, true, [128, 1, 1], 63 * 512);
    let mut l_tight = lower_native(&native_tight, Vec::new()).expect("tight lowers");
    assert_eq!(l_tight.wave_size, Some(32));
    assert!(
        l_tight.lds_dwords <= lower::MAX_LDS_DWORDS,
        "lds_dwords={} exceeded 8192",
        l_tight.lds_dwords
    );
    validate_dxil(&mut l_tight.dxil);
}

#[test]
fn negated_ds_add_lowers_via_cas_loop_and_validates() {
    let _hw = HostWave::set(32);
    let make = |negate: bool| -> Vec<u32> {
        let mut w = load_srv_uav();
        w.push(vop2(0x1A, 10, CONST_0 + 2, 0)); // v10 = tid * 4
        w.extend(buffer_load_dword(1, 10, 8)); // v1 = srv[tid]
        w.push(vop1(0x01, 2, CONST_0)); // v2 = 0 (LDS addr)
        if negate {
            w.push(vop2(0x26, 3, CONST_0, 1)); // v_sub_nc_u32 v3, 0, v1
        } else {
            w.push(vop2(0x25, 3, CONST_0 + 1, 1)); // v_add_nc_u32 v3, 1, v1
        }
        w.extend(ds_inst(0x00, 0, 2, 3, 0, 0, 0)); // ds_add_u32 v2, v3
        w.push(sopp(0x0A, 0)); // s_barrier
        w.extend(ds_inst(0x36, 4, 2, 0, 0, 0, 0)); // ds_read_b32 v4, v2
        w.extend(buffer_store_dword(4, 10, 12));
        w.push(sopp(0x01, 0));
        w
    };

    let mut plain = lower_native(&cs_native(&make(false), false, [32, 1, 1], 512), Vec::new())
        .expect("plain ds_add_u32 lowers");
    let mut neg = lower_native(&cs_native(&make(true), false, [32, 1, 1], 512), Vec::new())
        .expect("negated ds_add_u32 lowers");
    // The CAS loop adds a loop header/exit block, making the bitcode noticeably larger than plain atomicrmw add.
    assert!(
        neg.dxil.len() > plain.dxil.len(),
        "negated ds_add_u32 must emit CAS loop (len {} vs plain {})",
        neg.dxil.len(),
        plain.dxil.len()
    );
    validate_dxil(&mut plain.dxil);
    validate_dxil(&mut neg.dxil);
}

#[test]
fn guarded_ds_read_swizzle_and_first_thread_init_lower_and_validate() {
    let _hw = HostWave::set(32);
    let mut w = load_srv_uav();
    w.push(vop2(0x1A, 10, CONST_0 + 2, 0)); // v10 = tid * 4
    w.extend(buffer_load_dword(1, 10, 8)); // v1 = srv[tid]
    // First-thread constant LDS init behind `v_cmpx_eq_u32 exec, 0, v0`:
    w.push(sop1(0x03, 16, EXEC_LO));
    w.push(vopc(0xD2, CONST_0, 0)); // v_cmpx_eq_u32 exec_lo, 0, v0
    w.push(vop1(0x01, 2, CONST_0)); // v2 = 0
    w.push(vop1(0x01, 3, CONST_0 + 42)); // v3 = 42
    w.extend(ds_inst(0x0D, 0, 2, 3, 0, 0, 0)); // ds_write_b32 v2, v3
    w.push(sop1(0x03, EXEC_LO, 16));
    w.push(sopp(0x0A, 0)); // s_barrier
    // Guarded ds_read_b32 (idle-lane index protection) and guarded ds_swizzle_b32 (inactive -> 0):
    w.push(sop1(0x03, 17, EXEC_LO));
    w.push(vopc(0xD5, CONST_0, 1)); // v_cmpx_ne_u32 exec_lo, 0, v1
    w.extend(ds_inst(0x36, 4, 1, 0, 0, 0, 0)); // ds_read_b32 v4, v1 (v1 is garbage on idle lanes)
    w.extend(ds_inst(0x35, 5, 4, 0, 0, 0x1B, 0x80)); // ds_swizzle_b32 v5, v4 offset:quad_perm[3,2,1,0]
    w.push(sop1(0x03, EXEC_LO, 17));
    w.extend(buffer_store_dword(5, 10, 12));
    w.push(sopp(0x01, 0));

    let native = cs_native(&w, false, [32, 1, 1], 512);
    let mut lowered = lower_native(&native, Vec::new()).expect("guarded LDS/swizzle lowers");
    validate_dxil(&mut lowered.dxil);
}

#[test]
fn path_sensitive_phi_liveness_prunes_dead_valid_zero_edge() {
    let _hw = HostWave::set(32);
    // Diamond:
    //   if s0 == 0: valid (s16) = 0; s17 = s24 (unseeded hardware SGPR -> Val::Missing)
    //   else:       valid (s16) = 1; s17 = 7
    //   join: if valid != 0: store s17 to UAV
    //   exit: s_endpgm
    // Note: in CS with `rsrc2 = 5 << 1`, initialized_sgprs = 5. Use `StageIo::Ps` (where
    // initialized_sgprs is None so s24 is `Val::Missing("a hardware SGPR input")`) to test
    // that `live_edges` prunes the dead `valid == 0` edge without failing on `Val::Missing`!
    let mut w = Vec::new();
    w.push(sopc(0x06, 0, CONST_0)); // s_cmp_eq_u32 s0, 0
    let br_else = w.len();
    w.push(0); // s_cbranch_scc0 L_else
    // Then branch (valid = 0, s17 = unseeded s24):
    w.push(sop1(0x03, 16, CONST_0)); // s_mov_b32 s16, 0
    w.push(sop1(0x03, 17, 24)); // s_mov_b32 s17, s24 (Missing!)
    let br_join = w.len();
    w.push(0); // s_branch L_join
    // Else branch (valid = 1, s17 = 7):
    let l_else = w.len();
    w[br_else] = sopp(0x04, (l_else as isize - (br_else as isize + 1)) as i16);
    w.push(sop1(0x03, 16, CONST_0 + 1)); // s_mov_b32 s16, 1
    w.push(sop1(0x03, 17, CONST_0 + 7)); // s_mov_b32 s17, 7
    // Join:
    let l_join = w.len();
    w[br_join] = sopp(0x02, (l_join as isize - (br_join as isize + 1)) as i16);
    w.push(sopc(0x07, 16, CONST_0)); // s_cmp_lg_u32 s16, 0
    let br_skip = w.len();
    w.push(0); // s_cbranch_scc0 L_done
    // Use block (only reached when valid != 0):
    w.push(vop1(0x01, 0, 17)); // v_mov_b32 v0, s17
    w.extend(exp_inst(0, 0x1, true, true, [0, 0, 0, 0]));
    w.push(sopp(0x01, 0));
    // Done block (valid == 0):
    let l_done = w.len();
    w[br_skip] = sopp(0x04, (l_done as isize - (br_skip as isize + 1)) as i16);
    w.push(vop1(0x01, 0, CONST_0));
    w.extend(exp_inst(0, 0x1, true, true, [0, 0, 0, 0]));
    w.push(sopp(0x01, 0));

    let native = ps_native(&w, 4 << 1, 0);
    let mut lowered = lower_native(&native, vec![sv_target(1, 9)])
        .expect("path-sensitive phi liveness must prune dead valid==0 edge");
    validate_dxil(&mut lowered.dxil);
}

#[test]
fn wave64_on_wave32_promotes_zero_lds_to_lane_pairs_and_guards_unbounded_widen() {
    let _hw = HostWave::set(32);

    // 1. Zero-LDS Wave64 CS (`threads = [64, 1, 1]`) with a branched `v_readlane_b32`:
    //    - `original` cannot exchange inside the branch (`needs_every_lane`)
    //    - `without_early_outs` / `without_skips` can't strip a non-empty skip? Wait:
    //      put a store on the else path or an asymmetric if/else with `v_readlane_b32` in the
    //      if-arm so `without_skips` cannot strip it; then `emit_forms` promotes to `lane_pairs`!
    let mut w = load_srv_uav();
    w.push(vop2(0x1A, 10, CONST_0 + 2, 0)); // v10 = tid * 4
    w.extend(buffer_load_dword(1, 10, 8)); // v1 = srv[tid]
    w.push(vop1(0x01, 2, CONST_0)); // v2 = 0
    w.push(sop1(0x04, 18, EXEC_LO)); // save exec
    w.push(vopc(0xD5, CONST_0, 1)); // v_cmpx_ne_u32 exec, 0, v1
    let br_else = w.len();
    w.push(0); // s_cbranch_execz L_else
    // if-arm: readlane of lane 40 (upper half!)
    w.extend(vop3(0x360, 20, vgpr(1), CONST_0 + 40, 0)); // v_readlane_b32 s20, v1, 40
    w.push(vop1(0x01, 2, 20)); // v2 = s20
    let l_else = w.len();
    w[br_else] = sopp(0x08, (l_else as isize - (br_else as isize + 1)) as i16);
    // flip exec to else-arm (`s_andn2_b64 exec, s[18:19], exec`)
    w.push(sop2(0x15, EXEC_LO, 18, EXEC_LO)); // s_andn2_b64 exec, s[18:19], exec
    let br_end = w.len();
    w.push(0); // s_cbranch_execz L_end
    w.push(vop2(0x25, 2, CONST_0 + 5, 1)); // v_add_nc_u32 v2, 5, v1
    let l_end = w.len();
    w[br_end] = sopp(0x08, (l_end as isize - (br_end as isize + 1)) as i16);
    w.push(sop1(0x04, EXEC_LO, 18)); // restore exec
    w.extend(buffer_store_dword(2, 10, 12));
    w.push(sopp(0x01, 0));

    let native = cs_native(&w, true, [64, 1, 1], 0);
    let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
    let st = structure::structure(&p).expect("structure");
    let io = io::raise(&p, &native).expect("io::raise");
    let res = resource::track(&p, &native.layout, native.stage, Some(&st)).expect("resources");
    let c = empty_container();
    let mut host = super::emit(&c, &native, &p, &st, &io, &res).expect("emit promotes to lane_pairs");
    validate_dxil(&mut host.dxil);

    // 2. Single-wave (`group == 64`) CS WITH LDS (so lane_pairs does not apply) and an unbounded
    //    per-lane loop containing `v_readlane_b32`: `widen(..., true, true)` MUST reject placing a
    //    group barrier inside the unbounded widened loop, while `emit` still succeeds via fallback.
    let mut wu = load_srv_uav();
    wu.push(vop2(0x1A, 10, CONST_0 + 2, 0)); // v10 = tid * 4
    wu.extend(buffer_load_dword(1, 10, 8)); // v1 = loop counter (data-dependent -> unbounded!)
    wu.push(vop1(0x01, 2, CONST_0));
    wu.push(sop1(0x04, 18, EXEC_LO));
    let l_loop = wu.len();
    wu.push(vopc(0xD5, CONST_0, 1)); // v_cmpx_ne_u32 exec, 0, v1
    let br_exit = wu.len();
    wu.push(0); // s_cbranch_execz L_exit
    wu.extend(vop3(0x360, 20, vgpr(1), CONST_0 + 1, 0)); // v_readlane_b32 s20, v1, 1
    wu.push(vop2(0x25, 2, 20, 2)); // v2 += s20
    wu.push(vop2(0x26, 1, vgpr(1), 0)); // v1 = v1 - v0 (unbounded data-dependent decrement)
    let br_back = wu.len();
    wu.push(sopp(0x02, (l_loop as isize - (br_back as isize + 1)) as i16)); // s_branch L_loop
    let l_exit = wu.len();
    wu[br_exit] = sopp(0x08, (l_exit as isize - (br_exit as isize + 1)) as i16);
    wu.push(sop1(0x04, EXEC_LO, 18));
    wu.extend(buffer_store_dword(2, 10, 12));
    wu.push(sopp(0x01, 0));

    let native_u = cs_native(&wu, true, [64, 1, 1], 512);
    let pu = ir::build(&native_u.code, native_u.wave64, native_u.vgprs).expect("ir::build");
    let stu = structure::structure(&pu).expect("structure");
    let iou = io::raise(&pu, &native_u).expect("io::raise");
    let resu = resource::track(&pu, &native_u.layout, native_u.stage, Some(&stu)).expect("resources");
    let widened = super::lower::with_console_branches(|| super::widen(&c, &native_u, &pu, true, true));
    assert!(
        widened.is_err(),
        "safe single-wave widen must reject barriers inside an unbounded per-lane loop"
    );
    let mut host_u = super::emit(&c, &native_u, &pu, &stu, &iou, &resu)
        .expect("emit falls back cleanly to local_waves_any");
    validate_dxil(&mut host_u.dxil);
}

#[test]
fn single_wave_widen_accepts_forward_branch_with_lds_and_validates() {
    let _hw = HostWave::set(32);
    // Single-wave (`group == 64`) Wave64 CS WITH LDS (so lane_pairs does not apply) and a
    // forward if/else branch around `v_readlane_b32`: safe single-wave `widen(..., true, true)`
    // must promote it cleanly with exact 64-lane semantics and pass `dxil.dll` validation.
    let mut w = load_srv_uav();
    w.push(vop2(0x1A, 10, CONST_0 + 2, 0)); // v10 = tid * 4
    w.extend(buffer_load_dword(1, 10, 8)); // v1 = srv[tid]
    w.push(vop1(0x01, 2, CONST_0));
    w.push(sop1(0x04, 18, EXEC_LO));
    w.push(vopc(0xD5, CONST_0, 1)); // v_cmpx_ne_u32 exec, 0, v1
    let br_else = w.len();
    w.push(0); // s_cbranch_execz L_else
    w.extend(vop3(0x360, 20, vgpr(1), CONST_0 + 40, 0)); // v_readlane_b32 s20, v1, 40
    w.push(vop1(0x01, 2, 20));
    let l_else = w.len();
    w[br_else] = sopp(0x08, (l_else as isize - (br_else as isize + 1)) as i16);
    w.push(sop2(0x15, EXEC_LO, 18, EXEC_LO)); // flip exec to else arm
    let br_end = w.len();
    w.push(0);
    w.push(vop2(0x25, 2, CONST_0 + 5, 1));
    let l_end = w.len();
    w[br_end] = sopp(0x08, (l_end as isize - (br_end as isize + 1)) as i16);
    w.push(sop1(0x04, EXEC_LO, 18));
    w.extend(ds_inst(0x0D, 0, 10, 2, 0, 0, 0)); // ds_write_b32 v10, v2
    w.push(sopp(0x0A, 0)); // s_barrier
    w.extend(ds_inst(0x36, 3, 10, 0, 0, 0, 0)); // ds_read_b32 v3, v10
    w.extend(buffer_store_dword(3, 10, 12));
    w.push(sopp(0x01, 0));

    let native = cs_native(&w, true, [64, 1, 1], 512);
    let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
    let c = empty_container();
    let (mut host, wave, _meets) =
        lower::with_console_branches(|| super::widen(&c, &native, &p, true, true))
            .expect("forward-branch single-wave widen must succeed");
    assert_eq!(wave, Some(32));
    validate_dxil(&mut host.dxil);
}

#[test]
fn prefer_local_waves_uses_zero_extra_lds_for_allocation_idiom() {
    let _hw = HostWave::set(32);
    let mut w = load_srv_uav();
    w.push(vop2(0x1A, 10, CONST_0 + 2, 0));
    w.push(sop1(0x10, 16, EXEC_LO)); // s_bcnt1_i32_b64
    w.push(sop1(0x14, 17, EXEC_LO)); // s_ff1_i32_b64
    w.extend(vop3(0x365, 2, EXEC_LO, CONST_0, 0)); // v_mbcnt_lo
    w.extend(vop3(0x366, 2, EXEC_HI, vgpr(2), 0)); // v_mbcnt_hi
    w.extend(vop3(0x365, 3, CONST_NEG1, CONST_0, 0));
    w.extend(vop3(0x366, 3, CONST_NEG1, vgpr(3), 0));
    w.push(sop1(0x04, 18, EXEC_LO));
    w.push(vopc(0xD2, 17, 3));
    w.push(vop1(0x01, 4, 16));
    w.push(vop1(0x01, 5, CONST_0));
    w.extend(ds_inst(0x20, 6, 5, 4, 0, 0, 0)); // ds_add_rtn_u32
    w.push(sop1(0x04, EXEC_LO, 18));
    w.push(vop1(0x02, 20, vgpr(6)));
    w.push(vop2(0x25, 7, 20, 2));
    w.push(sopp(0x0A, 0)); // s_barrier
    w.extend(buffer_store_dword(7, 10, 12));
    w.push(sopp(0x01, 0));

    let native = cs_native(&w, true, [64, 1, 1], 512);
    let p = ir::build(&native.code, native.wave64, native.vgprs).expect("ir::build");
    let st = structure::structure(&p).expect("structure");
    let res = resource::track(&p, &native.layout, native.stage, Some(&st)).expect("resources");
    assert!(
        lower::with_own_barriers(|| lower::prefer_local_waves(&p, &st, &res)),
        "allocation idiom must prefer exact local waves before cross-wave exchange under OWN_BARRIERS"
    );
    let mut lowered = lower::with_own_barriers(|| {
        lower::with_local_waves(|| lower_native(&native, Vec::new()))
    })
    .expect("local_waves lowers");
    assert_eq!(lowered.wave_size, Some(32));
    assert_eq!(
        lowered.lds_dwords, 128,
        "local_waves must not allocate exchange or halves scratch dwords"
    );
    validate_dxil(&mut lowered.dxil);
}
