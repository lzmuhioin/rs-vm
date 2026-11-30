//! # RustAegis VM
//!
//! Custom Virtual Machine for code virtualization and protection.
//!
//! This VM converts critical Rust code to custom bytecode that is interpreted
//! at runtime, making static analysis and patching extremely difficult.
//!
//! ## Features
//!
//! - **Hybrid Architecture**: Stack + register based for flexibility
//! - **98 Opcodes**: Complete instruction set for complex logic (incl. 2 fused superinstructions)
//! - **Anti-Analysis**: Opaque predicates are emitted in polymorphic padding (standard
//!   level and up). Integrity is verified automatically: every protected function checks
//!   its full hash (and, at paranoid level, its per-region hashes) once per process,
//!   inside the decrypted-bytecode cache; failures surface as `VmError::IntegrityFailed`.
//!   The `TIMING_CHECK` handler is still exported but not run automatically.
//! - **Cross-Platform**: x86_64, aarch64, wasm32; `no_std` via `alloc`
//!
//! ## Example
//!
//! ```rust
//! use aegis_vm::{execute, build_config::opcodes::{stack, arithmetic, exec}};
//!
//! // Simple bytecode: 40 + 2 = 42
//! let bytecode = [
//!     stack::PUSH_IMM8, 40,
//!     stack::PUSH_IMM8, 2,
//!     arithmetic::ADD,
//!     exec::HALT,
//! ];
//!
//! let result = execute(&bytecode, &[]).unwrap();
//! assert_eq!(result, 42);
//! ```

#![cfg_attr(not(feature = "std"), no_std)]

// CRITICAL: Whitebox feature is required for encrypted bytecode execution
// The proc-macro encrypts bytecode using WBC-derived keys at compile time.
// Without this feature, the runtime cannot derive the same keys to decrypt.
#[cfg(not(any(feature = "whitebox", feature = "whitebox_lite")))]
compile_error!(
    "Aegis VM: 'whitebox' or 'whitebox_lite' feature is required for encrypted bytecode execution! \
     Add `features = [\"whitebox\"]` to your aegis_vm dependency in Cargo.toml."
);

#[cfg(not(feature = "std"))]
extern crate alloc;

// Re-export the proc-macros for easier usage
pub use aegis_vm_macro::vm_protect;
pub use aegis_vm_macro::obfuscate_strings;
pub use aegis_vm_macro::aegis_str;

pub mod error;
#[cfg(feature = "antidebug")]
pub mod antidebug;
#[cfg(feature = "prof")]
pub mod prof;
pub mod opcodes;
/// 运行期诊断：字节码反汇编等（仅 debug + std，见 docs/adr/draft/2026-11-29-fast-debug-tooling.md）
#[cfg(all(debug_assertions, feature = "std"))]
pub mod diag;
pub mod state;
pub mod handlers;
pub mod engine;
pub mod bytecode;
pub mod crypto;
pub mod native;
pub mod integrity;
pub mod smc;
pub mod string_obfuscation;

// White-box cryptography module (required for encrypted bytecode)
// The proc-macro uses WBC for key derivation, runtime must match.
#[cfg(any(feature = "whitebox", feature = "whitebox_lite"))]
pub mod whitebox;

// Async VM module (experimental)
// Provides async/await based execution for state machine obfuscation
#[cfg(feature = "async_vm")]
pub mod async_vm;

// Re-exports for macro-generated code (works in user's no_std crates)
pub use spin::Once as SpinOnce;
#[cfg(feature = "std")]
pub use std::vec::Vec as StdVec;
#[cfg(not(feature = "std"))]
pub use alloc::vec::Vec as StdVec;

// Re-exports
pub use error::{VmError, VmResult};
pub use state::VmState;
pub use engine::{execute, execute_with_state, execute_with_natives, execute_with_native_table, execute_with_native_table_verified, run, run_with_natives, run_with_native_table};
pub use bytecode::{BytecodeHeader, BytecodePackage, ProtectionLevel, BuildInfo};
pub use crypto::CryptoContext;
pub use native::{NativeRegistry, NativeRegistryBuilder, NativeFunction, standard_ids};
pub use integrity::{IntegrityTable, IntegrityError, StaticIntegrity, RegionInfo, compute_hash, verify_hash};
pub use engine::execute_verified;
pub use smc::{SmcConfig, execute_smc, execute_smc_with_natives, encrypt_bytecode, decrypt_bytecode};

/// fail-closed 终止：给**没有 `Result` 可返**的路径用（`#[vm_protect]` 生成的函数就是）。
///
/// 为什么不是 `panic!`：下游 crate 可以 `catch_unwind`、也可以把 panic 策略设成 unwind，
/// 一旦被吞掉，反调试就退化成可选的装饰。这里 `abort()` 不给任何 unwinding 钩子机会。
/// `no_std` 没有 `abort`，用不返回的死循环兜底（同样吞不掉）。
///
/// 参数 `code` 是错误码标签（如 `"E04"`），只在 debug 构建 + `AEGIS_FATAL_TRACE=1` 时
/// 打印到 stderr；release 产物里不引用任何字符串，不引入可被搜索的特征串。
#[inline(never)]
#[cold]
pub fn fatal(code: &'static str) -> ! {
    #[cfg(all(debug_assertions, feature = "std"))]
    if std::env::var_os("AEGIS_FATAL_TRACE").is_some() {
        eprintln!("FATAL {code}");
    }
    #[cfg(feature = "std")]
    {
        let _ = code;
        std::process::abort()
    }
    #[cfg(not(feature = "std"))]
    {
        let _ = code;
        loop {
            core::hint::spin_loop();
        }
    }
}

/// Build-time generated configuration
pub mod build_config {
    include!(concat!(env!("OUT_DIR"), "/build_config.rs"));
}

/// VM version
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// FNV-1a hash for bytecode integrity (randomized constants per build)
///
/// Used for HASH_CHECK opcode and general integrity verification
pub fn fnv1a_hash(data: &[u8]) -> u64 {
    let mut hash = build_config::FNV_BASIS_64;
    for &byte in data {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(build_config::FNV_PRIME_64);
    }
    hash
}

/// FNV-1a 32-bit hash (for smaller checksums, randomized constants per build)
pub fn fnv1a_hash32(data: &[u8]) -> u32 {
    let mut hash = build_config::FNV_BASIS_32;
    for &byte in data {
        hash ^= byte as u32;
        hash = hash.wrapping_mul(build_config::FNV_PRIME_32);
    }
    hash
}
