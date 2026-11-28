//! `i64` 的右移必须是算术移位（高位补符号位），与 Rust 原生 `>>` 一致。
//!
//! 原实现里 `BinOp::Shr` 一律发射 `SHR`（`wrapping_shr` = 逻辑移位），
//! 于是 `-8 >> 1` 得到 9223372036854775804 而不是 -4。编译期没有任何提示 ——
//! 标注 `let x: i64` 也不会改变什么，因为问题不在类型推断，而在缺一条指令。
//!
//! 期望值全部由原生 Rust 现算，不写死魔数。

use aegis_vm::vm_protect;

/// 标注 i64 + 字面量移位量（会走寄存器融合形态）
#[vm_protect(level = "low")]
fn shr_literal_amount(n: u64) -> u64 {
    let x: i64 = -(n as i64);
    (x >> 1) as u64
}

/// 标注 i64 + 变量移位量（走栈式形态）
#[vm_protect(level = "low")]
fn shr_variable_amount(n: u64, s: u64) -> u64 {
    let x: i64 = -(n as i64);
    (x >> s) as u64
}

/// 复合赋值 `>>=`
#[vm_protect(level = "low")]
fn shr_assign(n: u64) -> u64 {
    let mut x: i64 = -(n as i64);
    x >>= 1;
    x as u64
}

/// 无符号路径必须不受影响
#[vm_protect(level = "low")]
fn shr_unsigned(n: u64) -> u64 {
    let x: u64 = 0xFFFF_FFFF_FFFF_FFF8u64.wrapping_add(n);
    x >> 1
}

/// 移位量按 64 取模（与 SHR 的既有契约一致）
#[vm_protect(level = "low")]
fn shr_amount_wraps(n: u64, s: u64) -> u64 {
    let x: i64 = -(n as i64);
    (x >> s) as u64
}

#[test]
fn signed_shift_right_preserves_sign() {
    for n in [1u64, 8, 9, 1234, i64::MAX as u64] {
        let expected = (-(n as i64) >> 1) as u64;
        assert_eq!(
            shr_literal_amount(n),
            expected,
            "n={n}: i64 的 >> 必须是算术移位"
        );
    }
}

#[test]
fn signed_shift_right_with_variable_amount() {
    for n in [1u64, 8, 1234] {
        for s in [0u64, 1, 2, 7, 63] {
            let expected = (-(n as i64) >> s) as u64;
            assert_eq!(
                shr_variable_amount(n, s),
                expected,
                "n={n} s={s}: 变量移位量也必须是算术移位"
            );
        }
    }
}

#[test]
fn signed_shift_assign_preserves_sign() {
    for n in [1u64, 8, 1234] {
        let expected = {
            let mut x = -(n as i64);
            x >>= 1;
            x as u64
        };
        assert_eq!(shr_assign(n), expected, "n={n}: >>= 必须是算术移位");
    }
}

#[test]
fn unsigned_shift_stays_logical() {
    for n in [0u64, 1, 8, 0x1234] {
        let expected = 0xFFFF_FFFF_FFFF_FFF8u64.wrapping_add(n) >> 1;
        assert_eq!(
            shr_unsigned(n),
            expected,
            "n={n}: u64 的 >> 必须保持逻辑移位"
        );
    }
}

#[test]
fn shift_amount_is_masked_to_64() {
    // 与 SHR 的既有契约一致：移位量按 64 取模
    for s in [64u64, 64 + 1, 128 + 3] {
        let expected = (-(1i64) >> (s as u32 % 64)) as u64;
        assert_eq!(
            shr_amount_wraps(1, s),
            expected,
            "s={s}: 移位量应按 64 取模"
        );
    }
}
