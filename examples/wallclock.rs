//! 端到端墙钟：同一个 workload 在「原生 / standard / paranoid」三档下的每次调用耗时。
//!
//! 存在的理由：`benches/call_overhead.rs` 只看 5 条指令的空函数（固定开销），
//! 而一次真实的受保护调用里，VM 跑几百到几千条指令才是主体。要回答「加固到底贵了多少」，
//! 得测一个**有循环**的函数。
//!
//! 用法（ABBA 对照时，两个构建各跑一遍）：
//! ```text
//! ANTICHEAT_BUILD_KEY=wall2026 SOURCE_DATE_EPOCH=1735689600 \
//!   cargo run --release --example wallclock
//! ```
//! 输出每档的最小 ns/次（5 轮取最小）。**跨构建比较有 2–8% 的熵池噪声**（opcode 置换
//! 与字节码布局每次构建都不同），所以同构建内的三档差值才是干净信号。

use aegis_vm::vm_protect;
use std::hint::black_box;
use std::time::Instant;

/// 内层 200 次迭代：足够让 VM 执行成为主体，又不至于让 2000 次外层调用等太久。
/// 外层调用次数/轮数/预热数都可用环境变量覆盖——`AEGIS_TRACEALL` 数指令时要把它们压到 1，
/// 否则光 stderr 就是几千万行。
fn env_u64(key: &str, default: u64) -> u64 {
    std::env::var(key)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

const INNER: u64 = 200;

fn work_native(n: u64) -> u64 {
    let mut s: u64 = 0;
    let mut i: u64 = 0;
    while i < n {
        // black_box 每个元素：否则 LLVM 会把整个求和折成闭式，原生一侧测出 0 ns
        s = s.wrapping_add(black_box(i).wrapping_mul(3).wrapping_add(1));
        i += 1;
    }
    s
}

#[vm_protect(level = "standard")]
fn work_standard(n: u64) -> u64 {
    let mut s: u64 = 0;
    let mut i: u64 = 0;
    while i < n {
        s = s.wrapping_add(i.wrapping_mul(3).wrapping_add(1));
        i += 1;
    }
    s
}

#[vm_protect(level = "paranoid")]
fn work_paranoid(n: u64) -> u64 {
    let mut s: u64 = 0;
    let mut i: u64 = 0;
    while i < n {
        s = s.wrapping_add(i.wrapping_mul(3).wrapping_add(1));
        i += 1;
    }
    s
}

fn bench<F: Fn(u64) -> u64>(name: &str, f: F, calls: u64, rounds: u64, warmup: u64) -> u64 {
    // 预热：首次调用要付静态解密、页错误、分支预测冷启动
    for _ in 0..warmup {
        black_box(f(black_box(INNER)));
    }
    let mut best = u64::MAX;
    for _ in 0..rounds {
        let t = Instant::now();
        let mut acc = 0u64;
        for _ in 0..calls {
            acc = acc.wrapping_add(f(black_box(INNER)));
        }
        black_box(acc);
        best = best.min(t.elapsed().as_nanos() as u64 / calls.max(1));
    }
    println!("{name:<10}: {best:>10} ns/次");
    best
}

fn main() {
    let calls = env_u64("WALLCLOCK_CALLS", 2000);
    let rounds = env_u64("WALLCLOCK_ROUNDS", 5);
    let warmup = env_u64("WALLCLOCK_WARMUP", 16);
    println!(
        "workload: while 循环 {INNER} 次 · 每档 {calls} 次调用 · {rounds} 轮取最小 · 预热 {warmup}"
    );
    let only = std::env::var("WALLCLOCK_ONLY").unwrap_or_default();
    let native = if only.is_empty() || only == "native" {
        bench("原生", work_native, calls, rounds, warmup)
    } else {
        0
    };
    let standard = if only.is_empty() || only == "standard" {
        bench("standard", work_standard, calls, rounds, warmup)
    } else {
        0
    };
    let paranoid = if only.is_empty() || only == "paranoid" {
        bench("paranoid", work_paranoid, calls, rounds, warmup)
    } else {
        0
    };
    println!(
        "相对原生 : standard {:.1}x · paranoid {:.1}x",
        standard as f64 / native.max(1) as f64,
        paranoid as f64 / native.max(1) as f64
    );
    println!(
        "standard → paranoid 增量: {} ns/次（+{:.1}%）",
        paranoid.saturating_sub(standard),
        (paranoid.saturating_sub(standard)) as f64 / standard.max(1) as f64 * 100.0
    );
}
