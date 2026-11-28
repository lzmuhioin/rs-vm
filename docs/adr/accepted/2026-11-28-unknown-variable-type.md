# 决策记录: 类型不可知显式建模，除法/取模与字段访问不再替用户猜

Status: accepted — 新增 `VarType::Unknown`；外部函数返回值不再默认「无符号 Integer」；`/ % /= %=` 与字段访问在类型不可知时报编译错误。

## 问题

`#[vm_protect]` 是属性宏，只能拿到被它修饰的那个函数体。crate 里其它函数的签名、函数体之外声明的结构体，它一律看不见。原实现对这个事实的处理是**假装知道**：

```rust
// stmt.rs::infer_type_from_expr
// Function call - might be tuple struct
Expr::Call(call) => {
    if self.struct_defs.contains_key(&func_name) { return (Struct(func_name), false); }
    (VarType::Integer, false)   // ← 外部函数一律当「无符号整数」
}
```

这带来三个后果，都由实测确认：

**1. 静默错码（最严重）**

```
let x = ret_neg();      // ret_neg() -> i64，返回 -8
(x / 2) as u64
```

未标注时按无符号除法汇编，结果 **9223372036854775804**（正确值 18446744073709551612，即 -4）。没有任何警告，VM 照常返回、照常被业务逻辑使用。

同一份源码加上标注 `let x: i64 = ...` 就正确 —— 也就是说编译器认标注、却对没标注的情况默认选了「无符号」这一侧。

**2. `/=` 和 `%=` 无条件走无符号指令**

`stmt.rs::compile_assign_op` 里 `BinOp::DivAssign(_) => self.emit_div()`，与二元 `x / y` 依据 `is_signed_expr` 选择的逻辑不一致。`let mut x: i64 = -8; x /= 2;` 同样算错。

**3. 用户最初报的那条报错离题**

```rust
let p = ret_pair(n);   // ret_pair() -> Pair
p.lo as u64
```

报 `Cannot infer struct type from variable 'p'`。真实原因有三层，一层都没说出来：

- 宏不知道 `ret_pair` 的返回类型（proc-macro 看不到它的签名）；
- 即使知道名字，`Pair` 定义在函数体外，宏没有它的字段表（`struct_defs` 只在函数体内遇到 `struct` 项时才登记）；
- 即使两者都知道，**布局也对不上**：native 返回值只有 8 字节位模式，而 VM 堆上的结构体每字段占一个 8 字节槽（`control.rs` 里 `offset += 8`），同一个 `Pair { lo: u32, hi: u32 }` 两种布局。

另外，`let p: Pair = ret_pair(n);` 里的标注也被**静默丢弃**：`detect_full_type` 遇到未知类型名时直接回退到「按初始化表达式推断」，于是用户写了类型反而被告知「推断不出」。

## 决策

**把「类型不可知」建构成一等状态，凡是需要它做决定的场合一律报错，不猜。**

1. 新增 `VarType::Unknown`。`Expr::Call` 指向外部函数时返回它（内建构造 `String::new` / `Vec::new` 等维持原有推断，不在本次范围）。
2. `Unknown` 在取值上等价于无符号 8 字节整数，所以 `+ - *`、位运算、比较**完全不受影响**——不做误伤。
3. `check_sign_known`：`/`、`%`（以及 `/=`、`%=`）在「没有任何操作数明确有符号」且「有操作数是 Unknown」时报错，并给出两种改法（标注 `u64` 或 `i64`）。
4. `infer_struct_type` / `infer_struct_type_for_assignment`：基址是 `Unknown` 时，用一条专门文案说明三种原因（含布局不一致）+ 两条改法。
5. `detect_full_type`：标注了宏看不到的名字时记成 `Unknown`（而不是丢弃标注），让报错出在真正需要类型的那一行。

报错文案统一由 `Compiler::unknown_type_msg` 生成，必须同时回答「为什么不知道」「怎么改」「原生结构体为什么不能直接用」。

## 备选方案

- **保持「默认无符号」**：被否。这是实测的静默错码，比编译错误危险得多；且 VM 用于反作弊场景，算错的结果可能直接放行或拒绝错误的对象。
- **让宏扫描整个 crate 拿到函数签名与结构体布局**：被否（本轮）。proc-macro 只能拿到自己被调用的那个 item，要跨 item 取信息就得引入 build.rs 扫描 + 元数据文件（本仓 `build_config.rs` 有先例），等于把「宏只处理收到的 token」这条边界拆掉；而且它只解决名称/布局这一层，**8 字节位模式与 8 字节/字段堆布局不兼容**这一层依然无解。真要支持原生返回结构体，需要的是值传递语义 + handle 协议，已在 `2026-11-28-native-abi-8byte-boundary.md` 里记了路线。
- **用 `#[vm_struct]` 属性宏收集布局**：被否。属性宏之间不共享状态，收集到的表传不给 `#[vm_protect]`，同样要落到 build.rs 落地文件。
- **运行期按字段名查布局**：被否。需要在 VM 里维护布局表，且字段访问会从「常量偏移 + 堆读」变成「查表 + 间接读」，与 `VarType::Struct` 现有的 `heap_load64(基址+偏移)` 语义冲突；收益是支持一个当前无人使用的场景。
- **只改报错文案，不动符号性**：被否（半修）。用户报的是报错难懂，但顺手量出来的静默错码才是真正会伤到人的那一个。

## 后果

- **破坏性变更**：未标注的外部调用结果参与 `/` `%` `/=` `%=` 现在编译报错。迁移是一行标注（`let x: u64 = ...` 或 `let x: i64 = ...`）。加减乘、位运算、比较不受影响。
- **行为修正**：`i64` 的 `x /= 2` 改为发射 `IDIV`（原来是无符号 `DIV`）。
- **报错质量**：字段访问从 `Cannot infer struct type from variable 'p'` 变成点名原因与改法的多行说明。
- **测试**：
  - 负向（编译错误）自动化：`vendor/aegis_vm_macro/src/compiler/type_infer_tests.rs` 用 `compile_function_checked` 编译源码片段并断言错误文案，6 条；
  - 正向（运行期）自动化：`tests/native_return_abi.rs` 断言 `i64` 除法/复合除法的实际值（`-8/2` 得 -4）与无符号路径不受影响；
  - 曾尝试用「统计字节码里 `IDIV`/`DIV` 出现次数」做断言，实测无效：`emit_op` 会无条件做 opcode 置换，数字节没有意义，故改为运行期断言。
- **仍存在的相邻缺口（本次未动，避免扩大范围）**：
  - `>>` 一律发射 `SHR`（逻辑移位），`i64` 的算术右移没有对应指令 —— 与标注无关，是缺 opcode；
  - `VarType::Integer` 不携带宽度，`i8/i16/i32` 的截断与符号扩展靠 `as` 显式完成；
  - 内建构造（`String::new()` 等）仍推断为 `Integer`，与本决议无关，属另一处待收敛的推断；
  - 原生函数返回结构体的真支持 —— 见 native-ABI 决议。
