# 决策记录: Paranoid 档回退全部算术融合形态

Status: accepted — `use_fused_fallback()`（判据 `mba_enabled`）为真时，11 个算术融合发射器一律改发「压源 → 加密立即数 → 栈式算子 → 弹回目标」。Paranoid 档不再发射任何算术融合指令。

## 问题

融合算术指令（`ADD_REG_IMM` / `ADD_REG_REG` / `AND_REG_*` / `XOR_REG_*` / `MUL_REG_*` /
`INC_REG` / `SHR_REG_IMM` / `SAR_REG_IMM`）在字节码里把**目标寄存器与操作数明文写在指令内**，
而 `emit_add` / `emit_sub` / `emit_xor`（MBA）与 `Substitution` 都只挂在**栈式**发射路径上。
结果是最常用的算术写法在 Paranoid 档完全不受混淆：`x = x + 1` 就是一条明文 `ADD_REG_IMM`。

真实形状的 Paranoid 代码里这一类占 **10.9%**（460 条指令普查，见
`2026-11-28-mba-scratch-and-variant-coverage.md` 的末尾）。上一轮只处理了 `SHR_REG_IMM`，
这次把规则补全。

## 决策

新增单点开关：

```rust
fn use_fused_fallback(&self) -> bool { self.mba_enabled }
```

每个融合发射器在开关为真时改发：

```
PUSH_REG <src> ; <emit_constant(imm)> 或 PUSH_REG <src2> ; <栈式算子> ; POP_REG <dst>
```

栈式算子走 `ArithOp` 枚举分发到 `emit_add` / `emit_sub` / `emit_and` / `emit_or` /
`emit_xor` / `emit_inc` / `emit_mul` / `emit_sar`——也就是**必然**进入 MBA 或 `Substitution`。

三条设计约束：

1. **先压源、最后写回**：`dst` 常常同时是源（`x = x + 1`），先写回会把还没读的源覆盖掉。
   `SUB` 的栈序必须是「先 a 后 b」（handler 弹 b 再弹 a，算 `a - b`）。
2. **立即数走 `emit_constant`，不走裸 `emit_push_imm_raw`**：Paranoid 档 `ValueCryptor` 会把
   常量加密成解密序列，比原来融指令里那个明文 u32 更隐蔽。回退的目的是「不降安全缺口」，
   不能反过来把操作数裸着发。
3. **`MUL` / `SAR` 也一起回退**，尽管它们没有字节码替身。收益是立即数加密；如果只回退
   「有替身」的那几条，规则会变成逐条论证，而漏掉的形态就是缺口。规则统一成
   **Paranoid 档不发射任何算术融合指令**。

## 代价（ABBA 实测）

探针 `~/.hermes/cache/scratch/rsvm-shiftbench/src/bin/arith.rs`：Paranoid，循环体
`acc = (acc + (i & 7)) ^ (acc >> 1)` + 自增（全是融合形态的形状），`taskset -c 6`，
每次 1000 轮、取 7 次最小值；两侧只差 `use_fused_fallback()` 一行：

| 态 | 各次（ns） | 中位数 |
|---|---|---|
| A 不回退 | 74051 / 74311 / 74052 | **74.1 µs** |
| B 回退 | 305288（×3）/ 288080 / 298047 / 317497 | **≈301 µs** |

**≈ 4.0 倍（+300%）**。A 侧抖动 ±0.2%，B 侧 ±5%。

静态尺寸（同 7 个 Paranoid 函数，`AEGIS_DUMP` 的 `POLY` 行，polymorphism 之前）：

| 函数 | A | B | 增幅 |
|---|---|---|---|
| `add_of_products` | 41 | 70 | +71% |
| `and_then_add` | 41 | 129 | +215% |
| `nested` | 64 | 229 | +258% |
| `mul_by_sum` | 41 | 94 | +129% |
| `sub_chain` | 59 | 110 | +86% |
| `xor_then_add` | 41 | 115 | +180% |
| `shift_plus_add` | 50 | 129 | +158% |
| **合计** | **337** | **876** | **+160%** |

这个 4 倍不是新增开销，而是**Paranoid 此前的定价是虚的**：那些算术压根没被混淆过。
Standard 档完全不受影响（开关判据是 `mba_enabled`），仍是融合指令。

## 备选方案

- **只回退「有替身」的算子（跳过 MUL/SAR）**：省不了多少（ADD 才是大头），却让规则变成
  逐条论证，漏一条就是一个缺口。
- **给融合形态本身加混淆变体**（例如 `x + k` 改发 `x - (-k)`）：本仓没有 `SUB_REG_IMM`，
  只有 ADD 能被这样绕开；`XOR_REG_IMM` / `AND_REG_IMM` 没有等价融指令。不通用。
- **靠 build 期 handler 变异代替回退**：变异只改解释器实现，字节码里的明文操作数一字不动，
  反汇编者照样读得出「这里加了 1」。不解决本问题。

## 后果

- Paranoid 档算术密集代码 **≈4 倍慢、字节码 ≈2.6 倍大**；Standard / Debug 不变。
- 宏单测 +3：`standard_still_emits_fused_forms`（Standard 必须真发融合，否则后一条是空转）、
  `paranoid_emits_no_fused_arith_form`、`mul_and_sar_fall_back_too`（双向断言：Standard>0、
  Paranoid=0）。
- 仍然不参与回退的：`MOV_REG`、`NATIVE_READ_REG`、`CMP_REG_REG_JCC`——它们不是算术，
  没有 `ArithOp` 语义可替换；`NATIVE_READ_REG` 是形参读取的 ABI 指令，回退只会退化成
  两条指令且同样明文。
