use crate::gfx10::{self, Encoding, Fields};

use super::builder::SpirvBuilder;
use super::ops::*;
use super::{MeshTopology, ShaderOptions, ShaderStage, SpirvError};

pub const STREAM_ADDRESS: u32 = 32;
pub const STREAM_FIRST_GROUP: u32 = STREAM_ADDRESS + 2;
/// The address, two words, of the word holding where in the stream the dispatch's first group goes.
pub const STREAM_BASE: u32 = STREAM_ADDRESS + 3;
/// Cache-key marker for the compact mesh stream writer/reader ABI (v4: single-chunk PrimCompact,
/// reused STREAM_BASE load, exact umulhi /3 in vertex reader).
#[allow(dead_code)]
pub const MESH_STREAM_VERSION: &[u8] = b"pengvin-compact-mesh-stream-v4";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ParamEncoding {
    /// Full `vec4<f32>` (16 B/lane).
    Vec4F32,
    /// Two packed `f16` pairs from `exp ... compr` (`uvec2`, 8 B/lane), unpacked in vertex fetch.
    ComprF16,
    /// Four `f16` values from the low 16 bits of each component (`uvec2`, 8 B/lane).
    HalfLoF16,
    /// Four `f16` values from the high 16 bits of each component (`uvec2`, 8 B/lane).
    HalfHiF16,
}

impl ParamEncoding {
    pub(super) fn bytes_per_lane(self) -> u32 {
        match self {
            ParamEncoding::Vec4F32 => 16,
            ParamEncoding::ComprF16 | ParamEncoding::HalfLoF16 | ParamEncoding::HalfHiF16 => 8,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct SlotLayout {
    pub offset: u32,
    pub bytes_per_lane: u32,
    pub lanes: u32,
    pub encoding: ParamEncoding,
}

#[derive(Clone, Copy, Debug)]
pub struct MeshStream {
    pub topology: MeshTopology,
    pub primitives: u32,
    vertices: u32,
    clip: u32,
    cull: u32,
    params: u32,
    compact_layout: bool,
    compact_prims: bool,
    vert_only_params: u32,
    prim_only_params: u32,
    compr_params: u32,
    half_lo_params: u32,
    half_hi_params: u32,
    writes_memory: bool,
}

impl MeshStream {
    pub fn new(code: &[u8], opts: &ShaderOptions) -> Result<Self, SpirvError> {
        if opts.stage != ShaderStage::Mesh || opts.payload_bytes != 0 || opts.ngg_es_verts == 0 {
            return Err(SpirvError::Lowering(
                "mesh streams require a standalone NGG mesh program".into(),
            ));
        }
        let (clip, cull) = if opts.vs_pos_format == 0 {
            (0, 0)
        } else {
            crate::native::clip_distances(opts.vs_pos_format, opts.vs_clip_cntl)
                .map_err(|e| SpirvError::Lowering(e.to_string()))?
        };
        let mut params = 0u32;
        let mut saw_compr = 0u32;
        let mut saw_uncompr = 0u32;
        let mut writes = false;
        for inst in gfx10::decode(code)? {
            writes |= writes_memory(&inst);
            if inst.encoding == Encoding::Exp
                && let Fields::Exp {
                    target: t @ 32..=63,
                    compr,
                    ..
                } = inst.fields(opts.wave64)
            {
                let bit = 1u32 << (t - 32);
                params |= bit;
                if compr {
                    saw_compr |= bit;
                } else {
                    saw_uncompr |= bit;
                }
            }
        }
        let compact_layout = opts.target.compact_mesh_streams();
        let mut vert_only_params = 0u32;
        let mut prim_only_params = 0u32;
        let mut compr_params = 0u32;
        let mut half_lo_params = 0u32;
        let mut half_hi_params = 0u32;
        // The vertex reader can map one export to several locations, including halves
        // and per-primitive inputs. Use its map and keep the full layout for unknown reads.
        if compact_layout {
            let mut remaining = params;
            while remaining != 0 {
                let param = remaining.trailing_zeros() as u8;
                let bit = 1u32 << param;
                remaining &= remaining - 1;
                let places = super::lower::param_places(opts, param);
                if opts.pixel_reads.0.is_some() && !places.iter().any(|p| p.read) {
                    params &= !bit;
                    continue;
                }
                let mut any_prim = false;
                let mut any_vert = false;
                let mut all_lo = true;
                let mut all_hi = true;
                let mut any_read = false;
                for p in places.iter().filter(|p| p.read) {
                    any_read = true;
                    if p.per_primitive {
                        any_prim = true;
                    } else {
                        any_vert = true;
                    }
                    all_lo &= p.half == Some(false);
                    all_hi &= p.half == Some(true);
                }
                if any_prim && !any_vert {
                    prim_only_params |= bit;
                } else if any_vert && !any_prim {
                    vert_only_params |= bit;
                }
                if (saw_compr & bit) != 0 && (saw_uncompr & bit) == 0 {
                    compr_params |= bit;
                } else if opts.pixel_reads.0.is_some()
                    && any_read
                    && (saw_uncompr & bit) != 0
                    && (saw_compr & bit) == 0
                {
                    if all_lo {
                        half_lo_params |= bit;
                    } else if all_hi {
                        half_hi_params |= bit;
                    }
                }
            }
        }
        let primitives = opts.mesh_max_primitives.clamp(1, 256);
        let vertices = opts.mesh_max_vertices.clamp(1, 256);
        let lanes = opts.workgroup_size.iter().map(|&n| n.max(1)).product::<u32>();
        // LDS needed for primitive compaction: prims[u32] + waves[32 u32] + base[u32].
        let compact_lds = primitives * 4 + 33 * 4;
        let compact_prims = compact_layout
            && lanes <= 256
            && opts.lds_bytes.saturating_add(compact_lds) <= opts.target.lds_limits.compute;
        Ok(Self {
            topology: opts.mesh_topology,
            primitives,
            vertices,
            clip,
            cull,
            params,
            compact_layout,
            compact_prims,
            vert_only_params,
            prim_only_params,
            compr_params,
            half_lo_params,
            half_hi_params,
            writes_memory: writes,
        })
    }

    pub fn compact_prims(self) -> bool {
        self.compact_prims
    }

    pub(super) fn needs_orig_prim(self) -> bool {
        self.compact_prims
            && (self.prim_only_params != 0
                || (self.params & !(self.vert_only_params | self.prim_only_params)) != 0)
    }

    fn header_bytes(self) -> u32 {
        let prim_words = self.primitives.next_multiple_of(4) * 4;
        if !self.compact_prims {
            prim_words
        } else if self.needs_orig_prim() {
            // [live_count + 12B pad] + [compact_packed] + [orig_prim]
            16 + prim_words + prim_words
        } else {
            // [live_count + 12B pad] + [compact_packed]
            16 + prim_words
        }
    }

    fn compact_prim_offset(self) -> u32 {
        if self.compact_prims { 16 } else { 0 }
    }

    fn orig_prim_offset(self) -> u32 {
        16 + self.primitives.next_multiple_of(4) * 4
    }

    fn corners(self) -> u32 {
        match self.topology {
            MeshTopology::Points => 1,
            MeshTopology::Lines => 2,
            MeshTopology::Triangles => 3,
        }
    }

    pub fn draw_vertices(self) -> u32 {
        self.primitives * self.corners()
    }

    pub(super) fn lanes(self) -> u32 {
        self.vertices.max(self.primitives)
    }

    fn vert_lanes(self) -> u32 {
        if self.compact_layout {
            self.vertices
        } else {
            self.lanes()
        }
    }

    fn vectors(self) -> u32 {
        1 + (self.clip + self.cull).div_ceil(4)
    }

    fn param_encoding(self, param: u8) -> ParamEncoding {
        let bit = 1u32 << param;
        if (self.compr_params & bit) != 0 {
            ParamEncoding::ComprF16
        } else if (self.half_lo_params & bit) != 0 {
            ParamEncoding::HalfLoF16
        } else if (self.half_hi_params & bit) != 0 {
            ParamEncoding::HalfHiF16
        } else {
            ParamEncoding::Vec4F32
        }
    }

    fn param_lanes(self, param: u8) -> u32 {
        if !self.compact_layout {
            return self.lanes();
        }
        let bit = 1u32 << param;
        if (self.prim_only_params & bit) != 0 {
            self.primitives
        } else if (self.vert_only_params & bit) != 0 {
            self.vertices
        } else {
            self.lanes()
        }
    }

    pub(super) fn slot_info(self, target: u8) -> Option<SlotLayout> {
        let header = self.header_bytes();
        if target == 20 {
            return Some(SlotLayout {
                offset: self.compact_prim_offset(),
                bytes_per_lane: 4,
                lanes: self.primitives,
                encoding: ParamEncoding::Vec4F32,
            });
        }
        let vert_lanes = self.vert_lanes();
        let vectors = self.vectors();
        if let 12..=14 = target {
            let k = u32::from(target - 12);
            return (k < vectors).then_some(SlotLayout {
                offset: header + k * vert_lanes * 16,
                bytes_per_lane: 16,
                lanes: vert_lanes,
                encoding: ParamEncoding::Vec4F32,
            });
        }
        if let 32..=63 = target {
            let want = target - 32;
            let want_bit = 1u32 << want;
            if (self.params & want_bit) == 0 {
                return None;
            }
            let mut cursor = header + vectors * vert_lanes * 16;
            let mut remaining = self.params & (want_bit - 1);
            while remaining != 0 {
                let p = remaining.trailing_zeros() as u8;
                remaining &= remaining - 1;
                let enc = self.param_encoding(p);
                let lanes = self.param_lanes(p);
                cursor = (cursor + lanes * enc.bytes_per_lane()).next_multiple_of(16);
            }
            let encoding = self.param_encoding(want);
            return Some(SlotLayout {
                offset: cursor,
                bytes_per_lane: encoding.bytes_per_lane(),
                lanes: self.param_lanes(want),
                encoding,
            });
        }
        None
    }

    pub fn group_bytes(self) -> u32 {
        let header = self.header_bytes();
        let mut cursor = header + self.vectors() * self.vert_lanes() * 16;
        let mut remaining = self.params;
        while remaining != 0 {
            let p = remaining.trailing_zeros() as u8;
            remaining &= remaining - 1;
            let enc = self.param_encoding(p);
            let lanes = self.param_lanes(p);
            cursor = (cursor + lanes * enc.bytes_per_lane()).next_multiple_of(16);
        }
        cursor.next_multiple_of(16)
    }

    /// Whether the program writes memory besides its stream: its dispatches keep their place among the draws.
    pub fn writes_memory(self) -> bool {
        self.writes_memory
    }

    pub(super) fn group(self, b: &mut SpirvBuilder, pc: u32, group: u32) -> u32 {
        let lo = push(b, pc);
        let hi = push(b, pc + 1);
        let pair = b.ty_uvec2();
        let address = b.composite_construct(pair, &[lo, hi]);
        let long = b.ty_u64();
        let base = b.bitcast(long, address);
        // Widen before multiplying so `group * group_bytes` never wraps at 4 GiB.
        let group = b.emit_res(OP_U_CONVERT, long, &[group]);
        let bytes = b.const_u64(u64::from(self.group_bytes()));
        let offset = b.emit_res(OP_I_MUL, long, &[group, bytes]);
        b.emit_res(OP_I_ADD, long, &[base, offset])
    }

    fn lane_base(b: &mut SpirvBuilder, group: u32, lane: u32, stride: u32) -> u32 {
        let word = b.ty_u32();
        let long = b.ty_u64();
        let stride = b.const_u32(stride);
        let offset = b.emit_res(OP_I_MUL, word, &[lane, stride]);
        let offset = b.emit_res(OP_U_CONVERT, long, &[offset]);
        b.emit_res(OP_I_ADD, long, &[group, offset])
    }

    fn slot_pointer(b: &mut SpirvBuilder, lane_base: u32, start: u32, size: u32, ty: u32) -> u32 {
        let long = b.ty_u64();
        let address = if start == 0 {
            lane_base
        } else {
            // Keep constant slot offset separate so ACO can CSE `lane_base` and fold immediate offsets.
            let start = b.const_u64(u64::from(start));
            b.emit_res(OP_I_ADD, long, &[lane_base, start])
        };
        let block = b.ty_phys_buf_block(ty, size);
        let ptr = b.ty_ptr(SC_PHYSICAL_STORAGE_BUFFER, block);
        let block = b.emit_res(OP_CONVERT_U_TO_PTR, ptr, &[address]);
        let ptr = b.ty_ptr(SC_PHYSICAL_STORAGE_BUFFER, ty);
        let zero = b.const_u32(0);
        b.access_chain(ptr, block, &[zero])
    }

    pub(super) fn pointer(
        self,
        b: &mut SpirvBuilder,
        group: u32,
        lane: u32,
        target: u8,
    ) -> Option<u32> {
        let info = self.slot_info(target)?;
        let ty = if target == 20 {
            b.ty_u32()
        } else if info.bytes_per_lane == 8 {
            b.ty_uvec2()
        } else {
            b.ty_vec4_f32()
        };
        let base = Self::lane_base(b, group, lane, info.bytes_per_lane);
        Some(Self::slot_pointer(b, base, info.offset, info.bytes_per_lane, ty))
    }

    pub fn vertex(self, opts: &ShaderOptions) -> Vec<u32> {
        let mut b = SpirvBuilder::new(EXEC_MODEL_VERTEX, "main");
        let entry = b.alloc_id();
        b.enter_entry_block(entry);
        let word = b.ty_u32();
        let uvec2 = b.ty_uvec2();
        let boolean = b.ty_bool();
        let float = b.ty_f32();
        let vec2 = b.ty_vec2_f32();
        let vec4 = b.ty_vec4_f32();
        let vertex = input(&mut b, BUILTIN_VERTEX_INDEX);
        let instance = input(&mut b, BUILTIN_INSTANCE_INDEX);
        let group = self.group(&mut b, 0, instance);
        let (primitive, corner) = match self.topology {
            MeshTopology::Points => (vertex, b.const_u32(0)),
            MeshTopology::Lines => {
                let one = b.const_u32(1);
                (
                    b.emit_res(OP_SHIFT_RIGHT_LOGICAL, word, &[vertex, one]),
                    b.emit_res(OP_BITWISE_AND, word, &[vertex, one]),
                )
            }
            MeshTopology::Triangles => {
                // Exact floor(v / 3) for all 0 <= v < 2^31 (draw_vertices <= 256 * 3 = 768).
                let carry_ty = b.ty_carry_result();
                let magic = b.const_u32(0xaaaa_aaab);
                let one = b.const_u32(1);
                let three = b.const_u32(3);
                let prod = b.emit_res(OP_U_MUL_EXTENDED, carry_ty, &[vertex, magic]);
                let hi = b.composite_extract(word, prod, 1);
                let prim = b.emit_res(OP_SHIFT_RIGHT_LOGICAL, word, &[hi, one]);
                let prim_x3 = b.emit_res(OP_I_MUL, word, &[prim, three]);
                let corner = b.emit_res(OP_I_SUB, word, &[vertex, prim_x3]);
                (prim, corner)
            }
        };
        let pos = output(&mut b, vec4, DEC_BUILTIN, BUILTIN_POSITION);
        let draw = b.alloc_id();
        let skip = b.alloc_id();
        let done = b.alloc_id();
        let width = b.const_u32(9);
        let (idx, prim_for_attr) = if self.compact_prims {
            // Check per-meshlet live_count first (single L1-cached scalar load per wave).
            let live_count_ptr = Self::slot_pointer(&mut b, group, 0, 4, word);
            let live_count = b.load_aligned(word, live_count_ptr, 4);
            let live = b.emit_res(OP_U_LESS_THAN, boolean, &[primitive, live_count]);
            b.selection_merge(done);
            b.branch_cond(live, draw, skip);
            b.label(skip);
            let one = b.const_f32(1.0);
            let two = b.const_f32(2.0);
            let outside = b.const_composite(vec4, &[two, two, two, one]);
            b.store(pos, outside);
            b.branch(done);
            b.label(draw);
            let prim_word_base = Self::lane_base(&mut b, group, primitive, 4);
            let ptr = Self::slot_pointer(&mut b, prim_word_base, self.compact_prim_offset(), 4, word);
            let packed = b.load_aligned(word, ptr, 4);
            let orig_prim = if self.needs_orig_prim() {
                let optr = Self::slot_pointer(&mut b, prim_word_base, self.orig_prim_offset(), 4, word);
                b.load_aligned(word, optr, 4)
            } else {
                primitive
            };
            let ten = b.const_u32(10);
            let shift = b.emit_res(OP_I_MUL, word, &[corner, ten]);
            let idx = b.emit_res(OP_BITFIELD_U_EXTRACT, word, &[packed, shift, width]);
            (idx, orig_prim)
        } else {
            let prim_word_base = Self::lane_base(&mut b, group, primitive, 4);
            let ptr = Self::slot_pointer(&mut b, prim_word_base, 0, 4, word);
            let packed = b.load_aligned(word, ptr, 4);
            let cull = b.const_u32(1 << 31);
            let mut live = b.emit_res(OP_U_LESS_THAN, boolean, &[packed, cull]);
            let limit = b.const_u32(self.vertices);
            let mut corner_indices = [0u32; 3];
            for i in 0..self.corners() {
                let shift = b.const_u32(i * 10);
                let idx = b.emit_res(OP_BITFIELD_U_EXTRACT, word, &[packed, shift, width]);
                corner_indices[i as usize] = idx;
                let valid = b.emit_res(OP_U_LESS_THAN, boolean, &[idx, limit]);
                live = b.emit_res(OP_LOGICAL_AND, boolean, &[live, valid]);
            }
            b.selection_merge(done);
            b.branch_cond(live, draw, skip);
            b.label(skip);
            let one = b.const_f32(1.0);
            let two = b.const_f32(2.0);
            let outside = b.const_composite(vec4, &[two, two, two, one]);
            b.store(pos, outside);
            b.branch(done);
            b.label(draw);
            let idx = match self.corners() {
                1 => corner_indices[0],
                2 => {
                    let c1 = b.const_u32(1);
                    let is_one = b.emit_res(OP_I_EQUAL, boolean, &[corner, c1]);
                    b.select(word, is_one, corner_indices[1], corner_indices[0])
                }
                _ => {
                    let c1 = b.const_u32(1);
                    let c2 = b.const_u32(2);
                    let is_one = b.emit_res(OP_I_EQUAL, boolean, &[corner, c1]);
                    let is_two = b.emit_res(OP_I_EQUAL, boolean, &[corner, c2]);
                    let first_two = b.select(word, is_one, corner_indices[1], corner_indices[0]);
                    b.select(word, is_two, corner_indices[2], first_two)
                }
            };
            (idx, primitive)
        };
        let primitive = prim_for_attr;
        // Hoist per-vertex and (lazily) per-primitive base pointers per lane stride.
        let vert_base_16 = Self::lane_base(&mut b, group, idx, 16);
        let mut vert_base_8 = None;
        let mut prim_base_16 = None;
        let mut prim_base_8 = None;
        let read_vec4 = |b: &mut SpirvBuilder, base, info: SlotLayout| {
            let ptr = Self::slot_pointer(b, base, info.offset, 16, vec4);
            b.load_aligned(vec4, ptr, 16)
        };
        let read_uvec2 = |b: &mut SpirvBuilder, base, info: SlotLayout| {
            let ptr = Self::slot_pointer(b, base, info.offset, 8, uvec2);
            b.load_aligned(uvec2, ptr, 8)
        };
        let unpack_compr = |b: &mut SpirvBuilder, packed_u2: u32| {
            let lo_u = b.composite_extract(word, packed_u2, 0);
            let hi_u = b.composite_extract(word, packed_u2, 1);
            let xy = b.glsl(vec2, GLSL_UNPACK_HALF_2X16, &[lo_u]);
            let zw = b.glsl(vec2, GLSL_UNPACK_HALF_2X16, &[hi_u]);
            let x = b.composite_extract(float, xy, 0);
            let y = b.composite_extract(float, xy, 1);
            let z = b.composite_extract(float, zw, 0);
            let w = b.composite_extract(float, zw, 1);
            b.composite_construct(vec4, &[x, y, z, w])
        };
        let unpack_uvec2_f16 = |b: &mut SpirvBuilder, packed_u2: u32| {
            b.add_capability(CAP_STORAGE_INPUT_OUTPUT_16);
            let half = b.ty_f16();
            let pair_ty = b.ty_vec(half, 2);
            let vec4_h = b.ty_vec(half, 4);
            let w0 = b.composite_extract(word, packed_u2, 0);
            let w1 = b.composite_extract(word, packed_u2, 1);
            let p0 = b.bitcast(pair_ty, w0);
            let p1 = b.bitcast(pair_ty, w1);
            let x = b.composite_extract(half, p0, 0);
            let y = b.composite_extract(half, p0, 1);
            let z = b.composite_extract(half, p1, 0);
            let w = b.composite_extract(half, p1, 1);
            b.composite_construct(vec4_h, &[x, y, z, w])
        };
        let position = read_vec4(&mut b, vert_base_16, self.slot_info(12).unwrap());
        b.store(pos, position);
        let distances: Vec<_> = (1..self.vectors())
            .map(|k| read_vec4(&mut b, vert_base_16, self.slot_info(12 + k as u8).unwrap()))
            .collect();
        for (len, first, cap, builtin) in [
            (self.clip, 0, CAP_CLIP_DISTANCE, BUILTIN_CLIP_DISTANCE),
            (
                self.cull,
                self.clip,
                CAP_CULL_DISTANCE,
                BUILTIN_CULL_DISTANCE,
            ),
        ] {
            if len == 0 {
                continue;
            }
            b.add_capability(cap);
            let array = b.ty_array(float, len);
            let out = output(&mut b, array, DEC_BUILTIN, builtin);
            let values: Vec<_> = (first..first + len)
                .map(|n| b.composite_extract(float, distances[n as usize / 4], n % 4))
                .collect();
            let value = b.composite_construct(array, &values);
            b.store(out, value);
        }
        for param in 0..32 {
            if self.params & (1 << param) == 0 {
                continue;
            }
            let info = self.slot_info(32 + param).unwrap();
            let mut vert_val = None;
            let mut prim_val = None;
            let mut vert_halves = None;
            let mut prim_halves = None;
            for place in super::lower::param_places(opts, param).into_iter().filter(|p| p.read) {
                let (ty, stored) = match info.encoding {
                    ParamEncoding::HalfLoF16 | ParamEncoding::HalfHiF16 => {
                        let cached = if place.per_primitive { &mut prim_val } else { &mut vert_val };
                        let val = *cached.get_or_insert_with(|| {
                            let base = if place.per_primitive {
                                *prim_base_8.get_or_insert_with(|| Self::lane_base(&mut b, group, primitive, 8))
                            } else {
                                *vert_base_8.get_or_insert_with(|| Self::lane_base(&mut b, group, idx, 8))
                            };
                            let raw = read_uvec2(&mut b, base, info);
                            unpack_uvec2_f16(&mut b, raw)
                        });
                        let half = b.ty_f16();
                        (b.ty_vec(half, 4), val)
                    }
                    ParamEncoding::ComprF16 | ParamEncoding::Vec4F32 => {
                        let (val, halves) = if place.per_primitive {
                            let v = *prim_val.get_or_insert_with(|| {
                                if info.encoding == ParamEncoding::ComprF16 {
                                    let pbase = *prim_base_8.get_or_insert_with(|| Self::lane_base(&mut b, group, primitive, 8));
                                    let raw = read_uvec2(&mut b, pbase, info);
                                    unpack_compr(&mut b, raw)
                                } else {
                                    let pbase = *prim_base_16.get_or_insert_with(|| Self::lane_base(&mut b, group, primitive, 16));
                                    read_vec4(&mut b, pbase, info)
                                }
                            });
                            (v, &mut prim_halves)
                        } else {
                            let v = *vert_val.get_or_insert_with(|| {
                                if info.encoding == ParamEncoding::ComprF16 {
                                    let vbase = *vert_base_8.get_or_insert_with(|| Self::lane_base(&mut b, group, idx, 8));
                                    let raw = read_uvec2(&mut b, vbase, info);
                                    unpack_compr(&mut b, raw)
                                } else {
                                    read_vec4(&mut b, vert_base_16, info)
                                }
                            });
                            (v, &mut vert_halves)
                        };
                        match place.half {
                            None => (vec4, val),
                            Some(high) => {
                                let (lo, hi) = *halves.get_or_insert_with(|| super::lower::unpack_halves(&mut b, val));
                                let half = b.ty_f16();
                                (b.ty_vec(half, 4), if high { hi } else { lo })
                            }
                        }
                    }
                };
                let out = output(&mut b, ty, DEC_LOCATION, place.location);
                if place.per_primitive {
                    b.decorate(out, DEC_FLAT, &[]);
                }
                b.store(out, stored);
            }
        }
        b.branch(done);
        b.label(done);
        b.ret();
        b.finish(entry)
    }
}

/// Whether `inst` stores to or is atomic on a buffer, an image or plain memory; not scratch, LDS or GDS.
fn writes_memory(inst: &gfx10::Instruction) -> bool {
    let Some(name) = inst.name() else { return false };
    let access = match inst.encoding {
        Encoding::Mubuf => name.strip_prefix("buffer_"),
        Encoding::Mtbuf => name.strip_prefix("tbuffer_"),
        Encoding::Mimg => name.strip_prefix("image_"),
        Encoding::Global => name.strip_prefix("global_"),
        Encoding::Flat => name.strip_prefix("flat_"),
        Encoding::Smem => name.strip_prefix("s_buffer_").or_else(|| name.strip_prefix("s_")),
        _ => None,
    };
    access.is_some_and(|access| access.starts_with("store") || access.starts_with("atomic"))
}

/// Workgroup-shared primitive compaction state emitted around a mesh stream shader body
/// via `SpirvBuilder::finish_called`. Preserves exact original primitive order on both
/// Wave32 and Wave64, handles arbitrary early returns, writes `live_count` at offset 0 of
/// the meshlet header, and grows the draw record's `vertexCount` (`STREAM_BASE - 12`) with
/// `atomicUMax(live_count * corners)`.
#[derive(Clone, Copy)]
pub(super) struct PrimCompact {
    layout: MeshStream,
    lds_prim: u32,
    lds_waves: u32,
    lds_base: u32,
    lanes: u32,
}

impl PrimCompact {
    pub(super) fn new(b: &mut SpirvBuilder, layout: MeshStream, lanes: u32) -> Self {
        let u32_ty = b.ty_u32();
        let prim_arr = b.ty_array(u32_ty, layout.primitives);
        let prim_ptr = b.ty_ptr(SC_WORKGROUP, prim_arr);
        let lds_prim = b.global_var(prim_ptr, SC_WORKGROUP);
        b.add_interface_var(lds_prim);
        let wave_arr = b.ty_array(u32_ty, 32);
        let wave_ptr = b.ty_ptr(SC_WORKGROUP, wave_arr);
        let lds_waves = b.global_var(wave_ptr, SC_WORKGROUP);
        b.add_interface_var(lds_waves);
        let base_ptr = b.ty_ptr(SC_WORKGROUP, u32_ty);
        let lds_base = b.global_var(base_ptr, SC_WORKGROUP);
        b.add_interface_var(lds_base);
        Self { layout, lds_prim, lds_waves, lds_base, lanes }
    }

    pub(super) fn store_prim(self, b: &mut SpirvBuilder, index: u32, value: u32) {
        let u32_ty = b.ty_u32();
        let ptr_ty = b.ty_ptr(SC_WORKGROUP, u32_ty);
        let at = b.access_chain(ptr_ty, self.lds_prim, &[index]);
        b.store(at, value);
    }

    fn wg_barrier(b: &mut SpirvBuilder) {
        let scope = b.const_u32(SCOPE_WORKGROUP);
        let sem = b.const_u32(MEM_SEM_ACQUIRE_RELEASE | MEM_SEM_WORKGROUP_MEMORY);
        b.emit(OP_CONTROL_BARRIER, &[scope, scope, sem]);
    }

    pub(super) fn prologue(self, b: &mut SpirvBuilder, lane: u32) {
        let u32_ty = b.ty_u32();
        let bool_ty = b.ty_bool();
        let zero = b.const_u32(0);
        let culled = b.const_u32(1 << 31);
        // Single-chunk compaction never reads or writes lds_base.
        if self.layout.primitives > self.lanes {
            let is_zero = b.emit_res(OP_I_EQUAL, bool_ty, &[lane, zero]);
            let then_z = b.alloc_id();
            let done_z = b.alloc_id();
            b.selection_merge(done_z);
            b.branch_cond(is_zero, then_z, done_z);
            b.label(then_z);
            b.store(self.lds_base, zero);
            b.branch(done_z);
            b.label(done_z);
        }
        for start in (0..self.layout.primitives).step_by(self.lanes as usize) {
            let p = if start == 0 {
                lane
            } else {
                let off = b.const_u32(start);
                b.emit_res(OP_I_ADD, u32_ty, &[lane, off])
            };
            if start + self.lanes <= self.layout.primitives {
                self.store_prim(b, p, culled);
            } else {
                let lim = b.const_u32(self.layout.primitives);
                let ok = b.emit_res(OP_U_LESS_THAN, bool_ty, &[p, lim]);
                let then_p = b.alloc_id();
                let done_p = b.alloc_id();
                b.selection_merge(done_p);
                b.branch_cond(ok, then_p, done_p);
                b.label(then_p);
                self.store_prim(b, p, culled);
                b.branch(done_p);
                b.label(done_p);
            }
        }
        Self::wg_barrier(b);
    }

    pub(super) fn epilogue(
        self,
        b: &mut SpirvBuilder,
        lane: u32,
        wg_x: u32,
        wave_id: u32,
        sg_lane: u32,
        num_waves: u32,
    ) {
        b.add_capability(CAP_GROUP_NON_UNIFORM);
        b.add_capability(CAP_GROUP_NON_UNIFORM_BALLOT);
        Self::wg_barrier(b);
        let u32_ty = b.ty_u32();
        let u64_ty = b.ty_u64();
        let bool_ty = b.ty_bool();
        let uvec4_ty = b.ty_uvec4();
        let zero = b.const_u32(0);
        let one = b.const_u32(1);
        let cull = b.const_u32(1 << 31);
        let width = b.const_u32(9);
        let v_limit = b.const_u32(self.layout.vertices);
        let p_limit = b.const_u32(self.layout.primitives);
        let scope_sg = b.const_u32(SCOPE_SUBGROUP);
        let wg_ptr_u32 = b.ty_ptr(SC_WORKGROUP, u32_ty);

        let is_sg_zero = b.emit_res(OP_I_EQUAL, bool_ty, &[sg_lane, zero]);
        let is_lane_zero = b.emit_res(OP_I_EQUAL, bool_ty, &[lane, zero]);

        let base_lo = push(b, STREAM_BASE);
        let base_hi = push(b, STREAM_BASE + 1);
        let uvec2_ty = b.ty_uvec2();
        let base_pair = b.composite_construct(uvec2_ty, &[base_lo, base_hi]);
        let base_addr = b.bitcast(u64_ty, base_pair);
        // Reuse base_addr to load the dispatch's first group instead of pushing STREAM_BASE twice.
        let base_block = b.ty_phys_buf_block(u32_ty, 4);
        let base_bptr_ty = b.ty_ptr(SC_PHYSICAL_STORAGE_BUFFER, base_block);
        let base_bptr = b.emit_res(OP_CONVERT_U_TO_PTR, base_bptr_ty, &[base_addr]);
        let base_ptr_ty = b.ty_ptr(SC_PHYSICAL_STORAGE_BUFFER, u32_ty);
        let base_ptr = b.access_chain(base_ptr_ty, base_bptr, &[zero]);
        let base_val = b.load_aligned(u32_ty, base_ptr, 4);
        let group_idx = b.emit_res(OP_I_ADD, u32_ty, &[base_val, wg_x]);
        let group = self.layout.group(b, STREAM_ADDRESS, group_idx);
        let chunks = self.layout.primitives.div_ceil(self.lanes);
        let single_chunk = chunks == 1;

        for chunk in 0..chunks {
            let start = chunk * self.lanes;
            let p = if start == 0 {
                lane
            } else {
                let off = b.const_u32(start);
                b.emit_res(OP_I_ADD, u32_ty, &[lane, off])
            };
            let (packed, is_live) = if start + self.lanes <= self.layout.primitives {
                let at = b.access_chain(wg_ptr_u32, self.lds_prim, &[p]);
                let packed = b.load(u32_ty, at);
                let mut live = b.emit_res(OP_U_LESS_THAN, bool_ty, &[packed, cull]);
                for c in 0..self.layout.corners() {
                    let sh = b.const_u32(c * 10);
                    let idx = b.emit_res(OP_BITFIELD_U_EXTRACT, u32_ty, &[packed, sh, width]);
                    let ok = b.emit_res(OP_U_LESS_THAN, bool_ty, &[idx, v_limit]);
                    live = b.emit_res(OP_LOGICAL_AND, bool_ty, &[live, ok]);
                }
                (packed, live)
            } else {
                let in_range = b.emit_res(OP_U_LESS_THAN, bool_ty, &[p, p_limit]);
                let entry_blk = b.alloc_id();
                let chk_blk = b.alloc_id();
                let merge_blk = b.alloc_id();
                b.branch(entry_blk);
                b.label(entry_blk);
                b.selection_merge(merge_blk);
                b.branch_cond(in_range, chk_blk, merge_blk);
                b.label(chk_blk);
                let at = b.access_chain(wg_ptr_u32, self.lds_prim, &[p]);
                let pk = b.load(u32_ty, at);
                let mut lv = b.emit_res(OP_U_LESS_THAN, bool_ty, &[pk, cull]);
                for c in 0..self.layout.corners() {
                    let sh = b.const_u32(c * 10);
                    let idx = b.emit_res(OP_BITFIELD_U_EXTRACT, u32_ty, &[pk, sh, width]);
                    let ok = b.emit_res(OP_U_LESS_THAN, bool_ty, &[idx, v_limit]);
                    lv = b.emit_res(OP_LOGICAL_AND, bool_ty, &[lv, ok]);
                }
                b.branch(merge_blk);
                b.label(merge_blk);
                let f = b.const_bool(false);
                let pk_phi = b.phi(u32_ty, &[(cull, entry_blk), (pk, chk_blk)]);
                let lv_phi = b.phi(bool_ty, &[(f, entry_blk), (lv, chk_blk)]);
                (pk_phi, lv_phi)
            };

            let ballot = b.emit_res(OP_GROUP_NON_UNIFORM_BALLOT, uvec4_ty, &[scope_sg, is_live]);
            // GroupOperation operand is a literal integer (0 = Reduce, 2 = ExclusiveScan), not an ID.
            let wave_live = b.emit_res(
                OP_GROUP_NON_UNIFORM_BALLOT_BIT_COUNT,
                u32_ty,
                &[scope_sg, GROUP_OPERATION_REDUCE, ballot],
            );
            let lane_in_wave = b.emit_res(
                OP_GROUP_NON_UNIFORM_BALLOT_BIT_COUNT,
                u32_ty,
                &[scope_sg, 2, ballot],
            );

            // Publish per-wave live counts.
            let t_pub = b.alloc_id();
            let m_pub = b.alloc_id();
            b.selection_merge(m_pub);
            b.branch_cond(is_sg_zero, t_pub, m_pub);
            b.label(t_pub);
            let w_at = b.access_chain(wg_ptr_u32, self.lds_waves, &[wave_id]);
            b.store(w_at, wave_live);
            b.branch(m_pub);
            b.label(m_pub);
            Self::wg_barrier(b);

            // Prefix sum over earlier waves (tiny: <= 8 waves on RDNA1) using OpPhi (no local OpVariable in wrapper).
            let pre_hdr = b.alloc_id();
            let l_hdr = b.alloc_id();
            let l_body = b.alloc_id();
            let l_cont = b.alloc_id();
            let l_exit = b.alloc_id();
            b.branch(pre_hdr);
            b.label(pre_hdr);
            b.branch(l_hdr);
            b.label(l_hdr);
            let w_phi = b.alloc_id();
            let s_phi = b.alloc_id();
            let w_next_id = b.alloc_id();
            let s_next_id = b.alloc_id();
            b.emit(OP_PHI, &[u32_ty, w_phi, zero, pre_hdr, w_next_id, l_cont]);
            b.emit(OP_PHI, &[u32_ty, s_phi, zero, pre_hdr, s_next_id, l_cont]);
            let w_more = b.emit_res(OP_U_LESS_THAN, bool_ty, &[w_phi, wave_id]);
            b.loop_merge(l_exit, l_cont);
            b.branch_cond(w_more, l_body, l_exit);
            b.label(l_body);
            let ws_at = b.access_chain(wg_ptr_u32, self.lds_waves, &[w_phi]);
            let ws_val = b.load(u32_ty, ws_at);
            b.emit(OP_I_ADD, &[u32_ty, s_next_id, s_phi, ws_val]);
            b.branch(l_cont);
            b.label(l_cont);
            b.emit(OP_I_ADD, &[u32_ty, w_next_id, w_phi, one]);
            b.branch(l_hdr);
            b.label(l_exit);

            let chunk_base = if single_chunk {
                zero
            } else {
                b.load(u32_ty, self.lds_base)
            };
            let out_base = if single_chunk {
                s_phi
            } else {
                b.emit_res(OP_I_ADD, u32_ty, &[chunk_base, s_phi])
            };
            let out_slot = b.emit_res(OP_I_ADD, u32_ty, &[out_base, lane_in_wave]);

            let t_wr = b.alloc_id();
            let m_wr = b.alloc_id();
            b.selection_merge(m_wr);
            b.branch_cond(is_live, t_wr, m_wr);
            b.label(t_wr);
            let dst_base = MeshStream::lane_base(b, group, out_slot, 4);
            let dst_ptr = MeshStream::slot_pointer(b, dst_base, self.layout.compact_prim_offset(), 4, u32_ty);
            b.store_aligned(dst_ptr, packed, 4);
            if self.layout.needs_orig_prim() {
                let optr = MeshStream::slot_pointer(b, dst_base, self.layout.orig_prim_offset(), 4, u32_ty);
                b.store_aligned(optr, p, 4);
            }
            b.branch(m_wr);
            b.label(m_wr);

            if !single_chunk {
                Self::wg_barrier(b);
                // Accumulate total live primitives from all waves in this chunk using OpPhi.
                let t_acc = b.alloc_id();
                let m_acc = b.alloc_id();
                b.selection_merge(m_acc);
                b.branch_cond(is_lane_zero, t_acc, m_acc);
                b.label(t_acc);
                let ah = b.alloc_id();
                let ab = b.alloc_id();
                let ac = b.alloc_id();
                let ae = b.alloc_id();
                b.branch(ah);
                b.label(ah);
                let aw_phi = b.alloc_id();
                let acc_phi = b.alloc_id();
                let aw_next_id = b.alloc_id();
                let acc_next_id = b.alloc_id();
                b.emit(OP_PHI, &[u32_ty, aw_phi, zero, t_acc, aw_next_id, ac]);
                b.emit(OP_PHI, &[u32_ty, acc_phi, chunk_base, t_acc, acc_next_id, ac]);
                let amore = b.emit_res(OP_U_LESS_THAN, bool_ty, &[aw_phi, num_waves]);
                b.loop_merge(ae, ac);
                b.branch_cond(amore, ab, ae);
                b.label(ab);
                let aw_at = b.access_chain(wg_ptr_u32, self.lds_waves, &[aw_phi]);
                let aw_val = b.load(u32_ty, aw_at);
                b.emit(OP_I_ADD, &[u32_ty, acc_next_id, acc_phi, aw_val]);
                b.branch(ac);
                b.label(ac);
                b.emit(OP_I_ADD, &[u32_ty, aw_next_id, aw_phi, one]);
                b.branch(ah);
                b.label(ae);
                b.store(self.lds_base, acc_phi);
                b.branch(m_acc);
                b.label(m_acc);
                if chunk + 1 < chunks {
                    Self::wg_barrier(b);
                }
            }
        }

        // Lane 0 writes meshlet live_count and updates draw record vertexCount via atomicUMax.
        let t_end = b.alloc_id();
        let m_end = b.alloc_id();
        b.selection_merge(m_end);
        b.branch_cond(is_lane_zero, t_end, m_end);
        b.label(t_end);
        let (total_live, from_blk) = if single_chunk {
            // lds_waves is already visible after the pre-prefix-sum barrier; sum directly without
            // an extra post-write barrier or lds_base round-trip.
            let ah = b.alloc_id();
            let ab = b.alloc_id();
            let ac = b.alloc_id();
            let ae = b.alloc_id();
            b.branch(ah);
            b.label(ah);
            let aw_phi = b.alloc_id();
            let acc_phi = b.alloc_id();
            let aw_next_id = b.alloc_id();
            let acc_next_id = b.alloc_id();
            b.emit(OP_PHI, &[u32_ty, aw_phi, zero, t_end, aw_next_id, ac]);
            b.emit(OP_PHI, &[u32_ty, acc_phi, zero, t_end, acc_next_id, ac]);
            let amore = b.emit_res(OP_U_LESS_THAN, bool_ty, &[aw_phi, num_waves]);
            b.loop_merge(ae, ac);
            b.branch_cond(amore, ab, ae);
            b.label(ab);
            let aw_at = b.access_chain(wg_ptr_u32, self.lds_waves, &[aw_phi]);
            let aw_val = b.load(u32_ty, aw_at);
            b.emit(OP_I_ADD, &[u32_ty, acc_next_id, acc_phi, aw_val]);
            b.branch(ac);
            b.label(ac);
            b.emit(OP_I_ADD, &[u32_ty, aw_next_id, aw_phi, one]);
            b.branch(ah);
            b.label(ae);
            (acc_phi, ae)
        } else {
            (b.load(u32_ty, self.lds_base), t_end)
        };
        let _ = from_blk;
        let live_ptr = MeshStream::slot_pointer(b, group, 0, 4, u32_ty);
        b.store_aligned(live_ptr, total_live, 4);
        let any_live = b.emit_res(OP_I_NOT_EQUAL, bool_ty, &[total_live, zero]);
        let t_max = b.alloc_id();
        let m_max = b.alloc_id();
        b.selection_merge(m_max);
        b.branch_cond(any_live, t_max, m_max);
        b.label(t_max);
        let corners = b.const_u32(self.layout.corners());
        let live_verts = b.emit_res(OP_I_MUL, u32_ty, &[total_live, corners]);
        // STREAM_BASE points to STREAM_RECORD[6] (firstInstance); vertexCount is STREAM_RECORD[3] (-12 bytes).
        let twelve = b.const_u64(12);
        let vc_addr = b.emit_res(OP_I_SUB, u64_ty, &[base_addr, twelve]);
        let vc_block = b.ty_phys_buf_block(u32_ty, 4);
        let vc_bptr_ty = b.ty_ptr(SC_PHYSICAL_STORAGE_BUFFER, vc_block);
        let vc_bptr = b.emit_res(OP_CONVERT_U_TO_PTR, vc_bptr_ty, &[vc_addr]);
        let vc_ptr_ty = b.ty_ptr(SC_PHYSICAL_STORAGE_BUFFER, u32_ty);
        let vc_ptr = b.access_chain(vc_ptr_ty, vc_bptr, &[zero]);
        let scope_dev = b.const_u32(SCOPE_DEVICE);
        let sem_rel = b.const_u32(MEM_SEM_NONE);
        b.emit_res(OP_ATOMIC_U_MAX, u32_ty, &[vc_ptr, scope_dev, sem_rel, live_verts]);
        b.branch(m_max);
        b.label(m_max);
        b.branch(m_end);
        b.label(m_end);
        b.ret();
    }
}

/// The dispatch's first group in the stream, read from the word [`STREAM_BASE`] points at.
pub(super) fn base(b: &mut SpirvBuilder) -> u32 {
    let lo = push(b, STREAM_BASE);
    let hi = push(b, STREAM_BASE + 1);
    let pair = b.ty_uvec2();
    let address = b.composite_construct(pair, &[lo, hi]);
    let long = b.ty_u64();
    let address = b.bitcast(long, address);
    let word = b.ty_u32();
    let block = b.ty_phys_buf_block(word, 4);
    let ptr = b.ty_ptr(SC_PHYSICAL_STORAGE_BUFFER, block);
    let block = b.emit_res(OP_CONVERT_U_TO_PTR, ptr, &[address]);
    let ptr = b.ty_ptr(SC_PHYSICAL_STORAGE_BUFFER, word);
    let zero = b.const_u32(0);
    let at = b.access_chain(ptr, block, &[zero]);
    b.load_aligned(word, at, 4)
}

pub(super) fn push(b: &mut SpirvBuilder, index: u32) -> u32 {
    let word = b.ty_u32();
    let ty = b.ty_ptr(SC_PUSH_CONSTANT, word);
    let pc = b.push_constants_var();
    b.add_interface_var(pc);
    let zero = b.const_u32(0);
    let at = b.const_u32(index);
    let ptr = b.access_chain(ty, pc, &[zero, at]);
    b.load(word, ptr)
}

fn input(b: &mut SpirvBuilder, builtin: u32) -> u32 {
    let word = b.ty_u32();
    let ptr = b.ty_ptr(SC_INPUT, word);
    let var = b.global_var(ptr, SC_INPUT);
    b.decorate(var, DEC_BUILTIN, &[builtin]);
    b.add_interface_var(var);
    b.load(word, var)
}

fn output(b: &mut SpirvBuilder, ty: u32, decoration: u32, value: u32) -> u32 {
    let ptr = b.ty_ptr(SC_OUTPUT, ty);
    let var = b.global_var(ptr, SC_OUTPUT);
    b.decorate(var, decoration, &[value]);
    b.add_interface_var(var);
    var
}

#[cfg(test)]
mod tests {
    use crate::gfx10::{self, Instruction};

    fn one(words: &[u32]) -> Instruction {
        const S_ENDPGM: u32 = 0xbf81_0000;
        let code: Vec<u8> = words.iter().chain(&[S_ENDPGM]).flat_map(|w| w.to_le_bytes()).collect();
        gfx10::decode(&code).unwrap().remove(0)
    }

    /// A program that writes memory must not be batched ahead of the draws before it.
    #[test]
    fn only_stores_and_atomics_outside_the_program_write_memory() {
        let cases: [(&[u32], &str, bool); 12] = [
            (&[0xe070_0000, 0x0002_0004], "buffer_store_dword", true),
            (&[0xe0c8_0000, 0x0002_0004], "buffer_atomic_add", true),
            (&[0xe804_0000, 0x0002_0004], "tbuffer_store_format_x", true),
            (&[0xf020_0f08, 0x0002_0004], "image_store", true),
            (&[0xdc70_8000, 0x037d_0004], "global_store_dword", true),
            (&[0xdc70_0000, 0x0000_0004], "flat_store_dword", true),
            (&[0xf440_0000, 0xfa00_0000], "s_store_dword", true),
            (&[0xdc70_4000, 0x0000_0004], "scratch_store_dword", false),
            (&[0xd834_0000, 0x0000_0302], "ds_write_b32", false),
            (&[0xe030_0000, 0x0002_0004], "buffer_load_dword", false),
            (&[0xf400_0000, 0xfa00_0000], "s_load_dword", false),
            (&[0x7e00_0300], "v_mov_b32", false),
        ];
        for (words, name, want) in cases {
            let inst = one(words);
            assert_eq!(inst.name(), Some(name));
            assert_eq!(super::writes_memory(&inst), want, "{name}");
        }
    }
}
