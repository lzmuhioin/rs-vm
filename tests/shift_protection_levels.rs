//! 移位指令在各保护等级下的语义必须一致
//!
//! 三条保护链会被这里同时覆盖：
//! - `Debug`：不做指令替换（基准）；
//! - `Standard`：SHR/SHL 各按 50% 概率走替换形态（`x/(1<<n)` 与 `~(~x>>n)`）；
//! - `Paranoid`：额外把融合形态 `SHR_REG_IMM` 回退成「栈式 + 强制替换形态」。
//!
//! 期望值一律由原生 `wrapping_*` 现算：VM 的移位量按 64 取模，直接用 `x >> n`
//! 在 debug 构建里会因 n ≥ 64 panic，比了没意义。

use aegis_vm_macro::vm_protect;

const XS: [u64; 5] = [0, 1, 0xFF, u64::MAX, 0x8000_0000_0000_0000];
const NS: [u64; 6] = [0, 1, 3, 63, 64, 65];

// ===== 变量移位量（栈式形态）=====

#[vm_protect(level = "debug")]
fn shr_var_debug(x: u64, n: u64) -> u64 {
    x >> n
}

#[vm_protect]
fn shr_var_standard(x: u64, n: u64) -> u64 {
    x >> n
}

#[vm_protect(level = "paranoid")]
fn shr_var_paranoid(x: u64, n: u64) -> u64 {
    x >> n
}

#[vm_protect(level = "debug")]
fn shl_var_debug(x: u64, n: u64) -> u64 {
    x << n
}

#[vm_protect]
fn shl_var_standard(x: u64, n: u64) -> u64 {
    x << n
}

#[vm_protect(level = "paranoid")]
fn shl_var_paranoid(x: u64, n: u64) -> u64 {
    x << n
}

#[test]
fn shr_variable_amount_same_at_all_levels() {
    for &x in &XS {
        for &n in &NS {
            let want = x.wrapping_shr(n as u32);
            assert_eq!(shr_var_debug(x, n), want, "debug x={x:#x} n={n}");
            assert_eq!(shr_var_standard(x, n), want, "standard x={x:#x} n={n}");
            assert_eq!(shr_var_paranoid(x, n), want, "paranoid x={x:#x} n={n}");
        }
    }
}

#[test]
fn shl_variable_amount_same_at_all_levels() {
    for &x in &XS {
        for &n in &NS {
            let want = x.wrapping_shl(n as u32);
            assert_eq!(shl_var_debug(x, n), want, "debug x={x:#x} n={n}");
            assert_eq!(shl_var_standard(x, n), want, "standard x={x:#x} n={n}");
            assert_eq!(shl_var_paranoid(x, n), want, "paranoid x={x:#x} n={n}");
        }
    }
}

// ===== 字面量移位量（融合形态 SHR_REG_IMM，Paranoid 会回退）=====

#[vm_protect]
fn shr3_standard(x: u64) -> u64 {
    x >> 3
}

#[vm_protect(level = "paranoid")]
fn shr3_paranoid(x: u64) -> u64 {
    x >> 3
}

#[vm_protect]
fn shl3_standard(x: u64) -> u64 {
    x << 3
}

#[vm_protect(level = "paranoid")]
fn shl3_paranoid(x: u64) -> u64 {
    x << 3
}

#[test]
fn literal_shift_same_at_standard_and_paranoid() {
    for &x in &XS {
        assert_eq!(shr3_standard(x), x.wrapping_shr(3), "standard shr x={x:#x}");
        assert_eq!(shr3_paranoid(x), x.wrapping_shr(3), "paranoid shr x={x:#x}");
        assert_eq!(shl3_standard(x), x.wrapping_shl(3), "standard shl x={x:#x}");
        assert_eq!(shl3_paranoid(x), x.wrapping_shl(3), "paranoid shl x={x:#x}");
    }
}

// ===== 移位结果要能被后续运算正确消费（含标志位）=====

#[vm_protect(level = "paranoid")]
fn shr_then_branch(x: u64) -> u64 {
    let y = x >> 1;
    if y == 0 {
        100
    } else {
        y
    }
}

#[test]
fn shifted_value_feeds_comparison() {
    // y == 0 只在 x < 2 时成立，说明移位结果确实进了比较（ZF 语义没被回退破坏）
    assert_eq!(shr_then_branch(0), 100);
    assert_eq!(shr_then_branch(1), 100);
    assert_eq!(shr_then_branch(2), 1);
    assert_eq!(shr_then_branch(0xFFFF_FFFF_FFFF_FFFF), 0x7FFF_FFFF_FFFF_FFFF);
}
