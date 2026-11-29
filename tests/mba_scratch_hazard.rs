//! MBA 变体的临时寄存器（R248/R249）会不会踩到编译器的临时池？
//!
//! `mba.rs` 的混淆变体硬编码 `POP_REG 249` / `POP_REG 248` 当草稿纸，而
//! `compiler/regs.rs` 的临时池正好从 248 开始分配。只要某个 `emit_add/sub/xor`
//! 发射点上池里的临时值还活着，变体就会把它覆盖掉——**算出错值、不崩溃**。
//!
//! 这里用多种「左操作数先占住临时寄存器、右操作数又回退到栈式发射」的嵌套形状
//! 在 Paranoid（= MBA 开启）下逐值对拍原生。Paranoid 下变体按 25% 概率选中，
//! 所以形状要够多：全部出现错值才叫隔离干净，出现部分错值反而是最典型的信号。
//!
//! 期望值一律用 `wrapping_*` 现算，避免 debug 溢出 panic 掩盖真实差异。

use aegis_vm_macro::vm_protect;

/// 原生孪生体：与 VM 版逐字同构
fn native_add_of_products(a: u64, b: u64, c: u64, d: u64) -> u64 {
    a.wrapping_mul(b).wrapping_add(c.wrapping_mul(d))
}

#[vm_protect(level = "paranoid")]
fn add_of_products(a: u64, b: u64, c: u64, d: u64) -> u64 {
    a * b + c * d
}

fn native_and_then_add(a: u64, b: u64, c: u64, d: u64) -> u64 {
    (a & b).wrapping_add(c & d)
}

#[vm_protect(level = "paranoid")]
fn and_then_add(a: u64, b: u64, c: u64, d: u64) -> u64 {
    (a & b) + (c & d)
}

fn native_nested(a: u64, b: u64, c: u64, d: u64) -> u64 {
    (a & b)
        .wrapping_add(c & d)
        .wrapping_add((a ^ b).wrapping_add(c ^ d))
}

#[vm_protect(level = "paranoid")]
fn nested(a: u64, b: u64, c: u64, d: u64) -> u64 {
    ((a & b) + (c & d)) + ((a ^ b) + (c ^ d))
}

fn native_mul_by_sum(a: u64, b: u64, c: u64, d: u64) -> u64 {
    (a & b).wrapping_mul(c.wrapping_add(d))
}

#[vm_protect(level = "paranoid")]
fn mul_by_sum(a: u64, b: u64, c: u64, d: u64) -> u64 {
    (a & b) * (c + d)
}

fn native_sub_chain(a: u64, b: u64, c: u64, d: u64) -> u64 {
    (a & b).wrapping_sub(c & d)
}

#[vm_protect(level = "paranoid")]
fn sub_chain(a: u64, b: u64, c: u64, d: u64) -> u64 {
    (a & b) - (c & d)
}

fn native_xor_then_add(a: u64, b: u64, c: u64, d: u64) -> u64 {
    (a & b).wrapping_add(c ^ d)
}

#[vm_protect(level = "paranoid")]
fn xor_then_add(a: u64, b: u64, c: u64, d: u64) -> u64 {
    (a & b) + (c ^ d)
}

/// 左操作数是移位（有可能走融合/寄存器路径），右边是纯栈式加法
fn native_shift_plus_add(a: u64, b: u64, c: u64, d: u64) -> u64 {
    (a >> 1).wrapping_add(c.wrapping_add(d & b))
}

#[vm_protect(level = "paranoid")]
fn shift_plus_add(a: u64, b: u64, c: u64, d: u64) -> u64 {
    (a >> 1) + (c + (d & b))
}

#[test]
fn mba_scratch_must_not_clobber_live_temps() {
    let xs: [(u64, u64, u64, u64); 8] = [
        (0, 0, 0, 0),
        (1, 1, 1, 1),
        (0xFF, 0x0F, 0xF0, 0xAA),
        (u64::MAX, 1, 2, 3),
        (0x8000_0000_0000_0000, 0x7FFF_FFFF_FFFF_FFFF, 3, 5),
        (0x1234_5678_9ABC_DEF0, 0xFEDC_BA98_7654_3210, 7, 11),
        (12345, 67890, 24680, 13579),
        (u64::MAX, u64::MAX, u64::MAX, u64::MAX),
    ];

    for &(a, b, c, d) in &xs {
        assert_eq!(add_of_products(a, b, c, d), native_add_of_products(a, b, c, d),
            "add_of_products a={a:#x} b={b:#x} c={c:#x} d={d:#x}");
        assert_eq!(and_then_add(a, b, c, d), native_and_then_add(a, b, c, d),
            "and_then_add a={a:#x} b={b:#x} c={c:#x} d={d:#x}");
        assert_eq!(nested(a, b, c, d), native_nested(a, b, c, d),
            "nested a={a:#x} b={b:#x} c={c:#x} d={d:#x}");
        assert_eq!(mul_by_sum(a, b, c, d), native_mul_by_sum(a, b, c, d),
            "mul_by_sum a={a:#x} b={b:#x} c={c:#x} d={d:#x}");
        assert_eq!(sub_chain(a, b, c, d), native_sub_chain(a, b, c, d),
            "sub_chain a={a:#x} b={b:#x} c={c:#x} d={d:#x}");
        assert_eq!(xor_then_add(a, b, c, d), native_xor_then_add(a, b, c, d),
            "xor_then_add a={a:#x} b={b:#x} c={c:#x} d={d:#x}");
        assert_eq!(shift_plus_add(a, b, c, d), native_shift_plus_add(a, b, c, d),
            "shift_plus_add a={a:#x} b={b:#x} c={c:#x} d={d:#x}");
    }
}
