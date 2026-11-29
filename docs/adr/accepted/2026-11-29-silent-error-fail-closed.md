# 决策记录: 静默错误一律 fail-closed

Status: accepted — 静默吞错点全部改为显式失败或显式告警，并加 clippy restriction lint 守门。

## 问题

项目里存在一类「错误被丢弃且没有任何替代行为」的代码点。它们的共同特征是：故障不产生错误信号，而是以一个看起来合法的值继续跑下去。

- `build.rs` 有 62 处 `writeln!(...).ok()` / `let _ = write!(...)` 丢弃共享表与构建报告的写入错误。seed / opcode 表写失败时构建照常继续，直到 proc-macro 报「找不到 .anticheat_build_seed」——错误指向错误的方向，真正的 IO 原因被掩盖。
- `SOURCE_DATE_EPOCH` 填了非法值时 `parse().unwrap_or(0)` 静默回落 1970，「可复现构建」悄悄失效。
- `NativeRegistryBuilder::with_function` 用 `let _ = register(...)` 丢弃「ID 已注册」错误：调用方以为注册成功，运行时调到的还是旧函数。
- `decrypt_string` 在解密结果不是合法 UTF-8 时返回空串。宏只加密合法 UTF-8 字面量，所以这只可能是 seed 不一致、密文被篡改或内存损坏——返回空串让受保护逻辑在没有任何错误信号的情况下改变行为（安全 fail-open）。
- 宏侧 `RegGuard::drop` 用 `let _ = release(...)` 丢弃重复归还的检测结果：`release` 返回 `bool` 且源码注释写明「同一编号归还两次会在此处暴露为 false」，而 Drop 把检测结果丢了。重复归还会让两个子表达式拿到同一个寄存器——不崩溃、只算错值。

## 决策

上述每一点都改为 fail-closed：

- `build.rs`：`write_shared_seed` / `write_shared_table` 返回 `io::Result<()>`，显式 `flush()`（`BufWriter` 的 drop 会吞 flush 错误），调用方 `expect()`；`write_build_history` 是诊断产物，写失败用 `cargo:warning=` 显式告警但不阻断构建；`SOURCE_DATE_EPOCH` 非法值直接 `expect`。
- `NativeRegistryBuilder::with_function`：重复 ID 立即 panic。链式 builder 无法返回 `VmResult`；需要覆盖语义时用 `NativeRegistry::register_replace`。
- `decrypt_string`：非 UTF-8 立即 panic；文档写明这是 seed 不匹配 / 篡改 / 内存损坏的信号。
- `RegGuard::drop`：重复归还 panic，让编译器内部 bug 当场暴露。
- 门禁：`scripts/check.sh` 的 clippy 增加 `-W clippy::let_underscore_must_use -W clippy::unused_result_ok -W clippy::map_err_ignore`，防回归。

## 备选方案

- **全部改成返回 `Result`**：被否。`decrypt_string` / `with_function` 是公开 API，改签名会破坏宏生成的代码与下游调用方（`aegis_vm_macro` 与本仓成对升级）；而 HALT/RET 本来就在 `VmResult` 通道上，直接传播成本最低。
- **只记日志不改变控制流**：被否。库代码不拥有日志设施（`no_std` 下没有 `eprintln`），而且「记了但继续跑」仍然是 fail-open。
- **字符串解密失败返回 lossy 替换**：被否。静默替换字符比空串更隐蔽，业务逻辑会带着错误数据继续跑。
- **`build.rs` 写失败只告警不失败**：被否。seed / opcode 表是 proc-macro 的硬依赖，继续构建只会把 IO 错误变成误导性的宏错误。
- **空栈 `HALT` / 顶层 `RET` 改为 `StackUnderflow`**：被否，且是本次已实测证伪的提案。`tests/vm_opcodes.rs::test_halt_with_empty_stack` 锁定「空栈 HALT 返回 0」是既定契约（手写字节码允许无返回值），改实现会让既有测试红——这是把设计误判成缺陷的典型。保留 `unwrap_or(0)` 并在源码注释里点名该契约测试。
- **保持现状 + 文档说明**：被否。这些点的共同特征是「故障不产生错误信号」，文档无法在运行时保护调用方。

## 后果

- 公开 API 在误用时 panic：`with_function` 重复 ID、`decrypt_string` 解密失败。`panic = "abort"` 的 release 构建下即中止进程——对 anticheat 是期望的 fail-closed。
- 构建期错误更早、更准确：共享表写失败在 build.rs 就报出，不再伪装成 proc-macro 的「找不到文件」。
- 门禁新增三条 restriction lint；新增代码若再写 `let _ = <Result>` / `result.ok();` / `map_err(|_| …)` 会直接红。`crypto.rs` 的 AES-GCM 错误映射加了局部 `#[allow(clippy::map_err_ignore)]`：aes-gcm 的错误类型刻意不携带细节（防 padding-oracle 类旁路），映射成统一 `DecryptionFailed` 是设计而非信息丢失。
- 回归测试：`test_builder_rejects_duplicate_id`、`test_decrypt_string_rejects_invalid_utf8`、`drop_detects_double_release`，均先红后绿。

## 相关

- [2026-11-28-gcm-nonce-uniqueness.md](2026-11-28-gcm-nonce-uniqueness.md)：nonce 的确定性 fallback 是显式设计并写明了局限，不属于本次静默错误。
