//! VM Execution Engine
//!
//! Main dispatch loop using indirect threading (function pointer table)
//! This eliminates the switch-case pattern visible in binary analysis.

use crate::error::{VmError, VmResult};
use crate::native::NativeRegistry;
use crate::state::{VmState, MAX_INSTRUCTIONS};

// Indirect dispatch via function pointer table
use crate::handlers::dispatch::dispatch_indirect;

/// Execute bytecode with given input, return result
pub fn execute(code: &[u8], input: &[u8]) -> VmResult<u64> {
    let mut state = VmState::new(code, input);
    run(&mut state)?;
    Ok(state.result)
}

/// 执行字节码，并在进入执行循环之前先做完整性校验。
///
/// 与 `execute` 的唯一区别：先按 `integrity` 表核对字节码，不匹配直接返回
/// `Err(VmError::IntegrityFailed)`，**不进入执行循环**（fail-closed）。
///
/// 错误码之所以不含区域号：`IntegrityError` 的 `Display` 会带 `region N (bytes a..b)`，
/// 那是给调用方/trace 用的定位信息；产物里的错误码一旦带上它，等于把「改哪里会被发现」
/// 白送给分析者。需要定位时调 `StaticIntegrity::verify` 拿 `IntegrityError`。
pub fn execute_verified(
    code: &[u8],
    input: &[u8],
    integrity: &crate::integrity::StaticIntegrity,
) -> VmResult<u64> {
    if let Err(err) = integrity.verify(code) {
        // 区域号只在 debug + 显式开关下打日志，产物错误码恒为 IntegrityFailed。
        #[cfg(all(debug_assertions, feature = "std"))]
        if std::env::var_os("AEGIS_INTEGRITY_TRACE").is_some() {
            eprintln!("INTEGRITY {err}");
        }
        let _ = err;
        return Err(VmError::IntegrityFailed);
    }
    // 入口校验之后接着做**执行期抽样**：长跑期间被改的字节码靠这一层发现。
    let mut state = VmState::new(code, input);
    state.integrity = Some(*integrity);
    run(&mut state)?;
    Ok(state.result)
}

/// Execute bytecode with native function registry
pub fn execute_with_natives(code: &[u8], input: &[u8], registry: &NativeRegistry) -> VmResult<u64> {
    let mut state = VmState::new(code, input);
    run_with_natives(&mut state, registry)?;
    Ok(state.result)
}

/// Execute bytecode with native function table (array of function pointers)
/// This is used by the vm_protect macro for compiled native calls
pub fn execute_with_native_table(code: &[u8], input: &[u8], native_table: &[fn(&[u64]) -> u64]) -> VmResult<u64> {
    let mut state = VmState::new(code, input);
    state.set_native_table(native_table);
    run_with_native_table(&mut state)?;
    Ok(state.result)
}

/// 与 `execute_with_native_table` 相同，但带上区域表做**执行期抽样**（`#[vm_protect]` 的
/// Paranoid 档走这条；入口的全量校验由宏在 `call_once` 里做，这里只负责长跑期间的抽查）。
///
/// 表按值传：`StaticIntegrity` 是 `Copy`，内部只有一个 `&'static [RegionInfo]` + usize，
/// 所以调用方不需要把表塞进 `static`（测试里可以就地构造）。
pub fn execute_with_native_table_verified(
    code: &[u8],
    input: &[u8],
    native_table: &[fn(&[u64]) -> u64],
    integrity: crate::integrity::StaticIntegrity,
) -> VmResult<u64> {
    let mut state = VmState::new(code, input);
    state.set_native_table(native_table);
    state.integrity = Some(integrity);
    run_with_native_table(&mut state)?;
    Ok(state.result)
}

/// Main execution loop with native function table support
pub fn run_with_native_table(state: &mut VmState) -> VmResult<()> {
    #[cfg(feature = "antidebug")]
    crate::antidebug::guard()?;
    let empty_registry = crate::native::empty_registry();
    #[cfg(all(debug_assertions, feature = "std"))]
    crate::diag::on_enter(state.code);
    while !state.halted && state.ip < state.code.len() {
        // Instruction count limit
        state.instruction_count += 1;
        if state.instruction_count > MAX_INSTRUCTIONS {
            return Err(VmError::MaxInstructionsExceeded);
        }
        // 反调试复检与区域抽样共用一个门：`INSTR_PERIOD` 是 `SAMPLE_EVERY` 的整数倍
        // （常量断言在 src/antidebug.rs 里钉住），所以每 `SAMPLE_EVERY` 条指令进一次
        // 内层，再判 1/`INSTR_PERIOD`。两条独立的逐指令检查实测要 ~1.8 ns/指令
        // （占 dispatch 的 40%），合并后热路径只剩一次位与 + 一次可预测的未命中。
        if state.instruction_count & (crate::integrity::SAMPLE_EVERY - 1) == 0 {
            #[cfg(feature = "antidebug")]
            crate::antidebug::guard_periodic(state.instruction_count)?;
            crate::integrity::sample_periodic(
                state.code,
                state.integrity,
                state.instruction_count,
            )?;
        }

        // Fetch opcode
        // release 下不定义，避免 clippy 报「未使用变量」
        #[cfg(all(debug_assertions, feature = "std"))]
        let trace_ip = state.ip;
        let opcode = state.read_u8()?;
        // 全指令跟踪（仅 debug，运行期开关）：见 `crate::diag`
        #[cfg(all(debug_assertions, feature = "std"))]
        crate::diag::on_instruction(trace_ip, opcode, state.code, state.ip, state.stack.len());

        // 动态剖析：只统计，不改执行路径。
        #[cfg(feature = "prof")]
        crate::prof::tally(crate::build_config::OPCODE_DECODE[opcode as usize]);

        // Indirect dispatch via function pointer table
        dispatch_indirect(state, opcode, empty_registry)?;
    }

    Ok(())
}

/// Execute bytecode, return full state (for debugging)
pub fn execute_with_state<'a>(code: &'a [u8], input: &'a [u8]) -> VmResult<VmState<'a>> {
    let mut state = VmState::new(code, input);
    run(&mut state)?;
    Ok(state)
}

/// Main execution loop (without native functions)
pub fn run(state: &mut VmState) -> VmResult<()> {
    let empty_registry = crate::native::empty_registry();
    run_with_natives(state, empty_registry)
}

/// Main execution loop with native function support
/// Uses indirect threading (function pointer table) for opcode dispatch
pub fn run_with_natives(state: &mut VmState, registry: &NativeRegistry) -> VmResult<()> {
    #[cfg(feature = "antidebug")]
    crate::antidebug::guard()?;
    // 运行期字节码反汇编：`AEGIS_BC=1` 时把**最终字节码**按指令切开打印。
    //
    // 为什么要它：宏侧的 `AEGIS_DUMP` 是**编译期**读环境变量，cargo 不会因为环境变量
    // 变化重新展开，必须 touch 宏源码强制重编译（一轮 ≈ 40 秒）。而字节码是运行时
    // 手里就有的东西：一次编译之后，任何时候都能把产物摊开看，且用的就是本构建自己的
    // 解码表（不存在「表属于别的构建」的坑）。
    #[cfg(all(debug_assertions, feature = "std"))]
    crate::diag::on_enter(state.code);
    while !state.halted && state.ip < state.code.len() {
        // Instruction count limit
        state.instruction_count += 1;
        if state.instruction_count > MAX_INSTRUCTIONS {
            return Err(VmError::MaxInstructionsExceeded);
        }
        // 反调试复检与区域抽样共用一个门：`INSTR_PERIOD` 是 `SAMPLE_EVERY` 的整数倍
        // （常量断言在 src/antidebug.rs 里钉住），所以每 `SAMPLE_EVERY` 条指令进一次
        // 内层，再判 1/`INSTR_PERIOD`。两条独立的逐指令检查实测要 ~1.8 ns/指令
        // （占 dispatch 的 40%），合并后热路径只剩一次位与 + 一次可预测的未命中。
        if state.instruction_count & (crate::integrity::SAMPLE_EVERY - 1) == 0 {
            #[cfg(feature = "antidebug")]
            crate::antidebug::guard_periodic(state.instruction_count)?;
            crate::integrity::sample_periodic(
                state.code,
                state.integrity,
                state.instruction_count,
            )?;
        }

        // Fetch opcode
        #[cfg(all(debug_assertions, feature = "std"))]
        let trace_ip = state.ip;
        let opcode = state.read_u8()?;
        #[cfg(all(debug_assertions, feature = "std"))]
        crate::diag::on_instruction(trace_ip, opcode, state.code, state.ip, state.stack.len());
        // 动态剖析：两条执行循环都必须计数，否则走 run_with_natives 的负载
        // 会静默统计成 0，测出来的「指令数」根本不是真实执行条数。
        #[cfg(feature = "prof")]
        crate::prof::tally(crate::build_config::OPCODE_DECODE[opcode as usize]);


        // Indirect dispatch via function pointer table
        // This replaces the switch-case pattern for better obfuscation
        dispatch_indirect(state, opcode, registry)?;
    }

    Ok(())
}

