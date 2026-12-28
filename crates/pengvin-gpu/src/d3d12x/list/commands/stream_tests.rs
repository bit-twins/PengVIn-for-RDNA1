use std::cell::RefCell;

use super::{StreamDraw, StreamRows, Streams, kernels};
use pengvin_shader::spirv::STREAM_BASE;

fn draw(shader: u64, rows: std::ops::Range<u32>) -> StreamDraw {
    StreamDraw {
        shader,
        words: std::array::from_fn(|i| i as u32 + 100),
        rows,
        direct_groups: 0,
    }
}

#[test]
fn each_dispatch_sees_its_own_base_and_the_complete_draw_constants() {
    // The address crosses a 4 GiB boundary on the second row, then only its low word changes.
    let mut draws = vec![draw(7, 0..2), draw(7, 2..3), draw(8, 3..4), draw(7, 4..5)];
    draws[1].words[8] = 900;
    draws[2].words[63] = 901;
    let mut streams = Streams {
        table: 0,
        records: 0x1000,
        rows: 5,
        size: 4096,
        reserved: 0,
        has_compact: false,
        direct_only: false,
        draws,
        region_args: Vec::new(),
    };
    let expected = [0, 0, 1, 2, 3].map(|i| streams.draws[i].words);
    for compact in [false, true, true] {
        let constants = RefCell::new([0u32; 64]);
        let mut binds = Vec::new();
        let mut widths = Vec::new();
        let mut submitted = Vec::new();
        let stats = streams.encode(
            compact,
            |va| va + 0xffff_ffd0 - 0x1000,
            |shader| binds.push(shader),
            |first, words| {
                let start = first as usize;
                constants.borrow_mut()[start..start + words.len()].copy_from_slice(words);
                widths.push(words.len());
            },
            |va, direct| {
                assert_eq!(direct, 0);
                submitted.push((va, *constants.borrow()));
            },
        );
        // Sorted by (shader, words): [draws[0], draws[3], draws[1], draws[2]] saves 1 bind
        // and groups the two identical shader-7 push blocks so draws[3] only pushes STREAM_BASE.
        assert_eq!(binds, [7, 8]);
        assert_eq!(stats.actual, 2);
        assert_eq!(submitted.len(), 5);
        submitted.sort_by_key(|&(va, _)| va);
        for (row, ((va, actual), mut want)) in submitted.into_iter().zip(expected).enumerate() {
            assert_eq!(va, 0x1000 + row as u64 * kernels::STREAM_RECORD);
            let base = 0xffff_ffe8u64 + row as u64 * 28;
            want[STREAM_BASE as usize] = base as u32;
            want[STREAM_BASE as usize + 1] = (base >> 32) as u32;
            assert_eq!(actual, want, "row {row}");
        }
        if compact {
            assert_eq!(widths.len(), 5);
            assert_eq!(widths[0], 64);
            // Row 1 (same draw) and row 4 (co-sorted identical push words) push only STREAM_BASE.
            assert!(widths[1] <= 2 && widths[2] <= 2 && widths[3..].iter().all(|&n| n <= 56));
        } else {
            assert_eq!(widths, [64, 2, 2, 64, 2, 64, 2, 64, 2]);
        }
    }
}

#[test]
fn direct_only_batch_dispatches_known_group_counts_and_skips_indirect_place_barrier() {
    let mut d0 = draw(7, 0..1);
    d0.direct_groups = 12;
    let mut d1 = draw(7, 1..2);
    d1.direct_groups = 4;
    let mut streams = Streams {
        table: 0,
        records: 0x2000,
        rows: 2,
        size: 4096,
        reserved: 0,
        has_compact: false,
        direct_only: true,
        draws: vec![d0, d1],
        region_args: Vec::new(),
    };
    let mut seen = Vec::new();
    streams.encode(true, |va| va, |_| {}, |_, _| {}, |va, direct| seen.push((va, direct)));
    seen.sort_by_key(|&(va, _)| va);
    assert_eq!(seen, [(0x2000, 12), (0x2000 + kernels::STREAM_RECORD, 4)]);
    // Mixed direct + indirect batch falls back to indirect for all rows.
    streams.direct_only = false;
    seen.clear();
    streams.encode(true, |va| va, |_| {}, |_, _| {}, |va, direct| seen.push((va, direct)));
    assert!(seen.iter().all(|&(_, d)| d == 0));
}

#[test]
fn recycled_draw_storage_survives_table_rollover_without_replaying_draws() {
    let mut rows = StreamRows::default();
    let draws = vec![draw(1, 0..1), draw(2, 1..2)];
    let allocation = draws.as_ptr();
    rows.recycle(draws, Vec::with_capacity(4), true);
    assert_eq!(
        rows.take(kernels::REGION_ROWS, || Some((16, 32))),
        Some((16, 32))
    );
    // Still fits in the 4x slab without rolling over.
    assert!(rows.holds(1));
    assert_eq!(
        rows.take(StreamRows::SLAB_ROWS - kernels::REGION_ROWS, || Some((99, 99))),
        Some((16 + size_of::<kernels::RegionArgs>() as u64 * u64::from(kernels::REGION_ROWS), 32 + kernels::STREAM_RECORD * u64::from(kernels::REGION_ROWS)))
    );
    assert_eq!(rows.take(1, || Some((64, 128))), Some((64, 128)));
    let draws = rows.take_draws();
    assert!(draws.is_empty());
    assert_eq!(draws.as_ptr(), allocation);
    assert_eq!(rows.take_draws().capacity(), 0);
    rows.recycle(draws, Vec::new(), false);
    assert_eq!(rows.take_draws().capacity(), 0);
    rows.recycle(Vec::with_capacity(kernels::REGION_ROWS as usize + 1), Vec::new(), true);
    assert_eq!(rows.take_draws().capacity(), 0);
}

#[test]
fn has_compact_gates_indirect_command_and_ssbo_write_barriers() {
    use crate::d3d12x::backend::{
        VK_ACCESS_2_INDIRECT_COMMAND_READ_BIT, VK_ACCESS_2_SHADER_STORAGE_READ_BIT,
        VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT, VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT,
        VK_PIPELINE_STAGE_2_DRAW_INDIRECT_BIT, VK_PIPELINE_STAGE_2_VERTEX_SHADER_BIT,
    };
    let (ds_off, da_off) = Streams::post_barrier_masks(false);
    assert_eq!(ds_off, VK_PIPELINE_STAGE_2_VERTEX_SHADER_BIT);
    assert_eq!(da_off, VK_ACCESS_2_SHADER_STORAGE_READ_BIT);

    let (ds_on, da_on) = Streams::post_barrier_masks(true);
    assert_eq!(ds_on, VK_PIPELINE_STAGE_2_DRAW_INDIRECT_BIT | VK_PIPELINE_STAGE_2_VERTEX_SHADER_BIT);
    assert_eq!(da_on, VK_ACCESS_2_INDIRECT_COMMAND_READ_BIT | VK_ACCESS_2_SHADER_STORAGE_READ_BIT);

    let place_off = Streams::place_dst_access(VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT, false);
    assert_eq!(place_off & VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT, 0);
    assert_ne!(place_off & VK_ACCESS_2_INDIRECT_COMMAND_READ_BIT, 0);
    assert_ne!(place_off & VK_ACCESS_2_SHADER_STORAGE_READ_BIT, 0);

    let place_on = Streams::place_dst_access(VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT, true);
    assert_ne!(place_on & VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT, 0);
}

#[test]
fn gfx_only_barrier_predicates_allow_raster_and_flush_compute_or_buffers() {
    use crate::d3d12x::barriers::{
        self, D3d12BarrierGroup, D3d12ResourceBarrier, D3d12TransitionBarrier,
    };
    use crate::d3d12x::list::{barrier_groups_gfx_only, barriers_gfx_only};

    let leg = |ty: u32, flags: u32, before: u32, after: u32| D3d12ResourceBarrier {
        ty,
        flags,
        transition: D3d12TransitionBarrier {
            resource: std::ptr::null_mut(),
            subresource: u32::MAX,
            state_before: before,
            state_after: after,
        },
    };
    assert!(barriers_gfx_only(&[leg(
        0,
        0,
        barriers::STATE_RENDER_TARGET,
        barriers::STATE_PIXEL_SHADER_RESOURCE
    )]));
    assert!(barriers_gfx_only(&[leg(
        0,
        0,
        barriers::STATE_DEPTH_WRITE,
        barriers::STATE_DEPTH_READ
    )]));
    assert!(!barriers_gfx_only(&[leg(0, 1, barriers::STATE_RENDER_TARGET, barriers::STATE_PIXEL_SHADER_RESOURCE)]));
    assert!(!barriers_gfx_only(&[leg(2, 0, barriers::STATE_RENDER_TARGET, barriers::STATE_PIXEL_SHADER_RESOURCE)]));
    for bad in [
        barriers::STATE_COMMON,
        barriers::STATE_UNORDERED_ACCESS,
        barriers::STATE_NON_PIXEL_SHADER_RESOURCE,
        barriers::STATE_INDIRECT_ARGUMENT,
        barriers::STATE_VERTEX_AND_CBV,
        barriers::STATE_COPY_DEST,
        barriers::STATE_COPY_SOURCE,
    ] {
        assert!(!barriers_gfx_only(&[leg(0, 0, barriers::STATE_RENDER_TARGET, bad)]), "after={bad:#x}");
        assert!(!barriers_gfx_only(&[leg(0, 0, bad, barriers::STATE_PIXEL_SHADER_RESOURCE)]), "before={bad:#x}");
    }

    let make_tex = |sb: u32, sa: u32, ab: u32, aa: u32| {
        let mut buf = [0u8; barriers::TEXTURE_BARRIER_BYTES];
        for (i, w) in [sb, sa, ab, aa].into_iter().enumerate() {
            buf[i * 4..(i + 1) * 4].copy_from_slice(&w.to_le_bytes());
        }
        buf
    };
    let ok = make_tex(0x40, 0x10, 0x8, 0x80); // RT -> PS, RT -> SRV
    assert!(barrier_groups_gfx_only(&[D3d12BarrierGroup { ty: 1, count: 1, ptr: ok.as_ptr() }]));
    let bad_sync_none = make_tex(0, 0x10, 0x8000_0000, 0x80);
    assert!(!barrier_groups_gfx_only(&[D3d12BarrierGroup { ty: 1, count: 1, ptr: bad_sync_none.as_ptr() }]));
    let bad_cs = make_tex(0x80, 0x10, 0x10, 0x80); // COMPUTE_SHADING / UAV
    assert!(!barrier_groups_gfx_only(&[D3d12BarrierGroup { ty: 1, count: 1, ptr: bad_cs.as_ptr() }]));
    let bad_nps = make_tex(0x40, 0x2000, 0x8, 0x80); // NON_PIXEL_SHADING
    assert!(!barrier_groups_gfx_only(&[D3d12BarrierGroup { ty: 1, count: 1, ptr: bad_nps.as_ptr() }]));
    let bad_uav = make_tex(0x40, 0x10, 0x10, 0x80); // ACCESS_UNORDERED_ACCESS
    assert!(!barrier_groups_gfx_only(&[D3d12BarrierGroup { ty: 1, count: 1, ptr: bad_uav.as_ptr() }]));
    assert!(!barrier_groups_gfx_only(&[D3d12BarrierGroup { ty: 0, count: 1, ptr: ok.as_ptr() }])); // GLOBAL
    assert!(!barrier_groups_gfx_only(&[D3d12BarrierGroup { ty: 2, count: 1, ptr: ok.as_ptr() }])); // BUFFER
}
