# 决策记录: 快速调试工具

Status: accepted — 阶段一（运行期观测）与阶段二（编译期槽位审计）均已落地。

## 问题

定位「某个 seed 下函数返回 0 / 循环只跑一轮」这类 bug 时，时间几乎全部不在修，而在**每一轮
观测都要重编译、每一轮验收都要跑全量**。具体卡点（实测）：

1. **宏的 dump 是编译期开关**：`AEGIS_DUMP` 在宏展开时读环境变量，cargo 不会因为环境变量变化
   重新展开，必须 `touch` 宏源码或测试文件强制重展开，一轮 ≈ 40 秒。
2. **外部保存的 opcode 表会与当前构建错配**：把 `target/.anticheat_opcode_table` 存下来离线解码，
   只要之后又构建过一次（哪怕同 key，熵池仍取 `/dev/urandom`），表就是**另一份构建**的，
   解出来的指令名是错的——据此做过一次错误推断，白查一轮。
3. **轨迹打的是裸 hex**（`op=E9`），还得自己查表才知道是哪条指令、碰了哪个槽。
4. **多 seed 验收没有工具**：seed 相关的产物 bug 单 seed 全绿毫无意义，扫 seed 只能手写 shell。
5. **全量门禁 5–6 分钟**：迭代时用它等于把等待成本乘上轮数。

## 决策

**总原则：任何一次调试都要能在「一条命令、一次编译」内拿到结论。** 覆盖本仓全部调试场景
（语义错值、产物错误、性能回归、seed 敏感性），四条硬要求：观测开关运行期生效；产物分析只
用本构建自己的表；单用例是默认路径；seed 敏感性用通过率说话。

### 阶段一：运行期观测（不改变产物语义）

1. **轨迹自带本构建的表**：`AEGIS_TRACEALL` 输出 `TRACE ip=.. raw=.. base=.. <助记符> sp=..
   r<槽>(<编码字节>) #<字面量>`；`base` 由运行时的 `OPCODE_DECODE` 现场解出，助记符用
   `opcodes::opcode_name`（`cfg` 放宽到 `debug_assertions`，release 编掉）。
2. **运行期反汇编 `AEGIS_BC=1`**：三条执行循环（`run_with_native_table` / `run` /
   `run_with_natives`）进入时调 `diag::on_enter`，把最终字节码按指令切开打印。这条替代了宏侧
   `AEGIS_DUMP` 的绝大多数用途（后者看一次就要重编译）。操作数形状由 `opcodes::operand_spec`
   （39 条，`'r'`=寄存器、数字=字节宽度）给出。
3. **诊断集中在一个模块** `src/diag.rs`（`cfg(all(debug_assertions, feature = "std"))`），只有
   两个钩子 `on_enter` / `on_instruction`；**三条循环必须全部接入**——漏一条，观测就静默失效。
4. **`scripts/dbg.sh`**：`one`（单用例）/ `bc`（反汇编）/ `trace`（逐条轨迹）/ `seeds`（多 seed
   通过率）/ `fast`（≈60 秒快门禁）/ `gate`（全量）/ `ls`（列用例）。全量必须显式 `gate`。

### 阶段二：编译期槽位审计

5. **发射期断言**：`Compiler` 维护 `allocated: [bool; 256]`，由 `slot_for`/`claim_slot` 登记；
   `emit_reg` 只允许发射「登记过的槽」或保留池 `248..=255`，否则 debug 构建直接编译失败。
   `NATIVE_READ_REG` 的 u16 偏移逐字节套同一张表，但那是**数据不是槽号**，走独立的
   `emit_encoded_byte`，不参与审计（否则误报）。
6. **变换层各自兜底**：绕开 `emit_reg` 直接写字节的层，审计看不见，必须各自有单测。
   已落地 `mba::tests::mba_register_operands_are_encoded`：用逆表核对每个
   `POP_REG`/`PUSH_REG` 操作数的**解码语义**必须是草稿槽 254/255，与 seed 无关。
   （该测试在修复前实测报红：`MBA 写入了未编码的寄存器操作数 0xff（解码为槽 23）`。）
7. **自证用例**：`emit_reg_rejects_unclaimed_slot`（未发放槽必须 panic）与
   `emit_reg_accepts_claimed_and_reserved_slots`（合法槽与 248..=255 必须放行）。

## 备选方案

- **继续用宏的 `AEGIS_DUMP` + `touch` 重展开**：零成本，但每轮 40 秒且打乱增量编译；它仍是
  「编译期逻辑流」的唯一来源，保留，但不作为主要回路。
- **离线用 Python 解析 dump + 外部表**：证明会与构建错配（除非把表与 dump 在同一轮原子存下，
  而这本身就该由工具做）。否。
- **把审计做成「遍历最终字节码」**：注入的垃圾字节会让线性遍历错位，且 MBA 之类的事后变换会
  让偏移失效，误报率高。改为「发射期断言 + 变换层单测」。否。
- **上 gdb / perf / rr**：能看到机器码但看不到 VM 的槽位语义，且更慢。保留为最后手段。
- **把全量门禁改快**：门禁慢是因为要跑全量，砍它就是降低验收强度。否。

## 后果

- 「看一眼执行流」不再需要重编译，也不再有「表属于别的构建」的坑。
- `dbg.sh seeds` 让「多 seed 全绿」成为一条命令，seed 相关的产物 bug 不会再被单 seed 门禁放行。
- 未发放的槽从「某些 seed 下静默错值」变成**编译期红灯**；绕过 `emit_reg` 的层由各自单测兜底，
  新增此类变换层时必须同时加一条同样的逆表用例。
- `src/engine.rs`、`src/opcodes.rs`、`src/diag.rs` 的改动只在 debug 构建生效，release 由 cfg 编掉。

## 风险

- 审计只在 `debug_assertions` 生效：release 构建的宏不做检查。可以接受——错值问题在 CI（debug）
  就会被拦，且检查开销不该进入用户构建。
- `emit_reg` 的断言依赖 `allocated` 被正确登记；新增「不走 `slot_for` 的发放路径」会变成误报，
  加发放路径时必须同步登记。
- `dbg.sh seeds` 每个 seed 都要重跑 build.rs 并重编译（宏展开随 seed 变），单 seed ≈ 40 秒；
  它替代不了必要的重编译，只是把「手写循环 + 人工看结果」变成一条命令。
