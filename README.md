# 🛡️ RustAegis（中文说明）

> **面向 Rust 的下一代虚拟化与代码混淆框架**

[![Crates.io](https://img.shields.io/crates/v/aegis_vm.svg)](https://crates.io/crates/aegis_vm)
[![Documentation](https://docs.rs/aegis_vm/badge.svg)](https://docs.rs/aegis_vm)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](https://opensource.org/licenses/MIT)

RustAegis 是研究性质的软件保护系统：把 Rust 代码编译成**自定义的多态 VM 字节码**，把执行从原生
CPU 搬到随机化的软件解释器里，用于保护关键逻辑不被逆向与篡改。

> **本仓库是 fork**：上游为 Onur Kundakçıoğlu 的 RustAegis，本仓最后一个上游提交是 `69191a4`
> （2026-04-16）；之后 **88 个提交**全部属于本 fork，集中在**安全加固、性能优化、正确性修复、
> 工程门禁、调试工具**五块。清单见 [与上游的差异](#-与上游的差异)，实测数字见 [性能对比](#-性能对比)。

## 🚀 核心特性

*   **虚拟化**：把 Rust AST 直接编译成自定义栈式 VM 指令集（98 条 opcode，其中 2 条是融合超指令）。
*   **原生函数调用**：`#[vm_protect]` 内部调用的外部函数自动封装执行，无需手工接线。
*   **类型支持**：字符串、Vec/数组、有符号/无符号整数、布尔，带类型跟踪。
*   **堆内存**：动态分配，作用域退出自动回收。
*   **变量遮蔽**：完整支持 Rust 式作用域与嵌套块。
*   **多态**：每次构建由 `.build_seed` 随机化 opcode 映射表。
*   **代码变换**：`standard` / `paranoid` 档的指令替换（`INC` → `PUSH 1; ADD` …）；MBA 混淆与
    常量加密**只在** `level = "paranoid"` 启用。
*   **编译期加密**：字节码用 per-build 密钥做 AES-256-GCM 加密，运行时才解密。
*   **白盒密码（WBC）**：AES 密钥派生走 Chow et al. (2002) 表方案，密钥只在编译期存在，运行时由
    生成表 + 64 KiB 熵池重建。它抬高密钥恢复成本，**但不等于密钥在内存中不可观测**。
*   **多态填充**：函数头尾的跳转安全垃圾/NOP 填充，构建水印隐写其中；粒度是函数，不是指令。
*   **完整性校验（fork 新增自动校验）**：每份产物在解密后校验一次全量哈希；Paranoid 档再加一层
    区域哈希（`StaticIntegrity`）。校验在解密缓存内完成，**每进程一次**，失败返回
    `VmError::IntegrityFailed`（错误码不含区域号）。
*   **寄存器操作数保护（fork 新增）**：寄存器操作数按 per-build 表编码，槽位再按函数名置换。
*   **WASM 支持**：浏览器与 Node.js 环境可用。

## 📦 安装

```toml
[dependencies]
aegis_vm = "0.2.53"
```

## 🛠️ 用法

给需要保护的函数加上 `#[vm_protect]` 即可。

```rust
use aegis_vm::vm_protect;

// 标准档：多态 + 加密
#[vm_protect]
fn check_password(input: u64) -> bool {
    input == 0xCAFEBABE
}

// 偏执档：重度 MBA + 混淆（适合密钥派生这类关键逻辑）
#[vm_protect(level = "paranoid")]
fn derive_key(seed: u64) -> u64 {
    (seed ^ 0x1234) + 0xABCD
}

// 字符串、数组与控制流
#[vm_protect(level = "standard")]
fn compute_checksum() -> u64 {
    let secret = "LICENSE-KEY";
    let weights = [1, 2, 3, 4, 5];

    if secret.is_empty() {
        return 0;
    }

    let mut sum: u64 = 0;
    for i in 0..weights.len() {
        sum += weights.get(i) * (i as u64 + 1);
    }

    sum + secret.len()
}

// 原生函数调用：自动封装
fn is_license_valid() -> bool { true }
fn log_event(code: u64) { println!("Event: {}", code); }

#[vm_protect]
fn check_authorization() -> bool {
    let valid: bool = is_license_valid();  // 需要显式标注类型
    if !valid {
        log_event(1);
        return false;
    }
    log_event(0);
    true
}
```

## ⚙️ 架构与 `.anticheat_build_seed`

分体架构：

1.  **编译器（`vendor/aegis_vm_macro`）**：编译期运行，生成加密字节码。
2.  **运行时（`aegis_vm`）**：在应用内执行字节码。

### 通过 `.anticheat_build_seed` 对齐两端

编译器与运行时必须用**同一套**加密密钥与 opcode 映射。构建期会在项目根目录生成
`.anticheat_build_seed`（**不入库**）来传递这一信息。

*   **本地开发**：自动生成。遇到 “Build ID mismatch” 时 `cargo clean` 重新生成即可。
*   **CI/CD**：seed 与构建环境绑定；想让每次部署都不同，就不要把 `.anticheat_build_seed` 入库。
*   **可复现构建**：设置 `ANTICHEAT_BUILD_KEY` 可固定 seed；但**熵池仍取 `/dev/urandom`**，
    所以产物不是逐字节可复现的（时间戳走 `SOURCE_DATE_EPOCH`；换机器重建请先 `cargo clean`）。

```bash
export ANTICHEAT_BUILD_KEY="my-secret-company-build-key"
cargo build --release
```

## 🔍 逆向视角：保护是怎么实现的

RustAegis 通过平坦化控制流、混淆数据流，显著拉高静态与动态分析成本。

### 间接线程调度

VM 不用传统 `switch-case` 分发，而是「查表 → 加载函数指针 → 间接调用」：

**传统 switch-case：**
```asm
cmp x8, #0x01      ; 比较 opcode
b.eq handler_push  ; 跳转处理函数
cmp x8, #0x02
b.eq handler_pop
...
```

**间接线程（RustAegis）：**
```asm
ldrb w8, [decode_table, opcode]    ; 先解码洗牌后的 opcode
ldr  x9, [handler_table, x8, lsl#3]; 载入处理函数指针
blr  x9                            ; 间接调用
```

效果：分发器从 ~10 KB 的 switch-case 模式缩到 ~800 字节；IDA/Ghidra 里看不到连续的
CMP/branch 特征；处理函数散落在二进制各处；opcode 映射藏在运行时查表里。

### 控制流平坦化

原本的 `if` / `else` / 循环被压进解释器循环内的数据驱动跳转。

**原生 CFG**：`if`、`else`、`return` 各有独立基本块，反编译器一读就懂。

![原生控制流](docs/images/check_license_native_02_control_flow.png)
*图 1：license 校验函数的原生汇编，逻辑线性、易跟。*

**VM CFG**：只剩一个「上帝节点」（分发器）不断指回自身，真正的逻辑藏在字节码数据里，不在 CPU 指令里。

![VM 控制流图](docs/images/check_license_vm_02_control_flow.png)
*图 2：同一函数被 VM 保护后，控制流被平坦化进取指-译码-执行循环。*

### 算术混淆（MBA）

仅在 `level = "paranoid"`：分析者看不到单条 `ADD`，而是一串随机化的栈操作，实现
`x + y = (x ^ y) + 2 * (x & y)` 或 `(x | y) + (x & y)` 这类等价式。默认的 `standard` 档不发射 MBA。

![算术混淆图](docs/images/01_arithmetic_flow_graph.png)
*图 3：一个简单算术函数在 MBA 变换与分发器开销下都会炸成复杂图。*

## 🛡️ 保护范围（真正接入运行时的是哪些）

本仓部分保护**已实现但不在运行时路径上**。以 `v0.2.53` 代码为准，本清单是权威说明。

**在解释器路径上**（每次 `#[vm_protect]` 调用都会经过）：

*   按构建的 opcode 置换（`OPCODE_ENCODE` / `OPCODE_DECODE`）+ 间接分发表
    （`src/handlers/dispatch.rs`，由 `src/engine.rs` 调用）。
*   AES-256-GCM 解密字节码（HMAC-SHA256 派生密钥，`src/crypto.rs`）与头部校验：magic、
    格式版本、build id、长度（`src/bytecode.rs`）。
*   白盒密钥派生（`src/whitebox/`：`derive_bytecode_key` / `derive_smc_key` / `derive_nonce`）。
*   按构建随机化的常量：`MAGIC`、`FNV_BASIS/PRIME`（32/64 位）、`native_ids`、水印、`BUILD_ID`。
*   指令预算 `MAX_INSTRUCTIONS`、栈与堆上限（`src/state.rs`）。
*   原生调用经洗牌 ID 的注册表转接（`src/native.rs`）。
*   **寄存器操作数编码 + 每函数槽位置换**（fork 新增，`REG_ENCODE` / `REG_DECODE`）。
*   **完整性校验**（fork 新增自动接入）：全量哈希每档都有；Paranoid 档的区域哈希由
    `StaticIntegrity` 在解密后校验一次（`call_once` 内），失败返回 `VmError::IntegrityFailed`；
    执行期再按 `SAMPLE_EVERY = 1024` 条指令抽查一个区域（区域轮转 + 表尾覆盖检查），
    补「入口校验之后、返回之前被改」这个窗口。
*   **动态反调试**（fork 新增，`antidebug` 特性，默认开）：`execute*` 进执行循环前读
    `/proc/self/status` 的 `TracerPid`，被调试器跟踪时返回 `VmError::DebuggerDetected`；
    `#[vm_protect]` 生成的函数没有 `Result` 可返，走 `aegis_vm::fatal()` →
    `std::process::abort()`（**不是 panic**：`catch_unwind` 吞不掉）。
    首次完整探测 + 每 N 次调用复检（N 由 build seed 派生到 `[1024, 4096)`）+ 每 65536 条
    指令复检一次（一次 `/proc` 读实测 6.4–8.9 µs，不能每调用都做）。
    仅 Linux；其它平台编译期空实现。见 `docs/adr/accepted/2026-11-29-anti-debug-hardening.md`。

**已实现但未接线**——需要显式调用，或者干脆别指望：

| 项 | 状态 |
|---|---|
| `src/smc.rs` 滚动重加密（`execute_smc`） | 主 `execute()` 循环不使用它 |
| `src/integrity.rs` 区域哈希表 | **已接入**（fork）：Paranoid 档在 `call_once` 内全量校验一次，执行期每 1024 条指令抽查一个区域；API 路径用 `execute_verified`（入口全量 + 执行期抽样）。`IntegrityTable` 的动态构造仍只供调用方显式使用 |
| `special::TIMING_CHECK` 运行时 handler | **已接线**（fork）：paranoid 档每次调用在序言/返回前各盖一枚时间戳，测本次调用的 VM 墙钟；超 100 ms **只记软信号**（复检间隔收紧到 64 次调用），永不返回 `Err` —— 容器抢占、CI 抖动、GC 停顿都能超 100 ms，那是环境不是调试器 |
| `whitebox::whitebox_decrypt` | `unimplemented!()`，只有加密方向 |
| `build_config` 的 `REGISTER_MAP` / 熵池元数据 | 构建期生成，本 crate 不消费 |

## 🔀 与上游的差异

上游基线 `69191a4`（2026-04-16，Onur Kundakçıoğlu）；此后 88 个提交全部属于本 fork，
每条都能在 `git log` 与 `docs/adr/` 里查到依据。

### 一、安全加固（对抗恶意字节码 / 抬高逆向成本）

| 改动 | 说明 |
|---|---|
| **寄存器操作数编码 + 每函数槽位置换**（`cb693a2`） | 操作数按 per-build 表编码，槽位用 `seed ^ FNV-1a(函数名)` 置换；决议 `2026-11-28-register-operand-protection.md` |
| **Paranoid 档回退全部算术融合**（`cb22e78`） | 融合指令等于「一条指令做完一次算术」，把 MBA 的形态优势抹平；回退成栈式后重新进入替换层 |
| **MBA 草稿寄存器与临时池隔离 + 三变体全启用**（`5f73ef7`） | 此前 `DoubleOrMinusXor` 等变体从未被发射（死代码）；草稿槽固定 254/255 并避开变量区 |
| **MBA 操作数必须编码**（`2c702aa`） | 原来直接写原始 254/255，运行时解码后撞上活变量 → 某些 seed 下循环只跑一轮；已修并加逆表回归用例 |
| **移位指令分档**（`2abf5df` / `951023c`） | SHL 替换、SHR 接入替换层、Paranoid 回退融合，字节码里不再出现直白移位 |
| **GCM nonce 每次随机**（`2e7425a`） | 原来同名函数复用 nonce；决议 `2026-11-28-gcm-nonce-uniqueness.md` |
| **native ABI 8 字节边界**（`c99e727`） | 返回值限定「≤8 字节且无需 Drop」，否则编译期拒绝（避免跨 VM 边界丢析构） |
| **静默吞错一律 fail-closed**（`b3d5bd6`） | 错误分支不再静默继续；决议 `2026-11-29-silent-error-fail-closed.md` |
| **未知变量类型显式建模**（`9440a15`） | 除法/取模与字段访问不再替用户猜类型 |
| **SMC 执行状态 O(1) 搬运**（`afa0444`） | 单次执行分配 **708 MiB → 1.54 MiB** |
| **堆尾回收**（`90372d3`） | 紧贴 bump 顶端的块被释放时真正归还内存 |
| **边界算术改 `checked_add`**（`c263343`） | 堵掉字节码可触发的宿主 panic |
| **字符串解密结果接缓存**（`44d14b5`） | 修掉按调用次数线性泄漏 |
| **i64 右移改成真正的算术移位**（`970d03b`） | 新增 `SAR` / `SAR_REG_IMM` |
| **emit 期反分析注入**（fork 新增） | standard 档：每函数序言 1 条不透明谓词 + 3% 语句抽稀；paranoid 档：序言 1 条 + 12%，且用**真分支 + 死块**（`OPAQUE_TRUE`/`OPAQUE_FALSE` 恒不相等 → `JZ` 恒不跳；谁让它们相等就落进 `HALT_ERR 7` = `IntegrityFailed`）。注入点在 emit 期，跳转偏移由 `apply_fixups` 统一算，不需要 post-pass 偏移重映射；决议 `2026-11-29-anti-debug-hardening.md` |
| **宏路径 fail-closed 终止**（fork 新增） | `#[vm_protect]` 生成的函数没有 `Result`：解密/执行/完整性/反调试错误一律走 `aegis_vm::fatal()` → `std::process::abort()`（`no_std` 下死循环）。原来 `.expect("E02"/"E04")` 是 panic，下游 `catch_unwind` 能吞掉，等于反调试可选 |
| **执行期区域抽查**（fork 新增） | paranoid 档每 1024 条指令抽查一个 64 字节区域的 FNV（`SAMPLE_EVERY`），区域轮转 + 每次核对「表尾 == 字节码尾」防尾部追加；入口全量校验仍在 `call_once`，抽查只补「已经在跑、事后被改」这个窗口。宏 0.2.54 生成 `execute_with_native_table_verified`。代价用**同一二进制**开关对照测得：77.5–95.8 ns/抽样点 = 0.076–0.094 ns/指令（`benches/sampling_overhead.rs`） |
| **时序软信号**（fork 新增） | paranoid 档序言 + 返回前各 `TIMING_CHECK`（两枚成对），测本次调用的 VM 墙钟；超 100 ms 只置软信号把复检间隔压到 64 次调用，**不判死**。standard 档不发射（一次时钟读 ≈20 ns，对 160 ns 的微调用是 12%） |

### 二、性能（相对本 fork 自身基线，均为同构建 A/B 实测）

| 改动 | 实测 |
|---|---|
| 超指令第一轮：`CMP_REG_REG_JGE` / `INC_REG` | 循环密集 −30%，`fib(20)` −29% |
| 超指令第二轮：`ADD_REG_*` / `MUL_REG_*` | 循环密集 −33%，迭代 `fib(20)` −20% |
| `CMP_REG_REG_JCC` 融合 `while`/`if` 条件 | 本地边界循环 −49% |
| 标量参数在序言读进寄存器（`NATIVE_READ_REG`） | 参数边界循环 −48% |
| 栈式 ISA 三层优化（窥孔 / 超指令 / RegPool） | `arith` −51.3%、`bitmix` −45.3%、`sum` −55.3% |
| 去掉热路径上的 `NativeRegistry` 重建与多余预分配 | 每次 `execute()` 固定成本 441 → 47 ns |

### 三、正确性修复（fork 之前就存在的缺陷）

*   **`==` / `!=` / `is_empty()` 每次多留一格栈**（`01eb255`）：用 `XOR` 判等却没 `DROP` 死值，
    放进循环就逐轮累加。修复后 `tests/stack_leak_probe.rs` 的 `#[ignore]` 全部去掉，n=1000 不再撞栈上限。
*   **编译期栈平衡断言**（`01eb255`）：`compiler/stackcheck.rs` 在 `emit_op` 推进栈深、跳转登记目标
    深度、`mark_label` 时比对，循环回边当场现形。
*   **非加法子表达式被编成乘法**（`9a575fb`）：`x >> (shift + 1)` 曾被算成 `x * (shift + 1)`。
*   **表达式语义对拍套件**（`3596a77`）：VM 结果 vs 原生 Rust 求值，逐表达式对拍。
*   **seed 无关的测试**（`56c6fb8` 等）：不再把 opcode 字面量写死，改按构建表取值。

### 四、工程与门禁

*   **单命令自查**：`./scripts/check.sh`（clippy `--all-targets -D warnings` → 全量 `cargo test`
    → 文档门禁）；`./scripts/check.sh --fast` 约 60 秒。
*   **文档门禁**（`scripts/check-docs.py`）：README/AGENTS/CLAUDE/DEVELOPMENT + `docs/**` 的相对链接、
    代码围栏配对、`文件:行号` 引用（文件能定位到、行号不超总行数）、`DEVELOPMENT` 特性表与
    `Cargo.toml` 双向一致、`E00-Exx` 与 `VmError` 最大码一致；门禁自身由 `scripts/verify-gates.py`
    用注入用例逐条验红（下限 14 条，只增不减）。
*   **多 seed 验收**：seed 相关的产物 bug 单 seed 全绿毫无意义（本仓踩过两次），见 `./scripts/dbg.sh seeds`。
*   **决策记录**：`docs/adr/{accepted,draft,rejected}/`，格式由 `scripts/validate_adr.py` 强制。
*   **CI**：工具链追最新 stable、版本进日志（不钉 `rust-toolchain.toml`）；`actions/checkout` v4 → v7。

### 五、调试工具（fork 新增，决议 `2026-11-29-fast-debug-tooling.md`）

以前定位一个「某个 seed 下算错」的 bug，每验证一个假设都要 `touch` + 重编译（≈40 秒/轮）。现在：

```bash
./scripts/dbg.sh one   <test-file> [filter]   # 单用例，秒级
./scripts/dbg.sh bc    <test-file> [filter]   # AEGIS_BC=1 运行期反汇编最终字节码
./scripts/dbg.sh trace <test-file> [filter]   # AEGIS_TRACEALL=1 逐条已执行指令
./scripts/dbg.sh seeds <test-file> 8          # 8 个固定 seed 扫通过率
./scripts/dbg.sh fast                         # ≈60 秒快门禁
./scripts/dbg.sh gate                         # 全量门禁
```

*   **观测开关运行期生效**：`AEGIS_BC` / `AEGIS_TRACEALL` 读环境变量，同一份二进制反复开关，不重编译。
*   **解码只用本构建自己的表**：离线保存的 `target/.anticheat_opcode_table` 很容易属于另一次构建
    （熵池取 `/dev/urandom`），拿它解码会得出错误的指令名。
*   **编译期槽位审计**：`emit_reg` 只接受「已发放的槽」或保留池 `248..=255`，把「寄存器撞号」
    从「某些 seed 下静默错值」变成编译期红灯。

## ⚡ 性能对比

虚拟化必然有代价。RustAegis 优先**安全**，不是速度。

### 1. 原生 vs VM（release、`taskset` 绑核、x86_64 Intel i5-8265U、best-of-5）

| 负载 | 原生 | `standard` | `paranoid` | 倍率 |
|---|---|---|---|---|
| 算术调用（约 20 条 VM 指令） | 1.3 ns | ~220 ns | ~690 ns | ~150x / ~470x |
| `fib(20)`（约 150 条） | 5.2 ns | ~1850 ns | — | ~370x |
| `sum(2000)`（2000 次循环） | 2.2 µs | ~135 µs | — | ~62x |
| 受保护函数首次调用 | — | 0.9–1.8 ms | — | 每函数一次性 |

成本模型（估自己的负载比套表更准）：

*   **每次调用 ≈ 47 ns 固定**：`VmState::new()` 只分配寄存器文件与值栈（堆/空闲链表/调用栈按需增长），
    加上入参打包与结果取出。
*   **每条 VM 指令 ≈ 6 ns**：2.3 ns 分发（取指、`OPCODE_DECODE` 查表、间接调用）+ 3.3 ns handler。
*   **每次循环迭代 ≈ 67 ns**：`for` 编译成约 11 条指令，条件与自增已融合为超指令。
*   **冷启动 1–2 ms/函数**：白盒表初始化、密钥派生、AES-GCM 解密、完整性哈希；之后解密后的字节码
    缓存在 `SpinOnce` 里。

**结论**：热循环里的短函数是最坏情况（~150x），指令密集的循环收敛到 ~60x。
测量提示：VM 计时在负载高或降频的机器上会摆动 2–4 倍——报倍率前请绑核（`taskset -c N`）并取多次最小值。

### 2. 分叉后的优化效果（相对本 fork 基线，同一构建 A/B）

| 阶段 | 负载 | 变化 |
|---|---|---|
| 栈式 ISA 三层优化 | `arith` | 291.8x → 140.4x（**−51.3%**） |
| | `bitmix` | 173.0x → 94.7x（**−45.3%**） |
| | `sum` | 159.6x → 71.5x（**−55.3%**） |
| | `branchy` / `arrloop` / `writeback` / `fib` | 优化前**跑不完**（栈泄漏）→ 现可跑 |
| 栈搬运条数（`locals_heavy`） | 331 → 209 条/次（−36.9%） | 搬运占比 58.6% → 48.8% |
| 调用固定成本 | 441 ns → 47 ns | 去掉重建注册表与多余预分配 |

**这些数字不可相加**：来自不同轮次、不同构建；每次改动都会让注入点整体漂移（分辨率下限约 ±15%）。
只有「同一轮、同构建、ABBA 交替」的差值才可当结论。

### 3. 安全加固的代价

| 加固 | 代价 |
|---|---|
| 寄存器操作数编码 + 槽位置换（P1） | **+6.6%**（ABBA：编码 ON 398.2 / 397.4 µs，OFF 372.9 / 373.7 µs，同组差 ≤0.2%） |
| Paranoid 档 MBA 全量替换 | 计入上表 `paranoid` 倍率（约 3 倍于 standard） |
| 编译期槽位审计 | **零运行时开销**（只在宏展开时检查） |
| 完整性区域校验搬进 `call_once` | **小函数 −15.1%、大函数 −14.2%**（ABBA，两版固定同一 `ANTICHEAT_BUILD_KEY`：小函数 616.1→523.0 ns、大函数 6214.5→5332.8 ns，两版累加校验和逐位一致） |

> **关于「上游 vs 本 fork」的直接对比**：**同一份源码的两版二进制可以对拍**——把 `ANTICHEAT_BUILD_KEY`
> 固定成同一个值（seed 由 `HMAC(key, "anticheat-vm-seed-v1")` 派生），opcode 置换、填充、字节码长度
> 就完全一致，比较的才是同一程序（本仓「完整性校验搬进 `call_once`」那一行就是这么测的，两版累加
> 校验和逐位一致）。但**上游 vs 本 fork 仍未做同机 A/B**：上游没有本仓的 bench harness
> （`benches/vm_workloads.rs` 是分叉后才引入的），且两边 VM 的语义差异（寄存器操作数保护、栈式
> ISA 改造）使「同一段源码」并不等价，对拍没有意义。因此上表只给**同构建内**的相对差值；
> 跨版本只能定性：本 fork 在保持栈式 ISA 形态不变的前提下，把真实负载每迭代耗时砍掉 45%–55%，
> 同时新增寄存器操作数保护（+6.6%）。

## 📂 示例

```bash
cargo run --example 001_test
cargo run --example 01_arithmetic
cargo run --example 02_control_flow
cargo run --example 03_loops
cargo run --example 07_native_call_macro
cargo run --example 08_async_vm --features async_vm
```

`examples/` 覆盖：原生函数调用（`001_test` / `06_native_calls` / `07_native_call_macro`）、
MBA 变换（`01_arithmetic`）、控制流（`02_control_flow`）、循环（`03_loops`）、
WASM（`04_wasm` 与 `wasm_test/`）、白盒密钥（`05_whitebox_crypto`）、
异步 VM（`08_async_vm`，实验性）。

## 🌐 WASM 支持

```bash
rustup target add wasm32-unknown-unknown
cargo install wasm-pack   # 可选
```

```toml
[dependencies]
aegis_vm = { version = "0.2.53", default-features = false }
wasm-bindgen = "0.2"
```

> WASM 构建必须 `default-features = false`：`src/lib.rs` 的 `compile_error!` 要求
> `whitebox` 或 `whitebox_lite`，这条组合等价于 `whitebox_lite`（约 50 KB，仅 T-boxes）。

`#[vm_protect]` 与 `#[wasm_bindgen]` 不能直接叠加，用包装函数：

```rust
use aegis_vm::vm_protect;
use wasm_bindgen::prelude::*;

#[vm_protect(level = "debug")]
fn secret_impl(x: u64) -> u64 { x ^ 0xDEADBEEF }

#[wasm_bindgen]
pub fn secret(x: u64) -> u64 { secret_impl(x) }
```

```bash
cd examples/wasm_test
wasm-pack build --target web --release   # 产物在 pkg/
wasm-pack test --node
wasm-pack test --headless --firefox
```

## 🧪 实验特性：异步 VM（`async_vm`）

> **状态：实验性**，仅供测试与研究。

把 VM 执行循环改写成 async/await 状态机，多一层反分析：调试器单步看到的是执行器状态切换，
不是直接逻辑；yield 点按间隔注入状态转移（`YIELD_MASK` 由构建 seed 派生，间隔 64–256 条指令）。

```toml
aegis_vm = { version = "0.2.53", features = ["async_vm"] }
```

```rust
use aegis_vm::async_vm::execute_async;
let result = execute_async(&bytecode, &input)?;
```

代价：二进制 +5–10 KB，性能约 2–5% 开销。它只是混淆层，不是密码学安全。

## 🧰 开发与门禁

```bash
./scripts/check.sh                          # clippy --all-targets -D warnings + 全量测试 + 文档门禁
./scripts/check.sh --fast                   # 约 60 秒快速回路
./scripts/dbg.sh <子命令>                    # 快速调试（见「调试工具」）
python3 scripts/validate_adr.py docs/adr    # 决议格式校验
python3 scripts/verify-gates.py             # 门禁自证：注入缺陷，逐条要求变红
```

改动约定（详见 `AGENTS.md`）：

*   行为变更先写红测试；红了不许改断言迁就实现；
*   clippy 必须带 `--all-targets` 且追最新 stable，新 lint 真修不 `#[allow]`；
*   改 opcode / 构建契约（`BUILD_SEED` / `OPCODE_ENCODE` / `OPCODE_DECODE` / 熵池）等于同时改宏与
    运行时两端，必须同轮升级 `aegis_vm_macro` 版本并写决议；
*   有真实取舍的改动写 `docs/adr/`，正文只写当前状态。

## 📋 版本历史（摘要）

| 版本 | 要点 |
|---|---|
| v0.2.53 | 超指令两轮融合（`CMP_REG_REG_JGE`/`INC_REG`、`ADD_REG_*`/`MUL_REG_*`）；寄存器操作数保护；编译期栈平衡断言 |
| v0.2.52 | 宏 vendor 进仓；白盒密码强化；MBA 变体全覆盖 |
| v0.2.3 | 异步 VM（状态机混淆，实验性）；类型跟踪与内存清理 |
| v0.2.2 | 原生函数调用自动封装；`!bool` 逻辑非修复 |
| v0.2.1 | 间接线程调度（分发器 ~10 KB → ~800 B）；字符串加密；宏零 panic |
| v0.1.52 | `match` 表达式与模式匹配；提前退出的堆清理 |
| v0.1.5 | 编译器模块化；变量遮蔽；有符号除法 `IDIV`/`IMOD` |
| v0.1.4 | 堆内存（bump 分配器）、字符串/向量操作、类型转换 |
| v0.1.3 | `ValueCryptor` 常量加密链；区域完整性哈希 |
| v0.1.2 | WASM / `no_std`；指令替换全家桶（Add/Sub/Mul/Xor、死代码、不透明谓词） |
| v0.1.1 | 首个公开版本：60+ opcode、MBA、AES-256-GCM、opcode 洗牌 |

## ⚠️ 免责声明

本项目用于**教育与安全研究**，演示软件保护、代码混淆与编译器理论中的概念。请只在自有或已获授权的
代码上使用。作者不对因使用本项目造成的任何直接或间接损失负责。

## 📄 许可证

MIT
