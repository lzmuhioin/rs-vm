# 决策记录: MBA 草稿寄存器与临时池隔离 + 三个混淆变体全部启用

Status: accepted — 草稿寄存器挪到 254/255、表达式临时池缩到 248..=253；MBA 三个混淆变体全部参与选择，`Direct` 从 75% 降到 12.5%。

## 问题

查保护覆盖矩阵时发现两件事，一件是隐患，一件是名不副实。

**（1）草稿寄存器与临时池范围重叠。** `mba.rs` 的所有混淆变体都硬编码

```rust
output.push(opcode_encoder(stack::POP_REG));
output.push(249); // R249 = x
```

而 `compiler/mod.rs` 的表达式临时池是 `RegPool::new(248, 8)` —— **248..=255**。
也就是说 R248/R249 同时属于「MBA 草稿」和「编译器临时值」。这两个号是直接写进字节码的
操作数，编译器看不见；只要某个 `emit_add`/`emit_sub`/`emit_xor` 的发射点上池里的临时值
还活着，变体就会把它覆盖掉，表现为**算出错值、不崩溃**。

`expr.rs` 里那句注释「临时寄存器从池里取（240..=247）」是过期的，代码实际用的是 248 起。

**（2）MBA 名义上是 Paranoid 的主力混淆，实际只放行一小部分。** 三个 `select_*_variant`
都是 `next_random() % 8` 里只有两个分支指向混淆变体，其余六个落 `Direct`：
**75% 的 ADD/SUB/XOR 在 Paranoid 下是明文指令**。同时 `AddVariant::DoubleOrMinusXor`、
`SubVariant::MaskedDifference`、`XorVariant::MaskedOr` 三个变体**从未被任何选择器选中**
——是死代码，也从未被任何用例执行过。

## 决策

1. **草稿寄存器独立成常量并挪到 254/255**，表达式临时池上界压到 253（深度 8 → 6）。
   池变浅的代价是「极深嵌套时提前回退栈式求值」——慢一点，但语义不变；池空本来就是
   优雅回退，不是错误。
2. **三个混淆变体全部参与选择**，`Direct` 降到 12.5%（`% 8` 里的 `7`）。
   直发原指令对反汇编者是最友好的形态，Paranoid 档不该有 3/4 的算术是明文。

## 证据

**隐患是否可触发**：写了 `tests/mba_scratch_hazard.rs`，8 种「左操作数占住临时寄存器、
右操作数回退栈式发射」的嵌套形状 × 8 组边界值（含 `u64::MAX`、最高位、全零）在 Paranoid 下
逐值对拍原生孪生体，**未复现**覆盖。所以这是一处**结构性重叠**而非随手可触发的现成 bug；
修它的理由是范围重叠客观存在、且症状是静默错值——按「安全优先」不留这种隐患。

**启用变体的代价**：同一份源码（7 个 Paranoid 函数）在两种选择器下的**原始字节码长度**
（`AEGIS_DUMP` 的 `POLY` 行，polymorphism 之前）：

| 函数 | 旧选择器 | 新选择器 | 差 |
|---|---|---|---|
| `sub_chain` | 38 | 59 | **+55%** |
| `add_of_products` | 41 | 41 | 0 |
| `and_then_add` | 41 | 41 | 0 |
| `nested` | 64 | 64 | 0 |
| `mul_by_sum` | 41 | 41 | 0 |
| `xor_then_add` | 41 | 41 | 0 |
| `shift_plus_add` | 57 | 57 | 0 |

**七个函数里只有一个变了。** 这不是选择器没生效，而是暴露了更根本的问题：
简单的 `a + b` 走的是寄存器/融合形态（`ADD_REG_REG`、`ADD_REG_IMM`），
**根本不经过 `emit_add`**，MBA 连被调用的机会都没有。所以「把 MBA 的 Direct 调低」
在真实代码上几乎没有覆盖面变化——真正的缺口是可达性，不是分配比例。

## 备选方案

- **给 MBA 变体加保存/恢复（压栈保存 R248/R249）**：能彻底消除重叠，但每个变体多 4 条指令，
  且要重新核对净栈效果；池缩到 253 是零指令代价的方案。
- **`Direct` 直接降到 0**：`AddVariant::Direct` 会变成「从未构造的变体」，触发 `dead_code` 告警
  （本仓 clippy 是 `-D warnings`）；12.5% 既保住可读的兜底路径，也把明文压到个位数。
- **不动，只在决议里记隐患**：症状是静默错值，不接受。

## 后果

- 表达式临时池深度 8 → 6。嵌套极深的表达式会更早回退栈式求值（语义不变、慢一点）。
- Paranoid 下真正走 MBA 的算术，明文率从 75% 降到 12.5%；三个此前是死代码的变体开始被发射，
  由 `tests/mba_scratch_hazard.rs`、`tests/division.rs`、`tests/expr_semantics_parity.rs`、
  `tests/vm_workloads_parity.rs` 一起守着正确性。
- 宏单测新增 `all_obfuscated_variants_reachable_direct_is_rare`：8000 次抽样断言
  `Direct < 20%` 且三个混淆变体各占 ≥5%。谁把 Direct 调回 75% 或漏掉一个分支，这条立刻红。
- **已确认的下一步（本篇不做）**：融合形态与寄存器形态绕过**全部**保护层（既不过 MBA 也不过
  `Substitution`）。真实形状的 Paranoid 代码里这一类占 10.9%（460 条指令的普查：
  `ADD_REG_IMM` 2.4% / `MOV_REG` 2.2% / `NATIVE_READ_REG` 1.5% / `CMP_REG_REG_JCC` 1.3% /
  `ADD_REG_REG` 1.3% / `XOR_REG_REG` 0.9% / `AND_REG_IMM` 0.9% / `XOR_REG_IMM` 0.2% /
  `SHR_REG_IMM` 0.2%）。`SHR_REG_IMM` 已在上一轮按 Paranoid 分档回退，其余形态仍是明文。
