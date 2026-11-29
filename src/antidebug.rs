//! 动态反调试探测（Linux）。
//!
//! 设计取舍、验收标准与已知放弃项见
//! `docs/adr/draft/2026-11-29-anti-debug-hardening.md`。
//!
//! ## 为什么不是每次调用都探测
//!
//! 读一次 `/proc/self/status` 实测 6.4–8.9 µs（本机 2000 次均值），而一次
//! `execute()` 的固定成本是 47 ns（README）。差两个数量级，所以策略是
//! 「首次完整探测 + 每 [`REPROBE_EVERY`] 次调用复检」，摊薄到 ~2 ns/次。
//!
//! ## 为什么 IO 失败不算「被调试」
//!
//! 容器没挂 `/proc`、seccomp 拦 path、权限不足都会走到读失败。把「读不到」判成
//! `Traced` 等于随机杀生产进程，所以只有**明确读到 `TracerPid != 0`** 才拒绝执行。

use crate::error::{VmError, VmResult};

/// 复检间隔（调用次数）。`/proc/self/status` 一次 ~6.4 µs，摊到 4096 次调用 ≈ 1.6 ns/次。
///
/// 代价是「attach 之后最多 4096 次调用才被发现」。长时执行不会漏：
/// 单次调用内部的复检由 dispatch 循环按指令数触发（见决议 L1 采样策略）。
pub const REPROBE_EVERY: u32 = 4096;

/// 探测结论。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    /// 未发现调试迹象。
    Clean,
    /// 明确被跟踪（`TracerPid` 非 0）。
    Traced,
    /// 读不到或解析不了（非 Linux、容器未挂 `/proc`、格式变化）。
    Unknown,
}

/// 解析 `/proc/self/status` 文本里的 `TracerPid` 字段。
///
/// 纯函数，便于单测。字段缺失、值为空、解析失败都返回 `None`。
pub fn parse_tracer_pid(status_text: &str) -> Option<u32> {
    for line in status_text.lines() {
        if let Some(rest) = line.strip_prefix("TracerPid:") {
            return rest.trim().parse().ok();
        }
    }
    None
}

/// 由 `/proc/self/status` 文本判定结论。纯函数。
pub fn classify(status_text: &str) -> Status {
    match parse_tracer_pid(status_text) {
        Some(0) => Status::Clean,
        Some(_) => Status::Traced,
        None => Status::Unknown,
    }
}

/// 探测当前进程是否被调试器跟踪。
#[cfg(target_os = "linux")]
pub fn probe() -> Status {
    match std::fs::read_to_string("/proc/self/status") {
        Ok(text) => classify(&text),
        Err(_) => Status::Unknown,
    }
}

/// 非 Linux：不做探测，一律 `Unknown`（调用方据此放行）。
#[cfg(not(target_os = "linux"))]
pub fn probe() -> Status {
    Status::Unknown
}

/// 每个受保护调用进来先过这一关。
///
/// - 首次调用做完整探测，结果缓存；命中 `Traced` 直接 `Err(DebuggerDetected)`；
/// - 之后每 [`REPROBE_EVERY`] 次调用复检一次，覆盖「首次调用之后才 attach」；
/// - 仅 debug 构建认 `AEGIS_NO_ANTIDEBUG` 逃生阀（release 不认，否则一行环境变量
///   就能关掉全部反调试）。
#[cfg(target_os = "linux")]
pub fn guard() -> VmResult<()> {
    use core::sync::atomic::{AtomicU32, Ordering};
    use std::sync::OnceLock;

    static FIRST: OnceLock<Status> = OnceLock::new();
    static CALLS: AtomicU32 = AtomicU32::new(0);

    #[cfg(debug_assertions)]
    if std::env::var_os("AEGIS_NO_ANTIDEBUG").is_some() {
        return Ok(());
    }

    if *FIRST.get_or_init(probe) == Status::Traced {
        return Err(VmError::DebuggerDetected);
    }

    let n = CALLS.fetch_add(1, Ordering::Relaxed);
    if n != 0 && n.is_multiple_of(REPROBE_EVERY) && probe() == Status::Traced {
        return Err(VmError::DebuggerDetected);
    }

    Ok(())
}

/// 非 Linux：无探测能力，恒放行。
#[cfg(not(target_os = "linux"))]
pub fn guard() -> VmResult<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const NO_DEBUGGER: &str = "Name:\tcat\nState:\tR (running)\nTgid:\t42\nTracerPid:\t0\nUid:\t1000\n";
    const DEBUGGED: &str = "Name:\tcat\nState:\tt (tracing stop)\nTgid:\t42\nTracerPid:\t1234\nUid:\t1000\n";

    #[test]
    fn clean_process_is_clean() {
        assert_eq!(parse_tracer_pid(NO_DEBUGGER), Some(0));
        assert_eq!(classify(NO_DEBUGGER), Status::Clean);
    }

    #[test]
    fn traced_process_is_traced() {
        assert_eq!(parse_tracer_pid(DEBUGGED), Some(1234));
        assert_eq!(classify(DEBUGGED), Status::Traced);
    }

    #[test]
    fn missing_field_is_unknown() {
        assert_eq!(parse_tracer_pid("Name:\tcat\nState:\tR\n"), None);
        assert_eq!(classify("Name:\tcat\nState:\tR\n"), Status::Unknown);
    }

    #[test]
    fn empty_value_is_unknown() {
        assert_eq!(parse_tracer_pid("TracerPid:\n"), None);
        assert_eq!(classify("TracerPid:\n"), Status::Unknown);
    }

    #[test]
    fn non_numeric_value_is_unknown() {
        assert_eq!(parse_tracer_pid("TracerPid:\tabc\n"), None);
        assert_eq!(classify("TracerPid:\tabc\n"), Status::Unknown);
    }

    #[test]
    fn out_of_range_value_is_unknown() {
        assert_eq!(parse_tracer_pid("TracerPid:\t99999999999999999999\n"), None);
        assert_eq!(classify("TracerPid:\t99999999999999999999\n"), Status::Unknown);
    }

    #[test]
    fn crlf_and_no_trailing_newline_are_tolerated() {
        assert_eq!(parse_tracer_pid("TracerPid:\t77\r\n"), Some(77));
        assert_eq!(parse_tracer_pid("TracerPid:\t5"), Some(5));
    }

    #[test]
    fn empty_text_is_unknown() {
        assert_eq!(parse_tracer_pid(""), None);
        assert_eq!(classify(""), Status::Unknown);
    }

    #[test]
    fn first_matching_line_wins() {
        assert_eq!(parse_tracer_pid("TracerPid:\t9\nTracerPid:\t0\n"), Some(9));
    }

    /// 本进程没被 trace 时 `probe()` 必须是 `Clean`（Linux 测试机上成立）。
    #[cfg(target_os = "linux")]
    #[test]
    fn probe_self_is_not_traced() {
        assert_eq!(probe(), Status::Clean, "cargo test 自身不应处在 trace 下");
    }
}
