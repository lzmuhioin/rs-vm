//! Tests for native function registry

use aegis_vm::native::{NativeRegistry, NativeRegistryBuilder, standard_ids};
use aegis_vm::error::VmError;

#[test]
fn test_register_and_call() {
    let mut registry = NativeRegistry::new();
    registry.register(0, |_| 42).unwrap();

    assert_eq!(registry.call(0, &[]).unwrap(), 42);
}

#[test]
fn test_call_with_args() {
    let mut registry = NativeRegistry::new();
    registry.register(0, |args| {
        args.iter().sum()
    }).unwrap();

    assert_eq!(registry.call(0, &[1, 2, 3, 4, 5]).unwrap(), 15);
}

#[test]
fn test_not_found() {
    let registry = NativeRegistry::new();
    assert!(matches!(
        registry.call(99, &[]),
        Err(VmError::NativeFunctionNotFound)
    ));
}

#[test]
fn test_already_registered() {
    let mut registry = NativeRegistry::new();
    registry.register(0, |_| 1).unwrap();
    assert!(matches!(
        registry.register(0, |_| 2),
        Err(VmError::NativeFunctionAlreadyRegistered)
    ));
}

#[test]
fn test_replace() {
    let mut registry = NativeRegistry::new();
    registry.register(0, |_| 1).unwrap();
    registry.register_replace(0, |_| 2);
    assert_eq!(registry.call(0, &[]).unwrap(), 2);
}

#[test]
fn test_builder() {
    // 标准 ID 只占 0..9（每构建置换），自定义函数必须用 CUSTOM_START(128) 以上，
    // 否则会与 with_hash() 注册的标准函数撞 ID（撞车会 panic，见决议）。
    let registry = NativeRegistryBuilder::new()
        .with_function(standard_ids::CUSTOM_START, |_| 100)
        .with_function(standard_ids::CUSTOM_START + 1, |args| {
            args.first().copied().unwrap_or(0) * 2
        })
        .with_hash()
        .build();

    assert_eq!(registry.call(standard_ids::CUSTOM_START, &[]).unwrap(), 100);
    assert_eq!(
        registry.call(standard_ids::CUSTOM_START + 1, &[21]).unwrap(),
        42
    );
    assert!(registry.is_registered(standard_ids::HASH_FNV1A));
}

#[test]
fn test_builder_rejects_duplicate_id() {
    // builder 的链式签名无法返回 VmResult，但重复 ID 必须当场失败：
    // 旧实现 `let _ = register(...)` 静默丢弃新函数，调用方以为注册成功。
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        NativeRegistryBuilder::new()
            .with_function(0, |_| 1)
            .with_function(0, |_| 2)
    }));
    assert!(result.is_err(), "重复 ID 应 panic，而不是静默保留旧函数");
}

#[test]
fn test_count_and_clear() {
    let mut registry = NativeRegistry::new();
    assert_eq!(registry.count(), 0);

    registry.register(0, |_| 0).unwrap();
    registry.register(5, |_| 0).unwrap();
    assert_eq!(registry.count(), 2);

    registry.clear();
    assert_eq!(registry.count(), 0);
}
