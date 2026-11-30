//! Modular AST to Bytecode Compiler
//!
//! Converts Rust expressions to VM bytecode at compile time.
//!
//! Module structure:
//! - mod.rs: Compiler struct and core infrastructure
//! - emit.rs: Bytecode emission helpers
//! - literal.rs: Literal compilation (int, bool, string)
//! - expr.rs: Expression compilation
//! - stmt.rs: Statement compilation
//! - array.rs: Array/vector operations
//! - control.rs: Control flow (if, while, loop, for)
//! - method.rs: Method call compilation (.len(), .push(), etc.)
//! - cast.rs: Type cast compilation (as i32, as u8, etc.)

pub(crate) mod emit;
mod stackcheck;
mod regs;
mod literal;
mod expr;
mod stmt;
mod array;
mod control;
mod method;
mod cast;
mod inject;
#[cfg(test)]
mod type_infer_tests;
pub mod native_call;

pub(crate) use inject::InjectLevel;

pub use native_call::NativeCallCollector;

use syn::{ItemFn, Pat, FnArg};
use std::collections::BTreeMap;
use crate::opcodes::exec;
use crate::crypto::OpcodeTable;
use crate::mba::MbaTransformer;
use crate::substitution::Substitution;
use crate::value_cryptor::ValueCryptor;

/// Compilation error
#[derive(Debug)]
pub struct CompileError(pub String);

impl std::fmt::Display for CompileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Variable type for proper method dispatch
#[allow(dead_code)] // IntegerSized reserved for future packed storage optimization
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum VarType {
    /// Integer (u8, u16, u32, u64, i8, i16, i32, i64) with optional size in bytes
    Integer,
    /// Sized integer with explicit byte size (1, 2, 4, or 8)
    IntegerSized(u8),
    /// String (heap allocated)
    String,
    /// Vector/Array (heap allocated)
    Vector,
    /// Boolean (1 byte logically, but stored as 8 bytes for alignment)
    Bool,
    /// Struct (heap allocated) - contains struct type name
    Struct(std::string::String),
    /// Tuple (heap allocated) - contains element types for proper offset calculation
    Tuple(Vec<VarType>),
    /// 类型不可知 —— 值来自外部函数调用，而 proc-macro 只看到 `#[vm_protect]`
    /// 修饰的函数体，看不到 crate 里其它函数的签名。
    ///
    /// 取值上等价于「无符号 Integer」，所以加减乘、位运算、比较都不受影响；
    /// 但两类要额外做决定的场合必须拒绝，否则会静默产出错码：
    ///   - 除法/取模：要选 `IDIV` 还是 `DIV`（实测把 `-8 / 2` 当无符号算得到 +4 量级的错值）；
    ///   - 字段访问：要算字段偏移，而偏移取决于结构体布局。
    Unknown,
}

#[allow(dead_code)] // Reserved for future packed storage optimization
impl VarType {
    /// Get the size in bytes for this type (for tuple offset calculation)
    /// All types are stored as 8 bytes for alignment, but this tracks logical size
    pub fn size_bytes(&self) -> usize {
        match self {
            VarType::Integer => 8,
            VarType::IntegerSized(size) => *size as usize,
            VarType::String => 8,  // pointer
            VarType::Vector => 8,  // pointer
            VarType::Bool => 8,    // stored as u64 for alignment
            VarType::Struct(_) => 8, // pointer
            VarType::Unknown => 8,   // 标量（或位模式），按 8 字节对待
            VarType::Tuple(elems) => {
                // Sum of all element sizes (each aligned to 8 bytes)
                elems.iter().map(|e| e.aligned_size()).sum()
            }
        }
    }

    /// Get aligned size (always 8 bytes for heap storage)
    pub fn aligned_size(&self) -> usize {
        // For now, all values are stored as 8 bytes for simplicity
        // This could be optimized later for packed storage
        8
    }

    /// Check if this type needs heap cleanup
    pub fn needs_cleanup(&self) -> bool {
        match self {
            VarType::String | VarType::Vector => true,
            VarType::Struct(_) => true, // checked separately for unit structs
            VarType::Tuple(elems) => {
                // Tuple needs cleanup if it has elements (allocated on heap)
                // or if any element needs cleanup
                !elems.is_empty() || elems.iter().any(|e| e.needs_cleanup())
            }
            _ => false,
        }
    }
}

/// Struct field definition
#[derive(Debug, Clone)]
pub(crate) struct FieldDef {
    /// Field name
    pub name: std::string::String,
    /// Byte offset from struct start
    pub offset: usize,
}

/// Struct definition for compile-time field lookup
#[derive(Debug, Clone)]
pub(crate) struct StructDef {
    /// Struct name (kept for debugging/error messages)
    #[allow(dead_code)]
    pub name: std::string::String,
    /// Fields with their offsets
    pub fields: Vec<FieldDef>,
    /// Total size in bytes
    pub size: usize,
}

impl StructDef {
    /// Get field offset by name
    pub fn get_field_offset(&self, field_name: &str) -> Option<usize> {
        self.fields.iter()
            .find(|f| f.name == field_name)
            .map(|f| f.offset)
    }
}

/// Variable information - register and type
#[derive(Debug, Clone)]
pub(crate) struct VarInfo {
    /// Register index
    pub reg: u8,
    /// Variable type
    pub var_type: VarType,
    /// Is signed (for integers)
    pub is_signed: bool,
    /// Needs heap cleanup on scope exit
    pub needs_cleanup: bool,
}

/// Variable location - either in input buffer or in a register
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub(crate) enum VarLocation {
    /// Input buffer offset (for function arguments)
    InputOffset(usize),
    /// Register index (for local variables)
    Register(u8),
    /// Array stored in register (register holds heap address)
    /// Contains: register index, element size (1, 2, 4, or 8 bytes)
    Array(u8, u8),
    /// String stored in register (register holds heap address)
    String(u8),
}

/// Loop context for break/continue support
#[derive(Debug, Clone)]
pub(crate) struct LoopContext {
    /// Label for continue (jump to condition/increment)
    pub continue_label: String,
    /// Label for break (jump past loop end)
    pub break_label: String,
    /// Scope depth when loop started (for cleanup on break/continue)
    pub scope_depth: usize,
}

/// Compiler state
pub struct Compiler {
    /// Generated bytecode
    pub(crate) bytecode: Vec<u8>,
    /// 正在给「栈式二元运算」编译操作数的层数。此层数 >0 时不许走寄存器快路径。
    pub(crate) stack_operand_depth: usize,
    /// 表达式临时寄存器池：只用 248..=253 这一段。
    /// 变量区上限是 248（`define_var_internal` 到 248 就报错），形参提升上限是 240，
    /// 所以 248 以上没有任何变量，快路径拿这里的号不会与变量撞车。
    ///
    /// **上界是 253 不是 255**：254/255 留给 `mba.rs` 的草稿寄存器
    /// （`SCRATCH_A`/`SCRATCH_B`）。MBA 变体在字节码里直接写死这两个号，
    /// 若让池也用到它们，某个 `emit_add`/`emit_sub`/`emit_xor` 发射点上
    /// 池里活着的临时值就会被静默覆盖——算出错值、不崩溃。
    pub(crate) scratch: std::rc::Rc<std::cell::RefCell<regs::RegPool>>,
    /// 栈式回退期间关掉寄存器快路径，避免 compile_expr → compile_expr_to_reg 互相递归。
    pub(crate) reg_fastpath_disabled: bool,
    /// Function argument name -> input buffer offset
    pub(crate) arg_offsets: BTreeMap<String, usize>,
    /// 标量参数在序言里读进寄存器后的映射（名字 → 寄存器）。
    pub(crate) arg_regs: BTreeMap<String, u8>,
    /// Scoped variable storage - Vec of scopes, each scope maps name -> VarInfo
    /// Innermost scope is at the end of the Vec
    pub(crate) scopes: Vec<BTreeMap<String, VarInfo>>,
    /// Legacy: Variable types for method dispatch (will be deprecated)
    pub(crate) var_types: BTreeMap<String, VarLocation>,
    /// Struct definitions for compile-time field lookup
    pub(crate) struct_defs: BTreeMap<String, StructDef>,
    /// Next available register for locals
    ///
    /// 注意：现在它只是**序号**，不是槽号——真实槽号由 `slot_perm[序号]` 给出
    /// （见 `claim_slot`）。顺序递增会让「槽号 = 声明顺序」在任何一次构建里都成立。
    pub(crate) next_local_reg: u8,
    /// 变量槽发放的 per-function 置换：序号 -> 真实槽号
    ///
    /// 248..=255 是保留区（表达式临时池 248..=253、MBA 草稿 254/255、方法参数 250/251），
    /// 不参与置换；置换只在前 248 个槽内进行。
    pub(crate) slot_perm: [u8; 256],
    /// 最后一条**经 `emit_op` 发射**的 base opcode
    ///
    /// `finalize()` 靠它判断「末尾是不是已经有 HALT」。不能用「最后一个字节等于
    /// `exec::HALT`」来判：最后一条常是 `PUSH_REG <寄存器字节>`，而这个操作数字节
    /// 完全可能恰好等于 HALT 的值（槽位置换后某些槽的编码值就是 0xFF），
    /// 于是 HALT 不再补发、函数被截断在 `PUSH_REG` 上——VM 走到代码末尾正常退出，
    /// 返回值恒为 0。实测就是这么炸的（`if_shape_bisect::t_d_nested_block`）。
    pub(crate) last_base_op: Option<u8>,
    /// Current input buffer offset for next argument
    pub(crate) next_arg_offset: usize,
    /// Label name -> bytecode offset for jumps
    pub(crate) labels: BTreeMap<String, usize>,
    /// Pending jump fixups (bytecode offset, label name)
    pub(crate) fixups: Vec<(usize, String)>,
    /// Unique label counter
    pub(crate) label_counter: usize,
    /// Stack of active loops for break/continue
    pub(crate) loop_stack: Vec<LoopContext>,
    /// Opcode encoding table
    pub(crate) opcode_table: OpcodeTable,
    /// 已发放过的寄存器槽（变量 + 表达式临时）。
    ///
    /// 只用于**编译期审计**：`emit_reg` 只允许发射这里登记过的槽或保留池（>=248）。
    /// 存在的意义：有些层会绕开 `emit_reg` 直接往字节码里写寄存器操作数（MBA 就干过，
    /// 写原始 254/255 被运行时解码成别的槽，撞上活变量 → 某些 seed 下静默错值）。
    pub(crate) allocated: std::cell::Cell<[bool; 256]>,
    /// MBA transformer
    pub(crate) mba: MbaTransformer,
    /// Enable MBA transformations
    pub(crate) mba_enabled: bool,
    /// Substitution state
    pub(crate) subst: Substitution,
    /// ValueCryptor for constant obfuscation
    pub(crate) value_cryptor: ValueCryptor,
    /// Enable heavy value encryption
    pub(crate) value_cryptor_enabled: bool,
    /// Enable opaque predicates injection
    pub(crate) opaque_predicates_enabled: bool,
    /// Native call collector for external function calls
    pub(crate) native_collector: NativeCallCollector,
    /// 编译期栈平衡断言：当前线性位置的栈深（相对函数入口，压为正、弹为负）。
    pub(crate) stack_depth: i32,
    /// 标签名 → 该落点应有的栈深（跳转发射时登记，落点时比对）。
    pub(crate) label_depth: BTreeMap<String, i32>,
    /// 标签名 → 首次落点的字节码偏移（报错时用来说清位置）。
    pub(crate) label_at: BTreeMap<String, usize>,
    /// 当前线性位置是否真的能被走到：无条件跳转/停机之后为 false，到下一个标签才恢复。
    /// 没有这一位就会把 `if` 的两个分支当成同一条路径，满屏假警报。
    pub(crate) stack_reachable: bool,
    /// 记下的第一处栈失衡；`stack_check` 打开时在函数编译末尾报成编译错误。
    pub(crate) stack_fault: Option<String>,
    /// 是否把栈失衡报成编译错误（`AEGIS_STKCHECK=1`，见 `compiler/stackcheck.rs`）。
    pub(crate) stack_check: bool,
    /// 反分析注入档位（见 `compiler/inject.rs`）。
    pub(crate) inject_level: InjectLevel,
    /// 注入用的确定性随机源（build seed ^ 函数名哈希）。
    pub(crate) inject_rng: u64,
}

impl Compiler {
    /// Create new compiler
    #[allow(dead_code)]
    pub fn new() -> Self {
        Self::with_options(false, false)
    }

    /// Create compiler with MBA transformations enabled
    #[allow(dead_code)]
    pub fn with_mba(mba_enabled: bool) -> Self {
        Self::with_options(mba_enabled, false)
    }

    /// Create compiler with full options
    pub fn with_options(mba_enabled: bool, substitution_enabled: bool) -> Self {
        let seed = crate::crypto::get_opcode_table().get_seed();

        // Start with one global scope
        let scopes = vec![BTreeMap::new()];

        Self {
            bytecode: Vec::new(),
            stack_operand_depth: 0,
            scratch: std::rc::Rc::new(std::cell::RefCell::new(regs::RegPool::new(248, 6))),
            reg_fastpath_disabled: false,
            arg_offsets: BTreeMap::new(),
            arg_regs: BTreeMap::new(),
            scopes,
            var_types: BTreeMap::new(),
            struct_defs: BTreeMap::new(),
            next_local_reg: 0,
            last_base_op: None,
            slot_perm: {
                // 恒等起步；真正洗牌在 `seed_slot_permutation`（拿到函数名之后）
                let mut perm = [0u8; 256];
                for (i, v) in perm.iter_mut().enumerate() {
                    *v = i as u8;
                }
                perm
            },
            next_arg_offset: 0,
            labels: BTreeMap::new(),
            fixups: Vec::new(),
            label_counter: 0,
            loop_stack: Vec::new(),
            opcode_table: crate::crypto::get_opcode_table(),
            allocated: std::cell::Cell::new([false; 256]),
            mba: MbaTransformer::new(seed),
            mba_enabled,
            subst: Substitution::new(seed, substitution_enabled),
            value_cryptor: ValueCryptor::new(seed),
            value_cryptor_enabled: mba_enabled,
            // Opaque predicates enabled for standard+ protection (when substitution is on)
            opaque_predicates_enabled: substitution_enabled,
            native_collector: NativeCallCollector::new(),
            stack_depth: 0,
            label_depth: BTreeMap::new(),
            label_at: BTreeMap::new(),
            stack_reachable: true,
            stack_fault: None,
            stack_check: false,
            // 默认不注入；由 `set_inject_level` 按保护档位打开（见 `compiler/inject.rs`）
            inject_level: InjectLevel::None,
            inject_rng: 0,
        }
    }

    /// Get reference to native call collector
    #[allow(dead_code)]
    pub fn native_collector(&self) -> &NativeCallCollector {
        &self.native_collector
    }

    /// Get mutable reference to native call collector
    #[allow(dead_code)]
    pub fn native_collector_mut(&mut self) -> &mut NativeCallCollector {
        &mut self.native_collector
    }

    /// Current bytecode position
    pub(crate) fn pos(&self) -> usize {
        self.bytecode.len()
    }

    /// Generate unique label
    pub(crate) fn unique_label(&mut self, prefix: &str) -> String {
        let label = format!("{}_{}", prefix, self.label_counter);
        self.label_counter += 1;
        label
    }

    /// Mark current position as label
    pub(crate) fn mark_label(&mut self, name: &str) {
        let offset = self.pos();
        self.labels.insert(name.to_string(), offset);
        // 落点同时进反汇编轨迹：不然只有相对偏移，看不出 JMP/JZ 跳到哪一条
        crate::compiler::emit::trace_label(offset, name);
        // 编译期栈平衡断言：跳转登记过期望深度的，落点时比对（见 compiler/stackcheck.rs）
        self.stack_land_label(name);
    }

    /// Register a function argument
    pub(crate) fn register_arg(&mut self, name: &str) {
        self.arg_offsets.insert(name.to_string(), self.next_arg_offset);
        self.next_arg_offset += 8;
    }

    /// 把标量参数在序言里一次性读进寄存器。
    ///
    /// 参数原本是 `InputOffset`：每次使用都发一条 `NATIVE_READ`（一次 native 调用）。
    /// 函数参数不可变，所以在入口读一次即可；寄存器快满时放弃提升，退回 `InputOffset`。
    pub(crate) fn hoist_arg(&mut self, name: &str) {
        if self.next_local_reg >= 240 {
            return;
        }
        let Some(&offset) = self.arg_offsets.get(name) else {
            return;
        };
        let reg = self.claim_slot();
        // 直接读进目标寄存器：原来是 NATIVE_READ + POP_REG，每次形参提升多两次栈操作。
        self.emit_native_read_reg(reg, offset as u16);
        self.arg_regs.insert(name.to_string(), reg);
    }

    // =========================================================================
    // Scope Management
    // =========================================================================

    /// Push a new scope (called at block entry)
    pub(crate) fn push_scope(&mut self) {
        self.scopes.push(BTreeMap::new());
    }

    /// Pop current scope and emit cleanup for heap variables
    pub(crate) fn pop_scope(&mut self) {
        if let Some(scope) = self.scopes.pop() {
            // Emit HEAP_FREE for variables that need cleanup
            for (_name, info) in scope.iter() {
                if info.needs_cleanup {
                    // Push the heap address from register, then free it
                    self.emit_push_reg(info.reg);
                    self.emit_heap_free();
                }
            }
        }
    }

    /// Get current scope depth (number of active scopes)
    pub(crate) fn current_scope_depth(&self) -> usize {
        self.scopes.len()
    }

    /// Emit cleanup code for all scopes from current down to target_depth (exclusive)
    /// Used for early exits (return, break, continue) to properly free heap memory
    ///
    /// Example: If we have scopes [global, func, loop, inner] (depth=4)
    /// and target_depth=2 (loop level), we clean up [inner, loop] -> scopes at index 3, 2
    pub(crate) fn emit_scope_cleanup(&mut self, target_depth: usize) {
        let current_depth = self.scopes.len();

        // Clean up scopes from innermost to target (exclusive)
        // We iterate backwards from current to target
        if current_depth <= target_depth {
            return; // Nothing to clean up
        }

        // First, collect all registers that need cleanup (to avoid borrow issues)
        let mut regs_to_free = Vec::new();
        for depth in (target_depth..current_depth).rev() {
            if let Some(scope) = self.scopes.get(depth) {
                for (_name, info) in scope.iter() {
                    if info.needs_cleanup {
                        regs_to_free.push(info.reg);
                    }
                }
            }
        }

        // Now emit cleanup code
        for reg in regs_to_free {
            self.emit_push_reg(reg);
            self.emit_heap_free();
        }
    }

    /// Define a variable in the current scope
    pub(crate) fn define_var(&mut self, name: &str, var_type: VarType, is_signed: bool) -> Result<u8, CompileError> {
        self.define_var_internal(name, var_type, is_signed, false)
    }

    /// Define a variable that borrows from another (no cleanup needed)
    /// Used when extracting tuple elements: let inner = t.0
    pub(crate) fn define_var_borrowed(&mut self, name: &str, var_type: VarType, is_signed: bool) -> Result<u8, CompileError> {
        self.define_var_internal(name, var_type, is_signed, true)
    }

    /// 按函数名派生本函数的槽位置换
    ///
    /// 每个函数一套：若全构建共用一套，「第 k 个声明 → 固定槽号」在一个产物里照样成立。
    /// 只洗 0..=247，保留区（248..=255）不动。
    pub(crate) fn seed_slot_permutation(&mut self, func_name: &str) {
        // FNV-1a，与 lib.rs 的 fn_id 同算法：同名函数在同一个构建里得到同一套置换
        let mut hash = 0xcbf29ce484222325u64;
        for byte in func_name.bytes() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x100000001b3);
        }
        let mut state = (crate::crypto::get_opcode_table().get_seed() ^ hash) | 1;

        let mut perm = self.slot_perm;
        for i in (1..248).rev() {
            state ^= state >> 12;
            state ^= state << 25;
            state ^= state >> 27;
            let r = state.wrapping_mul(0x2545f4914f6cdd1d);
            let j = (r as usize) % (i + 1);
            perm.swap(i, j);
        }
        self.slot_perm = perm;
    }

    /// 序号 -> 真实槽号
    #[inline]
    pub(crate) fn slot_for(&self, idx: u8) -> u8 {
        let slot = self.slot_perm[idx as usize];
        let mut a = self.allocated.get();
        a[slot as usize] = true;
        self.allocated.set(a);
        slot
    }

    /// 领一个变量槽：`next_local_reg` 只当序号用，真实槽号来自本函数置换
    #[inline]
    pub(crate) fn claim_slot(&mut self) -> u8 {
        let idx = self.next_local_reg;
        self.next_local_reg = idx.wrapping_add(1);
        self.slot_for(idx)
    }

    /// Internal variable definition
    fn define_var_internal(&mut self, name: &str, var_type: VarType, is_signed: bool, is_borrowed: bool) -> Result<u8, CompileError> {
        if self.next_local_reg >= 248 {
            return Err(CompileError("Too many local variables (max 248)".to_string()));
        }

        let reg = self.claim_slot();

        // Determine if cleanup is needed - borrowed values never need cleanup
        // Unit structs/tuples (size 0) also don't need cleanup
        let needs_cleanup = if is_borrowed {
            false
        } else {
            match &var_type {
                VarType::String | VarType::Vector => true,
                VarType::Struct(struct_name) => {
                    // Check struct size - unit structs don't need cleanup
                    self.struct_defs.get(struct_name)
                        .map(|def| def.size > 0)
                        .unwrap_or(false)
                }
                VarType::Tuple(elems) => !elems.is_empty(),  // Empty tuple () doesn't need cleanup
                _ => false,
            }
        };

        // Update legacy var_types for compatibility (using reference before move)
        match &var_type {
            VarType::String => {
                self.var_types.insert(name.to_string(), VarLocation::String(reg));
            }
            VarType::Vector => {
                self.var_types.insert(name.to_string(), VarLocation::Array(reg, 8));
            }
            _ => {
                self.var_types.insert(name.to_string(), VarLocation::Register(reg));
            }
        }

        let info = VarInfo {
            reg,
            var_type,
            is_signed,
            needs_cleanup,
        };

        // Add to current scope
        if let Some(scope) = self.scopes.last_mut() {
            scope.insert(name.to_string(), info);
        }

        Ok(reg)
    }

    /// Lookup a variable in all scopes (innermost first)
    pub(crate) fn lookup_var(&self, name: &str) -> Option<&VarInfo> {
        // Search from innermost to outermost scope
        for scope in self.scopes.iter().rev() {
            if let Some(info) = scope.get(name) {
                return Some(info);
            }
        }
        None
    }

    /// Check if a variable is signed
    pub(crate) fn is_var_signed(&self, name: &str) -> bool {
        if let Some(info) = self.lookup_var(name) {
            return info.is_signed;
        }
        false
    }

    /// Get variable type
    pub(crate) fn get_var_type(&self, name: &str) -> Option<VarType> {
        if let Some(info) = self.lookup_var(name) {
            return Some(info.var_type.clone());
        }
        None
    }

    /// Check if an expression is of boolean type
    pub(crate) fn is_bool_expr(&self, expr: &syn::Expr) -> bool {
        match expr {
            // Boolean literals
            syn::Expr::Lit(lit) => matches!(lit.lit, syn::Lit::Bool(_)),
            // Comparison operators always return bool
            syn::Expr::Binary(bin) => {
                matches!(bin.op,
                    syn::BinOp::Eq(_) | syn::BinOp::Ne(_) |
                    syn::BinOp::Lt(_) | syn::BinOp::Le(_) |
                    syn::BinOp::Gt(_) | syn::BinOp::Ge(_) |
                    syn::BinOp::And(_) | syn::BinOp::Or(_)
                )
            }
            // Variable reference - check type
            syn::Expr::Path(path) => {
                if path.path.segments.len() == 1 {
                    let name = path.path.segments[0].ident.to_string();
                    matches!(self.get_var_type(&name), Some(VarType::Bool))
                } else {
                    false
                }
            }
            // Method calls that return bool
            syn::Expr::MethodCall(mc) => {
                let method = mc.method.to_string();
                matches!(method.as_str(), "is_empty" | "contains" | "starts_with" | "ends_with" | "eq")
            }
            // Function call - we can't easily determine return type at compile time
            // The user should use explicit type annotation: let x: bool = func()
            syn::Expr::Call(_) => false,
            // Nested negation - if inner is bool, outer is bool
            syn::Expr::Unary(unary) => {
                if matches!(unary.op, syn::UnOp::Not(_)) {
                    self.is_bool_expr(&unary.expr)
                } else {
                    false
                }
            }
            // Parenthesized expression
            syn::Expr::Paren(paren) => self.is_bool_expr(&paren.expr),
            _ => false,
        }
    }

    /// Get variable location (argument or local) - uses new scope system
    pub(crate) fn get_var_location(&self, name: &str) -> Option<VarLocation> {
        // Check scopes first (innermost to outermost)
        if let Some(info) = self.lookup_var(name) {
            return match info.var_type {
                VarType::String => Some(VarLocation::String(info.reg)),
                VarType::Vector => Some(VarLocation::Array(info.reg, 8)),
                _ => Some(VarLocation::Register(info.reg)),
            };
        }
        // Check hoisted arguments (read once in the prologue)
        if let Some(&reg) = self.arg_regs.get(name) {
            return Some(VarLocation::Register(reg));
        }
        // Check arguments
        if let Some(&offset) = self.arg_offsets.get(name) {
            return Some(VarLocation::InputOffset(offset));
        }
        // Legacy fallback
        if let Some(loc) = self.var_types.get(name) {
            return Some(loc.clone());
        }
        None
    }

    /// Apply all jump fixups
    pub(crate) fn apply_fixups(&mut self) -> Result<(), CompileError> {
        for (fixup_pos, label) in &self.fixups {
            let target = self.labels.get(label)
                .ok_or_else(|| CompileError(format!("Unknown label: {}", label)))?;

            let from = fixup_pos + 2;
            let offset = (*target as isize) - (from as isize);

            if offset < i16::MIN as isize || offset > i16::MAX as isize {
                return Err(CompileError(format!("Jump offset out of range: {}", offset)));
            }

            let offset_bytes = (offset as i16).to_le_bytes();
            self.bytecode[*fixup_pos] = offset_bytes[0];
            self.bytecode[*fixup_pos + 1] = offset_bytes[1];
        }
        Ok(())
    }

    /// Extract variable name from pattern
    pub(crate) fn extract_pat_name(pat: &Pat) -> Result<String, CompileError> {
        match pat {
            Pat::Ident(pat_ident) => Ok(pat_ident.ident.to_string()),
            Pat::Type(pat_type) => Self::extract_pat_name(&pat_type.pat),
            _ => Err(CompileError("Unsupported pattern in let binding".to_string())),
        }
    }

    /// Finalize compilation
    pub(crate) fn finalize(&mut self) -> Result<Vec<u8>, CompileError> {
        self.apply_fixups()?;

        if self.last_base_op != Some(exec::HALT) {
            // paranoid 档的收尾时间戳。放在 `apply_fixups()` 之后是安全的：这条指令
            // 既无 label 也无操作数，不参与任何相对偏移计算（见 compiler/inject.rs）。
            self.inject_epilogue();
            self.emit_op(exec::HALT);
        }

        Ok(self.bytecode.clone())
    }
}

// ============================================================================
// Public API - Compile functions
// ============================================================================

/// Compile a function to bytecode (without MBA or substitution)
#[allow(dead_code)]
pub fn compile_function(func: &ItemFn) -> Result<Vec<u8>, CompileError> {
    compile_function_full(func, false, false)
}

/// Compile a function to bytecode with MBA transformations
#[allow(dead_code)]
pub fn compile_function_with_mba(func: &ItemFn) -> Result<Vec<u8>, CompileError> {
    compile_function_full(func, true, false)
}

/// Compile a function with substitution obfuscation
#[allow(dead_code)]
pub fn compile_function_with_substitution(func: &ItemFn) -> Result<Vec<u8>, CompileError> {
    compile_function_full(func, false, true)
}

/// Compile a function with full obfuscation (MBA + Substitution)
#[allow(dead_code)]
pub fn compile_function_paranoid(func: &ItemFn) -> Result<Vec<u8>, CompileError> {
    compile_function_full(func, true, true)
}

/// Compile a function with configurable options
pub fn compile_function_full(func: &ItemFn, mba_enabled: bool, substitution_enabled: bool) -> Result<Vec<u8>, CompileError> {
    let (bytecode, _) = compile_function_with_natives(
        func,
        mba_enabled,
        substitution_enabled,
        InjectLevel::None,
    )?;
    Ok(bytecode)
}

/// Compilation result including bytecode and native call info
#[allow(dead_code)]
pub struct CompileResult {
    /// Generated bytecode
    pub bytecode: Vec<u8>,
    /// Native call collector with all external function calls
    pub native_collector: NativeCallCollector,
}

/// Compile a function with configurable options, returning native call info
pub fn compile_function_with_natives(
    func: &ItemFn,
    mba_enabled: bool,
    substitution_enabled: bool,
    inject: InjectLevel,
) -> Result<(Vec<u8>, NativeCallCollector), CompileError> {
    compile_function_checked(
        func,
        mba_enabled,
        substitution_enabled,
        stack_check_from_env(),
        inject,
    )
}

/// 是否把编译期栈失衡报成编译错误：`AEGIS_STKCHECK=1` 时打开（见 `compiler/stackcheck.rs`）。
///
/// 为什么是环境变量而不是 feature：诊断要能对着**某一个**测试文件单独开
/// （`AEGIS_STKCHECK=1 cargo test --test xxx`），feature 做不到按次开关。
fn stack_check_from_env() -> bool {
    std::env::var_os("AEGIS_STKCHECK").is_some()
}

/// 编译一个函数，显式指定是否做编译期栈平衡断言（测试用这个入口，不依赖环境变量）。
pub(crate) fn compile_function_checked(
    func: &ItemFn,
    mba_enabled: bool,
    substitution_enabled: bool,
    stack_check: bool,
    inject: InjectLevel,
) -> Result<(Vec<u8>, NativeCallCollector), CompileError> {
    // AEGIS_DUMP=1 时记录逻辑指令流（含操作数），函数返回前打印。
    emit::trace_reset();
    let mut compiler = Compiler::with_options(mba_enabled, substitution_enabled);
    compiler.stack_check = stack_check;
    let func_name = func.sig.ident.to_string();
    compiler.seed_slot_permutation(&func_name);
    compiler.set_inject_level(inject, &func_name);

    // Register function arguments
    for arg in &func.sig.inputs {
        if let FnArg::Typed(pat_type) = arg {
            if let Pat::Ident(pat_ident) = &*pat_type.pat {
                let name = pat_ident.ident.to_string();
                compiler.register_arg(&name);
                if is_hoistable_arg(&pat_type.ty) {
                    compiler.hoist_arg(&name);
                }
            }
        }
    }

    // Compile function body
    // 序言注入：参数提升之后、函数体之前（每个函数至少一条，见 `compiler/inject.rs`）
    compiler.inject_prologue();
    compiler.compile_block(&func.block)?;

    // 调用约定：函数体编译完，栈上应当正好留 1 个返回值。
    // 这一步必须放在 finalize() 之前——finalize 会在末尾补一条 HALT，
    // 而 HALT 把返回值弹走（净 −1），补上之后就再也看不出原来的深度了。
    compiler.stack_expect_return_value();
    compiler.stack_finish(&func_name)?;

    let bytecode = compiler.finalize()?;

    // Extract native collector
    let native_collector = std::mem::take(&mut compiler.native_collector);

    Ok((bytecode, native_collector))
}

#[cfg(test)]
mod arg_prologue_tests {
    use super::*;
    use quote::quote;

    /// 参数作边界的 while 循环：参数应在序言里一次性读进寄存器，
    /// 循环体内不得再出现 NATIVE_READ。
    fn compile_sample() -> Vec<u8> {
        let func: syn::ItemFn = syn::parse2(quote! {
            fn sample(n: u64) -> u64 {
                let mut i = 0u64;
                while i < n {
                    i = i + 1;
                }
                i
            }
        })
        .expect("parse sample fn");
        compile_function_full(&func, false, false).expect("compile sample fn")
    }

    #[test]
    fn arg_bound_loop_bytecode_budget() {
        let code = compile_sample();
        assert!(
            code.len() <= 45,
            "参数边界循环的字节码应被压到 45 字节以内，实际 {} 字节",
            code.len()
        );
    }

    /// 粗略统计某 opcode 值在字节码里出现的次数（操作数可能误计，故断言用上界）。
    fn count_opcode(code: &[u8], op: u8) -> usize {
        code.iter().filter(|&&b| b == op).count()
    }
}

/// 只提升 8 字节标量参数；结构体/切片/引用参数仍按 `InputOffset` 走原路径。
fn is_hoistable_arg(ty: &syn::Type) -> bool {
    let syn::Type::Path(type_path) = ty else {
        return false;
    };
    let Some(segment) = type_path.path.segments.last() else {
        return false;
    };
    matches!(
        segment.ident.to_string().as_str(),
        "i8" | "i16" | "i32" | "i64" | "isize" | "u8" | "u16" | "u32" | "u64" | "usize" | "bool"
    )
}

// TDD：M1 的第一步测试。**先红后绿**——此刻编译器还是栈式求值，所以它必须失败。
#[cfg(test)]
mod regalloc_tdd {
    use super::*;
    use quote::quote;
    use syn::{parse2, ItemFn};

    fn compile_src(src: proc_macro2::TokenStream) -> Vec<u8> {
        let func: ItemFn = parse2(src).expect("测试源码应能解析成函数");
        compile_function_full(&func, false, false).expect("测试源码应能编译")
    }

    /// `x + y`：求值全程走寄存器，栈上只留下两处与表达式无关的既定动作。
    ///
    /// 实测拆解（`stack_moves_split`）：
    /// - 压栈 1 次 = 把返回值交给 `HALT`（`expr.rs:290-300`，HALT 从栈顶取值，属既有约定，M1 不改）；
    /// - 弹栈 0 次 = M3 的成果：`hoist_arg` 改用 `NATIVE_READ_REG` 直接读进寄存器，
    ///   原来这里是「NATIVE_READ + POP_REG」，每个形参两次栈操作。
    /// 所以现在的规格是 (1, 0)。
    #[test]
    fn binop_add_uses_registers_not_stack() {
        emit::reset_stack_moves();
        let _ = compile_src(quote! {
            fn add(x: u64, y: u64) -> u64 { x + y }
        });
        assert_eq!(
            emit::stack_moves_split(),
            (1, 0),
            "x + y：压栈应为 1（返回值交给 HALT），弹栈应为 0（形参直接用 NATIVE_READ_REG 读进寄存器）"
        );
    }

    /// `let` 初始化不许在栈上留残留。
    ///
    /// 曾经 `compile_local` 先无条件 `compile_expr`（值入栈），M4 快路径成功时直接 return，
    /// 那次压栈就没人弹——`let mut x = b;` 实测留下一条 `PUSH_REG`，
    /// 循环体里的 let 每轮涨一格栈（栈无限增长）。
    /// 现在快路径成功前会把那串栈式求值整体回滚，所以压弹必须成对。
    #[test]
    fn let_init_leaves_no_stack_ops() {
        emit::reset_stack_moves();
        let _ = compile_src(quote! {
            fn let_only(a: u64) -> u64 {
                let x = a;
                x
            }
        });
        // 判据是「压 − 弹 == 1」：那 1 次是返回值交给 HALT 的既有约定（与 let 无关）。
        // 曾经 let 的寄存器快路径成功时直接 return，压进去的值没人弹，差值会变成 2——
        // 循环体里的 let 每轮涨一格栈。这条用例守的就是这个差值。
        let (pushes, pops) = emit::stack_moves_split();
        assert_eq!(
            pushes.wrapping_sub(pops),
            1,
            "压/弹应只差返回值那一条（实际 {pushes}/{pops}），差更多就是栈泄漏"
        );
    }

    /// 赋值语句的「值被丢弃」路径：`a = a + b;` 不该出现任何栈搬运。
    ///
    /// 原来所有带分号的语句都编译成 `compile_expr(); DROP;`，
    /// 赋值因此先压一次结果再丢掉——实测 locals_heavy 每次调用 20 次 DUP、63 次 DROP。
    /// 改成 `compile_expr_discarded` 后赋值直接落寄存器，弹栈应为 0。
    #[test]
    fn assign_stmt_drops_no_stack_ops() {
        // 比「有赋值」与「无赋值」两版的差值，而不是绝对值：
        // `let` 本身走栈（压+弹各一条）与本次改动无关，绝对数会随 let 的实现变化，
        // 而「赋值多不多出栈操作」才是这条用例要守的性质。
        emit::reset_stack_moves();
        let _ = compile_src(quote! {
            fn only_let(x: u64, y: u64) -> u64 {
                let mut a = x;
                a
            }
        });
        let base = emit::stack_moves_split();

        emit::reset_stack_moves();
        let _ = compile_src(quote! {
            fn with_assign(x: u64, y: u64) -> u64 {
                let mut a = x;
                a = a + y;
                a
            }
        });
        let with = emit::stack_moves_split();

        assert_eq!(
            with, base,
            "赋值语句不该引入任何栈操作（有赋值 {with:?} vs 无赋值 {base:?}）"
        );
    }

    /// `(a + b) * (c + d)`：中间值全部走寄存器，栈上同样只剩返回值与四个实参的 prologue。
    #[test]
    fn nested_binop_uses_registers_not_stack() {
        emit::reset_stack_moves();
        let _ = compile_src(quote! {
            fn calc(a: u64, b: u64, c: u64, d: u64) -> u64 { (a + b) * (c + d) }
        });
        assert_eq!(
            emit::stack_moves_split(),
            (1, 0),
            "嵌套运算：压栈应为 1（返回值交给 HALT），弹栈应为 0（四个形参同样不再经过栈）"
        );
    }
}

/// 融合算术形态在 Paranoid 档必须整体回退。
///
/// 融合指令（`ADD_REG_IMM` 等）在字节码里带着明文的立即数与目标寄存器，
/// 既不过 MBA 也不过 `Substitution`——是保护层里最大的一块盲区。
/// 这两条用例用**发射计数**判（长度判据在这里没有分辨力：回退后字节数相近）：
/// Standard 档必须真的发出融合指令（否则第二条断言是空转），Paranoid 档必须一条都不发。
#[cfg(test)]
mod fused_fallback_tests {
    use super::*;
    use crate::compiler::emit::{fused_plain_count, reset_fused_plain};
    use quote::quote;

    /// 样本要覆盖：ADD/AND/XOR 的立即数形态与寄存器形态，外加 `for` 循环
    /// （它走 `INC_REG`，是另一条融合发射路径）。
    fn compile_sample(mba: bool) -> Vec<u8> {
        let func: syn::ItemFn = syn::parse2(quote! {
            fn sample(a: u64, b: u64) -> u64 {
                let mut x = a;
                x = x + 1;
                x = x & 255;
                x = x ^ 3;
                x = x + b;
                x = x & b;
                x = x ^ b;
                let mut s = 0u64;
                for i in 0..3u64 {
                    s = s + i;
                }
                x + s
            }
        })
        .expect("parse sample fn");
        compile_function_full(&func, mba, true).expect("compile sample fn")
    }

    #[test]
    fn standard_still_emits_fused_forms() {
        reset_fused_plain();
        compile_sample(false);
        assert!(
            fused_plain_count() > 0,
            "Standard 档应当发射融合指令——这条为 0 说明样本没覆盖到，第二条断言就失去意义"
        );
    }

    #[test]
    fn paranoid_emits_no_fused_arith_form() {
        reset_fused_plain();
        compile_sample(true);
        assert_eq!(
            fused_plain_count(),
            0,
            "Paranoid 档不允许发射融合算术指令：它们会绕过 MBA 与 Substitution"
        );
    }

    /// MUL / SAR 的回退价值在**立即数**：它们没有字节码替身，但融合指令把操作数
    /// 明文写在指令里；回退后走 `emit_constant`，Paranoid 档会被 `ValueCryptor`
    /// 加密成解密序列。这条用例守住「MUL/SAR 也一起回退」，别让谁以后把
    /// `ArithOp::Mul`/`ArithOp::Sar` 从枚举里删掉当成优化。
    #[test]
    fn mul_and_sar_fall_back_too() {
        let func: syn::ItemFn = syn::parse2(quote! {
            fn m(x: u64, s: i64) -> u64 {
                let t = s >> 2;
                (x * 6 + 1) + (t as u64)
            }
        })
        .expect("parse");
        // 先证明这条形状在 Standard 档**真的**走到 MUL/SAR 的融合发射器，
        // 否则下面那句「Paranoid 为 0」是空转。
        reset_fused_plain();
        compile_function_full(&func, false, true).expect("compile standard");
        assert!(
            fused_plain_count() > 0,
            "Standard 档这条形状应发射 MUL/SAR 融合指令，否则本条断言失去意义"
        );
        reset_fused_plain();
        compile_function_full(&func, true, true).expect("compile paranoid");
        assert_eq!(
            fused_plain_count(),
            0,
            "MUL/SAR 的融合形态在 Paranoid 档也必须回退（收益是立即数被加密）"
        );
    }

    /// 槽位发放必须是置换，不是顺序递增
    ///
    /// 顺序递增会让「第 k 个声明的变量永远落在 k 号槽」在任何一次构建里都成立，
    /// 反汇编者按出现顺序就能对上源码里的声明。
    #[test]
    fn slot_allocation_is_permuted() {
        let mut c = Compiler::with_options(false, false);
        c.seed_slot_permutation("demo_fn");
        let slots: Vec<u8> = (0..8).map(|_| c.claim_slot()).collect();

        assert_ne!(
            slots,
            vec![0u8, 1, 2, 3, 4, 5, 6, 7],
            "前 8 个槽是 0..7 顺序发放——置换没生效"
        );
        let mut uniq = slots.clone();
        uniq.sort_unstable();
        uniq.dedup();
        assert_eq!(uniq.len(), slots.len(), "同一函数内发了重复槽：{slots:?}");
        assert!(slots.iter().all(|&s| s < 248), "越界进了保留区：{slots:?}");
    }

    /// 不同函数拿到的槽序不同
    #[test]
    fn different_functions_get_different_slot_order() {
        let mut a = Compiler::with_options(false, false);
        a.seed_slot_permutation("alpha");
        let mut b = Compiler::with_options(false, false);
        b.seed_slot_permutation("beta");
        let sa: Vec<u8> = (0..8).map(|_| a.claim_slot()).collect();
        let sb: Vec<u8> = (0..8).map(|_| b.claim_slot()).collect();
        assert_ne!(sa, sb, "两个函数拿到同一套槽序——置换没有跟函数名绑定");
    }

    /// 寄存器操作数编码必须是双射且非恒等
    #[test]
    fn register_operand_encoding_is_a_non_identity_bijection() {
        let mut seen = [false; 256];
        for slot in 0..=255u8 {
            let encoded = crate::crypto::encode_reg(slot);
            assert!(
                !seen[encoded as usize],
                "encode_reg 不是双射：槽 {slot} 的编码 {encoded} 与更早的槽撞值"
            );
            seen[encoded as usize] = true;
        }
        assert!(
            (0..=255u8).any(|s| crate::crypto::encode_reg(s) != s),
            "encode_reg 是恒等映射——寄存器编码没生效"
        );
        // 纯异或掩码可以直接一元还原，不算编码
        let masks: std::collections::BTreeSet<u8> = (0..=255u8)
            .map(|s| crate::crypto::encode_reg(s) ^ s)
            .collect();
        assert!(
            masks.len() > 1,
            "encode_reg 是常数异或掩码，攻击者一次拟合就能还原全部寄存器号"
        );
    }
}

/// 末尾 HALT 的补发判据：不能用「最后一个字节」冒充「最后一条指令」。
///
/// 真实事故：`PUSH_REG <寄存器字节>` 是函数体最后一条，槽位置换后某个槽的编码值
/// 恰好是 `0xFF`（= `exec::HALT` 的 base 值），`finalize()` 于是认为 HALT 已在，
/// 不再补发 —— 函数被截断，VM 走到代码末尾正常退出、返回值恒为 0。
/// 只要构建 seed 一变就可能复发，所以这条用例必须走 `emit_op(PUSH_REG)` 的路径，
/// 不能靠「编译一个函数碰巧撞上」。
#[cfg(test)]
mod finalize_halt_tests {
    use super::*;

    #[test]
    fn halt_is_appended_even_when_last_operand_byte_equals_halt() {
        let mut c = Compiler::with_options(false, false);
        c.stack_check = false;
        c.emit_op(crate::opcodes::stack::PUSH_REG);
        // 故意写一个等于 HALT base 值的寄存器字节
        c.emit(crate::opcodes::exec::HALT);
        let code = c.finalize().expect("finalize");

        let halt_encoded = c.opcode_table.encode(crate::opcodes::exec::HALT);
        assert_eq!(
            code.len(),
            3,
            "PUSH_REG + 操作数 + HALT 应为 3 字节；少了 HALT 说明补发被跳过"
        );
        assert_eq!(
            code.last().copied(),
            Some(halt_encoded),
            "末字节必须是编码后的 HALT，而不是恰好等于 HALT 值的操作数"
        );
    }
    /// 编译期槽位审计：**未发放的槽必须被拦住**。
    ///
    /// 这类错误在运行时表现为「某些 seed 下静默错值」（槽位是 per-function 置换，
    /// 撞没撞上活变量取决于 seed），所以只能在编译期拦。判据用 should_panic：
    /// `emit_reg` 的断言在测试（debug）构建里必然生效。
    #[test]
    #[should_panic(expected = "从未发放的槽")]
    fn emit_reg_rejects_unclaimed_slot() {
        let mut c = Compiler::with_options(false, false);
        c.emit_push_reg(7); // 7 号槽没人发过
    }

    /// 反向：已发放的槽与保留池（248..=255）必须放行，否则审计就是误报机器。
    #[test]
    fn emit_reg_accepts_claimed_and_reserved_slots() {
        let mut c = Compiler::with_options(false, false);
        let claimed = c.claim_slot();
        c.emit_push_reg(claimed);
        c.emit_push_reg(250); // 表达式临时池
        c.emit_pop_reg(255); // MBA 草稿
    }
}