//! 动态反调试端到端验收：真实 ptrace 附加必须被检出。
//!
//! 设计见 `docs/adr/accepted/2026-11-29-anti-debug-hardening.md`（验收标准 2）。
//! 不用 `libc`：syscall 用 `asm!` 直发，保证「零新依赖」。
//!
//! 两个用例一个文件：
//! - `child_payload_under_tracer`（`#[ignore]`）：只由父用例以子进程方式运行；
//! - `anti_debug_detected_under_tracer`：spawn → `PTRACE_ATTACH` → `PTRACE_CONT`，
//!   子进程必须因检测到 trace 而拒绝执行。
#![cfg(all(feature = "antidebug", target_os = "linux", target_arch = "x86_64"))]

use std::time::{Duration, Instant};

use aegis_vm::antidebug::{probe, Status};
use aegis_vm::build_config::opcodes::{exec, stack};
use aegis_vm::{execute, VmError};

const TRACE_WAIT: Duration = Duration::from_secs(10);

/// 子进程载荷：确认自己真的被 trace 之后，`execute` 必须返回 `DebuggerDetected`。
#[test]
#[ignore = "由 anti_debug_detected_under_tracer 以子进程方式运行"]
fn child_payload_under_tracer() {
    let deadline = Instant::now() + TRACE_WAIT;
    while probe() != Status::Traced {
        assert!(
            Instant::now() < deadline,
            "子进程 {TRACE_WAIT:?} 内未被 trace：父进程 attach 失败"
        );
        std::thread::sleep(Duration::from_millis(5));
    }

    let code = [stack::PUSH_IMM8, 7, exec::HALT];
    assert_eq!(
        execute(&code, &[]),
        Err(VmError::DebuggerDetected),
        "被 trace 时仍执行了字节码：动态反调试未生效"
    );

    // 长时执行的周期复检（dispatch 循环每 INSTR_PERIOD 条指令调一次）：
    // 未到周期不探测、到周期必须判死。这两条覆盖的是循环里那两行接线的真实行为。
    assert_eq!(
        aegis_vm::antidebug::guard_periodic(aegis_vm::antidebug::INSTR_PERIOD),
        Err(VmError::DebuggerDetected),
        "周期复检在被 trace 时没有判死"
    );
    assert_eq!(
        aegis_vm::antidebug::guard_periodic(aegis_vm::antidebug::INSTR_PERIOD - 1),
        Ok(()),
        "未到复检周期就探测（会白付 /proc 读的成本）"
    );
}

/// 父进程：附加到子进程，子进程必须拒绝执行（否则测试失败）。
#[test]
#[allow(clippy::zombie_processes)] // 子进程由下面的裸 wait4 收割；libstd 的 wait 会把 ptrace-stop 误读成退出
fn anti_debug_detected_under_tracer() {
    let exe = std::env::current_exe().expect("current_exe");
    let child = std::process::Command::new(exe)
        .args(["--exact", "child_payload_under_tracer", "--ignored", "--nocapture"])
        .spawn()
        .expect("spawn 子测试进程");

    let pid = child.id() as i32;
    let deadline = Instant::now() + TRACE_WAIT;
    let mut attached: Vec<i32> = Vec::new();
    let mut wstatus: i32 = 0;
    let mut exit: Option<i32> = None;

    // 必须**轮询**新出现的线程再逐个 attach：`PTRACE_ATTACH` 只作用于被指定的那个线程，
    // 而 libtest 的 payload 跑在 worker 线程上（实测 `--test-threads=1` 也不例外），
    // `/proc/self/status` 又是按**调用线程**解析的 —— 只 attach 主线程，payload 读到的
    // `TracerPid` 仍是 0。真实调试器（gdb/lldb）attach 的是全部线程，这里对齐它。
    //
    // 收割不用 `Child::try_wait/wait`：它们在看到 waitpid 报告 ptrace-stop 时会把它
    // 当成退出状态（WIFSTOPPED 不检查），于是「刚 attach 完就以为子进程退出了」。
    while Instant::now() < deadline {
        for tid in tids_of(pid) {
            if !attached.contains(&tid) && attach_one(tid) {
                attached.push(tid);
            }
        }
        // SAFETY: 见 syscall 的 SAFETY 注释；wstatus 是本地可写变量。
        let w = unsafe { sys_wait4(-1, &mut wstatus, WAIT_NOHANG) };
        if w > 0 {
            if wstatus & 0xff == 0x7f {
                // 还是 stop 事件：放行，继续等真正的退出
                // SAFETY: 同上，request 为常量。
                unsafe {
                    sys_ptrace(PTRACE_CONT, w as i32, 0, 0);
                }
            } else if w as i32 == pid {
                exit = Some((wstatus >> 8) & 0xff);
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }

    assert_eq!(
        exit,
        Some(0),
        "子进程未通过（已 attach {attached:?}，wstatus={wstatus:#x}）：被 trace 时没能拒绝执行"
    );
}

// ============================================================================
// 裸 syscall（零依赖）
// ============================================================================

const PTRACE_ATTACH: i64 = 16;
const PTRACE_CONT: i64 = 7;
const SYS_PTRACE: i64 = 101;
const SYS_WAIT4: i64 = 61;
const WAIT_NOHANG: usize = 1;

/// SAFETY: 调用方保证 `pid` 是自己刚 spawn 的子进程，参数均为内核约定的标量。
unsafe fn sys_ptrace(request: i64, pid: i32, addr: usize, data: usize) -> i64 {
    let ret: i64;
    // SAFETY: `syscall` 不访问栈（nostack），返回值为 i64；rcx/r11 由内核破坏。
    unsafe {
        core::arch::asm!(
            "syscall",
            inlateout("rax") SYS_PTRACE => ret,
            in("rdi") request,
            in("rsi") pid as i64,
            in("rdx") addr,
            in("r10") data,
            lateout("rcx") _,
            lateout("r11") _,
            options(nostack),
        );
    }
    ret
}

/// SAFETY: `status` 必须指向一个可写的 `i32`。
unsafe fn sys_wait4(pid: i32, status: *mut i32, options: usize) -> i64 {
    let ret: i64;
    // SAFETY: 同 `sys_ptrace`；`r10` 为 rusage（0 = 不返回）。
    unsafe {
        core::arch::asm!(
            "syscall",
            inlateout("rax") SYS_WAIT4 => ret,
            in("rdi") pid as i64,
            in("rsi") status,
            in("rdx") options,
            in("r10") 0usize,
            lateout("rcx") _,
            lateout("r11") _,
            options(nostack),
        );
    }
    ret
}

/// attach 单个线程并放行。返回是否成功（线程可能已经退出，此时返回 `false`）。
fn attach_one(tid: i32) -> bool {
    let mut wstatus: i32 = 0;
    // SAFETY: 见两个 syscall 的 SAFETY 注释；wstatus 是本地可写变量。
    unsafe {
        if sys_ptrace(PTRACE_ATTACH, tid, 0, 0) != 0 {
            return false;
        }
        if sys_wait4(tid, &mut wstatus, 0) != tid as i64 || (wstatus & 0xff) != 0x7f {
            return false;
        }
        sys_ptrace(PTRACE_CONT, tid, 0, 0) == 0
    }
}

fn tids_of(pid: i32) -> Vec<i32> {
    let mut out = Vec::new();
    if let Ok(entry) = std::fs::read_dir(format!("/proc/{pid}/task")) {
        for e in entry.flatten() {
            if let Some(tid) = e.file_name().to_str().and_then(|s| s.parse::<i32>().ok()) {
                out.push(tid);
            }
        }
    }
    out.sort_unstable();
    out
}
