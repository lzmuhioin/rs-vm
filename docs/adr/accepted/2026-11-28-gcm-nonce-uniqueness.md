# 决策记录: nonce 必须每次随机取，不许由函数名派生

Status: accepted — 编译期与非对称地：`encrypt_with_seed` 改用 OS 熵随机 96 位 nonce；运行时 `CryptoContext::encrypt` 同样优先进随机源。

## 问题

编译期加密（`vendor/aegis_vm_macro`）的 nonce 是 `HMAC(build_seed, function_id)`，而 `function_id` 是 **FNV-1a(函数名)**：

```rust
let fn_id = { let mut hash = 0xcbf29ce484222325u64; for byte in fn_name.to_string().bytes() { … } hash };
```

函数名不唯一：`impl A { fn step() }` 与 `impl B { fn step() }` 都是 `fn step`，算出同一个 `fn_id`，于是两份**不同**的字节码用**同一个 nonce + 同一把 key** 加密。这是 AES-GCM 最致命的误用：

- 两条密文异或 = 两条明文异或（一次性的两次一密）；
- GCM 的认证密钥 H 可在同一 nonce 下被解出，随后任何密文的 tag 都能伪造。

运行时侧还有第二个同类缺陷：`CryptoContext::new` 把 `nonce_counter` 初始化为 0，两个用同一个 seed 建出来的 context 第一次加密也撞同一个 nonce（`CryptoContext::encrypt` 目前只被测试调用，属 API 地雷而非生产路径）。

红测实测（改前）：

```
distinct_bytecode_with_same_function_name_must_not_reuse_nonce --- FAILED
  assertion `left != right` failed: 同名函数用同一 nonce 加密不同字节码 = AES-GCM nonce 复用
repeated_encryption_must_not_reuse_nonce --- FAILED
two_contexts_must_not_reuse_nonce (tests/crypto.rs) --- FAILED
  assertion `left != right` failed: 两个 CryptoContext 各自从 counter=0 起算，第一次加密就复用了 nonce
```

## 决策

nonce 的唯一性由**随机性**保证，不再由任何派生量保证：

- 编译期：`fresh_nonce()` 每次从 `/dev/urandom` 取 12 字节。取不到（非 Unix 或受限沙箱）时退回确定性派生 `HMAC(seed, [function_id, 进程内序号, pid, 单调时钟纳秒])`，同进程内不会重复。
- 运行时：`CryptoContext::next_nonce()` 在 `std` 下同样取 OS 随机；`no_std` 或取不到熵时退回逐次递增的 counter（保持既有的「同一 context 内不重复」）。
- `derive_nonce` 的参数从 `counter: u64` 改成 `parts: &[u64]`，让兜底路径可以按需混入多个域分隔量。

nonce 不保密（它随密文一起发布），所以随机取没有任何信息泄露面。

## 备选方案

- **用「整份 item 的 token 哈希」代替函数名**：被否。仍然是确定性映射 —— 同一份源码在同一 seed 下编两次得到同一个 nonce；而且确定性加密会泄露「两份密文对应同一明文」。
- **把计数器改成进程级全局 AtomicU64**：被否。只解决进程内；两个并行编译进程（cargo 编多个 crate）用同一个 seed 时，各自的 0 号仍会相撞。
- **nonce = 明文的哈希**：被否。等价于确定性加密，泄露明文相等性；选定明文攻击下还能做比较推断。
- **什么都不改，只在文档里注明「同名函数危险」**：被否。缺陷是静默的 —— 用户无法从代码看出两个模块里的 `fn step` 会撞车。

## 后果

- 每次构建、每个函数的 nonce 都不同（本仓构建本来就不可复现：`.anticheat_build_seed` 取自熵池）。
- 包格式不变：nonce 早已随 `EncryptedPackage` 落进生成代码，运行时按包里的 nonce 解密。
- 三个红测转绿；`tests/crypto.rs` 12 项、宏侧 94 项全绿。
- 遗留（未改）：运行时 `CryptoContext::encrypt` 在 `no_std` 下仍只有计数器兜底（跨进程的唯一性由调用方保证）；如果将来运行时真的要加密，应当先取一次 OS 熵作为 per-context 随机前缀，而不是只靠计数器。
