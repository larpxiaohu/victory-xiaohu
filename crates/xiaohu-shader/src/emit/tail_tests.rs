use super::*;
use crate::native::{ComputeIo, ResourceType, RootParam, StageIo, UsedResource};
const S_ENDPGM: u32 = 0xBF81_0000;

fn native_of(body: &[u32], wave64: bool, threads: u32) -> NativeProgram {
    let mut words = vec![
        0xBE85_0380, // s_mov_b32 s5, 0
        0x3D << 26 | 0x02 << 18 | 8 << 6 | 2,
        125 << 25, // s_load_dwordx4 s[8:11], s[4:5], 0
    ];
    words.extend_from_slice(body);
    words.push(S_ENDPGM);
    NativeProgram {
        stage: HwStage::Cs,
        wave64,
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
            stride: 0,
            dwords: 4,
            user_data: 4,
            slot: 1,
        }],
        io: StageIo::Cs(ComputeIo {
            rsrc2: 5 << 1, // 5 user SGPRs: s0..s4
            threads: [threads, 1, 1],
        }),
        code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
    }
}

#[test]
fn partial_wave_sizes_validate_without_changing_group_dimensions() {
    let bytes = container::build(&[]);
    let container = Container::parse(&bytes).unwrap();
    let previous = lower::TEST_HOST_WAVE32.replace(Some(true));
    for threads in [33, 36, 48, 64] {
        let native = native_of(
            &[
                0xD765_0002,
                0x0001_00C1,
                0xD766_0002,
                0x0002_04C1,
                0x3402_0082,
                0xE070_1000,
                0x8002_0201,
            ],
            true,
            threads,
        );
        let program = ir::build(&native.code, true, native.vgprs).unwrap();
        let st = structure::structure(&program).unwrap();
        let io = io::raise(&program, &native).unwrap();
        let res = resource::track(&program, &native.layout, native.stage, Some(&st)).unwrap();
        let (mut shader, width, _) =
            emit_program(&container, &native, &program, &st, &io, &res).unwrap();
        assert_eq!(width, Some(32));
        let psv = Container::parse(&shader.dxil)
            .unwrap()
            .part(FourCC::PSV0)
            .unwrap()
            .data;
        assert_eq!(u32::from_le_bytes(psv[40..44].try_into().unwrap()), threads);
        if let Ok(mut validator) =
            validator::Validator::load(validator::Validator::default_path().as_deref())
        {
            validator.validate(&mut shader.dxil).unwrap();
        }
    }
    lower::TEST_HOST_WAVE32.set(previous);
}
/// Groups that are not whole host waves of 32 (and an 8 x 8 control) on every adapter that
/// runs 32-lane waves, else WARP when it does: each thread stores its console lane + 1 at its
/// flattened thread index, so every one of the group's words must hold its own index + 1 and
/// the words past the group must stay zero. Skips (and says so) without such an adapter or
/// without the DXIL validator.
#[test]
fn partial_wave_covers_a_6_by_6_group_without_writing_past_it() {
    let _serial = super::host::GPU_TEST_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let Ok(mut validator) =
        validator::Validator::load(validator::Validator::default_path().as_deref())
    else {
        eprintln!("no DXIL validator; skipped");
        return;
    };
    let hosts = super::buffer_tests::gpu::wave_hosts_or_warp(32);
    if hosts.is_empty() {
        eprintln!("no adapter with 32-lane waves; skipped");
        return;
    }
    for (x, y) in [(6, 6), (12, 3), (33, 1), (7, 7), (8, 8)] {
        let threads = x * y;
        let mut native = native_of(
            &[
                0xD765_0002,
                0x0001_00C1,
                0xD766_0002,
                0x0002_04C1,
                0xD569_0003,
                0x0002_0200,
                0x4A06_0700,
                0x3408_0682,
                0x4A04_0481,
                0xE070_1000,
                0x8002_0204,
            ],
            true,
            threads,
        );
        native.io = StageIo::Cs(ComputeIo {
            rsrc2: (5 << 1) | (1 << 11),
            threads: [x, y, 1],
        });
        let bytes = container::build(&[]);
        let container = Container::parse(&bytes).unwrap();
        let program = ir::build(&native.code, true, native.vgprs).unwrap();
        let previous = lower::TEST_HOST_WAVE32.replace(Some(true));
        let result = translate_built(&container, &native, &program);
        lower::TEST_HOST_WAVE32.set(previous);
        let mut shader = result.unwrap();
        validator.validate(&mut shader.dxil).unwrap();
        let n = threads as usize;
        for (adapter, host) in &hosts {
            let words =
                super::buffer_tests::gpu::run_words(host, &shader, [x, 0, 0, 0], 64).unwrap();
            let want: Vec<u32> = (1..=threads).collect();
            assert_eq!(&words[..n], &want[..], "{adapter}: {x} x {y}");
            assert!(words[n..].iter().all(|&w| w == 0), "{adapter}: {x} x {y} wrote past the group: {:?}", &words[n..]);
            eprintln!("{adapter}: {x} x {y}: all {n} values and {} padding words matched", 64 - n);
        }
    }
}

/// The allocation `wave_base` makes for a group that is not whole host waves of 32, modelled
/// on the CPU for host wave layouts a GPU might choose: full waves count up from 0 in steps of
/// 32 (the counter's low half), partial waves take their active lane count from the top (the
/// high half), each lane adds its rank among its wave's active lanes. In any order of arrival
/// every thread gets a distinct index below the group size; with one partial wave whose lanes
/// start at 0 that is the group's final threads in lane order.
#[test]
fn partial_wave_allocation_is_dense_for_any_wave_layout() {
    fn indices(group: u32, waves: &[u32], order: &[usize]) -> Vec<(usize, u32, u32)> {
        let mut counter = 0u32;
        let mut out = Vec::new();
        for &w in order {
            let lo = waves[w];
            let count = lo.count_ones();
            let add = if count < 32 { count << 16 } else { 32 };
            let old = counter;
            counter += add;
            let base = if count < 32 { group - (old >> 16) - count } else { old & 0xFFFF };
            for lane in 0..32 {
                if lo >> lane & 1 != 0 {
                    let rank = (lo & ((1u32 << lane) - 1)).count_ones();
                    out.push((w, lane, base + rank));
                }
            }
        }
        out
    }
    let low = |n: u32| if n == 32 { u32::MAX } else { (1u32 << n) - 1 };
    let layouts: Vec<(u32, Vec<u32>)> = vec![
        (36, vec![u32::MAX, 0xF]),
        (36, vec![u32::MAX, 0xF0]),
        (36, vec![u32::MAX, 0x8000_0007]),
        (36, vec![low(18), low(18) << 7]),
        (100, vec![u32::MAX, 0b1010_1010, u32::MAX, u32::MAX]),
        (1000, (0..31).map(|_| u32::MAX).chain([low(8)]).collect()),
        (1023, (0..31).map(|_| u32::MAX).chain([low(31) << 1]).collect()),
    ];
    for (group, waves) in layouts {
        assert_eq!(waves.iter().map(|w| w.count_ones()).sum::<u32>(), group);
        let forward: Vec<usize> = (0..waves.len()).collect();
        let backward: Vec<usize> = forward.iter().rev().copied().collect();
        for order in [forward, backward] {
            let got = indices(group, &waves, &order);
            let mut seen: Vec<u32> = got.iter().map(|g| g.2).collect();
            seen.sort_unstable();
            assert_eq!(seen, (0..group).collect::<Vec<_>>(), "{group} {waves:x?} {order:?}");
        }
    }
    // the usual layout: one partial wave, lanes from 0, owns the final threads in lane order
    for order in [[0usize, 1], [1, 0]] {
        let got = indices(36, &[u32::MAX, 0xF], &order);
        for (w, lane, index) in got {
            assert_eq!(index, w as u32 * 32 + lane);
        }
    }
}
