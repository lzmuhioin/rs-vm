//! 完整性**自动校验**的行为契约（决议 `docs/adr/draft/2026-11-29-integrity-auto-verification.md`）。
//!
//! 这些用例先于实现写（TDD）：`StaticIntegrity` / `execute_verified` 还不存在时编译不过，
//! 即「因功能缺失而红」。判据：
//!
//! 1. 表正确 → 与 `execute` 结果一致；
//! 2. 字节码被改一个字节 → `Err(VmError::IntegrityFailed)`，且**不是**「改完之后的结果」；
//! 3. 表本身对不上字节码（模拟换 seed / 旧产物）→ 同样 fail-closed；
//! 4. 失败信息里**不含区域号**（泄漏定位信息）。

use aegis_vm::build_config::opcodes::{exec, stack};
use aegis_vm::error::VmError;
use aegis_vm::integrity::{compute_hash, RegionInfo, StaticIntegrity};
use aegis_vm::{execute, execute_verified};

/// 64 字节一块，与 `integrity::DEFAULT_REGION_SIZE` 一致。
const REGION: usize = 64;

/// 按字节码造 region 表（模拟宏在编译期生成的那张表）。
fn table_for(code: &[u8]) -> Vec<RegionInfo> {
    let mut regions = Vec::new();
    let mut offset = 0usize;
    while offset < code.len() {
        let end = (offset + REGION).min(code.len());
        regions.push(RegionInfo {
            start: offset as u32,
            end: end as u32,
            hash: compute_hash(&code[offset..end]),
        });
        offset = end;
    }
    regions
}

/// 把 `Vec` 泄漏成 `'static`，模拟宏生成的 `static REGIONS: [RegionInfo; N]`。
fn leak(regions: Vec<RegionInfo>) -> &'static [RegionInfo] {
    Box::leak(regions.into_boxed_slice())
}

/// 一段能算出 42 的最小字节码。
fn program() -> Vec<u8> {
    vec![stack::PUSH_IMM8, 42, exec::HALT]
}

#[test]
fn verified_execute_matches_plain_execute() {
    let code = program();
    let expected = execute(&code, &[]).unwrap();
    assert_eq!(expected, 42, "前提：这段字节码应当算出 42");

    let regions = leak(table_for(&code));
    let integrity = StaticIntegrity::new(regions, REGION);
    assert_eq!(
        execute_verified(&code, &[], &integrity).unwrap(),
        expected,
        "表正确时，自动校验不得改变执行结果"
    );
}

#[test]
fn tampered_bytecode_is_rejected_before_execution() {
    let original = program();
    let regions = leak(table_for(&original));
    let integrity = StaticIntegrity::new(regions, REGION);

    // 把立即数 42 改成 43：如果校验没拦住，execute 会返回 43。
    let mut tampered = original.clone();
    tampered[1] = 43;

    match execute_verified(&tampered, &[], &integrity) {
        Err(VmError::IntegrityFailed) => {}
        other => panic!("篡改必须返回 Err(IntegrityFailed)，实际是 {other:?}"),
    }
}

#[test]
fn table_that_does_not_match_bytecode_is_rejected() {
    // 模拟「表属于另一次构建」：表按程序 A 生成，却拿程序 B 去执行。
    let a = program();
    let regions = leak(table_for(&a));
    let integrity = StaticIntegrity::new(regions, REGION);

    let b = vec![stack::PUSH_IMM8, 7, exec::HALT];
    match execute_verified(&b, &[], &integrity) {
        Err(VmError::IntegrityFailed) => {}
        other => panic!("表与字节码不匹配必须 fail-closed，实际是 {other:?}"),
    }
}

#[test]
fn integrity_failure_does_not_leak_region_index() {
    let original = program();
    let regions = leak(table_for(&original.clone()));
    let integrity = StaticIntegrity::new(regions, REGION);

    let mut tampered = original;
    tampered[1] = 43;

    let err = execute_verified(&tampered, &[], &integrity).unwrap_err();
    let text = format!("{err} {err:?}");
    assert!(
        !text.contains("E05"),
        "错误信息不得带宏里的区域号编码（E05），实际: {text}"
    );
    assert!(
        !text.contains("region"),
        "错误信息不得暴露区域概念，实际: {text}"
    );
}

/// 空字节码 + 空表：**不误报**、不 panic，行为与 `execute` 一致。
///
/// 这条最初写的是 `is_err()`，实测为红——查证后确认是**测试写错**而不是实现错：
/// `execute(&[])` 根本不进执行循环，返回 `Ok(state.result)`＝`Ok(0)`；
/// 空表覆盖 0 字节 = 0 == 0，也确实「没有东西可校验」。所以契约是 Ok(0)，
/// 而真正该守住的是「不 panic、不越界」。
#[test]
fn empty_bytecode_is_not_treated_as_tampering() {
    let code: Vec<u8> = Vec::new();
    let regions = leak(table_for(&code));
    let integrity = StaticIntegrity::new(regions, REGION);

    assert!(
        integrity.verify(&code).is_ok(),
        "空表配空码应当通过（没有可校验内容），而不是报 SizeMismatch"
    );
    assert_eq!(
        execute_verified(&code, &[], &integrity).unwrap(),
        execute(&code, &[]).unwrap(),
        "空字节码的行为必须与 execute 一致"
    );
}
