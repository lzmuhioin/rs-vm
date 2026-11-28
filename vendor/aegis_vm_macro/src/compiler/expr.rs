//! Expression Compilation
//!
//! Main dispatcher for compiling all expression types.
//! Delegates to specialized modules (literal, array, method, cast, control).

use syn::{Expr, BinOp, UnOp};
use super::{Compiler, CompileError, VarLocation};
use crate::opcodes::control;

impl Compiler {
    /// Compile any expression (result pushed to stack)
    ///
    /// 调用约定：净 +1（正好给调用方留一个值）。编译期栈平衡断言打开时，
    /// 这里顺带核对这条约定——见 `compiler/stackcheck.rs` 的说明。
    pub(crate) fn compile_expr(&mut self, expr: &Expr) -> Result<(), CompileError> {
        let before = self.stack_depth;
        let was_reachable = self.stack_reachable;
        self.compile_expr_inner(expr)?;
        // 只在「这条路径会被执行到」时查：`return` / `break` 之后的线性代码是死代码，
        // 栈账从跳转那一刻起就没有意义了。
        if self.stack_check && was_reachable && self.stack_reachable {
            self.stack_check_expr(expr, before);
        }
        Ok(())
    }

    /// 真正的表达式分发（`compile_expr` 只负责外面的栈账核对）。
    fn compile_expr_inner(&mut self, expr: &Expr) -> Result<(), CompileError> {
        match expr {
            // =========================================================
            // Literals (int, bool, string, char, byte)
            // =========================================================
            Expr::Lit(lit) => {
                self.compile_literal(&lit.lit)?;
            }

            // =========================================================
            // Variable reference (or unit struct instantiation)
            // =========================================================
            Expr::Path(path) => {
                if path.path.segments.len() == 1 {
                    let name = path.path.segments[0].ident.to_string();

                    // Check if this is a unit struct instantiation (e.g., `let m = Marker;`)
                    if let Some(struct_def) = self.struct_defs.get(&name) {
                        if struct_def.size == 0 {
                            // Unit struct - just push 0 as sentinel value
                            self.emit_zero();
                            return Ok(());
                        } else {
                            // Non-unit struct requires braces
                            return Err(CompileError(format!(
                                "Non-unit struct '{}' requires braces for instantiation", name
                            )));
                        }
                    }

                    match self.get_var_location(&name) {
                        Some(VarLocation::InputOffset(offset)) => {
                            self.emit_native_read(offset as u16);
                        }
                        Some(VarLocation::Register(reg)) => {
                            self.emit_push_reg(reg);
                        }
                        Some(VarLocation::Array(reg, _)) | Some(VarLocation::String(reg)) => {
                            self.emit_push_reg(reg);
                        }
                        None => {
                            return Err(CompileError(format!("Unknown variable: {}", name)));
                        }
                    }
                } else if path.path.segments.len() == 2 {
                    // Handle type constants like u64::MAX, i64::MIN, etc.
                    let type_name = path.path.segments[0].ident.to_string();
                    let const_name = path.path.segments[1].ident.to_string();

                    let value = match (type_name.as_str(), const_name.as_str()) {
                        // Unsigned MAX values
                        ("u8", "MAX") => u8::MAX as u64,
                        ("u16", "MAX") => u16::MAX as u64,
                        ("u32", "MAX") => u32::MAX as u64,
                        ("u64", "MAX") => u64::MAX,
                        ("usize", "MAX") => usize::MAX as u64,
                        // Unsigned MIN values (all 0)
                        ("u8", "MIN") | ("u16", "MIN") | ("u32", "MIN") |
                        ("u64", "MIN") | ("usize", "MIN") => 0,
                        // Signed MAX values
                        ("i8", "MAX") => i8::MAX as u64,
                        ("i16", "MAX") => i16::MAX as u64,
                        ("i32", "MAX") => i32::MAX as u64,
                        ("i64", "MAX") => i64::MAX as u64,
                        ("isize", "MAX") => isize::MAX as u64,
                        // Signed MIN values (as two's complement)
                        ("i8", "MIN") => i8::MIN as i64 as u64,
                        ("i16", "MIN") => i16::MIN as i64 as u64,
                        ("i32", "MIN") => i32::MIN as i64 as u64,
                        ("i64", "MIN") => i64::MIN as u64,
                        ("isize", "MIN") => isize::MIN as i64 as u64,
                        // BITS constants
                        ("u8", "BITS") | ("i8", "BITS") => 8,
                        ("u16", "BITS") | ("i16", "BITS") => 16,
                        ("u32", "BITS") | ("i32", "BITS") => 32,
                        ("u64", "BITS") | ("i64", "BITS") => 64,
                        ("usize", "BITS") | ("isize", "BITS") => std::mem::size_of::<usize>() as u64 * 8,
                        _ => {
                            return Err(CompileError(format!(
                                "Unsupported type constant: {}::{}", type_name, const_name
                            )));
                        }
                    };

                    self.emit_constant(value);
                } else {
                    return Err(CompileError("Complex paths not supported".to_string()));
                }
            }

            // =========================================================
            // Binary operations
            // =========================================================
            Expr::Binary(binary) => {
                // 寄存器快路径：两侧都是简单操作数（变量或整数常量）且运算符受支持时，
                // 求值全程走寄存器，只把结果压栈一次交给调用方。
                // 这样 `x + y` 不再把两个操作数各压一次栈。
                if !self.reg_fastpath_disabled
                    && matches!(
                        binary.op,
                        BinOp::Add(_)
                            | BinOp::Mul(_)
                            | BinOp::BitXor(_)
                            | BinOp::Shr(_)
                            | BinOp::BitAnd(_)
                    )
                {
                    // 递归形态也走寄存器：compile_expr_to_reg 自己会用临时寄存器
                    // 处理子表达式，避免中间结果经栈中转。
                    let sl = supported(&binary.left);
                    let sr = supported(&binary.right);
                    if std::env::var_os("AEGIS_REGDBG").is_some() {
                        eprintln!(
                            "REGDBG op={:?} left_supported={} right_supported={}",
                            std::mem::discriminant(&binary.op),
                            sl,
                            sr
                        );
                    }
                    if sl && sr {
                        // 临时寄存器从池里取（240..=247，与变量区 0..=239 不相交），
                        // 守卫在作用域结束时自动归还；池空就回退栈式求值。
                        let pool = std::rc::Rc::clone(&self.scratch);
                        let Some(guard) = crate::compiler::regs::RegGuard::acquire(&pool) else {
                            self.reg_fastpath_disabled = true;
                            let r = self.compile_expr(&Expr::Binary(binary.clone()));
                            self.reg_fastpath_disabled = false;
                            r?;
                            return Ok(());
                        };
                        let dst = guard.reg();
                        let r = self.compile_expr_to_reg(&Expr::Binary(binary.clone()), dst);
                        r?;
                        self.emit_push_reg(dst);
                        drop(guard);
                        return Ok(());
                    }
                }
                // Check for compound assignment first
                match binary.op {
                    BinOp::AddAssign(_) | BinOp::SubAssign(_) | BinOp::MulAssign(_) |
                    BinOp::DivAssign(_) | BinOp::RemAssign(_) | BinOp::BitXorAssign(_) |
                    BinOp::BitAndAssign(_) | BinOp::BitOrAssign(_) | BinOp::ShlAssign(_) |
                    BinOp::ShrAssign(_) => {
                        self.compile_assign_op(&binary.left, &binary.op, &binary.right)?;
                        self.emit_zero();  // Assignment produces unit
                        return Ok(());
                    }
                    _ => {}
                }

                // Compile operands
                //
                // 这两个操作数是由 emit_xxx 从栈上取值的，快路径如果把结果留在寄存器里
                // 就会和栈式约定冲突（实测 `x >> (shift + 1)` 返回未移位的原值）。
                // 所以给操作数编译加一层「栈操作数」标记，快路径见到它就让路。
                self.stack_operand_depth += 1;
                let left_res = self.compile_expr(&binary.left);
                let right_res = if left_res.is_ok() {
                    self.compile_expr(&binary.right)
                } else {
                    Ok(())
                };
                self.stack_operand_depth -= 1;
                left_res?;
                right_res?;

                // 除法/取模要选 IDIV/DIV，右移要选 SAR/SHR —— 都依赖「是否有符号」，
                // 类型不可知时一律不许猜（见 check_sign_known）
                if matches!(binary.op, BinOp::Div(_) | BinOp::Rem(_) | BinOp::Shr(_)) {
                    self.check_sign_known(&[&binary.left, &binary.right])?;
                }

                // Check if operands are signed for division
                let use_signed = self.is_signed_expr(&binary.left) || self.is_signed_expr(&binary.right);

                // Apply operation
                match binary.op {
                    // Arithmetic
                    BinOp::Add(_) => self.emit_add(),
                    BinOp::Sub(_) => self.emit_sub(),
                    BinOp::Mul(_) => self.emit_mul(),
                    BinOp::Div(_) => {
                        if use_signed {
                            self.emit_idiv();
                        } else {
                            self.emit_div();
                        }
                    }
                    BinOp::Rem(_) => {
                        if use_signed {
                            self.emit_imod();
                        } else {
                            self.emit_mod();
                        }
                    }

                    // Bitwise
                    BinOp::BitXor(_) => self.emit_xor(),
                    BinOp::BitAnd(_) => self.emit_and(),
                    BinOp::BitOr(_) => self.emit_or(),
                    BinOp::Shl(_) => self.emit_shl(),
                    BinOp::Shr(_) => {
                        // i64 的 >> 是算术移位（高位补符号位）。用 SHR（逻辑移位）处理
                        // `-8 >> 1` 会得到 9223372036854775804 而不是 -4，且毫无提示。
                        if use_signed {
                            self.emit_sar()
                        } else {
                            self.emit_shr()
                        }
                    }

                    // Logical (same as bitwise for 0/1 values)
                    BinOp::And(_) => self.emit_and(),
                    BinOp::Or(_) => self.emit_or(),

                    // Comparisons
                    BinOp::Eq(_) => self.compile_eq()?,
                    BinOp::Ne(_) => self.compile_ne()?,
                    BinOp::Lt(_) => self.compile_lt()?,
                    BinOp::Gt(_) => self.compile_gt()?,
                    BinOp::Le(_) => self.compile_le()?,
                    BinOp::Ge(_) => self.compile_ge()?,

                    _ => return Err(CompileError(format!("Unsupported binary operator: {:?}", binary.op))),
                }
            }

            // =========================================================
            // Unary operations
            // =========================================================
            Expr::Unary(unary) => {
                self.compile_expr(&unary.expr)?;
                match unary.op {
                    UnOp::Neg(_) => {
                        // -x = 0 - x
                        self.emit_zero();
                        self.emit_swap();
                        self.emit_sub();
                    }
                    UnOp::Not(_) => {
                        // Check if operand is boolean type
                        let is_bool = self.is_bool_expr(&unary.expr);
                        if is_bool {
                            // For booleans: !x = (x == 0) -> 1 if x==0, 0 otherwise
                            // Implemented as: 1 - (x != 0) = 1 - (x & 1) for safe bool
                            // Or simply: x XOR 1 (flips lowest bit)
                            self.emit_constant(1);
                            self.emit_xor();
                        } else {
                            // For integers: !x = bitwise NOT
                            self.emit_not();
                        }
                    }
                    UnOp::Deref(_) => {
                        // *x - dereference pointer (load from heap)
                        self.emit_heap_load64();
                    }
                    _ => return Err(CompileError("Unsupported unary operator".to_string())),
                }
            }

            // =========================================================
            // Type cast: expr as Type
            // =========================================================
            Expr::Cast(cast) => {
                self.compile_cast(cast)?;
            }

            // =========================================================
            // Method call: receiver.method(args)
            // =========================================================
            Expr::MethodCall(method_call) => {
                self.compile_method_call(method_call)?;
            }

            // =========================================================
            // Array literal: [1, 2, 3]
            // =========================================================
            Expr::Array(array) => {
                self.compile_array_literal(&array.elems)?;
            }

            // =========================================================
            // Array repeat: [0; 10]
            // =========================================================
            Expr::Repeat(repeat) => {
                self.compile_array_repeat(&repeat.expr, &repeat.len)?;
            }

            // =========================================================
            // Index expression: arr[i]
            // =========================================================
            Expr::Index(index) => {
                self.compile_index_expr(&index.expr, &index.index)?;
            }

            // =========================================================
            // If expression
            // =========================================================
            Expr::If(if_expr) => {
                let else_expr = if_expr.else_branch.as_ref().map(|(_, e)| e.as_ref());
                self.compile_if(&if_expr.cond, &if_expr.then_branch, else_expr)?;
            }

            // =========================================================
            // While loop
            // =========================================================
            Expr::While(while_expr) => {
                self.compile_while(&while_expr.cond, &while_expr.body)?;
            }

            // =========================================================
            // Infinite loop
            // =========================================================
            Expr::Loop(loop_expr) => {
                self.compile_loop(&loop_expr.body)?;
            }

            // =========================================================
            // For loop
            // =========================================================
            Expr::ForLoop(for_loop) => {
                self.compile_for_loop(for_loop)?;
            }

            // =========================================================
            // Break
            // =========================================================
            Expr::Break(brk) => {
                if brk.expr.is_some() {
                    return Err(CompileError("break with value not supported".to_string()));
                }
                self.compile_break()?;
                self.emit_zero();  // Placeholder value
            }

            // =========================================================
            // Continue
            // =========================================================
            Expr::Continue(_) => {
                self.compile_continue()?;
                self.emit_zero();  // Placeholder value
            }

            // =========================================================
            // Return (early return)
            // =========================================================
            Expr::Return(ret) => {
                if let Some(expr) = &ret.expr {
                    self.compile_expr(expr)?;
                } else {
                    self.emit_zero();
                }
                // Clean up ALL scopes before returning (scope 0 is function args, no cleanup needed)
                // This prevents memory leaks from early returns
                self.emit_scope_cleanup(1);
                self.emit_op(crate::opcodes::exec::HALT);
                // HALT 之后不会再有指令执行：栈账从这里断线（栈平衡断言用）
                self.stack_end_path();
            }

            // =========================================================
            // Block expression
            // =========================================================
            Expr::Block(block) => {
                self.compile_block(&block.block)?;
            }

            // =========================================================
            // Match expression
            // =========================================================
            Expr::Match(match_expr) => {
                self.compile_match(match_expr)?;
            }

            // =========================================================
            // Parenthesized expression
            // =========================================================
            Expr::Paren(paren) => {
                self.compile_expr(&paren.expr)?;
            }

            // =========================================================
            // Assignment: x = value
            // =========================================================
            Expr::Assign(assign) => {
                self.compile_assignment(&assign.left, &assign.right)?;
                self.emit_zero();  // Assignment produces unit
            }

            // =========================================================
            // Tuple: (), (a,), (a, b), (a, b, c)
            // =========================================================
            Expr::Tuple(tuple) => {
                self.compile_tuple_expr(tuple)?;
            }

            // =========================================================
            // Struct literal: Point { x: 1, y: 2 }
            // =========================================================
            Expr::Struct(expr_struct) => {
                self.compile_struct_expr(expr_struct)?;
            }

            // =========================================================
            // Field access: p.x
            // =========================================================
            Expr::Field(field_expr) => {
                self.compile_field_access(field_expr)?;
            }

            // =========================================================
            // Reference: &x, &mut x
            // =========================================================
            Expr::Reference(reference) => {
                // Get address of variable
                if let Expr::Path(path) = &*reference.expr {
                    if path.path.segments.len() == 1 {
                        let name = path.path.segments[0].ident.to_string();
                        match self.get_var_location(&name) {
                            Some(VarLocation::Array(reg, _)) | Some(VarLocation::String(reg)) => {
                                // Array/string: register holds the address already
                                self.emit_push_reg(reg);
                            }
                            _ => {
                                return Err(CompileError("Cannot take reference of non-array type".to_string()));
                            }
                        }
                    } else {
                        return Err(CompileError("Complex paths not supported".to_string()));
                    }
                } else {
                    return Err(CompileError("Can only take reference of variables".to_string()));
                }
            }

            // =========================================================
            // Range expressions (for iterators)
            // =========================================================
            Expr::Range(_) => {
                return Err(CompileError("Range expressions only supported in for loops".to_string()));
            }

            // =========================================================
            // Function call: func(args) or tuple struct: Position(0, 0)
            // =========================================================
            Expr::Call(call) => {
                // Check for built-in constructors or tuple struct first
                if let Expr::Path(path) = &*call.func {
                    let func_name = path.path.segments.iter()
                        .map(|s| s.ident.to_string())
                        .collect::<Vec<_>>()
                        .join("::");

                    match func_name.as_str() {
                        "String::new" => {
                            self.compile_string_constructor(None)?;
                            return Ok(());
                        }
                        "String::with_capacity" => {
                            if call.args.len() == 1 {
                                self.compile_expr(&call.args[0])?;
                                self.emit_str_new();
                                return Ok(());
                            }
                        }
                        "Vec::new" => {
                            self.emit_zero();      // capacity = 0
                            self.emit_constant(8); // elem_size = 8
                            self.emit_vec_new();
                            return Ok(());
                        }
                        "Vec::with_capacity" => {
                            if call.args.len() == 1 {
                                self.compile_expr(&call.args[0])?;
                                self.emit_constant(8);
                                self.emit_vec_new();
                                return Ok(());
                            }
                        }
                        _ => {
                            // Check if this is a tuple struct instantiation
                            if let Some(struct_def) = self.struct_defs.get(&func_name).cloned() {
                                // Verify it's a tuple struct (has numeric field names)
                                if struct_def.fields.first().map(|f| f.name == "0").unwrap_or(true) {
                                    self.compile_tuple_struct_expr(&func_name, &struct_def, &call.args)?;
                                    return Ok(());
                                }
                            }
                            // Fall through to native call handling
                        }
                    }
                }

                // =========================================================
                // Native Call: External function call
                // Compile arguments, register call, emit NATIVE_CALL
                // =========================================================

                // 1. Compile all arguments (push to stack in order)
                for arg in &call.args {
                    self.compile_expr(arg)?;
                }

                // 2. Register this call and get its index
                let index = self.native_collector.register_call(call)?;

                // 3. Emit NATIVE_CALL opcode
                if index > 255 {
                    return Err(CompileError("Too many native calls (max 256)".to_string()));
                }
                let arg_count = call.args.len();
                if arg_count > 255 {
                    return Err(CompileError("Too many arguments for native call (max 255)".to_string()));
                }

                self.emit_native_call(index as u8, arg_count as u8);
            }

            // =========================================================
            // Unsupported expressions
            // =========================================================
            _ => {
                return Err(CompileError(format!(
                    "Unsupported expression type: {:?}",
                    std::any::type_name_of_val(expr)
                )));
            }
        }

        Ok(())
    }

    // =========================================================================
    // Comparison Operations
    // =========================================================================

    /// Compile equality: a == b
    fn compile_eq(&mut self) -> Result<(), CompileError> {
        // XOR: if equal, result is 0
        self.emit_xor();
        // XOR 只为了置 ZF（a^b == 0 即相等），它压回来的那个异或结果是个死值，必须丢掉。
        //
        // 为什么这里非要 DROP：不丢就会给每个 `==` 在栈上留下多一格，放进 while 循环体
        // 就变成「每转一圈涨一格」——实测 n=300 时栈深 303、n=1000 直接 E03 StackOverflow。
        // 这个值没有人读（分支值由下面的 PUSH 1 / PUSH 0 负责），删掉它不改任何语义。
        // DROP 不动标志位，所以紧接着的 JNZ 照旧看 XOR 置的 ZF（注入层的假分支与 NOP
        // 也不动标志位，这一点在 substitution.rs 里是硬约束）。
        self.emit_drop();

        let else_label = self.unique_label("eq_else");
        let end_label = self.unique_label("eq_end");

        self.emit_jump(control::JNZ, &else_label);
        self.emit_constant(1);  // Equal: true
        self.emit_jump(control::JMP, &end_label);
        self.mark_label(&else_label);
        self.emit_zero();       // Not equal: false
        self.mark_label(&end_label);

        Ok(())
    }

    /// Compile inequality: a != b
    fn compile_ne(&mut self) -> Result<(), CompileError> {
        self.emit_xor();
        // 同 compile_eq：异或结果只用来置 ZF，本身是死值，不丢就每个 `!=` 漏一格栈。
        self.emit_drop();

        let else_label = self.unique_label("ne_else");
        let end_label = self.unique_label("ne_end");

        self.emit_jump(control::JZ, &else_label);
        self.emit_constant(1);  // Not equal: true
        self.emit_jump(control::JMP, &end_label);
        self.mark_label(&else_label);
        self.emit_zero();       // Equal: false
        self.mark_label(&end_label);

        Ok(())
    }

    /// Compile less than: a < b
    fn compile_lt(&mut self) -> Result<(), CompileError> {
        self.emit_cmp();
        self.emit_drop();
        self.emit_drop();

        let else_label = self.unique_label("lt_else");
        let end_label = self.unique_label("lt_end");

        self.emit_jump(control::JGE, &else_label);
        self.emit_constant(1);
        self.emit_jump(control::JMP, &end_label);
        self.mark_label(&else_label);
        self.emit_zero();
        self.mark_label(&end_label);

        Ok(())
    }

    /// Compile greater than: a > b
    fn compile_gt(&mut self) -> Result<(), CompileError> {
        self.emit_cmp();
        self.emit_drop();
        self.emit_drop();

        let else_label = self.unique_label("gt_else");
        let end_label = self.unique_label("gt_end");

        self.emit_jump(control::JLE, &else_label);
        self.emit_constant(1);
        self.emit_jump(control::JMP, &end_label);
        self.mark_label(&else_label);
        self.emit_zero();
        self.mark_label(&end_label);

        Ok(())
    }

    /// Compile less than or equal: a <= b
    fn compile_le(&mut self) -> Result<(), CompileError> {
        self.emit_cmp();
        self.emit_drop();
        self.emit_drop();

        let else_label = self.unique_label("le_else");
        let end_label = self.unique_label("le_end");

        self.emit_jump(control::JGT, &else_label);
        self.emit_constant(1);
        self.emit_jump(control::JMP, &end_label);
        self.mark_label(&else_label);
        self.emit_zero();
        self.mark_label(&end_label);

        Ok(())
    }

    /// Compile greater than or equal: a >= b
    fn compile_ge(&mut self) -> Result<(), CompileError> {
        self.emit_cmp();
        self.emit_drop();
        self.emit_drop();

        let else_label = self.unique_label("ge_else");
        let end_label = self.unique_label("ge_end");

        self.emit_jump(control::JLT, &else_label);
        self.emit_constant(1);
        self.emit_jump(control::JMP, &end_label);
        self.mark_label(&else_label);
        self.emit_zero();
        self.mark_label(&end_label);

        Ok(())
    }

    /// Check if an expression is signed (i8, i16, i32, i64)
    pub(crate) fn is_signed_expr(&self, expr: &Expr) -> bool {
        match expr {
            // Variable reference - check if marked as signed
            Expr::Path(path) => {
                if path.path.segments.len() == 1 {
                    let name = path.path.segments[0].ident.to_string();
                    self.is_var_signed(&name)
                } else {
                    false
                }
            }
            // Cast to signed type
            Expr::Cast(cast) => {
                if let syn::Type::Path(type_path) = &*cast.ty {
                    if let Some(segment) = type_path.path.segments.last() {
                        let type_name = segment.ident.to_string();
                        matches!(type_name.as_str(), "i8" | "i16" | "i32" | "i64" | "isize")
                    } else {
                        false
                    }
                } else {
                    false
                }
            }
            // Unary negation implies signed
            Expr::Unary(unary) => {
                matches!(unary.op, syn::UnOp::Neg(_))
            }
            // Parenthesized - check inner
            Expr::Paren(paren) => self.is_signed_expr(&paren.expr),
            // Negative literals
            Expr::Lit(lit) => {
                matches!(&lit.lit, syn::Lit::Int(i) if i.suffix() == "i8" || i.suffix() == "i16" || i.suffix() == "i32" || i.suffix() == "i64" || i.suffix() == "isize")
            }
            _ => false,
        }
    }

    /// 类型不可知时的统一文案。
    ///
    /// 两处会用到：字段访问（要算字段偏移）和除法/取模（要选 IDIV 还是 DIV）。
    fn unknown_type_msg(name: &str, action: &str) -> String {
        format!(
            "无法{action}：宏不知道 `{name}` 的类型。\n\
             两种常见原因：\n  \
             1) `{name}` 的值来自外部函数调用 —— proc-macro 只看到 #[vm_protect] 修饰的函数体，\
             看不到那个函数的签名；\n  \
             2) `{name}` 标注了一个宏看不到定义的类型（结构体声明在受保护函数体之外）。\n\
             改法：让原生函数返回标量并标注，例如 `let {name}: u64 = ...;`（无符号）\
             或 `let {name}: i64 = ...;`（有符号）；结构体则要声明在受保护函数体内。\n\
             注意：原生函数返回的结构体不能直接当 VM 结构体用 —— 64 位返回值通道只传 8 字节位模式，\
             而 VM 堆上的结构体每个字段占 8 字节，两者布局不同，所以要么返回标量，\
             要么把结构体构造写进受保护函数体。"
        )
    }

    /// 若表达式最终指向一个类型不可知的变量，返回变量名。
    fn unknown_var(&self, expr: &Expr) -> Option<String> {
        match expr {
            Expr::Path(path) if path.path.segments.len() == 1 => {
                let name = path.path.segments[0].ident.to_string();
                matches!(self.get_var_type(&name), Some(super::VarType::Unknown)).then_some(name)
            }
            Expr::Paren(paren) => self.unknown_var(&paren.expr),
            _ => None,
        }
    }

    /// 除法/取模要在 IDIV 与 DIV 之间选一个，类型不可知时不许猜。
    ///
    /// 猜错了没有任何提示，结果是错的：`-8 / 2` 按无符号算得 9223372036854775804。
    pub(crate) fn check_sign_known(&self, operands: &[&Expr]) -> Result<(), CompileError> {
        if operands.iter().any(|e| self.is_signed_expr(e)) {
            return Ok(()); // 任一操作数明确有符号，就按有符号算
        }
        for e in operands {
            if let Some(name) = self.unknown_var(e) {
                return Err(CompileError(Self::unknown_type_msg(
                    &name,
                    "确定除/模运算是否按有符号计算",
                )));
            }
        }
        Ok(())
    }

    // =========================================================================
    // Struct Operations
    // =========================================================================

    /// Compile struct literal expression: Point { x: 1, y: 2 } or Point { x, y } or Point { x: 1, ..base }
    fn compile_struct_expr(&mut self, expr_struct: &syn::ExprStruct) -> Result<(), CompileError> {
        // Get struct name
        let struct_name = expr_struct.path.segments.iter()
            .map(|s| s.ident.to_string())
            .collect::<Vec<_>>()
            .join("::");

        // Look up struct definition
        let struct_def = self.struct_defs.get(&struct_name)
            .ok_or_else(|| CompileError(format!("Unknown struct: {}", struct_name)))?
            .clone();

        // Handle zero-sized structs (unit structs)
        if struct_def.size == 0 {
            // Just return 0 as a sentinel value for unit structs
            self.emit_zero();
            return Ok(());
        }

        // Allocate memory: push size, call HEAP_ALLOC
        self.emit_constant(struct_def.size as u64);
        self.emit_heap_alloc();

        // Stack now has: [struct_addr]
        // Store in temp register to preserve across field writes
        let temp_reg = self.next_local_reg;
        self.next_local_reg += 1;
        self.emit_dup();  // Keep address on stack for return
        self.emit_pop_reg(temp_reg);

        // Collect explicitly specified field names
        let mut specified_fields: std::collections::HashSet<String> = std::collections::HashSet::new();

        // Write each explicitly specified field
        for field_value in &expr_struct.fields {
            let field_name = match &field_value.member {
                syn::Member::Named(ident) => ident.to_string(),
                syn::Member::Unnamed(index) => index.index.to_string(),
            };

            specified_fields.insert(field_name.clone());

            let offset = struct_def.get_field_offset(&field_name)
                .ok_or_else(|| CompileError(format!("Unknown field: {}.{}", struct_name, field_name)))?;

            // Push base address + offset
            self.emit_push_reg(temp_reg);
            if offset > 0 {
                self.emit_constant(offset as u64);
                self.emit_add();
            }

            // Compile field value (handles shorthand like Point { x, y } where x means x: x)
            self.compile_expr(&field_value.expr)?;

            // Store: [addr, value] -> []
            self.emit_heap_store64();
        }

        // Handle functional update syntax: Point { x: 1, ..base }
        if let Some(rest) = &expr_struct.rest {
            // Compile base expression (pushes base struct address)
            self.compile_expr(rest)?;
            let base_reg = self.next_local_reg;
            self.next_local_reg += 1;
            self.emit_pop_reg(base_reg);

            // Copy unspecified fields from base
            for field_def in &struct_def.fields {
                if !specified_fields.contains(&field_def.name) {
                    // Load value from base struct
                    self.emit_push_reg(base_reg);
                    if field_def.offset > 0 {
                        self.emit_constant(field_def.offset as u64);
                        self.emit_add();
                    }
                    self.emit_heap_load64();

                    // Store to new struct
                    let value_reg = self.next_local_reg;
                    self.next_local_reg += 1;
                    self.emit_pop_reg(value_reg);

                    self.emit_push_reg(temp_reg);
                    if field_def.offset > 0 {
                        self.emit_constant(field_def.offset as u64);
                        self.emit_add();
                    }
                    self.emit_push_reg(value_reg);
                    self.emit_heap_store64();
                }
            }
        }

        // struct address is already on stack from the DUP earlier

        Ok(())
    }

    /// Compile tuple struct expression: Position(0, 0, 0)
    fn compile_tuple_struct_expr(&mut self, struct_name: &str, struct_def: &super::StructDef, args: &syn::punctuated::Punctuated<Expr, syn::token::Comma>) -> Result<(), CompileError> {
        // Handle zero-sized tuple structs
        if struct_def.size == 0 {
            self.emit_zero();
            return Ok(());
        }

        // Verify argument count matches field count
        if args.len() != struct_def.fields.len() {
            return Err(CompileError(format!(
                "Tuple struct {} expects {} fields, got {}",
                struct_name, struct_def.fields.len(), args.len()
            )));
        }

        // Allocate memory
        self.emit_constant(struct_def.size as u64);
        self.emit_heap_alloc();

        // Store in temp register
        let temp_reg = self.next_local_reg;
        self.next_local_reg += 1;
        self.emit_dup();
        self.emit_pop_reg(temp_reg);

        // Write each field by position
        for (i, arg) in args.iter().enumerate() {
            let offset = i * 8;

            // Push base address + offset
            self.emit_push_reg(temp_reg);
            if offset > 0 {
                self.emit_constant(offset as u64);
                self.emit_add();
            }

            // Compile argument value
            self.compile_expr(arg)?;

            // Store
            self.emit_heap_store64();
        }

        Ok(())
    }

    /// Compile field access expression: p.x or tuple.0
    fn compile_field_access(&mut self, field_expr: &syn::ExprField) -> Result<(), CompileError> {
        // Check if this is tuple indexing (t.0, t.1, etc.)
        if let syn::Member::Unnamed(index) = &field_expr.member {
            // Try to detect if base is a tuple
            if self.is_tuple_expr(&field_expr.base) {
                return self.compile_tuple_index(field_expr, index.index as usize);
            }
        }

        // Compile base expression (pushes struct/tuple address)
        self.compile_expr(&field_expr.base)?;

        // Get field name
        let field_name = match &field_expr.member {
            syn::Member::Named(ident) => ident.to_string(),
            syn::Member::Unnamed(index) => index.index.to_string(),
        };

        // Determine struct type from base expression
        let struct_name = self.infer_struct_type(&field_expr.base)?;

        // Look up struct definition
        let struct_def = self.struct_defs.get(&struct_name)
            .ok_or_else(|| CompileError(format!("Unknown struct: {}", struct_name)))?;

        // Get field offset
        let offset = struct_def.get_field_offset(&field_name)
            .ok_or_else(|| CompileError(format!("Unknown field: {}.{}", struct_name, field_name)))?;

        // Add offset to base address
        if offset > 0 {
            self.emit_constant(offset as u64);
            self.emit_add();
        }

        // Load value from heap
        self.emit_heap_load64();

        Ok(())
    }

    /// Check if expression is a tuple
    fn is_tuple_expr(&self, expr: &Expr) -> bool {
        match expr {
            Expr::Path(path) => {
                if path.path.segments.len() == 1 {
                    let name = path.path.segments[0].ident.to_string();
                    matches!(self.get_var_type(&name), Some(super::VarType::Tuple(_)))
                } else {
                    false
                }
            }
            Expr::Tuple(_) => true,
            Expr::Paren(paren) => self.is_tuple_expr(&paren.expr),
            // Nested field access - check if the result type is a tuple
            Expr::Field(field) => {
                if let syn::Member::Unnamed(idx) = &field.member {
                    if let Some(elem_type) = self.get_tuple_element_type(&field.base, idx.index as usize) {
                        return matches!(elem_type, super::VarType::Tuple(_));
                    }
                }
                false
            }
            _ => false,
        }
    }

    /// Get tuple element type at given index
    fn get_tuple_element_type(&self, expr: &Expr, index: usize) -> Option<super::VarType> {
        match expr {
            Expr::Path(path) => {
                if path.path.segments.len() == 1 {
                    let name = path.path.segments[0].ident.to_string();
                    if let Some(super::VarType::Tuple(elems)) = self.get_var_type(&name) {
                        return elems.get(index).cloned();
                    }
                }
                None
            }
            Expr::Tuple(tuple) => {
                // Infer type from tuple literal element
                tuple.elems.iter().nth(index).map(|elem| self.infer_expr_type(elem))
            }
            Expr::Paren(paren) => self.get_tuple_element_type(&paren.expr, index),
            Expr::Field(field) => {
                // Nested field access: (t.0).1
                if let syn::Member::Unnamed(idx) = &field.member {
                    if let Some(super::VarType::Tuple(inner_elems)) = self.get_tuple_element_type(&field.base, idx.index as usize) {
                        return inner_elems.get(index).cloned();
                    }
                }
                None
            }
            _ => None,
        }
    }

    /// Get full tuple type from expression
    fn get_tuple_type(&self, expr: &Expr) -> Option<Vec<super::VarType>> {
        match expr {
            Expr::Path(path) => {
                if path.path.segments.len() == 1 {
                    let name = path.path.segments[0].ident.to_string();
                    if let Some(super::VarType::Tuple(elems)) = self.get_var_type(&name) {
                        return Some(elems);
                    }
                }
                None
            }
            Expr::Tuple(tuple) => {
                Some(tuple.elems.iter().map(|e| self.infer_expr_type(e)).collect())
            }
            Expr::Paren(paren) => self.get_tuple_type(&paren.expr),
            Expr::Field(field) => {
                // Nested: get the tuple element type and if it's a tuple, return its elements
                if let syn::Member::Unnamed(idx) = &field.member {
                    if let Some(super::VarType::Tuple(inner)) = self.get_tuple_element_type(&field.base, idx.index as usize) {
                        return Some(inner);
                    }
                }
                None
            }
            _ => None,
        }
    }

    /// Infer type of an expression (simplified version for tuple elements)
    fn infer_expr_type(&self, expr: &Expr) -> super::VarType {
        match expr {
            Expr::Lit(lit) => {
                match &lit.lit {
                    syn::Lit::Str(_) | syn::Lit::ByteStr(_) => super::VarType::String,
                    syn::Lit::Bool(_) => super::VarType::Bool,
                    _ => super::VarType::Integer,
                }
            }
            Expr::Path(path) => {
                if path.path.segments.len() == 1 {
                    let name = path.path.segments[0].ident.to_string();
                    self.get_var_type(&name).unwrap_or(super::VarType::Integer)
                } else {
                    super::VarType::Integer
                }
            }
            Expr::Tuple(tuple) => {
                let elems: Vec<super::VarType> = tuple.elems.iter()
                    .map(|e| self.infer_expr_type(e))
                    .collect();
                super::VarType::Tuple(elems)
            }
            Expr::Array(_) | Expr::Repeat(_) => super::VarType::Vector,
            Expr::Paren(paren) => self.infer_expr_type(&paren.expr),
            _ => super::VarType::Integer,
        }
    }

    /// Compile tuple index expression: t.0, t.1, or nested t.0.1
    fn compile_tuple_index(&mut self, field_expr: &syn::ExprField, index: usize) -> Result<(), CompileError> {
        // Get tuple type to calculate proper offset
        let tuple_type = self.get_tuple_type(&field_expr.base);

        // Compile base expression (pushes tuple address)
        self.compile_expr(&field_expr.base)?;

        // Calculate offset based on element types
        let offset = if let Some(elems) = &tuple_type {
            // Sum of aligned sizes of elements before index
            elems.iter().take(index).map(|t| t.aligned_size()).sum()
        } else {
            // Fallback to 8 bytes per element
            index * 8
        };

        // Add offset to base address
        if offset > 0 {
            self.emit_constant(offset as u64);
            self.emit_add();
        }

        // Load value from heap
        self.emit_heap_load64();

        Ok(())
    }

    /// Infer struct type from expression
    fn infer_struct_type(&self, expr: &Expr) -> Result<String, CompileError> {
        match expr {
            Expr::Path(path) => {
                if path.path.segments.len() == 1 {
                    let name = path.path.segments[0].ident.to_string();
                    match self.get_var_type(&name) {
                        Some(super::VarType::Struct(struct_name)) => return Ok(struct_name),
                        // 类型不可知时不许猜字段偏移：偏移取决于结构体布局。
                        // 用户报的正是这条路径（`let p = ret_pair(n); p.lo`），而旧文案
                        // 「Cannot infer struct type from variable 'p'」既不说明原因也不给改法。
                        Some(super::VarType::Unknown) => {
                            return Err(CompileError(Self::unknown_type_msg(&name, "访问字段")))
                        }
                        _ => {}
                    }
                }
                Err(CompileError(format!("Cannot infer struct type from variable '{}'",
                    path.path.segments.iter().map(|s| s.ident.to_string()).collect::<Vec<_>>().join("::"))))
            }
            Expr::Field(_field) => {
                // Nested field access - for now, we don't support nested structs returning struct types
                // This would need to be extended to track field types
                Err(CompileError("Nested struct field access not yet supported".to_string()))
            }
            Expr::Struct(expr_struct) => {
                // Direct struct literal - return its type
                let struct_name = expr_struct.path.segments.iter()
                    .map(|s| s.ident.to_string())
                    .collect::<Vec<_>>()
                    .join("::");
                Ok(struct_name)
            }
            Expr::Paren(paren) => {
                // Parenthesized expression - check inner
                self.infer_struct_type(&paren.expr)
            }
            _ => Err(CompileError("Cannot infer struct type from expression".to_string())),
        }
    }

    // =========================================================================
    // Tuple Operations
    // =========================================================================

    /// Compile tuple literal expression: (), (a,), (a, b), (a, b, c)
    fn compile_tuple_expr(&mut self, tuple: &syn::ExprTuple) -> Result<(), CompileError> {
        let num_elems = tuple.elems.len();

        // Empty tuple () - just return 0
        if num_elems == 0 {
            self.emit_zero();
            return Ok(());
        }

        // Allocate memory: num_elems * 8 bytes
        let size = num_elems * 8;
        self.emit_constant(size as u64);
        self.emit_heap_alloc();

        // Store in temp register to preserve across element writes
        let temp_reg = self.next_local_reg;
        self.next_local_reg += 1;
        self.emit_dup();  // Keep address on stack for return
        self.emit_pop_reg(temp_reg);

        // Write each element
        for (i, elem) in tuple.elems.iter().enumerate() {
            let offset = i * 8;

            // Push base address + offset
            self.emit_push_reg(temp_reg);
            if offset > 0 {
                self.emit_constant(offset as u64);
                self.emit_add();
            }

            // Compile element value
            self.compile_expr(elem)?;

            // Store: [addr, value] -> []
            self.emit_heap_store64();
        }

        // Tuple address is already on stack from the DUP earlier
        Ok(())
    }
}

// =============================================================================
// 寄存器目的地的算术发射（超级指令）
// =============================================================================
// 只覆盖 int 的 `+` / `*`，叶子是变量或整数字面量；其余形态一律回退到栈路径。
// 目的：把 `x = a + b` 这类赋值从 `PUSH;PUSH;OP;POP` 压成一条寄存器指令。

impl Compiler {
    /// 表达式若是变量，返回其寄存器。
    pub(crate) fn expr_var_reg(&self, expr: &Expr) -> Option<u8> {
        let Expr::Path(path) = expr else { return None };
        if path.path.segments.len() != 1 {
            return None;
        }
        let name = path.path.segments[0].ident.to_string();
        match self.get_var_location(&name) {
            Some(VarLocation::Register(reg))
            | Some(VarLocation::Array(reg, _))
            | Some(VarLocation::String(reg)) => Some(reg),
            _ => None,
        }
    }

    /// 表达式若是整数字面量，返回其值。
    fn int_lit(expr: &Expr) -> Option<u64> {
        let Expr::Lit(lit) = expr else { return None };
        let syn::Lit::Int(int_lit) = &lit.lit else { return None };
        int_lit.base10_parse::<u64>().ok()
    }

    /// 是否可以安全地「无副作用地」编译进寄存器（纯判断，不发射任何字节）。
    /// 快路径判据（与 `compile_expr` 用同一个 `supported`）。
    /// 语句层必须先过这一关：`compile_expr_to_reg` 遇到大常量会按 32 位截断却不报错，
    /// 实测让 `value_cryptor::test_many_constants_stress` 算出错值。
    pub(crate) fn reg_fastpath_supported(&self, expr: &Expr) -> bool {
        supported(expr)
    }

    /// 「全或无」的表达式→寄存器编译：成功时不产生任何栈操作，失败时字节码与计数全部回滚。
    /// 只保证「栈操作没发生」，语义合法性由 `reg_fastpath_supported` 先筛。
    pub(crate) fn try_expr_to_reg(&mut self, expr: &Expr, dst: u8) -> Option<()> {
        let mark = self.bytecode.len();
        let snapshot = crate::compiler::emit::stack_moves_split();
        // 栈账也要跟着回滚：字节码都截掉了，深度却留着「已经压过的」那几格，
        // 后面的比对就会拿一个根本没发射的深度去比。
        let saved_depth = self.stack_depth;
        let saved_reachable = self.stack_reachable;
        let saved_disabled = self.reg_fastpath_disabled;
        let result = self.compile_expr_to_reg(expr, dst);
        let after = crate::compiler::emit::stack_moves_split();
        if result.is_err() || after != snapshot {
            self.bytecode.truncate(mark);
            crate::compiler::emit::restore_stack_moves(snapshot);
            self.stack_depth = saved_depth;
            self.stack_reachable = saved_reachable;
            self.reg_fastpath_disabled = saved_disabled;
            return None;
        }
        Some(())
    }

    pub(crate) fn can_expr_to_reg(&self, expr: &Expr) -> bool {
        self.can_expr_to_reg_inner(expr, 0)
    }

    fn can_expr_to_reg_inner(&self, expr: &Expr, depth: usize) -> bool {
        if depth > 8 {
            return false;
        }
        match expr {
            Expr::Path(_) => self.expr_var_reg(expr).is_some(),
            Expr::Lit(_) => Self::int_lit(expr).is_some(),
            Expr::Binary(b) => {
                if !matches!(b.op, BinOp::Add(_) | BinOp::Mul(_)) {
                    return false;
                }
                // 右侧若是立即数，必须能塞进 u32（融合指令的编码限制）。
                if let Some(imm) = Self::int_lit(&b.right) {
                    if imm > u32::MAX as u64 {
                        return false;
                    }
                } else if self.expr_var_reg(&b.right).is_none() {
                    // 右侧要落进临时寄存器：留出余量，避免与局部变量区重叠
                    if self.next_local_reg >= 240 {
                        return false;
                    }
                    if !self.can_expr_to_reg_inner(&b.right, depth + 1) {
                        return false;
                    }
                }
                self.can_expr_to_reg_inner(&b.left, depth + 1)
            }
            _ => false,
        }
    }

    /// 把表达式编译进 `dst` 寄存器。调用前必须 `can_expr_to_reg(expr) == true`。
    pub(crate) fn compile_expr_to_reg(&mut self, expr: &Expr, dst: u8) -> Result<(), CompileError> {
        match expr {
            // 括号不改变求值，穿透即可；不穿透会把 `(a + b)` 这类最常见写法挡在寄存器路径外。
            Expr::Paren(p) => return self.compile_expr_to_reg(&p.expr, dst),
            Expr::Group(g) => return self.compile_expr_to_reg(&g.expr, dst),
            Expr::Path(_) => {
                let src = self
                    .expr_var_reg(expr)
                    .ok_or_else(|| CompileError("expr→reg: unknown variable".to_string()))?;
                if src != dst {
                    self.emit_mov_reg(dst, src);
                }
                Ok(())
            }
            Expr::Lit(_) => {
                let value = Self::int_lit(expr)
                    .ok_or_else(|| CompileError("expr→reg: non-integer literal".to_string()))?;
                self.emit_mov_imm(dst, value);
                Ok(())
            }
            Expr::Binary(b) => {
                let is_add = match b.op {
                    BinOp::Add(_) => true,
                    BinOp::Mul(_) | BinOp::BitXor(_) | BinOp::Shr(_) | BinOp::BitAnd(_) => false,
                    _ => {
                        return Err(CompileError(
                            "expr→reg: unsupported binary operator".to_string(),
                        ))
                    }
                };

                // 右侧是立即数：dst = dst ⊕ imm
                if let Some(imm) = Self::int_lit(&b.right) {
                    self.compile_expr_to_reg(&b.left, dst)?;
                    match b.op {
                        BinOp::Add(_) => self.emit_add_reg_imm(dst, imm as u32),
                        BinOp::Mul(_) => self.emit_mul_reg_imm(dst, imm as u32),
                        BinOp::Shr(_) => {
                            // 与栈式形态同一条判据：有符号走算术右移
                            if self.is_signed_expr(&b.left) {
                                self.emit_sar_reg_imm(dst, imm as u32)
                            } else {
                                self.emit_shr_reg_imm(dst, imm as u32)
                            }
                        }
                        BinOp::BitXor(_) => self.emit_xor_reg_imm(dst, imm as u32),
                        BinOp::BitAnd(_) => self.emit_and_reg_imm(dst, imm as u32),
                        // 没有对应的寄存器形态：退回栈式求值再取结果，
                        // 任何调用方都不该因为运算符不在白名单里就编译失败。
                        _ => {
                            self.reg_fastpath_disabled = true;
                            let r = self.compile_expr(expr);
                            self.reg_fastpath_disabled = false;
                            r?;
                            self.emit_pop_reg(dst);
                        }
                    }
                    return Ok(());
                }

                // 右侧是变量：dst = dst ⊕ right
                if let Some(rreg) = self.expr_var_reg(&b.right) {
                    self.compile_expr_to_reg(&b.left, dst)?;
                    match b.op {
                        BinOp::Add(_) => self.emit_add_reg_reg(dst, dst, rreg),
                        BinOp::Mul(_) => self.emit_mul_reg_reg(dst, dst, rreg),
                        BinOp::BitXor(_) => self.emit_xor_reg_reg(dst, dst, rreg),
                        BinOp::BitAnd(_) => self.emit_and_reg_reg(dst, dst, rreg),
                        _ => {
                            self.reg_fastpath_disabled = true;
                            let r = self.compile_expr(expr);
                            self.reg_fastpath_disabled = false;
                            r?;
                            self.emit_pop_reg(dst);
                        }
                    }
                    return Ok(());
                }

                // 右侧是子表达式：先算进临时寄存器，再合并
                let saved = self.next_local_reg;
                let tmp = saved;
                self.next_local_reg = saved.saturating_add(1);
                let result = self
                    .compile_expr_to_reg(&b.right, tmp)
                    .and_then(|()| self.compile_expr_to_reg(&b.left, dst))
                    .map(|()| match b.op {
                        BinOp::Add(_) => self.emit_add_reg_reg(dst, dst, tmp),
                        BinOp::Mul(_) => self.emit_mul_reg_reg(dst, dst, tmp),
                        BinOp::BitXor(_) => self.emit_xor_reg_reg(dst, dst, tmp),
                        BinOp::BitAnd(_) => self.emit_and_reg_reg(dst, dst, tmp),
                        // 这里不能有「其它情况当乘法」的兜底：
                        // 原来写的是 `if is_add { add } else { mul }`，
                        // 于是 `x >> (shift + 1)` 的右操作数是子表达式时被编成了 `x * (shift + 1)`，
                        // 实测返回 u64::MAX（应为 0x7FFF...）。
                        _ => {
                            // 同上面的回退：必须先关快路径，否则
                            // compile_expr → compile_expr_to_reg → compile_expr 无限递归（实测 SIGSEGV）
                            self.reg_fastpath_disabled = true;
                            let r = self.compile_expr(expr);
                            self.reg_fastpath_disabled = false;
                            if r.is_ok() {
                                self.emit_pop_reg(dst);
                            }
                        }
                    });
                self.next_local_reg = saved;
                result
            }
            _ => Err(CompileError("expr→reg: unsupported expression".to_string())),
        }
    }
}

fn supported(e: &Expr) -> bool {
    match e {
        Expr::Path(_) => true,
        // 立即数形态只编到 32 位：`compile_expr_to_reg` 里是
        // `emit_add_reg_imm(dst, imm as u32)`，超过 u32 的常量会被截断。
        // tests/polymorphic.rs 的 `x + 0x123456789ABCDEF0` 正是这么算错的。
        Expr::Lit(syn::ExprLit { lit: syn::Lit::Int(lit), .. }) => lit
            .base10_parse::<u64>()
            .map(|v| v <= u32::MAX as u64)
            .unwrap_or(false),
        // 必须递归判断：`(x ^ y) + (x & y)` 顶层是 Add，
        // 但子节点 ^ 和 & 是 compile_expr_to_reg 不支持的，
        // 只看顶层运算符会把这种表达式放进快路径然后编译失败。
        Expr::Binary(b) => match b.op {
            BinOp::Add(_) | BinOp::Mul(_) => {
                supported(&b.left) && supported(&b.right)
            }
            // 异或：右值是变量（寄存器形态）或 u32 以内的常量
            BinOp::BitXor(_) => {
                supported(&b.left)
                    && (matches!(&*b.right, Expr::Path(_))
                        || matches!(
                            &*b.right,
                            Expr::Lit(syn::ExprLit { lit: syn::Lit::Int(lit), .. })
                                if lit.base10_parse::<u64>().map(|v| v <= u32::MAX as u64).unwrap_or(false)
                        ))
            }
            // 与：右值是变量或 u32 以内的常量
            BinOp::BitAnd(_) => {
                supported(&b.left)
                    && (matches!(&*b.right, Expr::Path(_))
                        || matches!(
                            &*b.right,
                            Expr::Lit(syn::ExprLit { lit: syn::Lit::Int(lit), .. })
                                if lit.base10_parse::<u64>().map(|v| v <= u32::MAX as u64).unwrap_or(false)
                        ))
            }
            // 右移只有立即数形态
            BinOp::Shr(_) => {
                supported(&b.left)
                    && matches!(
                        &*b.right,
                        Expr::Lit(syn::ExprLit { lit: syn::Lit::Int(lit), .. })
                            if lit.base10_parse::<u64>().map(|v| v <= 63).unwrap_or(false)
                    )
            }
            _ => false,
        },
        // `(a + b) * (c + d)` 的子表达式在 syn 里是 Expr::Paren，
        // 不穿透括号就会把最常见的嵌套写法挡在快路径之外。
        Expr::Paren(p) => supported(&p.expr),
        Expr::Group(g) => supported(&g.expr),
        _ => false,
    }
}
