use std::sync::Arc;

use super::boxes::{self, Run};
use super::deferred::{self, DrawCall};
use super::materials::Material;
use super::plan::SHOWN;
use crate::d3d12x::frame::memory::Uses;
use crate::d3d12x::frame::pass::{CARD, Kind};
use crate::d3d12x::objects::StageObject;
use super::{AllocatorPool, CommandList, allocator, list};
use crate::d3d12x::backend::{
    self, VK_PIPELINE_STAGE_2_ALL_COMMANDS_BIT,
    VkCommandBuffer, VkDeviceAddressRange, VkQueryPool,
    VkStridedDeviceAddressRange,
};
use crate::d3d12x::barriers;
use crate::d3d12x::kernels::{self, Kernel};
use crate::d3d12x::marks::InternalSite;
use crate::object::This;
use crate::um::to_gpu_va;
use crate::vk::ffi::{VK_ACCESS_2_INDEX_READ_BIT, VkShaderEXT, VkUmWaitTagRADV};
use crate::vk::ffi::pass::{Stale, Units};
use crate::vk::trail::Pen;
use crate::{query, resource};

const STAGE_MESH_SHADER: u64 = 0x0010_0000;
const _: () = assert!(pengvin_shader::spirv::MESH_ROW_COUNT == 7);
const OCCLUSION_SLOTS: u32 = 1024;
const STATISTICS_SLOTS: u32 = 64;
const CLOCK_POOL_SLOTS: u32 = 16;
const MAX_FREE_CLOCK_POOLS: usize = 32;
const GRAPHICS_STATISTICS: u32 = 0x7ff;
const COMPUTE_STATISTICS: u32 = 0x400;
const COMPUTE_FIELD: u64 = 10;

const QUERY_OCCLUSION: u32 = 0;
const QUERY_BINARY_OCCLUSION: u32 = 1;
const QUERY_PIPELINE_STATISTICS: u32 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Counter {
    Occlusion,
    GraphicsStatistics,
    ComputeStatistics,
}

impl Counter {
    fn width(self) -> u64 {
        match self {
            Counter::GraphicsStatistics => query::STATISTICS_FIELDS,
            _ => 1,
        }
    }
}

pub(super) struct QuerySlab {
    counter: Counter,
    pool: VkQueryPool,
    size: u32,
    next: u32,
}

pub(super) type Slot = (VkQueryPool, u32);

struct Active {
    heap: usize,
    index: u32,
    binary: bool,
    segments: Vec<Slot>,
    boxes: Vec<Run>,
}

struct Ended {
    destination: u64,
    counter: Counter,
    binary: bool,
    segments: Vec<Slot>,
    boxes: Vec<Run>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PendingClock {
    pool: VkQueryPool,
    slot: u32,
    address: u64,
}

#[derive(Default)]
pub(super) struct Queries {
    occlusion: Vec<Active>,
    statistics: Vec<Active>,
    occlusion_open: Option<Slot>,
    statistics_open: Option<Slot>,
    ended: Vec<Ended>,
    clock_pool: Option<Slot>,
    pending_clocks: Vec<PendingClock>,
    told: Vec<u64>,
}

impl Queries {
    pub(super) fn reset_clock_pool(&mut self) {
        self.clock_pool = None;
        self.pending_clocks.clear();
        self.told.clear();
    }

    pub(super) fn has_pending_clocks(&self) -> bool {
        !self.pending_clocks.is_empty()
    }

    #[inline]
    pub(super) fn occluding(&self) -> bool {
        !self.occlusion.is_empty()
    }

    pub(super) fn holds_boxes(&self) -> bool {
        self.occlusion.iter().any(|q| !q.boxes.is_empty())
    }

    pub(super) fn count_in(&mut self, at: u64) {
        for q in &mut self.occlusion {
            boxes::join(&mut q.boxes, at);
        }
    }
}

#[derive(Default)]
pub(super) struct Predicate {
    value: u64,
    open: bool,
}

impl Predicate {
    pub(super) fn new(value: u64) -> Self {
        Self { value, open: false }
    }
}

#[cfg_attr(feature = "frame-work", derive(Clone, Debug, serde::Serialize, serde::Deserialize))]
pub(super) struct Recorded {
    kernel: Kernel,
    #[cfg_attr(feature = "frame-work", serde(serialize_with = "serialize_args", deserialize_with = "deserialize_args"))]
    args: [u8; kernels::RECORD_ROW as usize],
    max: u32,
}

#[cfg(feature = "frame-work")]
fn serialize_args<S: serde::Serializer>(args: &[u8; 48], serializer: S) -> Result<S::Ok, S::Error> {
    use serde::Serialize;
    args.as_chunks::<16>().0.serialize(serializer)
}

#[cfg(feature = "frame-work")]
fn deserialize_args<'de, D: serde::Deserializer<'de>>(d: D) -> Result<[u8; 48], D::Error> {
    use serde::Deserialize;
    let parts = <[[u8; 16]; 3]>::deserialize(d)?;
    Ok(parts.as_flattened().try_into().unwrap())
}

fn table_mode<T>(run: &[Recorded], grids: bool, gfx10_3: bool, bind: impl FnOnce() -> Option<T>) -> (Option<T>, bool) {
    let width = if matches!(run[0].kernel, Kernel::MeshRecords) { 16 } else { 1 };
    let compact = run.iter().all(|r| r.max <= width);
    let parallel = if grids && compact && gfx10_3 && run.iter().any(|r| r.mesh_args().grid_rows != 0) {
        bind()
    } else { None };
    let packed = parallel.is_some() || run.len() > 1 && compact;
    (parallel, packed)
}

fn pack_table(run: &[Recorded], table: &mut [u8]) {
    for (slot, record) in table.chunks_exact_mut(kernels::RECORD_ROW as usize).zip(run) {
        slot.copy_from_slice(&record.args);
    }
}

#[cfg(feature = "frame-work")]
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(super) struct Table {
    run: Box<[Recorded]>,
    gfx10_3: bool,
    grids: bool,
    parallel: bool,
    packed: bool,
}

#[cfg(feature = "frame-work")]
impl Table {
    pub(super) fn rows(&self) -> usize { self.run.len() }

    pub(super) fn expected(&self) -> (bool, bool) { (self.parallel, self.packed) }

    pub(super) fn replay(&self, output: &mut [u8]) -> (bool, bool) {
        let (parallel, packed) = table_mode(&self.run, self.grids, self.gfx10_3, || self.parallel.then_some(()));
        let bytes = &mut output[..self.run.len() * kernels::RECORD_ROW as usize];
        pack_table(&self.run, bytes);
        std::hint::black_box(bytes);
        (parallel.is_some(), packed)
    }
}

pub(super) struct MeshGrid {
    first: usize,
    pairs: u64,
    out: u64,
}

impl Streams {
    fn record(&self, row: u32) -> u64 {
        self.records + kernels::STREAM_RECORD * u64::from(row)
    }

    fn stepped(&self) -> bool {
        self.draws.iter().any(|draw| draw.steps.is_some())
    }

    fn write_table(&mut self) {
        // Keep `region_args` in original row order: slot `i` is coupled to
        // job/row `i` downstream (`QueuedRegions::enqueue(i, ..)` reads
        // `jobs.job[i]` built in row order by `generate`, and the steps
        // record is `steps + STEP_RECORD * i` vs `encode`'s
        // `steps + STEP_RECORD * row`). THEIRS sorted by `group_bytes` as a
        // packing heuristic in its `place`, where each row's explicit
        // destination VA made the slot order free; OURS has no such freedom.
        debug_assert_eq!(self.region_args.len() as u32, self.rows);
        for (slot, args) in self.region_args.iter().enumerate() {
            // SAFETY: `self.table` holds at least `self.rows` contiguous `RegionArgs` slots.
            unsafe { (self.table as *mut kernels::RegionArgs).add(slot).write_unaligned(*args) };
        }
    }

    fn place(&mut self, cmd: VkCommandBuffer, vk: &backend::VkBackend) {
        self.write_table();
        let [low, high] = super::halves(to_gpu_va(self.table));
        let [steps, above] = super::halves(if self.stepped() { self.steps } else { 0 });
        let push = [low, high, self.rows, self.size, steps, above];
        run_kernel(vk, cmd, Kernel::MeshRegions, bytes_of(&push), InternalSite::BatchRecords, 1);
    }

    fn generate(&self, list: &mut CommandList, cmd: VkCommandBuffer, vk: &'static backend::VkBackend) -> bool {
        if self.rows < 4 || self.draws.iter().any(|d| d.indirect.is_none() || d.steps.is_some()) {
            return false;
        }
        let mut jobs = std::mem::take(&mut list.materials);
        debug_assert!(jobs.is_empty());
        for draw in &self.draws {
            let shader = draw.indirect.as_ref().unwrap();
            for row in draw.rows.clone() {
                jobs.push(Material::stream(shader, self.record(row), &draw.words));
            }
        }
        vk.descriptors.bind(cmd, backend::VK_PIPELINE_BIND_POINT_COMPUTE, vk.pipeline_layout);
        let done = list.generate_materials(vk, cmd, &jobs, Some((self.table, self.size)));
        jobs.clear();
        list.materials = jobs;
        done
    }

    fn publish(cmd: VkCommandBuffer, has_compact: bool) {
        let (mut dst_stage, mut dst_access) = Self::post_barrier_masks(has_compact);
        dst_stage |= backend::VK_PIPELINE_STAGE_2_INDEX_INPUT_BIT;
        dst_access |= VK_ACCESS_2_INDEX_READ_BIT;
        barriers::emit(
            cmd,
            backend::VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT,
            backend::VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT,
            dst_stage,
            dst_access,
        );
    }

    fn run_individual(&mut self, cmd: VkCommandBuffer, vk: &backend::VkBackend) {
        if !self.stepped() {
            return self.run_step(cmd, vk, |draw| Some((draw.shader, false)));
        }
        self.run_step(cmd, vk, |draw| draw.steps.map(|[first, _]| (first, false)));
        between_steps(cmd);
        self.run_step(cmd, vk, |draw| draw.steps.map(|[_, second]| (second, true)));
        self.run_step(cmd, vk, |draw| draw.steps.is_none().then_some((draw.shader, false)));
        between_steps(cmd);
        self.run_step(cmd, vk, |draw| draw.steps.is_some().then_some((draw.shader, false)));
    }

    fn run_step(&mut self, cmd: VkCommandBuffer, vk: &backend::VkBackend, pick: impl Fn(&StreamDraw) -> Option<(VkShaderEXT, bool)>) {
        let push = |first: u32, words: &[u32]| super::push_words(vk, cmd, 4 * first, words);
        let binds = self.encode(
            backend::shader_target().nvk_ir || vk.rdna1() && crate::settings::settings().rdna1_stream_pushes,
            to_gpu_va,
            pick,
            |draw, shader| {
                crate::d3d12x::pass_time::meshes(cmd, draw.program);
                vk.cmd_bind_shaders(cmd, &[backend::VK_SHADER_STAGE_COMPUTE_BIT], &[shader]);
            },
            push,
            |va, direct| {
                let call = if direct != 0 {
                    DrawCall::Dispatch([direct, 1, 1])
                } else {
                    DrawCall::DispatchIndirect { va, stride: 12, count: 1 }
                };
                deferred::emit(vk, cmd, call, None, None);
            },
        );
        STREAM_STATS.binds.fetch_add(binds.actual, std::sync::atomic::Ordering::Relaxed);
        STREAM_STATS.binds_saved.fetch_add(binds.saved, std::sync::atomic::Ordering::Relaxed);
    }


    fn post_barrier_masks(has_compact: bool) -> (u64, u64) {
        if has_compact {
            (
                backend::VK_PIPELINE_STAGE_2_DRAW_INDIRECT_BIT
                    | backend::VK_PIPELINE_STAGE_2_VERTEX_SHADER_BIT,
                backend::VK_ACCESS_2_INDIRECT_COMMAND_READ_BIT
                    | backend::VK_ACCESS_2_SHADER_STORAGE_READ_BIT,
            )
        } else {
            (
                backend::VK_PIPELINE_STAGE_2_VERTEX_SHADER_BIT,
                backend::VK_ACCESS_2_SHADER_STORAGE_READ_BIT,
            )
        }
    }

    fn place_dst_access(storage: u64, has_compact: bool) -> u64 {
        backend::VK_ACCESS_2_INDIRECT_COMMAND_READ_BIT
            | if storage != 0 { backend::VK_ACCESS_2_SHADER_STORAGE_READ_BIT } else { 0 }
            | if has_compact { backend::VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT } else { 0 }
    }

    // All dispatches here use the same pipeline layout. Start with a full push on
    // every batch, including when a command buffer or a draw allocation is reused.
    // Batched draws are side-effect-free and write disjoint stream regions, so sorting
    // by shader handle cuts redundant shader binds and shrinks push-constant diffs.
    fn encode(
        &mut self,
        compact: bool,
        to_gpu_va: impl Fn(u64) -> u64,
        pick: impl Fn(&StreamDraw) -> Option<(VkShaderEXT, bool)>,
        mut bind: impl FnMut(&StreamDraw, VkShaderEXT),
        mut push: impl FnMut(u32, &[u32]),
        mut dispatch: impl FnMut(u64, u32),
    ) -> StreamBinds {
        use pengvin_shader::spirv::STREAM_BASE;
        let mut unsorted_binds = 0u64;
        let mut prev_unsorted = None;
        for d in &self.draws {
            if prev_unsorted.replace(d.shader) != Some(d.shader) {
                unsorted_binds += 1;
            }
        }
        if self.draws.len() > 1 {
            // Co-sort by (shader, push words) to minimize shader binds and push-constant diffs.
            self.draws.sort_unstable_by(|a, b| a.shader.cmp(&b.shader).then_with(|| a.words.cmp(&b.words)));
        }
        let direct_only = self.direct_only;
        let mut actual_binds = 0u64;
        let mut bound = None;
        let mut previous = None;
        for draw in &mut self.draws {
            let Some((shader, counted)) = pick(draw) else { continue };
            if bound.replace(shader) != Some(shader) {
                bind(draw, shader);
                actual_binds += 1;
            }
            if !compact {
                push(0, &draw.words);
            }
            let direct = if direct_only { draw.direct_groups } else { 0 };
            for row in draw.rows.clone() {
                let va = self.records + kernels::STREAM_RECORD * u64::from(row);
                let step = kernels::STEP_RECORD * u64::from(row);
                let [low, high] = super::halves(to_gpu_va(va + kernels::STREAM_RECORD - 4));
                let moved = [low, high, self.size + step as u32];
                let moved = &moved[..if draw.steps.is_some() { 3 } else { 2 }];
                if compact {
                    // Keep the last dispatched address, including carries into its high word.
                    draw.words[STREAM_BASE as usize..][..moved.len()].copy_from_slice(moved);
                }
                if !compact || row != draw.rows.start {
                    push(STREAM_BASE, moved);
                } else if let Some(prev) = previous {
                    if let Some((first, last)) = super::push_diff_range(prev, 256, &draw.words, 256) {
                        push(first, &draw.words[first as usize..=last as usize]);
                    }
                } else {
                    push(0, &draw.words);
                }
                dispatch(if counted { self.steps + step } else { va }, if counted { 0 } else { direct });
            }
            previous = Some(&draw.words);
        }
        StreamBinds { actual: actual_binds, saved: unsorted_binds.saturating_sub(actual_binds) }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct StreamBinds {
    actual: u64,
    saved: u64,
}

impl Recorded {
    fn mesh_args(&self) -> kernels::MeshArgs {
        unsafe { self.args.as_ptr().cast::<kernels::MeshArgs>().read_unaligned() }
    }

    fn single_mesh(&self, address: u64) -> bool {
        if !matches!(self.kernel, Kernel::MeshRecords) || self.max != 1 {
            return false;
        }
        let args = self.mesh_args();
        args.grid_rows == 0 && args.max == 1 && args.most == kernels::MESH_GROUPS && args.destination == to_gpu_va(address)
    }
}

pub(super) struct Batch {
    cmd: VkCommandBuffer,
    vk: &'static backend::VkBackend,
    records: Vec<Recorded>,
    grids: bool,
    dirty: barriers::DirtyStages,
    streams: Option<Streams>,
    pen: Pen,
    place: Option<Reserved>,
}

struct Reserved {
    at: usize,
    due: bool,
    uses: Uses,
}

/// The batch's mesh draws: a row of `table` places each in the mesh stream and writes its record.
struct Streams {
    table: u64,
    records: u64,
    rows: u32,
    size: u32,
    steps: u64,
    reserved: u64,
    has_compact: bool,
    direct_only: bool,
    draws: Vec<StreamDraw>,
    region_args: Vec<kernels::RegionArgs>,
}

struct StreamDraw {
    program: u32,
    indirect: Option<Arc<StageObject>>,
    shader: VkShaderEXT,
    steps: Option<[VkShaderEXT; 2]>,
    words: [u32; 64],
    rows: std::ops::Range<u32>,
    direct_groups: u32,
}

/// The rows batches of one list take for their mesh draws, and the records written for them.
#[derive(Default)]
pub(super) struct StreamRows {
    table: u64,
    records: u64,
    used: u32,
    spare: Vec<StreamDraw>,
    spare_args: Vec<kernels::RegionArgs>,
}

impl StreamRows {
    pub(super) fn reset(&mut self) {
        self.table = 0;
        self.records = 0;
        self.used = 0;
    }

    /// Holds four full batches before rolling over, cutting mid-batch slab-wrap flushes.
    const SLAB_ROWS: u32 = 4 * kernels::REGION_ROWS;

    fn recycle(
        &mut self,
        mut draws: Vec<StreamDraw>,
        mut region_args: Vec<kernels::RegionArgs>,
        reuse: bool,
    ) {
        if reuse && draws.capacity() <= kernels::REGION_ROWS as usize {
            draws.clear();
            self.spare = draws;
        }
        if reuse && region_args.capacity() <= kernels::REGION_ROWS as usize {
            region_args.clear();
            self.spare_args = region_args;
        }
    }

    fn take_draws(&mut self) -> Vec<StreamDraw> {
        std::mem::take(&mut self.spare)
    }

    fn take_region_args(&mut self) -> Vec<kernels::RegionArgs> {
        std::mem::take(&mut self.spare_args)
    }

    const fn left(&self) -> u32 {
        if self.table == 0 { 0 } else { Self::SLAB_ROWS - self.used }
    }

    const fn holds(&self, n: u32) -> bool {
        n <= self.left()
    }

    /// `n` rows next to each other and their records; `fresh` gives memory for [`Self::SLAB_ROWS`] of both.
    fn take(&mut self, n: u32, fresh: impl FnOnce() -> Option<(u64, u64)>) -> Option<(u64, u64)> {
        if !self.holds(n) {
            let (table, records) = fresh()?;
            self.table = table;
            self.records = records;
            self.used = 0;
        }
        let row = u64::from(self.used);
        self.used += n;
        Some((self.table + size_of::<kernels::RegionArgs>() as u64 * row, self.records + kernels::STREAM_RECORD * row))
    }
}

struct StreamStats {
    batches: std::sync::atomic::AtomicU64,
    draws: std::sync::atomic::AtomicU64,
    rows: std::sync::atomic::AtomicU64,
    binds: std::sync::atomic::AtomicU64,
    binds_saved: std::sync::atomic::AtomicU64,
    fb_memory: std::sync::atomic::AtomicU64,
    fb_stats: std::sync::atomic::AtomicU64,
    fb_pred: std::sync::atomic::AtomicU64,
    fb_limit: std::sync::atomic::AtomicU64,
    fb_size: std::sync::atomic::AtomicU64,
    fl_room: std::sync::atomic::AtomicU64,
    fl_limit: std::sync::atomic::AtomicU64,
    fl_wrap: std::sync::atomic::AtomicU64,
    frames: std::sync::atomic::AtomicU64,
}

impl StreamStats {
    const fn new() -> Self {
        use std::sync::atomic::AtomicU64;
        Self {
            batches: AtomicU64::new(0),
            draws: AtomicU64::new(0),
            rows: AtomicU64::new(0),
            binds: AtomicU64::new(0),
            binds_saved: AtomicU64::new(0),
            fb_memory: AtomicU64::new(0),
            fb_stats: AtomicU64::new(0),
            fb_pred: AtomicU64::new(0),
            fb_limit: AtomicU64::new(0),
            fb_size: AtomicU64::new(0),
            fl_room: AtomicU64::new(0),
            fl_limit: AtomicU64::new(0),
            fl_wrap: AtomicU64::new(0),
            frames: AtomicU64::new(0),
        }
    }
}

static STREAM_STATS: StreamStats = StreamStats::new();

/// How many mesh draws one batch may place in the stream, from the room the batches of past frames asked for.
/// Over three quarters of the stream cuts it to five eighths, before rising demand loses a draw. Too much cuts it to
/// what would have fit, down to none, where every draw goes through the stream in windows and nothing is lost. It
/// grows again only when twice the draws would still leave room.
struct BatchLimit {
    draws: u32,
    fitted: u32,
    settling: u32,
    wait: u32,
}

impl BatchLimit {
    /// Frames already recorded when the limit changes: what they report is about the old one.
    const SETTLE: u32 = 4;
    const GROW_WAIT: u32 = 32;
    const FIRST_WAIT: u32 = 256;
    const LAST_WAIT: u32 = 1 << 14;
    /// Fewer draws than this are only for batches that lost some: one large draw asks for the same room in any batch.
    const EASED: u32 = 32;

    const fn new() -> Self {
        Self { draws: kernels::REGION_ROWS, fitted: 0, settling: 0, wait: Self::FIRST_WAIT }
    }

    fn set(&mut self, draws: u32) {
        self.draws = draws;
        self.fitted = 0;
        self.settling = Self::SETTLE;
    }

    /// `wanted`: the most any batch of the frame asked for, of `room`.
    fn frame(&mut self, wanted: u32, room: u32, dropped: bool) {
        if self.settling != 0 {
            self.settling -= 1;
        } else if dropped && self.draws != 0 {
            let fit = (u64::from(self.draws) * u64::from(room) / u64::from(wanted.max(1))) as u32;
            if self.draws == 1 {
                self.wait = (2 * self.wait).min(Self::LAST_WAIT);
            }
            self.set(fit.max(1).min(self.draws / 2));
        } else if self.draws > Self::EASED && u64::from(wanted) * 4 > u64::from(room) * 3 {
            let eased = (u64::from(self.draws) * u64::from(room) * 5 / (u64::from(wanted) * 8)) as u32;
            self.set(eased.max(Self::EASED));
        } else if self.draws < kernels::REGION_ROWS && u64::from(wanted) * 3 <= u64::from(room) {
            self.fitted += 1;
            if self.fitted >= if self.draws == 0 { self.wait } else { Self::GROW_WAIT } {
                self.set((2 * self.draws).clamp(1, kernels::REGION_ROWS));
            }
        } else {
            self.fitted = 0;
        }
    }
}

/// The groups a mesh draw is known to have when it is recorded. An indirect draw's are the card's to read, and the
/// most it could have never fits the stream: [`BatchLimit`] keeps those draws within it.
fn known_groups(call: &DrawCall) -> u64 {
    match call {
        DrawCall::Mesh([n, ..]) => u64::from(*n),
        _ => 0,
    }
}

static BATCH_DRAWS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(kernels::REGION_ROWS);

fn draws_that_fit(size: u64) -> u32 {
    (size >> 20) as u32
}

pub(super) fn reset_query_pools(pool: &mut AllocatorPool) {
    let Some(vk) = backend::get() else {
        return;
    };
    for slab in &mut pool.query_pools {
        if slab.next > 0 {
            vk.reset_query_pool(slab.pool, slab.size);
            slab.next = 0;
        }
    }
    pool.boxes.reset();
}

pub(super) fn destroy_query_pools(pool: &mut AllocatorPool) {
    destroy_query_slabs(&mut pool.query_pools);
}

pub(super) fn destroy_query_slabs(slabs: &mut Vec<QuerySlab>) {
    let Some(vk) = backend::get() else {
        return;
    };
    for slab in slabs.drain(..) {
        vk.destroy_query_pool(slab.pool);
    }
}

impl super::CommandAllocator {
    fn query_slot(&self, counter: Counter) -> Option<Slot> {
        let mut p = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slab) = p.query_pools.iter_mut().find(|s| s.counter == counter && s.next < s.size) {
            slab.next += 1;
            return Some((slab.pool, slab.next - 1));
        }
        let vk = backend::get()?;
        let (kind, size, statistics) = match counter {
            Counter::Occlusion => (backend::VK_QUERY_TYPE_OCCLUSION, OCCLUSION_SLOTS, 0),
            Counter::GraphicsStatistics => {
                (backend::VK_QUERY_TYPE_PIPELINE_STATISTICS, STATISTICS_SLOTS, GRAPHICS_STATISTICS)
            }
            Counter::ComputeStatistics => {
                (backend::VK_QUERY_TYPE_PIPELINE_STATISTICS, STATISTICS_SLOTS, COMPUTE_STATISTICS)
            }
        };
        let pool = vk.create_query_pool(kind, size, statistics)?;
        p.query_pools.push(QuerySlab {
            counter,
            pool,
            size,
            next: 1,
        });
        Some((pool, 0))
    }
}

pub(super) fn between_steps(cmd: VkCommandBuffer) {
    barriers::emit(
        cmd,
        backend::VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT,
        backend::VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT,
        backend::VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT | backend::VK_PIPELINE_STAGE_2_DRAW_INDIRECT_BIT,
        backend::VK_ACCESS_2_SHADER_STORAGE_READ_BIT
            | backend::VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT
            | backend::VK_ACCESS_2_INDIRECT_COMMAND_READ_BIT,
    );
}

fn bind_kernel(vk: &backend::VkBackend, cmd: VkCommandBuffer, kernel: Kernel, args: &[u8]) -> bool {
    let Some(bound) = kernels::bound(kernel) else {
        return false;
    };
    bound.bind(vk, cmd);
    super::push_words(vk, cmd, 0, args);
    true
}

pub(super) fn run_kernel(vk: &backend::VkBackend, cmd: VkCommandBuffer, kernel: Kernel, args: &[u8], site: InternalSite, groups: u32) -> bool {
    if !bind_kernel(vk, cmd, kernel, args) {
        return false;
    }
    super::marked(cmd, site, || unsafe { (vk.ctx.dev.cmd_dispatch)(cmd, groups, 1, 1) });
    true
}

fn begin_vk_query(cmd: VkCommandBuffer, (pool, index): Slot, flags: u32) -> bool {
    let Some(vk) = backend::get() else {
        return false;
    };
    unsafe { (vk.fns.cmd_begin_query)(cmd, pool, index, flags) };
    true
}

fn end_vk_query(cmd: VkCommandBuffer, open: Option<Slot>) {
    if let Some((pool, index)) = open
        && let Some(vk) = backend::get()
    {
        unsafe { (vk.fns.cmd_end_query)(cmd, pool, index) };
    }
}

pub(super) fn begin_predicate(cmd: VkCommandBuffer, at: u64) -> bool {
    let Some(vk) = backend::get() else {
        return false;
    };
    let Some(begin) = vk.fns.cmd_begin_conditional_rendering else {
        return false;
    };
    crate::um::reach("a predicate", at, 4);
    let info = backend::VkConditionalRenderingBeginInfo2 {
        sType: backend::VK_STRUCTURE_TYPE_CONDITIONAL_RENDERING_BEGIN_INFO_2_EXT,
        pNext: std::ptr::null(),
        range: VkDeviceAddressRange { address: to_gpu_va(at), size: 4 },
        addressFlags: backend::TITLE_ADDRESS,
        flags: 0,
    };
    unsafe { begin(cmd, &info) };
    true
}

pub(super) fn sync_packed4(
    cmd: VkCommandBuffer,
    att: &super::BoundAttachment,
    to_proxy: bool,
) -> bool {
    let (Some(p), Some(image)) = (att.packed4, att.native) else {
        return false;
    };
    let Some(vk) = backend::get() else {
        return false;
    };
    let backend::VkExtent3D { width, height, .. } = super::mip_extent(&image, att.mip);
    let layers = att.layer_count.max(1);
    let texels = u64::from(width) * u64::from(height) * u64::from(layers);
    if texels.next_multiple_of(2) * 4 > p.packed_at {
        warn_once!(
            "a 4-bit target's level is larger than its stand-in's scratch: it is not synced (#573)",
        );
        return false;
    }
    let pairs = texels.div_ceil(2) as u32;
    let level = att.level(backend::VK_IMAGE_ASPECT_COLOR_BIT);
    let region = |at| backend::VkBufferImageCopy2::packed(at, level, [width, height, 1]);
    let (from, to, read_at, write_at, kernel) = if to_proxy {
        (image.image, p.proxy.image, p.packed_at, 0, Kernel::Unpack4)
    } else {
        (p.proxy.image, image.image, 0, p.packed_at, Kernel::Pack4)
    };
    let (source, destination) = (p.scratch_va + read_at, p.scratch_va + write_at);
    let args = kernels::Packed4Args {
        source,
        destination,
        pairs,
        pad: 0,
    };
    if !bind_kernel(vk, cmd, kernel, bytes_of(&args)) {
        return false;
    }
    let general = backend::VK_IMAGE_LAYOUT_GENERAL;
    crate::d3d12x::sync::memory_barrier(cmd);
    unsafe { vk.ctx.image_to_buffer(cmd, (from, general), p.scratch, &[region(read_at)]) };
    crate::d3d12x::sync::memory_barrier(cmd);
    super::marked(cmd, InternalSite::SyncPacked4, || unsafe { (vk.ctx.dev.cmd_dispatch)(cmd, pairs.div_ceil(64), 1, 1) });
    crate::d3d12x::sync::memory_barrier(cmd);
    unsafe { vk.ctx.buffer_to_image(cmd, p.scratch, (to, general), &[region(write_at)]) };
    crate::d3d12x::sync::memory_barrier(cmd);
    true
}

pub(super) fn bytes_of<T>(value: &T) -> &[u8] {
    unsafe { std::slice::from_raw_parts((value as *const T).cast(), size_of::<T>()) }
}

/// Builds strictly contiguous `(pool, counter, first, last, word_offset)` runs across ended
/// query segments. Merging non-contiguous slots into one `vkCmdCopyQueryPoolResults(..., WAIT)`
/// would wait indefinitely on unexecuted gap slots belonging to another command list on the same
/// allocator or an unended query.
fn gather_copy_ranges(ended: &[Ended]) -> (Vec<(VkQueryPool, Counter, u32, u32, u64)>, u64) {
    let mut slots: Vec<(VkQueryPool, u32, Counter)> = ended
        .iter()
        .flat_map(|e| e.segments.iter().map(move |&(pool, slot)| (pool, slot, e.counter)))
        .collect();
    slots.sort_unstable_by_key(|&(pool, slot, _)| (pool, slot));
    slots.dedup_by_key(|&mut (pool, slot, _)| (pool, slot));

    let mut ranges: Vec<(VkQueryPool, Counter, u32, u32, u64)> = Vec::new();
    for (pool, slot, counter) in slots {
        match ranges.last_mut() {
            Some(last) if last.0 == pool && last.1 == counter && slot == last.3 + 1 => {
                last.3 = slot;
            }
            _ => ranges.push((pool, counter, slot, slot, 0)),
        }
    }
    let mut words = 0u64;
    for r in &mut ranges {
        r.4 = words;
        words += u64::from(r.3 - r.2 + 1) * r.1.width();
    }
    (ranges, words)
}

fn gather_slot_offset(ranges: &[(VkQueryPool, Counter, u32, u32, u64)], slot: Slot) -> u64 {
    let r = ranges.iter().find(|r| r.0 == slot.0 && slot.1 >= r.2 && slot.1 <= r.3).unwrap();
    r.4 + u64::from(slot.1 - r.2) * r.1.width()
}

impl CommandList {
    fn statistics_counter(&self) -> Counter {
        if self.kind == 2 {
            Counter::ComputeStatistics
        } else {
            Counter::GraphicsStatistics
        }
    }

    fn open_occlusion(&mut self) {
        if !boxes::ready() {
            self.count_samples();
        }
    }

    pub(super) fn count_samples(&mut self) {
        if !self.rendering || self.queries.occlusion_open.is_some() {
            return;
        }
        let Some((slot, flags)) = self.reserve_occlusion() else {
            return;
        };
        if begin_vk_query(self.cmd, slot, flags) {
            self.queries.occlusion_open = Some(slot);
        }
    }

    pub(super) fn reserve_occlusion(&mut self) -> Option<(Slot, u32)> {
        if self.queries.occlusion.is_empty() {
            return None;
        }
        let slot = allocator(self.allocator).and_then(|a| a.query_slot(Counter::Occlusion))?;
        let precise = self.queries.occlusion.iter().any(|q| !q.binary);
        for q in &mut self.queries.occlusion {
            q.segments.push(slot);
        }
        Some((slot, if precise { backend::VK_QUERY_CONTROL_PRECISE_BIT } else { 0 }))
    }

    pub(super) fn reserve_statistics(&mut self) -> Option<Slot> {
        if self.queries.statistics.is_empty() {
            return None;
        }
        let slot = allocator(self.allocator).and_then(|a| a.query_slot(self.statistics_counter()))?;
        for q in &mut self.queries.statistics {
            q.segments.push(slot);
        }
        Some(slot)
    }

    pub(super) fn close_occlusion(&mut self) {
        end_vk_query(self.cmd, self.queries.occlusion_open.take());
    }

    fn open_statistics(&mut self) {
        if self.queries.statistics_open.is_some() {
            return;
        }
        let Some(slot) = self.reserve_statistics() else {
            return;
        };
        if begin_vk_query(self.cmd, slot, 0) {
            self.queries.statistics_open = Some(slot);
        }
    }

    fn close_statistics(&mut self) {
        end_vk_query(self.cmd, self.queries.statistics_open.take());
    }

    fn open_predicate(&mut self) {
        if !self.has_predicate() || self.predicate.open {
            return;
        }
        self.predicate.open = begin_predicate(self.cmd, self.predicate.value);
    }

    pub(super) fn predicating(&self) -> bool {
        self.predicate.open
    }

    fn close_predicate(&mut self) {
        if !self.predicate.open {
            return;
        }
        if let Some(vk) = backend::get()
            && let Some(end) = vk.fns.cmd_end_conditional_rendering
        {
            unsafe { end(self.cmd) };
        }
        self.predicate.open = false;
    }

    pub(super) fn leave_rendering(&mut self) {
        self.close_occlusion();
        self.close_statistics();
        self.close_predicate();
    }

    pub(super) fn before_rendering(&mut self) {
        self.close_statistics();
        self.close_predicate();
    }

    pub(super) fn entered_rendering(&mut self) {
        self.open_occlusion();
        self.open_statistics();
        self.open_predicate();
    }

    pub(super) fn title_work_outside(&mut self) {
        self.open_statistics();
        self.open_predicate();
    }

    pub(super) fn outside_queries_and_predication(&self) -> bool {
        self.queries.statistics.is_empty()
            && self.queries.statistics_open.is_none()
            && self.queries.occlusion.is_empty()
            && self.queries.occlusion_open.is_none()
            && !self.predicate.open
            && self.predicate.value == 0
    }

    pub(super) fn mesh_rows_allowed(&self) -> bool {
        self.batch.is_some()
            && !self.planned()
            && self.outside_queries_and_predication()
            && !super::bound::full_frame()
            && !super::super::draw_probe::active()
    }

    pub(super) fn reserve_mesh_grid(&mut self, first_address: u64, address: u64) -> Option<MeshGrid> {
        let records = &self.batch.as_ref()?.records;
        let first = records.len().checked_sub(2)?;
        if !records[first].single_mesh(first_address) || !records[first + 1].single_mesh(address) {
            return None;
        }
        if !self.targets.compact_mesh_rows() {
            let out = self.alloc_list_upload(super::Writer::Gpu, 12 * pengvin_shader::spirv::MATERIAL_DRAW_COUNT as usize, 16);
            return (out != 0).then_some(MeshGrid { first, pairs: 0, out });
        }
        kernels::bound(Kernel::MeshGrid)?;
        let pairs = self.alloc_list_upload(super::Writer::Cpu, 16 * pengvin_shader::spirv::MESH_ROW_COUNT as usize, 16);
        if pairs == 0 {
            return None;
        }
        let out = self.alloc_list_upload(super::Writer::Gpu, 48, 16);
        (out != 0).then_some(MeshGrid { first, pairs, out })
    }

    pub(super) fn follows_mesh_grid(&self, grid: &MeshGrid, count: u32, address: u64) -> bool {
        let Some(batch) = self.batch.as_ref() else { return false };
        count < pengvin_shader::spirv::MESH_ROW_COUNT
            && batch.records.len() == grid.first + count as usize + 1
            && batch.records[grid.first + count as usize].single_mesh(address)
    }

    pub(super) fn finish_mesh_grid(&mut self, grid: MeshGrid, count: u32) -> (u64, Option<[u32; 2]>) {
        let batch = self.batch.as_mut().expect("the grid is flushed before its batch");
        assert!((2..=pengvin_shader::spirv::MESH_ROW_COUNT).contains(&count));
        let end = grid.first + count as usize;
        let rows = &mut batch.records[grid.first..end];
        if grid.pairs == 0 {
            for (i, row) in rows.iter_mut().enumerate() {
                let mut args = row.mesh_args();
                args.destination = to_gpu_va(grid.out + 12 * i as u64);
                row.args.copy_from_slice(bytes_of(&args));
            }
            return (grid.out, None);
        }
        for (i, row) in rows.iter().enumerate() {
            let args = row.mesh_args();
            unsafe { (grid.pairs as *mut [u64; 2]).add(i).write([args.source, args.count]) };
        }
        let args = kernels::MeshArgs {
            source: to_gpu_va(grid.pairs),
            destination: to_gpu_va(grid.out),
            count: 0,
            stats: rows[0].mesh_args().stats,
            stride: 16,
            max: 1,
            most: kernels::MESH_GROUPS,
            grid_rows: count,
        };
        rows[0].args.copy_from_slice(bytes_of(&args));
        batch.records.drain(grid.first + 1..end);
        batch.grids = true;
        let ends = to_gpu_va(grid.out + 16);
        (grid.out, Some(super::halves(ends)))
    }

    pub(super) fn title_counts(&self) -> bool {
        self.queries.occlusion_open.is_some() || self.queries.statistics_open.is_some()
    }

    pub(super) fn counting_statistics(&self) -> bool {
        !self.queries.statistics.is_empty()
    }

    pub(super) fn has_predicate(&self) -> bool {
        self.predicate.value != 0
    }

    pub(super) fn predicate_at(&self) -> Option<u64> {
        self.has_predicate().then_some(self.predicate.value)
    }

    pub(super) fn watched(&self) -> smallvec::SmallVec<[u64; 2]> {
        let active = self.queries.occlusion.iter().chain(&self.queries.statistics);
        active.filter_map(|q| query::result(q.heap as This, q.index)).map(|(_, destination, _)| destination).collect()
    }

    pub(super) fn quiesce(&mut self) {
        self.close_statistics();
        self.close_predicate();
    }

    pub(super) fn reset_commands(&mut self) {
        self.queries = Queries::default();
        self.boxes = boxes::Boxes::default();
        self.predicate = Predicate::default();
    }

    pub(super) fn clear_predication(&mut self) {
        self.close_predicate();
        self.predicate = Predicate::default();
    }

    fn begin_query(&mut self, heap: This, kind: u32, index: u32) {
        self.seg_work = true;
        self.flush_depth();
        let Some((heap_kind, _, _)) = query::result(heap, index) else {
            return;
        };
        let q = Active {
            heap: heap as usize,
            index,
            binary: kind == QUERY_BINARY_OCCLUSION,
            segments: Vec::new(),
            boxes: Vec::new(),
        };
        match (kind, heap_kind) {
            (QUERY_OCCLUSION | QUERY_BINARY_OCCLUSION, query::OCCLUSION) => {
                self.close_occlusion();
                self.queries.occlusion.retain(|a| (a.heap, a.index) != (q.heap, q.index));
                self.queries.occlusion.push(q);
                self.open_occlusion();
            }
            (QUERY_PIPELINE_STATISTICS, query::PIPELINE_STATISTICS) => {
                self.close_statistics();
                self.queries.statistics.retain(|a| (a.heap, a.index) != (q.heap, q.index));
                self.queries.statistics.push(q);
                self.graphics.resolved = super::UNRESOLVED;
                if !self.rendering {
                    return;
                }
                self.open_statistics();
            }
            _ => warn_once!("BeginQuery of a query type this heap kind does not count is skipped"),
        }
    }

    fn end_query(&mut self, heap: This, kind: u32, index: u32) {
        self.seg_work = true;
        if !self.boxes.pending() {
            self.run_batch();
        }
        let Some((_, destination, _)) = query::result(heap, index) else {
            return;
        };
        let key = (heap as usize, index);
        let statistics = kind == QUERY_PIPELINE_STATISTICS;
        let counter = if statistics { self.statistics_counter() } else { Counter::Occlusion };
        if statistics {
            self.close_statistics();
        } else if matches!(kind, QUERY_OCCLUSION | QUERY_BINARY_OCCLUSION) {
            self.close_occlusion();
        } else {
            warn_once!("EndQuery of a query type without a counter (timestamps) is skipped");
            return;
        }
        let active = if statistics { &mut self.queries.statistics } else { &mut self.queries.occlusion };
        if let Some(at) = active.iter().position(|a| (a.heap, a.index) == key) {
            let q = active.remove(at);
            self.queries.ended.retain(|e| e.destination != destination);
            self.queries.ended.push(Ended {
                destination,
                counter,
                binary: q.binary,
                segments: q.segments,
                boxes: q.boxes,
            });
        }
        if statistics {
            self.graphics.resolved = super::UNRESOLVED;
            if self.rendering {
                self.open_statistics();
            }
        } else {
            self.open_occlusion();
        }
    }

    pub(super) fn close_queries(&mut self) {
        self.close_occlusion();
        self.queries.occlusion.clear();
        self.gather_queries();
        if self.has_box_samples() && self.cmd != 0 {
            self.end_rendering();
            self.quiesce();
            if let Some(vk) = backend::get() {
                barriers::emit(
                    self.cmd,
                    backend::VK_PIPELINE_STAGE_2_FRAGMENT_SHADER_BIT,
                    backend::VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT,
                    backend::VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT,
                    backend::VK_ACCESS_2_SHADER_STORAGE_READ_BIT | backend::VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT,
                );
                self.gather_boxes(vk, &[]);
                self.compute_clobbered();
            }
        }
    }

    pub(super) fn gather_queries(&mut self) {
        if self.queries.ended.is_empty() || self.cmd == 0 {
            return;
        }
        self.end_rendering();
        self.quiesce();
        self.stray();
        let Some(vk) = backend::get() else {
            return;
        };
        let ended = std::mem::take(&mut self.queries.ended);
        let whole = |e: &Ended| e.segments.is_empty() && e.boxes.len() == 1;
        let boxed: Vec<u64> = ended.iter().filter(|e| whole(e)).map(|e| e.destination).collect();
        let mut wanted: Vec<(Run, u64)> = ended.iter().filter(|e| whole(e))
            .map(|e| (e.boxes[0], to_gpu_va(e.destination) | u64::from(e.binary)))
            .collect();
        let ended: Vec<Ended> = ended.into_iter().filter(|e| !whole(e)).collect();
        let (ranges, mut words) = gather_copy_ranges(&ended);
        let base = |slot: Slot| -> u64 { gather_slot_offset(&ranges, slot) };
        let mut parts: Vec<(Run, u64)> = Vec::new();
        let mut lists: Vec<u32> = Vec::new();
        let mut entries: Vec<(u64, usize, u32, u32)> = Vec::new();
        for e in &ended {
            let fields = match e.counter {
                Counter::Occlusion => 1,
                _ => query::STATISTICS_FIELDS,
            };
            for f in 0..fields {
                let start = lists.len();
                let from = match e.counter {
                    Counter::Occlusion => Some(0),
                    Counter::GraphicsStatistics => Some(f),
                    Counter::ComputeStatistics => (f == COMPUTE_FIELD).then_some(0),
                };
                if let Some(from) = from {
                    lists.extend(e.segments.iter().map(|&s| (base(s) + from) as u32));
                }
                for &run in &e.boxes {
                    let slot = words + parts.len() as u64;
                    parts.push((run, slot));
                    lists.push(slot as u32);
                }
                entries.push((e.destination + 8 * f, start, (lists.len() - start) as u32, u32::from(e.binary)));
            }
        }
        words += parts.len() as u64;
        let mut tables = [0; 3];
        if !entries.is_empty() {
            tables = [
                self.gpu_output((words * 8) as usize),
                self.transient(lists.len().max(1) * 4),
                self.transient(entries.len() * size_of::<kernels::GatherEntry>()),
            ];
            if tables.contains(&0) {
                return;
            }
        }
        let [scratch, list_va, table] = tables;
        wanted.extend(parts.iter().map(|&(run, slot)| (run, to_gpu_va(scratch + 8 * slot))));
        unsafe {
            std::ptr::copy_nonoverlapping(lists.as_ptr(), list_va as *mut u32, lists.len());
            let out = table as *mut kernels::GatherEntry;
            for (k, &(destination, start, count, binary)) in entries.iter().enumerate() {
                out.add(k).write(kernels::GatherEntry {
                    destination: to_gpu_va(destination),
                    list: to_gpu_va(list_va + 4 * start as u64),
                    count,
                    binary,
                });
            }
        }
        for &(pool, counter, first, last, at) in &ranges {
            let n = last - first + 1;
            let stride = 8 * counter.width();
            let results = scratch + 8 * at;
            let dst = VkStridedDeviceAddressRange {
                address: to_gpu_va(results),
                size: stride * u64::from(n),
                stride,
            };
            crate::um::reach("query results", results, dst.size);
            self.own_site(InternalSite::GatherQueries);
            unsafe {
                (vk.fns.cmd_copy_query_results)(
                    self.cmd,
                    pool,
                    first,
                    n,
                    &dst,
                    backend::TITLE_ADDRESS,
                    backend::VK_QUERY_RESULT_64_BIT | backend::VK_QUERY_RESULT_WAIT_BIT,
                )
            };
        }
        let counted = !wanted.is_empty();
        let (mut stage, mut wrote, mut then) = (
            backend::VK_PIPELINE_STAGE_2_COPY_BIT,
            backend::VK_ACCESS_2_TRANSFER_WRITE_BIT,
            backend::VK_ACCESS_2_SHADER_STORAGE_READ_BIT,
        );
        if counted {
            if ranges.is_empty() {
                (stage, wrote) = (0, 0);
            }
            stage |= backend::VK_PIPELINE_STAGE_2_FRAGMENT_SHADER_BIT;
            wrote |= backend::VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT;
            then |= backend::VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT;
        }
        barriers::emit(self.cmd, stage, wrote, backend::VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT, then);
        if counted {
            self.gather_boxes(vk, &wanted);
            if !parts.is_empty() {
                boxes::between_kernels(self.cmd);
            }
        }
        if !entries.is_empty() {
            let args = kernels::GatherArgs {
                table: to_gpu_va(table),
                scratch: to_gpu_va(scratch),
                entries: entries.len() as u32,
                pad: 0,
            };
            let groups = (entries.len() as u32).div_ceil(64);
            self.own(*b"KRNL", Kernel::GatherQueries as u32);
            run_kernel(vk, self.cmd, Kernel::GatherQueries, bytes_of(&args), InternalSite::GatherQueries, groups);
        }
        if self.planned() {
            let mut uses = Uses::default();
            for destination in entries.iter().map(|entry| entry.0).chain(boxed) {
                uses.add(destination, 8, Units::COMPUTE, true);
            }
            let written: Vec<_> = uses.spans.iter().map(|span| (span.start, span.end)).collect();
            self.seal(Kind::Wall, Units::COMPUTE.with(Units::COPY), uses, Default::default(), None);
            for memory in written {
                self.ask(Units::COMPUTE, CARD, SHOWN.with(Stale::CONSTANT).with(Stale::INDIRECT), memory);
            }
            return;
        }
        barriers::emit(
            self.cmd,
            backend::VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT,
            backend::VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT,
            backend::VK_PIPELINE_STAGE_2_ALL_TRANSFER_BIT
                | barriers::PRE_RASTERIZATION_STAGE
                | backend::VK_PIPELINE_STAGE_2_FRAGMENT_SHADER_BIT
                | backend::VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT,
            backend::VK_ACCESS_2_TRANSFER_READ_BIT
                | backend::VK_ACCESS_2_TRANSFER_WRITE_BIT
                | backend::VK_ACCESS_2_SHADER_READ_BIT
                | backend::VK_ACCESS_2_SHADER_STORAGE_READ_BIT
                | backend::VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT
                | backend::VK_ACCESS_2_UNIFORM_READ_BIT,
        );
        let mut dirty = self.dirty_stages;
        dirty.mark(barriers::DirtyStages::COMPUTE);
        dirty.update_after_emit(
            backend::VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT,
            backend::VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT,
        );
        self.compute_clobbered();
        self.dirty_stages = dirty;
    }

    fn resolve_queries(&mut self, heap: This, kind: u32, start: u32, n: u32, dst: u64) {
        if n == 0 || dst == 0 {
            return;
        }
        self.run_batch();
        let (Some((heap_kind, src, stride)), Some(_)) =
            (query::result(heap, start), query::result(heap, start + n - 1))
        else {
            return;
        };
        let counted = matches!(
            (kind, heap_kind),
            (QUERY_OCCLUSION | QUERY_BINARY_OCCLUSION, query::OCCLUSION)
                | (QUERY_PIPELINE_STATISTICS, query::PIPELINE_STATISTICS)
        );
        if !counted {
            warn_once!("ResolveQueryData of a query type without a counter (timestamps) copies zeros");
        }
        self.gather_queries();
        self.host_visible();
        self.copy_memory(dst, src, stride * u64::from(n));
        if self.cmd != 0 {
            self.readback.value_written(dst, stride * u64::from(n));
        }
    }

    fn set_predicate(&mut self, at: u64, op: u32) {
        self.end_rendering();
        self.quiesce();
        self.stray();
        self.predicate.value = 0;
        if at == 0 || self.cmd == 0 {
            return;
        }
        let Some(vk) = backend::get() else {
            return;
        };
        if vk.fns.cmd_begin_conditional_rendering.is_none() {
            warn_once!("SetPredication without VK_EXT_conditional_rendering is not applied");
            return;
        }
        let value = self.gpu_output(4);
        if value == 0 {
            return;
        }
        if self.planned() {
            self.ask(CARD, Units::COMPUTE, Stale::DATA, (at, at + 8));
        } else {
            barriers::before_records(self.cmd, &mut self.dirty_stages);
        }
        let args = kernels::PredicateArgs {
            source: to_gpu_va(at),
            destination: to_gpu_va(value),
            render_if_zero: u32::from(op != 0),
            pad: 0,
        };
        self.own(*b"KRNL", Kernel::Predicate as u32);
        if !run_kernel(vk, self.cmd, Kernel::Predicate, bytes_of(&args), InternalSite::Predicate, 1) {
            return;
        }
        if self.planned() {
            let mut uses = Uses::default();
            uses.add(at, 8, Units::COMPUTE, false);
            uses.add(value, 4, Units::COMPUTE, true);
            self.seal(Kind::Compute, Units::COMPUTE, uses, Default::default(), None);
            self.ask(Units::COMPUTE, Units::FRONT, Stale::INDIRECT, (value, value + 4));
            self.predicate = Predicate::new(value);
            return;
        }
        barriers::emit(
            self.cmd,
            backend::VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT,
            backend::VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT,
            backend::VK_PIPELINE_STAGE_2_CONDITIONAL_RENDERING_BIT_EXT,
            backend::VK_ACCESS_2_CONDITIONAL_RENDERING_READ_BIT_EXT,
        );
        let mut dirty = self.dirty_stages;
        dirty.mark(barriers::DirtyStages::COMPUTE);
        dirty.update_after_emit(
            backend::VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT,
            backend::VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT,
        );
        self.compute_clobbered();
        self.dirty_stages = dirty;
        self.predicate = Predicate::new(value);
    }

    pub(super) fn wait_memory(&mut self, at: u64, func: u32, reference: u64, mask: u64, wide: bool) {
        #[cfg(feature = "frame-work")]
        self.witnessed("wait memory", &[u64::from(func), reference, mask], &[(super::witness::Usage::Wait, at, if wide { 8 } else { 4 }, 0)]);
        self.run_batch();
        if !valid_memory_wait(at, func, self.cmd != 0) {
            return;
        }
        let cpu = cpu_memory_wait(crate::d3d12x::queue::Gate::new(at, func, reference, mask, wide),
            |gate| self.try_leading_wait(gate) || self.gate(gate));
        // Never log a failed CPU gate before the provider route or driver outcome is known.
        // Preserve the fast CPU path: never touch the Vulkan backend if the CPU gate succeeded.
        let vk = if cpu == CpuWaitOutcome::Taken { None } else { backend::get() };
        match memory_wait_route(cpu, vk.map(|vk| vk.ctx.host().provider), wide) {
            MemoryWaitRoute::Cpu => return,
            MemoryWaitRoute::Refuse(reason) => refuse_memory_wait(at, func, reference, mask, wide, self.kind, reason),
            MemoryWaitRoute::Card => {}
        }
        self.seg_work = true;
        let Some(vk) = vk else {
            refuse_memory_wait(at, func, reference, mask, wide, self.kind, "Vulkan backend unavailable");
        };
        let wait = VkUmWaitTagRADV {
            address: to_gpu_va(at),
            reference,
            mask,
            compareOp: func - 1,
            wide: u32::from(wide),
        };
        self.own(*b"WAIT", 0);
        let kind = self.kind;
        self.plainly(|list| {
            finish_card_memory_wait(vk.ctx.cmd_wait_memory(list.cmd, wait), || {
                crate::d3d12x::sync::gpu_wait(list.cmd);
                // These diagnostics describe a *recorded* fallback only. A failed driver tag must
                // reach the nonblocking terminal path without waiting for a logger or Once.
                match cpu {
                    CpuWaitOutcome::Unaligned => {
                        static SEEN: std::sync::Once = std::sync::Once::new();
                        SEEN.call_once(|| tracing::error!(at, func, reference, wide, kind, "a memory wait at an unaligned address cannot wait on the CPU: it waits on the GPU, and a page-mapping copy handed while it runs waits for it"));
                    }
                    CpuWaitOutcome::CutUnavailable => tracing::error!(at, func, reference, mask, wide, kind, "a memory wait has no command buffer to continue in: it waits on the GPU"),
                    CpuWaitOutcome::Taken => {}
                }
            }, at, func, reference, mask, wide, kind);
        });
    }

    fn run_records(&mut self, kernel: Kernel, args: &[u8], max: u32, uses: Uses) -> bool {
        let Ok(args) = <[u8; kernels::RECORD_ROW as usize]>::try_from(args) else {
            return self.run_records_here(kernel, args, max);
        };
        self.split_batch(&uses);
        if kernels::bound(kernel).is_none() || !self.open_batch() {
            return self.run_records_here(kernel, &args, max);
        }
        if let Some(batch) = self.batch.as_mut() {
            batch.records.push(Recorded { kernel, args, max });
            if let Some(place) = &mut batch.place {
                for used in uses.spans {
                    place.uses.add(used.start, used.end - used.start, used.units, used.write);
                }
            }
        }
        true
    }

    fn split_batch(&mut self, uses: &Uses) {
        let at = self.batch.as_ref().and_then(|batch| batch.place.as_ref()).map(|place| place.at);
        if !at.zip(self.plan.as_ref()).is_some_and(|(at, plan)| plan.asked_since(at, uses)) {
            return;
        }
        if self.rendering {
            self.overdue.extend(self.batch.take());
        } else {
            self.play_batch();
        }
    }

    fn split_streams(&mut self) {
        if self.overdue.iter().any(|batch| batch.streams.is_some()) {
            return self.run_streams();
        }
        let at = self.batch.as_ref().and_then(|batch| batch.place.as_ref()).map(|place| place.at);
        if at.zip(self.plan.as_ref()).is_some_and(|(at, plan)| plan.shown_since(at)) {
            self.run_streams();
        }
    }

    fn run_streams(&mut self) {
        if self.planned() && self.rendering {
            self.pause_rendering_keep_clears();
        }
        self.run_batch();
    }

    pub(super) fn open_batch(&mut self) -> bool {
        if self.batch.is_some() {
            return true;
        }
        let (true, Some(vk)) = (self.cmd != 0, backend::get()) else {
            return false;
        };
        let (cmd, dirty, place, pen);
        if let Some(plan) = &mut self.plan {
            (cmd, dirty, pen) = (self.cmd, self.dirty_stages, Pen::default());
            place = Some(Reserved { at: plan.reserve(), due: false, uses: Uses::default() });
        } else {
            let Some(next) = self.continuation(vk) else {
                return false;
            };
            self.pause_rendering();
            self.quiesce();
            self.seg_work = true;
            (cmd, dirty, place, pen) = (self.cmd, self.dirty_stages, None, std::mem::take(&mut self.pen));
            self.go_on(next);
        }
        let mut records = std::mem::take(&mut self.spare_records);
        records.clear();
        self.batch = Some(Batch { cmd, vk, records, grids: false, dirty, streams: None, pen, place });
        true
    }

    pub(super) fn run_batch(&mut self) {
        self.flush_compute_pass();
        self.flush_mesh_rows();
        self.flush_depth();
        if self.rendering
            && let Some(place) = self.batch.as_mut().and_then(|batch| batch.place.as_mut())
        {
            place.due = true;
            return;
        }
        self.play_batch();
    }

    pub(super) fn run_due_batch(&mut self) {
        for batch in std::mem::take(&mut self.overdue) {
            self.play(batch);
        }
        if self.batch.as_ref().and_then(|batch| batch.place.as_ref()).is_some_and(|place| place.due) {
            self.play_batch();
        }
    }

    fn play_batch(&mut self) {
        if let Some(batch) = self.batch.take() {
            self.play(batch);
        }
    }

    fn play(&mut self, mut batch: Batch) {
        let (cmd, vk) = (batch.cmd, batch.vk);
        if let Some(mut place) = batch.place.take() {
            self.stray();
            self.play_records(cmd, vk, &batch.records, false);
            if let Some(streams) = batch.streams.take() {
                self.play_streams(cmd, vk, streams, &mut place.uses);
            }
            if let Some(cut) = crate::vk::tape::cut(cmd)
                && let Some(plan) = &mut self.plan
            {
                plan.fill(place.at, place.uses, cut);
            }
            self.forget_state();
            batch.records.clear();
            self.spare_records = batch.records;
            return;
        }
        std::mem::swap(&mut self.pen, &mut batch.pen);
        self.pen.rest(cmd);
        let mut streams = batch.streams.take();
        if streams.is_some() {
            barriers::before_streams(cmd, &mut batch.dirty);
        } else {
            barriers::before_records(cmd, &mut batch.dirty);
        }
        self.play_records(cmd, vk, &batch.records, batch.grids);
        let summed = self.sum_tables(vk, cmd);
        batch.grids |= summed;
        if let Some(streams) = &mut streams {
            // The materials path reads the same table the regions kernel would write.
            streams.write_table();
        }
        let generated = !batch.grids && streams.as_ref().is_some_and(|s| s.generate(self, cmd, vk));
        if !generated {
            if let Some(streams) = &mut streams {
                self.pen.own(cmd, *b"KRNL", Kernel::MeshRegions as u32);
                streams.place(cmd, vk);
            }
            self.pen.rest(cmd);
            let storage = if batch.grids { STAGE_MESH_SHADER } else { 0 }
                | if summed { crate::vk::ffi::VK_PIPELINE_STAGE_2_FRAGMENT_SHADER_BIT } else { 0 }
                | if streams.is_some() { backend::VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT } else { 0 };
            let has_compact = streams.as_ref().is_some_and(|s| s.has_compact);
            barriers::emit(
                cmd,
                backend::VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT,
                backend::VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT,
                backend::VK_PIPELINE_STAGE_2_DRAW_INDIRECT_BIT | storage,
                Streams::place_dst_access(storage, has_compact),
            );
        }
        if let Some(mut streams) = streams.take() {
            if !generated {
                vk.descriptors.bind(cmd, backend::VK_PIPELINE_BIND_POINT_COMPUTE, vk.pipeline_layout);
                self.pen.own(cmd, *b"MSTR", 0);
                streams.run_individual(cmd, vk);
            }
            self.pen.rest(cmd);
            STREAM_STATS.batches.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            STREAM_STATS.draws.fetch_add(streams.draws.len() as u64, std::sync::atomic::Ordering::Relaxed);
            STREAM_STATS.rows.fetch_add(u64::from(streams.rows), std::sync::atomic::Ordering::Relaxed);
            Streams::publish(cmd, streams.has_compact);
            self.stream_rows.recycle(streams.draws, streams.region_args, !vk.rdna1() || crate::settings::settings().rdna1_reuse_batches);
        }
        self.pen.rest(cmd);
        let ended = vk.try_end_command_buffer(cmd);
        self.record_result(ended);
        self.pen.close(crate::d3d12x::sync::closed(cmd));
        std::mem::swap(&mut self.pen, &mut batch.pen);
        batch.records.clear();
        self.spare_records = batch.records;
    }

    fn play_streams(&mut self, cmd: VkCommandBuffer, vk: &'static backend::VkBackend, mut streams: Streams, uses: &mut Uses) {
        streams.place(cmd, vk);
        barriers::emit(
            cmd,
            backend::VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT,
            backend::VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT,
            backend::VK_PIPELINE_STAGE_2_DRAW_INDIRECT_BIT | backend::VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT,
            Streams::place_dst_access(backend::VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT, streams.has_compact),
        );
        vk.descriptors.bind(cmd, backend::VK_PIPELINE_BIND_POINT_COMPUTE, vk.pipeline_layout);
        streams.run_individual(cmd, vk);
        uses.unnamed(Units::COMPUTE, false);
        uses.constants(Units::COMPUTE);
        uses.add(streams.records, kernels::STREAM_RECORD * u64::from(streams.rows), Units::COMPUTE, true);
        if let Some(buffer) = vk.mesh_scratch() {
            uses.add(buffer.device_address, buffer.size, Units::COMPUTE, true);
        }
        self.stream_rows.recycle(streams.draws, streams.region_args, !vk.rdna1() || crate::settings::settings().rdna1_reuse_batches);
    }

    fn play_records(&mut self, cmd: VkCommandBuffer, vk: &backend::VkBackend, records: &[Recorded], grids: bool) {
        for run in records.chunk_by(|a, b| a.kernel == b.kernel) {
            let grids = grids && matches!(run[0].kernel, Kernel::MeshRecords);
            self.pen.own(cmd, *b"KRNL", run[0].kernel as u32);
            if !self.run_tabled(cmd, vk, run, grids) {
                run_each(cmd, vk, run, grids);
            }
        }
    }

    fn run_tabled(&mut self, cmd: VkCommandBuffer, vk: &backend::VkBackend, run: &[Recorded], grids: bool) -> bool {
        const MAX_ROWS: usize = 65535;
        let row = kernels::RECORD_ROW as usize;
        let Some(first) = run.first() else {
            return true;
        };
        let gfx10_3 = vk.host_gfx == pengvin_shader::HostGfx::Gfx10_3;
        let (parallel, packed) = table_mode(run, grids, gfx10_3, || kernels::bound(Kernel::ParallelGrids));
        let bound = parallel.or_else(|| {
            let kernel = if grids { Kernel::MeshGrid } else { first.kernel };
            kernels::bound(kernel.tabled(packed)?)
        });
        let Some(kernel) = bound else {
            return false;
        };
        let table = self.alloc_list_upload(super::Writer::Cpu, run.len() * row, 16);
        if table == 0 {
            return false;
        }
        #[cfg(feature = "frame-work")]
        if let Some(log) = &mut self.work {
            log.add(cmd, super::Input::Records(Table { run: run.into(), gfx10_3, grids, parallel: parallel.is_some(), packed }));
        }
        pack_table(run, unsafe { std::slice::from_raw_parts_mut(table as *mut u8, run.len() * row) });
        kernel.bind(vk, cmd);
        for (k, rows) in run.chunks(MAX_ROWS).enumerate() {
            let at = to_gpu_va(table + (k * MAX_ROWS * row) as u64);
            let max = rows.iter().map(|r| r.max).max().unwrap_or(0);
            let n = rows.len() as u32;
            let grid = record_grid(n, max, parallel.is_some(), packed);
            #[cfg(feature = "frame-work")]
            if let Some(log) = &mut self.work {
                log.add(cmd, super::Input::Table { at, n, max, parallel: parallel.is_some(), packed, grid });
            }
            record_chunk(&vk.fns, vk.pipeline_layout, cmd, at, n, packed, grid);
            #[cfg(feature = "frame-work")]
            if let Some(log) = &mut self.work { log.add(cmd, super::Input::Resume); }
        }
        true
    }

    fn run_records_here(&mut self, kernel: Kernel, args: &[u8], max: u32) -> bool {
        self.flush_mesh_rows();
        let Some(vk) = backend::get() else {
            return false;
        };
        self.pause_rendering();
        self.quiesce();
        self.rest();
        barriers::before_records(self.cmd, &mut self.dirty_stages);
        self.pen.own(self.cmd, *b"KRNL", kernel as u32);
        if !run_kernel(vk, self.cmd, kernel, args, InternalSite::RecordsHere, max.div_ceil(64)) {
            return false;
        }
        self.rest();
        barriers::emit(
            self.cmd,
            backend::VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT,
            backend::VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT,
            backend::VK_PIPELINE_STAGE_2_DRAW_INDIRECT_BIT,
            backend::VK_ACCESS_2_INDIRECT_COMMAND_READ_BIT,
        );
        let mut dirty = self.dirty_stages;
        dirty.mark(barriers::DirtyStages::COMPUTE);
        dirty.update_after_emit(
            backend::VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT,
            backend::VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT,
        );
        self.compute_clobbered();
        self.stray();
        if !self.planned() {
            self.dirty_stages = dirty;
        }
        true
    }

    fn record_rows<A>(
        &mut self,
        (kernel, kind): (Kernel, Records),
        (bytes, align): (usize, usize),
        max: u32,
        from: Source,
        args: impl FnOnce(u64, u64) -> A,
    ) -> Option<u64> {
        let stats = stats_block(kind);
        let out = self.alloc_list_upload(super::Writer::Gpu, bytes, align);
        if out == 0 || stats == 0 {
            return None;
        }
        let args = args(to_gpu_va(out), to_gpu_va(stats));
        let mut uses = Uses::default();
        if self.planned() {
            let read = Units::COMPUTE.with(Units::FRONT);
            uses.add(from.va, from.stride * u64::from(from.max), read, false);
            if from.count != 0 {
                uses.add(from.count, 4, read, false);
            }
            uses.add(out, bytes.next_multiple_of(align.max(16)) as u64, Units::COMPUTE, true);
        }
        self.run_records(kernel, bytes_of(&args), max, uses).then_some(out)
    }

    pub(super) fn dispatch_records(&mut self, va: u64, stride: u32, max: u32, count_va: u64, kind: Records) -> Option<u64> {
        let args = record_args(va, count_va, stride, max, 3, 0);
        self.record_rows((Kernel::DispatchRecords, kind), (12 * max as usize, 16), max, Source::of(va, stride, max, count_va), args)
    }

    pub(super) fn omit_empty_call(&self) -> bool {
        #[cfg(feature = "frame-work")]
        if self.work.is_some() {
            return false;
        }
        if !self.planned() || !self.outside_queries_and_predication()
            || super::marks::enabled() || super::bound::full_frame() || super::super::readback::has_targets()
            || super::super::draw_probe::active() || super::super::dispatch_time::active() || super::super::dispatch_time::draws_active()
            || super::super::pass_time::active() || super::super::pass_time::counting() || pengvin_probe::attached()
        {
            return false;
        }
        super::super::sends::note(super::super::sends::Note::Empty);
        true
    }

    pub(super) fn visible_draws(&mut self, va: u64, stride: u32, max: u32, words: u32) -> Option<(u64, u64)> {
        if max < 32 || !self.planned() || !self.outside_queries_and_predication() || super::marks::enabled() {
            return None;
        }
        #[cfg(feature = "frame-work")]
        if self.work.is_some() {
            return None;
        }
        let card = pengvin_core::gpu::nvidia::plan()?;
        let input = u64::from(stride.min(128));
        let size = u64::from(max) * (kernels::DRAW_RECORD + input);
        let budget = card.l2_bytes / u64::from(card.sms.max(1));
        if size > budget.clamp(8192, 131072) || !backend::get()?.ctx.extensions.draw_selection
            || self.batch.is_none() && max < 128 || kernels::bound(Kernel::VisibleDraws).is_none()
        {
            return None;
        }
        let kind = if words == 4 { Records::Draw } else { Records::Indexed };
        let band = if self.batch.is_none() { 3 } else if max < 128 { 0 } else if max < 512 { 1 } else { 2 };
        if direct_for_now(kind as usize, band) {
            super::super::sends::count(super::super::sends::Note::Dense, u64::from(max));
            return None;
        }
        let bytes = kernels::DRAW_RECORD * u64::from(max);
        let args = record_args(va, 0, stride, max, words, 0);
        let from = Source::of(va, stride, max, 0);
        let out = self.record_rows((Kernel::VisibleDraws, kind), (bytes as usize + 4, 16), 32, from, |dst, stats| {
            let mut record = args(dst, stats);
            record.pad = (2 * band) as u32;
            record
        })?;
        Some((out, out + bytes))
    }

    pub(super) fn draw_records(&mut self, va: u64, stride: u32, max: u32, count_va: u64, words: u32) -> Option<u64> {
        let kind = if words == 4 { Records::Draw } else { Records::Indexed };
        let bytes = kernels::DRAW_RECORD as usize * max as usize;
        let from = Source::of(va, stride, max, count_va);
        self.record_rows((Kernel::DrawRecords, kind), (bytes, 16), max, from, record_args(va, count_va, stride, max, words, 0))
    }

    pub(super) fn stream_records(&mut self, va: u64, stride: u32, max: u32, count_va: u64, capacity: u32, layout: pengvin_shader::spirv::MeshStream) -> Option<u64> {
        let records = max.checked_mul(kernels::MESH_GROUPS.div_ceil(capacity))?;
        let bytes = records as usize * kernels::STREAM_RECORD as usize;
        // `pad` reaches the shader as `Record.gridRows` (STREAM kernel only): compact prims
        // start vertexCount at 0 and let the mesh epilogue's atomicUMax raise it.
        let args = record_args(va, count_va, stride, max, capacity | (layout.record_vertices() << 16), u32::from(layout.compact_prims()));
        self.record_rows((Kernel::MeshStreams, Records::Mesh), (bytes, 256), max, Source::of(va, stride, max, count_va), args)
    }

    /// Adds a mesh draw to the batch, its program run ahead of the pass with the batch's other work: where its draw
    /// records will be and how many. `words` are the program's push words. `None` where it has to run in its place.
    pub(super) fn batch_stream(
        &mut self,
        (layout, stage, program): (pengvin_shader::spirv::MeshStream, &Arc<StageObject>, u32),
        steps: Option<[VkShaderEXT; 2]>,
        (address, size): (u64, u64),
        words: &[u32; 64],
        call: DrawCall,
    ) -> Option<(u64, u32)> {
        use std::sync::atomic::Ordering::Relaxed;
        if layout.writes_memory() {
            STREAM_STATS.fb_memory.fetch_add(1, Relaxed);
            return None;
        }
        if self.counting_statistics() {
            STREAM_STATS.fb_stats.fetch_add(1, Relaxed);
            return None;
        }
        if self.predicate.open || self.predicate.value != 0 {
            STREAM_STATS.fb_pred.fetch_add(1, Relaxed);
            return None;
        }
        let limit = BATCH_DRAWS.load(Relaxed).min(draws_that_fit(size));
        let (source, stride, count, max, direct_groups) = match call {
            DrawCall::Mesh([n, ..]) if n <= kernels::MESH_GROUPS && limit != 0 => {
                let at = self.transient(12);
                if at == 0 {
                    return None;
                }
                // SAFETY: `at` is 12 bytes of the list's upload memory.
                unsafe { (at as *mut [u32; 3]).write([n, 1, 1]) };
                (at, 12, 0, 1, n)
            }
            DrawCall::Indirect { range, count, max, .. } if (1..=limit).contains(&max) => {
                (range.address, range.stride, count.address, max, 0)
            }
            _ => {
                STREAM_STATS.fb_limit.fetch_add(1, Relaxed);
                return None;
            }
        };
        let bytes = u64::from(layout.group_bytes());
        let needed = known_groups(&call).checked_mul(bytes)?;
        if bytes == 0 || needed > size {
            STREAM_STATS.fb_size.fetch_add(1, Relaxed);
            return None;
        }
        let mut reserved = needed;
        self.split_streams();
        if let Some(stream) = self.batch.as_ref().and_then(|b| b.streams.as_ref()) {
            // Do not inflate `reserved` with alignment padding for indirect draws (`needed == 0`);
            // rows stay in original order (see `write_table`) and `BatchLimit` bounds indirect demand.
            let end = if needed == 0 {
                stream.reserved
            } else {
                stream.reserved.checked_next_multiple_of(bytes)?.checked_add(needed)?
            };
            if end > size {
                STREAM_STATS.fl_room.fetch_add(1, Relaxed);
                self.run_streams();
            } else if stream.rows + max > limit {
                STREAM_STATS.fl_limit.fetch_add(1, Relaxed);
                self.run_streams();
            } else if !self.stream_rows.holds(max) {
                STREAM_STATS.fl_wrap.fetch_add(1, Relaxed);
                self.run_streams();
            } else {
                reserved = end;
            }
        }
        let stats = stats_block(Records::Mesh);
        if stats == 0 || kernels::bound(Kernel::MeshRegions).is_none() || !self.open_batch() {
            return None;
        }
        let mut rows = std::mem::take(&mut self.stream_rows);
        let taken = rows.take(max, || {
            const ROWS: usize = StreamRows::SLAB_ROWS as usize;
            let table = self.alloc_list_upload(super::Writer::Cpu, ROWS * size_of::<kernels::RegionArgs>(), 16);
            let records = self.gpu_output(ROWS * kernels::STREAM_RECORD as usize);
            (table != 0 && records != 0).then_some((table, records))
        });
        self.stream_rows = rows;
        let (table, records) = taken?;
        if let Some(place) = self.batch.as_mut().and_then(|batch| batch.place.as_mut()) {
            place.uses.add(source, stride * u64::from(max - 1) + 12, Units::COMPUTE, false);
            if count != 0 {
                place.uses.add(count, 4, Units::COMPUTE, false);
            }
        }
        // A batch's later draws take the rows right after its first, or it would have run above.
        let streams = self.batch.as_mut()?.streams.get_or_insert_with(|| Streams {
            table,
            records,
            rows: 0,
            size: size as u32,
            steps: address + size,
            reserved: 0,
            has_compact: false,
            direct_only: true,
            draws: self.stream_rows.take_draws(),
            region_args: self.stream_rows.take_region_args(),
        });
        streams.reserved = reserved;
        let compact = layout.compact_prims();
        streams.has_compact |= compact;
        streams.direct_only &= direct_groups != 0;
        let first = streams.rows;
        streams.rows += max;
        for index in 0..max {
            let row = first + index;
            let args = kernels::RegionArgs {
                source: to_gpu_va(source + stride * u64::from(index)),
                destination: to_gpu_va(streams.record(row)),
                count: to_gpu_va(count),
                stats: to_gpu_va(stats),
                index,
                vertices: layout.record_vertices(),
                group_bytes: layout.group_bytes(),
                pad: u32::from(compact),
            };
            streams.region_args.push(args);
        }
        let shader = stage.shader();
        if let Some(previous) = streams.draws.last_mut()
            && previous.shader == shader && previous.steps == steps && previous.words == *words
            && previous.direct_groups == direct_groups
        {
            previous.rows.end = streams.rows;
        } else {
            streams.draws.push(StreamDraw {
                program,
                shader,
                steps,
                indirect: stage.indirect().then(|| Arc::clone(stage)),
                words: *words,
                rows: first..streams.rows,
                direct_groups,
            });
        }
        Some((streams.record(first), max))
    }

    pub(super) fn mesh_records(&mut self, va: u64, stride: u32, max: u32, count_va: u64) -> Option<u64> {
        let from = Source::of(va, stride, max, count_va);
        self.record_rows((Kernel::MeshRecords, Records::Mesh), (12 * max as usize, 16), max, from, |destination, stats| kernels::MeshArgs {
            source: to_gpu_va(va),
            destination,
            count: to_gpu_va(count_va),
            stats,
            stride,
            max,
            most: kernels::MESH_GROUPS,
            grid_rows: 0,
        })
    }
}

#[derive(Clone, Copy)]
struct Source {
    va: u64,
    stride: u64,
    max: u32,
    count: u64,
}

impl Source {
    fn of(va: u64, stride: u32, max: u32, count: u64) -> Self {
        Self { va, stride: u64::from(stride), max, count }
    }
}

fn record_args(va: u64, count_va: u64, stride: u32, max: u32, words: u32, pad: u32) -> impl FnOnce(u64, u64) -> kernels::RecordArgs {
    move |destination, stats| kernels::RecordArgs {
        source: to_gpu_va(va),
        destination,
        count: to_gpu_va(count_va),
        stats,
        stride,
        max,
        words,
        pad,
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Records {
    Dispatch,
    Single,
    Mesh,
    Draw,
    Indexed,
}

const KINDS: [(&str, &[&str]); 5] = [
    ("dispatch (2)", &["x", "y", "z"]),
    ("single dispatch (105)", &["x", "y", "z"]),
    ("mesh dispatch (10)", &["x", "y", "z"]),
    ("draw (0)", &["vertices", "instances", "first vertex", "first instance"]),
    ("indexed draw (1)", &["indices", "instances", "first index", "base vertex", "first instance"]),
];

const WIDE: [&str; 5] = ["y or z not 1", "y or z not 1", "y or z not 1 (run as 1)", "instances capped", "instances capped"];

const BANDS: usize = 4;
const _: () = assert!(kernels::stat::VISIBLE + 2 * (BANDS - 1) < kernels::stat::ODD_AT);
static DIRECT: [[std::sync::atomic::AtomicU8; BANDS]; 2] =
    [const { [const { std::sync::atomic::AtomicU8::new(0) }; BANDS] }; 2];

fn direct_for_now(kind: usize, band: usize) -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    let skip = &DIRECT[kind - Records::Draw as usize][band];
    skip.load(Relaxed) != 0 && skip.try_update(Relaxed, Relaxed, |v| v.checked_sub(1)).is_ok()
}

fn density(kind: usize, block: &[u32], before: &[u32]) {
    use kernels::stat;
    use super::super::sends::{self, Note};
    use std::sync::atomic::Ordering::Relaxed;
    let Some(card) = pengvin_core::gpu::nvidia::plan() else { return };
    let minimum: [u64; BANDS] = if card.memory_bound() { [50, 33, 25, 60] } else { [33, 25, 16, 50] };
    for (band, required) in minimum.into_iter().enumerate() {
        let delta = |index: usize| u64::from(block[index].wrapping_sub(before[index]));
        let candidates = delta(stat::CANDIDATES + 2 * band);
        let visible = delta(stat::VISIBLE + 2 * band);
        if candidates == 0 && visible == 0 {
            continue;
        }
        sends::count(Note::Checked, candidates);
        sends::count(Note::Visible, visible);
        pengvin_probe::count!("d3d12x: indirect draws checked on the card", candidates as u32);
        pengvin_probe::count!("d3d12x: indirect draws kept on the card", visible as u32);
        if candidates >= visible {
            let dense = (candidates - visible) * 100 < required * candidates;
            DIRECT[kind - Records::Draw as usize][band].store(if dense { 31 } else { 0 }, Relaxed);
        }
    }
}

static STATS: backend::UnifiedArena = backend::UnifiedArena::new(false, 4096);

pub(super) fn stats_block(kind: Records) -> u64 {
    static BLOCKS: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let bytes = 4 * kernels::stat::WORDS;
    let base = *BLOCKS.get_or_init(|| match STATS.alloc(bytes * KINDS.len(), 16) {
        Some(at) => {
            for k in 0..KINDS.len() {
                unsafe { std::ptr::write_volatile((at + k * bytes) as *mut [u32; kernels::stat::WORDS], [0; kernels::stat::WORDS]) };
            }
            at as u64
        }
        None => 0,
    });
    if base == 0 { 0 } else { base + (kind as usize * bytes) as u64 }
}

fn read_stats() -> Option<[[u32; kernels::stat::WORDS]; 5]> {
    let base = stats_block(Records::Dispatch);
    (base != 0).then(|| {
        std::array::from_fn(|k| unsafe {
            std::ptr::read_volatile((base as usize + k * 4 * kernels::stat::WORDS) as *const [u32; kernels::stat::WORDS])
        })
    })
}

fn record_text(block: &[u32; kernels::stat::WORDS], at: usize, first: usize, n: usize) -> String {
    let address = u64::from(block[at]) | u64::from(block[at + 1]) << 32;
    let words = block[first..first + n].iter().map(|w| format!("{w:#x}")).collect::<Vec<_>>().join(", ");
    format!("[{words}] at {address:#x}")
}

fn kind_text(k: usize, block: &[u32; kernels::stat::WORDS]) -> String {
    use kernels::stat;
    let (name, words) = KINDS[k];
    let odd = if block[stat::WIDE] == 0 && block[stat::REFUSED] == 0 {
        String::from("none odd")
    } else {
        format!("last odd {}", record_text(block, stat::ODD_AT, stat::ODD, words.len()))
    };
    format!("indirect {name}: {} {}, {} refused; {odd}", block[stat::WIDE], WIDE[k], block[stat::REFUSED])
}

pub(crate) fn report_refused() {
    use kernels::stat;
    use pengvin_probe::Mutex;
    static TOLD: Mutex<Option<[[u32; stat::WORDS]; 5]>> = Mutex::new(None);
    let Some(blocks) = read_stats() else {
        return;
    };
    let mut told = TOLD.lock().unwrap_or_else(|e| e.into_inner());
    let before = told.unwrap_or([[0; stat::WORDS]; 5]);
    *told = Some(blocks);
    drop(told);
    let mesh = Records::Mesh as usize;
    let dropped = blocks[mesh][stat::DROPPED].wrapping_sub(before[mesh][stat::DROPPED]);
    let wanted = blocks[mesh][stat::WANTED];
    // SAFETY: `read_stats` read this word. A batch that writes it in between is told a frame late or not at all.
    unsafe { std::ptr::write_volatile((stats_block(Records::Mesh) as *mut u32).add(stat::WANTED), 0) };
    static LIMIT: Mutex<BatchLimit> = Mutex::new(BatchLimit::new());
    let mut limit = LIMIT.lock().unwrap_or_else(|e| e.into_inner());
    let room = backend::initialized().and_then(|vk| vk.mesh_stream_bytes()).map_or(0, |bytes| (bytes / kernels::WANTED_UNIT) as u32);
    limit.frame(wanted, room, dropped != 0);
    BATCH_DRAWS.store(limit.draws, std::sync::atomic::Ordering::Relaxed);
    if dropped != 0 {
        let mib = |units: u32| (u64::from(units) * kernels::WANTED_UNIT) >> 20;
        tracing::warn!("{dropped} mesh groups did not fit the mesh stream and were not drawn: a batch asked for {} MiB of {}, and now holds {} draws", mib(wanted), mib(room), limit.draws);
    }
    let batch_draws_limit = limit.draws;
    drop(limit);
    {
        use std::sync::atomic::Ordering::Relaxed;
        let frames = STREAM_STATS.frames.fetch_add(1, Relaxed) + 1;
        if frames % 300 == 0 {
            let batches = STREAM_STATS.batches.swap(0, Relaxed);
            let draws = STREAM_STATS.draws.swap(0, Relaxed);
            let rows = STREAM_STATS.rows.swap(0, Relaxed);
            let binds = STREAM_STATS.binds.swap(0, Relaxed);
            let binds_saved = STREAM_STATS.binds_saved.swap(0, Relaxed);
            let fb_memory = STREAM_STATS.fb_memory.swap(0, Relaxed);
            let fb_stats = STREAM_STATS.fb_stats.swap(0, Relaxed);
            let fb_pred = STREAM_STATS.fb_pred.swap(0, Relaxed);
            let fb_limit = STREAM_STATS.fb_limit.swap(0, Relaxed);
            let fb_size = STREAM_STATS.fb_size.swap(0, Relaxed);
            let fl_room = STREAM_STATS.fl_room.swap(0, Relaxed);
            let fl_limit = STREAM_STATS.fl_limit.swap(0, Relaxed);
            let fl_wrap = STREAM_STATS.fl_wrap.swap(0, Relaxed);
            if batches != 0 || fb_memory != 0 || fb_stats != 0 || fb_pred != 0 || fb_limit != 0 || fb_size != 0 {
                tracing::info!(
                    batches,
                    draws,
                    rows,
                    binds,
                    binds_saved,
                    fb_memory,
                    fb_stats,
                    fb_pred,
                    fb_limit,
                    fb_size,
                    fl_room,
                    fl_limit,
                    fl_wrap,
                    batch_draws_limit,
                    wanted_mib = (u64::from(wanted) * kernels::WANTED_UNIT) >> 20,
                    room_mib = (u64::from(room) * kernels::WANTED_UNIT) >> 20,
                    "stats: mesh_stream"
                );
            }
        }
    }
    for (k, (block, was)) in blocks.iter().zip(&before).enumerate() {
        if k >= Records::Draw as usize {
            density(k, block, was);
        }
        let refused = block[stat::REFUSED].wrapping_sub(was[stat::REFUSED]);
        let capped = if k >= Records::Draw as usize { block[stat::WIDE].wrapping_sub(was[stat::WIDE]) } else { 0 };
        if refused != 0 || capped != 0 {
            tracing::error!("{refused} records refused, {capped} capped since the last frame; {}", kind_text(k, block));
        }
    }
}

fn buffer_address(resource: This, offset: u64) -> u64 {
    resource::made(resource).map_or(0, |m| if m.address == 0 { 0 } else { m.address + offset })
}

pub(super) extern "win64" fn begin_query(this: This, heap: This, kind: u32, index: u32) {
    let l = boxes::held(this);
    if kind > QUERY_BINARY_OCCLUSION {
        l.settle();
    }
    if l.cmd != 0 {
        l.begin_query(heap, kind, index);
    }
}

pub(super) extern "win64" fn end_query(this: This, heap: This, kind: u32, index: u32) {
    let l = boxes::held(this);
    if kind > QUERY_BINARY_OCCLUSION {
        l.settle();
    }
    if l.cmd != 0 {
        l.end_query(heap, kind, index);
    }
}

pub(super) extern "win64" fn resolve_queries(
    this: This,
    heap: This,
    kind: u32,
    start: u32,
    n: u32,
    dst: This,
    offset: u64,
) {
    list(this).resolve_queries(heap, kind, start, n, buffer_address(dst, offset));
}

pub(super) extern "win64" fn predication(this: This, buffer: This, offset: u64, op: u32) {
    list(this).set_predicate(buffer_address(buffer, offset), op);
}

pub(super) extern "win64" fn execute_bundle(_this: This, _bundle: This) {
    warn_once!("ExecuteBundle is not supported: the bundle's commands are not run");
}

pub(super) extern "win64" fn wait32(this: This, at: u64, func: u32, reference: u32, mask: u32, _flags: u32) {
    super::settled(this).wait_memory(at, func, u64::from(reference), u64::from(mask), false);
}

pub(super) extern "win64" fn wait64(this: This, at: u64, func: u32, reference: u64, _flags: u32) {
    super::settled(this).wait_memory(at, func, reference, u64::MAX, true);
}

const fn can_wait_memory_on_card(provider: crate::vk::host::ProviderFacts, wide: bool) -> bool {
    if wide { provider.wide_memory_waits_on_card } else { provider.memory_waits_on_card }
}

pub(super) fn record_chunk(
    fns: &backend::DrawCommands,
    layout: backend::VkPipelineLayout,
    cmd: VkCommandBuffer,
    at: u64,
    n: u32,
    packed: bool,
    [x, y, shift]: [u32; 3],
) {
    let [low, high] = super::halves(at);
    let push = [low, high, n, shift];
    super::record_push(fns, layout, cmd, 0, &push[..if packed { 4 } else { 2 }]);
    super::marked(cmd, InternalSite::TabledRecords, || unsafe { (fns.cmd_dispatch)(cmd, x, y, 1) });
}

#[inline]
pub(super) fn record_grid(n: u32, max: u32, parallel: bool, packed: bool) -> [u32; 3] {
    if parallel {
        [n.div_ceil(8), 1, 0]
    } else if packed {
        let (groups, shift) = kernels::packed_grid(n, max);
        [groups, 1, shift]
    } else {
        [max.div_ceil(64), n, 0]
    }
}

const fn valid_memory_wait(at: u64, func: u32, recording: bool) -> bool {
    func >= 2 && func <= 7 && at != 0 && recording
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CpuWaitOutcome {
    Taken,
    Unaligned,
    CutUnavailable,
}

fn cpu_memory_wait(gate: Option<crate::d3d12x::queue::Gate>, take: impl FnOnce(crate::d3d12x::queue::Gate)->bool) -> CpuWaitOutcome {
    match gate {
        None => CpuWaitOutcome::Unaligned,
        Some(gate) if take(gate) => CpuWaitOutcome::Taken,
        Some(_) => CpuWaitOutcome::CutUnavailable,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MemoryWaitRoute {
    Cpu,
    Card,
    Refuse(&'static str),
}

const fn memory_wait_route(cpu: CpuWaitOutcome, provider: Option<crate::vk::host::ProviderFacts>, wide: bool) -> MemoryWaitRoute {
    if matches!(cpu,CpuWaitOutcome::Taken) {
        return MemoryWaitRoute::Cpu;
    }
    match provider {
        Some(provider) if can_wait_memory_on_card(provider, wide) => MemoryWaitRoute::Card,
        Some(_) => MemoryWaitRoute::Refuse(match cpu {
            CpuWaitOutcome::Unaligned => "unaligned CPU gate; host lacks required card memory wait",
            CpuWaitOutcome::CutUnavailable => "CPU gate cut unavailable; host lacks required card memory wait",
            CpuWaitOutcome::Taken => unreachable!(),
        }),
        None => MemoryWaitRoute::Refuse(match cpu {
            CpuWaitOutcome::Unaligned => "unaligned CPU gate; Vulkan backend unavailable",
            CpuWaitOutcome::CutUnavailable => "CPU gate cut unavailable; Vulkan backend unavailable",
            CpuWaitOutcome::Taken => unreachable!(),
        }),
    }
}

/// Only successful driver recording may notify the GPU-wait tracker and continue.
fn finish_card_memory_wait<E: std::fmt::Display>(recorded: Result<(), E>, notify: impl FnOnce(), at: u64, func: u32, reference: u64, mask: u64, wide: bool, kind: u32) {
    match recorded {
        Ok(()) => notify(),
        Err(why) => refuse_memory_wait(at, func, reference, mask, wide, kind, why),
    }
}

/// Open an independent nonblocking writer to the *same* stderr pipe/FIFO. Never use dup/fcntl
/// F_SETFL: those would change the open-file description shared by other threads/processes.
/// Do not write to regular files/TTYs here: O_NONBLOCK is not a guaranteed bound for those.
fn terminal_diagnostic_pipe(path: &std::ffi::CStr) -> Option<std::os::fd::OwnedFd> {
    use std::os::fd::{FromRawFd, AsRawFd};
    // SAFETY: zeroed stat structs are valid outputs; open has no O_CREAT argument. The new fd,
    // when valid, is independently owned and closes on every return from this helper.
    unsafe {
        let mut original:libc::stat=std::mem::zeroed();
        if libc::fstat(libc::STDERR_FILENO,&mut original)!=0 || original.st_mode&libc::S_IFMT!=libc::S_IFIFO { return None; }
        let fd=libc::open(path.as_ptr(),libc::O_WRONLY|libc::O_NONBLOCK|libc::O_CLOEXEC|libc::O_NOCTTY);
        if fd<0 { return None; }
        let fd=std::os::fd::OwnedFd::from_raw_fd(fd);
        let mut opened:libc::stat=std::mem::zeroed();
        if libc::fstat(fd.as_raw_fd(),&mut opened)!=0 || opened.st_mode&libc::S_IFMT!=libc::S_IFIFO ||
            (original.st_dev,original.st_ino)!=(opened.st_dev,opened.st_ino) { return None; }
        let flags=libc::fcntl(fd.as_raw_fd(),libc::F_GETFL);
        if flags<0 || flags&libc::O_NONBLOCK==0 { return None; }
        Some(fd)
    }
}

struct TerminalDiagnostic { bytes:[u8;512], len:usize }
impl std::fmt::Write for TerminalDiagnostic {
    fn write_str(&mut self,s:&str)->std::fmt::Result {
        let n=s.len().min(self.bytes.len()-self.len);
        self.bytes[self.len..self.len+n].copy_from_slice(&s.as_bytes()[..n]);
        self.len+=n;
        Ok(())
    }
}

fn emit_terminal_diagnostic(at:u64,func:u32,reference:u64,mask:u64,wide:bool,kind:u32,reason:impl std::fmt::Display) {
    use std::{fmt::Write,os::fd::AsRawFd};
    let Some(fd)=terminal_diagnostic_pipe(c"/proc/self/fd/2") else { return; };
    let mut message=TerminalDiagnostic{bytes:[0;512],len:0};
    let _=writeln!(message,"PENGVIN_MEMORY_WAIT_UNREPRESENTABLE: at={at:#x} func={func} reference={reference:#x} mask={mask:#x} wide={wide} kind={kind}: {reason}");
    // A reader may vanish after reopen. Block SIGPIPE only on this terminal thread, avoiding
    // signal death instead of exit(1). The process terminates immediately after this helper.
    // SAFETY: valid sigset storage; pthread_sigmask is thread-local. No shared fd flags mutate.
    unsafe {
        let mut mask:libc::sigset_t=std::mem::zeroed();
        if libc::sigemptyset(&mut mask)!=0 || libc::sigaddset(&mut mask,libc::SIGPIPE)!=0 ||
            libc::pthread_sigmask(libc::SIG_BLOCK,&mask,std::ptr::null_mut())!=0 { return; }
        // Exactly one <=512 byte nonblocking pipe write, below Linux PIPE_BUF. Full pipe, no
        // reader, EINTR, or any error: drop the optional diagnostic; never wait/retry.
        let _=libc::write(fd.as_raw_fd(),message.bytes.as_ptr().cast(),message.len);
    }
}

/// WaitMemory has a void guest ABI; dropping its list or returning would allow later Execute/Signal
/// to pass the unrepresented dependency. Stop rather than inventing a CPU read or GPU spin.
/// Normal exit joins Vulkan workers (fence watcher, list resetter, image memory), possibly needing
/// locks held by the recording thread. Skip those handlers and any unsafe/blocking diagnostics.
#[cold]
fn refuse_memory_wait(at: u64, func: u32, reference: u64, mask: u64, wide: bool, kind: u32, reason: impl std::fmt::Display) -> ! {
    emit_terminal_diagnostic(at,func,reference,mask,wide,kind,reason);
    // SAFETY: _exit terminates the whole process without atexit joins or guest ABI unwind.
    unsafe { libc::_exit(1) }
}

#[cfg(test)]
mod fail_closed_wait_tests {
    use super::*;
    use crate::d3d12x::queue::Gate;
    use crate::vk::host::ProviderFacts;

    fn provider(narrow: bool, wide: bool) -> ProviderFacts {
        ProviderFacts { memory_waits_on_card:narrow, wide_memory_waits_on_card:wide, rect_lists_on_card:false, quad_mask_on_card:false, shows_device_memory:false }
    }

    #[test]
    fn valid_waits_preserve_supported_routes_and_refuse_unrepresentable_dependencies() {
        for func in 0..=9 {
            for (at, recording) in [(0,false),(0,true),(0x1000,false),(0x1000,true),(0x1004,true),(0x1002,true)] {
                assert_eq!(valid_memory_wait(at,func,recording), (2..=7).contains(&func)&&at!=0&&recording);
            }
        }
        let narrow=provider(true,false); // GFX10.1
        let both=provider(true,true);
        let neither=provider(false,false);
        for wide in [false,true] {
            for at in [0x1000,0x1004,0x1002] {
                let gate=Gate::new(at,3,1,u64::MAX,wide);
                assert_eq!(gate.is_some(),at % (if wide {8}else{4})==0);
                for cpu_taken in [false,true] {
                    if cpu_taken && gate.is_none() { continue; }
                    for caps in [None,Some(narrow),Some(both),Some(neither)] {
                        let mut called=0;
                        let cpu=cpu_memory_wait(gate, |_| { called+=1; cpu_taken });
                        assert_eq!(called,usize::from(gate.is_some()));
                        assert_eq!(cpu,if gate.is_none(){CpuWaitOutcome::Unaligned}else if cpu_taken{CpuWaitOutcome::Taken}else{CpuWaitOutcome::CutUnavailable});
                        let route=memory_wait_route(cpu,caps,wide);
                        if cpu_taken {assert_eq!(route,MemoryWaitRoute::Cpu);}
                        else if caps.is_some_and(|p| if wide {p.wide_memory_waits_on_card}else{p.memory_waits_on_card}) {assert_eq!(route,MemoryWaitRoute::Card);}
                        else {assert!(matches!(route,MemoryWaitRoute::Refuse(_)));}
                    }
                }
            }
        }
    }


    #[test]
    fn card_memory_wait_success_notifies_once() {
        let mut notified=0;
        finish_card_memory_wait(Ok::<(),&str>(()),||notified+=1,0x1000,3,1,u64::MAX,false,0);
        assert_eq!(notified,1);
    }

    static BLOCKED_WORKER: std::sync::Mutex<Option<std::thread::JoinHandle<()>>> = std::sync::Mutex::new(None);

    extern "C" fn join_worker_at_exit() {
        eprintln!("UNSAFE_ATEXIT_JOIN_ENTERED");
        if let Some(worker)=BLOCKED_WORKER.lock().unwrap().take() { let _=worker.join(); }
    }

    #[test]
    fn terminal_wait_refusal_exits_with_stable_diagnostic() {
        use std::{io::{Read,Write},os::fd::AsRawFd};
        const CHILD: &str = "PENGVIN_TEST_UNREPRESENTABLE_MEMORY_WAIT_CHILD";
        if let Some(mode)=std::env::var_os(CHILD) {
            let (ready_tx,ready_rx)=std::sync::mpsc::sync_channel(0);
            let worker=std::thread::spawn(move || {
                ready_tx.send(()).unwrap();
                loop { std::thread::park(); }
            });
            ready_rx.recv().unwrap();
            *BLOCKED_WORKER.lock().unwrap()=Some(worker);
            // SAFETY: static C-ABI callback. Ordinary exit would join the permanently parked worker.
            assert_eq!(unsafe{libc::atexit(join_worker_at_exit)},0);
            if mode=="driver" {
                let cpu=cpu_memory_wait(Gate::new(0x1004,3,0x100,u64::MAX,true), |_| panic!("unaligned gate must not call CPU taker"));
                assert_eq!(memory_wait_route(cpu,Some(provider(true,true)),true),MemoryWaitRoute::Card);
                finish_card_memory_wait(Err("injected cmd_wait_memory failure"),||eprintln!("UNSAFE_GPU_WAIT_NOTIFY_OR_FALLBACK_DIAGNOSTIC"),0x1004,3,0x100,u64::MAX,true,0);
                eprintln!("UNSAFE_EXECUTE_SIGNAL_AFTER_WAIT");
                std::process::exit(9);
            }
            if mode=="saturated" {
                let flags=unsafe{libc::fcntl(libc::STDERR_FILENO,libc::F_GETFL)};
                assert!(flags>=0 && flags&libc::O_NONBLOCK==0,"test requires blocking stderr");
                let fd=terminal_diagnostic_pipe(c"/proc/self/fd/2").expect("independent nonblocking stderr");
                assert_eq!(unsafe{libc::fcntl(libc::STDERR_FILENO,libc::F_GETFL)},flags);
                assert!(terminal_diagnostic_pipe(c"/proc/self/nonexistent-stderr").is_none());
                assert!(terminal_diagnostic_pipe(c"/proc/self/fd/1").is_none(),"must reject wrong pipe identity");
                let data=[b'x';4096];
                let mut n=0usize;
                for size in [4096,1]{
                    loop{
                        let written=unsafe{libc::write(fd.as_raw_fd(),data.as_ptr().cast(),size)};
                        if written<0{
                            assert_eq!(std::io::Error::last_os_error().raw_os_error(),Some(libc::EAGAIN));
                            break;
                        }
                        assert!(written>0);
                        n+=written as usize;
                    }
                }
                assert!(n>0);
                assert_eq!(unsafe{libc::fcntl(libc::STDERR_FILENO,libc::F_GETFL)},flags);
                println!("FILLED_BLOCKING_STDERR {n}");
                std::io::stdout().flush().unwrap();
            }
            if mode=="closed_reader" {
                // Parent drops the stderr read end before releasing this barrier.
                let mut ready=[0u8;1];
                std::io::stdin().read_exact(&mut ready).unwrap();
                assert_eq!(ready,[1]);
                unsafe{libc::signal(libc::SIGPIPE,libc::SIG_DFL);}
                // Anonymous-pipe reopen may succeed without a reader: the write must then
                // safely handle EPIPE rather than letting SIGPIPE replace our exit status.
                println!("CLOSED_READER_READY");std::io::stdout().flush().unwrap();
            }
            if matches!(mode.to_str(),Some("unsupported_stderr"|"regular_stderr")) {
                assert!(terminal_diagnostic_pipe(c"/proc/self/fd/2").is_none());
                println!("UNSUPPORTED_STDERR_READY");std::io::stdout().flush().unwrap();
            }
            let at=if mode=="failed_cut"{0x1000}else{0x1004};
            let mut called=0;
            let cpu=cpu_memory_wait(Gate::new(at,3,0x100,u64::MAX,true), |_| {called+=1;false});
            assert_eq!(called,usize::from(at%8==0));
            match memory_wait_route(cpu,Some(provider(true,false)),true){
                MemoryWaitRoute::Refuse(reason)=>refuse_memory_wait(at,3,0x100,u64::MAX,true,0,reason),
                _=>panic!("unrepresentable predecessor continued"),
            }
        }
        let name=format!("{}::terminal_wait_refusal_exits_with_stable_diagnostic",module_path!().split_once("::").unwrap().1);
        for mode in ["unsupported","failed_cut","driver","saturated","closed_reader","unsupported_stderr","regular_stderr"] {
            let start=std::time::Instant::now();
            let mut cmd=std::process::Command::new(std::env::current_exe().unwrap());
            cmd.args(["--exact",&name,"--nocapture"]).env(CHILD,mode)
                .stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped());
            let regular_path=std::env::temp_dir().join(format!("pengvin-wait-stderr-{}-{}",std::process::id(),std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
            cmd.stderr(if mode=="regular_stderr" {
                std::process::Stdio::from(std::fs::OpenOptions::new().create_new(true).write(true).open(&regular_path).unwrap())
            }else if mode=="unsupported_stderr" {std::process::Stdio::null()}else{std::process::Stdio::piped()});
            let mut child=cmd.spawn().unwrap();
            if mode=="closed_reader" {
                drop(child.stderr.take());
                child.stdin.take().unwrap().write_all(&[1]).unwrap();
            }
            loop {
                if child.try_wait().unwrap().is_some() { break; }
                if start.elapsed()>std::time::Duration::from_secs(5) {
                    let _=child.kill(); let _=child.wait();
                    panic!("terminal wait refusal hung with active worker: {mode}");
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            // In the saturated case this is the FIRST read: no reader consumed pipe bytes before exit.
            let child=child.wait_with_output().unwrap();
            assert_eq!(child.status.code(),Some(1),"{mode}");
            let stderr=String::from_utf8_lossy(&child.stderr);
            let stdout=String::from_utf8_lossy(&child.stdout);
            if mode=="regular_stderr" {
                let redirected=std::fs::read(&regular_path).unwrap();
                std::fs::remove_file(&regular_path).unwrap();
                assert!(redirected.is_empty(),"unsafe terminal diagnostic was written to regular file");
            }
            if matches!(mode,"unsupported"|"failed_cut"|"driver"){
                assert_eq!(stderr.matches("PENGVIN_MEMORY_WAIT_UNREPRESENTABLE").count(),1);
                assert!(stderr.contains(if mode=="failed_cut"{"at=0x1000"}else{"at=0x1004"})&&stderr.contains("wide=true"));
                assert!(stderr.contains(match mode {"driver"=>"injected cmd_wait_memory failure","failed_cut"=>"CPU gate cut unavailable",_=>"unaligned CPU gate"}));
                assert!(!stderr.contains("it waits on the GPU"),"terminal predecessor must not log normal fallback");
            }else{
                assert_eq!(stderr.matches("PENGVIN_MEMORY_WAIT_UNREPRESENTABLE").count(),0);
                if mode=="saturated"{
                    assert!(stdout.contains("FILLED_BLOCKING_STDERR") && !stderr.is_empty() && stderr.bytes().all(|b|b==b'x'));
                }else if mode=="closed_reader"{assert!(stdout.contains("CLOSED_READER_READY"));}
                else{assert!(stdout.contains("UNSUPPORTED_STDERR_READY"));}
            }
            for marker in ["UNSAFE_ATEXIT_JOIN_ENTERED","UNSAFE_GPU_WAIT_NOTIFY","UNSAFE_EXECUTE_SIGNAL_AFTER_WAIT"]{
                assert!(!stderr.contains(marker)&&!stdout.contains(marker),"{mode}: {marker}");
            }
            eprintln!("{mode}: terminal status=1 elapsed_ms={}",start.elapsed().as_millis());
        }
    }

    #[test]
    fn unsupported_wait_cannot_release_consumer_before_producer() {
        // An aligned 64-bit gate may fail to cut; an unaligned one cannot be constructed.
        // In both cases GFX10.1 cannot represent it on the card. Neither may return success.
        let gfx10_1=provider(true,false);
        for at in [0x1000,0x1004] {
            assert!(valid_memory_wait(at,3,true));
            let mut called=0;
            let cpu=cpu_memory_wait(Gate::new(at,3,1,u64::MAX,true), |_| { called+=1; false });
            assert_eq!(called,usize::from(at%8==0));
            let reason=if at%8==0 {"CPU gate cut unavailable; host lacks required card memory wait"}else{"unaligned CPU gate; host lacks required card memory wait"};
            assert_eq!(memory_wait_route(cpu,Some(gfx10_1),true),MemoryWaitRoute::Refuse(reason));
        }
        // Positive controls: successful CPU gate or supported 32-bit card route.
        assert_eq!(memory_wait_route(CpuWaitOutcome::Taken,Some(gfx10_1),true),MemoryWaitRoute::Cpu);
        assert_eq!(memory_wait_route(CpuWaitOutcome::CutUnavailable,Some(gfx10_1),false),MemoryWaitRoute::Card);
    }
}

fn run_each(cmd: VkCommandBuffer, vk: &backend::VkBackend, run: &[Recorded], grids: bool) {
    let bound = if grids { kernels::bound(Kernel::MeshGrid) } else { run.first().and_then(|r| kernels::bound(r.kernel)) };
    let Some(kernel) = bound else {
        return;
    };
    kernel.bind(vk, cmd);
    for r in run {
        super::push_words(vk, cmd, 0, &r.args);
        super::marked(cmd, InternalSite::BatchRecords, || unsafe { (vk.ctx.dev.cmd_dispatch)(cmd, r.max.div_ceil(64), 1, 1) });
    }
}

struct ClockPoolCache {
    free: Vec<VkQueryPool>,
    cap: usize,
}

impl ClockPoolCache {
    const fn new(cap: usize) -> Self {
        Self { free: Vec::new(), cap }
    }

    fn take(&mut self) -> Option<VkQueryPool> {
        self.free.pop()
    }

    fn give(&mut self, pool: VkQueryPool) -> Option<VkQueryPool> {
        if self.free.len() < self.cap {
            self.free.push(pool);
            None
        } else {
            Some(pool)
        }
    }
}

static CLOCK_POOLS: std::sync::Mutex<ClockPoolCache> =
    std::sync::Mutex::new(ClockPoolCache::new(MAX_FREE_CLOCK_POOLS));

struct HeldClockPool(VkQueryPool);

impl Drop for HeldClockPool {
    fn drop(&mut self) {
        if self.0 == 0 {
            return;
        }
        let overflow = CLOCK_POOLS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .give(self.0);
        if let Some(pool) = overflow
            && let Some(vk) = backend::initialized()
        {
            vk.destroy_query_pool(pool);
        }
    }
}

fn acquire_clock_pool(vk: &backend::VkBackend) -> Option<VkQueryPool> {
    if let Some(pool) = CLOCK_POOLS.lock().unwrap_or_else(|e| e.into_inner()).take() {
        vk.reset_query_pool(pool, CLOCK_POOL_SLOTS);
        return Some(pool);
    }
    vk.create_query_pool(backend::VK_QUERY_TYPE_TIMESTAMP, CLOCK_POOL_SLOTS, 0)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ClockWriteRefusal {
    NoAllocatorFamily,
    UnsupportedQueue,
    OutsideTitleMemory(u64),
    UnalignedForMarker(u64),
    UnalignedForQuery(u64),
    NoQueryPool,
}

impl std::fmt::Display for ClockWriteRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {
            Self::NoAllocatorFamily => f.write_str("command allocator has no Vulkan queue family"),
            Self::UnsupportedQueue => f.write_str("queue family does not support GPU timestamp copy"),
            Self::OutsideTitleMemory(dst) => write!(f, "GPU timestamp destination {dst:#x} lies outside title memory"),
            Self::UnalignedForMarker(addr) => write!(f, "GPU timestamp destination {addr:#x} is not 4-byte aligned"),
            Self::UnalignedForQuery(addr) => write!(f, "GPU timestamp destination {addr:#x} is not 8-byte aligned"),
            Self::NoQueryPool => f.write_str("could not allocate timestamp query pool"),
        }
    }
}

pub(super) enum ClockWriteOutcome {
    Written,
    SkippedInvalidDestination,
    Fallback(String),
}

pub(super) const fn arena_holds(origin: u64, span: u64, base: u64, dst: u64, len: u64) -> bool {
    let title_lo = crate::um::SPACE.0 as u64;
    let title_hi = crate::um::SPACE.1 as u64;
    let lo = if origin > title_lo { origin } else { title_lo };
    let hi = if span < title_hi { span } else { title_hi };
    if dst < lo {
        return false;
    }
    let Some(end) = dst.checked_add(len) else {
        return false;
    };
    end <= hi && base.checked_add(end).is_some()
}

/// Zero-overhead title-address-space validator for raw GPU destination writes.
/// A destination is valid only when `[dst, dst + len)` lies wholly inside the title's
/// address window. In particular, sign-extended or bit-47-set virtual addresses such as
/// `0x8000_0749_4000` / `0xffff_8000_0749_4000` are rejected before any raw CPG write.
#[inline]
pub(super) const fn title_destination_in_space(dst: u64, len: u64) -> bool {
    let title_lo = crate::um::SPACE.0 as u64;
    let title_hi = crate::um::SPACE.1 as u64;
    if dst < title_lo {
        return false;
    }
    match dst.checked_add(len) {
        Some(end) => end <= title_hi,
        None => false,
    }
}

/// Matches the destination check used by the timestamp-query fallback: the destination
/// must be in the title window, inside any provider arena span, and within the card's
/// rebased address space.
fn title_destination_valid(vk: &backend::VkBackend, dst: u64, len: u64) -> bool {
    if !title_destination_in_space(dst, len) {
        return false;
    }
    match vk.ctx.title_provider().ok().and_then(|p| p.arena()) {
        Some(arena) => arena_holds(arena.origin(), arena.span(), arena.base(), dst, len),
        None => {
            let mem = vk.ctx.host().title_memory();
            arena_holds(
                crate::um::SPACE.0 as u64,
                crate::um::SPACE.1 as u64,
                mem.card_base(),
                dst,
                len,
            ) && mem.holds(dst, len)
        }
    }
}

pub(super) fn clock_query_plan(
    queue_supports_query: bool,
    in_title_memory: bool,
    dst: u64,
    gpu_address: u64,
) -> Result<(), ClockWriteRefusal> {
    if !in_title_memory {
        return Err(ClockWriteRefusal::OutsideTitleMemory(dst));
    }
    if gpu_address == 0 || !gpu_address.is_multiple_of(4) {
        return Err(ClockWriteRefusal::UnalignedForMarker(gpu_address));
    }
    if !queue_supports_query {
        return Err(ClockWriteRefusal::UnsupportedQueue);
    }
    if !gpu_address.is_multiple_of(8) {
        return Err(ClockWriteRefusal::UnalignedForQuery(gpu_address));
    }
    Ok(())
}

/// Coalesces consecutive `(pool, slot)` entries into `(pool, first, count)` runs for
/// `vkCmdResetQueryPool`, splitting on pool changes or non-contiguous slot indices.
fn coalesce_query_resets(pending: &[PendingClock]) -> Vec<(VkQueryPool, u32, u32)> {
    let mut runs: Vec<(VkQueryPool, u32, u32)> = Vec::new();
    for entry in pending {
        if let Some(last) = runs.last_mut()
            && last.0 == entry.pool
            && last.1.checked_add(last.2) == Some(entry.slot)
        {
            last.2 += 1;
        } else {
            runs.push((entry.pool, entry.slot, 1));
        }
    }
    runs
}

/// Records a bottom-of-pipe 64-bit GPU timestamp write to `address` using a Vulkan timestamp
/// query slot (`vkCmdResetQueryPool` -> `vkCmdWriteTimestamp2` ->
/// `vkCmdCopyQueryPoolResultsToMemoryKHR`) followed by a transfer-write barrier.
///
/// # Safety
/// `cmd` must be recording outside a render pass on a graphics/compute queue family with
/// `timestampValidBits >= 64`; `(pool, slot)` must be a valid timestamp query slot exclusively
/// owned by `cmd`; `address` must be 8-byte aligned and valid for an 8-byte write with
/// `address_flags`.
unsafe fn record_clock_query(
    vk: &backend::VkBackend,
    cmd: VkCommandBuffer,
    pool: VkQueryPool,
    slot: u32,
    address: u64,
    address_flags: u32,
) {
    // SAFETY: caller guarantees `cmd` is recording outside a render pass and `(pool, slot)` is owned by `cmd`.
    unsafe { (vk.ctx.dev.cmd_reset_query_pool)(cmd, pool, slot, 1) };
    vk.write_timestamp(cmd, VK_PIPELINE_STAGE_2_ALL_COMMANDS_BIT, pool, slot);
    copy_clocks(vk, cmd, &[PendingClock { pool, slot, address }], address_flags);
}

fn copy_clocks(vk: &backend::VkBackend, cmd: VkCommandBuffer, pending: &[PendingClock], address_flags: u32) {
    super::host_barrier(cmd);
    barriers::emit(
        cmd,
        VK_PIPELINE_STAGE_2_ALL_COMMANDS_BIT,
        backend::VK_ACCESS_2_NONE,
        backend::VK_PIPELINE_STAGE_2_COPY_BIT,
        backend::VK_ACCESS_2_TRANSFER_WRITE_BIT,
    );
    for (idx, entry) in pending.iter().enumerate() {
        if pending[..idx].iter().any(|prev| prev.address == entry.address) {
            barriers::emit(
                cmd,
                backend::VK_PIPELINE_STAGE_2_COPY_BIT,
                backend::VK_ACCESS_2_TRANSFER_WRITE_BIT,
                backend::VK_PIPELINE_STAGE_2_COPY_BIT,
                backend::VK_ACCESS_2_TRANSFER_WRITE_BIT,
            );
        }
        let range = VkStridedDeviceAddressRange {
            address: entry.address,
            size: 8,
            stride: 8,
        };
        unsafe {
            (vk.fns.cmd_copy_query_results)(
                cmd,
                entry.pool,
                entry.slot,
                1,
                &range,
                address_flags,
                backend::VK_QUERY_RESULT_64_BIT | backend::VK_QUERY_RESULT_WAIT_BIT,
            );
        }
    }
    barriers::emit(
        cmd,
        backend::VK_PIPELINE_STAGE_2_COPY_BIT,
        backend::VK_ACCESS_2_TRANSFER_WRITE_BIT,
        backend::VK_PIPELINE_STAGE_2_ALL_TRANSFER_BIT
            | backend::VK_PIPELINE_STAGE_2_DRAW_INDIRECT_BIT
            | backend::VK_PIPELINE_STAGE_2_INDEX_INPUT_BIT
            | backend::VK_PIPELINE_STAGE_2_CONDITIONAL_RENDERING_BIT_EXT
            | barriers::PRE_RASTERIZATION_STAGE
            | backend::VK_PIPELINE_STAGE_2_FRAGMENT_SHADER_BIT
            | backend::VK_PIPELINE_STAGE_2_COMPUTE_SHADER_BIT,
        backend::VK_ACCESS_2_TRANSFER_READ_BIT
            | backend::VK_ACCESS_2_TRANSFER_WRITE_BIT
            | backend::VK_ACCESS_2_INDIRECT_COMMAND_READ_BIT
            | backend::VK_ACCESS_2_INDEX_READ_BIT
            | backend::VK_ACCESS_2_CONDITIONAL_RENDERING_READ_BIT_EXT
            | backend::VK_ACCESS_2_SHADER_READ_BIT
            | backend::VK_ACCESS_2_SHADER_STORAGE_READ_BIT
            | backend::VK_ACCESS_2_UNIFORM_READ_BIT,
    );
    super::host_barrier(cmd);
}

/// Copies deferred in-pass timestamp queries to title memory, synchronizes their visibility,
/// and resets the used query slots on the GPU timeline so subsequent command-buffer replays see
/// unavailable slots before `vkCmdWriteTimestamp2`.
///
/// # Safety
/// `cmd` must be recording outside a render pass on a graphics/compute queue family with
/// `timestampValidBits >= 64`; each entry's `(pool, slot)` must be a valid timestamp query slot
/// exclusively owned by `cmd` that was already written by `vkCmdWriteTimestamp2` in `cmd`; each
/// `address` must be 8-byte aligned and valid for an 8-byte transfer write with `address_flags`.
unsafe fn flush_clock_queries(
    vk: &backend::VkBackend,
    cmd: VkCommandBuffer,
    pending: &[PendingClock],
    address_flags: u32,
) {
    if pending.is_empty() {
        return;
    }
    copy_clocks(vk, cmd, pending, address_flags);
    for (pool, first, count) in coalesce_query_resets(pending) {
        // SAFETY: `cmd` is outside a render pass; `vkCmdResetQueryPool` establishes an implicit
        // execution dependency after the preceding copies and before any replay's timestamp writes.
        unsafe { (vk.ctx.dev.cmd_reset_query_pool)(cmd, pool, first, count) };
    }
}

impl CommandList {
    fn next_clock_slot(&mut self, vk: &backend::VkBackend) -> Option<Slot> {
        if let Some((pool, next)) = self.queries.clock_pool
            && next < CLOCK_POOL_SLOTS
        {
            self.queries.clock_pool = Some((pool, next + 1));
            return Some((pool, next));
        }
        let pool = acquire_clock_pool(vk)?;
        crate::d3d12x::sync::hold(self.cmd, HeldClockPool(pool));
        self.queries.clock_pool = Some((pool, 1));
        Some((pool, 0))
    }

    pub(super) fn flush_pending_clocks(&mut self, vk: &backend::VkBackend) {
        if self.queries.pending_clocks.is_empty() || self.cmd == 0 {
            self.queries.pending_clocks.clear();
            self.queries.told.clear();
            return;
        }
        let pending = std::mem::take(&mut self.queries.pending_clocks);
        let told = std::mem::take(&mut self.queries.told);
        // SAFETY: `close_pass` just ended dynamic rendering and closed active queries/predication;
        // every entry in `pending` was validated by `clock_query_plan`, written in `self.cmd` via
        // `vkCmdWriteTimestamp2`, and held by `self.cmd` via `sync::hold`.
        unsafe { flush_clock_queries(vk, self.cmd, &pending, backend::TITLE_ADDRESS) };
        self.dirty_stages.mark(barriers::DirtyStages::TRANSFER | barriers::DirtyStages::BUF_TRANSFER);
        self.plan_clocks(told);
    }

    /// Writes the GPU's 64-bit bottom-of-pipe clock to `dst`. Keeps the patched RADV `radv_um`
    /// timestamp tag path unchanged where supported, and falls back to a Vulkan timestamp query
    /// pool + `vkCmdCopyQueryPoolResultsToMemoryKHR` on stock Vulkan drivers (such as NVIDIA).
    pub(super) fn record_clock(
        &mut self,
        vk: &backend::VkBackend,
        dst: u64,
    ) -> ClockWriteOutcome {
        let in_title_memory = title_destination_valid(vk, dst, 8);
        if vk.ctx.clock_write() {
            if !in_title_memory {
                warn_once!(format!(
                    "skipping raw RADV clock write outside title memory: dst={dst:#x} op=radv_um.timestamp context=cmd_write_clock fast path"
                ));
                return ClockWriteOutcome::SkippedInvalidDestination;
            }
            if let Err(why) = vk.ctx.cmd_write_clock(self.cmd, dst) {
                return ClockWriteOutcome::Fallback(why.to_string());
            }
            return ClockWriteOutcome::Written;
        }
        let (supports_query, address, missing_family) = if !in_title_memory {
            (false, 0, false)
        } else {
            let address = to_gpu_va(dst);
            match allocator(self.allocator).and_then(|a| a.family()) {
                Some(family) => (
                    vk.supports_clock_query(family),
                    address,
                    false,
                ),
                None => (false, address, true),
            }
        };
        match clock_query_plan(supports_query, in_title_memory, dst, address) {
            Ok(()) => {
                let Some((pool, slot)) = self.next_clock_slot(vk) else {
                    return ClockWriteOutcome::Fallback(ClockWriteRefusal::NoQueryPool.to_string());
                };
                if self.rendering {
                    // Record the timestamp inside the active dynamic render pass without splitting
                    // it. `acquire_clock_pool` host-resets every pool before first execution, and
                    // `close_pass` copies the result out and resets the slot on the GPU timeline.
                    vk.write_timestamp(
                        self.cmd,
                        VK_PIPELINE_STAGE_2_ALL_COMMANDS_BIT,
                        pool,
                        slot,
                    );
                    self.queries.told.push(dst);
                    self.queries.pending_clocks.push(PendingClock {
                        pool,
                        slot,
                        address,
                    });
                } else {
                    self.quiesce();
                    // SAFETY: `!self.rendering` and `quiesce` left any active queries/predication;
                    // `supports_clock_query` verified the allocator's actual queue family;
                    // `clock_query_plan` verified arena bounds and 8-byte alignment; `(pool, slot)`
                    // is owned by `self.cmd` via `sync::hold` through GPU completion, and
                    // `sync::clock_query_recorded` orders any cross-lane replay of `self.cmd`.
                    unsafe {
                        record_clock_query(vk, self.cmd, pool, slot, address, backend::TITLE_ADDRESS);
                    }
                    self.dirty_stages.mark(barriers::DirtyStages::TRANSFER | barriers::DirtyStages::BUF_TRANSFER);
                }
                crate::d3d12x::sync::clock_query_recorded(self.cmd);
                ClockWriteOutcome::Written
            }
            Err(ClockWriteRefusal::OutsideTitleMemory(bad_dst)) => {
                static SEEN: std::sync::Once = std::sync::Once::new();
                SEEN.call_once(|| {
                    tracing::warn!(
                        dst = format_args!("{bad_dst:#x}"),
                        "skipping GPU timestamp write outside title memory"
                    );
                });
                ClockWriteOutcome::SkippedInvalidDestination
            }
            Err(ClockWriteRefusal::UnalignedForMarker(addr)) => {
                static SEEN: std::sync::Once = std::sync::Once::new();
                SEEN.call_once(|| {
                    tracing::warn!(
                        dst = format_args!("{dst:#x}"),
                        addr = format_args!("{addr:#x}"),
                        "skipping GPU timestamp write to unaligned destination"
                    );
                });
                ClockWriteOutcome::SkippedInvalidDestination
            }
            Err(ClockWriteRefusal::UnsupportedQueue) if missing_family => {
                ClockWriteOutcome::Fallback(ClockWriteRefusal::NoAllocatorFamily.to_string())
            }
            Err(why) => ClockWriteOutcome::Fallback(why.to_string()),
        }
    }
}

#[cfg(test)]
mod batch_limit_tests {
    use super::{StreamRows, kernels::REGION_ROWS};

    /// A list that closes a batch at every draw took a whole table for each, until the memory below 4 GiB ran out.
    #[test]
    fn batches_of_one_draw_share_a_table() {
        let mut rows = StreamRows::default();
        let mut tables = 0;
        let mut seen = std::collections::HashSet::new();
        for _ in 0..4 * StreamRows::SLAB_ROWS {
            let (table, records) = rows.take(1, || { tables += 1; Some((tables << 32, (tables << 32) + (1 << 31))) }).unwrap();
            assert!(seen.insert(table) && seen.insert(records), "two draws share a row");
        }
        assert_eq!(tables, 4);
    }

    #[test]
    fn rows_of_one_draw_never_cross_into_another_table() {
        let mut rows = StreamRows::default();
        let first = rows.take(200, || Some((1 << 32, 1 << 33))).unwrap();
        assert!(!rows.holds(StreamRows::SLAB_ROWS - 199) && rows.holds(StreamRows::SLAB_ROWS - 200));
        assert_eq!(first, (1 << 32, 1 << 33));
        assert_eq!(rows.take(StreamRows::SLAB_ROWS - 199, || Some((2 << 32, 2 << 33))), Some((2 << 32, 2 << 33)));
        assert_eq!(rows.take(REGION_ROWS, || None), None);
    }
    #[test]
    fn gather_queries_skips_unexecuted_gap_slots_in_shared_pool() {
        use super::{Counter, Ended, VkQueryPool, gather_copy_ranges, gather_slot_offset};
        let pool: VkQueryPool = 0x7777;
        let ended = vec![
            Ended {
                destination: 0x1000,
                counter: Counter::Occlusion,
                binary: false,
                segments: vec![(pool, 0)],
                boxes: vec![],
            },
            Ended {
                destination: 0x2000,
                counter: Counter::Occlusion,
                binary: false,
                segments: vec![(pool, 2), (pool, 3)],
                boxes: vec![],
            },
        ];
        let (ranges, words) = gather_copy_ranges(&ended);
        assert_eq!(
            ranges,
            vec![
                (pool, Counter::Occlusion, 0, 0, 0),
                (pool, Counter::Occlusion, 2, 3, 1),
            ],
            "gap slot 1 must not be copied with VK_QUERY_RESULT_WAIT_BIT"
        );
        assert_eq!(words, 3);
        assert_eq!(gather_slot_offset(&ranges, (pool, 0)), 0);
        assert_eq!(gather_slot_offset(&ranges, (pool, 2)), 1);
        assert_eq!(gather_slot_offset(&ranges, (pool, 3)), 2);
    }

    #[test]
    fn gather_queries_deduplicates_overlapping_segments_and_computes_statistics_offsets() {
        use super::{Counter, Ended, VkQueryPool, gather_copy_ranges, gather_slot_offset};
        let pool: VkQueryPool = 0x8888;
        let ended = vec![
            Ended {
                destination: 0x3000,
                counter: Counter::GraphicsStatistics,
                binary: false,
                segments: vec![(pool, 4), (pool, 2)],
                boxes: vec![],
            },
            Ended {
                destination: 0x4000,
                counter: Counter::GraphicsStatistics,
                binary: false,
                segments: vec![(pool, 2), (pool, 0)],
                boxes: vec![],
            },
        ];
        let (ranges, words) = gather_copy_ranges(&ended);
        let w = Counter::GraphicsStatistics.width();
        assert_eq!(
            ranges,
            vec![
                (pool, Counter::GraphicsStatistics, 0, 0, 0),
                (pool, Counter::GraphicsStatistics, 2, 2, w),
                (pool, Counter::GraphicsStatistics, 4, 4, 2 * w),
            ]
        );
        assert_eq!(words, 3 * w);
        assert_eq!(gather_slot_offset(&ranges, (pool, 0)), 0);
        assert_eq!(gather_slot_offset(&ranges, (pool, 2)), w);
        assert_eq!(gather_slot_offset(&ranges, (pool, 4)), 2 * w);
    }

    // Adapted from the deleted `stream_tests.rs` (upstream 0.3.3 moved its tests into
    // this module and changed `encode`/`StreamDraw`): per-row dispatch bases,
    // direct dispatch, barrier-mask gating, slab recycling and the gfx-only
    // barrier predicates. (`kernels/region_tests.rs` was not ported: it drove
    // THEIRS' SPIR-V-builder `mesh_regions(parallel)`, absent from OURS'
    // compiled-from-source kernels; see merge report.)
    #[test]
    fn direct_only_batch_dispatches_known_group_counts_and_skips_indirect_place_barrier() {
        use super::{StreamDraw, Streams, kernels};
        let draw = |shader: u64, rows: std::ops::Range<u32>, direct_groups: u32| StreamDraw {
            program: 0,
            indirect: None,
            shader,
            steps: None,
            words: std::array::from_fn(|i| i as u32 + 100),
            rows,
            direct_groups,
        };
        let mut streams = Streams {
            table: 0,
            records: 0x2000,
            rows: 2,
            size: 4096,
            steps: 0,
            reserved: 0,
            has_compact: false,
            direct_only: true,
            draws: vec![draw(7, 0..1, 12), draw(7, 1..2, 4)],
            region_args: Vec::new(),
        };
        let mut seen = Vec::new();
        streams.encode(true, |va| va, |d| Some((d.shader, false)), |_, _| {}, |_, _| {}, |va, direct| seen.push((va, direct)));
        seen.sort_by_key(|&(va, _)| va);
        assert_eq!(seen, [(0x2000, 12), (0x2000 + kernels::STREAM_RECORD, 4)]);
        // Mixed direct + indirect batch falls back to indirect for all rows.
        streams.direct_only = false;
        seen.clear();
        streams.encode(true, |va| va, |d| Some((d.shader, false)), |_, _| {}, |_, _| {}, |va, direct| seen.push((va, direct)));
        assert!(seen.iter().all(|&(_, d)| d == 0));
    }

    // Ported from the deleted `stream_tests.rs`
    // (`each_dispatch_sees_its_own_base_and_the_complete_draw_constants`),
    // adapted to OURS `encode` (pick/bind closures, `StreamDraw::steps`)
    // and OURS `STREAM_RECORD` (36 bytes, not THEIRS' 28).
    #[test]
    fn each_dispatch_sees_its_own_base_and_the_complete_draw_constants() {
        use super::{StreamDraw, Streams, kernels};
        use pengvin_shader::spirv::STREAM_BASE;
        use std::cell::RefCell;

        let draw = |shader: u64, rows: std::ops::Range<u32>| StreamDraw {
            program: 0,
            indirect: None,
            shader,
            steps: None,
            words: std::array::from_fn(|i| i as u32 + 100),
            rows,
            direct_groups: 0,
        };
        // The address crosses a 4 GiB boundary on the second row, then only its low word changes.
        let mut draws = vec![draw(7, 0..2), draw(7, 2..3), draw(8, 3..4), draw(7, 4..5)];
        draws[1].words[8] = 900;
        draws[2].words[63] = 901;
        let mut streams = Streams {
            table: 0,
            records: 0x1000,
            rows: 5,
            size: 4096,
            steps: 0,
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
                |draw| Some((draw.shader, false)),
                |_, shader| binds.push(shader),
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
                let base = 0xffff_ffd0 + (kernels::STREAM_RECORD - 4) + row as u64 * kernels::STREAM_RECORD;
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
    fn has_compact_gates_indirect_command_and_ssbo_write_barriers() {
        use super::Streams;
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
    fn recycled_draw_storage_survives_slab_rollover_without_replaying_draws() {
        use super::{StreamDraw, StreamRows, kernels};
        let draw = |shader: u64, rows: std::ops::Range<u32>| StreamDraw {
            program: 0,
            indirect: None,
            shader,
            steps: None,
            words: [0; 64],
            rows,
            direct_groups: 0,
        };
        let mut rows = StreamRows::default();
        let draws = vec![draw(1, 0..1), draw(2, 1..2)];
        let allocation = draws.as_ptr();
        rows.recycle(draws, Vec::with_capacity(4), true);
        assert_eq!(rows.take(kernels::REGION_ROWS, || Some((16, 32))), Some((16, 32)));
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
}

#[cfg(test)]
mod clock_query_tests {
    use super::title_destination_in_space;

    #[test]
    fn title_destination_validator_accepts_title_window_and_rejects_bit47_addresses() {
        let title_lo = crate::um::SPACE.0 as u64;
        let title_hi = crate::um::SPACE.1 as u64;
        let cases = [
            ("title window start", title_lo, 8, true),
            ("ordinary title buffer", 0x0000_0007_494000, 8, true),
            ("last 8 bytes of title window", title_hi - 8, 8, true),
            ("zero address", 0, 8, false),
            ("below title window", title_lo - 8, 8, false),
            ("at exclusive title end", title_hi, 8, false),
            ("straddling title end", title_hi - 4, 8, false),
            ("title window overflow", u64::MAX - 4, 8, false),
            ("bit-47-set corrupted destination", 0x8000_0749_4000, 8, false),
            ("sign-extended corrupted destination", 0xffff_8000_0749_4000, 8, false),
            ("bit-47-set right above title window", 1u64 << 47, 8, false),
            ("all ones", u64::MAX & !7, 8, false),
        ];
        for (name, dst, len, want) in cases {
            assert_eq!(
                title_destination_in_space(dst, len),
                want,
                "case {name}: dst={dst:#x} len={len}"
            );
        }
    }
}
