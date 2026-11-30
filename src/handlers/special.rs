//! Special Operation Handlers (Anti-analysis)
//!
//! NOP_N, OPAQUE_TRUE, OPAQUE_FALSE, HASH_CHECK, TIMING_CHECK

use crate::error::{VmError, VmResult};
use crate::state::VmState;

/// NOP_N: Skip N bytes
pub fn handle_nop_n(state: &mut VmState) -> VmResult<()> {
    let count = state.read_u8()?;
    state.ip += count as usize;
    if state.ip > state.code.len() {
        return Err(VmError::InvalidJumpTarget);
    }
    Ok(())
}

/// OPAQUE_TRUE: Opaque predicate that always evaluates to true
/// Pushes 1 to stack
pub fn handle_opaque_true(state: &mut VmState) -> VmResult<()> {
    // x * (x + 1) is always even (product of two consecutive integers)
    // So x * (x + 1) % 2 == 0 is always true
    // We use a runtime value to prevent static analysis
    let x = state.instruction_count;
    let product = x.wrapping_mul(x.wrapping_add(1));
    #[allow(clippy::manual_is_multiple_of)]
    let result = if product % 2 == 0 {
        1u64
    } else {
        0u64 // Never reached
    };
    state.push(result)
}

/// OPAQUE_FALSE: Opaque predicate that always evaluates to false
/// Pushes 0 to stack
pub fn handle_opaque_false(state: &mut VmState) -> VmResult<()> {
    // x * (x + 1) is always even (product of two consecutive integers)
    // So x * (x + 1) % 2 != 0 is always false
    let x = state.instruction_count;
    let product = x.wrapping_mul(x.wrapping_add(1));
    #[allow(clippy::manual_is_multiple_of)]
    let result = if product % 2 != 0 {
        1u64 // Never reached
    } else {
        0u64
    };
    state.push(result)
}

/// HASH_CHECK: Verify bytecode integrity
pub fn handle_hash_check(state: &mut VmState) -> VmResult<()> {
    let expected = state.read_u32()?;

    // FNV-1a hash of bytecode (randomized constants per build)
    let mut hash = crate::build_config::FNV_BASIS_32;
    for &byte in state.code {
        hash ^= byte as u32;
        hash = hash.wrapping_mul(crate::build_config::FNV_PRIME_32);
    }

    if hash != expected {
        return Err(VmError::IntegrityFailed);
    }
    Ok(())
}

/// TIMING_CHECK: 时序软信号（**永不判死**）。
///
/// 语义：
/// - 第一次调用只记时间戳（函数序言那枚），第二次比较（返回前那枚），所以测的是
///   **本次调用在 VM 里执行的墙钟时间**；
/// - 超过 [`MAX_DELTA_NS`] 只调 [`crate::antidebug::note_timing_anomaly`] 记一笔，
///   让调用级复检间隔收紧到 64 次调用 —— 不做 `Err(TimingAnomaly)`。
///
/// 为什么绝不判死：容器被抢占、CI 抖动、GC 停顿都能让一次调用超过 100 ms；而且
/// 这个判据没有「同机参照系」，单看绝对值分不清「慢」和「被单步」。软信号只影响
/// 复检频率，误判的代价是多读几次 `/proc/self/status`，不是杀进程。
///
/// 时钟不可用（`no_std` / `vm_debug` 构建）时 `current_time_ns()` 返回 0，这里直接放行。
pub fn handle_timing_check(state: &mut VmState) -> VmResult<()> {
    const MAX_DELTA_NS: u64 = 100_000_000; // 100 ms

    let now = state.current_time_ns();
    if now == 0 {
        return Ok(());
    }
    if state.last_timing_ns == 0 {
        state.last_timing_ns = now;
        return Ok(());
    }
    let delta_ns = now.saturating_sub(state.last_timing_ns);
    if delta_ns > MAX_DELTA_NS {
        // `antidebug` 特性可以关掉（wasm/no_std 构建就是 `whitebox_lite` 单特性）：
        // 那时候「软信号」这个消费者根本不存在，时钟也没有（`current_time_ns` 恒 0，
        // 上面就早退了），所以这里必须跟着特性一起消掉，否则 wasm 构建编不过。
        #[cfg(feature = "antidebug")]
        crate::antidebug::note_timing_anomaly();
    }
    // 无论是否异常都刷新：否则一次超时会让后面每次调用都「看起来超时」。
    state.last_timing_ns = now;
    Ok(())
}

#[cfg(all(
    test,
    feature = "std",
    feature = "antidebug",
    not(feature = "vm_debug")
))]
mod tests {
    use super::*;

    /// 时序判据只作软信号：超阈值也必须 `Ok`，且必须把间隔收紧（置软信号位）。
    #[test]
    fn timing_check_flags_softly_but_never_fails() {
        let code = [0u8; 4];
        let mut state = VmState::new(&code, &[]);

        // 第一次只盖时间戳
        assert!(handle_timing_check(&mut state).is_ok());
        assert!(state.last_timing_ns > 0, "首次应当记录时间戳");

        // 伪造 150 ms 间隔：只置软信号，不返回 Err
        state.last_timing_ns = state.current_time_ns().saturating_sub(150_000_000);
        assert!(
            handle_timing_check(&mut state).is_ok(),
            "时序异常不得判死（容器抖动/GC 停顿都会误报）"
        );
        assert!(
            crate::antidebug::timing_anomaly_seen(),
            "应当记一笔软信号以收紧复检间隔"
        );
    }
}

