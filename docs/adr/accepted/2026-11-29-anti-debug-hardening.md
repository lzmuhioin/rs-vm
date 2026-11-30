# 决策记录: 反调试加固——运行时动态检测接入 + 静态注入修复

Status: accepted — M1–M7 全部落地：Linux 运行时探测（`src/antidebug.rs`）、宏侧 emit 期注入
（`compiler/inject.rs`）、执行期区域抽查（`execute_with_native_table_verified`）、
宏路径 fail-closed 终止（`aegis_vm::fatal` → `abort`）、`diag` 反汇编失步修复、
时序软信号接线（paranoid 档 `TIMING_CHECK` 成对发射）、同二进制/跨构建两套性能测法，
macro 0.2.52 → **0.2.56**。未做与偏差见「后果」。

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
4. **时序检查本身不成立**：`src/state.rs:290` 的 `init_timing()` 全仓无人调用；
   时间源是 `SystemTime`（`src/state.rs:293`、`:316`）而不是 `Instant` —— NTP 校时
   向前跳 >100ms 就会误判；阈值 `MAX_DELTA_NS = 100_000_000`（`special.rs:92`）是墙钟。
5. **`HASH_CHECK` 按原设计不可能被合法发射**：`handle_hash_check`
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

## 决策

三层，按「先能量化、再动字节码」排序。

### L0 基线（先量再改）

`benches/call_overhead.rs` 的每次 `execute()` 固定成本约 47 ns（README 数字）。
基线①实测（Debian 13，`rustc -O`，2000 次均值，两轮）：

| 读法 | 单次耗时 | 相对 47 ns |
|---|---|---|
| `fs::read_to_string("/proc/self/status")`（1564 B） | **8.9 µs** | ×189 |
| `File::open` + `read` 1 KiB | **6.4 µs** | ×136 |

结论：**检测不能放在每次调用上**，L1 的「首次 + 周期」采样策略是硬约束，不是优化。

### L1 运行时动态检测（`src/antidebug.rs`）

探测项按「无副作用优先」排序：

| 优先级 | 探测 | 手段 | 副作用 |
|---|---|---|---|
| P0 | 是否被 trace | `/proc/self/status` 的 `TracerPid != 0` | 无 |
| P1 | 是否处于 tracing stop | 同一文件的 `State:` 含 `t` | 无 |
| P2 | 已知分析器特征 | `/proc/self/maps` 含 `rr` / `valgrind` / `libasan`；环境变量名含 `AEGIS_*`；父进程 comm ∈ {gdb,lldb,rr,strace} | 无（**只记软信号，不单独判死**） |
| P3 | 时序抖动 | `Instant` 单调钟，固定 workload 三次采样取中位数 | 无（**只作软信号**：超阈值记录并把复检间隔收紧到 64，永不判死） |
| — | `SIGTRAP` 自陷陷阱（`int3` + `si_code == SI_KERNEL`） | 需 `libc` 或 inline asm | 有（信号处理器竞态），**不做** |

**采样策略**（关键：不能每调用一次）：

- 进程内首次受保护调用 → 做完整探测，结果进 `OnceLock`；
- 每 N 次调用复检一次（N 由 build seed 派生到 `[1024, 4096)`，读源码预测不出来）；
  命中软信号时降到 64；
- 长时间单次执行：三条 dispatch 循环里复用 `instruction_count`，每 65536 条指令复检
  （`guard_periodic`，成本一次位与）。

**平台门**：`cfg(target_os = "linux")` + `feature = "antidebug"`（默认开，隐含 `std`）。
其余平台（含 wasm32）编译期消空；`no_std` 路径不引入任何新符号（红线，已用 wasm 产物
零 `antidebug` 符号验证）。**零新依赖**：P0/P1/P2 走 `std::fs` + `std::env`，不引 `libc`。

**IO 失败一律 `Unknown`，不判 `Bad`**：容器没挂 `/proc`、seccomp 拦 path、权限不足，
都会走到这里。把「读不到」当「被调试」等于随机杀生产进程。

### L2 静态注入修复（宏，emit 期）

- 注入点：`Compiler` 的语句边界（`compile_block` / `compile_block_stmt` 循环开头）与
  函数序言，与既有 `emit_op` 共用栈深记账（`compiler/stackcheck.rs:251` 已把
  `NOP/NOP_N/OPAQUE_*` 记为 0 深度）。
- 分档（`compiler/inject.rs`）：

  | 档位 | 序言 | 语句边界概率 | 死分支 |
  |---|---|---|---|
  | debug | 无 | 0 | 无（保持可读） |
  | standard | 1× `OPAQUE_TRUE`+`DROP` | 3% | 无 |
  | paranoid | 1× 真分支 | 12% | 有（`HALT_ERR 7`） |

  paranoid 的序言是 1 条而不是 2 条：同 key ABBA 实测 2 条真分支把 5 指令 noop 的
  每次调用从 177 ns 抬到 257 ns（+45%），1 条是 ~229 ns（+29%）。序言的职责只是
  「保证每个函数至少有一个语义陷阱」（微函数没有非块尾语句，没有第二个注入点）。

- **`OPAQUE_TRUE` 升级成真分支**：它本身只是 `instruction_count×(instruction_count+1)%2`
  算完压栈再 `DROP`（`special.rs:20`），分析者一眼看出「无分支、纯噪音」。
  paranoid 档的实际形态：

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
- **`HASH_CHECK` → 区域抽查**（字节码格式不动）：
  - 宏把编译期算好的 `StaticIntegrity`（paranoid 档已有）额外传给执行器，dispatch 循环
    按 `instruction_count` 抽查一个 region 的 FNV：
    `execute_with_native_table_verified(code, input, table, integrity)`；表按值传
    （`StaticIntegrity` 是 `Copy`），`None` 时热路径只多一次位与门。
  - 周期与轮转：`SAMPLE_EVERY = 1024` 条指令一次，区域按 `tick % regions.len()` 轮转，
    「改一块」最坏在 `regions.len() × 1024` 条指令内被发现（2 KB 函数 ≈ 30 区域 ≈ 3 万条）；
    每次都顺带核对「表尾 == 字节码尾」，否则在尾部追加字节永远抽不到。
  - 周期不按 seed 派生：派生要在每次调用里重建 build seed（≈100 ns/次），微函数直接翻倍，
    而周期本身藏不住；值钱的是「改哪块不可预测」，由轮转解决。

### L3 失败策略

`VmError::DebuggerDetected`（**码值 21**）。两条路径分开：

- **API 路径**（用户自己调 `execute*`）：返回 `Err(DebuggerDetected)`，不 abort —— 调用方
  可以选择上报/退出，可测试。
- **宏路径**（`#[vm_protect]` 生成的函数没有 `Result`）：显式 `aegis_vm::fatal(code)` ——
  `std` 下 `std::process::abort()`，`no_std` 下不返回的死循环（`core::hint::spin_loop`）。
  **不用 `panic!`**：下游 crate 可以 `catch_unwind`，也可以把 panic 策略设成 unwind，
  一旦被吞掉，反调试就退化成可选的装饰。生成代码里解密失败走 `fatal("E02")`、
  执行/完整性/反调试错误走 `fatal("E04")`。

**逃生阀**：只有 `debug_assertions` 构建认 `AEGIS_NO_ANTIDEBUG=1`；release 构建不认
（否则一行环境变量即可关掉全部反调试，等于没做）。`diag` 的 `AEGIS_BC/AEGIS_TRACEALL`
本来就只在 debug 构建存在，口径一致。

## 备选方案

- **A. 只做 `ptrace(PTRACE_TRACEME)` 自陷**：落选。TRACEME 会把进程挂到父进程下并产生
  `SIGTRAP`，父进程不是调试器时行为依赖平台；容器默认 seccomp 里 `ptrace` 常被拒，
  返回 `EPERM` 与「已被调试」不可区分，误判率高。且需要 `libc`。
- **B. 硬件断点寄存器（DR0–DR7）检测**：落选。Linux 无特权进程读不到自己的 DR，
  `ptrace` 自读需要先被 attach —— 循环依赖。做不了。
- **C. 一次性探测（只在进程首次调用检测）**：落选作为唯一策略。attach 在首次调用之后
  就完全失效；改为「首次 + 周期复检」。
- **D. 后置 pass + 偏移重映射（保留 `anti_analysis` 模块结构）**：落选。需要按 opcode
  宽度表双向遍历、与 MBA/substitution 的执行顺序耦合；而 emit 期注入零成本
  （见「停用的真实原因」）。模块 `anti_analysis.rs` 保留作为参考，不再接线。
- **E. 每次受保护调用都探测**：落选。5–20 µs × 每调用，相对 47 ns 固定成本是 100 倍
  退化，直接毁掉本仓的性能取舍。
- **F. 检测到就静默算错值（silent corruption）**：落选。与本仓
  `2026-11-29-silent-error-fail-closed.md` 决议正相反；误报会变成极难复现的数据错误。
- **G. 改 `HASH_CHECK` 操作数为 `(u8 index, u64 hash)` 做区域抽查**：落选。改字节码格式
  等于改 opcode 契约，代价远大于「宏多传一个表」（最终采用的方案）。

## 后果

### 落地清单（M1–M5）

- **M1/M2** `src/antidebug.rs`：`probe()` / `classify()`（`TracerPid` + `State:t` 双证据）、
  `parse_tracer_pid()` / `is_tracing_stop()`；解析器 8 组固定文本单测 + IO 失败 → `Unknown`。
  接线 `guard()` 到三条执行循环入口。
- **M3** 周期复检与软信号：`guard_periodic()` 每 65536 条指令；`soft_signals()`
  （rr/valgrind/sanitizer 映射、父进程 comm、`AEGIS_*` 环境名）只记录并把调用级复检
  间隔从 `[1024,4096)` 收紧到 64；`guard()` 的间隔改为 build seed 派生。
- **M4** emit 期注入（`vendor/aegis_vm_macro/src/compiler/inject.rs`），macro 0.2.53：
  `InjectLevel::{None,Standard,Paranoid}`，序言 + 语句边界注入，随机源 =
  `build seed ^ FNV-1a(函数名)`（同构建可复现，跨构建不可统计）。
- **M5** 执行期区域抽查，macro 0.2.54：`src/integrity.rs::sample` / `sample_periodic`、
  `VmState.integrity`、`execute_with_native_table_verified`；SMC 的
  `with_code_and_state` 一并携带抽样表，避免换 code 后静默关掉。
- **M6** fail-closed 终止 + 观测工具修正，macro 0.2.55：
  - `aegis_vm::fatal(code)`（`std` → `std::process::abort()`，`no_std` → 死循环），
    宏把 `.expect("E02"/"E04")` 换成 `match { Err(_) => fatal(..) }`；
  - `src/diag.rs` 的 `decode_instructions` 在 `NOP_N` 之后跳过 `count` 个填充字节
    （此前会把填充字节解成「看起来完全合理的假指令」），`disassemble` 改为打印其输出。
- **M7** 时序软信号 + 两套性能测法，macro 0.2.56：
  - paranoid 档序言与返回前各发一条 `TIMING_CHECK`（`compiler/inject.rs::inject_epilogue`，
    早退分支在 `expr.rs` 的 `HALT` 前、收尾分支在 `finalize` 补 `HALT` 前）。handler 改为
    **只记软信号**（`antidebug::note_timing_anomaly`），永不 `Err`；
  - 执行循环里两条逐指令检查合并成一个门（`count & (SAMPLE_EVERY-1) == 0`，
    内层再判 `INSTR_PERIOD`；`INSTR_PERIOD % SAMPLE_EVERY == 0` 由常量断言钉住），
    `sample_periodic` 改成收字段而不是 `&VmState`（热循环里取整份 state 的引用会把
    所有字段逼回内存）；
  - 性能测法两套：`benches/sampling_overhead.rs`（同一二进制内关/开对照）与
    `examples/wallclock.rs`（跨构建端到端墙钟，带噪声底说明）。

### 验收结果（全部实测）

| 项 | 证据 |
|---|---|
| 解析器单测 | `cargo test --lib antidebug`：8 组文本（被 trace / 无字段 / 空字段 / CRLF）+ 软信号纯函数，全绿 |
| 端到端红→绿 | `tests/anti_debug.rs`：父进程 `asm!` 发 `ptrace(PTRACE_ATTACH)`（零 `libc`），子进程必须拿到 `Err(DebuggerDetected)`；`AEGIS_NO_ANTIDEBUG=1` 反向对照时子进程断言必红 |
| 零误报 | 无 tracer 下重复 20 次 20/20；`dbg.sh seeds tests/anti_debug 8` → 8/8 |
| 多 seed（注入形状） | `if_conditions` / `loops` / `encrypted_execution` 各 3 seed → 9/9 |
| 区域抽查 | `tests/integrity_sampling.rs` 4 条：干净长跑不误报、执行期篡改被抓、短于周期不采样（已知窗口）、真实 paranoid 长循环 8 万条指令；3 seed 通过 |
| 死块从未执行 | `AEGIS_TRACEALL` 跑 `paranoid_arithmetic`：`HALT_ERR` 执行 0 次 |
| 宏路径 fail-closed | `tests/fatal_abort.rs`：子进程跑 `fatal()` → `SIGABRT(6)`；跑一个必然触发 `MaxInstructionsExceeded` 的 `#[vm_protect]` 函数 → 同样 `SIGABRT(6)`（panic 会是 exit 101，两者不会混淆） |
| 反汇编不再失步 | `src/diag.rs` 单测 `nop_n_padding_is_skipped`；`AEGIS_BC=1` 跑 `paranoid_arithmetic` 输出 `NOP_N #4 ; 填充 4 字节`，不再出现假的 `HASH_CHECK`/`TIMING_CHECK` |
| 时序软信号 | `src/handlers/special.rs` 单测：伪造 150 ms 间隔 → `Ok(())` 且 `antidebug::timing_anomaly_seen()` 为真；`AEGIS_TRACEALL` 里 paranoid 每次调用恰好 2 条 `TIMING_CHECK`，standard 0 条（宏单测 `timing_check_only_in_paranoid_prologue_and_epilogue`） |
| 区域抽查代价 | `cargo bench --bench sampling_overhead`：同一二进制关/开 A/B，两次独立运行 77.5 / 95.8 ns 每抽样点 = **0.076–0.094 ns/指令（+1.7–1.9%）** |
| wasm | `--no-default-features --features whitebox_lite` 通过，产物 `antidebug` 符号 0、`TracerPid` 字符串 0 |
| 门禁 | `./scripts/check.sh` 全绿；`validate_adr.py` / `check-docs.py` 通过 |

### 实测数字

- **执行指令数**（`AEGIS_TRACEALL`，`paranoid_arithmetic`）：**162 → 222 条（+37%）**。
- **`call_overhead`**（5 指令 noop，每次调用，同 `ANTICHEAT_BUILD_KEY` 的 A/B 取最小）：
  standard 159 → 181 ns（+14%），paranoid 177 → 229 ns（+29%，序言 1 条真分支 = 7 条指令）。
- **`vm_workloads`**（注入）：arith 140→135、bitmix 147→156、sum 32→24、branchy 169→167、
  arrloop 111→95 ns/iter —— 全部落在 build 熵池波动（±25%）内，没有系统性退化。
- **区域抽查（同二进制对照，可信）**：`benches/sampling_overhead.rs` 在同一进程里把
  `VmState.integrity` 关/开（A/B 唯一差别就是这个字段），11 轮 ABBA 取最小：
  30 万条指令的线性程序，两次独立运行 —— A 1 339 581 / 1 456 639 ns、B 1 362 202 /
  1 484 611 ns → **+1.7% / +1.9%**，折合 **77.5–95.8 ns 每抽样点 = 0.076–0.094 ns/指令**。
  这个法子绕开了跨构建噪声，是本期唯一能报具体数字的对照。
- **端到端墙钟（跨构建，只能给区间）**：`examples/wallclock.rs`（while 循环 200 次，
  每档 2000 次调用，5 轮取最小，`taskset` 绑核）。加固前 `02037c7` 的两个独立构建：
  standard **25.1–28.2 µs**；加固后 `HEAD` 的两个独立构建：**36.3–44.8 µs**。
  **但这个差值不能归因给加固**：同一份源码重建两次就是不同的 opcode 置换与字节码布局，
  `vm_workloads` 两棵树的对照是 arith −6.3%、bitmix +6.2%、sum +26%、branchy +4.9%、
  arrloop −21.7%（有正有负、幅度 ±25%），说明噪声底就在 ±25% 这个量级。
  同机对照的结论只能是：**本仓的跨构建墙钟测不出 25% 以下的影响**。
- **可信口径**：指令数（确定性）与同一二进制内的 A/B。指令数：standard 5220 → 4823
  （−7.6%）、paranoid 15 236 → 15 666（+2.8%，其中大部分是 paranoid 档探针在循环里逐轮执行）。
- **一次被推翻的猜测**：曾怀疑「逐指令检查」是主因，于是单独测了「摘掉门的构建」——
  与带门构建同为 ~33–39 µs，说明热路径上的门不是主因；仍按工程直觉把它合并成一个门
  并去掉 `&VmState`（见 M7），但**不再声称它省了 X%**（数据不支持）。
  另一个被排除的猜测是 `VmState` 从 256 → 280 字节：在**加固前**的树上人为加 24 字节
  填充后墙钟不变（26.1–26.9 µs），所以不是结构体大小的问题。
- **口径警告**：`ANTICHEAT_BUILD_KEY` 只固定 seed，熵池仍取 `/dev/urandom`；
  微函数（<10 条指令）上的百分比差异有一半来自跨构建噪声。真正的门槛是
  「注入指令数 × 单指令成本」，所以上面给了绝对数字。

### 已知窗口与未做

- **短执行不抽样**：单次调用不足 1024 条指令时区域抽查一次都不会发生，只能靠入口全量
  校验；最坏暴露窗口是 `regions.len() × 1024` 条指令。这条已写成用例
  `short_execution_below_period_is_not_sampled` 钉住「周期没被偷偷改小」。
- **时序只是软信号**：`TIMING_CHECK` 超阈值不判死；它要真判死需要一个「同机参照系」，
  现在的实现没有（同一个进程里标定出来的预算，跟着调试器一起变慢）。
- **端到端墙钟的分辨率**：本仓跨构建噪声底 ±25%（见「实测数字」），要测更小的效应
  得先做到「同一二进制、同一份字节码、只切一处实现」——`benches/sampling_overhead.rs`
  就是这么做的，但它只能覆盖「同一进程内能开关的那部分」。
- **平台**：Linux only（其它平台编译期空实现）；Windows/macOS 未做。

### 事实更正（相对初稿）

- **`DebuggerDetected` 码值是 21 而不是初稿写的 9**：9 属历史码段，实际取 `VmError` 末尾
  的下一号（21）。

### 待决（已拍板）

1. 平台范围 = **Linux only**，非 Linux 编译期空实现（用户已按此实施，未争议）。
2. 失败策略 = **统一处置**：API 路径返回 `DebuggerDetected`，宏路径 fail-closed（panic）；
   两档区别只体现在注入密度，不体现在「是否拒绝执行」上。

## 风险

- **误杀生产**：容器里 `/proc/self/status` 可读但自己跑 gdb 会真被杀 —— 这是功能不是
  缺陷，但 README「保护范围」已写明，并提供 `debug_assertions` 下的逃生阀。
- **周期探测可被预测**：攻击者读代码即知「调用级每 N 次复检、指令级每 65536 条」，
  可在间隙 attach。N 由 build seed 派生只是抬高成本；兜底是区域抽查
  （最坏 `regions × 1024` 条指令），代价是热循环里的一次位与。
- **宏与运行时同轮升级**（AGENTS.md 不变量）：`HASH_CHECK` 语义不动、只加执行器参数，
  但宏要发射新注入与新调用 → macro 0.2.52 → 0.2.54，`BASE_OPCODES` 不动，
  回滚必须两端一起回。
- **明确放弃**：Windows/macOS（待决）、`int3` 自陷、内核级对抗、DR 寄存器检测（不可行）、
  attach 在首次探测之前的场景。
- **观测手段自身要能自证**：`diag` 的反汇编失步已修（`NOP_N` 填充不再被当成指令），
  但判据仍应优先用 `AEGIS_TRACEALL` 的**执行**轨迹——它记录的是真实执行，不受布局影响；
  两者冲突时以轨迹为准。
