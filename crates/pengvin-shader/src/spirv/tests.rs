use std::collections::{BTreeSet, HashMap};
use std::io::Write;
use std::process::{Command, Stdio};

use crate::gfx10::exec::{EXEC, Host, Machine, Program, Wave};
use crate::harness::asm::{Arg, Mods, assemble, program};

use super::ops::*;
use super::{HostGfx, ShaderOptions, ShaderStage, Target, translate_gfx10_to_spirv};

const S_ENDPGM: u32 = 0xBF81_0000;

fn single_wave32() -> ShaderOptions {
    ShaderOptions { wave64: false, workgroup_size: [32, 1, 1], ..ShaderOptions::default() }
}

pub(super) fn words_to_bytes(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

pub(super) fn validate_spirv(bytes: &[u8], target: &str) -> Result<(), String> {
    let mut child = Command::new("spirv-val")
        .args(["--target-env", target, "-"])
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spirv-val is required for shader validation");
    let write = child.stdin.take().unwrap().write_all(bytes);
    let out = child.wait_with_output().unwrap();
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).into_owned());
    }
    write.map_err(|err| err.to_string())
}

#[track_caller]
pub(super) fn assert_spirv_valid(bytes: &[u8]) {
    validate_spirv(bytes, "vulkan1.3").expect("spirv-val");
}

/// `code` translated with `opts`, which `spirv-val` takes.
#[track_caller]
pub(super) fn checked(code: &[u8], opts: &ShaderOptions) -> super::CompiledShader {
    let compiled = translate_gfx10_to_spirv(code, opts).unwrap();
    assert_spirv_valid(&compiled.as_bytes());
    compiled
}

pub(super) fn instructions(words: &[u32]) -> impl Iterator<Item = &[u32]> {
    let mut rest = &words[5..];
    std::iter::from_fn(move || {
        let len = (*rest.first()? >> 16) as usize;
        assert!(len > 0 && len <= rest.len(), "malformed SPIR-V instruction");
        let (inst, tail) = rest.split_at(len);
        rest = tail;
        Some(inst)
    })
}

pub(super) fn spirv_ops(words: &[u32]) -> impl Iterator<Item = (u32, &[u32])> {
    instructions(words).map(|w| (w[0] & 0xffff, &w[1..]))
}

pub(super) fn spirv_insts(words: &[u32]) -> Vec<(u32, &[u32])> {
    spirv_ops(words).collect()
}

pub(super) fn count_op(words: &[u32], opcode: u32) -> usize {
    spirv_ops(words).filter(|&(op, _)| op == opcode).count()
}

pub(super) fn asm(name: &str, dst: Option<Arg>, src: &[Arg]) -> Vec<u32> {
    assemble(name, dst, src, Mods::default()).unwrap_or_else(|| panic!("assemble {name}"))
}

pub(super) fn v_mov(reg: u8, value: u32) -> Vec<u32> {
    asm("v_mov_b32", Some(Arg::V(reg)), &[Arg::Lit(value)])
}

pub(super) fn s_mov(reg: u8, value: u32) -> Vec<u32> {
    asm("s_mov_b32", Some(Arg::S(reg)), &[Arg::Lit(value)])
}

pub(super) fn sopp(op: u32, imm: i16) -> u32 {
    0xBF80_0000 | op << 16 | u32::from(imm as u16)
}

pub(super) fn sop1(op: u32, d: u32, s0: u32) -> u32 {
    0xBE80_0000 | d << 16 | op << 8 | s0
}

pub(super) fn sop2(op: u32, d: u32, s0: u32, s1: u32) -> u32 {
    0x8000_0000 | op << 23 | d << 16 | s1 << 8 | s0
}

pub(super) fn sopc(op: u32, s0: u32, s1: u32) -> u32 {
    0xBF00_0000 | op << 16 | s1 << 8 | s0
}

pub(super) fn vop1(op: u32, d: u32, s0: u32) -> u32 {
    0x7E00_0000 | d << 17 | op << 9 | s0
}

pub(super) fn vop2(op: u32, d: u32, s0: u32, v1: u32) -> u32 {
    op << 25 | d << 17 | v1 << 9 | s0
}

pub(super) fn vopc(op: u32, s0: u32, v1: u32) -> u32 {
    0x7C00_0000 | op << 17 | v1 << 9 | s0
}

/// `global_store_dword v[addr:addr+1], v<data>, off offset:<offset>`.
pub(super) fn global_store(addr: u8, data: u8, offset: u32) -> Vec<u32> {
    vec![0xDC70_8000 | offset, 0x007D_0000 | u32::from(data) << 8 | u32::from(addr)]
}

/// `v[reg:reg+1] = at`.
pub(super) fn address(reg: u8, at: u64) -> Vec<u32> {
    [v_mov(reg, at as u32), v_mov(reg + 1, (at >> 32) as u32)].concat()
}

/// Each lane's `v<data>` stored at `out + 4 * v0`, through `v[addr:addr+1]`.
pub(super) fn store_by_lane(addr: u8, data: u8, out: u64) -> Vec<u32> {
    let at = asm("v_lshlrev_b32", Some(Arg::V(addr)), &[Arg::Code(130), Arg::V(0)]);
    let base = asm("v_add_nc_u32", Some(Arg::V(addr)), &[Arg::Lit(out as u32), Arg::V(addr)]);
    [at, base, v_mov(addr + 1, (out >> 32) as u32), global_store(addr, data, 0)].concat()
}

/// A piece of a program: instructions, a SOPP branch (its opcode) to a label, or a label.
pub(super) enum Item {
    I(Vec<u32>),
    Br(u32, &'static str),
    L(&'static str),
}

/// `items` with each branch's offset to its label, then `s_endpgm`.
pub(super) fn link(items: &[Item]) -> Vec<u32> {
    let mut at = HashMap::new();
    let mut pc = 0;
    for item in items {
        match item {
            Item::I(w) => pc += w.len(),
            Item::Br(..) => pc += 1,
            Item::L(name) => drop(at.insert(*name, pc)),
        }
    }
    let mut words = Vec::new();
    for item in items {
        match item {
            Item::I(w) => words.extend_from_slice(w),
            Item::Br(op, to) => words.push(sopp(*op, (at[to] as i64 - words.len() as i64 - 1) as i16)),
            Item::L(_) => {}
        }
    }
    words.push(S_ENDPGM);
    words
}

/// Memory that holds the given words, reads zeros elsewhere and takes every store.
pub(super) struct Words<'a>(pub &'a [(u64, u32)]);

impl Host for Words<'_> {
    fn read(&mut self, addr: u64, out: &mut [u8]) -> bool {
        for (k, byte) in out.iter_mut().enumerate() {
            let at = addr + k as u64;
            let word = self.0.iter().find(|&&(a, _)| a == at & !3).map_or(0, |&(_, w)| w);
            *byte = (word >> (8 * (at & 3))) as u8;
        }
        true
    }
}

/// The wave the interpreter ends `program` with, every lane on and `setup` applied first.
pub(super) fn console(program: &Program, host: &mut dyn Host, setup: impl FnOnce(&mut Wave)) -> Wave {
    let mut wave = Wave::new(0);
    wave.s[usize::from(EXEC)] = u32::MAX;
    wave.s[usize::from(EXEC) + 1] = if program.wave64 { u32::MAX } else { 0 };
    setup(&mut wave);
    let mut machine = Machine::new(program, wave, host);
    machine.run().unwrap_or_else(|e| panic!("interpreter: {e}"));
    machine.wave
}

/// Each of `regs` of every one of `threads` invocations, the interpreter running whole waves over
/// `memory` with `v0` the invocation's index.
pub(super) fn console_lanes(code: &[u8], wave64: bool, threads: usize, memory: &[(u64, u32)], regs: &[usize]) -> Vec<Vec<u32>> {
    let program = Program::new(code, wave64).unwrap();
    let width = if wave64 { 64 } else { 32 };
    let mut lanes = vec![Vec::new(); regs.len()];
    for wave in 0..threads.div_ceil(width) {
        let end = console(&program, &mut Words(memory), |w| w.v[0] = std::array::from_fn(|lane| (wave * width + lane) as u32));
        for (out, &reg) in lanes.iter_mut().zip(regs) {
            out.extend_from_slice(&end.v[reg][..width]);
        }
    }
    lanes.iter_mut().for_each(|l| l.truncate(threads));
    lanes
}

fn named_id(words: &[u32], opcode: u32, name: &str) -> Option<u32> {
    spirv_ops(words).find_map(|(op, args)| {
        if op != opcode || args.len() < 2 {
            return None;
        }
        let bytes = args[1..].iter().flat_map(|w| w.to_le_bytes()).take_while(|&b| b != 0);
        bytes.eq(name.bytes()).then_some(args[0])
    })
}

fn find_ext_inst_word_counts(words: &[u32], ext_name: &str) -> Vec<(u32, usize)> {
    let Some(id) = named_id(words, OP_EXT_INST_IMPORT, ext_name) else { return Vec::new() };
    spirv_ops(words)
        .filter(|(op, args)| *op == OP_EXT_INST && args.len() >= 4 && args[2] == id)
        .map(|(_, args)| (args[3], args.len() + 1))
        .collect()
}

#[test]
fn padded_compute_groups_write_exactly_one_word_per_active_lane() {
    let out = 0x2000_0000;
    let code = program(&[store_by_lane(4, 0, out)]);
    for threads in [20, 32] {
        let options = ShaderOptions { wave64: false, workgroup_size: [threads, 1, 1], ..ShaderOptions::default() };
        let compiled = checked(&code, &options);
        assert_eq!(compiled.workgroup_size, [32, 1, 1]);
        let lanes = stored_lanes(&compiled.words, 32, threads as usize, out);
        assert_eq!(lanes, (0..threads).collect::<Vec<_>>());
    }
}

fn stored_lanes(words: &[u32], group: usize, active: usize, out: u64) -> Vec<u32> {
    let mut mem = HashMap::new();
    let stores = simt::run_workgroup(words, group, &mut mem);
    assert_eq!(stores.len(), active, "destinations: {stores:#x?}");
    (0..active).map(|lane| {
        let at = out + 4 * lane as u64;
        assert_eq!(stores.get(&at), Some(&1), "stores to lane {lane}");
        mem[&at]
    }).collect()
}

const TYPED_LOAD_TAP: u64 = 0x7DAD_0000;
const TYPED_STORE_TAP: u64 = 0x7DAE_0000;

/// On GFX12 a typed access by index takes the card's strided `V#` (`idxen`) only where the console's descriptor cannot hang the card:
/// an element past its stride (`stride > 0 && offset + element > stride`), an address off the format's alignment, a FORMAT the host lacks,
/// OOB_SELECT 2 or 3, ADD_TID or swizzling all go to the unstrided raw `V#`.
#[test]
fn a_gfx12_typed_access_by_index_takes_the_strided_vsharp_only_where_it_cannot_hang() {
    const SELECTORS: u32 = 4 | 5 << 3 | 6 << 6 | 7 << 9;
    const RAW_RECORDS: u32 = 0x7FFF_FFF0;
    const RECORDS: u32 = 8;
    const INDEX: u32 = 5;
    // 10_11_11_UNORM is a console format GFX12 does not have.
    assert_eq!(super::mem::gfx11_buffer_format(30), 0);
    let opts = ShaderOptions { target: Target { gfx: HostGfx::Gfx12, ..Target::default() }, ..ShaderOptions::default() };
    // v_mov_b32 v0, 5, then buffer_load_format_x / buffer_store_format_x v4, v0, s[4:7], 0 idxen offset:`offset`.
    let program = |op: u32, offset: u32| words_to_bytes(&[0x7E00_0285, 0xE000_2000 | op << 18 | offset, 0x8001_0400, S_ENDPGM]);
    // (case, [w0, extra w1 bits], stride, FORMAT, [OOB_SELECT, extra w3 bits], offset, strided)
    type Case = (&'static str, [u32; 2], u32, u32, [u32; 2], u32, bool);
    let cases: [Case; 19] = [
        ("32_FLOAT in a stride of 4", [0x1000, 0], 4, 22, [0, 0], 0, true),
        ("32_FLOAT in a stride of 16, OOB_SELECT 1", [0x1000, 0], 16, 22, [1, 0], 0, true),
        ("CACHE_SWIZZLE is no swizzle", [0x1000, 1 << 30], 4, 22, [0, 0], 0, true),
        ("16_16_16_16 at offset 8 of a stride of 16", [0x1000, 0], 16, 71, [0, 0], 8, true),
        ("8_UNORM at any byte", [0x1003, 0], 3, 1, [0, 0], 1, true),
        ("an element past the stride", [0x1000, 0], 2, 22, [0, 0], 0, false),
        ("16_UNORM in a stride of 1 (measured hang)", [0x1000, 0], 1, 7, [0, 0], 0, false),
        ("offset + element past the stride", [0x1000, 0], 8, 22, [0, 0], 8, false),
        ("stride 0", [0x1000, 0], 0, 22, [1, 0], 0, false),
        ("base off the format's alignment", [0x1002, 0], 4, 22, [0, 0], 0, false),
        ("stride off the format's alignment", [0x1000, 0], 6, 22, [0, 0], 0, false),
        ("offset off the format's alignment", [0x1000, 0], 16, 22, [0, 0], 2, false),
        ("16_16_16_16 two bytes off", [0x1002, 0], 16, 71, [0, 0], 0, false),
        ("OOB_SELECT 2", [0x1000, 0], 4, 22, [2, 0], 0, false),
        ("OOB_SELECT 3", [0x1000, 0], 4, 22, [3, 0], 0, false),
        ("ADD_TID_ENABLE", [0x1000, 0], 4, 22, [0, 1 << 23], 0, false),
        ("SWIZZLE_ENABLE", [0x1000, 1 << 31], 4, 22, [0, 0], 0, false),
        ("FORMAT 0", [0x1000, 0], 4, 0, [0, 0], 0, false),
        ("10_11_11_UNORM, which GFX12 lacks", [0x1000, 0], 4, 30, [0, 0], 0, false),
    ];
    for (access, op, tap) in [("load", 0, TYPED_LOAD_TAP), ("store", 4, TYPED_STORE_TAP)] {
        for (case, [w0, w1_bits], stride, format, [oob, w3_bits], offset, strided) in cases {
            let words = translate_gfx10_to_spirv(&program(op, offset), &opts).unwrap().words;
            let w1 = w1_bits | stride << 16;
            let w3 = oob << 28 | w3_bits | format << 12 | SELECTORS;
            let mut sgprs = [0; 16];
            sgprs[4..8].copy_from_slice(&[w0, w1, RECORDS, w3]);
            let mut mem = HashMap::new();
            eval_spirv_lane0_traced_with_push(&words, &sgprs, &mut mem);
            let [host_w0, host_w1, records, host_w3, voff, soff, index, at]: [u32; 8] = std::array::from_fn(|k| mem[&(tap + 4 * k as u64)]);
            if strided {
                assert_eq!([host_w0, host_w1, records], [w0, stride << 16, RECORDS], "{access}, {case}: the console's base, stride and records");
                assert_eq!(host_w3 >> 28 & 3, 1, "{access}, {case}: OOB_SELECT 1 checks the index alone");
                assert_eq!(host_w3 >> 12 & 0x3F, super::mem::gfx11_buffer_format(format), "{access}, {case}: the host's FORMAT");
                assert_eq!(host_w3 & 1 << 23, 0, "{access}, {case}: no ADD_TID_ENABLE");
                assert_eq!([voff, soff, index, at], [0, 0, INDEX, offset], "{access}, {case}: by index at the instruction's offset");
            } else {
                assert_eq!([records, host_w3 >> 28 & 3, index], [RAW_RECORDS, 3, 0], "{access}, {case}: the unstrided raw V#, no index");
                assert_eq!(host_w1 >> 16 & 0x3FFF, 0, "{access}, {case}: no stride on the raw V#");
            }
        }
    }
}

const SAMPLE_TAP: u64 = 0xDE5C_0000;

/// The T# and S# the module's `RADV.raw_desc` sample receives, run with `sgprs` as its user SGPRs.
fn sampled_descriptors(words: &[u32], sgprs: &[u32; 16]) -> ([u32; 8], [u32; 4]) {
    let mut mem = HashMap::new();
    eval_spirv_lane0_traced_with_push(words, sgprs, &mut mem);
    let tapped = |k: u64| mem[&(SAMPLE_TAP + 4 * k)];
    (std::array::from_fn(|k| tapped(k as u64)), std::array::from_fn(|k| tapped(8 + k as u64)))
}

fn glsl_ops(words: &[u32]) -> Vec<u32> {
    find_ext_inst_word_counts(words, "GLSL.std.450")
        .into_iter()
        .map(|(op, _)| op)
        .collect()
}

#[test]
fn absolute_values_are_selects_where_the_hosts_compiler_drops_sabs() {
    // NVIDIA's compiler left an all-zero instruction for one `SAbs`, and the card stopped on it (Xid 13).
    use Arg::{S, V};
    const OUT: u64 = 0x2000_0000;
    let scalar = |name: &str, srcs: &[u32]| {
        let args: Vec<Arg> = (0..srcs.len() as u8).map(|k| S(2 + k)).collect();
        let mut words: Vec<Vec<u32>> = srcs.iter().enumerate().map(|(k, &x)| s_mov(2 + k as u8, x)).collect();
        words.push(asm(name, Some(S(8)), &args));
        words.push(asm("v_mov_b32", Some(V(4)), &[S(8)]));
        words
    };
    let vector = |name: &str, srcs: [u32; 3]| {
        let mut words: Vec<Vec<u32>> = srcs.iter().enumerate().map(|(k, &x)| v_mov(5 + k as u8, x)).collect();
        words.push(asm(name, Some(V(4)), &[V(5), V(6), V(7)]));
        words
    };
    let cases = [
        (scalar("s_abs_i32", &[0xffff_fff9]), 7),
        (scalar("s_abs_i32", &[0x8000_0000]), 0x8000_0000),
        (scalar("s_abs_i32", &[5]), 5),
        (scalar("s_absdiff_i32", &[3, 10]), 7),
        (scalar("s_absdiff_i32", &[0xffff_fffb, 4]), 9),
        (vector("v_sad_u16", [0x0003_0010, 0x0007_0001, 100]), 119),
        (vector("v_sad_u8", [0x0102_0304, 0x0403_0201, 1]), 9),
        (vector("v_msad_u8", [0x0002_0304, 0x0403_0201, 0]), 5),
    ];
    let sabs = |words: &[u32]| glsl_ops(words).iter().filter(|&&op| op == GLSL_S_ABS).count();
    for (body, want) in cases {
        let mut words = body.clone();
        words.push(v_mov(0, OUT as u32));
        words.push(v_mov(1, 0));
        words.push(vec![0xDC70_8000, 0x007D_0400]); // global_store_dword v[0:1], v4, off
        for (abs_as_select, sabs_left) in [(true, false), (false, true)] {
            let target = Target { abs_as_select, ..Target::default() };
            let options = ShaderOptions { target, ..single_wave32() };
            let compiled = checked(&program(&words), &options);
            assert_eq!(sabs(&compiled.words) > 0, sabs_left, "{body:x?} abs_as_select={abs_as_select}");
            // The test evaluator has no `SAbs`: the values are checked where the selects stand in for it.
            if abs_as_select {
                let mut mem = HashMap::from([(OUT, 0xdead_beef)]);
                eval_spirv_lane0(&compiled.words, &mut mem);
                assert_eq!(mem[&OUT], want, "{body:x?}");
            }
        }
    }
}

/// f32 arithmetic is IEEE single precision, round to nearest even, with `Fma` fused as the
/// AMD host does it; group operations act as one lane where every lane agrees. Refuses a module
/// that stores a value the host may give differently (`Value::undefined`): rather than pick an
/// answer for the driver.
fn eval_spirv_lane0(words: &[u32], mem: &mut HashMap<u64, u32>) {
    eval_spirv_lane0_with_push(words, &[], mem);
}

fn eval_spirv_lane0_with_push(words: &[u32], push: &[u32], mem: &mut HashMap<u64, u32>) {
    simt::lane_zero(words, push, 0, mem).defined();
}

fn eval_spirv_lane0_traced(words: &[u32], mem: &mut HashMap<u64, u32>) -> BTreeSet<u64> {
    eval_spirv_lane0_traced_with_push(words, &[], mem)
}

fn eval_spirv_lane0_traced_with_push(words: &[u32], push: &[u32], mem: &mut HashMap<u64, u32>) -> BTreeSet<u64> {
    simt::lane_zero(words, push, 0, mem).undefined
}

struct Bytes<'a>(u64, &'a [u8]);

impl crate::gfx10::exec::Host for Bytes<'_> {
    fn read(&mut self, addr: u64, out: &mut [u8]) -> bool {
        let Some(offset) = addr.checked_sub(self.0) else { return false };
        let Some(bytes) = self.1.get(offset as usize..).and_then(|b| b.get(..out.len())) else {
            return false;
        };
        out.copy_from_slice(bytes);
        true
    }
}

mod denormals;
mod memory_forms;
mod merged_seeded;
mod mesh_stream;
mod ray_nodes;
pub(super) mod simt;
mod typed_norm_loads;
mod wave64;
mod wave_plan;

/// The words of each region, from its address on.
fn words_at(regions: &[(u64, &[u32])]) -> Vec<(u64, u32)> {
    regions.iter().flat_map(|&(at, words)| words.iter().enumerate().map(move |(k, &w)| (at + 4 * k as u64, w))).collect()
}

/// `s[first..first + n]` stored at `out` on, through `v4` and `v[2:3]`.
fn store_sgprs(first: u16, n: u32, out: u64) -> Vec<Vec<u32>> {
    let mut insns = vec![address(2, out)];
    for k in 0..n {
        insns.extend([asm("v_mov_b32", Some(Arg::V(4)), &[Arg::Code(first + k as u16)]), global_store(2, 4, 4 * k)]);
    }
    insns
}

#[test]
fn sbuffer_loads_match_the_interpreter_across_vsharp_rewrites() {
    const BASE_A: u64 = 0x5000_0000;
    const BASE_B: u64 = 0x5000_1000;
    const OUT: u64 = 0x5000_2000;

    let data_a: [u32; 32] = std::array::from_fn(|i| 0xA000_0000 + i as u32);
    let data_b: [u32; 32] = std::array::from_fn(|i| 0xB000_0000 + i as u32);

    let sbuf = |op: u32, sdata: u8, sbase: u8, soff_code: u8, imm: u32| -> Vec<u32> {
        vec![
            0xF400_0000 | (op << 18) | (u32::from(sdata) << 6) | u32::from(sbase >> 1),
            (u32::from(soff_code) << 25) | (imm & 0x001F_FFFF),
        ]
    };

    let struct_code = program(&[
        sbuf(8, 20, 12, 125, 0x04),
        sbuf(8, 21, 12, 4, 0x00),
        sbuf(9, 22, 12, 4, 0x00),
        sbuf(9, 24, 12, 4, 0x10),
        vec![0x8004_8404], // s_add_u32 s4, s4, 4
        sbuf(9, 26, 12, 4, 0x00),
        vec![0x800C_900C], // s_add_u32 s12, s12, 16
        sbuf(8, 28, 12, 125, 0x00),
    ]);
    for host_gfx in [HostGfx::Gfx10_3, HostGfx::Gfx12] {
        let opts = ShaderOptions { workgroup_size: [32, 1, 1], target: Target { gfx: host_gfx, ..Target::default() }, ..ShaderOptions::default() };
        translate_gfx10_to_spirv(&struct_code, &opts).unwrap();
        checked(&struct_code, &ShaderOptions { strip_custom_ext_for_validation: true, ..opts });
    }

    let mut insns = vec![
        sbuf(8, 20, 0, 125, 0x04),
        sbuf(8, 21, 0, 4, 0x00),
        sbuf(9, 22, 0, 4, 0x00),
        sbuf(9, 24, 0, 4, 0x08),
        vec![0xBF06_8005], // s_cmp_eq_u32 s5, 0
        vec![0xBF85_0001], // s_cbranch_scc1 +1 (skip s_mov_b32)
        vec![0xBE80_0306], // s_mov_b32 s0, s6
        sbuf(8, 26, 0, 4, 0x00),
        vec![0xBE82_0384], // s_mov_b32 s2, 4
        sbuf(8, 27, 0, 125, 0x00),
        // r8: offset 4 is now OOB (8 > 4) — proves s2 clobber invalidated cached V#
        sbuf(8, 28, 0, 125, 0x04),
    ];
    let prefix_code = program(&insns);
    insns.extend(store_sgprs(20, 9, OUT));
    let full_code = program(&insns);

    for (label, soff, branch_flag, stride, records) in [
        ("in-bounds unstrided, branch not taken", 0x08u32, 0u32, 0u32, 64u32),
        ("in-bounds unstrided, branch taken (V# B)", 0x08, 1, 0, 64),
        ("unaligned soff, partial tail", 0x09, 0, 0, 15),
        ("x1 imm==0 exact OOB boundary", 0x10, 0, 0, 16),
        ("strided buffer", 0x04, 1, 8, 4),
        ("empty buffer", 0x00, 0, 0, 0),
    ] {
        let vsharp = [
            BASE_A as u32,
            ((BASE_A >> 32) as u32 & 0xFFFF) | ((stride & 0x3FFF) << 16),
            records,
            0,
        ];
        let memory = words_at(&[(BASE_A, &data_a), (BASE_B, &data_b)]);
        let end = console(&Program::new(&prefix_code, false).unwrap(), &mut Words(&memory), |w| {
            w.s[0..4].copy_from_slice(&vsharp);
            w.s[4..7].copy_from_slice(&[soff, branch_flag, BASE_B as u32]);
        });
        let expected = end.s[20..29].to_vec();

        for (stage, host_gfx) in [
            (ShaderStage::Compute, HostGfx::Gfx10_3),
            (ShaderStage::Compute, HostGfx::Gfx12),
            (ShaderStage::Pixel, HostGfx::Gfx10_3),
        ] {
            let opts = ShaderOptions {
                stage,
                user_sgpr_count: 8,
                target: Target { gfx: host_gfx, ..Target::default() },
                ..single_wave32()
            };
            let compiled = translate_gfx10_to_spirv(&full_code, &opts).unwrap();
            assert!(compiled.uses_raw_desc);
            if stage == ShaderStage::Compute {
                let mut mem: HashMap<u64, u32> = memory.iter().copied().collect();
                let push = [vsharp[0], vsharp[1], vsharp[2], vsharp[3], soff, branch_flag, BASE_B as u32, 0];
                eval_spirv_lane0_with_push(&compiled.words, &push, &mut mem);
                let got: Vec<u32> = (0..9).map(|k| mem.get(&(OUT + 4 * k as u64)).copied().unwrap_or(0)).collect();
                assert_eq!(got, expected, "{label} ({stage:?} {host_gfx:?})");
            } else {
                // A pixel stage passes the title's V# through too: no window over it.
            }

            checked(&full_code, &ShaderOptions { strip_custom_ext_for_validation: true, ..opts });
        }
    }
}

#[test]
fn gfx12_tsharp_and_ssharp_shuffles_are_compact_and_valid() {
    let bfe = |v: u32, at: u32, n: u32| (v >> at) & ((1u32 << n) - 1);
    let bfi = |base: u32, v: u32, at: u32, n: u32| {
        let m = ((1u32 << n) - 1) << at;
        (base & !m) | ((v << at) & m)
    };
    let code = [0xF08C_0108, 0x0402_0000, S_ENDPGM];
    // The S# is converted where the program makes it of literals, in s[0:3] here.
    let with_s_sharp = |s_sharp: [u32; 4]| {
        let mut words: Vec<u32> = (0..4u8)
            .flat_map(|k| s_mov(k, s_sharp[usize::from(k)]))
            .collect();
        words.extend(code);
        words_to_bytes(&words)
    };
    let opts = ShaderOptions { workgroup_size: [32, 1, 1], target: Target { gfx: HostGfx::Gfx12, ..Target::default() }, ..ShaderOptions::default() };
    translate_gfx10_to_spirv(&words_to_bytes(&code), &opts).unwrap();
    checked(
        &words_to_bytes(&code),
        &ShaderOptions { strip_custom_ext_for_validation: true, ..opts.clone() },
    );

    // The emitted shuffles against the bit fields moved one at a time, each bit alone and all together.
    for bit in 0..32u32 {
        let x = 1u32 << bit;
        for (t1, t3, [s1, s2, s3]) in [(x, 0, [x, 0, 0]), (0, x, [0, x, 0]), (x, !x, [0, 0, x]), (u32::MAX, u32::MAX, [u32::MAX; 3])] {
            let moved = bfe(t1, 25, 5);
            let base = bfi(bfe(t3, 12, 4), bfe(moved, 3, 1), 4, 1);
            let last = bfi(bfe(t3, 16, 4), bfe(moved, 4, 1), 4, 1);
            let want_t = (bfi(t1, base, 25, 5), bfi(bfi(t3, moved, 12, 3), last, 15, 5));

            let perf_mip = bfe(s1, 24, 4);
            let want_s = [
                bfi(bfi(bfi(0, bfe(s1, 0, 12), 0, 13), bfe(s1, 12, 12), 13, 13), bfe(s1, 28, 4), 28, 4),
                bfi(s2 & 0x2FFF_FFFF, perf_mip, 30, 2),
                bfi(bfi(bfi(0, bfe(perf_mip, 2, 2), 0, 2), bfe(s3, 0, 12), 18, 12), bfe(s3, 30, 2), 30, 2),
            ];

            let mut sgprs = [0; 16];
            (sgprs[9], sgprs[11]) = (t1, t3);
            let converted = translate_gfx10_to_spirv(&with_s_sharp([0, s1, s2, s3]), &opts).unwrap();
            let (t, s) = sampled_descriptors(&converted.words, &sgprs);
            assert_eq!((t[1], t[3]), want_t, "T# {t1:#010x} {t3:#010x}");
            assert_eq!(s[1..], want_s, "S# {s1:#010x} {s2:#010x} {s3:#010x}");
        }
    }
}

#[test]
fn table_cbv_lowering_matches_interpreter_on_partial_and_strided_loads() {
    use crate::native::{ResourceType, RootType, UsedResource};
    use super::HashedTableCbvs;

    const TABLE: u64 = 0x4200_0000;
    const DATA: u64 = TABLE + 256;
    const OUT: u64 = TABLE - 1024;
    const TABLE_OFF: u32 = 0x40;

    let samples: [u32; 24] = std::array::from_fn(|i| 0x1100_0000 + (i as u32 + 1) * 11);

    let prefix = |dwords: u8, imm_offset: u32| {
        let op = [1, 2, 4, 8, 16].iter().position(|&n| n == dwords).unwrap() as u32 + 8;
        vec![
            vec![0xbe88_0304, 0xbe89_0380],                                              // s8 = s4, s9 = 0
            vec![0xf408_0304, (125u32 << 25) | (TABLE_OFF & 0x001F_FFFF)],               // s_load_dwordx4 s[12:15], s[8:9], TABLE_OFF
            vec![0xf400_0506 | (op << 18), (125u32 << 25) | (imm_offset & 0x001F_FFFF)], // s_buffer_load_dword* s[20:..], s[12:15], imm_offset
        ]
    };

    let cbv = UsedResource {
        kind: ResourceType::Cbv,
        root: RootType::Table,
        table_offset_dwords: TABLE_OFF / 4,
        lower_bound: 0,
        stride: 0,
        dwords: 4,
        user_data: 4,
        slot: 0,
    };

    struct Case {
        label: &'static str,
        dwords: u8,
        imm_offset: u32,
        w0: u32,
        stride: u32,
        records: u32,
    }
    let mut cases = Vec::new();
    for extent in [16u32, 12, 8, 4, 0, 3, 7, 11, 15] {
        cases.push(Case { label: "x4 offset 0", dwords: 4, imm_offset: 0, w0: DATA as u32, stride: 0, records: extent });
    }
    cases.extend([
        Case { label: "x4 offset 4 extent 12", dwords: 4, imm_offset: 4, w0: DATA as u32, stride: 0, records: 12 },
        Case { label: "x4 offset 7 unaligned extent 15", dwords: 4, imm_offset: 7, w0: DATA as u32 | 3, stride: 0, records: 15 },
        Case { label: "x1 offset 8 extent 12", dwords: 1, imm_offset: 8, w0: DATA as u32, stride: 0, records: 12 },
        Case { label: "x1 offset 8 extent 11", dwords: 1, imm_offset: 8, w0: DATA as u32, stride: 0, records: 11 },
        Case { label: "x2 offset 0 extent 4", dwords: 2, imm_offset: 0, w0: DATA as u32, stride: 0, records: 4 },
        Case { label: "x2 offset 0 extent 8", dwords: 2, imm_offset: 0, w0: DATA as u32, stride: 0, records: 8 },
        Case { label: "x8 offset 4 partial 20", dwords: 8, imm_offset: 4, w0: DATA as u32, stride: 0, records: 20 },
        Case { label: "x16 offset 0 partial 35", dwords: 16, imm_offset: 0, w0: DATA as u32, stride: 0, records: 35 },
        Case { label: "x16 offset 0 full 64", dwords: 16, imm_offset: 0, w0: DATA as u32, stride: 0, records: 64 },
        Case { label: "x4 strided partial 1x12", dwords: 4, imm_offset: 0, w0: DATA as u32, stride: 12, records: 1 },
        Case { label: "x4 strided >4GiB 0x20000001x8", dwords: 4, imm_offset: 8, w0: DATA as u32, stride: 8, records: 0x2000_0001 },
        Case { label: "x16 strided max 0xffffffffx0x3fff", dwords: 16, imm_offset: 0, w0: DATA as u32, stride: 0x3fff, records: 0xffff_ffff },
        Case { label: "x4 null descriptor", dwords: 4, imm_offset: 0, w0: 0, stride: 0, records: 0 },
    ]);

    let push = [0, 0, 0, 0, TABLE as u32, 0, 0, 0];

    for case in &cases {
        let code = program(&[prefix(case.dwords, case.imm_offset), store_sgprs(20, u32::from(case.dwords), OUT)].concat());
        let vsharp = if case.w0 == 0 {
            [0; 4]
        } else {
            [
                case.w0,
                ((DATA >> 32) as u32 & 0xFFFF) | ((case.stride & 0x3FFF) << 16),
                case.records,
                0,
            ]
        };

        let memory = words_at(&[(TABLE + u64::from(TABLE_OFF), &vsharp), (DATA, &samples)]);
        let start = |w: &mut Wave| w.s[4] = TABLE as u32;
        let end = console(&Program::new(&program(&prefix(case.dwords, case.imm_offset)), false).unwrap(), &mut Words(&memory), start);
        let expected = end.s[20..20 + usize::from(case.dwords)].to_vec();

        let configs = [
            ("sw-base", HostGfx::Gfx10_3, true, false, false),
            ("sw-cbv", HostGfx::Gfx10_3, true, true, false),
            ("sw-cbv-rebased", HostGfx::Gfx10_3, true, true, true),
            ("native-base", HostGfx::Gfx12, false, false, false),
            ("native-cbv", HostGfx::Gfx12, false, true, false),
        ];
        for (mode, host_gfx, full_buffers, specialize, rebased) in configs {
            let target = if rebased {
                Target { gfx: host_gfx, descriptors: super::Descriptors::Indexed, addresses: super::Addresses::Rebased, ..Target::default() }
            } else {
                Target { gfx: host_gfx, ..Target::default() }
            };
            let opts = ShaderOptions {
                user_sgpr_count: 8,
                target,
                full_buffers,
                table_cbvs: if specialize { HashedTableCbvs(vec![cbv]) } else { HashedTableCbvs::default() },
                ..single_wave32()
            };
            let compiled = translate_gfx10_to_spirv(&code, &opts).unwrap();
            if full_buffers {
                assert_spirv_valid(&compiled.as_bytes());
            } else {
                assert!(compiled.uses_raw_desc);
            }
            let fill = (0..u64::from(case.dwords)).map(|k| (OUT + 4 * k, 0xa5a5_a5a5));
            let mut mem: HashMap<u64, u32> = memory.iter().copied().chain(fill).chain([(0, 0xDEAD_BEEF)]).collect();
            let first = DATA + u64::from(case.imm_offset & !3);
            let bytes = 4 * expected.iter().take_while(|&&w| w != 0).count() as u64;
            let end = if rebased { first + bytes } else { 0 };
            let loads = simt::lane_zero(&compiled.words, &push, end, &mut mem).defined();
            if rebased {
                let table = TABLE + u64::from(TABLE_OFF);
                // Out-of-bounds words intentionally redirect to arena offset 0 (`(0, 4)`) and are
                // masked to zero by `OpSelect`; no other out-of-range read may occur.
                assert!(loads.iter().all(|&(at, n)| {
                    (at == 0 && n == 4)
                        || (at >= table && at + n <= table + 16)
                        || (at >= first && at + n <= end)
                }), "{}: {loads:x?}", case.label);
            }
            let got: Vec<u32> = (0..u64::from(case.dwords)).map(|k| mem[&(OUT + 4 * k)]).collect();
            assert_eq!(
                got, expected,
                "{} (records={}) [{mode}]: got {got:#x?}, interpreter {expected:#x?}",
                case.label, case.records
            );
        }
    }
}

#[test]
fn rebased_table_cbv_clamps_to_arena_bounds_without_branches() {
    use crate::native::{ResourceType, RootType, UsedResource};
    use super::HashedTableCbvs;

    // Arrange
    const ARENA_SIZE: u64 = 1 << 37;
    const HIGH: u64 = 0xa_13ff_fcb0;
    const TABLE: u64 = 0x4200_0000;
    const OUT: u64 = 0x4200_0400;
    const TABLE_OFF: u32 = 0x40;
    let mut insns = vec![
        vec![0xbe88_0304, 0xbe89_0380],                                       // s8 = s4, s9 = 0
        vec![0xf408_0304, (125u32 << 25) | (TABLE_OFF & 0x001F_FFFF)],        // s_load_dwordx4 s[12:15], s[8:9], TABLE_OFF
        vec![0xf400_0506 | (10u32 << 18), 125u32 << 25],                      // s_buffer_load_dwordx4 s[20:23], s[12:15], 0
    ];
    insns.extend(store_sgprs(20, 4, OUT));
    let code = program(&insns);
    let cbv = UsedResource {
        kind: ResourceType::Cbv,
        root: RootType::Table,
        table_offset_dwords: TABLE_OFF / 4,
        lower_bound: 0,
        stride: 0,
        dwords: 4,
        user_data: 4,
        slot: 0,
    };
    let opts = ShaderOptions {
        user_sgpr_count: 8,
        target: Target {
            gfx: HostGfx::Gfx10_3,
            addresses: super::Addresses::Rebased,
            descriptors: super::Descriptors::Indexed,
            ..Target::default()
        },
        full_buffers: true,
        table_cbvs: HashedTableCbvs(vec![cbv]),
        ..single_wave32()
    };
    let compiled = checked(&code, &opts);
    let push = [0, 0, 0, 0, TABLE as u32, 0, 0, 0];

    let cases = [
        ("three 16-byte records above 4 GiB in a 128 GiB arena", HIGH, 16, 3, [0x400, 7, 23, 45]),
        ("straddles arena end (2 in-bounds words, 2 past arena)", ARENA_SIZE - 8, 0, 16, [0x1122_3344, 0x5566_7788, 0, 0]),
        ("starts exactly at arena end", ARENA_SIZE, 0, 16, [0; 4]),
        ("high address near 48-bit limit does not wrap", 0x0000_FFFF_FFFF_FFF0, 0, 16, [0; 4]),
    ];

    // Act & Assert
    // Only the 4 trailing `global_store_dword` arena guards emit selection merges.
    // NVIDIA 620.85.02 can fold select(base < size, size - base, 0)
    // to zero for the high, in-range descriptor. The interpreter alone
    // cannot reproduce that driver optimization.
    let mut differences = HashMap::new();
    let mut comparisons = HashMap::new();
    for (op, args) in spirv_ops(&compiled.words) {
        match (op, args) {
            (OP_I_SUB, [_, id, size, base]) => { differences.insert(*id, (*base, *size)); }
            (OP_U_LESS_THAN, [_, id, base, size]) => { comparisons.insert(*id, (*base, *size)); }
            (OP_SELECT, [_, _, cond, yes, _]) if differences.contains_key(yes) => {
                assert_ne!(comparisons.get(cond), differences.get(yes), "mask the narrowed length instead of the arena remainder");
            }
            _ => {}
        }
    }
    for (label, base, stride, records, want) in cases {
        let vsharp = [base as u32, ((base >> 32) as u32 & 0xFFFF) | (stride << 16), records, 0];
        let words = [(0, 0xDEAD_BEEF), (HIGH, 0x400), (HIGH + 4, 7), (HIGH + 8, 23), (HIGH + 12, 45), (ARENA_SIZE - 8, 0x1122_3344), (ARENA_SIZE - 4, 0x5566_7788)];
        let fill = (0..4).map(|k| (OUT + 4 * k, 0xa5a5_a5a5));
        let mut mem: HashMap<u64, u32> = words.into_iter().chain(words_at(&[(TABLE + u64::from(TABLE_OFF), &vsharp)])).chain(fill).collect();
        let loads = simt::lane_zero(&compiled.words, &push, ARENA_SIZE, &mut mem).defined();
        let outside = loads.iter().any(|&(addr, bytes)| addr.checked_add(bytes).is_none_or(|e| e > ARENA_SIZE));
        assert!(!outside, "{label}: read outside arena: {loads:x?}");
        let got = [mem[&OUT], mem[&(OUT + 4)], mem[&(OUT + 8)], mem[&(OUT + 12)]];
        assert_eq!(got, want, "{label}");
    }
}

fn indexed_literal_image(ssharp: [u32; 4], mimg: u32) -> super::CompiledShader {
    let options = ShaderOptions {
        stage: ShaderStage::Pixel,
        target: Target {
            descriptors: super::Descriptors::Indexed,
            ..Target::default()
        },
        ..ShaderOptions::default()
    };
    let mut words = Vec::new();
    for (reg, word) in ssharp.into_iter().enumerate() {
        words.extend([0xBE90_03FF + ((reg as u32) << 16), word]);
    }
    words.extend([mimg, 0x0082_0004, S_ENDPGM]);
    let compiled = checked(&words_to_bytes(&words), &options);
    compiled
}

#[test]
fn indexed_samples_remove_width_bits_before_clamping_the_slot() {
    use super::indexed_abi::{NUM_F32, SDIM_1D, SDIM_2D, sampled_binding};

    for (dim, mimg) in [(SDIM_1D, 0xF080_0100), (SDIM_2D, 0xF080_0108)] {
        let compiled = indexed_literal_image([0; 4], mimg);
        let binding = sampled_binding(NUM_F32, dim);
        let ops = || spirv_ops(&compiled.words);
        let (_, array) = ops()
            .find(|(op, a)| *op == OP_DECORATE && a[1..] == [DEC_BINDING, binding])
            .expect("sampled binding");
        let (_, access) = ops()
            .find(|(op, a)| *op == OP_ACCESS_CHAIN && a[2] == array[0])
            .expect("sampled access");
        let definition = |opcode, id| {
            ops().find(|(op, a)| *op == opcode && a[1] == id).map(|(_, a)| a)
        };
        let clamp = definition(OP_EXT_INST, access[3]).expect("clamped slot");
        assert_eq!(clamp[3], GLSL_U_MIN);
        let masked = definition(OP_BITWISE_AND, clamp[4]).expect("width removed before the clamp");
        assert_eq!(definition(OP_CONSTANT, masked[3]).unwrap()[2], 0x3FFF_FFFF);
        let slot = definition(OP_SELECT, masked[2]).unwrap();
        let valid = definition(OP_I_EQUAL, slot[2]).unwrap();
        let tag = definition(OP_BITWISE_AND, valid[2]).unwrap();
        assert_eq!(definition(OP_CONSTANT, tag[3]).unwrap()[2], 0xFFFF_0040);
    }
}

fn rebased_from_arena(defs: &HashMap<u32, (u32, &[u32])>, globals: u32, id: u32, depth: u32) -> bool {
    let Some(&(op, args)) = defs.get(&id) else { return false };
    if op != OP_I_ADD || depth > 4 {
        return false;
    }
    let first = args[2];
    let arena = defs.get(&first).is_some_and(|&(op, a)| {
        op == OP_LOAD
            && defs.get(&a[2]).is_some_and(|&(op, chain)| {
                op == OP_ACCESS_CHAIN
                    && chain[2] == globals
                    && defs.get(&chain[3]).is_some_and(|&(op, c)| op == OP_CONSTANT && c[2] == 0)
            })
    });
    arena || rebased_from_arena(defs, globals, first, depth + 1)
}

#[test]
fn rebased_addresses_reach_every_title_access_through_the_arena() {
    let code = words_to_bytes(&[
        0xF408_0100, 0xFA00_0000, // s_load_dwordx4 s[4:7], s[0:1], 0
        0xF428_0202, 0xFA00_0000, // s_buffer_load_dwordx4 s[8:11], s[4:7], 0
        0xDC38_8000, 0x047D_0000, // global_load_dwordx4 v[4:7], v[0:1], off
        0xDC78_8000, 0x007D_0402, // global_store_dwordx4 v[2:3], v[4:7], off
        0xDC30_0000, 0x087D_0000, // flat_load_dword v8, v[0:1]
        0xDC70_0000, 0x007D_0802, // flat_store_dword v[2:3], v8
        S_ENDPGM,
    ]);
    // Stripped for spirv-val, and as the card gets it, where GFX10.3 would take buffer accesses
    // on the card's own descriptors (`native_buffers`), which carry unrebased title addresses.
    let rebased_pointers = |addresses, stripped: bool| {
        let opts = ShaderOptions {
            target: Target { descriptors: super::Descriptors::Indexed, addresses, ..Target::default() },
            strip_custom_ext_for_validation: stripped,
            ..ShaderOptions::default()
        };
        let compiled = translate_gfx10_to_spirv(&code, &opts).unwrap();
        if stripped {
            assert_spirv_valid(&compiled.as_bytes());
        } else if addresses == super::Addresses::Rebased {
            assert!(!compiled.uses_raw_desc, "rebased takes no access on the card's own descriptors");
            assert!(find_ext_inst_word_counts(&compiled.words, RADV_RAW_DESC_EXT_NAME).is_empty());
        }
        let insts = spirv_insts(&compiled.words);
        let defs: HashMap<u32, (u32, &[u32])> = insts
            .iter()
            .filter(|(op, a)| a.len() >= 2 && matches!(*op, OP_I_ADD | OP_LOAD | OP_ACCESS_CHAIN | OP_CONSTANT))
            .map(|&(op, a)| (a[1], (op, a)))
            .collect();
        let decorated = |dec: u32, value: u32| -> BTreeSet<u32> {
            insts.iter().filter(|(op, a)| *op == OP_DECORATE && a.len() == 3 && a[1] == dec && a[2] == value).map(|(_, a)| a[0]).collect()
        };
        let globals = decorated(DEC_DESCRIPTOR_SET, 0).intersection(&decorated(DEC_BINDING, 0)).next().copied();
        let pointers: Vec<u32> =
            insts.iter().filter(|(op, a)| *op == OP_CONVERT_U_TO_PTR && a.len() >= 3).map(|(_, a)| a[2]).collect();
        let rebased = globals.map_or(0, |g| pointers.iter().filter(|&&at| rebased_from_arena(&defs, g, at, 0)).count());
        (pointers.len(), rebased)
    };
    for stripped in [true, false] {
        let (pointers, rebased) = rebased_pointers(super::Addresses::Rebased, stripped);
        assert!(pointers >= 6, "stripped={stripped}: the six accesses make pointers: {pointers}");
        assert_eq!(rebased, pointers, "stripped={stripped}: every pointer to title memory starts at the arena");
        let (_, rebased) = rebased_pointers(super::Addresses::Identity, stripped);
        assert_eq!(rebased, 0, "stripped={stripped}: natively no pointer is rebased");
    }
}

#[test]
fn paired_compute_flattens_local_size_and_rebuilds_invocation_id() {
    const OUT: u64 = 0x0400_0000;
    let mut words = Vec::new();
    words.extend(asm("v_lshlrev_b32", Some(Arg::V(4)), &[Arg::Code(128 + 8), Arg::V(1)]));
    words.extend(asm("v_or_b32", Some(Arg::V(3)), &[Arg::V(0), Arg::V(4)]));
    words.extend(asm("v_lshlrev_b32", Some(Arg::V(5)), &[Arg::Code(128 + 16), Arg::V(2)]));
    words.extend(asm("v_or_b32", Some(Arg::V(3)), &[Arg::V(3), Arg::V(5)]));
    words.extend(asm("v_lshlrev_b32", Some(Arg::V(6)), &[Arg::Code(128 + 3), Arg::V(1)]));
    words.extend(asm("v_add_nc_u32", Some(Arg::V(6)), &[Arg::V(0), Arg::V(6)]));
    words.extend(asm("v_lshlrev_b32", Some(Arg::V(7)), &[Arg::Code(128 + 6), Arg::V(2)]));
    words.extend(asm("v_add_nc_u32", Some(Arg::V(6)), &[Arg::V(6), Arg::V(7)]));
    words.extend(asm("v_lshlrev_b32", Some(Arg::V(6)), &[Arg::Code(128 + 2), Arg::V(6)]));
    words.extend(asm("v_add_nc_u32", Some(Arg::V(8)), &[Arg::Lit(OUT as u32), Arg::V(6)]));
    words.extend(asm("v_mov_b32", Some(Arg::V(9)), &[Arg::Code(128)]));
    // global_store_dword v[8:9], v3, off (FLAT seg=2, op=0x1c, saddr=0x7d, data=v3, addr=v8)
    words.extend([0xDC70_8000, 0x007D_0308]);
    words.push(S_ENDPGM);
    let code = words_to_bytes(&words);

    let local_size_of = |spv: &[u32]| -> [u32; 3] {
        spirv_ops(spv)
            .find_map(|(op, a)| {
                (op == super::ops::OP_EXECUTION_MODE && a.len() >= 5 && a[1] == super::ops::EXEC_MODE_LOCAL_SIZE)
                    .then(|| [a[2], a[3], a[4]])
            })
            .expect("expected OpExecutionMode LocalSize")
    };
    let uses_local_id_builtin = |spv: &[u32]| -> bool {
        spirv_ops(spv).any(|(op, a)| {
            op == super::ops::OP_DECORATE
                && a.len() >= 3
                && a[1] == super::ops::DEC_BUILTIN
                && a[2] == super::ops::BUILTIN_LOCAL_INVOCATION_ID
        })
    };

    // Wave64::Paired flattens multi-dimensional compute groups to [N, 1, 1] with N % 32 == 0
    // (satisfying VUID-VkPipelineShaderStageCreateInfo-pNext-02757) and rebuilds LocalInvocationId
    // from LocalInvocationIndex. An aligned group and a native one keep the builtin.
    use super::Wave64::{Native, Paired};
    let on = |wave64: bool, workgroup_size: [u32; 3], mode| {
        ShaderOptions { wave64, workgroup_size, target: Target { wave64: mode, ..Target::default() }, strip_custom_ext_for_validation: true, ..ShaderOptions::default() }
    };
    for (opts, local_size, builtin) in [
        (on(true, [8, 8, 1], Paired), [64, 1, 1], false),
        (on(false, [8, 8, 1], Paired), [64, 1, 1], false),
        (on(true, [16, 16, 1], Paired), [256, 1, 1], false),
        (on(false, [4, 4, 2], Paired), [32, 1, 1], false),
        (on(true, [16, 1, 1], Paired), [64, 1, 1], false),
        (on(true, [64, 1, 1], Paired), [64, 1, 1], true),
        (on(true, [8, 8, 1], Native), [8, 8, 1], true),
    ] {
        let compiled = checked(&code, &opts);
        let wg = opts.workgroup_size;
        assert_eq!(local_size_of(&compiled.words), local_size, "wg={wg:?} wave64={}", opts.wave64);
        assert_eq!(uses_local_id_builtin(&compiled.words), builtin, "wg={wg:?}: the id from the index or the builtin");
        if !builtin {
            assert_eq!(compiled.workgroup_size, local_size, "wg={wg:?}");
        }
    }

    for [gx, gy, gz] in [[8u32, 8, 1], [4, 4, 2]] {
        let total = gx * gy * gz;
        let opts = ShaderOptions {
            wave64: false,
            workgroup_size: [gx, gy, gz],
            target: Target {
                wave64: super::Wave64::Paired,
                ..Target::default()
            },
            strip_custom_ext_for_validation: true,
            ..ShaderOptions::default()
        };
        let compiled = translate_gfx10_to_spirv(&code, &opts).unwrap();
        let mut mem = HashMap::new();
        simt::run_workgroup(&compiled.words, total as usize, &mut mem);
        for idx in 0..total {
            let x = idx % gx;
            let y = (idx / gx) % gy;
            let z = idx / (gx * gy);
            let slot = x + (y << 3) + (z << 6);
            let expected = x | (y << 8) | (z << 16);
            assert_eq!(
                mem.get(&(OUT + 4 * u64::from(slot))),
                Some(&expected),
                "group [{gx},{gy},{gz}] idx={idx} expected ({x},{y},{z})"
            );
        }
    }
}

const SLOT_BASE: u64 = 0x4200_0000;
const SLOT_OFF: u32 = 0x40;
const SLOT_OFF_B: u32 = 0x200;
const SLOT_WAIT: u32 = 0xBF8C_0000; // s_waitcnt 0
const SLOT_CMP: u32 = 0xBF06_8004; // s_cmp_eq_u32 s4, 0 (scc set when the condition word is 0)

/// Eight words whose word3 has the given type in its top nibble.
fn computed_slot_words(seed: u32, ty: u32) -> [u32; 8] {
    let mut w: [u32; 8] = std::array::from_fn(|k| seed.wrapping_mul(0x9E37_79B1).wrapping_add(0x1234_5 * (k as u32 + 1)) | 1);
    w[3] = (ty << 28) | (w[3] & 0x0FFF_FFFF);
    w
}

/// `s_load_dwordx8/x16 s[16:], s[0:1], soffset` with an immediate offset.
fn slot_load(dwords: u32, soffset: u32, imm: u32) -> Vec<u32> {
    vec![0xF400_0000 | ((if dwords == 8 { 3 } else { 4 }) << 18) | (16 << 6), (soffset << 25) | imm]
}

/// `image_sample v[0:3], v[4:5], s[rsrc:rsrc+7], s[8:11]`.
fn slot_image(rsrc: u32) -> Vec<u32> {
    vec![0xF080_0F08, ((rsrc / 4) << 16) | (2 << 21) | 4]
}

/// `s_mov_b32 s5, k`: marks which arm ran.
fn slot_mark(k: u32) -> u32 {
    0xBE85_0380 + k
}

/// `s_mov_b32 s[16..24], words` (an image T# put there by plain moves).
fn slot_preset(w: &[u32; 8]) -> Vec<u32> {
    (0..8).flat_map(|k| [0xBE80_03FF | ((16 + k as u32) << 16), w[k]]).collect()
}
/// The load of slot A by s2 (or a constant offset), `between`, then the sample on the T# at
/// s[16 + 8 * half:] (`r128`: a 128-bit one).
fn slot_straight(dwords: u32, by_sgpr: bool, half: u32, r128: bool, between: &[u32]) -> Vec<u32> {
    let load = if by_sgpr { slot_load(dwords, 2, 0) } else { slot_load(dwords, 125, SLOT_OFF) };
    let mut image = slot_image(16 + 8 * half);
    image[0] |= u32::from(r128) << 15;
    [load, vec![SLOT_WAIT], between.to_vec(), image].concat()
}

/// Runs `code` with slot A (16 words) at `s[0:1] + s2`, slot B at `+ s3` and the branch condition in
/// s4, then stores `s<stored>` (the T#'s word 3, the marker, or the loop count). Returns what the
/// sample received and the stored word.
fn computed_slot_flow(gfx: HostGfx, code: &[u32], stored: u32, cond: u32, a: &[u32], b: &[u32]) -> ([u32; 8], u32) {
    const OUT: u64 = 0x4300_0000;
    let mut words = code.to_vec();
    words.extend([
        0x7E08_0200 | stored, // v_mov_b32 v4, s<stored>
        0x7E04_02FF, OUT as u32, // v_mov_b32 v2, OUT
        0x7E06_0280, // v_mov_b32 v3, 0
        0xDC70_8000, 0x007D_0402, // global_store_dword v[2:3], v4, off
        S_ENDPGM,
    ]);
    let opts = ShaderOptions { target: Target { gfx, ..Target::default() }, ..ShaderOptions::default() };
    let shader = translate_gfx10_to_spirv(&words_to_bytes(&words), &opts).unwrap();
    let sgprs: [u32; 16] = std::array::from_fn(|k| [SLOT_BASE as u32, (SLOT_BASE >> 32) as u32, SLOT_OFF, SLOT_OFF_B, cond].get(k).copied().unwrap_or(0));
    let slots = [(SLOT_BASE + u64::from(SLOT_OFF), a), (SLOT_BASE + u64::from(SLOT_OFF_B), b)];
    let mut mem: HashMap<u64, u32> = words_at(&slots).into_iter().collect();
    eval_spirv_lane0_traced_with_push(&shader.words, &sgprs, &mut mem);
    (std::array::from_fn(|k| mem[&(SAMPLE_TAP + 4 * k as u64)]), mem.get(&OUT).copied().unwrap_or(0xDEAD_DEAD))
}

/// Control-flow shapes: (name, code, condition, marker the evaluator must end with, run-time slot (0 = A, 1 = B)
/// and word offset in it that the image at the end reads). In the loop the tap is the second iteration's sample.
fn computed_slot_shapes() -> Vec<(&'static str, Vec<u32>, u32, u32, usize, usize)> {
    let cat = |parts: &[&[u32]]| parts.concat();
    let (a, b) = (slot_load(8, 2, 0), slot_load(8, 3, 0));
    let img = slot_image(16);
    let wait = [SLOT_WAIT];
    let image_arms = |taken: u32| {
        // load; cmp; branch; F: mark 1, image, jump over T; T: mark 2, image
        let code = cat(&[&a, &wait, &[SLOT_CMP, 0xBF85_0004, slot_mark(1)], &img, &[0xBF82_0003, slot_mark(2)], &img]);
        ("image in the arm that runs", code, taken, 2 - taken, 0, 0)
    };
    let after_if = |cond: u32| {
        // load; cmp; branch over an arm that only marks; image after the merge
        let code = cat(&[&a, &wait, &[SLOT_CMP, 0xBF85_0001, slot_mark(1)], &img]);
        ("after an if whose arm leaves the T# alone", code, cond, cond, 0, 0)
    };
    let per_arm = |cond: u32| {
        // cmp; branch; F: load A, mark 1, jump; T: load B, mark 2; merge: image
        let code = cat(&[&[SLOT_CMP, 0xBF85_0005], &a, &wait, &[slot_mark(1), 0xBF82_0004], &b, &wait, &[slot_mark(2)], &img]);
        ("a different load in each arm", code, cond, 2 - cond, (1 - cond) as usize, 0)
    };
    let preset = slot_preset(&computed_slot_words(77, 9));
    let one_arm = {
        // image words moved in; cmp; the fall-through arm loads; image after the merge
        let code = cat(&[&preset, &[SLOT_CMP, 0xBF85_0004], &a, &wait, &[slot_mark(1)], &img]);
        ("load in one arm, other words left by the other", code, 1, 1, 0, 0)
    };
    let looped = {
        // preset words; L: image, load, wait, s_add_u32 s5, s5, 1; s_cmp_lg_u32 s5, s4; s_cbranch_scc1 L
        let code = cat(&[&preset, &img, &a, &wait, &[0x8005_8105, 0xBF07_0405, 0xBF85_FFF8]]);
        ("load after the image inside a loop", code, 2, 2, 0, 0)
    };
    let x16 = |half: u32| {
        let code = cat(&[&slot_load(16, 2, 0), &wait, &[0xBF82_0000], &slot_image(16 + 8 * half)]);
        ("x16 upper or lower half in a later block", code, 0, 0, 0, 8 * half as usize)
    };
    vec![image_arms(0), image_arms(1), after_if(0), after_if(1), per_arm(0), per_arm(1), one_arm, looped, x16(0), x16(1)]
}

/// The slot contents for a run: A holds two T#s of type `ty` (x16), B one more.
fn computed_slot_slots(ty: u32) -> (Vec<u32>, Vec<u32>) {
    ([computed_slot_words(91, ty), computed_slot_words(92, ty)].concat(), computed_slot_words(93, ty).to_vec())
}

/// Words loaded into a computed slot that are no image's give the sample a null T#, straight or loaded
/// in an earlier block; the SGPRs keep them.
#[test]
fn regression_computed_slot_non_image_words_give_a_null_t_sharp() {
    let straight = |dwords, half| slot_straight(dwords, true, half, false, &[]);
    for (seed, ty) in [(1, 0), (2, 3), (3, 7), (4, 0), (5, 7)] {
        let w = computed_slot_words(seed, ty);
        assert_eq!(computed_slot_flow(HostGfx::Gfx10_1, &straight(8, 0), 19, 0, &w, &[]), ([0; 8], w[3]), "type {ty} seed {seed}: words {w:#x?}");
    }
    for w in [[0x9a3c_5000, 0x0000_0009, 0x0001_2c40, 0x3101_4fac, 0, 0, 0, 0], [0x0001_18b9, 0, 0, 0, 0, 0, 0, 0]] {
        assert_eq!(computed_slot_flow(HostGfx::Gfx10_1, &straight(8, 0), 19, 0, &w, &[]).0, [0; 8]);
    }
    for half in [0, 1] {
        for (seed, ty) in [(11, 0), (12, 5), (13, 7)] {
            let (t, other) = (computed_slot_words(seed, ty), computed_slot_words(seed + 50, 12));
            let w = if half == 0 { [t, other].concat() } else { [other, t].concat() };
            assert_eq!(computed_slot_flow(HostGfx::Gfx10_1, &straight(16, half), 19, 0, &w, &[]), ([0; 8], w[3]), "half {half} type {ty}");
        }
    }
    let mut not_null = vec![];
    for ty in [0, 3, 7] {
        let (a, b) = computed_slot_slots(ty);
        for (name, code, cond, marker, _, off) in computed_slot_shapes() {
            let (got, ran) = computed_slot_flow(HostGfx::Gfx10_1, &code, 5, cond, &a, &b);
            assert_eq!(ran, marker, "{name} cond {cond}: the evaluator took another path");
            if got != [0; 8] {
                not_null.push(format!("{name} cond {cond} offset {off} type {ty}: {got:#x?}"));
            }
        }
    }
    assert!(not_null.is_empty(), "{} rows kept the loaded words: {not_null:#?}", not_null.len());
}

#[test]
fn rdna1_lane_elision_cache_key_marker_only_keys_gfx10_1() {
    use std::hash::{Hash, Hasher};
    #[derive(Default)]
    struct Bytes(Vec<u8>);
    impl Hasher for Bytes {
        fn finish(&self) -> u64 {
            0
        }
        fn write(&mut self, bytes: &[u8]) {
            self.0.extend_from_slice(bytes);
        }
    }
    let marker = b"pengvin-rdna1-lane-elision-v1";
    for gfx in [HostGfx::Gfx10_1, HostGfx::Gfx10_3, HostGfx::Gfx11, HostGfx::Gfx12] {
        let opts = ShaderOptions {
            target: Target { gfx, ..Target::default() },
            ..ShaderOptions::default()
        };
        let mut out = Bytes::default();
        opts.hash(&mut out);
        assert_eq!(
            out.0.windows(marker.len()).any(|w| w == marker),
            gfx == HostGfx::Gfx10_1,
            "{gfx:?}"
        );
    }
}

#[test]
fn rdna1_full_compute_waves_init_exec_skips_entry_ballot() {
    const OUT: u64 = 0x2000_0000;
    let a = |name: &str, dst: Option<Arg>, src: &[Arg]| {
        assemble(name, dst, src, Mods::default()).unwrap()
    };
    for wave64 in [false, true] {
        let mut words = Vec::new();
        words.extend(a("v_mov_b32", Some(Arg::V(1)), &[Arg::Code(126)]));
        words.extend(a("v_lshlrev_b32", Some(Arg::V(4)), &[Arg::Code(130), Arg::V(0)]));
        words.extend(a("v_add_nc_u32", Some(Arg::V(4)), &[Arg::Lit(OUT as u32), Arg::V(4)]));
        words.extend(a("v_mov_b32", Some(Arg::V(5)), &[Arg::Lit((OUT >> 32) as u32)]));
        words.extend([0xDC70_8000, 0x007D_0000 | (1 << 8) | 4]);
        words.push(S_ENDPGM);
        let code = words_to_bytes(&words);
        let opts = ShaderOptions {
            stage: ShaderStage::Compute,
            wave64,
            vgprs: 16,
            workgroup_size: [64, 1, 1],
            target: Target { gfx: HostGfx::Gfx10_1, ..Target::default() },
            strip_custom_ext_for_validation: true,
            ..ShaderOptions::default()
        };
        let compiled = translate_gfx10_to_spirv(&code, &opts).unwrap();
        assert_spirv_valid(&compiled.as_bytes());
        assert_eq!(
            count_op(&compiled.words, OP_GROUP_NON_UNIFORM_BALLOT),
            0,
            "wave64={wave64}: full_compute_waves init_exec must skip entry ballot on Gfx10_1"
        );
        let mut mem = HashMap::new();
        simt::run_workgroup(&compiled.words, 64, &mut mem);
        for lane in 0..64u32 {
            assert_eq!(mem[&(OUT + 4 * u64::from(lane))], u32::MAX, "wave64={wave64} lane={lane}");
        }
    }
}

#[test]
fn rdna1_mbcnt_lo_hi_collapses_and_matches_gfx10_3() {
    const OUT: u64 = 0x2000_0000;
    let a = |name: &str, dst: Option<Arg>, src: &[Arg]| {
        assemble(name, dst, src, Mods::default()).unwrap()
    };
    let mut words = Vec::new();
    words.extend(a("v_mbcnt_lo_u32_b32", Some(Arg::V(1)), &[Arg::Code(193), Arg::Lit(7)]));
    words.extend(a("v_mbcnt_hi_u32_b32", Some(Arg::V(1)), &[Arg::Code(193), Arg::V(1)]));
    words.extend(a("v_lshlrev_b32", Some(Arg::V(4)), &[Arg::Code(130), Arg::V(0)]));
    words.extend(a("v_add_nc_u32", Some(Arg::V(4)), &[Arg::Lit(OUT as u32), Arg::V(4)]));
    words.extend(a("v_mov_b32", Some(Arg::V(5)), &[Arg::Lit((OUT >> 32) as u32)]));
    words.extend([0xDC70_8000, 0x007D_0000 | (1 << 8) | 4]);
    words.push(S_ENDPGM);
    let code = words_to_bytes(&words);
    for wave64 in [false, true] {
        let opts_for = |gfx: HostGfx| ShaderOptions {
            stage: ShaderStage::Compute,
            wave64,
            vgprs: 16,
            workgroup_size: [64, 1, 1],
            target: Target { gfx, ..Target::default() },
            strip_custom_ext_for_validation: true,
            ..ShaderOptions::default()
        };
        let r1 = translate_gfx10_to_spirv(&code, &opts_for(HostGfx::Gfx10_1)).unwrap();
        let r2 = translate_gfx10_to_spirv(&code, &opts_for(HostGfx::Gfx10_3)).unwrap();
        assert_spirv_valid(&r1.as_bytes());
        assert!(
            !glsl_ops(&r1.words).contains(&GLSL_U_MIN),
            "wave64={wave64}: mbcnt_lo+hi must collapse without UMin on Gfx10_1"
        );
        assert!(
            glsl_ops(&r2.words).iter().filter(|&&op| op == GLSL_U_MIN).count() <= usize::from(!wave64),
            "wave64={wave64}: unexpected UMin on Gfx10_3 control: {:?}",
            glsl_ops(&r2.words)
        );
        let mut mem = HashMap::new();
        simt::run_workgroup(&r1.words, if wave64 { 64 } else { 32 }, &mut mem);
        let lanes = if wave64 { 64u32 } else { 32u32 };
        for lane in 0..lanes {
            // `simt::run_workgroup` executes 32-lane subgroups, so `SubgroupLocalInvocationId` wraps at 32.
            assert_eq!(
                mem[&(OUT + 4 * u64::from(lane))],
                7 + (lane % 32),
                "wave64={wave64} lane={lane}"
            );
        }
    }
}

#[test]
fn rdna1_wave64_bit_search_uses_ballot_find() {
    let a = |name: &str, dst: Option<Arg>, src: &[Arg]| {
        assemble(name, dst, src, Mods::default()).unwrap()
    };
    for name in ["s_ff1_i32_b64", "s_ff0_i32_b64", "s_flbit_i32_b64"] {
        let mut words = a(name, Some(Arg::S(4)), &[Arg::S(2)]);
        words.push(S_ENDPGM);
        let code = words_to_bytes(&words);
        let opts = ShaderOptions {
            stage: ShaderStage::Compute,
            wave64: true,
            workgroup_size: [64, 1, 1],
            target: Target { gfx: HostGfx::Gfx10_1, wave64: super::Wave64::Native, ..Target::default() },
            strip_custom_ext_for_validation: true,
            ..ShaderOptions::default()
        };
        let compiled = translate_gfx10_to_spirv(&code, &opts).unwrap();
        assert_spirv_valid(&compiled.as_bytes());
        let finds = spirv_insts(&compiled.words)
            .iter()
            .filter(|(op, _)| {
                matches!(
                    *op,
                    OP_GROUP_NON_UNIFORM_BALLOT_FIND_LSB | OP_GROUP_NON_UNIFORM_BALLOT_FIND_MSB
                )
            })
            .count();
        assert_eq!(finds, 1, "{name}");
    }
}

#[test]
fn rdna1_native_readfirstlane_uses_broadcast_first() {
    let a = |name: &str, dst: Option<Arg>, src: &[Arg]| {
        assemble(name, dst, src, Mods::default()).unwrap()
    };
    let mut words = a("v_readfirstlane_b32", Some(Arg::S(4)), &[Arg::V(0)]);
    words.push(S_ENDPGM);
    let code = words_to_bytes(&words);
    let opts = ShaderOptions {
        stage: ShaderStage::Compute,
        wave64: false,
        vgprs: 8,
        workgroup_size: [64, 1, 1],
        target: Target { gfx: HostGfx::Gfx10_1, ..Target::default() },
        strip_custom_ext_for_validation: true,
        ..ShaderOptions::default()
    };
    let compiled = translate_gfx10_to_spirv(&code, &opts).unwrap();
    assert_spirv_valid(&compiled.as_bytes());
    assert_eq!(
        count_op(&compiled.words, OP_GROUP_NON_UNIFORM_BROADCAST_FIRST),
        1,
        "Gfx10_1 Wave32 exec_all v_readfirstlane_b32 should emit BroadcastFirst"
    );
}

#[test]
fn rdna1_amd_lane_elision_matches_gfx10_3() {
    let a = |name: &str, dst: Option<Arg>, src: &[Arg]| {
        assemble(name, dst, src, Mods::default()).unwrap()
    };
    // Divergent v_cmp followed by SALU mask op should behave identically on Gfx10_1 and Gfx10_3.
    let mut words = Vec::new();
    words.extend(a("v_cmp_gt_u32", None, &[Arg::Code(129), Arg::V(0)]));
    words.extend(a("s_and_saveexec_b32", Some(Arg::S(4)), &[Arg::S(106)]));
    words.extend(a("v_mov_b32", Some(Arg::V(1)), &[Arg::Code(129)]));
    words.extend(a("s_mov_b32", Some(Arg::S(126)), &[Arg::S(4)]));
    words.push(S_ENDPGM);
    let code = words_to_bytes(&words);
    let opts_for = |gfx: HostGfx| ShaderOptions {
        stage: ShaderStage::Compute,
        wave64: false,
        vgprs: 8,
        workgroup_size: [64, 1, 1],
        target: Target { gfx, ..Target::default() },
        strip_custom_ext_for_validation: true,
        ..ShaderOptions::default()
    };
    let r1 = translate_gfx10_to_spirv(&code, &opts_for(HostGfx::Gfx10_1)).unwrap();
    let r2 = translate_gfx10_to_spirv(&code, &opts_for(HostGfx::Gfx10_3)).unwrap();
    assert_spirv_valid(&r1.as_bytes());
    let b1 = count_op(&r1.words, OP_GROUP_NON_UNIFORM_BALLOT);
    let b2 = count_op(&r2.words, OP_GROUP_NON_UNIFORM_BALLOT);
    assert_eq!(b1, 1, "Gfx10_1 elides entry ballot under full_compute_waves (vcc ballot kept)");
    assert_eq!(b2, 2, "control: Gfx10_3 pays entry ballot + vcc ballot (b1={b1}, b2={b2})");
}

#[test]
fn rdna1_typed_vsharp_cache_key_marker_only_keys_gfx10_1_compute() {
    use std::hash::{Hash, Hasher};
    #[derive(Default)]
    struct Bytes(Vec<u8>);
    impl Hasher for Bytes {
        fn finish(&self) -> u64 {
            0
        }
        fn write(&mut self, bytes: &[u8]) {
            self.0.extend_from_slice(bytes);
        }
    }
    let marker = b"pengvin-rdna1-typed-vsharp-v1";
    for gfx in [HostGfx::Gfx10_1, HostGfx::Gfx10_3] {
        for stage in [ShaderStage::Compute, ShaderStage::Pixel] {
            let opts = ShaderOptions {
                stage,
                target: Target { gfx, ..Target::default() },
                ..ShaderOptions::default()
            };
            let mut out = Bytes::default();
            opts.hash(&mut out);
            assert_eq!(
                out.0.windows(marker.len()).any(|w| w == marker),
                gfx == HostGfx::Gfx10_1 && stage == ShaderStage::Compute,
                "{gfx:?} {stage:?}"
            );
        }
    }
}

#[test]
fn rdna1_selector_table_matches_gfx10_3_for_dynamic_typed_load() {
    let mut words = vec![
        0xE800_1000, // tbuffer_load_format_x v1, v0, s[0:3], 0 idxen
        0x8000_0100,
        S_ENDPGM,
    ];
    let code = words_to_bytes(&words);
    let opts_for = |gfx: HostGfx| ShaderOptions {
        stage: ShaderStage::Compute,
        wave64: false,
        vgprs: 8,
        user_sgpr_count: 4,
        workgroup_size: [64, 1, 1],
        target: Target { gfx, ..Target::default() },
        strip_custom_ext_for_validation: true,
        ..ShaderOptions::default()
    };
    let r1 = translate_gfx10_to_spirv(&code, &opts_for(HostGfx::Gfx10_1)).unwrap();
    let r2 = translate_gfx10_to_spirv(&code, &opts_for(HostGfx::Gfx10_3)).unwrap();
    assert_spirv_valid(&r1.as_bytes());
    let _ = &mut words;
    // With selector_table enabled on Gfx10_1, non-full-wave/raw-descriptor counts match Gfx10_3.
    let selects = |w: &[u32]| count_op(w, 169); // OP_SELECT
    assert_eq!(selects(&r1.words), selects(&r2.words), "selector_table OpSelect count");
}

#[test]
fn rdna1_hoist_checked_images_checks_once_and_keys_gfx10_1() {
    use std::hash::{Hash, Hasher};
    #[derive(Default)]
    struct Bytes(Vec<u8>);
    impl Hasher for Bytes {
        fn finish(&self) -> u64 {
            0
        }
        fn write(&mut self, bytes: &[u8]) {
            self.0.extend_from_slice(bytes);
        }
    }
    let marker = b"pengvin-rdna1-hoist-checked-images-v1";
    for gfx in [HostGfx::Gfx10_1, HostGfx::Gfx10_3] {
        let opts = ShaderOptions {
            target: Target { gfx, ..Target::default() },
            ..ShaderOptions::default()
        };
        let mut out = Bytes::default();
        opts.hash(&mut out);
        assert_eq!(
            out.0.windows(marker.len()).any(|w| w == marker),
            gfx == HostGfx::Gfx10_1,
            "{gfx:?}"
        );
    }

    // One runtime `s_load_dwordx8 s[16:23]` feeding 3 `image_sample` ops across blocks must emit
    // the null-T# check (`OP_U_GREATER_THAN_EQUAL` + 8x `OP_SELECT`) only once (at the load).
    let code_words = [
        slot_load(8, 2, 0),
        vec![SLOT_WAIT, 0xBF82_0000],
        slot_image(16),
        vec![0xBF82_0000],
        slot_image(16),
        slot_image(16),
        vec![S_ENDPGM],
    ]
    .concat();
    let code = words_to_bytes(&code_words);
    let opts = ShaderOptions {
        stage: ShaderStage::Pixel,
        wave64: false,
        vgprs: 16,
        user_sgpr_count: 16,
        target: Target { gfx: HostGfx::Gfx10_1, ..Target::default() },
        strip_custom_ext_for_validation: true,
        ..ShaderOptions::default()
    };
    let compiled = translate_gfx10_to_spirv(&code, &opts).unwrap();
    assert_spirv_valid(&compiled.as_bytes());
    assert_eq!(count_op(&compiled.words, OP_U_GREATER_THAN_EQUAL), 1, "expected 1 OP_U_GREATER_THAN_EQUAL (hoisted)");
    assert_eq!(count_op(&compiled.words, OP_SELECT), 8, "expected 8 OP_SELECT (hoisted once, not 24)");

    // Runtime check: non-image T# still zeroes all 8 words, valid image T# passes through intact.
    for (seed, ty, expect_null) in [(61, 3, true), (62, 12, false)] {
        let w = computed_slot_words(seed, ty);
        let (got, _) = computed_slot_flow(HostGfx::Gfx10_1, &code_words, 5, 0, &w, &[]);
        assert_eq!(got, if expect_null { [0; 8] } else { w }, "seed={seed} ty={ty}");
    }
}

fn rdna1_lowered_target() -> Target {
    Target { gfx: HostGfx::Gfx10_1, ray_nodes: super::RayNodes::Lowered, ..Target::default() }
}

struct ForceFastPaths;

impl ForceFastPaths {
    fn new(bits: u8) -> Self {
        super::lower::force_fast_paths(bits);
        Self
    }
}

impl Drop for ForceFastPaths {
    fn drop(&mut self) {
        super::lower::force_fast_paths(0);
    }
}

#[test]
fn rdna1_lowered_matches_enabled_shader_fast_path_abis() {
    use super::HashedTableCbvs;
    use crate::native::{ResourceType, RootType, UsedResource};
    let cbv = |table_offset_dwords: u32, lower_bound: u32, slot: u8| UsedResource {
        kind: ResourceType::Cbv,
        root: RootType::Table,
        table_offset_dwords,
        lower_bound,
        stride: 0,
        dwords: 4,
        user_data: 4 + slot,
        slot,
    };
    let s49 = ShaderOptions {
        stage: ShaderStage::Compute,
        target: rdna1_lowered_target(),
        wave64: false,
        workgroup_size: [8, 8, 1],
        compute_rsrc2: 0x30890,
        vgprs: 64,
        lds_bytes: 3072,
        scratch_bytes: 0,
        user_sgpr_count: 8,
        user_sgpr_base: 0,
        float_mode: 0xc0,
        entry_point: "main".into(),
        table_cbvs: HashedTableCbvs(vec![
            cbv(984, 11, 0),
            cbv(128, 19, 1),
            cbv(136, 0, 1),
            cbv(144, 3, 1),
        ]),
        ..ShaderOptions::default()
    };
    let s83 = ShaderOptions {
        stage: ShaderStage::Compute,
        target: rdna1_lowered_target(),
        wave64: true,
        workgroup_size: [16, 16, 1],
        compute_rsrc2: 0x80d8c,
        vgprs: 64,
        lds_bytes: 8192,
        scratch_bytes: 0,
        user_sgpr_count: 6,
        user_sgpr_base: 0,
        float_mode: 0xc0,
        entry_point: "main".into(),
        table_cbvs: HashedTableCbvs(vec![cbv(32, 20, 1)]),
        ..ShaderOptions::default()
    };
    let s46 = ShaderOptions {
        stage: ShaderStage::Compute,
        target: rdna1_lowered_target(),
        wave64: false,
        workgroup_size: [8, 8, 1],
        compute_rsrc2: 0x2088e,
        vgprs: 96,
        lds_bytes: 2048,
        scratch_bytes: 0,
        user_sgpr_count: 7,
        user_sgpr_base: 0,
        float_mode: 0xc0,
        entry_point: "main".into(),
        table_cbvs: HashedTableCbvs(vec![
            cbv(792, 10, 0),
            cbv(808, 11, 0),
            cbv(824, 13, 0),
            cbv(208, 18, 1),
            cbv(216, 0, 1),
        ]),
        ..ShaderOptions::default()
    };
    let s28 = ShaderOptions {
        stage: ShaderStage::Compute,
        target: rdna1_lowered_target(),
        wave64: true,
        workgroup_size: [8, 8, 1],
        compute_rsrc2: 0x80d8c,
        vgprs: 128,
        lds_bytes: 8192,
        scratch_bytes: 0,
        user_sgpr_count: 6,
        user_sgpr_base: 0,
        float_mode: 0xc0,
        entry_point: "main".into(),
        table_cbvs: HashedTableCbvs(vec![cbv(32, 5, 1)]),
        ..ShaderOptions::default()
    };
    let cases: [(&str, fn(usize, &ShaderOptions) -> bool, usize, &ShaderOptions); 4] = [
        ("s49", super::lower::s49_injection_abi, 7808, &s49),
        ("s83", super::lower::s83_bloom_abi, 1408, &s83),
        ("s46", super::lower::s46_raymarch_abi, 13376, &s46),
        ("s28", super::lower::s28_grid_abi, 4864, &s28),
    ];
    for (name, abi, len, opts) in cases {
        assert!(abi(len, opts), "{name} ABI must match Gfx10_1 + RayNodes::Lowered");
        assert!(!abi(len - 1, opts), "{name} ABI must pin the program length");
        let mut structures = opts.clone();
        structures.target.ray_nodes = super::RayNodes::Structures;
        assert!(abi(len, &structures), "{name} ABI keeps matching RayNodes::Structures");
        let mut native = opts.clone();
        native.target.ray_nodes = super::RayNodes::Native;
        assert!(!abi(len, &native), "{name} ABI must stay off RayNodes::Native");
    }
    let mut gfx11 = s28.clone();
    gfx11.target.gfx = HostGfx::Gfx11;
    assert!(!super::lower::s28_grid_abi(4864, &gfx11));
    for gfx in [HostGfx::Gfx10_3, HostGfx::Gfx12] {
        let mut ok = s28.clone();
        ok.target.gfx = gfx;
        ok.target.ray_nodes = super::RayNodes::Structures;
        assert!(super::lower::s28_grid_abi(4864, &ok), "{gfx:?}");
        ok.target.ray_nodes = super::RayNodes::Lowered;
        assert!(!super::lower::s28_grid_abi(4864, &ok), "{gfx:?} lowered stays off");
    }
}

#[test]
fn s49_probe_record_fast_path_valid_on_rdna1_lowered() {
    let force = ForceFastPaths::new(super::lower::FORCE_S49);
    let mut words = vec![0xBF80_0000u32; 1472];
    for (offset, vdst) in [(0x16b8usize, 4u32), (0x16c0, 5), (0x16c8, 6)] {
        let at = offset / 4;
        words[at] = 0xD8D8_0000;
        words[at + 1] = vdst << 24;
    }
    words[1471] = S_ENDPGM;
    let code = words_to_bytes(&words);
    let opts = ShaderOptions {
        stage: ShaderStage::Compute,
        target: rdna1_lowered_target(),
        wave64: false,
        workgroup_size: [8, 8, 1],
        lds_bytes: 3072,
        vgprs: 64,
        ..ShaderOptions::default()
    };
    let fast = translate_gfx10_to_spirv(&code, &opts).unwrap();
    assert_spirv_valid(&fast.as_bytes());
    drop(force);
    let plain = translate_gfx10_to_spirv(&code, &opts).unwrap();
    assert_ne!(fast.words, plain.words, "s49 fast path must fire on Gfx10_1 + RayNodes::Lowered");
}

#[test]
fn s83_bloom_lds_bounds_fast_path_valid_on_rdna1_lowered() {
    let force = ForceFastPaths::new(super::lower::FORCE_S83);
    let mut words = vec![0xBF80_0000u32; 110];
    let at = 0x18c / 4;
    words[at] = 0xD834_0000;
    words[at + 1] = 0x0000_0203;
    words[109] = S_ENDPGM;
    let code = words_to_bytes(&words);
    let opts = ShaderOptions {
        stage: ShaderStage::Compute,
        target: rdna1_lowered_target(),
        wave64: true,
        workgroup_size: [16, 16, 1],
        lds_bytes: 8192,
        vgprs: 64,
        ..ShaderOptions::default()
    };
    let fast = translate_gfx10_to_spirv(&code, &opts).unwrap();
    assert_spirv_valid(&fast.as_bytes());
    drop(force);
    let plain = translate_gfx10_to_spirv(&code, &opts).unwrap();
    assert_ne!(fast.words, plain.words, "s83 fast path must fire on Gfx10_1 + RayNodes::Lowered");
    assert!(
        count_op(&fast.words, OP_U_LESS_THAN) < count_op(&plain.words, OP_U_LESS_THAN),
        "s83 fast path must elide the in-range LDS bounds proof's compare"
    );
}

#[test]
fn s46_raymarch_lookup_fast_path_valid_on_rdna1_lowered() {
    let force = ForceFastPaths::new(super::lower::FORCE_S46 | super::lower::FORCE_S46_CODE);
    const MAIN_WORDS: usize = 0x3400 / 4;
    let mut words = vec![0xBF80_0000u32; MAIN_WORDS];
    words[0x3f0 / 4] = 0xBE82_1F00; // s_getpc_b64 s[2:3]
    words[0x3f4 / 4] = 0x8002_FF02; // s_add_u32 s2, s2, literal
    words[0x3fc / 4] = 0x8203_8003; // s_addc_u32 s3, s3, 0
    words[0x400 / 4] = 0xF400_0301; // s_load_dword s12, s[2:3], null
    words[0x404 / 4] = 0xFA00_0000;
    words[0x410 / 4] = 0xD834_0000; // ds_write_b32 v3, v2 (sets uses_lds)
    words[0x414 / 4] = 0x0000_0203;
    let data_start = 4 * MAIN_WORDS;
    words[0x3f8 / 4] = (data_start as u32) - 0x3f4;
    words[MAIN_WORDS - 1] = S_ENDPGM;
    let mut all = words;
    all.extend_from_slice(&[0u32; 8]);
    let code = words_to_bytes(&all);
    let opts = ShaderOptions {
        stage: ShaderStage::Compute,
        target: rdna1_lowered_target(),
        wave64: false,
        workgroup_size: [8, 8, 1],
        lds_bytes: 2048,
        vgprs: 96,
        ..ShaderOptions::default()
    };
    let fast = translate_gfx10_to_spirv(&code, &opts).unwrap();
    assert_spirv_valid(&fast.as_bytes());
    drop(force);
    let plain = translate_gfx10_to_spirv(&code, &opts).unwrap();
    assert_ne!(fast.words, plain.words, "s46 fast path must fire on Gfx10_1 + RayNodes::Lowered");
}

#[test]
fn s28_exposure_preload_fast_path_valid_on_rdna1_lowered() {
    use Arg::{Code, S, V};
    let force = ForceFastPaths::new(super::lower::FORCE_S28);
    let op = |name: &str, dst: Option<Arg>, src: &[Arg]| {
        assemble(name, dst, src, Mods::default()).unwrap()
    };
    const N: usize = 308;
    let mut words = vec![0xBF80_0000u32; N];
    let put = |words: &mut Vec<u32>, offset: usize, inst: Vec<u32>| {
        let at = offset / 4;
        assert!(at + inst.len() <= words.len());
        words[at..at + inst.len()].copy_from_slice(&inst);
    };
    put(&mut words, 0x00, op("s_mov_b32", Some(S(26)), &[Code(129)]));
    put(&mut words, 0x04, op("s_mov_b32", Some(S(27)), &[Code(129)]));
    let header = 0x0f0usize;
    put(&mut words, header, op("v_mov_b32", Some(V(1)), &[V(1)]));
    put(&mut words, 0x134, op("v_mov_b32", Some(V(11)), &[V(1)]));
    put(&mut words, 0x138, op("v_mov_b32", Some(V(12)), &[V(1)]));
    put(&mut words, 0x140, op("v_mov_b32", Some(V(13)), &[V(11)]));
    put(&mut words, 0x148, op("v_mov_b32", Some(V(16)), &[V(12)]));
    put(&mut words, 0x4a8, op("s_mov_b32", Some(S(29)), &[Code(128)]));
    put(&mut words, 0x4ac, op("s_mov_b32", Some(S(30)), &[Code(128)]));
    put(&mut words, 0x4b0, op("s_mov_b32", Some(S(31)), &[Code(128)]));
    put(&mut words, 0x4bc, op("s_mov_b32", Some(S(28)), &[S(6)]));
    put(&mut words, 0x4c0, op("s_add_u32", Some(S(5)), &[S(5), Code(129)]));
    put(&mut words, 0x4c4, op("s_cmp_lt_u32", None, &[S(5), Code(130)]));
    let branch_at = 0x4c8usize / 4;
    let delta = (header as i32 / 4) - (branch_at as i32 + 1);
    words[branch_at] = 0xBF85_0000 | (delta as u32 & 0xffff);
    words[branch_at + 1] = S_ENDPGM;
    let code = words_to_bytes(&words);
    let opts = ShaderOptions {
        stage: ShaderStage::Compute,
        target: rdna1_lowered_target(),
        wave64: true,
        workgroup_size: [8, 8, 1],
        vgprs: 128,
        ..ShaderOptions::default()
    };
    let fast = translate_gfx10_to_spirv(&code, &opts).unwrap();
    assert_spirv_valid(&fast.as_bytes());
    drop(force);
    let plain = translate_gfx10_to_spirv(&code, &opts).unwrap();
    assert_ne!(fast.words, plain.words, "s28 fast path must fire on Gfx10_1 + RayNodes::Lowered");
}
