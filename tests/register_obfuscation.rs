//! 寄存器操作数编码的不变量（运行时那一半）
//!
//! 编译期由 `build.rs` 生成表并写进 `build_config`，`vm-macro` 读同一份共享文件写出
//! 编码后的操作数字节，这里校验运行时拿到的解码表与它自洽。
//!
//! 「两次构建映射不同」没法在单次运行里断言（表是 per-build 的），那条靠
//! `ANTICHEAT_BUILD_KEY` 换种子重建后比对表文件来验证。

use aegis_vm::build_config::{REG_DECODE, REG_ENCODE};

#[test]
fn encode_and_decode_are_mutual_inverses() {
    for (slot, &encoded_byte) in REG_ENCODE.iter().enumerate() {
        let encoded = encoded_byte as usize;
        assert_eq!(
            REG_DECODE[encoded] as usize, slot,
            "REG_DECODE 不是 REG_ENCODE 的逆：槽 {slot} 编码成 {encoded}，解回 {}",
            REG_DECODE[encoded]
        );
    }
}

#[test]
fn encode_is_a_bijection() {
    let mut seen = [false; 256];
    for (slot, &encoded) in REG_ENCODE.iter().enumerate() {
        assert!(
            !seen[encoded as usize],
            "REG_ENCODE 不是双射：槽 {slot} 与更早的槽都编码成 {encoded}"
        );
        seen[encoded as usize] = true;
    }
}

#[test]
fn encode_is_not_identity_nor_a_constant_xor_mask() {
    assert!(
        REG_ENCODE.iter().enumerate().any(|(s, &e)| e as usize != s),
        "REG_ENCODE 是恒等映射——寄存器操作数在字节码里就是明文槽号"
    );

    let masks: std::collections::BTreeSet<u8> = REG_ENCODE
        .iter()
        .enumerate()
        .map(|(slot, &encoded)| encoded ^ slot as u8)
        .collect();
    assert!(
        masks.len() > 1,
        "REG_ENCODE 是常数异或掩码（掩码 {:#04x}），攻击者一次拟合就能还原全部寄存器号",
        *masks.iter().next().unwrap()
    );
}

/// 保留区（表达式临时池 248..=253、MBA 草稿 254/255）也必须被编码
///
/// 这些槽在字节码里一样是寄存器操作数。如果编码只覆盖 0..=247，临时槽就是明文，
/// 而临时槽恰好是「离算法最近」的那批值。
#[test]
fn reserved_slots_are_encoded_too() {
    // 不能逐槽 assert_ne：随机置换下单个槽恰好编码成自身的概率是 1/256，
    // 8 个槽全不撞的概率只有 ~97%，那是 flaky 测试而不是判据。
    let plain: Vec<u8> = (248..=255u8)
        .filter(|&slot| REG_ENCODE[slot as usize] == slot)
        .collect();
    assert!(
        plain.len() < 8,
        "保留区 248..=255 全部是明文槽号（{plain:?}）：临时值在字节码里可直接读"
    );
}
