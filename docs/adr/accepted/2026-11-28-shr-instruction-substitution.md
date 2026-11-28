# 决策记录: 把 SHR 接入指令替换（`x >> n` → `x / (1 << n)`）

Status: accepted — `emit_shr` 在替换开启时（Standard / Paranoid）以 50% 概率改发 `PUSH_IMM8 1; SWAP; SHL; DIV`；Debug 级原样发射。

## 问题

`emit_shr` 原来只有一行 `emit_op(arithmetic::SHR)`：**SHR 完全不参与指令替换**。反编译时看到的就是一条语义直白的逻辑右移，与周围被 De Morgan / 加减重写打散的代码形成鲜明对比。

（准确的现状：没有替换的算术指令不止 SHR —— `MUL`、`DIV`、`MOD`、`SHL` 同样直发。但 SHR 有数学上干净的等价式，其它几条没有，见「后果」。）

## 决策

替换开启时按 50% 概率（复用既有的 `Substitution::should_substitute()`，与 AND/INC/NOT 同一门槛）改发：

```
PUSH_IMM8 1     ; 栈: [x, n, 1]
SWAP            ;     [x, 1, n]
SHL             ;     [x, 1<<n]
DIV             ;     [x / (1<<n)]
```

**等价性证明**：除数是 2 的幂时，无符号除法与逻辑右移逐位相同 —— 商等于把被除数右移 log2(除数) 位、高位补 0。移位量边界也一致：`SHL` 的移位量自带「按 64 取模」语义（与 `SHR` 相同），所以 `n ≥ 64` 时 `1 << n` 在 VM 里就是 `1`，`x / 1 == x`，与 `x >> (n & 63)` 逐值相同。除数永远不为 0（`1<<k` 最小是 1），不会落到「除零得 0」的分支。

**栈账与轨迹**：这条替换走 `emit_op` 逐条发射，而不是像 `IncSubstitution` 那样直写 `bytecode.push`。好处是 `emit_op` 统一按 `stackcheck::opcode_stack_effect` 记账并写轨迹 —— 替换序列的净栈效果 `+1 +0 −1 −1 = −1` 与原 SHR 相同，不会出现「直写段漏记账」那类历史问题（本仓为此吃过三次亏）。

## 备选方案

- **替换成 `x / 2`（只处理 n=1 的特例）**：被否。移位量是运行时值，特例化只能覆盖一小部分，且会让字节码出现「有时是除法、有时是移位」的不一致形态，反而更容易被模式识别。
- **用 `SAR` 等价式覆盖算术右移**：被否，见「后果」—— 数学上不成立。
- **换成「`SHR` 拆成多条 `SHL`/`ADD` 的模拟长除法」**：被否。对动态移位量要么不成立，要么膨胀十几条指令，性价比远差于「造 2^n 再除」。
- **把融合形态 `SHR_REG_IMM` 也回退成被替换的栈式序列**：本次不做，理由见「后果」。

## 后果

- 栈式 SHR 的字节码不再出现原指令。实测（`AEGIS_DUMP=1 cargo test --test expr_semantics_parity`）在两处点位看到 `02 PUSH_IMM8 → 06 SWAP → 26 SHL → 46 DIV` 的完整序列。
- 语义不变：`tests/signed_shift.rs`（含 `u64` 不受影响、移位量按 64 取模）、`tests/division.rs`、`tests/loops.rs` 全绿；宏单测 94 项全绿。
- 两个门槛用单测钉住：`shr_substitution_disabled_never_substitutes`（Debug 级 64 次全 false）、`shr_substitution_varies_when_enabled`（64 个 seed 下两种结果都出现，防「恒真/没接上」）。

**仍然存在的缺口（本轮未闭，逐条给理由）**：

1. **融合形态 `SHR_REG_IMM`（0xA3）/ `SHR_REG_REG`（0xA2）不参与替换。** 实测最常见的 `x >> 1` 就走 `SHR_REG_IMM`，所以「SHR 已全部被替换」是假的。把它们换成栈式序列意味着放弃融合：本仓此前对 `+1` 的同类实验实测回退代价 `sum +94.8%`、`arith +13.9%`、`branchit +8.0%`，一刀切不可取。正确的下一步是**按等级分档**（Paranoid 才回退，门的条件形如 `imm == 1 && self.mba_enabled`），那是一次独立的、需要 ABBA 实测的改动。
2. **`SAR`（算术右移）无法用除法替换。** `IDIV` 是向零截断，`SAR` 是向下取整：`-7 >> 1 == -4`，而 `-7 / 2 == -3`，负数奇数上系统性差 1。没有短等价序列（要补符号位就得先判符号，再拼掩码）。这条只能靠 build 期的 **handler 变异**（每个构建换一种等价实现）覆盖，不是字节码层的替换。
3. **`MUL` / `DIV` / `MOD` / `SHL` 同样没有替换**（本次只动了 SHR）。`MUL` 没有更省指令的等价式；`DIV`/`MOD` 同理；`SHL` 可以照本决策做「`x << n` = `x * (1<<n)`」，但那是同一处机制的下一次改动，留作单独开题。
