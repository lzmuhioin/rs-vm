//! `aegis_vm::fatal` 的验收：宏路径的 fail-closed 终止必须是**进程终止**，
//! 不是能被 `catch_unwind` 吞掉的 panic。
//!
//! 为什么要在子进程里测：`abort()` 会连测试进程一起干掉，所以父进程 spawn 同一个
//! 测试二进制、跑 `--exact fatal_payload --ignored`，只看子进程的退出方式。
//!
//! 判定依据是 `ExitStatus::signal() == SIGABRT(6)`：panic=unwind 的普通 panic 是
//! exit code 101，`std::process::abort()` 是被信号杀掉 —— 两者不会混淆。
use std::os::unix::process::ExitStatusExt;
use std::process::Command;

/// 子进程载荷：调用 `fatal` 后永远不返回。
#[test]
#[ignore = "由 fatal_aborts_the_process 在子进程里跑"]
fn fatal_payload() {
    aegis_vm::fatal("TEST_CODE");
}

/// 永远不会正常结束的受保护函数：用来触发**宏路径**的运行时错误（`MaxInstructionsExceeded`）。
#[aegis_vm::vm_protect(level = "standard")]
fn spin_forever() -> u64 {
    let mut i = 1;
    while i != 0 {
        i = i + 1;
    }
    i
}

/// 子进程载荷：受保护函数执行超限 → 宏生成的代码必须终止进程，而不是 panic。
#[test]
#[ignore = "由 macro_path_aborts_on_execution_error 在子进程里跑"]
fn execute_error_payload() {
    let _ = spin_forever();
    unreachable!("执行错误必须终止进程，不能正常返回");
}

#[test]
fn macro_path_aborts_on_execution_error() {
    let exe = std::env::current_exe().expect("取当前测试二进制路径");
    let out = Command::new(&exe)
        .args([
            "--exact",
            "execute_error_payload",
            "--ignored",
            "--test-threads=1",
        ])
        .output()
        .expect("spawn 子进程");

    let status = out.status;
    assert_eq!(
        status.signal(),
        Some(6),
        "宏路径遇到执行错误应当 abort，实际 status={status:?} / stdout={} / stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}
#[test]
fn fatal_aborts_the_process() {
    let exe = std::env::current_exe().expect("取当前测试二进制路径");
    let out = Command::new(&exe)
        .args(["--exact", "fatal_payload", "--ignored", "--test-threads=1"])
        .output()
        .expect("spawn 子进程");

    let status = out.status;
    assert_eq!(
        status.signal(),
        Some(6),
        "子进程应当被 SIGABRT(6) 终止，实际 status={status:?} / stdout={} / stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        status.code().is_none(),
        "被信号终止时不应有退出码（有 exit code 说明走的是 panic/unwind 路径）"
    );
}
