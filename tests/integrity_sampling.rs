//! 区域抽样校验（方案 X）：长执行期间周期性抽查一个区域。
//!
//! 为什么要有它：入口的全量校验（宏里 `call_once` 内那次）只能挡「执行前就被改」。
//! 已经在跑的函数，攻击者可以在校验之后改字节码、在返回前改回来——入口校验一次都看不见。
//! 抽样把这个窗口压到「最坏 regions × SAMPLE_EVERY 条指令」以内。
//!
//! 字节码里的 opcode 必须走 `OPCODE_ENCODE`：本仓每个构建有一张置换表，运行时
//! `dispatch_indirect` 会 `OPCODE_DECODE[raw]` 还原成 base。直接写 base 值只在
//! 「该 base 恰好是不动点」的构建里能跑，换 seed 就变另一条指令。
use aegis_vm::build_config::OPCODE_ENCODE;
use aegis_vm::integrity::{fnv1a_hash, RegionInfo, StaticIntegrity, SAMPLE_EVERY};
use aegis_vm::opcodes::{exec, stack};
use aegis_vm::{execute_with_native_table_verified, VmError};

fn enc(op: u8) -> u8 {
    OPCODE_ENCODE[op as usize]
}

/// `PUSH_IMM8 1; DROP` 重复 `pairs` 次，结尾 `PUSH_IMM8 7; HALT`。
/// 每条 pair 3 字节 / 2 条指令，所以第 `i` 条 pair 的立即数位于字节 `3*i + 1`。
fn long_program(pairs: usize) -> Vec<u8> {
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

/// 按 64 字节切区域。测试里不设 MAX_REGIONS 上限（真宏走 `IntegrityData`）。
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
    // 表要活到执行结束；测试进程内泄漏一次可接受（不进生产代码）。
    StaticIntegrity::new(Box::leak(regions.into_boxed_slice()), 64)
}

const NO_NATIVES: &[fn(&[u64]) -> u64] = &[];

/// Paranoid 档的长循环：宏会带上区域表，执行 8 万条指令 ≈ 每个区域被抽到至少一遍。
/// 这条同时守两件事：
/// 1. 抽样在真实宏产物上不误报（表与解密后的字节码逐字节一致）；
/// 2. 宏确实走了 `execute_with_native_table_verified`（走错就是编译错误/立即 panic）。
#[aegis_vm::vm_protect(level = "paranoid")]
fn paranoid_long_sum(n: u64) -> u64 {
    let mut s = 0;
    let mut i = 0;
    while i < n {
        s = s + i;
        i = i + 1;
    }
    s
}

#[test]
fn paranoid_long_loop_passes_sampling() {
    // 0+1+...+(n-1)
    assert_eq!(paranoid_long_sum(2000), 2000 * 1999 / 2);
}

#[test]
fn clean_long_execution_passes_sampling() {
    // 3000 pair = 6002 条指令 → 跨 SAMPLE_EVERY=1024 的 5 个采样点，全部应当通过。
    let code = long_program(3000);
    let integrity = table_for(&code);
    assert_eq!(
        execute_with_native_table_verified(&code, &[], NO_NATIVES, integrity),
        Ok(7),
        "干净的字节码被抽样判成篡改（误报）"
    );
}

#[test]
fn tampered_operand_is_caught_during_execution() {
    let code = long_program(3000);
    let integrity = table_for(&code);

    // 第 5 个区域（320..384）里某个 pair 的立即数：3*i+1 = 322 → i = 107。
    // 它是 `PUSH_IMM8` 的操作数、值随即被 DROP，所以改它**不改变语义**——
    // 只有区域哈希能发现，正好隔离出「抽样」这一条路径。
    let tamper_at = 5 * 64 + 2;
    assert_eq!(tamper_at % 3, 1, "篡改点必须落在 pair 的立即数字节上");
    let mut tampered = code.clone();
    tampered[tamper_at] = 2;
    assert_ne!(tampered[tamper_at], code[tamper_at]);

    // 程序要能跑过 tick = 5（第 5120 条指令），否则抽样还没轮到区域 5 就结束了。
    let instructions = code.len() / 3 * 2;
    assert!(
        instructions >= 5 * SAMPLE_EVERY as usize,
        "程序太短（{instructions} 条指令）：到不了第 5 个采样点"
    );

    assert_eq!(
        execute_with_native_table_verified(&tampered, &[], NO_NATIVES, integrity),
        Err(VmError::IntegrityFailed),
        "执行期间篡改未被抽样发现"
    );
}

#[test]
fn short_execution_below_period_is_not_sampled() {
    // 已知窗口，不是 bug：100 pair = 202 条指令 < SAMPLE_EVERY，一次抽样都不会发生，
    // 所以这轮篡改只能由**入口**校验拦住（宏里 `call_once` 那次），抽样不管。
    // 这条用例同时钉住「周期没有偷偷变小」：某天把 SAMPLE_EVERY 调小，它会变红。
    let code = long_program(100);
    let integrity = table_for(&code);
    let mut tampered = code.clone();
    tampered[1] = 2; // 第 0 条 pair 的立即数，区域 0

    const {
        assert!(
            202_u64 < SAMPLE_EVERY,
            "程序必须短于一个采样周期，否则这条用例的前提不成立"
        )
    };
    assert_eq!(
        execute_with_native_table_verified(&tampered, &[], NO_NATIVES, integrity),
        Ok(7),
        "短执行本不该触发抽样；变红说明采样周期/判据被改了"
    );
}
