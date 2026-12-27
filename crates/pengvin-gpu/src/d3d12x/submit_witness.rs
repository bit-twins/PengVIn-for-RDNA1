//! Bounded metadata-only snapshot of actual host queue submissions. Opt-in;
//! does not retain resources, query a device, wait, or allocate on recording.
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use super::sync;

const SLOTS: usize = 64;
const COMMANDS: usize = 24;
const BINDS: usize = 4096;
const PENDING: u64 = 0;
const ACCEPTED: u64 = 1;
const FAILED: u64 = 2;
const REJECTED: u64 = 3;
static FROZEN: AtomicBool = AtomicBool::new(false);

pub(super) fn enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("PENGVIN_SUBMIT_WITNESS").is_some_and(|v| v == "1"))
}

/// A lock-free, single-attempt writer. SeqCst for every payload/stamp access:
/// readers reject any snapshot overlapping a write. Collision drops, never spins.
fn write_begin(stamp: &AtomicU64) -> Option<u64> {
    let old = stamp.load(SeqCst);
    if old & 1 != 0 { return None; }
    stamp.compare_exchange(old, old.wrapping_add(1), SeqCst, SeqCst).ok()
}
fn write_end(stamp: &AtomicU64, old: u64) {
    stamp.store(old.wrapping_add(2), SeqCst);
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Command {
    handle: u64,
    turn: u64,
    closed: u64,
    batch: u64,
    // Last bind for this exact physical command/generation, not all executed
    // shaders. Zero means unknown/no recorded bind/overwritten collision.
    program_lo: u64,
    program_hi: u64,
}

struct AtomicCommand {
    fields: [AtomicU64; 6],
}
impl AtomicCommand {
    const fn new() -> Self { Self { fields: [const { AtomicU64::new(0) }; 6] } }
    fn write(&self, c: Command) {
        for (a, v) in self.fields.iter().zip([c.handle,c.turn,c.closed,c.batch,c.program_lo,c.program_hi]) {
            a.store(v, SeqCst);
        }
    }
    fn read(&self) -> Command {
        let [handle,turn,closed,batch,program_lo,program_hi] = self.fields.each_ref().map(|a| a.load(SeqCst));
        Command { handle,turn,closed,batch,program_lo,program_hi }
    }
}

struct BindSlot {
    stamp: AtomicU64,
    data: AtomicCommand,
}
impl BindSlot {
    const fn new() -> Self { Self { stamp: AtomicU64::new(0), data: AtomicCommand::new() } }
    fn write(&self, handle: u64, turn: u64, ids: [u32; 4]) {
        let Some(old) = write_begin(&self.stamp) else { return };
        self.data.write(Command {
            handle, turn,
            program_lo: u64::from(ids[0]) | u64::from(ids[1]) << 32,
            program_hi: u64::from(ids[2]) | u64::from(ids[3]) << 32,
            ..Command::default()
        });
        write_end(&self.stamp, old);
    }
    fn get(&self, handle: u64, turn: u64) -> (u64,u64) {
        let old = self.stamp.load(SeqCst);
        if old & 1 != 0 || turn == 0 { return (0,0); }
        let c = self.data.read();
        if self.stamp.load(SeqCst) != old || c.handle != handle || c.turn != turn {
            return (0,0);
        }
        (c.program_lo,c.program_hi)
    }
}
static BIND_TABLE: [BindSlot; BINDS] = [const { BindSlot::new() }; BINDS];
fn bind_index(handle: u64) -> usize {
    ((handle >> 4) ^ (handle >> 17) ^ (handle >> 37)) as usize % BINDS
}
pub(super) fn bound(handle: super::backend::VkCommandBuffer, turn: u64, ids: [u32;4]) {
    if !enabled() || FROZEN.load(SeqCst) || handle == 0 || turn == 0 { return; }
    let handle = handle as u64;
    BIND_TABLE[bind_index(handle)].write(handle,turn,ids);
}

pub(super) fn command(handle: super::backend::VkCommandBuffer, batch: usize) -> Command {
    // Existing generation map, nonblocking. Unknown on contention or if
    // internal/prologue/timestamp command was not tracked by title OPEN.
    let (turn,closed) = sync::witness_recording(handle).unwrap_or((0,0));
    let handle = handle as u64;
    let (program_lo,program_hi) = BIND_TABLE[bind_index(handle)].get(handle,turn);
    Command { handle,turn,closed,batch: batch as u64,program_lo,program_hi }
}

#[derive(Clone, Copy, Debug)]
struct Entry {
    serial: u64,
    status: u64,
    result: u64,
    point: u64,
    batches: u64,
    pacer: bool,
    total: u64,
    kept: u64,
    commands: [Command; COMMANDS],
}
impl Entry {
    fn incomplete(&self, completed: u64) -> bool {
        self.status == ACCEPTED && self.point != 0 && self.point > completed
    }
}

struct Slot {
    stamp: AtomicU64,
    serial: AtomicU64,
    status: AtomicU64,
    result: AtomicU64,
    point: AtomicU64,
    batches: AtomicU64,
    pacer: AtomicBool,
    total: AtomicU64,
    kept: AtomicU64,
    commands: [AtomicCommand; COMMANDS],
}
impl Slot {
    const fn new() -> Self {
        Self {
            stamp: AtomicU64::new(0), serial: AtomicU64::new(0),
            status: AtomicU64::new(0), result: AtomicU64::new(0),
            point: AtomicU64::new(0), batches: AtomicU64::new(0),
            pacer: AtomicBool::new(false), total: AtomicU64::new(0),
            kept: AtomicU64::new(0),
            commands: [const { AtomicCommand::new() }; COMMANDS],
        }
    }
    fn start(&self,serial: u64,point: u64,batches: usize,pacer:bool,total:u64,cmds: impl Iterator<Item=Command>,frozen:Option<&AtomicBool>) -> bool {
        let Some(old) = write_begin(&self.stamp) else { return false };
        if frozen.is_some_and(|f|f.load(SeqCst)) {
            write_end(&self.stamp,old);
            return false;
        }
        // A pre-driver reject can race another writer on this lane. An older
        // serial must never replace a more recent wrapped slot.
        if self.serial.load(SeqCst) > serial {
            write_end(&self.stamp,old);
            return false;
        }
        // Caller counts actual command buffers from VkSubmitInfo2 metadata.
        // Only visit bounded prefix, including expensive generation lookup.
        let mut kept = 0u64;
        for c in cmds.take(total.min(COMMANDS as u64) as usize) {
            self.commands[kept as usize].write(c);
            kept += 1;
        }
        self.serial.store(serial,SeqCst);
        self.status.store(PENDING,SeqCst);
        self.result.store(0,SeqCst);
        self.point.store(point,SeqCst);
        self.batches.store(batches as u64,SeqCst);
        self.pacer.store(pacer,SeqCst);
        self.total.store(total,SeqCst);
        self.kept.store(kept,SeqCst);
        write_end(&self.stamp,old);
        true
    }
    fn finish(&self,serial: u64,status: u64,result: i32,frozen:Option<&AtomicBool>) -> bool {
        let Some(old) = write_begin(&self.stamp) else { return false };
        if frozen.is_some_and(|f|f.load(SeqCst)) {
            write_end(&self.stamp,old);
            return false;
        }
        let matches = self.serial.load(SeqCst) == serial && self.status.load(SeqCst) == PENDING;
        if matches {
            self.result.store(result as i64 as u64,SeqCst);
            self.status.store(status,SeqCst);
        }
        write_end(&self.stamp,old);
        matches
    }
    fn snapshot(&self,serial: u64) -> Option<Entry> {
        let before = self.stamp.load(SeqCst);
        if before & 1 != 0 || serial == 0 || self.serial.load(SeqCst) != serial { return None; }
        let total = self.total.load(SeqCst);
        let kept = self.kept.load(SeqCst).min(total).min(COMMANDS as u64);
        let mut commands = [Command::default();COMMANDS];
        for (c,s) in commands.iter_mut().zip(&self.commands).take(kept as usize) {
            *c = s.read();
        }
        let e = Entry {
            serial, status: self.status.load(SeqCst),result:self.result.load(SeqCst),
            point:self.point.load(SeqCst),batches:self.batches.load(SeqCst),pacer:self.pacer.load(SeqCst),total,kept,commands,
        };
        (self.stamp.load(SeqCst)==before).then_some(e)
    }
}
struct LaneRing {
    next: AtomicU64,
    dropped: AtomicU64,
    slots: [Slot; SLOTS],
}
impl LaneRing {
    const fn new() -> Self {
        Self { next:AtomicU64::new(0),dropped:AtomicU64::new(0),slots:[const { Slot::new() }; SLOTS] }
    }
    fn start(&self,point:u64,batches:usize,pacer:bool,total:u64,cmds:impl Iterator<Item=Command>,frozen:Option<&AtomicBool>)->Option<u64>{
        let serial=self.next.fetch_add(1,SeqCst).wrapping_add(1);
        if serial==0 || !self.slots[serial as usize % SLOTS].start(serial,point,batches,pacer,total,cmds,frozen) {
            self.dropped.fetch_add(1,SeqCst);
            return None;
        }
        Some(serial)
    }
    fn finish(&self,serial:u64,status:u64,result:i32,frozen:Option<&AtomicBool>){
        if !self.slots[serial as usize % SLOTS].finish(serial,status,result,frozen) {
            self.dropped.fetch_add(1,SeqCst);
        }
    }
    fn snapshot(&self,serial:u64)->Option<Entry>{self.slots[serial as usize % SLOTS].snapshot(serial)}
}
static RINGS:[LaneRing;sync::LANES]=[const { LaneRing::new() };sync::LANES];
static BAD_LANE:AtomicU64=AtomicU64::new(0);
#[derive(Clone,Copy)]
pub(super) struct Ticket { lane:usize, serial:u64 }

pub(super) fn begin(lane:usize,point:u64,batches:usize,pacer:bool,total:u64,cmds:impl Iterator<Item=Command>)->Option<Ticket>{
    if !enabled() || FROZEN.load(SeqCst) {return None;}
    let Some(ring)=RINGS.get(lane) else {BAD_LANE.fetch_add(1,SeqCst);return None;};
    ring.start(point,batches,pacer,total,cmds,Some(&FROZEN)).map(|serial|Ticket{lane,serial})
}
pub(super) fn finish(ticket:Ticket,result:i32){
    // Record raw result even if failure immediately freezes later; if a
    // different thread has already frozen the ring, do not modify the snapshot.
    if FROZEN.load(SeqCst) {return;}
    RINGS[ticket.lane].finish(ticket.serial,if result==0{ACCEPTED}else{FAILED},result,Some(&FROZEN));
}
pub(super) fn rejected(lane:usize,result:i32){
    if let Some(t)=begin(lane,0,0,false,0,std::iter::empty()) {
        if !FROZEN.load(SeqCst) { RINGS[t.lane].finish(t.serial,REJECTED,result,Some(&FROZEN)); }
    }
}

/// Called on the first terminal failure, including fence failures without a
/// device-lost result. No semaphore read, wait, mutex acquisition, resource
/// retention or Vulkan calls. If the driver never returns to a terminal
/// failure hook there is no report. Snapshot only cached observations;
/// missing/retired/contended entries remain explicitly unknown.
pub(super) fn report(why:&'static str,device_lost:bool){
    if !enabled() || FROZEN.swap(true,SeqCst){return;}
    // Freeze admission is best effort: another thread already in a writer
    // is not stopped. Capture all cached completion/serial cutoffs before any
    // logging; each slot snapshot remains internally consistent or rejected.
    let done_all:[Option<u64>;sync::LANES]=std::array::from_fn(|lane|sync::witness_clock(lane).map(|(_,done)|done));
    let latest_all:[u64;sync::LANES]=std::array::from_fn(|lane|RINGS[lane].next.load(SeqCst));
    tracing::error!(why,device_lost,"submit witness: first terminal failure; false device_lost is not proof of GPU loss");
    for (lane,ring) in RINGS.iter().enumerate(){
        let latest=latest_all[lane];
        if latest==0{continue;}
        let done=done_all[lane];
        let first=latest.saturating_sub(SLOTS as u64-1).max(1);
        let (mut pending,mut failed,mut rejected,mut incomplete,mut unclocked,mut gaps,mut shown)=(0u32,0u32,0u32,0u32,0u32,0u32,0u32);
        let mut first_incomplete=None;
        for serial in first..=latest {
            let Some(e)=ring.snapshot(serial) else {gaps+=1;continue;};
            let not_observed=e.status==ACCEPTED && done.is_some_and(|d|e.incomplete(d));
            if not_observed {incomplete+=1;first_incomplete.get_or_insert(serial);}
            if e.status==PENDING{pending+=1;} else if e.status==FAILED{failed+=1;}
            else if e.status==REJECTED{rejected+=1;} else if e.point==0||done.is_none(){unclocked+=1;}
            if shown<8 && (not_observed||e.status!=ACCEPTED||e.point==0||done.is_none()){
                shown+=1;
                let kept=e.kept as usize;
                tracing::error!(lane,serial=e.serial,status=e.status,result=e.result as i64 as i32,
                    timeline=e.point,batches=e.batches,pacer_wrapper=e.pacer,total_commands=e.total,omitted=e.total-kept as u64,
                    commands=?&e.commands[..kept],"submit witness: backend pre-pacer slice only (wrapper extra work unknown if active; turn/close 0 unknown; programs last observed bind only)");
            }
        }
        tracing::error!(lane,?done,first,latest,overwritten=first-1,gaps,dropped=ring.dropped.load(SeqCst),
            pending,failed,rejected,incomplete,unclocked,?first_incomplete,shown,
            "submit witness: cached completion snapshot only; incomplete means not yet observed complete, not proven culprit; concurrent in-flight writers may remain uncertain");
    }
    tracing::error!(bad_lane=BAD_LANE.load(SeqCst),"submit witness: status 0 pending,1 accepted,2 failed,3 rejected");
}

#[cfg(test)]
mod tests {
    use super::*;
    fn c(handle:u64,turn:u64,closed:u64)->Command {Command{handle,turn,closed,..Command::default()}}
    #[test]
    fn witness_accept_fail_reject_completion_and_generation_reuse(){
        let ring=LaneRing::new();
        let a=ring.start(5,2,true,1,[c(8,1,4)].into_iter(),None).unwrap();
        assert_eq!(ring.snapshot(a).unwrap().status,PENDING);
        ring.finish(a,ACCEPTED,0,None);
        let e=ring.snapshot(a).unwrap();
        assert!(e.pacer);assert!(e.incomplete(4));assert!(!e.incomplete(5));
        let b=ring.start(6,1,false,1,[c(8,2,7)].into_iter(),None).unwrap();
        ring.finish(b,FAILED,-4,None);
        let e=ring.snapshot(b).unwrap();assert_eq!(e.status,FAILED);assert_eq!(e.result as i64 as i32,-4);
        assert!(!e.incomplete(5));assert_eq!(e.commands[0].turn,2);
        assert_eq!(ring.snapshot(a).unwrap().commands[0].turn,1);
        let r=ring.start(0,0,false,0,std::iter::empty(),None).unwrap();ring.finish(r,REJECTED,-3,None);
        assert_eq!(ring.snapshot(r).unwrap().status,REJECTED);
        let u=ring.start(0,1,false,1,[c(9,0,0)].into_iter(),None).unwrap();ring.finish(u,ACCEPTED,0,None);
        assert!(!ring.snapshot(u).unwrap().incomplete(0));
    }
    #[test]
    fn witness_wrap_omission_and_unstable_snapshot_are_explicit(){
        let ring=LaneRing::new();
        let first=ring.start(1,1,false,1,[c(1,1,1)].into_iter(),None).unwrap();
        for i in 1..=SLOTS {
            let mut visited=0;
            let t=ring.start(i as u64+1,1,false,(COMMANDS+5) as u64,(0..COMMANDS+5).map(|j|{visited+=1;c(j as u64,i as u64,1)}),None).unwrap();
            assert_eq!(visited,COMMANDS);
            ring.finish(t,ACCEPTED,0,None);
        }
        assert!(ring.snapshot(first).is_none());
        ring.finish(first,FAILED,-4,None); // old completion must not overwrite reuse
        let last=ring.next.load(SeqCst);let e=ring.snapshot(last).unwrap();
        assert_eq!(e.status,ACCEPTED);assert_eq!(e.total,(COMMANDS+5) as u64);assert_eq!(e.kept,COMMANDS as u64);
        assert_eq!(e.commands[COMMANDS-1].handle,(COMMANDS-1) as u64);
        assert_eq!(ring.dropped.load(SeqCst),1);
        let slot=&ring.slots[last as usize%SLOTS];let old=write_begin(&slot.stamp).unwrap();
        assert!(ring.snapshot(last).is_none());write_end(&slot.stamp,old);
        assert!(ring.snapshot(last).is_some());
    }
    #[test]
    fn witness_frozen_writer_leaves_pending_and_rejects_new_slot(){
        let frozen=AtomicBool::new(false);
        let slot=Slot::new();
        assert!(slot.start(1,7,1,false,1,[c(9,2,3)].into_iter(),Some(&frozen)));
        frozen.store(true,SeqCst);
        assert!(!slot.finish(1,REJECTED,-3,Some(&frozen)));
        assert_eq!(slot.snapshot(1).unwrap().status,PENDING);
        assert!(!slot.start(1+SLOTS as u64,8,1,false,0,std::iter::empty(),Some(&frozen)));
        assert_eq!(slot.snapshot(1).unwrap().status,PENDING);
    }
    #[test]
    fn witness_bind_collision_never_attributes_another_generation(){
        let slot=BindSlot::new();
        slot.write(8,1,[1,2,3,4]);assert_eq!(slot.get(8,1),(1|(2u64<<32),3|(4u64<<32)));
        assert_eq!(slot.get(8,2),(0,0));
        slot.write(8,2,[5,6,7,8]);assert_eq!(slot.get(8,1),(0,0));
        slot.write(9,1,[9,10,11,12]);assert_eq!(slot.get(8,2),(0,0));
    }
}
