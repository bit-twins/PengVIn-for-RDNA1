//! Each block is [`GUARD`] bytes longer than its ranges: the retiler can read past the last range's end by up to a 64 KiB tile.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::PoisonError;
use std::time::{Duration, Instant};
use pengvin_probe::{Mutex, MutexGuard};

use crate::vk::context::{VkBufferAlloc, VkContext};
use crate::vk::ffi::*;
use crate::vk::texture_heap::ranges::{Class, Fit, Key, Place, Ranges};

pub(super) const BLOCK: u64 = 16 << 20;
pub(super) const GUARD: u64 = 64 << 10;
pub(super) const SPARE: usize = 2;
const AHEAD: [Class; 6] = [Class::Small, Class::Large, Class::Large, Class::Small, Class::Large, Class::Large];
pub(super) const HELD_FOR: Duration = Duration::from_secs(30);
/// Where a range starts: the staging buffer's start keeps the alignment the retiler's reads have at
/// a title address (`staged::ALIGN`).
pub(super) const ALIGN: u64 = 256;

pub(super) trait Backing: Send + Sync {
    type Memory: Send + Sync;
    fn prefers_card(&self) -> bool;
    fn allocate(&self, size: u64, card: bool) -> Option<Self::Memory>;
    fn free(&self, memory: Self::Memory);
    fn mapped(memory: &Self::Memory) -> *mut u8;
    fn address(memory: &Self::Memory) -> u64;
}

const HOST: u32 = VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT;
const LOCAL: u32 = HOST | VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT;

pub(super) struct VkBacking(pub(super) &'static VkContext);

impl VkBacking {
    fn fits(&self, kind: u32, size: u64) -> bool {
        let heap = self.0.memory_properties.memoryTypes[kind as usize].heapIndex;
        self.0.measured_heap(heap).is_some_and(|room| {
            room.optional(crate::d3d12x::accounts::cached_budget_sample()) >= size
        })
    }
}

impl Backing for VkBacking {
    type Memory = VkBufferAlloc;

    fn prefers_card(&self) -> bool {
        // If ordinary staging is already local there is no PCIe read to avoid.
        let ordinary = self.0.find_memory_type(u32::MAX, HOST, 0);
        self.0.extensions.memory_budget
            && self.0.find_memory_type(u32::MAX, LOCAL, 0).is_some_and(|kind| Some(kind) != ordinary)
    }

    fn allocate(&self, size: u64, card: bool) -> Option<VkBufferAlloc> {
        // A retiler reads in tile order. A sequential CPU write to the BAR avoids
        // many small reads over PCIe. Only use the heap whose budget we checked,
        // and return None if card memory does not fit so `Pool::take_from` falls
        // back to host blocks without recording a host block as `card_block`.
        if card {
            return self.0.find_memory_type(u32::MAX, LOCAL, 0)
                .filter(|&kind| self.fits(kind, size))
                .and_then(|kind| {
                    self.0
                        .create_shared_buffer_in(size, VK_BUFFER_USAGE_STORAGE_BUFFER_BIT, LOCAL, true, 1 << kind)
                        .ok()
                })
                .filter(|b| !b.mapped.is_null() && b.device_address != 0);
        }
        let host = HOST;
        let usage = VK_BUFFER_USAGE_STORAGE_BUFFER_BIT;
        match self.0.create_shared_buffer(size, usage, host, true) {
            Ok(b) if !b.mapped.is_null() && b.device_address != 0 => Some(b),
            Ok(_) => None,
            Err(why) => {
                tracing::warn!(%why, size, "streamed textures: no staging memory");
                None
            }
        }
    }

    fn free(&self, memory: VkBufferAlloc) {
        drop(memory);
    }

    fn mapped(memory: &VkBufferAlloc) -> *mut u8 {
        memory.mapped
    }

    fn address(memory: &VkBufferAlloc) -> u64 {
        memory.device_address
    }
}

#[must_use = "a staging range is given back with Pool::give"]
pub(super) struct Range<M> {
    pub(super) mapped: *mut u8,
    pub(super) address: u64,
    pub(super) size: u64,
    at: At<M>,
}

enum At<M> {
    Block(Place),
    Own(M),
}

// SAFETY: plain host memory the card reads; its writer and readers are ordered by the uploads'
// submissions.
unsafe impl<M: Send> Send for Range<M> {}
// SAFETY: as above.
unsafe impl<M: Sync> Sync for Range<M> {}

pub(super) struct Pool<B: Backing> {
    prefers_card: bool,
    backing: B,
    state: Mutex<State<B::Memory>>,
    // Two host size classes and one shared card block.
    growth: [Mutex<()>; 3],
    allocs: AtomicU64,
    frees: AtomicU64,
}

struct Block<M> {
    memory: M,
    busy: bool,
}

struct State<M> {
    ranges: Ranges,
    blocks: Vec<Option<Block<M>>>,
    card_block: Option<usize>,
    busy: usize,
    live: usize,
    floor: usize,
    most: Most,
}

struct Most {
    now: usize,
    before: usize,
    since: Instant,
}

impl Most {
    fn note(&mut self, busy: usize, at: Instant) {
        let passed = at.saturating_duration_since(self.since);
        if passed >= HELD_FOR {
            self.before = if passed >= 2 * HELD_FOR { 0 } else { self.now };
            self.now = 0;
            self.since = at;
        }
        self.now = self.now.max(busy);
    }

    fn held(&self) -> usize {
        self.now.max(self.before)
    }
}

fn keep_blocks(busy: usize, held: usize, pressure_level: u8, gtt_tight: bool) -> usize {
    match pressure_level {
        2 => busy,
        1 if gtt_tight => busy + 1,
        _ => held.max(busy + SPARE),
    }
}

/// [`keep_blocks`] with the `make_ahead` floor applied.
///
/// The floor (6/7 blocks, see [`Pool::make_ahead`]) keeps the ahead blocks warm while calm
/// and under VRAM-only Tight pressure, where host staging costs no GTT. It must not veto
/// the pressure trim: under Drain, or Tight with GTT pressure, `keep_blocks` already
/// decides how many blocks may stay and the floor would keep ~96-112 MiB of idle staging
/// allocated exactly when memory is short. So the floor applies only in the non-trimming
/// branches of `keep_blocks`.
fn keep_with_floor(busy: usize, held: usize, pressure_level: u8, gtt_tight: bool, floor: usize) -> usize {
    let keep = keep_blocks(busy, held, pressure_level, gtt_tight);
    if pressure_level == 2 || (pressure_level == 1 && gtt_tight) {
        keep
    } else {
        keep.max(floor)
    }
}

impl<M> State<M> {
    fn fit(&mut self, size: u64, card: bool) -> Option<Fit> {
        if card && let Some(block) = self.card_block {
            // Fragmentation or a different size class must not grow the card pool.
            return self.ranges.take_in(block, size, ALIGN).map(Fit::Placed);
        }
        Some(self.ranges.fit(u32::from(card), size, ALIGN))
    }

    fn give(&mut self, place: Place) -> Vec<M> {
        let gtt_tight = crate::d3d12x::accounts::cached_budget_sample().gtt_deficit() != 0;
        self.give_under(place, crate::pager_vram::pressure_level(), gtt_tight)
    }

    /// [`Self::give`] with the pressure inputs explicit, for tests: production reads them
    /// from the pager budget and the cached budget sample in [`Self::give`].
    fn give_under(&mut self, place: Place, pressure_level: u8, gtt_tight: bool) -> Vec<M> {
        self.ranges.give(place);
        if self.ranges.is_empty(place.block) {
            let block = self.blocks[place.block]
                .as_mut()
                .expect("a range in a live block");
            debug_assert!(block.busy);
            block.busy = false;
            self.busy -= 1;
        }
        self.most.note(self.busy, Instant::now());
        // THEIRS pressure-aware trimming, with the `make_ahead` floor applied only
        // outside the trimming branches (see `keep_with_floor`).
        let keep = keep_with_floor(self.busy, self.most.held(), pressure_level, gtt_tight, self.floor);
        let mut freed = Vec::new();
        for block in (0..self.blocks.len()).rev() {
            if self.live <= keep {
                break;
            }
            if self.ranges.is_empty(block)
                && let Some(retired) = self.blocks[block].take()
            {
                debug_assert!(!retired.busy);
                if self.card_block == Some(block) {
                    self.card_block = None;
                }
                self.ranges.retire(block);
                freed.push(retired.memory);
                self.live -= 1;
            }
        }
        freed
    }

    fn add(&mut self, key: Key, memory: M, card: bool) -> usize {
        let block = self.ranges.add_block(key);
        if card {
            self.card_block = Some(block);
        }
        let added = Block { memory, busy: false };
        self.live += 1;
        if block == self.blocks.len() {
            self.blocks.push(Some(added));
        } else {
            debug_assert!(self.blocks[block].is_none());
            self.blocks[block] = Some(added);
        }
        block
    }

    fn range<B: Backing<Memory = M>>(&mut self, place: Place) -> Range<M> {
        let block = self.blocks[place.block]
            .as_mut()
            .expect("a range is placed in a block that is not retired");
        if !block.busy {
            block.busy = true;
            self.busy += 1;
        }
        self.most.note(self.busy, Instant::now());
        Range {
            // SAFETY: the range lies in its block's mapping (`Ranges` keeps it inside the block).
            mapped: unsafe { B::mapped(&block.memory).add(place.offset as usize) },
            address: B::address(&block.memory) + place.offset,
            size: place.size,
            at: At::Block(place),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub blocks: u64,
    pub block_bytes: u64,
    pub used_bytes: u64,
    pub own: u64,
    pub own_bytes: u64,
    pub allocs: u64,
    pub frees: u64,
}

impl<B: Backing> Pool<B> {
    pub(super) fn new(backing: B) -> Self {
        Self {
            prefers_card: backing.prefers_card(),
            backing,
            state: Mutex::new(State {
                ranges: Ranges::new(BLOCK),
                blocks: Vec::new(),
                card_block: None,
                busy: 0,
                live: 0,
                floor: 0,
                most: Most {
                    now: 0,
                    before: 0,
                    since: Instant::now(),
                },
            }),
            growth: [const { Mutex::new(()) }; 3],
            allocs: AtomicU64::new(0),
            frees: AtomicU64::new(0),
        }
    }

    fn state(&self) -> MutexGuard<'_, State<B::Memory>> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn take(&self, size: u64, pending: u64) -> Option<Range<B::Memory>> {
        let size = size.max(1);
        // Sequential writes through the BAR suit normal traffic. A burst can hold up
        // all the storage workers. Once a block's worth is in flight, write to RAM
        // instead. Keep the two kinds of range distinct even when both have room.
        if self.prefers_card
            && pending.saturating_add(size) <= BLOCK
            && let Some(range) = self.take_from(size, true)
        {
            return Some(range);
        }
        self.take_from(size, false)
    }

    fn take_from(&self, size: u64, card: bool) -> Option<Range<B::Memory>> {
        let key = {
            let mut state = self.state();
            match state.fit(size, card)? {
                Fit::Placed(place) => return Some(state.range::<B>(place)),
                Fit::NewBlock(key) => Some(key),
                Fit::Own => None,
            }
        };
        if let Some(key) = key {
            let gate = if card { 2 } else { key.class as usize };
            let _growth = self.growth[gate]
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            {
                let mut state = self.state();
                if let Fit::Placed(place) = state.fit(size, card)? {
                    return Some(state.range::<B>(place));
                }
            }
            if let Some(memory) = self.backing.allocate(BLOCK + GUARD, card) {
                self.allocs.fetch_add(1, Relaxed);
                let mut state = self.state();
                let block = state.add(key, memory, card);
                let place = state
                    .ranges
                    .take_in(block, size, ALIGN)
                    .expect("a new block holds a range no larger than a block");
                return Some(state.range::<B>(place));
            }
        }
        if card {
            return None;
        }
        let memory = self.backing.allocate(size, false)?;
        self.allocs.fetch_add(1, Relaxed);
        self.state().ranges.own(size);
        Some(Range {
            mapped: B::mapped(&memory),
            address: B::address(&memory),
            size,
            at: At::Own(memory),
        })
    }

    pub(super) fn make_ahead(&self) {
        self.state().floor = AHEAD.len() + usize::from(self.prefers_card);
        for class in AHEAD {
            let _growth = self.growth[class as usize].lock().unwrap_or_else(PoisonError::into_inner);
            let Some(memory) = self.backing.allocate(BLOCK + GUARD, false) else {
                return;
            };
            self.allocs.fetch_add(1, Relaxed);
            self.state().add(Key { memory_type: 0, class }, memory, false);
        }
    }

    pub(super) fn give(&self, range: Range<B::Memory>) {
        match range.at {
            At::Block(place) => {
                let freed = self.state().give(place);
                for memory in freed {
                    self.backing.free(memory);
                    self.frees.fetch_add(1, Relaxed);
                }
            }
            At::Own(memory) => {
                self.state().ranges.own_gone(range.size);
                self.backing.free(memory);
                self.frees.fetch_add(1, Relaxed);
            }
        }
    }

    pub(super) fn stats(&self) -> Stats {
        let s = self.state().ranges.stats();
        Stats {
            blocks: s.blocks,
            block_bytes: s.blocks * (BLOCK + GUARD),
            used_bytes: s.used_bytes,
            own: s.own,
            own_bytes: s.own_bytes,
            allocs: self.allocs.load(Relaxed),
            frees: self.frees.load(Relaxed),
        }
    }
}

impl<B: Backing> Drop for Pool<B> {
    fn drop(&mut self) {
        let state = self.state.get_mut().unwrap_or_else(PoisonError::into_inner);
        if !std::thread::panicking() {
            let s = state.ranges.stats();
            debug_assert!(
                s.used_bytes == 0 && s.own == 0,
                "staging memory dropped with ranges taken: {s:?}"
            );
        }
        for block in std::mem::take(&mut state.blocks).into_iter().flatten() {
            self.backing.free(block.memory);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[derive(Default)]
    struct Host {
        allocated: AtomicU64,
        on_card: AtomicU64,
        freed: AtomicU64,
        refuse: std::sync::atomic::AtomicBool,
        refuse_above: AtomicU64,
    }

    struct Bytes(Box<[u8]>);

    impl Backing for Arc<Host> {
        type Memory = Bytes;

        fn prefers_card(&self) -> bool {
            true
        }

        fn allocate(&self, size: u64, card: bool) -> Option<Bytes> {
            let above = self.refuse_above.load(Relaxed);
            if self.refuse.load(Relaxed) || (above != 0 && size > above) {
                return None;
            }
            self.allocated.fetch_add(1, Relaxed);
            if card {
                self.on_card.fetch_add(1, Relaxed);
            }
            Some(Bytes(vec![0u8; size as usize + 4096].into_boxed_slice()))
        }

        fn free(&self, _: Bytes) {
            self.freed.fetch_add(1, Relaxed);
        }

        fn mapped(memory: &Bytes) -> *mut u8 {
            let at = memory.0.as_ptr() as usize;
            (at.next_multiple_of(4096)) as *mut u8
        }

        fn address(memory: &Bytes) -> u64 {
            Self::mapped(memory) as u64
        }
    }

    #[test]
    fn keep_blocks_trims_idle_spares_only_on_drain_or_gtt_pressure() {
        // Calm: keep recent peak or busy + SPARE.
        assert_eq!(keep_blocks(2, 10, 0, false), 10);
        assert_eq!(keep_blocks(2, 1, 0, false), 2 + SPARE);
        // VRAM-only Tight with free GTT: keep host staging warm (no GTT churn).
        assert_eq!(keep_blocks(2, 10, 1, false), 10);
        assert_eq!(keep_blocks(2, 1, 1, false), 2 + SPARE);
        // GTT pressure during Tight: trim host spares to busy + 1.
        assert_eq!(keep_blocks(2, 10, 1, true), 3);
        assert_eq!(keep_blocks(0, 10, 1, true), 1);
        // Drain: drop all idle spares regardless of GTT pressure.
        assert_eq!(keep_blocks(2, 10, 2, false), 2);
        assert_eq!(keep_blocks(0, 10, 2, false), 0);
        assert_eq!(keep_blocks(2, 10, 2, true), 2);
    }

    #[test]
    fn make_ahead_floor_does_not_veto_drain_or_gtt_tight_trim() {
        // `make_ahead` sets the floor to 6/7; a floor above `keep_blocks` must not keep
        // those blocks under the trimming pressures.
        assert_eq!(keep_with_floor(2, 10, 2, false, 7), 2);
        assert_eq!(keep_with_floor(0, 10, 2, true, 7), 0);
        assert_eq!(keep_with_floor(2, 10, 1, true, 7), 3);
        assert_eq!(keep_with_floor(0, 10, 1, true, 6), 1);
        // Calm and VRAM-only Tight keep the floor (and the held peak above it).
        assert_eq!(keep_with_floor(0, 0, 0, false, 7), 7);
        assert_eq!(keep_with_floor(2, 10, 0, false, 7), 10);
        assert_eq!(keep_with_floor(0, 0, 1, false, 6), 6);
        assert_eq!(keep_with_floor(2, 10, 1, false, 7), 10);
    }

    #[test]
    fn give_under_pressure_trims_past_the_make_ahead_floor() {
        // Integration of the floor with the trimming loop in `State::give_under`: six
        // idle blocks (the `make_ahead` count) under a floor of 7. The block memories are
        // dummies; `Ranges` tracks the logical block size, so no 16 MiB backing is made.
        fn state_with_taken_range() -> (State<Bytes>, Place) {
            let mut state = State {
                ranges: Ranges::new(BLOCK),
                blocks: Vec::new(),
                card_block: None,
                busy: 0,
                live: 0,
                floor: 7,
                most: Most { now: 0, before: 0, since: Instant::now() },
            };
            for _ in 0..6 {
                state.add(Key { memory_type: 0, class: Class::Large }, Bytes(vec![0u8; 8].into_boxed_slice()), false);
            }
            let place = state.ranges.take_in(0, 1024, ALIGN).expect("a range in block 0");
            state.blocks[0].as_mut().expect("a live block").busy = true;
            state.busy = 1;
            state.most.note(state.busy, Instant::now());
            (state, place)
        }

        // (pressure_level, gtt_tight, live blocks after giving the range back)
        for (level, gtt_tight, kept) in [(0, false, 6), (1, false, 6), (1, true, 1), (2, false, 0), (2, true, 0)] {
            let (mut state, place) = state_with_taken_range();
            let freed = state.give_under(place, level, gtt_tight);
            assert_eq!(state.live, kept, "level {level} gtt_tight {gtt_tight}");
            assert_eq!(freed.len(), 6 - kept, "level {level} gtt_tight {gtt_tight}");
        }
    }
}
