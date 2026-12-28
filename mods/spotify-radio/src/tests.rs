use super::*;
use pengvin_mod::hud::Panel;
use std::{cell::RefCell, collections::BTreeMap};
thread_local! {static MEMORY:RefCell<BTreeMap<usize,u8>>=RefCell::default();}
pub(super) static TEST_LOCK: Mutex<()> = Mutex::new(());
const BASE: usize = 0x140000000;
unsafe extern "C" fn read(address: usize, out: *mut u8, len: usize) -> bool {
    MEMORY.with(|m| {
        let m = m.borrow();
        for i in 0..len {
            let Some(v) = m.get(&(address + i)) else {
                return false;
            };
            unsafe { *out.add(i) = *v };
        }
        true
    })
}
unsafe extern "C" fn log(_: usize, _: *const u8, _: usize) {}
unsafe extern "C" fn show(_: usize, _: *const Panel) {}
unsafe extern "C" fn invoke16(_: u64, _: *const u64, _: usize, _: *mut u64) -> bool {
    false
}
extern "C" fn exists(_: u64) -> bool {
    true
}
extern "C" fn script_thread() -> usize {
    0
}
extern "C" fn readable(_: usize, _: usize) -> bool {
    false
}
unsafe extern "C" fn scan(_: usize, _: usize, _: *const u8, _: usize) -> usize {
    0
}
extern "C" fn tid() -> u32 {
    0
}
extern "C" fn block(_: u32) {}
unsafe extern "C" fn pad_state(_: *mut pengvin_mod::session::Pad) -> bool {
    false
}
extern "C" fn in_view() -> bool {
    true
}
unsafe extern "C" fn subscribe(_: usize, _: pengvin_mod::session::KeyEdgeFn, _: usize) -> u64 {
    0
}
unsafe extern "C" fn unsubscribe(_: usize, _: u64) -> bool {
    true
}
pub(super) fn put(at: usize, bytes: &[u8]) {
    MEMORY.with(|m| {
        let mut m = m.borrow_mut();
        for (i, v) in bytes.iter().enumerate() {
            m.insert(at + i, *v);
        }
    });
}
unsafe extern "C" fn stream_open(_: usize, _: u32, _: u16, _: f32) -> u32 {
    0
}
unsafe extern "C" fn stream_write(_: usize, _: u32, _: *const f32, _: usize) -> usize {
    0
}
unsafe extern "C" fn stream_queued(_: usize, _: u32) -> usize {
    0
}
unsafe extern "C" fn stream_volume(_: usize, _: u32, _: f32) {}
unsafe extern "C" fn stream_close(_: usize, _: u32) {}
unsafe extern "C" fn stream_pause(_: usize, _: u32, _: bool) -> bool {
    true
}
unsafe extern "C" fn stream_flush(_: usize, _: u32) -> bool {
    true
}
unsafe extern "C" fn clip_file(_: usize, _: u32, _: *const c_char, _: f32) -> bool {
    false
}
unsafe extern "C" fn clip_pcm(
    _: usize,
    _: u32,
    _: u32,
    _: u16,
    _: *const f32,
    _: usize,
    _: f32,
) -> bool {
    false
}
unsafe extern "C" fn listener(_: usize, _: f32, _: f32, _: f32, _: f32) {}
unsafe extern "C" fn spatial_play(
    _: usize,
    _: *const f32,
    _: usize,
    _: u32,
    _: u16,
    _: f32,
    _: f32,
    _: f32,
    _: f32,
    _: f32,
    _: f32,
) -> u32 {
    0
}
unsafe extern "C" fn spatial_move(_: usize, _: u32, _: f32, _: f32, _: f32) -> bool {
    false
}
unsafe extern "C" fn spatial_volume(_: usize, _: u32, _: f32) -> bool {
    false
}
fn audio_api() -> AudioV25 {
    AudioV25 {
        ctx: 0,
        stream_pause,
        stream_flush,
        clip_play_file_slot: clip_file,
        clip_play_pcm_slot: clip_pcm,
        clip_volume_slot: stream_volume,
        clip_stop_slot: stream_close,
        clip_is_playing_slot: stream_flush,
        spatial_set_listener: listener,
        spatial_play_at: spatial_play,
        spatial_move_voice: spatial_move,
        spatial_set_volume: spatial_volume,
        spatial_set_filter: spatial_volume,
        spatial_stop_voice: stream_flush,
        spatial_is_playing: stream_flush,
    }
}
fn streams_api() -> Streams {
    unsafe {
        Streams::new(
            0,
            stream_open,
            stream_write,
            stream_queued,
            stream_volume,
            stream_close,
        )
    }
}
fn layout() {
    put(
        BASE + 0x4ffe10,
        &[
            0x56, 0x48, 0x83, 0xec, 0x20, 0x89, 0xc8, 0xf7, 0xd0, 0xa9, 0xff, 0xff, 0x3f, 0,
        ],
    );
    for (r, b) in title::SIGNATURES {
        put(BASE + r, b)
    }
    for (r, b) in [
        (
            0x530d5e0,
            &[0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x20, 0x8b][..],
        ),
        (
            0x530d3f2,
            &[0x48, 0x89, 0xf1, 0xe8, 0xe6, 0x01, 0x00, 0x00][..],
        ),
        (
            0x530d61d,
            &[
                0x48, 0x8b, 0x86, 0xe8, 0x12, 0x00, 0x00, 0x48, 0x8b, 0x0c, 0xf8,
            ][..],
        ),
        (
            0x22b8850,
            &[
                0x56, 0x48, 0x83, 0xec, 0x30, 0x8b, 0x02, 0x3d, 0x31, 0xca, 0x44, 0x68,
            ][..],
        ),
        (
            0xb84d20,
            &[
                0x56, 0x48, 0x83, 0xec, 0x20, 0x48, 0x89, 0xce, 0xe8, 0x23, 0x03, 0, 0,
            ][..],
        ),
    ] {
        put(BASE + r, b)
    }
    put(
        BASE + 0x61a2c90 + 0x168,
        &((BASE + 0x22b8850) as u64).to_le_bytes(),
    );
}

thread_local! { static FAIL_WRITE: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
thread_local! { static EXPECTED_ORDER: std::cell::Cell<u32> = const { std::cell::Cell::new(24000) }; }
thread_local! { static NATIVE_UNLOCKED: std::cell::Cell<usize> = const { std::cell::Cell::new(22) }; }
thread_local! { static REORDER_ON_LOCK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) }; }
const MANAGER: usize = BASE + 0x20000;
const NEW_STATION: usize = BASE + 0x30000;
unsafe extern "C" fn registry_write(at: usize, data: *const u8, len: usize) -> bool {
    if FAIL_WRITE.with(|failure| {
        if failure.get() == at {
            failure.set(0);
            true
        } else {
            false
        }
    }) {
        return false;
    }
    put(at, unsafe { std::slice::from_raw_parts(data, len) });
    true
}
unsafe extern "C" fn registry_resolve(name: *const u8, len: usize) -> u64 {
    match unsafe { std::slice::from_raw_parts(name, len) } {
        b"AUDIO::GET_NUM_UNLOCKED_RADIO_STATIONS" => 1,
        b"AUDIO::GET_PLAYER_RADIO_STATION_INDEX" => 2,
        _ => 3,
    }
}
unsafe extern "C" fn registry_invoke(hash: u64, _: *const u64, _: usize, out: *mut u64) -> bool {
    // Registration must work even with a stock station playing.
    unsafe {
        *out = if hash == 1 {
            NATIVE_UNLOCKED.with(|v| v.get() as u64)
        } else {
            20
        };
    }
    true
}
unsafe extern "C" fn registry_call(
    at: usize,
    args: *const u64,
    len: usize,
    out: *mut u64,
    _: *mut u32,
) -> bool {
    let args = unsafe { std::slice::from_raw_parts(args, len) };
    unsafe {
        *out = 0;
    }
    match at - BASE {
        0x4b40 => {
            if REORDER_ON_LOCK.with(|v| v.replace(false)) {
                unlock(&registry_services(), 23, 0);
            }
        }
        0x4d9dab0 => {}
        0x4f97130 => {
            assert_eq!(args, &[0x660]);
            unsafe {
                *out = NEW_STATION as u64;
            }
        }
        0x1984410 => {
            assert_eq!(args[0], NEW_STATION as u64);
            let descriptor = unsafe { std::slice::from_raw_parts(args[1] as *const u8, 80) };
            assert_eq!(
                u32::from_le_bytes(descriptor[8..12].try_into().unwrap()),
                title::STATION_KEY
            );
            assert_eq!(
                u32::from_le_bytes(descriptor[1..5].try_into().unwrap()) & 0x3c,
                0
            );
            assert_eq!(
                u32::from_le_bytes(descriptor[12..16].try_into().unwrap()),
                EXPECTED_ORDER.with(|v| v.get())
            );
            assert_eq!(&descriptor[0x3c..0x40], &[0; 4]);
            let stored = NEW_STATION + 0x800;
            put(stored, descriptor);
            put(NEW_STATION + 0x360, &(stored as u64).to_le_bytes());
        }
        0x242ecb0 => assert_eq!(args, &[NEW_STATION as u64]),
        _ => panic!("unexpected title call {at:x}"),
    }
    true
}
pub(super) fn registry_services() -> Services {
    Services {
        host: unsafe { Host::new(BASE, 0x0b06d000, 1794606036, 0, read, log, show) },
        memory: HostExt {
            write: registry_write,
            is_readable: readable,
            call_win64: registry_call,
            find_pattern: scan,
            title_tls_block: script_thread,
            win32_tid: tid,
        },
        natives: unsafe { NativesExt::new(exists, invoke16, script_thread) },
        input: unsafe { InputExt::new(0, block, pad_state, in_view, subscribe, unsubscribe) },
        streams: streams_api(),
        audio: audio_api(),
        resolve: registry_resolve,
        invoke: registry_invoke,
        data: CString::new("unused").unwrap(),
    }
}
fn registry_fixture() -> Vec<u8> {
    registry_fixture_with(141, 22, &[])
}
fn registry_fixture_with(
    total: usize,
    unlocked: usize,
    overrides: &[(usize, u32, u32)],
) -> Vec<u8> {
    layout();
    put(BASE + 0xab5cdf8, &(MANAGER as u64).to_le_bytes());
    let mut table = Vec::new();
    let mut max_order = 0u32;
    for i in 0..unlocked {
        let order = match overrides.iter().find(|(slot, _, _)| *slot == i) {
            Some((_, _, order)) => *order,
            None => (i as u32 + 2) * 1000,
        };
        max_order = max_order.max(order);
    }
    EXPECTED_ORDER.with(|v| v.set(max_order + 1000));
    NATIVE_UNLOCKED.with(|v| v.set(unlocked));
    for i in 0..total {
        let station = BASE + 0x40000 + i * 0x1000;
        let data = station + 0x800;
        table.extend_from_slice(&(station as u64).to_le_bytes());
        put(station + 0x360, &(data as u64).to_le_bytes());
        let mut descriptor = [0u8; 80];
        descriptor[0] = 0x10;
        descriptor[1] = if i < 22 { 0 } else { 0x10 };
        let key = match overrides.iter().find(|(slot, _, _)| *slot == i) {
            Some((_, key, _)) => *key,
            None => match i {
                20 => title::WKTT_KEY,
                _ if i + 1 == total => 0xc774fde1,
                _ => i as u32 + 1,
            },
        };
        let order = match overrides.iter().find(|(slot, _, _)| *slot == i) {
            Some((_, _, order)) => *order,
            None => (i as u32 + 2) * 1000,
        };
        descriptor[8..12].copy_from_slice(&key.to_le_bytes());
        descriptor[12..16].copy_from_slice(&order.to_le_bytes());
        put(data, &descriptor);
    }
    table.extend_from_slice(&0u64.to_le_bytes());
    put(MANAGER + 0x40, &table);
    put(MANAGER + 0x840, &(total as u32).to_le_bytes());
    put(MANAGER + 0x964, &(unlocked as u32).to_le_bytes());
    table
}
pub(super) fn clear_memory() {
    MEMORY.with(|m| m.borrow_mut().clear());
}
pub(super) fn reset_registry_scaffolding() {
    FAIL_WRITE.with(|failure| failure.set(0));
    REORDER_ON_LOCK.with(|reorder| reorder.set(false));
    clear_memory();
}
pub(super) const OTHER_KEY: u32 = 0x1111_2222;
pub(super) fn put_identity(unlocked: usize, ours: usize, other: Option<usize>) {
    let total = (unlocked + 119).min(256).max(unlocked);
    put(BASE + 0xab5cdf8, &(MANAGER as u64).to_le_bytes());
    put(MANAGER + 0x840, &(total as u32).to_le_bytes());
    put(MANAGER + 0x964, &(unlocked as u32).to_le_bytes());
    for i in 0..unlocked {
        let station = BASE + 0x40000 + i * 0x1000;
        let data = station + 0x800;
        put(MANAGER + 0x40 + i * 8, &(station as u64).to_le_bytes());
        put(station + 0x360, &(data as u64).to_le_bytes());
        let mut descriptor = [0u8; 80];
        descriptor[0] = 0x10;
        let key = if i == ours {
            title::STATION_KEY
        } else if Some(i) == other {
            OTHER_KEY
        } else {
            0x1000_0000 + i as u32
        };
        let order = (i as u32 + 1) * 1000;
        descriptor[8..12].copy_from_slice(&key.to_le_bytes());
        descriptor[12..16].copy_from_slice(&order.to_le_bytes());
        put(data, &descriptor);
    }
}
pub(super) struct MountedWheel {
    pub slots: usize,
    pub count: usize,
    pub root: usize,
    pub list: usize,
    pub viewport: usize,
    pub fields: [usize; 3],
    pub images: Vec<usize>,
    pub contents: Vec<usize>,
    pub cells: Vec<usize>,
    pub spare: usize,
}
pub(super) fn slots_for_rank(unlocked: usize, selected: usize, rank: usize) -> Vec<usize> {
    (0..unlocked + 2)
        .filter(|slot| (selected + slot + 2 * unlocked - 3) % unlocked == rank)
        .collect()
}
pub(super) fn mount_wheel(
    s: &Services,
    context: usize,
    unlocked: usize,
    selected_rank: usize,
    ours_rank: usize,
    other_unbound: Option<usize>,
    reverse_discovery: bool,
) -> MountedWheel {
    assert!(selected_rank < unlocked && ours_rank < unlocked);
    put_identity(unlocked, ours_rank, other_unbound);
    crate::title::set_current_station_index(selected_rank as u32);
    let slots = context + 0x10000;
    let total_slots = unlocked + 2;
    let count = 12 + total_slots * 3 + 8;
    put(slots, &vec![0; count * 8]);
    let word = |at: usize, v: usize| put(at, &(v as u64).to_le_bytes());
    let number = |at: usize, v: u32| put(at, &v.to_le_bytes());
    let rect = |at: usize, x: f32, y: f32, w: f32, h: f32| {
        put(
            at + 0x118,
            &[w, h, x, y]
                .into_iter()
                .flat_map(f32::to_le_bytes)
                .collect::<Vec<_>>(),
        );
    };
    let make = |index: usize, class: usize, name: u32| {
        let w = context + 0x20000 + index * 0x400;
        put(w, &[0; 0x220]);
        word(slots + index * 8, w);
        word(w, s.host.base + class);
        number(w + 0x80, 0x2c790e9c);
        number(w + 0x130, index as u32);
        number(w + 0x134, name);
        put(w + 0x155, &[1]);
        w
    };
    let root = context + 0x18;
    put(root + 0x155, &[1]);
    rect(root, 0., 0., 3840., 2160.);
    make(0, 0x619f590, 0xd07eca29);
    let fields: [usize; 3] =
        std::array::from_fn(|i| make(1 + i, 0x61a2c90, [0xf73ec61a, 0x9809dd82, 0x9cd9cb41][i]));
    let list = make(4, 0x631b060, 0x01d5b133);
    let viewport = make(5, 0x6311690, 0x36f95c45);
    word(list + 0x70, viewport);
    word(viewport + 0x70, root);
    number(list + 0x1c4, total_slots as u32);
    rect(viewport, 1308., 64., 1224., 232.);
    let mut images = vec![0; total_slots];
    let mut contents = vec![0; total_slots];
    let mut cells = vec![0; total_slots];
    let mut next = 6;
    let slot_order: Vec<usize> = if reverse_discovery {
        (0..total_slots).rev().collect()
    } else {
        (0..total_slots).collect()
    };
    for slot in slot_order {
        let station_rank = (selected_rank + slot + 2 * unlocked - 3) % unlocked;
        let cell = make(next, 0x6310470, 1);
        let content = make(next + 1, 0x6310470, 0x9b7884f6);
        let image = make(next + 2, 0x619dba0, 0xfdfa48e7);
        next += 3;
        word(image + 0x70, content);
        word(content + 0x70, cell);
        word(cell + 0x70, list);
        rect(content, 1316. + slot as f32 * 248., 72., 216., 216.);
        let texture = if station_rank == ours_rank || Some(station_rank) == other_unbound {
            0
        } else {
            0x1000_0000 + station_rank as usize
        };
        word(image + 0x178, texture);
        images[slot] = image;
        contents[slot] = content;
        cells[slot] = cell;
    }
    let spare = next;
    rect(list, 1060., 64., 6184., 232.);
    MountedWheel {
        slots,
        count,
        root,
        list,
        viewport,
        fields,
        images,
        contents,
        cells,
        spare,
    }
}
#[test]
fn station_adds_broadcast_preserves_wktt_and_restores_registry() {
    let _guard = TEST_LOCK.lock().unwrap();
    let original = registry_fixture();
    let s = registry_services();
    let mut title = title::Title::validate(&s).unwrap();
    assert_eq!(title.register(&s), Ok(true));
    assert_eq!(s.u32(MANAGER + 0x840), Some(142));
    assert_eq!(s.u32(MANAGER + 0x964), Some(23));
    let mut actual = vec![0; original.len()];
    s.bytes(MANAGER + 0x40, &mut actual).unwrap();
    assert_eq!(&actual[..22 * 8], &original[..22 * 8]);
    assert_eq!(&actual[23 * 8..], &original[22 * 8..141 * 8]);
    assert_eq!(s.ptr(MANAGER + 0x40 + 22 * 8), Some(NEW_STATION));
    assert_eq!(title.register(&s), Ok(true)); // no duplicate station
    title.restore(&s);
    s.bytes(MANAGER + 0x40, &mut actual).unwrap();
    assert_eq!(actual, original);
    assert_eq!(s.u32(MANAGER + 0x840), Some(141));
    assert_eq!(s.u32(MANAGER + 0x964), Some(22));
}
#[test]
fn failed_station_publication_rolls_back_each_write() {
    let _guard = TEST_LOCK.lock().unwrap();
    for (total, unlocked, overrides) in [
        (141, 22, &[][..]),
        (254, 254, &[][..]),
        (142, 23, &[(22, OTHER_KEY, 24000)][..]),
    ] {
        for at in [MANAGER + 0x40, MANAGER + 0x840, MANAGER + 0x964] {
            reset_registry_scaffolding();
            let original = registry_fixture_with(total, unlocked, overrides);
            let s = registry_services();
            let mut title = title::Title::validate(&s).unwrap();
            FAIL_WRITE.with(|failure| failure.set(at));
            assert!(title.register(&s).is_err());
            // The injected failure is consumed by the failing write and its
            // rollback; clear it explicitly on every path so it can never
            // leak into the next case if `register` bails out earlier.
            let failure_consumed = FAIL_WRITE.with(|failure| failure.get() == 0);
            FAIL_WRITE.with(|failure| failure.set(0));
            assert!(
                failure_consumed,
                "publication write at {at:x} was never attempted for base {total}/{unlocked}"
            );
            let mut actual = vec![0; original.len()];
            s.bytes(MANAGER + 0x40, &mut actual).unwrap();
            assert_eq!(actual, original, "rollback for base {total}/{unlocked}");
            assert_eq!(s.u32(MANAGER + 0x840), Some(total as u32));
            assert_eq!(s.u32(MANAGER + 0x964), Some(unlocked as u32));
        }
    }
    reset_registry_scaffolding();
}
#[test]
fn station_shutdown_does_not_overwrite_another_mods_registry() {
    let _guard = TEST_LOCK.lock().unwrap();
    registry_fixture();
    let s = registry_services();
    let mut title = title::Title::validate(&s).unwrap();
    title.register(&s).unwrap();
    put(MANAGER + 0x40 + 22 * 8, &1234u64.to_le_bytes());
    title.restore(&s);
    assert_eq!(s.ptr(MANAGER + 0x40 + 22 * 8), Some(1234));
    assert_eq!(s.u32(MANAGER + 0x840), Some(142));
}

fn table(s: &Services, manager: usize) -> Vec<u8> {
    let mut bytes = vec![0; 142 * 8];
    s.bytes(manager + 0x40, &mut bytes).unwrap();
    bytes
}
fn unlock(s: &Services, slot: usize, destination: usize) {
    let mut bytes = table(s, MANAGER);
    let station: [u8; 8] = bytes[slot * 8..(slot + 1) * 8].try_into().unwrap();
    bytes.copy_within(destination * 8..slot * 8, (destination + 1) * 8);
    bytes[destination * 8..(destination + 1) * 8].copy_from_slice(&station);
    put(MANAGER + 0x40, &bytes);
    put(
        MANAGER + 0x964,
        &(s.u32(MANAGER + 0x964).unwrap() + 1).to_le_bytes(),
    );
}

#[test]
fn selection_and_other_station_bounds_use_published_total_and_explicit_off() {
    for (index, unlocked, total, valid) in [
        (0u32, 23, 142, true),
        (22, 23, 142, true),
        (141, 23, 142, true),
        (142, 24, 143, true),
        (142, 23, 142, false),
        (255, 23, 256, false),
        (254, 255, 255, true),
        (255, 256, 256, false),
        (0, 256, 256, false),
        (0, 24, 23, false),
        (0, 23, 257, false),
    ] {
        assert_eq!(
            title::valid_station_index(index, unlocked, total),
            valid,
            "index {index} unlocked {unlocked} total {total}"
        );
    }
}

#[test]
fn station_publish_handles_stock_and_max_slot_boundaries_and_restores() {
    let _guard = TEST_LOCK.lock().unwrap();
    for (total, unlocked, expected_total, expected_unlocked) in [
        (141, 22, 142, 23),
        (254, 22, 255, 23),
        (254, 254, 255, 255),
        (255, 254, 256, 255),
    ] {
        reset_registry_scaffolding();
        let original = registry_fixture_with(total, unlocked, &[]);
        let s = registry_services();
        let mut title = title::Title::validate(&s).unwrap();
        assert_eq!(title.register(&s), Ok(true), "base {total}/{unlocked}");
        assert_eq!(s.u32(MANAGER + 0x840), Some(expected_total as u32));
        assert_eq!(s.u32(MANAGER + 0x964), Some(expected_unlocked as u32));
        assert_eq!(
            s.ptr(MANAGER + 0x40 + (expected_unlocked - 1) * 8),
            Some(NEW_STATION)
        );
        let mut actual = vec![0; expected_total * 8];
        s.bytes(MANAGER + 0x40, &mut actual).unwrap();
        assert_eq!(&actual[..unlocked * 8], &original[..unlocked * 8]);
        assert_eq!(
            &actual[(unlocked + 1) * 8..],
            &original[unlocked * 8..total * 8]
        );
        assert_eq!(
            &actual[unlocked * 8..(unlocked + 1) * 8],
            &(NEW_STATION as u64).to_le_bytes()
        );
        assert_eq!(title.register(&s), Ok(true));
        title.restore(&s);
        // Restore tolerated the dynamic total and put the base counts back.
        FAIL_WRITE.with(|failure| failure.set(0));
        assert_eq!(s.u32(MANAGER + 0x840), Some(total as u32));
        assert_eq!(s.u32(MANAGER + 0x964), Some(unlocked as u32));
        let mut restored = vec![0; original.len()];
        s.bytes(MANAGER + 0x40, &mut restored).unwrap();
        assert_eq!(restored, original);
    }
    reset_registry_scaffolding();
}

#[test]
fn station_rejects_counts_beyond_max_slots_and_unlocked_above_total() {
    let _guard = TEST_LOCK.lock().unwrap();
    for (total, unlocked) in [(141, 142), (255, 255), (254, 255)] {
        reset_registry_scaffolding();
        let original = registry_fixture_with(total, unlocked, &[]);
        let s = registry_services();
        let mut title = title::Title::validate(&s).unwrap();
        assert!(
            title.register(&s).is_err(),
            "base {total}/{unlocked} must not publish"
        );
        FAIL_WRITE.with(|failure| failure.set(0));
        assert_eq!(s.u32(MANAGER + 0x840), Some(total as u32));
        assert_eq!(s.u32(MANAGER + 0x964), Some(unlocked as u32));
        let mut actual = vec![0; original.len()];
        s.bytes(MANAGER + 0x40, &mut actual).unwrap();
        assert_eq!(actual, original);
    }
    reset_registry_scaffolding();
    let original = registry_fixture_with(255, 22, &[]);
    put(MANAGER + 0x840, &256u32.to_le_bytes());
    let s = registry_services();
    let mut title = title::Title::validate(&s).unwrap();
    assert!(title.register(&s).is_err());
    FAIL_WRITE.with(|failure| failure.set(0));
    assert_eq!(s.u32(MANAGER + 0x840), Some(256));
    assert_eq!(s.u32(MANAGER + 0x964), Some(22));
    let mut actual = vec![0; original.len()];
    s.bytes(MANAGER + 0x40, &mut actual).unwrap();
    assert_eq!(actual, original);
    reset_registry_scaffolding();
}

#[test]
fn station_registers_after_another_custom_station_and_post_append_keeps_other_registry() {
    let _guard = TEST_LOCK.lock().unwrap();
    reset_registry_scaffolding();
    // Another mod published first: total 142 / unlocked 23, its station at 22.
    // That must not be an Err (which would disable Spotify Radio).
    let original = registry_fixture_with(142, 23, &[(22, OTHER_KEY, 24000)]);
    let s = registry_services();
    let mut title = title::Title::validate(&s).unwrap();
    assert_eq!(title.register(&s), Ok(true));
    assert_eq!(s.u32(MANAGER + 0x840), Some(143));
    assert_eq!(s.u32(MANAGER + 0x964), Some(24));
    let other_station = BASE + 0x40000 + 22 * 0x1000;
    assert_eq!(s.ptr(MANAGER + 0x40 + 22 * 8), Some(other_station));
    assert_eq!(s.ptr(MANAGER + 0x40 + 23 * 8), Some(NEW_STATION));
    assert_eq!(
        title::station_identity(&s).map(|i| (i.unlocked, i.rank)),
        Some((24, 23))
    );
    assert_eq!(title.register(&s), Ok(true)); // no duplicate after the other mod
    // A third station is appended after ours (total 144 / unlocked 25).
    let later_station = BASE + 0x400000;
    let later_data = later_station + 0x800;
    put(later_station + 0x360, &(later_data as u64).to_le_bytes());
    let mut descriptor = [0u8; 80];
    descriptor[0] = 0x10;
    descriptor[8..12].copy_from_slice(&0x3333_4444u32.to_le_bytes());
    descriptor[12..16].copy_from_slice(&26000u32.to_le_bytes());
    put(later_data, &descriptor);
    let mut table = vec![0u8; 144 * 8];
    s.bytes(MANAGER + 0x40, &mut table[..143 * 8]).unwrap();
    table.copy_within(24 * 8..143 * 8, 25 * 8);
    table[24 * 8..25 * 8].copy_from_slice(&(later_station as u64).to_le_bytes());
    put(MANAGER + 0x40, &table);
    put(MANAGER + 0x840, &144u32.to_le_bytes());
    put(MANAGER + 0x964, &25u32.to_le_bytes());
    assert_eq!(title.register(&s), Ok(true));
    assert_eq!(
        title::station_identity(&s).map(|i| (i.unlocked, i.rank)),
        Some((25, 23))
    );
    // Upstream restore is surgical: it removes only our slot (23), shifts the
    // later station into it and drops the counts by exactly one, instead of
    // the fork's all-or-nothing rewrite. The other registry stays intact.
    title.restore(&s);
    FAIL_WRITE.with(|failure| failure.set(0));
    assert_eq!(s.ptr(MANAGER + 0x40 + 23 * 8), Some(later_station));
    assert_eq!(s.ptr(MANAGER + 0x40 + 22 * 8), Some(other_station));
    assert_eq!(s.u32(MANAGER + 0x840), Some(143));
    assert_eq!(s.u32(MANAGER + 0x964), Some(24));
    assert_eq!(
        title::station_identity(&s).map(|i| (i.unlocked, i.rank)),
        None
    );
    let mut kept = vec![0u8; 143 * 8];
    s.bytes(MANAGER + 0x40, &mut kept).unwrap();
    assert_eq!(
        &kept[..23 * 8],
        &original[..23 * 8],
        "pre-existing stations stay untouched"
    );
    reset_registry_scaffolding();
}

#[test]
fn station_republishes_after_registry_replacement_and_resets_receiver() {
    let _guard = TEST_LOCK.lock().unwrap();
    reset_registry_scaffolding();
    registry_fixture();
    let s = registry_services();
    let mut title = title::Title::validate(&s).unwrap();
    assert_eq!(title.register(&s), Ok(true));
    // A save load replaces the registry with a stock-plus-other-custom table
    // that no longer contains our station. `register` must republish (the
    // recovered path, which resets the personal receiver and vehicle state
    // internally) instead of erroring, and must keep the other station.
    reset_registry_scaffolding();
    registry_fixture_with(142, 23, &[(22, OTHER_KEY, 24000)]);
    assert_eq!(title.register(&s), Ok(true));
    assert_eq!(
        title::HOOK_GATE.load(std::sync::atomic::Ordering::Acquire),
        1
    );
    assert_eq!(s.u32(MANAGER + 0x840), Some(143));
    assert_eq!(s.u32(MANAGER + 0x964), Some(24));
    assert_eq!(
        s.ptr(MANAGER + 0x40 + 22 * 8),
        Some(BASE + 0x40000 + 22 * 0x1000)
    );
    assert_eq!(s.ptr(MANAGER + 0x40 + 23 * 8), Some(NEW_STATION));
    reset_registry_scaffolding();
}

#[test]
fn station_allocation_cap_is_enforced_after_eight_republishes() {
    let _guard = TEST_LOCK.lock().unwrap();
    reset_registry_scaffolding();
    registry_fixture();
    let s = registry_services();
    let mut title = title::Title::validate(&s).unwrap();
    // Each round the registry is rebuilt without our station, so `register`
    // takes the recovered republish path and spends one allocation.
    for attempt in 0..8 {
        reset_registry_scaffolding();
        registry_fixture();
        assert_eq!(title.register(&s), Ok(true), "allocation {attempt}");
        assert_eq!(s.u32(MANAGER + 0x840), Some(142));
        assert_eq!(s.u32(MANAGER + 0x964), Some(23));
        assert_eq!(s.ptr(MANAGER + 0x40 + 22 * 8), Some(NEW_STATION));
    }
    // Ninth publish: the upstream cap of 8 allocations per session stops it
    // before any registry write.
    reset_registry_scaffolding();
    let original = registry_fixture();
    assert_eq!(
        title.register(&s),
        Err("station allocation limit reached (8 per session)")
    );
    FAIL_WRITE.with(|failure| failure.set(0));
    assert_eq!(
        title::HOOK_GATE.load(std::sync::atomic::Ordering::Acquire),
        0
    );
    assert_eq!(s.u32(MANAGER + 0x840), Some(141));
    assert_eq!(s.u32(MANAGER + 0x964), Some(22));
    let mut actual = vec![0; original.len()];
    s.bytes(MANAGER + 0x40, &mut actual).unwrap();
    assert_eq!(actual, original);
    reset_registry_scaffolding();
}

#[test]
fn station_reregister_tolerates_reorder_during_lock() {
    let _guard = TEST_LOCK.lock().unwrap();
    reset_registry_scaffolding();
    let original = registry_fixture();
    let s = registry_services();
    let mut title = title::Title::validate(&s).unwrap();
    assert_eq!(title.register(&s), Ok(true));
    let displaced = BASE + 0x40000 + 22 * 0x1000;
    // The next lock acquisition reorders the registry (slot 23 moves to the
    // front and becomes unlocked), shifting our station from 22 to 23. The
    // already-registered path is taken under that same lock and must find
    // our station by identity, without allocating a duplicate.
    REORDER_ON_LOCK.with(|reorder| reorder.set(true));
    assert_eq!(title.register(&s), Ok(true));
    assert!(!REORDER_ON_LOCK.with(|reorder| reorder.get()));
    FAIL_WRITE.with(|failure| failure.set(0));
    assert_eq!(s.u32(MANAGER + 0x840), Some(142));
    assert_eq!(s.u32(MANAGER + 0x964), Some(24));
    assert_eq!(s.ptr(MANAGER + 0x40), Some(displaced));
    assert_eq!(s.ptr(MANAGER + 0x40 + 23 * 8), Some(NEW_STATION));
    let mut actual = vec![0; original.len()];
    s.bytes(MANAGER + 0x40, &mut actual).unwrap();
    assert_eq!(
        actual
            .chunks_exact(8)
            .filter(|p| p == &(NEW_STATION as u64).to_le_bytes())
            .count(),
        1,
        "reorder must not duplicate our station"
    );
    reset_registry_scaffolding();
}

#[test]
fn failed_station_restore_rolls_back_each_write() {
    let _guard = TEST_LOCK.lock().unwrap();
    for at in [MANAGER + 0x40, MANAGER + 0x840, MANAGER + 0x964] {
        reset_registry_scaffolding();
        let original = registry_fixture();
        let s = registry_services();
        let mut title = title::Title::validate(&s).unwrap();
        assert_eq!(title.register(&s), Ok(true));
        let mut published = vec![0; original.len()];
        s.bytes(MANAGER + 0x40, &mut published).unwrap();
        FAIL_WRITE.with(|failure| failure.set(at));
        title.restore(&s);
        let failure_consumed = FAIL_WRITE.with(|failure| failure.get() == 0);
        FAIL_WRITE.with(|failure| failure.set(0));
        assert!(
            failure_consumed,
            "restore write at {at:x} was never attempted"
        );
        assert_eq!(s.u32(MANAGER + 0x840), Some(142));
        assert_eq!(s.u32(MANAGER + 0x964), Some(23));
        let mut actual = vec![0; original.len()];
        s.bytes(MANAGER + 0x40, &mut actual).unwrap();
        assert_eq!(actual, published, "restore rollback for write at {at:x}");
    }
    reset_registry_scaffolding();
}
