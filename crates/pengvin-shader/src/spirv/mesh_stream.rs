use crate::gfx10::{self, Encoding, Fields};

use super::builder::Builder;
use super::ops::*;
use super::{MeshTopology, ShaderOptions, ShaderStage, SpirvError};

pub const STREAM_ADDRESS: u32 = 32;
pub const STREAM_FIRST_GROUP: u32 = STREAM_ADDRESS + 2;
/// The address, two words, of the word holding where in the stream the dispatch's first group goes.
pub const STREAM_BASE: u32 = STREAM_ADDRESS + 3;
pub const STREAM_STEP: u32 = STREAM_BASE + 2;
pub const STREAM_RECORD: u32 = 36;
pub const STREAM_INDEXED: u32 = 1 << 15;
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
    reads_images: bool,
    indexed: bool,
}

#[derive(Clone, Copy)]
pub(crate) struct Place {
    group: u32,
    vertices: u32,
    first: u32,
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
        let mut images = false;
        for inst in gfx10::decode(code)? {
            writes |= writes_memory(&inst);
            images |= inst.encoding == Encoding::Mimg;
            if inst.encoding == Encoding::Exp
                && let Fields::Exp { target: t @ 32..=63, compr, .. } = inst.fields(opts.wave64)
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
        // The vertex reader can map one export to several locations, including halves
        // and per-primitive inputs. Use its map and keep the full layout for unknown reads.
        if opts.target.compact_mesh_streams() && opts.pixel_reads.0.is_some() {
            let mut remaining = params;
            while remaining != 0 {
                let param = remaining.trailing_zeros() as u8;
                remaining &= remaining - 1;
                if !super::lower::param_places(opts, param).iter().any(|p| p.read) {
                    params &= !(1 << param);
                }
            }
        }
        let indexed = opts.target.nvk_ir
            && opts.mesh_topology == MeshTopology::Triangles
            && (0..32u8).filter(|&k| params >> k & 1 != 0).all(|k| {
                super::lower::param_places(opts, k).iter().all(|place| !(place.per_primitive && place.read))
            });
        // Compact (separate vertex/primitive lanes, 8 B encodings) is the RDNA1 layout; the
        // indexed NVK layout above keeps its own group format, so the two never combine.
        let compact_layout = opts.target.compact_mesh_streams()
            && !indexed
            && opts.target.gfx == super::HostGfx::Gfx10_1;
        let mut vert_only_params = 0u32;
        let mut prim_only_params = 0u32;
        let mut compr_params = 0u32;
        let mut half_lo_params = 0u32;
        let mut half_hi_params = 0u32;
        if compact_layout {
            let mut remaining = params;
            while remaining != 0 {
                let param = remaining.trailing_zeros() as u8;
                let bit = 1u32 << param;
                remaining &= remaining - 1;
                let places = super::lower::param_places(opts, param);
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
        let lanes = opts.workgroup_size.iter().map(|&n| n.max(1)).product::<u32>();
        // LDS needed for primitive compaction: prims[u32] + waves[32 u32] + base[u32].
        let compact_lds = primitives * 4 + 33 * 4;
        let compact_prims = compact_layout
            && lanes <= 256
            && opts.lds_bytes.saturating_add(compact_lds) <= opts.target.lds_limits.compute;
        Ok(Self {
            topology: opts.mesh_topology,
            primitives,
            vertices: opts.mesh_max_vertices.clamp(1, 256),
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
            reads_images: images,
            indexed,
        })
    }

    pub fn whole(self, code: &[u8], opts: &ShaderOptions) -> Result<Self, SpirvError> {
        let mut opts = opts.clone();
        opts.pixel_reads.0 = None;
        let fresh = Self::new(code, &opts)?;
        Ok(Self {
            params: fresh.params,
            compact_layout: fresh.compact_layout,
            compact_prims: fresh.compact_prims,
            vert_only_params: fresh.vert_only_params,
            prim_only_params: fresh.prim_only_params,
            compr_params: fresh.compr_params,
            half_lo_params: fresh.half_lo_params,
            half_hi_params: fresh.half_hi_params,
            ..self
        })
    }

    pub fn indexed(self) -> bool {
        self.indexed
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

    pub fn record_vertices(self) -> u32 {
        self.draw_vertices() | if self.indexed { STREAM_INDEXED } else { 0 }
    }

    pub(crate) fn lanes(self) -> u32 {
        self.vertices.max(self.primitives)
    }

    fn vert_lanes(self) -> u32 {
        if self.compact_layout {
            self.vertices
        } else {
            self.lanes()
        }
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

    fn vectors(self) -> u32 {
        1 + (self.clip + self.cull).div_ceil(4)
    }

    fn array(self, words: u32) -> u32 {
        self.primitives.next_multiple_of(4) * 4 + words * self.lanes() * 4
    }

    fn words(self, before: u32) -> u32 {
        4 * (self.vectors() + (self.params & before).count_ones())
    }

    pub(crate) fn channels(self, param: u8) -> u8 {
        if self.params >> param & 1 != 0 { 15 } else { 0 }
    }

    fn vertex_bytes(self) -> u32 {
        4 * self.words(u32::MAX)
    }

    pub(super) fn slot_info(self, target: u8) -> Option<SlotLayout> {
        if self.indexed {
            // The indexed layout addresses slots by word through `slot()` in `pointer`;
            // report the same lane counts and full-vec4 encoding the writer stores with.
            let lanes = if target == 20 { self.primitives } else { self.lanes() };
            let bytes_per_lane = if target == 20 { 4 } else { 16 };
            let offset = match target {
                20 => 0,
                _ => self.array(self.slot(target)?),
            };
            return Some(SlotLayout { offset, bytes_per_lane, lanes, encoding: ParamEncoding::Vec4F32 });
        }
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
        if self.indexed {
            return 4 * self.draw_vertices() + (self.lanes() + 1) * self.vertex_bytes();
        }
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

    pub(crate) fn advance(b: &mut Builder, base: u32, element: u32, step: u32) -> u32 {
        let word = b.ty_u32();
        let long = b.ty_u64();
        let stride = b.const_u32(step);
        let bytes = b.emit_res(OP_I_MUL, word, &[element, stride]);
        let offset = b.emit_res(OP_U_CONVERT, long, &[bytes]);
        b.emit_res(OP_I_ADD, long, &[base, offset])
    }

    pub(super) fn group(self, b: &mut Builder, pc: u32, group: u32) -> u32 {
        let base = Self::start(b, pc);
        // Widen before multiplying so `group * group_bytes` never wraps at 4 GiB.
        let long = b.ty_u64();
        let group = b.emit_res(OP_U_CONVERT, long, &[group]);
        let bytes = b.const_u64(u64::from(self.group_bytes()));
        let offset = b.emit_res(OP_I_MUL, long, &[group, bytes]);
        b.emit_res(OP_I_ADD, long, &[base, offset])
    }

    fn lane_base(b: &mut Builder, group: u32, lane: u32, stride: u32) -> u32 {
        let word = b.ty_u32();
        let long = b.ty_u64();
        let stride = b.const_u32(stride);
        let offset = b.emit_res(OP_I_MUL, word, &[lane, stride]);
        let offset = b.emit_res(OP_U_CONVERT, long, &[offset]);
        b.emit_res(OP_I_ADD, long, &[group, offset])
    }

    fn slot_pointer(b: &mut Builder, lane_base: u32, start: u32, size: u32, ty: u32) -> u32 {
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

    pub(crate) fn slot(self, target: u8) -> Option<u32> {
        match target {
            12..=14 if u32::from(target - 12) < self.vectors() => Some(4 * u32::from(target - 12)),
            32..=63 => {
                let bit = 1 << (target - 32);
                (self.params & bit != 0)
                    .then(|| self.words(bit - 1))
            }
            _ => None,
        }
    }

    /// Whether the program writes memory besides its stream: its dispatches keep their place among the draws.
    pub fn writes_memory(self) -> bool {
        self.writes_memory
    }

    pub fn reads_images(self) -> bool {
        self.reads_images
    }

    fn start(b: &mut Builder, pc: u32) -> u32 {
        let lo = push(b, pc);
        let hi = push(b, pc + 1);
        let pair = b.ty_uvec2();
        let address = b.composite_construct(pair, &[lo, hi]);
        let long = b.ty_u64();
        b.bitcast(long, address)
    }

    pub(crate) fn open(self, b: &mut Builder, group: u32) -> Place {
        let word = b.ty_u32();
        let base = record(b, STREAM_RECORD - 4);
        let stream = Self::start(b, STREAM_ADDRESS);
        if !self.indexed {
            let start = Self::advance(b, stream, base, self.group_bytes());
            let group = Self::advance(b, start, group, self.group_bytes());
            return Place { group, vertices: group, first: 0 };
        }
        let groups = record(b, 0);
        let bytes = b.const_u32(self.group_bytes());
        let start = b.emit_res(OP_I_MUL, word, &[base, bytes]);
        let listed = b.const_u32(4 * self.draw_vertices());
        let lists = b.emit_res(OP_I_MUL, word, &[groups, listed]);
        let end = b.emit_res(OP_I_ADD, word, &[start, lists]);
        let round = b.const_u32(self.vertex_bytes() - 1);
        let end = b.emit_res(OP_I_ADD, word, &[end, round]);
        let size = b.const_u32(self.vertex_bytes());
        let ahead = b.emit_res(OP_U_DIV, word, &[end, size]);
        let lanes = b.const_u32(self.lanes());
        let own = b.emit_res(OP_I_MUL, word, &[group, lanes]);
        let first = b.emit_res(OP_I_ADD, word, &[ahead, own]);
        let list = b.emit_res(OP_I_MUL, word, &[group, listed]);
        let list = b.emit_res(OP_I_ADD, word, &[start, list]);
        let group = Self::advance(b, stream, list, 1);
        let vertices = Self::advance(b, stream, first, self.vertex_bytes());
        Place { group, vertices, first }
    }

    fn at(b: &mut Builder, base: u32, element: u32, stride: u32, start: u32, ty: u32, align: u32) -> u32 {
        let word = b.ty_u32();
        let long = b.ty_u64();
        let stride = b.const_u32(stride);
        let offset = b.emit_res(OP_I_MUL, word, &[element, stride]);
        let start = b.const_u32(start);
        let offset = b.emit_res(OP_I_ADD, word, &[offset, start]);
        let offset = b.emit_res(OP_U_CONVERT, long, &[offset]);
        let address = b.emit_res(OP_I_ADD, long, &[base, offset]);
        let block = b.ty_phys_buf_block(ty, align);
        let ptr = b.ty_ptr(SC_PHYSICAL_STORAGE_BUFFER, block);
        let block = b.emit_res(OP_CONVERT_U_TO_PTR, ptr, &[address]);
        let ptr = b.ty_ptr(SC_PHYSICAL_STORAGE_BUFFER, ty);
        let zero = b.const_u32(0);
        b.access_chain(ptr, block, &[zero])
    }

    pub(crate) fn pointer(self, b: &mut Builder, place: Place, lane: u32, target: u8) -> Option<u32> {
        if self.indexed {
            let slot = self.slot(target)?;
            let four = b.ty_vec4_f32();
            return Some(Self::at(b, place.vertices, lane, self.vertex_bytes(), 4 * slot, four, 16));
        }
        let info = self.slot_info(target)?;
        let ty = if target == 20 {
            b.ty_u32()
        } else if info.bytes_per_lane == 8 {
            b.ty_uvec2()
        } else {
            b.ty_vec4_f32()
        };
        let base = Self::lane_base(b, place.group, lane, info.bytes_per_lane);
        Some(Self::slot_pointer(b, base, info.offset, info.bytes_per_lane, ty))
    }

    pub(crate) fn store_primitive(self, b: &mut Builder, place: Place, lane: u32, corners: &[u32], alive: u32) {
        let word = b.ty_u32();
        if self.indexed {
            let last = b.const_u32(self.vertices - 1);
            for (k, &corner) in corners.iter().enumerate() {
                let corner = b.glsl(word, GLSL_U_MIN, &[corner, last]);
                let vertex = b.emit_res(OP_I_ADD, word, &[place.first, corner]);
                let vertex = b.select(word, alive, vertex, place.first);
                let to = Self::at(b, place.group, lane, 12, 4 * k as u32, word, 4);
                b.store_aligned(to, vertex, 4);
            }
            return;
        }
        let mut packed = corners[0];
        for (k, &corner) in corners[1..].iter().enumerate() {
            let at = b.const_u32(10 * (k as u32 + 1));
            let moved = b.emit_res(OP_SHIFT_LEFT_LOGICAL, word, &[corner, at]);
            packed = b.emit_res(OP_BITWISE_OR, word, &[packed, moved]);
        }
        let gone = b.const_u32(1 << 31);
        let packed = b.select(word, alive, packed, gone);
        let to = Self::at(b, place.group, lane, 4, self.compact_prim_offset(), word, 4);
        b.store_aligned(to, packed, 4);
    }

    pub(crate) fn store_packed(self, b: &mut Builder, place: Place, lane: u32, packed: u32) {
        let word = b.ty_u32();
        if !self.indexed {
            let to = Self::at(b, place.group, lane, 4, self.compact_prim_offset(), word, 4);
            b.store_aligned(to, packed, 4);
            return;
        }
        let nine = b.const_u32(9);
        let corners = [0, 10, 20].map(|at| {
            let at = b.const_u32(at);
            b.emit_res(OP_BITFIELD_U_EXTRACT, word, &[packed, at, nine])
        });
        let boolean = b.ty_bool();
        let gone = b.const_u32(1 << 31);
        let alive = b.emit_res(OP_U_LESS_THAN, boolean, &[packed, gone]);
        self.store_primitive(b, place, lane, &corners, alive);
    }

    pub fn vertex(self, opts: &ShaderOptions) -> Vec<u32> {
        let mut b = Builder::new(EXEC_MODEL_VERTEX, "main");
        let entry = b.alloc_id();
        b.enter_entry_block(entry);
        let word = b.ty_u32();
        let uvec2 = b.ty_uvec2();
        let boolean = b.ty_bool();
        let float = b.ty_f32();
        let vec2 = b.ty_vec2_f32();
        let vec4 = b.ty_vec4_f32();
        let vertex = input(&mut b, BUILTIN_VERTEX_INDEX);
        let stream = Self::start(&mut b, 0);
        if self.indexed {
            let pos = output(&mut b, vec4, DEC_BUILTIN, BUILTIN_POSITION);
            let place = Place { group: stream, vertices: stream, first: 0 };
            self.pass_on(&mut b, opts, place, vertex, vertex, pos);
            b.ret();
            return b.finish(entry);
        }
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
        let read_vec4 = |b: &mut Builder, base, info: SlotLayout| {
            let ptr = Self::slot_pointer(b, base, info.offset, 16, vec4);
            b.load_aligned(vec4, ptr, 16)
        };
        let read_uvec2 = |b: &mut Builder, base, info: SlotLayout| {
            let ptr = Self::slot_pointer(b, base, info.offset, 8, uvec2);
            b.load_aligned(uvec2, ptr, 8)
        };
        let unpack_compr = |b: &mut Builder, packed_u2: u32| {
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
        let unpack_uvec2_f16 = |b: &mut Builder, packed_u2: u32| {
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
                                let narrow = opts.target.storage_input_output16;
                                let (lo, hi) = *halves.get_or_insert_with(|| super::lower::unpack_halves(&mut b, val, narrow));
                                let ty = if narrow {
                                    let half = b.ty_f16();
                                    b.ty_vec(half, 4)
                                } else {
                                    vec4
                                };
                                (ty, if high { hi } else { lo })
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

    fn pass_on(self, b: &mut Builder, opts: &ShaderOptions, place: Place, idx: u32, primitive: u32, pos: u32) {
        let vec4 = b.ty_vec4_f32();
        let read = |b: &mut Builder, lane, target| {
            let ptr = self.pointer(b, place, lane, target).unwrap();
            b.load_aligned(vec4, ptr, 16)
        };
        let position = read(b, idx, 12);
        b.store(pos, position);
        let distances: Vec<_> = (1..self.vectors())
            .map(|k| read(b, idx, 12 + k as u8))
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
            let float = b.ty_f32();
            let array = b.ty_array(float, len);
            let out = output(b, array, DEC_BUILTIN, builtin);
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
            let mut value = None;
            let mut halves = None;
            for place in super::lower::param_places(opts, param).into_iter().filter(|p| p.read) {
                let lane = if place.per_primitive { primitive } else { idx };
                let val = *value.get_or_insert_with(|| read(b, lane, 32 + param));
                let (ty, stored) = match place.half {
                    None => (vec4, val),
                    Some(high) => {
                        let narrow = opts.target.storage_input_output16;
                        let (lo, hi) = *halves.get_or_insert_with(|| super::lower::unpack_halves(b, val, narrow));
                        let ty = if narrow {
                            let half = b.ty_f16();
                            b.ty_vec(half, 4)
                        } else {
                            vec4
                        };
                        (ty, if high { hi } else { lo })
                    }
                };
                let out = output(b, ty, DEC_LOCATION, place.location);
                if place.per_primitive {
                    b.decorate(out, DEC_FLAT, &[]);
                }
                b.store(out, stored);
            }
        }
    }
}

/// Workgroup-shared primitive compaction state emitted around a mesh stream shader body
/// via the builder's wrapper (`build` with before/after bodies). Preserves exact original primitive order on both
/// Wave32 and Wave64, handles arbitrary early returns, writes `live_count` at offset 0 of
/// the meshlet header, and grows the draw record's `vertexCount` (record word 3) with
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
    pub(super) fn new(b: &mut Builder, layout: MeshStream, lanes: u32) -> Self {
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

    pub(super) fn store_prim(self, b: &mut Builder, index: u32, value: u32) {
        let u32_ty = b.ty_u32();
        let ptr_ty = b.ty_ptr(SC_WORKGROUP, u32_ty);
        let at = b.access_chain(ptr_ty, self.lds_prim, &[index]);
        b.store(at, value);
    }

    fn wg_barrier(b: &mut Builder) {
        let scope = b.const_u32(SCOPE_WORKGROUP);
        let sem = b.const_u32(MEM_SEM_ACQUIRE_RELEASE | MEM_SEM_WORKGROUP_MEMORY);
        b.emit(OP_CONTROL_BARRIER, &[scope, scope, sem]);
    }

    pub(super) fn prologue(self, b: &mut Builder, lane: u32) {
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
        b: &mut Builder,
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

        // `record` at the last word (STREAM_RECORD - 4) is the dispatch's first group, the
        // word STREAM_BASE addresses in the current 36-byte stream record.
        let base_val = record(b, STREAM_RECORD - 4);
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
            b.define(OP_PHI, u32_ty, w_phi, &[zero, pre_hdr, w_next_id, l_cont]);
            b.define(OP_PHI, u32_ty, s_phi, &[zero, pre_hdr, s_next_id, l_cont]);
            let w_more = b.emit_res(OP_U_LESS_THAN, bool_ty, &[w_phi, wave_id]);
            b.loop_merge(l_exit, l_cont);
            b.branch_cond(w_more, l_body, l_exit);
            b.label(l_body);
            let ws_at = b.access_chain(wg_ptr_u32, self.lds_waves, &[w_phi]);
            let ws_val = b.load(u32_ty, ws_at);
            b.define(OP_I_ADD, u32_ty, s_next_id, &[s_phi, ws_val]);
            b.branch(l_cont);
            b.label(l_cont);
            b.define(OP_I_ADD, u32_ty, w_next_id, &[w_phi, one]);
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
                b.define(OP_PHI, u32_ty, aw_phi, &[zero, t_acc, aw_next_id, ac]);
                b.define(OP_PHI, u32_ty, acc_phi, &[chunk_base, t_acc, acc_next_id, ac]);
                let amore = b.emit_res(OP_U_LESS_THAN, bool_ty, &[aw_phi, num_waves]);
                b.loop_merge(ae, ac);
                b.branch_cond(amore, ab, ae);
                b.label(ab);
                let aw_at = b.access_chain(wg_ptr_u32, self.lds_waves, &[aw_phi]);
                let aw_val = b.load(u32_ty, aw_at);
                b.define(OP_I_ADD, u32_ty, acc_next_id, &[acc_phi, aw_val]);
                b.branch(ac);
                b.label(ac);
                b.define(OP_I_ADD, u32_ty, aw_next_id, &[aw_phi, one]);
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
            b.define(OP_PHI, u32_ty, aw_phi, &[zero, t_end, aw_next_id, ac]);
            b.define(OP_PHI, u32_ty, acc_phi, &[zero, t_end, acc_next_id, ac]);
            let amore = b.emit_res(OP_U_LESS_THAN, bool_ty, &[aw_phi, num_waves]);
            b.loop_merge(ae, ac);
            b.branch_cond(amore, ab, ae);
            b.label(ab);
            let aw_at = b.access_chain(wg_ptr_u32, self.lds_waves, &[aw_phi]);
            let aw_val = b.load(u32_ty, aw_at);
            b.define(OP_I_ADD, u32_ty, acc_next_id, &[acc_phi, aw_val]);
            b.branch(ac);
            b.label(ac);
            b.define(OP_I_ADD, u32_ty, aw_next_id, &[aw_phi, one]);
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
        // vertexCount is record word 3 (byte offset 12); STREAM_BASE addresses record word 8.
        let vc_addr = record_addr(b, 12);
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

/// Whether `inst` stores to or is atomic on a buffer, an image or plain memory; not scratch, LDS or GDS.
pub(crate) fn writes_memory(inst: &gfx10::Instruction) -> bool {
    use crate::gfx10::effects::{self, Spaces};
    let Some(name) = inst.name() else { return false };
    effects::memory(inst, &inst.fields(false), name).write.has(Spaces::GLOBAL.or(Spaces::SCALAR))
}

fn record_addr(b: &mut Builder, at: u32) -> u32 {
    let last = MeshStream::start(b, STREAM_BASE);
    let long = b.ty_u64();
    let back = b.const_u64(u64::from(STREAM_RECORD - 4 - at));
    b.emit_res(OP_I_SUB, long, &[last, back])
}

fn record(b: &mut Builder, at: u32) -> u32 {
    let last = MeshStream::start(b, STREAM_BASE);
    let long = b.ty_u64();
    let back = b.const_u64(u64::from(STREAM_RECORD - 4 - at));
    let address = b.emit_res(OP_I_SUB, long, &[last, back]);
    let word = b.ty_u32();
    let block = b.ty_phys_buf_block(word, 4);
    let ptr = b.ty_ptr(SC_PHYSICAL_STORAGE_BUFFER, block);
    let block = b.emit_res(OP_CONVERT_U_TO_PTR, ptr, &[address]);
    let ptr = b.ty_ptr(SC_PHYSICAL_STORAGE_BUFFER, word);
    let zero = b.const_u32(0);
    let at = b.access_chain(ptr, block, &[zero]);
    b.load_aligned(word, at, 4)
}

pub(crate) fn push(b: &mut Builder, index: u32) -> u32 {
    let word = b.ty_u32();
    let ty = b.ty_ptr(SC_PUSH_CONSTANT, word);
    let pc = b.push_constants_var();
    b.add_interface_var(pc);
    let zero = b.const_u32(0);
    let at = b.const_u32(index);
    let ptr = b.access_chain(ty, pc, &[zero, at]);
    b.load(word, ptr)
}

fn input(b: &mut Builder, builtin: u32) -> u32 {
    let word = b.ty_u32();
    let ptr = b.ty_ptr(SC_INPUT, word);
    let var = b.global_var(ptr, SC_INPUT);
    b.decorate(var, DEC_BUILTIN, &[builtin]);
    b.add_interface_var(var);
    b.load(word, var)
}

fn output(b: &mut Builder, ty: u32, decoration: u32, value: u32) -> u32 {
    let ptr = b.ty_ptr(SC_OUTPUT, ty);
    let var = b.global_var(ptr, SC_OUTPUT);
    b.decorate(var, decoration, &[value]);
    b.add_interface_var(var);
    var
}
