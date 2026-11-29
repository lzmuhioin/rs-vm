//! Execution Control Handlers
//!
//! HALT, HALT_ERR

use crate::error::{VmError, VmResult};
use crate::state::VmState;

/// HALT: Stop execution, result is top of stack
///
/// 空栈时返回 0：`tests/vm_opcodes.rs::test_halt_with_empty_stack` 锁定了这条
/// 既定契约（无返回值的手写字节码视为返回 0），不是静默错误。
pub fn handle_halt(state: &mut VmState) -> VmResult<()> {
    state.halted = true;
    state.result = state.pop().unwrap_or(0);
    Ok(())
}

/// HALT_ERR: Stop execution with error
pub fn handle_halt_err(state: &mut VmState) -> VmResult<()> {
    let error_code = state.read_u8()?;
    state.halted = true;
    state.last_error = match error_code {
        1 => VmError::InvalidOpcode,
        2 => VmError::StackUnderflow,
        3 => VmError::StackOverflow,
        7 => VmError::IntegrityFailed,
        _ => VmError::StateCorrupt,
    };
    Err(state.last_error)
}
