# 决策记录: IntegrityTable / verify_hash 接入解释器自动校验（立项）

Status: draft — 未实施。目标是把完整性校验从「宏生成的内联重算 + panic」收进解释器，做到
**一次校验、fail-closed、不泄漏区域号**，并让 `src/integrity.rs` 的公开 API 真正有消费者。

## 问题

### 现状：两套半成品，谁都没接到解释器上

1. **`src/integrity.rs` 是死代码**：`IntegrityTable::new/verify/verify_quick/verify_region`、
   `compute_hash`、`verify_hash` 都实现了（region 默认 64 字节、`MAX_REGIONS = 256`、FNV-1a 且
   常数按构建种子派生），但**没有任何运行时消费者**——全仓只有 `src/lib.rs:95` 的 re-export
   和 `src/lib.rs:14` 的一句文档注释提到它。README 的「保护范围」表因此如实写着
   「region hash 表：解释器不自动校验」。
2. **真正在跑的是宏生成的内联代码**：`vendor/aegis_vm_macro/src/lib.rs:296-315`，**仅 Paranoid 档**
   生成 `REGION_STARTS / REGION_ENDS / REGION_HASHES` 三个 static，然后**每次调用**都
   `for i in 0..num_regions { aegis_vm::compute_hash(&bytecode[start..end]) != REGION_HASHES[i] }`，
   不匹配就 `panic!("E05:{:02x}", i)`。
3. **`BytecodeFlags::HasIntegrity` 只是个标志位**：`bytecode.rs` 会在 Medium 及以上置位、
   `has_integrity()` 能读，但**没有任何代码分支依赖它做校验**。Standard 档等于「带着标志位不校验」。

### 这套现状的四个具体缺陷

*   **每次调用 O(字节数)**：校验循环在生成函数体内，跟着每次调用跑。以 64 字节 region、500 字节
    函数计，每次调用要重算 8 个 region ≈ 500 次字节迭代——而解释器自己的固定成本才 47 ns
    （见 `docs/adr/accepted/2026-11-23-superinstruction-fused-condition-and-increment.md`），
    校验开销与「被保护函数的固定成本」同量级甚至更高。这不是安全换性能，是白付。
*   **失败用 `panic!`**：可被 `catch_unwind` 吞掉，宿主一旦兜住 panic，攻击者就拿到「校验失败但程序
    继续跑」的路径；`no_std` / `wasm32` 下 panic 语义还与宿主绑定，行为不一致。
    `VmError::IntegrityFailed = 7` 早就在 `src/error.rs` 里，却没被用在这条路径上。
*   **`E05:{:02x}` 泄漏区域号**：错误串直接告诉攻击者「第几个 64 字节区域被改了」，
    等于给出二分定位的起点。
*   **只在 Paranoid 档生效**：Standard 档的字节码被静态补丁后没有任何检测，
    而 README 的性能表把 Standard 当作默认推荐档——默认档没有完整性保护这一条，文档没说清。

## 提案

### 1. 校验点搬到解释器：解密之后、首次执行之前

`crypto/bytecode` 解密成功后、`engine` 取第一条指令之前做一次校验，结果缓存
（沿用现有 `SpinOnce` 机制，和「解密后字节码缓存」同一处），**同一份产物在一个进程内只校验一次**。
理由：校验的目的是「发现静态补丁」，补丁发生在产物落地到加载之间，一次足够；重复校验只是在热路径
上白付 CPU。

### 2. 表由调用方传入，不改字节码格式

新增 `execute_verified(code, input, &IntegrityTable)`（以及带 native/async 的对应版本），
表由宏在生成代码里给出（把现在那三个 static 合成一个 `&IntegrityTable` 常量）。
**不动字节码头部格式**：表若放进加密头部，解密前读不到、解密后又需要先校验才能信这块数据
（鸡生蛋），而放明文头部等于把「哪里被校验」白送。

### 3. 失败一律 fail-closed，错误码不含区域号

校验失败返回 `Err(VmError::IntegrityFailed)`，**不解密成可执行态、不执行、不返回结果**；
区域号只在 `cfg(debug_assertions)` + `AEGIS_INTEGRITY_TRACE=1` 下打日志，产物里的错误码恒为 7。
`E05:{:02x}` 从生成代码里删掉。

### 4. 分级：`Once` 默认，`PerCall` 留给偏执场景

`IntegrityMode::{Off, Once, PerCall}`：Debug 档 `Off`；Standard / Paranoid 档 `Once`；
`PerCall` 只给明确要求的场景（每次调用重算，代价写在文档里）。默认值按保护等级推导，
不引入新的用户开关。

### 5. 校验内容：region 表为主，full hash 做快速路径

`IntegrityTable::verify()` 已经同时有 full_hash 与 region 表：先比 full_hash（一次 O(n)，
不匹配再逐 region 定位），命中即返回。这样正常情况下只付一次 O(n)，且**只在失败时**才付定位成本。

### 6. 宏侧：只生成表，不再生成校验代码

Paranoid 档生成 `IntegrityTable` 常量并交给运行时；**删掉生成的 for 循环与 panic**。
语义上是从「每调用校验一次」变成「每进程校验一次」——这是**收紧**（见风险第 3 条）。

## 备选方案

- **保持现状（内联 + panic + 每调用重算）**：改动为零，但每调用 O(n) 白付、panic 可吞、
  区域号泄漏三条缺陷全在；且 `src/integrity.rs` 继续是死代码。否。
- **只校验 full hash**：实现最省，一次 O(n) 可接受；但失败时无法定位，且无法支撑
  「只校验关键区域」的后续演进。作为 `Once` 的内部第一步保留，不单独成方案。
- **懒校验（执行到某 region 才校验该 region）**：把成本摊到执行期，但校验点落进热路径、
  跳转可以整段跳过未校验区域（`JMP` 越过），且 region 边界与指令边界不对齐会误判。否，
  除非将来要支持「超大字节码 + 极小冷区」的场景。
- **表放进加密头部**：不需要改 API，但解密前不可读、解密后不可信（鸡生蛋），且头部一变，
  宏与运行时两端握手契约要同轮升级（`BUILD_SEED` / opcode 表那一套）。否。
- **把 FNV 换成 HMAC-SHA256**：FNV 无密钥，攻击者改了字节码可以自己重算哈希——它只能发现
  「随手打补丁」，挡不住主动伪造。要抗主动伪造得用密钥化 MAC（本仓已有 `hmac` / `sha2` 依赖）。
  代价是每次校验多一轮哈希，且要决定密钥从哪来（白盒派生？）。列为 **P2**，本轮不做，
  但决议里要写明「FNV 的防护边界是『发现静态补丁』，不是『抗伪造』」。

## 验收标准

1. **红测试（先写红）**：篡改执行路径上的一个字节 → `execute_verified` 返回
   `Err(VmError::IntegrityFailed)`，且**没有产生任何返回值**；未篡改的同一产物结果与基线逐位一致。
2. **边界覆盖**：篡改 region 首字节 / 跨 region 边界 / 末区不足 64 字节处 / 单字节函数；
   空字节码与超 `MAX_REGIONS` 的字节码不得 panic，按 `InvalidBytecode` 处理。
3. **错误信息**：`Err` 的错误码恒为 7；`Debug` 格式化与日志里不出现区域号，除非
   `debug_assertions` 且 `AEGIS_INTEGRITY_TRACE=1`。
4. **性能**：`Once` 模式下，`benches/vm_workloads.rs` 的 ABBA 对照（同一构建、只切校验开关）
   证明**每次调用增量 ≈ 0**（≤2%），首次调用增量单独记录绝对值；同时给出与现有
   Paranoid 内联路径的对照，证明「每调用 O(n)」被消除。
5. **档位矩阵**：Debug=Off / Standard=Once / Paranoid=Once 各有一条用例；`PerCall` 单独一条。
6. **跨目标**：`wasm32-unknown-unknown`（`--no-default-features`，即 `whitebox_lite`）与
   `async_vm` 路径都走同一校验点，CI 绿。
7. **文档**：README「保护范围」表与 `src/lib.rs` 顶部注释同步更新——`IntegrityTable` 从
   「不自动校验」改为「由 `execute_verified` 自动校验，`Once` 默认」。

## 风险

1. **首调用开销上升**：多一次 O(n) 哈希。冷启动本来就有 1–2 ms（白盒表 + 密钥派生 + AES-GCM），
   增量预计远小于此，但**必须实测**，不许写成「可忽略」。
2. **与 SMC 冲突**：`src/smc.rs` 的滚动重加密会改字节码，region 哈希必然失效。本决议只覆盖
   「解密后不可变的字节码」这条路径；`execute_smc` 若将来接线，必须另立决议定义
   「对密文校验」还是「每段重加密后重算」，本轮不做，但要在 `execute_smc` 处留注释说明。
3. **语义变化（收紧）**：Paranoid 档从「每调用校验」变成「每进程校验一次」，攻击者若能在
   首次校验之后、执行之前改内存（time-of-check/time-of-use），窗口从「每次调用前」拉宽到
   「进程生命周期」。这是本决议**明知放弃了什么**：换来的是每次调用的 O(n) 消失。
   需要 `PerCall` 作为显式退路，且文档说明它挡的是哪一类攻击。
4. **表与产物必须同源**：region 表由宏按**加密前**的字节码算出，运行时按**解密后**的字节码比对；
   一旦两侧的 seed / 版本不一致（换机器、旧产物、`ANTICHEAT_BUILD_KEY` 变了但没 `cargo clean`），
   会整体 fail-closed。错误一律 `IntegrityFailed`，恢复路径写进文档（`cargo clean`），
   且要在 `vm_debug` 下能区分「校验失败」与「表不匹配」。
5. **公开 API 增加**：`execute_verified` 系列是新 API，`IntegrityTable` 从死代码变成公共契约，
   后续改其字段（如换哈希算法）属破坏性变更，需要 semver 说明。
6. **FNV 的防护边界**：只发现静态补丁，不抗主动伪造（见备选方案最后一条）。决议与 README 都要
   写清这一点，避免「有完整性校验」被读成「防篡改」。
