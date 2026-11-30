//! 区域抽查的代价，**在同一个二进制里**关/开对照。
//!
//! 为什么不用「改完重新构建再比」：本仓每次构建的 opcode 置换与字节码布局都由熵池
//! （`/dev/urandom`）决定，同源码重建两次就能差 2–8%（实测 arith 133.8–140.0、
//! branchy 184.7–200.4 ns/iter）。那点噪声足以盖住抽查本身的成本。
//!
//! 这里 A/B 的**唯一**差别是 `VmState.integrity` 一个字段：
//!
//! - A：`execute_with_native_table`（没有表 → 抽样门直接短路）
//! - B：`execute_with_native_table_verified`（有表 → 每 1024 条指令算一个区域的 FNV）
//!
//! 字节码、seed、CPU、进程全都相同，噪声只剩指令级抖动。
//!
//! 运行：`cargo bench --bench sampling_overhead`

use aegis_vm::build_config::OPCODE_ENCODE;
use aegis_vm::integrity::{fnv1a_hash, RegionInfo, StaticIntegrity, SAMPLE_EVERY};
use aegis_vm::opcodes::{exec, stack};
use aegis_vm::{execute_with_native_table, execute_with_native_table_verified};
use std::hint::black_box;
use std::time::Instant;

fn enc(op: u8) -> u8 {
    OPCODE_ENCODE[op as usize]
}

/// `PUSH_IMM8 1; DROP` 重复 `pairs` 次 + `PUSH_IMM8 7; HALT`：每条 pair 3 字节 / 2 条指令。
fn program(pairs: usize) -> Vec<u8> {
    let mut code = Vec::with_capacity(pairs * 3 + 3);
    for _ in 0..pairs {
        code.push(enc(stack::PUSH_IMM8));
        code.push(1);
        code.push(enc(stack::DROP));
    }
    code.push(enc(stack::PUSH_IMM8));
    code.push(7);
    code.push(enc(exec::HALT));
    code
}

/// 按 64 字节切区域并预先算好哈希。表要活到进程结束，泄漏一次可以接受（bench 进程）。
fn table_for(code: &[u8]) -> StaticIntegrity {
    let mut regions = Vec::new();
    let mut off = 0;
    while off < code.len() {
        let end = (off + 64).min(code.len());
        regions.push(RegionInfo {
            start: off as u32,
            end: end as u32,
            hash: fnv1a_hash(&code[off..end]),
        });
        off = end;
    }
    StaticIntegrity::new(Box::leak(regions.into_boxed_slice()), 64)
}

const NO_NATIVES: &[fn(&[u64]) -> u64] = &[];

fn run_a(code: &[u8]) -> u64 {
    let t = Instant::now();
    let r = execute_with_native_table(black_box(code), &[], NO_NATIVES);
    black_box(r.is_ok());
    t.elapsed().as_nanos() as u64
}

fn run_b(code: &[u8], integrity: StaticIntegrity) -> u64 {
    let t = Instant::now();
    let r = execute_with_native_table_verified(black_box(code), &[], NO_NATIVES, integrity);
    black_box(r.is_ok());
    t.elapsed().as_nanos() as u64
}

fn main() {
    // 30 万条指令 ≈ 293 个抽样点：够摊平单次抖动，又不会让整轮等太久。
    let pairs = 150_000usize;
    let code = program(pairs);
    let integrity = table_for(&code);
    let instructions = pairs as u64 * 2;
    let samples = instructions / SAMPLE_EVERY;

    // 预热：把首次调用要付的状态分配、页错误、分支预测器都先付掉。
    for _ in 0..3 {
        black_box(execute_with_native_table(&code, &[], NO_NATIVES).is_ok());
        black_box(execute_with_native_table_verified(&code, &[], NO_NATIVES, integrity).is_ok());
    }

    let rounds = 11usize;
    let mut a_best = u64::MAX;
    let mut b_best = u64::MAX;
    for _ in 0..rounds {
        // ABBA：把「机器状态随时间的漂移」平均到两侧
        let a1 = run_a(&code);
        let b1 = run_b(&code, integrity);
        let b2 = run_b(&code, integrity);
        let a2 = run_a(&code);
        a_best = a_best.min(a1.min(a2));
        b_best = b_best.min(b1.min(b2));
    }

    let delta = b_best.saturating_sub(a_best);
    println!("== 区域抽查代价（同一二进制，{rounds} 轮 ABBA 取最小值）==");
    println!("程序              : {instructions} 条指令 / {} 区域 / {samples} 个抽样点", code.len() / 64 + 1);
    println!("A 无表（不抽查）   : {a_best:>10} ns / 次   （{:.1} ns/指令）", a_best as f64 / instructions as f64);
    println!("B 有表（每 1024 抽）: {b_best:>10} ns / 次   （{:.1} ns/指令）", b_best as f64 / instructions as f64);
    println!(
        "差值              : {delta:>10} ns / 次   （{:+.1}%）",
        (delta as f64 / a_best as f64) * 100.0
    );
    println!(
        "单次抽样成本      : {:>10.1} ns / 抽样点（{samples} 个抽样点摊 {delta} ns）",
        delta as f64 / samples as f64
    );
    println!(
        "折算到每条指令    : {:>10.3} ns / 指令（= 单次抽样 / {SAMPLE_EVERY}）",
        delta as f64 / samples as f64 / SAMPLE_EVERY as f64
    );
}
