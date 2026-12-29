use std::hash::{DefaultHasher, Hash, Hasher};

use super::super::ops::*;
use super::super::{HostGfx, MeshTopology, ShaderOptions, ShaderStage, Target, translate_gfx10_to_spirv};
use super::{S_ENDPGM, assert_spirv_valid, spirv_ops, words_to_bytes};
use crate::spirv::{HashedPixelReads, MeshStream};

fn mesh() -> (Vec<u8>, ShaderOptions) {
    let code = words_to_bytes(&[
        0xBEFC_03FF,
        0x0000_1003,
        0xBF90_0009, // m0, GS_ALLOC_REQ
        0xF800_08CF,
        0x0302_0100, // position
        0xF800_0141,
        0x0000_0004, // primitive
        0xF800_020F,
        0x0302_0100, // param0
        0xF800_021F,
        0x0302_0100, // param1
        0xF800_03FF,
        0x0302_0100, // param31
        S_ENDPGM,
    ]);
    let opts = ShaderOptions {
        target: Target {
            gfx: HostGfx::Gfx10_1,
            mesh_via_compute: true,
            ..Target::default()
        },
        stage: ShaderStage::Mesh,
        wave64: true,
        workgroup_size: [64, 1, 1],
        mesh_max_vertices: 64,
        mesh_max_primitives: 64,
        ngg_es_verts: 64,
        ..ShaderOptions::default()
    };
    (code, opts)
}

#[test]
fn compact_groups_keep_position_primitive_and_every_consumed_location() {
    let (code, mut opts) = mesh();
    // With compact_prims active (Gfx10_1 + rdna1_compact_streams): +16 B live_count header.
    // param_places() proves mesh() has no per-primitive params even when pixel_reads is None,
    // so orig_prim table is omitted -> +16 B only (4352 + 16 = 4368).
    for (reads, bytes) in [
        (None, 4368),
        (Some([0; 4]), 1296),
        (Some([1, 0, 0, 1 << 31]), 3344),
        (Some([2; 4]), 2320),
    ] {
        opts.pixel_reads = HashedPixelReads(reads);
        assert_eq!(
            MeshStream::new(&code, &opts).unwrap().group_bytes(),
            bytes,
            "{reads:?}"
        );
    }
    let key = |opts: &ShaderOptions| {
        let mut h = DefaultHasher::new();
        opts.hash(&mut h);
        h.finish()
    };
    let compact = key(&opts);
    opts.target.rdna1_compact_streams = false;
    assert_ne!(compact, key(&opts));
    assert_eq!(MeshStream::new(&code, &opts).unwrap().group_bytes(), 4352);
    opts.target.gfx = HostGfx::Gfx10_3;
    let other = key(&opts);
    opts.target.rdna1_compact_streams = true;
    assert_eq!(other, key(&opts));
    assert_eq!(MeshStream::new(&code, &opts).unwrap().group_bytes(), 4352);
}

#[test]
fn mesh_writer_and_reader_agree_when_only_a_remapped_input_is_live() {
    let (code, mut opts) = mesh();
    for (name, control, splits, prims, location, want_bytes, want_16, want_8) in [
        ("split", 1, vec![(1, 1)], 0, 2, 2320, (2, 2), (0, 0)),
        // Exclusive high-half f16 read packs into uvec2 (8 B/lane -> saves 512 B per 64 lanes).
        ("high half", 1 | crate::native::PS_INPUT_FP16, vec![], 0, 3, 1808, (1, 1), (1, 1)),
        // Per-primitive adds 256 B orig_prim table (+272 B total header vs non-compact).
        ("primitive", 1, vec![], 1, 2, 2576, (2, 2), (0, 0)),
    ] {
        opts.ps_input_cntl = vec![0, control];
        opts.ps_input_splits = splits;
        opts.ps_in_control = prims << 9;
        opts.vs_out_config = prims << 8;
        opts.pixel_reads = HashedPixelReads(Some([0, 0, 1 << location, 0]));
        let layout = MeshStream::new(&code, &opts).unwrap();
        let writer = translate_gfx10_to_spirv(&code, &opts).unwrap();
        let reader = layout.vertex(&opts);
        assert_spirv_valid(&writer.as_bytes());
        assert_spirv_valid(&words_to_bytes(&reader));
        assert_eq!(layout.group_bytes(), want_bytes, "{name}");
        let stores_16 = spirv_ops(&writer.words)
            .filter(|(op, a)| *op == OP_STORE && a[2..] == [MEM_ACCESS_ALIGNED, 16])
            .count();
        let loads_16 = spirv_ops(&reader)
            .filter(|(op, a)| *op == OP_LOAD && a[3..] == [MEM_ACCESS_ALIGNED, 16])
            .count();
        let stores_8 = spirv_ops(&writer.words)
            .filter(|(op, a)| *op == OP_STORE && a[2..] == [MEM_ACCESS_ALIGNED, 8])
            .count();
        let loads_8 = spirv_ops(&reader)
            .filter(|(op, a)| *op == OP_LOAD && a[3..] == [MEM_ACCESS_ALIGNED, 8])
            .count();
        assert_eq!((stores_16, loads_16), want_16, "{name} 16B");
        assert_eq!((stores_8, loads_8), want_8, "{name} 8B");
        let outputs: Vec<_> = spirv_ops(&reader)
            .filter(|(op, a)| *op == OP_DECORATE && a[1] == DEC_LOCATION)
            .map(|(_, a)| a[2])
            .collect();
        assert_eq!(outputs, [location], "{name}");
    }
}

#[test]
fn separate_vertex_and_primitive_lanes_and_compr_8b_packing_shrink_group_bytes() {
    // Same as mesh() but param0 is `compr=true` (bit 10 set in w0).
    let code = words_to_bytes(&[
        0xBEFC_03FF,
        0x0000_1003,
        0xBF90_0009,
        0xF800_08CF,
        0x0302_0100, // position
        0xF800_0141,
        0x0000_0004, // primitive
        0xF800_060F,
        0x0302_0100, // param0, compr=true
        S_ENDPGM,
    ]);
    let mut opts = mesh().1;
    opts.mesh_max_vertices = 32;
    opts.mesh_max_primitives = 64;
    opts.pixel_reads = HashedPixelReads(Some([0, 0, 1, 0])); // param0 vertex-only
    let compact = MeshStream::new(&code, &opts).unwrap();
    let writer = translate_gfx10_to_spirv(&code, &opts).unwrap();
    let reader = compact.vertex(&opts);
    assert_spirv_valid(&writer.as_bytes());
    assert_spirv_valid(&words_to_bytes(&reader));
    assert!(compact.compact_prims());
    // Header 16 + 256 (272 B) + position 32*16 (512 B) + compr param0 32*8 (256 B) = 1040 B.
    assert_eq!(compact.group_bytes(), 1040);
    let stores_8 = spirv_ops(&writer.words)
        .filter(|(op, a)| *op == OP_STORE && a[2..] == [MEM_ACCESS_ALIGNED, 8])
        .count();
    let loads_8 = spirv_ops(&reader)
        .filter(|(op, a)| *op == OP_LOAD && a[3..] == [MEM_ACCESS_ALIGNED, 8])
        .count();
    assert_eq!((stores_8, loads_8), (1, 1));
    // Verify ballot compaction + atomicUMax vertexCount update are emitted in writer.
    assert!(spirv_ops(&writer.words).any(|(op, _)| op == OP_GROUP_NON_UNIFORM_BALLOT));
    assert!(spirv_ops(&writer.words).any(|(op, _)| op == OP_GROUP_NON_UNIFORM_BALLOT_BIT_COUNT));
    assert!(spirv_ops(&writer.words).any(|(op, _)| op == OP_ATOMIC_U_MAX));
    // Verify VS only performs 1 bitfield extraction when compact_prims is active.
    assert_eq!(spirv_ops(&reader).filter(|(op, _)| *op == OP_BITFIELD_U_EXTRACT).count(), 1);

    // Turning off rdna1_compact_streams restores full max(32,64)*16 layout: 256 + 1024 + 1024 = 2304 B.
    opts.target.rdna1_compact_streams = false;
    let uncompact = MeshStream::new(&code, &opts).unwrap();
    assert!(!uncompact.compact_prims());
    assert_eq!(uncompact.group_bytes(), 2304);

    // Per-primitive param uses `primitives` (64) lanes + 256 B orig_prim table.
    // `first_prim = (vs_out_config >> 1 & 0x1f) + 1 = 1`, so `param1` is the primitive export.
    let prim_code = words_to_bytes(&[
        0xBEFC_03FF,
        0x0000_1003,
        0xBF90_0009,
        0xF800_08CF,
        0x0302_0100, // position
        0xF800_0141,
        0x0000_0004, // primitive
        0xF800_061F,
        0x0302_0100, // param1, compr=true
        S_ENDPGM,
    ]);
    opts.target.rdna1_compact_streams = true;
    opts.ps_input_cntl = vec![0, 1];
    opts.ps_in_control = 1 << 9;
    opts.vs_out_config = 1 << 8;
    opts.pixel_reads = HashedPixelReads(Some([0, 0, 1 << 2, 0]));
    let prim_layout = MeshStream::new(&prim_code, &opts).unwrap();
    let prim_writer = translate_gfx10_to_spirv(&prim_code, &opts).unwrap();
    let prim_reader = prim_layout.vertex(&opts);
    assert_spirv_valid(&prim_writer.as_bytes());
    assert_spirv_valid(&words_to_bytes(&prim_reader));
    // Header 16 + 256 + 256 (528 B) + position 32*16 (512 B) + prim compr param1 64*8 (512 B) = 1552 B.
    assert_eq!(prim_layout.group_bytes(), 1552);
    // And with non-compr (code from mesh()): 528 + 32*16 + 64*16 = 2064 B.
    assert_eq!(MeshStream::new(&mesh().0, &opts).unwrap().group_bytes(), 2064);

    // LDS pressure fallback disables compact_prims cleanly without failing.
    opts.lds_bytes = opts.target.lds_limits.compute;
    let fallback = MeshStream::new(&prim_code, &opts).unwrap();
    assert!(!fallback.compact_prims());
    assert_eq!(fallback.group_bytes(), 1280);
}

#[test]
fn vertex_reader_widens_group_offset_and_hoists_attribute_loads() {
    let (code, mut opts) = mesh();
    for topology in [MeshTopology::Points, MeshTopology::Lines, MeshTopology::Triangles] {
        opts.mesh_topology = topology;
        opts.pixel_reads = HashedPixelReads(None);
        let layout = MeshStream::new(&code, &opts).unwrap();
        let reader = layout.vertex(&opts);
        assert_spirv_valid(&words_to_bytes(&reader));
        let udiv_count = spirv_ops(&reader).filter(|(op, _)| *op == OP_U_DIV).count();
        assert_eq!(udiv_count, 0, "{topology:?}: exact umulhi / 3 eliminates OP_U_DIV");
        if topology == MeshTopology::Triangles {
            let umul_ext = spirv_ops(&reader).filter(|(op, _)| *op == OP_U_MUL_EXTENDED).count();
            assert_eq!(umul_ext, 1);
        }
        // Compact primitives path only extracts the requested corner index once.
        let bfe_count = spirv_ops(&reader).filter(|(op, _)| *op == OP_BITFIELD_U_EXTRACT).count();
        assert_eq!(bfe_count, 1);
        // Only three u64 widenings (group + prim_word_base + vert_base), not one per attribute.
        let group_u64 = spirv_ops(&reader).filter(|(op, _)| *op == OP_U_CONVERT).count();
        assert_eq!(group_u64, 3, "{topology:?}: group + prim_word_base + vert_base");
    }
}
