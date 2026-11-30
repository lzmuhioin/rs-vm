//! 动态反调试探测（Linux）。
//!
//! 设计取舍、验收标准与已知放弃项见
//! `docs/adr/accepted/2026-11-29-anti-debug-hardening.md`。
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

/// 复检间隔的上界（调用次数）。实际上界由 build seed 派生到 `[1024, 4096)`，
/// 读源码预测不出具体值；`/proc/self/status` 一次 6.4–8.9 µs，摊到 1024 次以上 ≈ 2–9 ns。
pub const REPROBE_MAX: u32 = 4096;

/// 长时执行时的复检周期（VM 指令数）。单次 `execute` 最多 1M 条指令 → 最多 15 次复检。
pub const INSTR_PERIOD: u64 = 65_536;

// 执行循环把反调试复检塞进了 1/SAMPLE_EVERY 的门里（见 src/engine.rs）：两条独立的
// 逐指令检查实测 ~1.8 ns/指令，合并后只留一次位与。前提是 INSTR_PERIOD 为
// SAMPLE_EVERY 的整数倍，否则有的复检点会被静默跳过。
const _: () = assert!(
    INSTR_PERIOD.is_multiple_of(crate::integrity::SAMPLE_EVERY),
    "INSTR_PERIOD 必须是 SAMPLE_EVERY 的整数倍：复检借了抽样的门"
);

/// 命中软信号后收紧的复检间隔：可疑就把复检频率从「千次」拉到「几十次」。
const REPROBE_TIGHT: u32 = 64;

// ========== 软信号位（只记录、不单独判死） ==========
/// `/proc/self/maps` 里出现 `rr` 的映射（Record & Replay）。
pub const SOFT_RR: u8 = 1 << 0;
/// 出现 valgrind 的映射。
pub const SOFT_VALGRIND: u8 = 1 << 1;
/// 出现 ASan/TSan/MSan 的映射（插桩运行时的时序特征完全不同）。
pub const SOFT_SANITIZER: u8 = 1 << 2;
/// 环境里有本仓自己的分析开关（`AEGIS_*`）。
pub const SOFT_ANALYSIS_ENV: u8 = 1 << 3;
/// 父进程 comm 是已知分析器（gdb/lldb/rr/strace）。
pub const SOFT_DEBUGGER_PARENT: u8 = 1 << 4;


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
///
/// `TracerPid` 是主证据；`State:` 含 `t (tracing stop)` 作为第二证据
/// （自己不可能在自己的 tracing stop 里跑，但另一个线程读本进程时可能看到它）。
pub fn classify(status_text: &str) -> Status {
    match parse_tracer_pid(status_text) {
        Some(0) if !is_tracing_stop(status_text) => Status::Clean,
        Some(_) => Status::Traced,
        None if is_tracing_stop(status_text) => Status::Traced,
        None => Status::Unknown,
    }
}

/// `/proc/self/status` 的 `State:` 是否是 tracing stop（`t`）。纯函数。
pub fn is_tracing_stop(status_text: &str) -> bool {
    for line in status_text.lines() {
        if let Some(rest) = line.strip_prefix("State:") {
            return rest.trim_start().starts_with('t');
        }
    }
    false
}

/// 从 `/proc/self/maps` 文本识别已知分析器/插桩运行时的映射。纯函数。
pub fn soft_from_maps(maps_text: &str) -> u8 {
    let mut bits = 0;
    for line in maps_text.lines() {
        let path = line.rsplit_once(' ').map_or(line, |(_, p)| p);
        if path.is_empty() || path.starts_with('[') {
            continue;
        }
        if path.contains("/rr/") || path.ends_with("/rr") || path.contains("librr") {
            bits |= SOFT_RR;
        } else if path.contains("valgrind") || path.contains("vgpreload") {
            bits |= SOFT_VALGRIND;
        } else if path.contains("libasan") || path.contains("libtsan") || path.contains("libmsan") {
            bits |= SOFT_SANITIZER;
        }
    }
    bits
}

/// 父进程 comm 是否是已知分析器。纯函数（入参是 `/proc/<ppid>/comm` 的内容）。
pub fn soft_from_parent_comm(comm: &str) -> u8 {
    const KNOWN: [&str; 4] = ["gdb", "lldb", "rr", "strace"];
    if KNOWN.contains(&comm.trim()) {
        SOFT_DEBUGGER_PARENT
    } else {
        0
    }
}

/// 环境变量名里是否有本仓的分析开关（`AEGIS_*`）。纯函数。
pub fn soft_from_env_names<I, S>(names: I) -> u8
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    if names.into_iter().any(|n| n.as_ref().starts_with("AEGIS_")) {
        SOFT_ANALYSIS_ENV
    } else {
        0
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

/// 当前进程的软信号位（`SOFT_*` 的或）。只收集一次。
///
/// 软信号**不判死**：分析器的特征路径、插桩运行时、父进程名都可能是误判
/// （比如用户自己在 `rr` 下跑性能分析）。它们的用途是收紧复检间隔，以及供调用方
/// 自行上报（库不打印日志，见 AGENTS「库代码不输出诊断」）。
#[cfg(target_os = "linux")]
pub fn soft_signals() -> u8 {
    use std::sync::OnceLock;
    static SOFT: OnceLock<u8> = OnceLock::new();
    *SOFT.get_or_init(|| {
        let mut bits = 0;
        if let Ok(maps) = std::fs::read_to_string("/proc/self/maps") {
            bits |= soft_from_maps(&maps);
        }
        if let Ok(comm) = std::fs::read_to_string(format!("/proc/{}/comm", std::os::unix::process::parent_id())) {
            bits |= soft_from_parent_comm(&comm);
        }
        bits |= soft_from_env_names(std::env::vars().map(|(k, _)| k));
        bits
    })
}

/// 非 Linux：没有探测能力，恒 0。
#[cfg(not(target_os = "linux"))]
pub fn soft_signals() -> u8 {
    0
}

/// 复检间隔（调用次数），由 build seed 派生，落在 `[1024, REPROBE_MAX)`；
/// 命中软信号时收紧到 [`REPROBE_TIGHT`]。
#[cfg(target_os = "linux")]
fn reprobe_every() -> u32 {
    use std::sync::OnceLock;
    static N: OnceLock<u32> = OnceLock::new();
    *N.get_or_init(|| {
        if soft_signals() != 0 {
            return REPROBE_TIGHT;
        }
        let seed = crate::build_config::get_build_seed();
        let mixed = u32::from_le_bytes([seed[0], seed[1], seed[2], seed[3]]);
        let span = REPROBE_MAX - 1024;
        1024 + (mixed % span)
    })
}

/// `TIMING_CHECK` 命中过（某次受保护调用耗时超过阈值）。
///
/// 与 [`soft_signals`] 不同：那个是进程启动时一次性收集的**静态**特征，这个只能在
/// 运行期累积（第一次命中可能发生在第 100 万次调用），所以单独用原子量记，不进 `OnceLock`。
#[cfg(target_os = "linux")]
static TIMING_ANOMALY: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// 记一笔时序异常。**只收紧复检间隔，绝不判死** —— 容器被抢占、GC 停顿、CI 抖动
/// 都能让一次调用超过 100 ms，那是环境不是调试器。
#[cfg(target_os = "linux")]
#[inline]
pub fn note_timing_anomaly() {
    TIMING_ANOMALY.store(true, core::sync::atomic::Ordering::Relaxed);
}

/// 时序异常是否出现过（供调用方自行上报；库不打印日志）。
#[cfg(target_os = "linux")]
#[inline]
pub fn timing_anomaly_seen() -> bool {
    TIMING_ANOMALY.load(core::sync::atomic::Ordering::Relaxed)
}

/// 非 Linux：无时钟接线，恒 false。
#[cfg(not(target_os = "linux"))]
#[inline]
pub fn note_timing_anomaly() {}

/// 非 Linux：恒 false。
#[cfg(not(target_os = "linux"))]
#[inline]
pub fn timing_anomaly_seen() -> bool {
    false
}

/// 当前生效的复检间隔：命中时序异常就压到 [`REPROBE_TIGHT`]。
#[cfg(target_os = "linux")]
#[inline]
fn effective_every() -> u32 {
    if timing_anomaly_seen() {
        REPROBE_TIGHT
    } else {
        reprobe_every()
    }
}

/// 每个受保护调用进来先过这一关。
///
/// - 首次调用做完整探测，结果缓存；命中 `Traced` 直接 `Err(DebuggerDetected)`；
/// - 之后每 [`reprobe_every`] 次调用复检一次，覆盖「首次调用之后才 attach」；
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
    if n != 0 && n.is_multiple_of(effective_every()) && probe() == Status::Traced {
        return Err(VmError::DebuggerDetected);
    }

    Ok(())
}

/// 长时执行时的复检：dispatch 循环每 [`INSTR_PERIOD`] 条指令调一次。
///
/// 存在的理由：`guard()` 只在**调用入口**跑，一次 `execute` 跑几十万条指令期间
/// attach 上去是看不见的。这里按指令数采样，成本是一次取模比较。
#[cfg(target_os = "linux")]
#[inline]
pub fn guard_periodic(instruction_count: u64) -> VmResult<()> {
    if !instruction_count.is_multiple_of(INSTR_PERIOD) {
        return Ok(());
    }
    #[cfg(debug_assertions)]
    if std::env::var_os("AEGIS_NO_ANTIDEBUG").is_some() {
        return Ok(());
    }
    if probe() == Status::Traced {
        return Err(VmError::DebuggerDetected);
    }
    Ok(())
}

/// 非 Linux：无探测能力，恒放行。
#[cfg(not(target_os = "linux"))]
pub fn guard() -> VmResult<()> {
    Ok(())
}

/// 非 Linux：无探测能力，恒放行。
#[cfg(not(target_os = "linux"))]
pub fn guard_periodic(_instruction_count: u64) -> VmResult<()> {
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

    #[test]
    fn tracing_stop_counts_even_without_tracer_pid() {
        // TracerPid 字段缺失但状态已是 tracing stop：仍判 Traced（第二证据）
        assert!(is_tracing_stop("State:\tt (tracing stop)\n"));
        assert_eq!(classify("State:\tt (tracing stop)\n"), Status::Traced);
        assert_eq!(classify("State:\tS (sleeping)\nTracerPid:\t0\n"), Status::Clean);
        assert!(!is_tracing_stop("State:\tR (running)\n"));
    }

    #[test]
    fn maps_soft_signals() {
        let rr = "7f00-7f01 r-xp 00000000 00:00 0 /usr/lib/librr.so\n";
        assert_eq!(soft_from_maps(rr), SOFT_RR);
        let vg = "0040-0050 r-xp 00000000 00:00 0 /usr/lib/x86_64-linux-gnu/valgrind/vgpreload_core.so\n";
        assert_eq!(soft_from_maps(vg), SOFT_VALGRIND);
        let asan = "7f00-7f01 r-xp 00000000 00:00 0 /usr/lib/gcc/libasan.so.8\n";
        assert_eq!(soft_from_maps(asan), SOFT_SANITIZER);
        // 匿名映射与 [vdso] 不该误报
        let plain = "0040-0050 r-xp 00000000 00:00 0 /usr/bin/app\n7f00-7f01 r-xp 00000000 00:00 0 [vdso]\n";
        assert_eq!(soft_from_maps(plain), 0);
    }

    #[test]
    fn parent_comm_soft_signal() {
        assert_eq!(soft_from_parent_comm("gdb\n"), SOFT_DEBUGGER_PARENT);
        assert_eq!(soft_from_parent_comm("lldb"), SOFT_DEBUGGER_PARENT);
        assert_eq!(soft_from_parent_comm("bash\n"), 0);
        // 名字里含 gdb 但不是 gdb（例如 gdbus）不许误判
        assert_eq!(soft_from_parent_comm("gdbus\n"), 0);
    }

    #[test]
    fn analysis_env_soft_signal() {
        assert_eq!(soft_from_env_names(["PATH", "AEGIS_BC"]), SOFT_ANALYSIS_ENV);
        assert_eq!(soft_from_env_names(["PATH", "HOME"]), 0);
        assert_eq!(soft_from_env_names(Vec::<String>::new()), 0);
    }
}
