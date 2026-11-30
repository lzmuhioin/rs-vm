# 决策记录: 反调试加固——运行时动态检测接入 + 静态注入修复

Status: draft —— 开题，M1/M2/M3/M4 均已落地：
- M1/M2：`src/antidebug.rs`（`TracerPid` + `State:t` 探测、种子派生复检间隔、软信号）
  与 `tests/anti_debug.rs`（真实 `PTRACE_ATTACH` 端到端，20 次重复 20/20）。
- M3：`guard_periodic` 接进三条 dispatch 循环（每 65536 条指令复检）。
- M4：`vendor/aegis_vm_macro/src/compiler/inject.rs`（emit 期注入），macro 0.2.52 → **0.2.54**。
- M5：区域抽查（方案 X）—— `src/integrity.rs::sample` + `sample_periodic`，宏在 paranoid 档
  生成 `execute_with_native_table_verified(...)`；`tests/integrity_sampling.rs` 4 条用例
  （干净长跑不误报、执行期篡改被抓、短执行窗口、真实 paranoid 长循环 8 万条指令）。
未做：M0 基线② 的墙钟 ABBA 对照（指令数已测：`paranoid_arithmetic` 执行 **162 → 222 条**
= +37%，见「验收标准 4」）。

## 问题

### 现状侦察（v0.2.53，逐条对代码验证过）

1. **唯一叫 anti-debug 的东西是死的**：`special::TIMING_CHECK`（`src/handlers/special.rs:76`）
   有 handler、有分发表槽位（`src/handlers/dispatch.rs:591`）、有错误码
   （`VmError::TimingAnomaly = 8`），但宏**从不发射**它
   （`vendor/aegis_vm_macro/src/lib.rs:215-216` 把 `anti_analysis` 整模块停用）。
   实测：`AEGIS_TRACEALL=1` 跑 `paranoid_arithmetic`，162 条已执行指令中
   `0x45` / `0x44` 各 0 条，只有 `NOP(9) / NOP_N(3) / OPAQUE_TRUE(3)`。
2. **没有任何 OS 级调试器检测**：全仓 `ptrace / TracerPid / IsDebuggerPresent /
   NtQueryInformationProcess / /proc/self / SIGTRAP / LD_PRELOAD` 零匹配。
   gdb/lldb attach 上去，程序没有任何反应。
3. **`CHECK_DEBUGGER` 只是一个空槽位**：`build.rs:1127` 生成随机化的 native id，
   但 `src/` 里没有任何实现注册它，只有 `tests/native_functions.rs:199` 塞了个 `|_| 0` 桩。
   注释暗示「下游自己实现」，实际没有任何文档说明怎么实现、返回什么。
4. **时序检查本身不成立**：`src/state.rs:290` 的 `init_timing()` 全仓无人调用；
   时间源是 `SystemTime`（`src/state.rs:293`、`:316`）而不是 `Instant` —— NTP 校时
   向前跳 >100ms 就会误判；阈值 `MAX_DELTA_NS = 100_000_000`（`special.rs:92`）是墙钟，
   线程被抢占、首次 page fault 都可能直接踩线。
5. **`HASH_CHECK` 按现设计不可能被合法发射**：`handle_hash_check`
   （`src/handlers/special.rs:52`）把**整段 `state.code`（含自己那 4 字节操作数）**哈希后
   与操作数比较 —— 自指，不存在不动点。所以它不是「忘了接线」，是**设计不可实现**。
6. **`BytecodeFlags::HasTimingChecks / HasIntegrity` 只置位不消费**
   （`src/bytecode.rs:79`、`:259`），读的人以为有保护，实际没有任何分支依赖它们。

### 停用的真实原因（比 README 写的更精确）

README 记的是「`anti_analysis` 因跳转偏移重算而停用」，措辞让人以为需要写一个复杂的
偏移重映射 pass。实际原因在 `vendor/aegis_vm_macro/src/compiler/mod.rs:670`：
`apply_fixups()` 在 `finalize()` 里**一次性把相对偏移写死**成 i16
（`offset = target - (fixup_pos + 2)`）。`anti_analysis` 是 `finalize` **之后**的 post-pass，
往中间插字节，已写死的偏移立刻失效。

**这意味着修复成本很低**：把注入搬进 emit 期（`emit_op` 期间），label 位置与 fixup 位置
都用最终坐标，`apply_fixups` 在最后统一算，**天然正确**——这正是本仓做指令替换时用过的
同一招（`vendor/aegis_vm_macro/src/lib.rs:214` 注释：substitution 挪进 compiler.rs 后
偏移就对了）。不需要写偏移重映射。

### 威胁模型

- **防**：动态附加（gdb/lldb/rr/strace attach）、软件断点（`0xCC` 改写 `.text`）、单步、
  解密后字节码内存 dump、运行时 patch 字节码、`LD_PRELOAD` hook 时序/IO。
- **不防**：内核级 rootkit、hypervisor、物理抓取、**持有源码者重编译**（有源码就没有
  编译期秘密可言，任何反调试只是抬高成本）。
- **口径**：本仓定位是「抬高逆向成本」，不承诺商用强度。

## 提案

三层，按「先能量化、再动字节码」排序。

### L0 基线（先量再改）

`benches/call_overhead.rs` 现有每次 `execute()` 固定成本 47 ns（README 数字）。
基线①已实测（本机 Debian 13，`rustc -O`，2000 次均值，两轮）：

| 读法 | 单次耗时 | 相对 47 ns |
|---|---|---|
| `fs::read_to_string("/proc/self/status")`（1564 B） | **8.9 µs** | ×189 |
| `File::open` + `read` 1 KiB | **6.4 µs** | ×136 |

结论：**检测绝对不能放在每次调用上**，L1 的「首次 + 周期」采样策略是硬约束，不是优化。
基线②（paranoid 注入后 VM 指令数增幅）在 M0 补。

### L1 运行时动态检测（新模块 `src/antidebug.rs`）

探测项按「无副作用优先」排序：

| 优先级 | 探测 | 手段 | 副作用 |
|---|---|---|---|
| P0 | 是否被 trace | `/proc/self/status` 的 `TracerPid != 0` | 无 |
| P1 | 是否处于 tracing stop | 同一文件的 `State:` 含 `t` | 无 |
| P2 | 已知分析器特征 | `/proc/self/maps` 含 `rr` / `valgrind` / `libasan`；环境变量含 `AEGIS_*`；父进程 comm ∈ {gdb,lldb,rr,strace} | 无（**只记软信号，不单独判死**） |
| P3 | 时序抖动 | `Instant` 单调钟，固定 workload 三次采样取中位数 | 无 |
| — | `SIGTRAP` 自陷陷阱（`int3` + `si_code == SI_KERNEL`） | 需 `libc` 或 inline asm | 有（信号处理器竞态） |

**P3 与 `int3` 不进首版**：`int3` 需要 arch 分支 + unsafe + 信号处理器，收益（P0 已能覆盖
同一批攻击者）不抵成本，列为后续可选。首版 = P0 + P1 + P2（软信号）+ P3。

**采样策略**（关键：不能每调用一次）：

- 进程内首次受保护调用 → 做完整探测，结果进 `OnceLock`；
- 每 N 次调用复检一次（N 由 build seed 派生，读代码预测不出来），N 默认 1024；
- 长时间单次执行：dispatch 循环里复用已有的 `instruction_count`，
  每 65536 条指令复检（`instruction_count & 0xFFFF == 0` 基本零成本）。

**平台门**：`cfg(all(feature = "std", target_os = "linux"))`。其余平台（含 wasm32）
返回 `Status::Unavailable`，分支编译期消空；`no_std` 路径不引入任何新符号（红线）。
**零新依赖**：P0/P1/P2 全部走 `std::fs` + `std::env`；`deny` 掉 `libc`。

**IO 失败一律 `Unknown`，不判 `Bad`**：容器没挂 `/proc`、seccomp 拦 path、权限不足，
都会走到这里。把「读不到」当「被调试」等于随机杀生产进程。

### L2 静态注入修复（宏，emit 期）

- 注入点：`Compiler` 的语句边界（`compile_block` / `compile_stmt` 收尾处），
  调 `emit_antidebug_probe(density)`，与既有 `emit_op` 共用栈深记账
  （`compiler/stackcheck.rs:251` 已把 `NOP/NOP_N/OPAQUE_*` 记为 0 深度）。
- 内容分档：

  | 档位 | 序言 | 语句边界概率 | 死分支 |
  |---|---|---|---|
  | debug | 无 | 0 | 无（保持可读，现状不变） |
  | standard | 1× `OPAQUE_TRUE`+`DROP` | 3% | 无 |
  | paranoid | 1× 真分支 | 12% | 有（`HALT_ERR 7`） |

  paranoid 的序言从草案的 2 条降到 1 条：同 key ABBA 实测 2 条真分支把 5 指令 noop 的
  每次调用从 177 ns 抬到 257 ns（+45%），1 条是 ~229 ns（+29%）。序言的职责只是
  「保证每个函数至少有一个语义陷阱」（微函数没有非块尾语句，没有第二个注入点），
  密集度交给语句边界概率。

- **`OPAQUE_TRUE` 升级成真分支**：现在它只是 `instruction_count×(instruction_count+1)%2`
  算完压栈再 `DROP`（`special.rs:20`），分析者一眼看出「无分支、纯噪音」。
  paranoid 档改成**真分支 + 死块**（已实现形态，与最初草案不同）：

  ```text
  OPAQUE_TRUE            ; 恒 1（由 instruction_count 算，不是字面量）
  OPAQUE_FALSE           ; 恒 0
  CMP                    ; 恒不相等 → ZF = 0；CMP 不消耗操作数（弹回再压回）
  JZ   dead              ; 恒不跳
  DROP
  DROP
  JMP  after
  dead: DROP; DROP; HALT_ERR 7   ; 只有「把两个谓词改成相等」的人才踩得到
  after:
  ```

  两个必须踩过才知道的约束：
  - **`JZ` 读的是标志位，不吃栈顶**（`handle_jz` 只 `read_i16`），所以谓词值必须先用
    `CMP` 变成标志位，否则分支与谓词无关；
  - 死块里也要 `DROP` 两次：否则 `mark_label(after)` 会拿死块的 +2 深度去和活路径比，
    编译期栈断言直接报假失衡（第一版就是这么红的）。
- **`HASH_CHECK` 改成「区域抽查」而不是全量自指**：
  - 方案 X（**已落地**）：字节码格式不动，宏把编译期算好的 `StaticIntegrity`（paranoid 档已有）
    额外传给执行器，dispatch 循环按 `instruction_count` 抽查一个 region 的 FNV。
    形如 `execute_with_native_table_verified(code, input, table, integrity)`：表按值传
    （`StaticIntegrity` 是 `Copy`），`None` 时热路径只付一次「不分派的空调用」。

    周期与轮转：`SAMPLE_EVERY = 1024` 条指令一次，区域按 `tick % regions.len()` 轮转，
    所以「改一块」最坏在 `regions.len() × 1024` 条指令内被发现（2 KB 函数 ≈ 30 区域 ≈ 3 万条）。
    每次都顺带核对「表尾 == 字节码尾」，否则在尾部追加字节就永远抽不到。
    为什么周期不按 seed 派生：派生要在每次调用里重建 build seed（≈100 ns/次），微函数直接翻倍，
    而周期本身藏不住（改大改小对攻击者收益一样）；真正值钱的是「改哪块不可预测」，那个由轮转解决。
  - 方案 Y（落选）：改 `HASH_CHECK` 语义为「哈希 region_index 指定的区段」，
    操作数从 `u32` 改成 `(u8 index, u64 hash)` —— 改字节码格式 = 改 opcode 契约，
    代价远大于方案 X。
- **必须同时修 `src/diag.rs` 的反汇编失步**：`NOP_N` 之后没有跳过 `count` 个填充字节，
  静态注入一落地，`AEGIS_BC=1` 输出的「指令名」就是错的（本次侦察已被误导：
  它把填充区里的字节 0x44 打印成 `HASH_CHECK`，而 trace 证明它从未执行）。
  观测手段不可信的验收是假验收。

### L3 失败策略

新增 `VmError::DebuggerDetected`（码值 9）。两条路径分开：

- **API 路径**（用户自己调 `execute*`）：返回 `Err(DebuggerDetected)`，不 abort —— 调用方
  可以选择上报/退出，可测试。
- **宏路径**（`#[vm_protect]` 生成的函数没有 `Result`）：显式
  `std::process::abort()`，**不依赖 `panic = "abort"`** —— 该 profile 只在根 crate 生效，
  下游 crate 不继承，靠 panic 兜底等于没有兜底。

**逃生阀**：只有 `debug_assertions` 构建认 `AEGIS_NO_ANTIDEBUG=1`；release 构建不认
（否则一行环境变量即可关掉全部反调试，等于没做）。`diag` 的 `AEGIS_BC/AEGIS_TRACEALL`
本来就只在 debug 构建存在，口径一致。

## 备选方案

- **A. 只做 `ptrace(PTRACE_TRACEME)` 自陷**：落选。TRACEME 会把进程挂到父进程下并产生
  `SIGTRAP`，父进程不是调试器时行为依赖平台；容器默认 seccomp 里 `ptrace` 常被拒，
  返回 `EPERM` 与「已被调试」不可区分，误判率高。且需要 `libc`。
- **B. 硬件断点寄存器（DR0–DR7）检测**：落选。Linux 无特权进程读不到自己的 DR，
  `ptrace` 自读需要先被 attach —— 循环依赖。做不了，不写进方案。
- **C. 一次性探测（只在进程首次调用检测）**：落选作为唯一策略。attach 在首次调用之后
  就完全失效；改为「首次 + 周期复检」（L1 采样策略）。
- **D. 后置 pass + 偏移重映射（保留 `anti_analysis` 模块结构）**：落选。需要按 opcode
  宽度表双向遍历、与 MBA/substitution 的执行顺序耦合；而 emit 期注入零成本
  （见「停用的真实原因」）。模块 `anti_analysis.rs` 保留作为参考，不再接线。
- **E. 每次受保护调用都探测**：落选。5–20 µs × 每调用，相对 47 ns 固定成本是 100 倍
  退化，直接毁掉本仓的性能取舍。
- **F. 检测到就静默算错值（silent corruption）**：落选。与本仓
  `2026-11-29-silent-error-fail-closed.md` 决议正相反；误报会变成极难复现的数据错误，
  违反「错误必须显式」。

## 验收标准

1. **解析器单测**：`parse_tracer_pid()` / `parse_state()` 对 8 组固定
   `/proc/self/status` 文本（含被 trace、无该字段、字段为空、CRLF）判定正确；
   IO 失败 → `Unknown`。
2. **端到端红→绿（先写红）**：`tests/anti_debug.rs` —— 父进程用
   `Command` 起同一测试二进制的 hidden 模式子进程，用 `asm!` 发 `ptrace(PTRACE_ATTACH)`
   （x86_64 syscall 101，**不引入 `libc` 依赖**），子进程随后调用 `execute`，
   必须拿到 `Err(VmError::DebuggerDetected)`。（宏路径的显式 `abort()` 属 M4：
   它要改 `#[vm_protect]` 生成代码，与 macro 版本同轮升级。）
   写红时该用例必须因「检测不存在」而失败，不许先改断言。已用
   `AEGIS_NO_ANTIDEBUG=1` 做反向对照：放行时子进程 assert 必红，证明用例不是空跑。

   **实施时踩到的两个坑（写测试前必须知道）**：
   - `PTRACE_ATTACH` 只作用于**被指定的那个线程**，而 `/proc/self/status` 也是按
     **调用线程**解析的。libtest 的 payload 跑在 worker 线程上（`--test-threads=1`
     也不例外），只 attach 主线程的话 payload 读到的 `TracerPid` 仍是 0。
     所以父进程要**轮询 `/proc/<pid>/task/`** 持续 attach 新出现的线程（gdb/lldb 的行为）。
   - `Child::try_wait()/wait()` 会把 waitpid 报告的 ptrace-stop 当成退出状态
     （不检查 `WIFSTOPPED`），表现为「刚 attach 完就以为子进程退出了」。收割必须自己发
     `wait4(-1, WNOHANG)`：`wstatus & 0xff == 0x7f` 就是 stop，`PTRACE_CONT` 放行即可。

3. **零误报**：无 tracer 时 1000 次受保护调用全部正常；`./scripts/dbg.sh seeds
   tests/anti_debug.rs 8` 通过率 8/8。
4. **性能**：`benches/call_overhead.rs` ABBA 对照，首次探测之外的每次调用新增开销
   ≤ 5 ns；paranoid 注入后 VM 指令数增幅有实测数字，且 `sum`/`arith` 基准退化 ≤ 10%。

   **实测（同 `ANTICHEAT_BUILD_KEY=abba2026` 的 A/B，各轮取最小）**：
   - 执行指令数（`AEGIS_TRACEALL`，`paranoid_arithmetic`）：**162 → 222 条（+37%）**，
     其中 6 条真分支死块从未执行（trace 里 `HALT_ERR` 执行次数 = 0）；
   - `call_overhead`（5 指令 noop，每次调用）：standard 159 → 181 ns（+14%），
     paranoid 177 → 229 ns（+29%，序言 1 条真分支 = 7 条指令）；
   - `vm_workloads`：arith 140→135、bitmix 147→156、sum 32→24、branchy 169→167、
     arrloop 111→95 ns/iter —— 全部落在 build 熵池波动（±25%）内，没有系统性退化。
   - **注意**：不同构建的熵池仍来自 `/dev/urandom`，`ANTICHEAT_BUILD_KEY` 只固定 seed；
     微函数（<10 条指令）上的百分比差异有一半来自这个噪声。真正的门槛是
     「注入指令数 × 单指令成本」，上面给了绝对数字。
   - **区域抽查的代价没测准**：热循环里多了「一次位与 + 一次可预测未命中」，同 key 交替跑
     `vm_workloads` 测得 arith +4.9%、branchy +7.4%，但**同源码重建两次的跨构建方差就有
     2–8%**（arith 133.8–140.0、branchy 184.7–200.4 ns/iter），所以这个差值落在噪声里，
     既不能证明有 5% 退化、也不能证明没有。要更细的分辨率得换成「同一二进制里单点开关」
     的测法（本仓暂无该开关）。
5. **平台**：`cargo build --target wasm32-unknown-unknown --no-default-features
   --features whitebox_lite` 通过，且产物里不含 `antidebug` 符号
   （`nm` 或 `strings` 检查）。
6. **门禁**：`./scripts/check.sh` 全绿；`python3 scripts/validate_adr.py docs/adr` 通过。

## 风险

- **误杀生产**：容器里 `/proc/self/status` 可读但自己跑 gdb 会真被杀 —— 这是功能不是
  缺陷，但必须在 README「保护范围」里写明，并提供 `debug_assertions` 下的逃生阀。
- **时序项误报**：CI 抖动、CPU 降频、cgroup 限流都会拉长采样；只在 paranoid 开，
  阈值取基线中位数 ×N（N 用 ABBA 标定），且单个样本异常不判死，要三次连续。
- **周期探测可被预测**：攻击者读代码即知「每 1024 次调用复检」，可在间隙 attach。
  N 由 build seed 派生只是抬高成本，不解决根本；真正的兜底是 L2 的 region 抽查
  （O(region) 每 65536 条指令），代价是热循环里的常数开销。
- **宏与运行时同轮升级**（AGENTS.md 不变量）：`HASH_CHECK` 语义不动、只加执行器参数，
  但宏要发射新注入 → macro 0.2.52 → 0.2.53，`BASE_OPCODES` 不动（末尾追加也不加），
  回滚必须两端一起回。
- **明确放弃**：Windows/macOS 平台支持（待决）、`int3` 自陷（收益/成本不划算）、
  内核级对抗、DR 寄存器检测（不可行）、attach 在首次探测之前的场景。
- **观测手段自身**：`diag` 反汇编失步必须先修，否则 L2 的验收数据不可信（本次侦察
  就被它误导过一次）。

## 计划

- **M0**：L0 两组基线数字（`/proc/self/status` 耗时、paranoid 指令数增幅）+ 修
  `src/diag.rs` 的 `NOP_N` 失步。验证：`AEGIS_BC=1` 的输出与 `AEGIS_TRACEALL=1`
  的已执行指令集合一致。
- **M1**：`src/antidebug.rs` + 解析器单测（验收 1）。验证：`cargo test antidebug` 全绿。
- **M2**：写 `tests/anti_debug.rs` 红用例（验收 2 的前半），再接线 `execute*` 首次探测，
  转绿。验证：红→绿，且无 tracer 用例全绿。
- **M3**：加 `VmError::DebuggerDetected` + 周期复检 + 软信号。验证：验收 3、4。
- **M4**：宏侧 emit 期注入 + `StaticIntegrity` 抽查传参（macro 0.2.53 同轮）。验证：
  验收 4、5、6，并在 README「保护范围」表里把 TIMING_CHECK/HASH_CHECK 两行改成实际状态。

## 待决

1. **平台范围**：Linux only（CI 是 ubuntu-latest，生产是 Debian 13）／加 macOS／加 Windows。
   影响：`cfg` 分支数量、`/proc` 不可用时的替代探测（macOS 是 `sysctl`+`task_info`，
   Windows 是 `NtQueryInformationProcess`），以及验收 5 之外要不要加跨平台 CI。
2. **失败策略**：分档（standard 只记软信号+周期性 abort，paranoid 首次即 abort）／
   一律 abort／一律只返回错误码。影响：误杀半径与可测试性。

**暂定（用户未拍板，M1/M2 按此实现，改动代价小）**：

1. 平台范围 = **Linux only**，非 Linux 编译期空实现；
2. 失败策略 = **统一处置**：API 路径返回 `DebuggerDetected`，宏路径显式 `abort()`（M4 落地）。
   两档区别只体现在 M4 的注入密度上，不体现在「是否拒绝执行」上。

