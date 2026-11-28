# 决策记录: 移位指令的保护按形态分档（SHL 替换 / Paranoid 回退融合 / SAR 走变异）

Status: accepted — SHL 接入字节码替换；Paranoid 下 `SHR_REG_IMM` 回退成栈式替换形态；`SHR`/`SAR` 同时接入 build 期 handler 变异；`MUL`/`DIV`/`MOD` 明确不做替换。

## 问题

上一轮只把**栈式** `SHR` 接进了指令替换，留下三处缺口（见 `2026-11-28-shr-instruction-substitution.md`）：

1. 最常见的 `x >> 1`（字面量移位量）走融合指令 `SHR_REG_IMM`(0xA3)，完全没被替换；
2. `SAR` 没有任何字节码层替身（`IDIV` 向零截断 ≠ `SAR` 向下取整）；
3. `MUL`/`DIV`/`MOD`/`SHL` 同样没有替换。

## 决策

### (a) SHL 接入替换：`x << n` == `x * (1 << n)`

乘 2 的幂在模 2^64 下与左移逐位相同；`1 << n` 里的 `SHL` 同样按 64 取模，所以 `n ≥ 64` 时
`2^n` 落回 1，与 `x << (n & 63)` 一致。50% 概率、Standard 及以上生效，与 SHR/AND/INC 同一门槛。

替身里仍有一条 `SHL`，但它只作用于常量 1 —— 用户数据的移位变成了乘法。

⚠ **被否的写法**：`x << n == ~(~x >> n)`。那是对**旋转**成立的恒等式，对移位不成立：
`0 << 1` 按它算得 `0x8000_0000_0000_0000`，正确结果是 0。这个错被
`tests/shift_protection_levels.rs` 当场抓到（`left: 9223372036854775808, right: 0`），
说明「每个替换恒等式都必须用边界值跑一遍」不是形式主义。

### (b) Paranoid 下回退融合形态

`emit_shr_reg_imm` 在 `mba_enabled`（= Paranoid）时改发：

```
PUSH_REG reg ; PUSH_IMM8/PUSH_IMM imm ; PUSH_IMM8 1 ; SWAP ; SHL ; DIV ; POP_REG reg
```

这样字节码里**不再出现** `SHR`(0x27) 也不再出现 `SHR_REG_IMM`(0xA3)。ZF 语义不变：最后一个改标志位
的是 `DIV`，结果与融合形态相同。造 `2^n` 用的是**裸 SHL**（`emit_op`），不能再调 `emit_shl()` ——
否则两条替换互相递归。

Standard 档**不回退**：那里是性能主战场，融合指令就是它的价格标签。

### (c) SHR / SAR 接入 build 期 handler 变异

`build.rs` 新增 `generate_shr_handler` / `generate_sar_handler`，各 2 个变体 + 随机 junk：

- SHR 变体 1：`a / 1u64.wrapping_shl(b)`（与字节码替换同一恒等式）；
- SAR 变体 1：`((a as i64 as i128) >> (b & 63)) as i64`（128 位算术右移再截回，符号扩展语义相同）。

SAR 只有这一条杠杆 —— 它在字节码层没有替身。

### (d) MUL / DIV / MOD 不做替换

没有更省指令的等价式：`MUL` 只能用重复加法（指令数爆炸）；`DIV`/`MOD` 没有不含除法的等价式
（动态除数的「魔数倒数」要求除数是编译期常量）。三者在决议里留痕，不再列为「待办」。

## 实测代价（ABBA）

探针 `~/.hermes/cache/scratch/rsvm-shiftbench`：Paranoid，循环体只有 `acc += (x + i) >> 3`
（字面量移位量 → 正走融合形态）。`taskset -c 6`，每次 2000 轮、取 7 次最小值：

| 态 | 各次测量（ns） | 中位数 |
|---|---|---|
| A（不回退） | 187520 / 187999 / 189390 / 187839 | **≈187.6 µs** |
| B（回退） | 315538 / 275217 / 282851 / 291992 | **≈282.9 µs** |

**≈ +50%（+47%~+51%，A 侧抖动 ±0.2%、B 侧 ±7%）**。这是「移位密集的 Paranoid 循环」的代价上界；
不含移位的负载代价 ≈ 0（回退只在 `emit_shr_reg_imm` 里触发）。探针启动时先断言
`vm_shift_loop == native_shift_loop`，算错时不计时。

## 结构性证据

`AEGIS_DUMP=1 cargo test --test shift_protection_levels` 里 `shr3_paranoid`（源码 `x >> 3`）的展开：

```
A7 NATIVE_READ_REG  000000     ; 读形参
03 PUSH_REG  f8                ; 回退：读寄存器
02 PUSH_IMM8 03                ; 移位量
02 PUSH_IMM8 01                ; 造 2^n 的 1
06 SWAP
26 SHL                         ; 1 << 3
46 DIV                         ; x / 8
04 POP_REG   f8                ; 写回
```

全程没有 `27 SHR`、没有 `A3 SHR_REG_IMM`。同文件 `shl3_standard` 里出现 `22 MUL`，
即 SHL 的替换形态。

## 备选方案

- **`x << n = ~(~x >> n)`**：错（旋转恒等式），反例 `0 << 1`，被测试抓到。
- **SAR 用 `IDIV` 替换**：`IDIV` 向零截断、`SAR` 向下取整，`-7>>1 == -4` 而 `-7/2 == -3`。
- **Standard 也回退融合形态**：本仓对 `+1` 的同类实验实测回退代价 `sum +94.8%`、`arith +13.9%`；
  本次测得移位密集负载 +50%。标准档不该为「更干净」付这个钱。
- **给 MUL 编等价式**（重复加法 / 平方差）：指令数与耗时都爆炸，不成立。

## 后果

- Paranoid 移位密集代码 +50%；Standard/Debug 不变（Debug 连替换都关）。
- `handler_mutation` 默认开启，新增的两个 handler 各 2 个变体；变异体选择由 build seed 决定，
  本地实测某一构建 SHR 命中变体 1（除法）并跑通全部移位用例；SAR 变体 1 用临时强制选择验证过
  （构建产物里出现 `as i128`，移位用例全绿），验证后立即还原。
- 新增 `tests/shift_protection_levels.rs`（4 个用例）：三种保护等级下 `>>`/`<<`（变量量与字面量量）
  逐值等于原生 `wrapping_*`，另有一条「移位结果参与比较」守住回退路径的 ZF 语义。
- **仍然存在的空白（已接受）**：`SAR_REG_IMM` 融合形态没有回退 —— SAR 在字节码层没有替身，
  回退只会变成「更慢的 SAR」，没有保护收益；它的保护完全依赖 handler 变异。
