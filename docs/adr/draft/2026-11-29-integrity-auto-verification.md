# 决策记录: IntegrityTable / verify_hash 接入解释器自动校验（立项）

Status: draft — **主体已实施**（`StaticIntegrity` + `execute_verified` + 宏侧校验搬进 `call_once`
+ 失败走 `IntegrityFailed`）；未完成的只有「ABBA 性能验收」与「`PerCall` 显式 API」两项，
写在下面「未完成项」里，不许当成本决议已验收。

## 问题

### 现状：校验其实已经有两层，但一层错、一层是死代码

**已接入的（此前立项时判断有误，此处据代码更正）**：`vendor/aegis_vm_macro/src/lib.rs` 生成的
`__aegis_decrypt()` 里，**所有保护档位**都会在解密后做一次 full-hash 校验
（`compute_hash(&decrypted) != INTEGRITY_HASH` → `Err(VmError::InvalidBytecode)`），
而且它位于 `DECRYPTED.call_once(..)` 内，**本来就是每进程一次**。这一层是好的，保留。

**真正的缺口**：

1. **区域级校验每调用一次就全量重算**：同一文件 `vendor/aegis_vm_macro/src/lib.rs:296-315`，
   仅 Paranoid 档生成 `REGION_STARTS / REGION_ENDS / REGION_HASHES` 三个 static，然后
   **每次调用**都 `for i in 0..num_regions { compute_hash(&bytecode[start..end]) != REGION_HASHES[i] }`，
   不匹配就 `panic!("E05:{:02x}", i)`。这段循环在 `call_once` **之外**，所以每次调用都跑。
   以 64 字节 region、500 字节函数计，每次调用要重算 8 个 region ≈ 500 次字节迭代——而解释器
   自身的固定成本才 47 ns（见 `docs/adr/accepted/2026-11-23-superinstruction-fused-condition-and-increment.md`）。
2. **失败用 `panic!` 且 `E05:{:02x}` 泄漏区域号**：panic 可被 `catch_unwind` 吞掉；错误串直接告诉
   攻击者「第几个 64 字节区域被改了」，等于给出二分定位的起点。
3. **`VmError::IntegrityFailed = 7` 没人用**：完整性失败现在报成 `InvalidBytecode`，与
   「格式不认识 / 解密失败」混在一个码里，既无法区分「产物被改」与「产物不匹配」，也无法在
   诊断时分离这两类问题。
4. **`src/integrity.rs` 仍是死代码**：`IntegrityTable::new/verify/verify_quick/verify_region`、
   `compute_hash`、`verify_hash` 都实现了（region 默认 64 字节、`MAX_REGIONS = 256`、FNV-1a 且
   常数按构建种子派生），但**没有任何运行时消费者**——全仓只有 `src/lib.rs:95` 的 re-export
   和 `src/lib.rs:14` 的一句文档注释提到它。README 的「保护范围」表因此如实写着
   「region hash 表：解释器不自动校验」。
5. **`BytecodeFlags::HasIntegrity` 只是个标志位**：`bytecode.rs` 会在 Medium 及以上置位、
   `has_integrity()` 能读，但**没有任何代码分支依赖它**。

### 另一个约束：受保护函数的边界没有 Result

`#[vm_protect]` 生成的函数签名是 `fn(..) -> T`，不是 `-> Result<T>`。所以「校验失败」在**宏生成的
路径上**只能变成 panic（现状是 `expect("E02")` / 裸 `panic!`）；能返回 `VmResult` 的只有
「用户自己调 `execute*`」这条 API 路径。本决议必须把这个约束讲清楚，不能承诺做不到的
「宏路径 fail-closed 返回 Err」。

## 提案

### 1. 区域校验搬进 `call_once`：每进程一次，不再每调用一次

生成代码里，把现在**在 `call_once` 之外**的区域校验循环移进 `__aegis_decrypt()`（它已经在
`call_once` 内），与已有的 full-hash 校验放在一起。效果：一个进程内每份产物只校验一次，
热路径上的 O(字节数) 直接消失。

### 2. 校验逻辑收进运行时，宏只传表

`src/integrity.rs` 已有 `IntegrityTable`（`Vec<RegionInfo>`，堆分配，`no_std` 下靠 `alloc`），
但宏生成的是 `static` 常量，不能直接构造 `Vec`。因此新增一个 **const 友好**的静态视图：

```rust
pub struct StaticIntegrity {
    pub regions: &'static [RegionInfo],
    pub region_size: usize,
}
impl StaticIntegrity {
    pub const fn new(regions: &'static [RegionInfo], region_size: usize) -> Self;
    pub fn verify(&self, bytecode: &[u8]) -> Result<(), IntegrityError>;
}
```

宏生成 `static REGIONS: [RegionInfo; N]`，把 `StaticIntegrity::new(&REGIONS, 64)` 传给运行时。
这样 `src/integrity.rs` 第一次有了真实消费者，宏里那段手写 `for` + `compute_hash` 删掉。

### 3. 失败走 `IntegrityFailed`，错误码不含区域号

- `__aegis_decrypt()` 内校验失败 → `Err(VmError::IntegrityFailed)`（不再借 `InvalidBytecode`）；
- 生成代码的 `expect("E02")` 保持**通用**码（不带区域号），区域号只在
  `cfg(debug_assertions)` + `AEGIS_INTEGRITY_TRACE=1` 时打日志；
- 用户自己调 API 的路径（`execute_verified`）直接返回 `Err(IntegrityFailed)`，不 panic。

### 4. API 路径：`execute_verified`

对不经过宏、自己持有明文字节码的用户，提供
`pub fn execute_verified(code: &[u8], input: &[u8], integrity: &StaticIntegrity) -> VmResult<u64>`：
校验失败返回 `Err(IntegrityFailed)` 且**不进入执行循环**；校验通过则等价于 `execute`。

### 5. 分级开关

`IntegrityMode::{Off, Once, PerCall}`：Debug 档 `Off`（生成代码里不带表）；
Standard / Paranoid 档 `Once`（进 `call_once`）；`PerCall` 只保留给明确要求的场景，
用 `execute_verified_per_call` 之类显式 API，不做默认。默认值按保护等级推导，不加用户开关。

### 6. 校验内容：full hash 做快速路径，region 表做定位

已有 full-hash 先比（一次 O(n)）；不匹配时再逐 region 比对，**仅用于诊断日志**，
产物中的错误码不变。这样正常路径只付一次 O(n)，定位成本只在失败时付。

### 7. 宏侧删除手写校验代码

Paranoid 档只生成 `static REGIONS`，其余交给运行时；`panic!("E05:{:02x}")` 整段删除。
语义从「每调用校验」变成「每进程校验一次」——这是**收紧**（见风险第 3 条）。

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

## 性能验收：ABBA 端到端对照（已做）

**方法**（可复现）：两个隔离 worktree，`a960266`（改动前）与 `d5e5237`（改动后），同一份 bench 源码
（`#[vm_protect(level = "paranoid")]` 的小函数与多语句大函数，各跑 50 000 次 × 5 轮取最小值）。

- 两版都用同一个 `ANTICHEAT_BUILD_KEY`（HMAC 派生固定 seed）加 `SOURCE_DATE_EPOCH=0` 构建 —— 固定 seed ⇒ opcode 置换、
  填充、字节码长度完全一致，排除「两次构建恰好编出不同字节码」这个混杂因素；
- `--release`、`taskset -c 6`、`--test-threads=1`，执行顺序 **A B B A**。

| 负载 | 改动前 (A1/A2) | 改动后 (B1/B2) | 变化 |
|---|---|---|---|
| 小函数（1–2 个 region） | 611.2 / 621.0 ns | 522.9 / 523.2 ns | **−15.1%**（省 93.1 ns/次） |
| 大函数（多 region，字节码数百字节） | 6189.0 / 6239.9 ns | 5228.6 / 5437.0 ns | **−14.2%**（省 881.6 ns/次） |

- **功能等价性**：四次运行打印的累加校验和完全一致（small `501500`，large `345304696328032072`），
  说明省掉的是重复工作，不是行为。
- **噪声量级**：同版本两次运行最大相差 1.6%（A: 611.2 vs 621.0），而 A/B 差异 14–15%，远大于噪声。
- **一次踩坑（写下来防复发）**：第一轮没固定 `ANTICHEAT_BUILD_KEY`，两版各自随机 seed ⇒ 字节码不同，
  小函数甚至测出「改动后 +5%」的反向结果。**对比两版二进制必须固定 seed**，否则测的是两个不同程序。
- 「被移除的那部分工作」的直接微测（`StaticIntegrity::verify` 在 495 字节 / 8 region 上
  **393.4 ns/次**，而同一份字节码一次 `execute` 是 1769.2 ns）与端到端数字同量级，互相印证。
  参考：解释器每次调用固定成本 47 ns，这份重复校验是它的 8 倍。

## 未完成项（据实记录，别当已验收）

1. **`PerCall` 没有单独 API**。现状是：宏路径 = `Once`（进 `call_once`）；`execute_verified`
   每次调用都会校验（天然等于 `PerCall`）。没有额外的 `execute_verified_per_call`，
   也没有 `IntegrityMode` 枚举——需要时再加，避免现在造没有消费者的开关。
2. **`StaticIntegrity::verify` 没有 full-hash 快速路径**：它没有 `full_hash` 字段，直接逐 region
   比对（O(n)）。宏路径上 full hash 已在调用它之前校验过，所以重复的 O(n) 只发生一次。
   API 路径若将来需要「先比 full hash 再定位」，得给 `StaticIntegrity` 加 `full_hash` 字段。
3. **ABBA 只在一台机器上跑过**（Debian 13 / 8 核 / 单次 A B B A 序列）。跨架构（aarch64、wasm32）
   未测，别把 14–15% 当成普适数字。
