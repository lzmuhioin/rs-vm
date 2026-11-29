//! Bytecode Emission Helpers
//!
//! All emit_* functions for generating bytecode with optional obfuscation.

use super::Compiler;
use crate::opcodes::{stack, arithmetic, control, native, vector, string, heap, convert, special, register};
use crate::substitution::{
    IncSubstitution, NotSubstitution,
    AndSubstitution, OrSubstitution, ConstantSubstitution, ZeroSubstitution,
    AddSubstitution, SubSubstitution, DeadCodeInsertion,
    ControlFlowSubstitution, ShrSubstitution, ShlSubstitution,
};

/// 一条轨迹项。用枚举而不是「opcode + 伪 op 值」，是因为 `0xFD/0xFE` 本身就是真实
/// opcode（HALT_ERR 等），拿它们当伪标记会把真指令渲染成 LABEL —— 又一个假象来源。
#[derive(Clone)]
pub(crate) enum TraceItem {
    /// 真实指令：offset 是它在字节码里的**真实起始位置**（不是累加和）
    Op { offset: usize, op: u8, operands: Vec<u8> },
    /// 标签落点（不占字节）
    Label { offset: usize, name: String },
    /// 加密常量链：整段记一条，bytes 是被加密的原始值
    EncConst { offset: usize, bytes: [u8; 8] },
    /// 保护层注入（NOP / 死代码 / 不透明谓词）：占字节但没有源码语义
    Injected { offset: usize, len: usize },
}

thread_local! {
    /// 本次编译发射的压栈、弹栈条数（线程局部：测试并行，全局变量会被兄弟用例污染）。
    static STACK_PUSHES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static STACK_POPS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };

    /// AEGIS_DUMP 用的指令流轨迹：(base opcode, 操作数字节)。
    /// 只记录**逻辑指令**——emit_op 里注入的 NOP / 死代码不经过 `emit`，
    /// 因此不会污染操作数，读出来的序列就是源码语义的那一份。
    static TRACE: std::cell::RefCell<Vec<TraceItem>> = const { std::cell::RefCell::new(Vec::new()) };
    /// 轨迹已覆盖到的字节位置。任何新记录落在它之后，中间那段就是注入物。
    static TRACE_END: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// 融合形态回退时要复用的栈式算术算子。
///
/// 覆盖全部算术融合形态：`ADD`/`AND`/`XOR`/`INC`/`MUL`/`SAR`。
///
/// 注意 `MUL`/`SAR` 在这儿不是「有替身」才回退的——它们在字节码层没有等价式
/// （`x * y` 只能拆成重复加法，`SAR` 不能用除法）。回退的收益是**立即数**：
/// 融合指令把操作数明文写在指令里，回退后走 `emit_constant`，Paranoid 档会被
/// `ValueCryptor` 加密成解密序列。规则统一成「Paranoid 档不发射任何算术融合指令」，
/// 比逐个论证「这条值不值」更好维护。
#[derive(Clone, Copy)]
pub(crate) enum ArithOp {
    Add,
    Sub,
    And,
    Or,
    Xor,
    Inc,
    Mul,
    Sar,
}

#[cfg(test)]
thread_local! {
    /// 测试用：融合算术形态**未回退**（真的作为融合指令发射）的次数。
    ///
    /// 线程局部——cargo 并行跑用例，全局 `AtomicU64` 会被兄弟用例的编译累加。
    static FUSED_PLAIN: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// 测试用：读融合形态发射计数
#[cfg(test)]
pub(crate) fn fused_plain_count() -> u64 {
    FUSED_PLAIN.with(|c| c.get())
}

/// 测试用：清零融合形态发射计数
#[cfg(test)]
pub(crate) fn reset_fused_plain() {
    FUSED_PLAIN.with(|c| c.set(0));
}

#[cfg(test)]
fn note_fused_plain() {
    FUSED_PLAIN.with(|c| c.set(c.get() + 1));
}

/// 非测试构建：计数器不存在，此函数是空实现（零开销）
#[cfg(not(test))]
fn note_fused_plain() {}

/// 清空指令流轨迹；每个函数编译开始时由 `compile_function_full` 调用。
pub(crate) fn trace_reset() {
    TRACE.with(|t| t.borrow_mut().clear());
    TRACE_END.with(|c| c.set(0));
}

/// 所有轨迹写入的唯一收口点：先把「上一段结束 → 本次起点」之间的字节记成注入段。
/// 只在 dump 打开时走。
fn push_item(item: TraceItem) {
    let start = match &item {
        TraceItem::Op { offset, .. }
        | TraceItem::Label { offset, .. }
        | TraceItem::EncConst { offset, .. }
        | TraceItem::Injected { offset, .. } => *offset,
    };
    TRACE.with(|t| {
        let mut v = t.borrow_mut();
        let end = TRACE_END.with(|c| c.get());
        if start > end {
            v.push(TraceItem::Injected { offset: end, len: start - end });
        }
        v.push(item);
        let new_end = match v.last() {
            Some(TraceItem::Op { offset, operands, .. }) => offset + 1 + operands.len(),
            Some(TraceItem::Injected { offset, len }) => offset + len,
            Some(TraceItem::Label { offset, .. }) => *offset,
            Some(TraceItem::EncConst { offset, .. }) => *offset,
            None => end,
        };
        TRACE_END.with(|c| c.set(new_end));
    });
}

/// 把一条轨迹按「偏移 OP 操作数」打印出来（仅 AEGIS_DUMP=1 时输出）。
/// opcode → 助记符。由 `opcodes.rs` 的常量表生成（不手写，避免抄错）。
fn mnemonic(op: u8) -> &'static str {
    match op {
        0x00 => "JCC_Z",
        0x01 => "PUSH_IMM",
        0x02 => "PUSH_IMM8",
        0x03 => "PUSH_REG",
        0x04 => "POP_REG",
        0x05 => "DUP",
        0x06 => "SWAP",
        0x07 => "DROP",
        0x08 => "PUSH_IMM16",
        0x09 => "PUSH_IMM32",
        0x10 => "MOV_IMM",
        0x11 => "MOV_REG",
        0x12 => "LOAD_MEM",
        0x13 => "STORE_MEM",
        0x20 => "ADD",
        0x21 => "SUB",
        0x22 => "MUL",
        0x23 => "XOR",
        0x24 => "AND",
        0x25 => "OR",
        0x26 => "SHL",
        0x27 => "SHR",
        0x28 => "NOT",
        0x29 => "ROL",
        0x2A => "ROR",
        0x2B => "INC",
        0x2C => "DEC",
        0x2D => "SAR",
        0x30 => "CMP",
        0x31 => "JMP",
        0x32 => "JZ",
        0x33 => "JNZ",
        0x34 => "JGT",
        0x35 => "JLT",
        0x36 => "JGE",
        0x37 => "JLE",
        0x38 => "CALL",
        0x39 => "RET",
        0x40 => "NOP",
        0x41 => "NOP_N",
        0x42 => "OPAQUE_TRUE",
        0x43 => "OPAQUE_FALSE",
        0x44 => "HASH_CHECK",
        0x45 => "TIMING_CHECK",
        0x46 => "DIV",
        0x47 => "MOD",
        0x48 => "IDIV",
        0x49 => "IMOD",
        0x50 => "SEXT8",
        0x51 => "SEXT16",
        0x52 => "SEXT32",
        0x53 => "TRUNC8",
        0x54 => "TRUNC16",
        0x55 => "TRUNC32",
        0x60 => "LOAD8",
        0x61 => "LOAD16",
        0x62 => "LOAD32",
        0x63 => "LOAD64",
        0x64 => "STORE8",
        0x65 => "STORE16",
        0x66 => "STORE32",
        0x67 => "STORE64",
        0x70 => "HEAP_ALLOC",
        0x71 => "HEAP_FREE",
        0x72 => "HEAP_LOAD8",
        0x73 => "HEAP_LOAD16",
        0x74 => "HEAP_LOAD32",
        0x75 => "HEAP_LOAD64",
        0x76 => "HEAP_STORE8",
        0x77 => "HEAP_STORE16",
        0x78 => "HEAP_STORE32",
        0x79 => "HEAP_STORE64",
        0x7A => "HEAP_SIZE",
        0x80 => "VEC_NEW",
        0x81 => "VEC_LEN",
        0x82 => "VEC_CAP",
        0x83 => "VEC_PUSH",
        0x84 => "VEC_POP",
        0x85 => "VEC_GET",
        0x86 => "VEC_SET",
        0x87 => "VEC_REPEAT",
        0x88 => "VEC_CLEAR",
        0x89 => "VEC_RESERVE",
        0x90 => "STR_NEW",
        0x91 => "STR_LEN",
        0x92 => "STR_PUSH",
        0x93 => "STR_GET",
        0x94 => "STR_SET",
        0x95 => "STR_CMP",
        0x96 => "STR_EQ",
        0x97 => "STR_HASH",
        0x98 => "STR_CONCAT",
        0x9B => "CMP_REG_REG_JGE",
        0x9C => "INC_REG",
        0x9D => "ADD_REG_IMM",
        0x9E => "ADD_REG_REG",
        0x9F => "MUL_REG_IMM",
        0xA0 => "MUL_REG_REG",
        0xA1 => "CMP_REG_REG_JCC",
        0xA2 => "XOR_REG_REG",
        0xA3 => "SHR_REG_IMM",
        0xA4 => "XOR_REG_IMM",
        0xA5 => "AND_REG_REG",
        0xA6 => "AND_REG_IMM",
        0xA7 => "NATIVE_READ_REG",
        0xA8 => "SAR_REG_IMM",
        0xF0 => "NATIVE_CALL",
        0xF1 => "NATIVE_READ",
        0xF2 => "NATIVE_WRITE",
        0xF3 => "INPUT_LEN",
        0xFE => "HALT_ERR",
        0xFF => "HALT",
        0xFD => "CONST_ENC",
        0xFE => "LABEL",
        _ => "?",
    }
}
pub(crate) fn trace_dump(func: &str, shift: usize) {
    if std::env::var_os("AEGIS_DUMP").is_none() {
        return;
    }
    // shift = 多态 pass 在函数**开头**插入的字节数。它后面的内容原样复制，
    // 所以所有偏移整体 +shift 就是最终镜像里的真实位置。
    // 之前 dump 的是「发射阶段」的中间产物，落点与实际执行差 shift 字节，
    // 静态栈平衡分析因此永远对不上运行时——这是那串误判的总根源。
    eprintln!("=== fn {func} === 前缀 junk {shift} 字节");
    TRACE.with(|t| {
        let trace = t.borrow();
        // 覆盖度自检：真实偏移不连续，就说明有字节没被记录。
        // 这是这套工具的**自我否认机制**——前三次误判都是「以为没有那条指令」，
        // 有了这行输出，漏记会自己显形，不必再靠人去怀疑工具。
        let mut prev_end = 0usize;
        for (idx, item) in trace.iter().enumerate() {
            match item {
                TraceItem::Op { offset, op, operands } => {
                    let offset = &(*offset + shift);
                    if *offset > prev_end {
                        eprintln!(
                            "  {idx:>3} {prev_end:>4}  -- [未记录 {} 字节]",
                            offset - prev_end
                        );
                    }
                    let hex: String = operands.iter().map(|b| format!("{b:02x}")).collect();
                    eprintln!("  {idx:>3} {offset:>4}  {op:02X} {:<16} {hex}", mnemonic(*op));
                    prev_end = offset + 1 + operands.len();
                }
                TraceItem::Label { offset, name } => {
                    let offset = &(*offset + shift);
                    if *offset > prev_end {
                        eprintln!(
                            "  {idx:>3} {prev_end:>4}  -- [未记录 {} 字节]",
                            offset - prev_end
                        );
                        prev_end = *offset;
                    }
                    eprintln!("  {idx:>3} {offset:>4}  -- LABEL {name}");
                }
                TraceItem::Injected { offset, len } => {
                    let offset = &(*offset + shift);
                    eprintln!("  {idx:>3} {offset:>4}  -- [注入 {len} 字节]");
                }
                TraceItem::EncConst { offset, bytes } => {
                    let offset = &(*offset + shift);
                    if *offset > prev_end {
                        eprintln!(
                            "  {idx:>3} {prev_end:>4}  -- [未记录 {} 字节]",
                            offset - prev_end
                        );
                    }
                    eprintln!("  {idx:>3} {offset:>4}  -- CONST_ENC {bytes:02x?}");
                }
            }
        }
        let _ = prev_end;
    });
}

/// 记录一条「绕过 emit_op 直接写进 bytecode」的指令。
///
/// 为什么要这个钩子：`ZeroSubstitution::emit_prefix` / `emit_original` 都是
/// `bytecode.push(...)` 直写，不经过 emit_op，于是它们既不在轨迹里、也让轨迹里的偏移量
/// 失去意义（偏移是记录的累加和，隐形字节不会计入）。缺了它们就无法做栈平衡核算——
/// 实测正是靠这一点把「三路 if 的栈账」算错成 −1。
/// 记录一次标签落点（伪指令，op = 0xFE，不占字节）。
///
/// 没有它就看不出 `JMP/JZ` 的落点：反汇编只有指令和相对偏移，
/// 而「跳到哪一条」恰恰是判断控制流与栈平衡的关键。
pub(crate) fn trace_label(offset: usize, name: &str) {
    if std::env::var_os("AEGIS_DUMP").is_none() {
        return;
    }
    push_item(TraceItem::Label { offset, name: name.to_string() });
}

pub(crate) fn trace_raw_at(offset: usize, op: u8, operands: &[u8]) {
    if std::env::var_os("AEGIS_DUMP").is_none() {
        return;
    }
    push_item(TraceItem::Op { offset, op, operands: operands.to_vec() });
}

/// 加密常量链：整段一条，不猜内部指令。
pub(crate) fn trace_enc_const(offset: usize, value: u64) {
    if std::env::var_os("AEGIS_DUMP").is_none() {
        return;
    }
    push_item(TraceItem::EncConst { offset, bytes: value.to_le_bytes() });
}

/// 把操作数记到当前指令上。
fn trace_operand(bytes: &[u8]) {
    if std::env::var_os("AEGIS_DUMP").is_none() {
        return;
    }
    TRACE.with(|t| {
        // 注意：整段只能有**一次**可变借用——中间再 borrow() 会 panic
        // （RefCell 已有可变借用时不允许再借），实测会把整个宏展开炸掉。
        let mut end = None;
        if let Some(TraceItem::Op { offset, operands, .. }) = t.borrow_mut().last_mut() {
            operands.extend_from_slice(bytes);
            end = Some(*offset + 1 + operands.len());
        }
        if let Some(e) = end {
            TRACE_END.with(|c| c.set(e));
        }
    });
}

/// 清零，供测试在编译前调用。
pub(crate) fn reset_stack_moves() {
    STACK_PUSHES.with(|c| c.set(0));
    STACK_POPS.with(|c| c.set(0));
}

/// 取本次编译发射的压栈/弹栈条数。
pub(crate) fn stack_moves_emitted() -> u64 {
    STACK_PUSHES.with(|c| c.get()) + STACK_POPS.with(|c| c.get())
}

/// 分别给出 (压栈次数, 弹栈次数)，用于判断搬运来自哪一侧。
pub(crate) fn stack_moves_split() -> (u64, u64) {
    (STACK_PUSHES.with(|c| c.get()), STACK_POPS.with(|c| c.get()))
}
/// 把栈搬运计数恢复到快照值：`try_expr_to_reg` 回滚时用（字节码截断了，计数也必须退）。
pub(crate) fn restore_stack_moves(snapshot: (u64, u64)) {
    STACK_PUSHES.with(|c| c.set(snapshot.0));
    STACK_POPS.with(|c| c.set(snapshot.1));
}


impl Compiler {
    /// Emit an opcode (automatically encoded via shuffle table)
    pub(crate) fn emit_op(&mut self, base_opcode: u8) {
        // 真实起点：在注入 NOP/死代码**之前**取，否则偏移会落在注入物上。
        let trace_offset = self.bytecode.len();
        // 指令流诊断：AEGIS_DUMP=1 时把每条 base opcode 打到 stderr，供
        // ./scripts/vm-opcode-census.sh 统计构成。注意是**编译期**读取，
        // 改环境变量后必须 touch 本文件强制重展开。
        if std::env::var_os("AEGIS_DUMP").is_some() {
            eprintln!("OP {base_opcode:02X} at {}", self.bytecode.len());
        }
        // Dead Code Insertion
        if self.subst.is_enabled() {
            let table = self.opcode_table.clone();
            let encode = |op: u8| table.encode(op);
            DeadCodeInsertion::emit_deterministic(
                self.bytecode.len(),
                &mut self.bytecode,
                &encode,
            );
        }

        // Junk Code Insertion (10% chance for NOP)
        let entropy = (self.bytecode.len() as u64)
            .wrapping_mul(0x5deece66d)
            .wrapping_add(0xb);

        if !crate::substitution::junk_disabled() && (entropy % 100) < 10 {
            let nop_shuffled = self.opcode_table.encode(special::NOP);
            self.bytecode.push(nop_shuffled);
        }

        if std::env::var_os("AEGIS_DUMP").is_some() {
            push_item(TraceItem::Op { offset: trace_offset, op: base_opcode, operands: Vec::new() });
        }

        // 注入段（NOP / 死代码）没有源码语义，但确实占字节。
        // 不记就会出现「未记录 N 字节」的缺口，让人怀疑漏了真指令；
        // 记成「注入」后，剩下的缺口只可能是真正的未知——自检才有效力。
        let shuffled = self.opcode_table.encode(base_opcode);
        self.bytecode.push(shuffled);
        // 记「最后一条真指令」——finalize 判断要不要补 HALT 只能用这个，
        // 用字节比会撞上恰好等于 HALT 值的操作数（见字段文档）。
        self.last_base_op = Some(base_opcode);

        // 编译期栈平衡断言：逻辑指令的唯一出口在这里，栈账也记在这里
        // （表在 compiler/stackcheck.rs，逐条对着 src/handlers 的实现核过）。
        // 为什么不在每个 emit_* 助手里各写一行：助手大多是「一条 emit_op + 操作数」，
        // 逐个加会在新助手出现时漏记，而这里既不会漏也不会重复计。
        let delta = super::stackcheck::opcode_stack_effect(base_opcode);
        self.stack_effect(delta);
    }

    /// Emit a single byte
    pub(crate) fn emit(&mut self, byte: u8) {
        trace_operand(&[byte]);
        self.bytecode.push(byte);
    }

    /// Emit a u16 (little-endian)
    pub(crate) fn emit_u16(&mut self, value: u16) {
        trace_operand(&value.to_le_bytes());
        self.bytecode.extend_from_slice(&value.to_le_bytes());
    }

    /// Emit jump with fixup
    pub(crate) fn emit_jump(&mut self, opcode: u8, label: &str) {
        // Opaque predicate injection (~15% chance)
        if !crate::substitution::junk_disabled()
            && self.opaque_predicates_enabled
            && self.should_inject_opaque()
        {
            let table = self.opcode_table.clone();
            let encode = |op: u8| table.encode(op);
            ControlFlowSubstitution::emit_fake_conditional(
                &mut self.subst,
                &mut self.bytecode,
                &encode,
            );
        }

        // 栈平衡断言：把「跳过去时栈上该有几格」记下来。放在发指令之前，
        // 偏移就是这条跳转自身的位置（跳转本身不动栈，前后深度一样）。
        self.stack_expect_at(label);

        self.emit_op(opcode);
        let fixup_pos = self.pos();
        self.emit_u16(0); // Placeholder
        self.fixups.push((fixup_pos, label.to_string()));

        // 无条件跳转之后的那段线性代码不会被执行，栈账从这儿断线，
        // 到下一个标签落点才重新对齐（否则 if 的两个分支会被算成同一条路径）。
        if opcode == control::JMP {
            self.stack_end_path();
        }
    }

    /// Emit fused loop condition: `CMP_REG_REG_JGE <a> <b> <i16 offset>`
    ///
    /// Equivalent to `PUSH_REG a; PUSH_REG b; CMP; DROP; DROP; JGE label`
    /// (stack-neutral, same flags) in a single dispatch.
    pub(crate) fn emit_cmp_reg_reg_jge(&mut self, a: u8, b: u8, label: &str) {
        self.stack_expect_at(label);
        self.emit_op(control::CMP_REG_REG_JGE);
        self.emit_reg(a);
        self.emit_reg(b);
        let fixup_pos = self.pos();
        self.emit_u16(0); // Placeholder
        self.fixups.push((fixup_pos, label.to_string()));
    }

    /// Emit fused compare-and-branch: `CMP_REG_REG_JCC <a> <b> <cond> <i16 offset>`
    pub(crate) fn emit_cmp_reg_reg_jcc(&mut self, a: u8, b: u8, cond: u8, label: &str) {
        self.stack_expect_at(label);
        self.emit_op(control::CMP_REG_REG_JCC);
        self.emit_reg(a);
        self.emit_reg(b);
        self.emit(cond);
        let fixup_pos = self.pos();
        self.emit_u16(0); // Placeholder
        self.fixups.push((fixup_pos, label.to_string()));
    }

    /// Emit fused increment: `INC_REG <reg>`
    ///
    /// Equivalent to `PUSH_REG r; INC; POP_REG r`（文档里早就写明了等价式，
    /// Paranoid 档就按它回退，好让这次自增进入 `IncSubstitution`）。
    pub(crate) fn emit_inc_reg(&mut self, reg: u8) {
        if self.use_fused_fallback() {
            self.emit_push_reg(reg);
            self.emit_inc();
            self.emit_pop_reg(reg);
            return;
        }
        note_fused_plain();
        self.emit_op(control::INC_REG);
        self.emit_reg(reg);
    }

    /// Deterministic check for opaque predicate injection
    fn should_inject_opaque(&self) -> bool {
        let entropy = (self.bytecode.len() as u64)
            .wrapping_mul(0x9E3779B97F4A7C15)
            .wrapping_add(0xC6A4A7935BD1E995);
        (entropy % 100) < 15
    }

    // =========================================================================
    // Arithmetic Operations (with MBA/Substitution)
    // =========================================================================

    /// Emit ADD instruction
    pub(crate) fn emit_add(&mut self) {
        if self.mba_enabled {
            let table = self.opcode_table.clone();
            self.mba.emit_add(&mut self.bytecode, |op| table.encode(op));
        } else {
            let table = self.opcode_table.clone();
            let encode = |op: u8| table.encode(op);
            let variant = AddSubstitution::choose(&mut self.subst);
            variant.emit(&mut self.bytecode, &encode);
        }
        // 直写字节：三个变体（ADD / a−(−b) / ~(~a−b)）都是「弹 2 压 1」，净 −1
        self.stack_effect(-1);
    }

    /// Emit SUB instruction
    pub(crate) fn emit_sub(&mut self) {
        if self.mba_enabled {
            let table = self.opcode_table.clone();
            self.mba.emit_sub(&mut self.bytecode, |op| table.encode(op));
        } else {
            let table = self.opcode_table.clone();
            let encode = |op: u8| table.encode(op);
            let variant = SubSubstitution::choose(&mut self.subst);
            variant.emit(&mut self.bytecode, &encode);
        }
        // 同上：变体全部等价于「弹 2 压 1」
        self.stack_effect(-1);
    }

    /// Emit MUL instruction
    pub(crate) fn emit_mul(&mut self) {
        self.emit_op(arithmetic::MUL);
    }

    /// Emit DIV instruction
    pub(crate) fn emit_div(&mut self) {
        self.emit_op(arithmetic::DIV);
    }

    /// Emit MOD instruction
    pub(crate) fn emit_mod(&mut self) {
        self.emit_op(arithmetic::MOD);
    }

    /// Emit IDIV instruction (signed)
    pub(crate) fn emit_idiv(&mut self) {
        self.emit_op(arithmetic::IDIV);
    }

    /// Emit IMOD instruction (signed)
    pub(crate) fn emit_imod(&mut self) {
        self.emit_op(arithmetic::IMOD);
    }

    /// Emit XOR instruction
    pub(crate) fn emit_xor(&mut self) {
        if self.mba_enabled {
            let table = self.opcode_table.clone();
            self.mba.emit_xor(&mut self.bytecode, |op| table.encode(op));
            // MBA 变体是直写字节（(x|y)&~(x&y) / (x&y)… 全是弹 2 压 1 的组合），净 −1
            self.stack_effect(-1);
        } else {
            self.emit_op(arithmetic::XOR);
        }
    }

    /// Emit AND instruction
    pub(crate) fn emit_and(&mut self) {
        let table = self.opcode_table.clone();
        let encode = |op: u8| table.encode(op);
        if AndSubstitution::should_use(&mut self.subst) {
            // De Morgan: a & b = ~(~a | ~b)
            AndSubstitution::emit_demorgan_prefix(&mut self.bytecode, &encode);
            self.emit_not();
            AndSubstitution::emit_demorgan_swap(&mut self.bytecode, &encode);
            self.emit_not();
            AndSubstitution::emit_demorgan_or(&mut self.bytecode, &encode);
            self.emit_not();
        } else {
            AndSubstitution::emit_original(&mut self.bytecode, &encode);
        }
        // 直写段：SWAP(0) + OR/AND(−1) + 三条 NOT(0)，净 −1；emit_not 自己已记 0
        self.stack_effect(-1);
    }

    /// Emit OR instruction
    pub(crate) fn emit_or(&mut self) {
        let table = self.opcode_table.clone();
        let encode = |op: u8| table.encode(op);
        if OrSubstitution::should_use(&mut self.subst) {
            // De Morgan: a | b = ~(~a & ~b)
            OrSubstitution::emit_demorgan_prefix(&mut self.bytecode, &encode);
            self.emit_not();
            OrSubstitution::emit_demorgan_swap(&mut self.bytecode, &encode);
            self.emit_not();
            OrSubstitution::emit_demorgan_and(&mut self.bytecode, &encode);
            self.emit_not();
        } else {
            OrSubstitution::emit_original(&mut self.bytecode, &encode);
        }
        // 同 emit_and：直写段的净效果是「弹 2 压 1」
        self.stack_effect(-1);
    }

    /// Emit NOT instruction
    pub(crate) fn emit_not(&mut self) {
        let table = self.opcode_table.clone();
        let encode = |op: u8| table.encode(op);
        let variant = NotSubstitution::choose(&mut self.subst);
        let needs_xor = variant.emit(&mut self.bytecode, &encode);
        if needs_xor {
            // 直写了一条 PUSH_IMM（−1 的掩码常量），随后的 XOR 再 −1：合计净 0
            self.stack_effect(1);
            self.emit_xor();
        }
    }

    /// Emit SHL instruction
    ///
    /// 指令替换：`x << n` == `x * (1 << n)`。
    ///
    /// 等价性：乘以 2 的幂在模 2^64 下与左移逐位相同；`1 << n` 里的 `SHL` 同样
    /// 按 64 取模，所以 `n ≥ 64` 时 `2^n` 落回 1，与 `x << (n & 63)` 一致。
    ///
    /// ⚠ 不要用「`x << n` == `~(~x >> n)`」：那是**旋转**的恒等式，不是移位的。
    /// 反例 `0 << 1`：`~(~0 >> 1) == 0x8000_0000_0000_0000`，正确结果是 0。
    /// （这条错误被 `tests/shift_protection_levels.rs` 当场抓到。）
    ///
    /// 代价：替身里仍有一条 `SHL`，但它只作用于常量 1，用户数据的移位变成了乘法。
    pub(crate) fn emit_shl(&mut self) {
        if ShlSubstitution::should_use(&mut self.subst) {
            self.emit_op(stack::PUSH_IMM8);
            self.emit(1);
            self.emit_swap();
            self.emit_op(arithmetic::SHL);
            self.emit_mul();
            return;
        }
        self.emit_op(arithmetic::SHL);
    }

    /// Emit SHR instruction
    ///
    /// 指令替换：`x >> n` == `x / (1 << n)`（详见 `ShrSubstitution` 的注释）。
    /// 走 emit_op 逐个发射，栈账与轨迹由 emit_op 统一记，不会漏。
    pub(crate) fn emit_shr(&mut self) {
        if ShrSubstitution::should_use(&mut self.subst) {
            self.emit_shr_via_div();
            return;
        }
        self.emit_op(arithmetic::SHR);
    }

    /// 无条件发射「造 2^n 再除」形态（Paranoid 下融合形态回退时用）
    ///
    /// 注意这里造 `2^n` 用的是**裸 SHL**（`emit_op(arithmetic::SHL)`），不能再调
    /// `emit_shl()`：后者自己也可能替换成 `~(~x >> n)`，那又会调回 `emit_shr()`，
    /// 于是两条替换互相递归，字节码按几何分布膨胀。裸 SHL 只作用于常量 1，
    /// 不构成「用户数据的移位」。
    fn emit_shr_via_div(&mut self) {
        self.emit_op(stack::PUSH_IMM8);
        self.emit(1);
        self.emit_swap();
        self.emit_op(arithmetic::SHL);
        self.emit_div();
    }

    /// Emit SAR instruction (算术右移，高位补符号位)
    pub(crate) fn emit_sar(&mut self) {
        self.emit_op(arithmetic::SAR);
    }

    /// Emit ROL instruction
    pub(crate) fn emit_rol(&mut self) {
        self.emit_op(arithmetic::ROL);
    }

    /// Emit ROR instruction
    pub(crate) fn emit_ror(&mut self) {
        self.emit_op(arithmetic::ROR);
    }

    /// Emit INC instruction
    pub(crate) fn emit_inc(&mut self) {
        let table = self.opcode_table.clone();
        let encode = |op: u8| table.encode(op);
        let variant = IncSubstitution::choose(&mut self.subst);
        let (needs_add, needs_sub) = variant.emit(&mut self.bytecode, &encode);
        if needs_add {
            // 直写了一条 PUSH_IMM8 1，随后的 ADD 再 −1：净 0（INC 本来就是「弹 1 压 1」）
            self.stack_effect(1);
            self.emit_add();
        } else if needs_sub {
            // 直写 PUSH_IMM −1，随后的 SUB 再 −1：同样净 0
            self.stack_effect(1);
            self.emit_sub();
        }
    }

    // =========================================================================
    // Constants and Zero
    // =========================================================================

    /// Emit a constant value with potential obfuscation
    pub(crate) fn emit_constant(&mut self, value: u64) {
        let table = self.opcode_table.clone();
        let encode = |op: u8| table.encode(op);

        if self.value_cryptor_enabled {
            self.value_cryptor.emit_encrypted_value(value, &mut self.bytecode, &encode);
            // 直写段：先压加密常量（+1），再逐条解密指令——每条都是「压常量 + 二元运算」，净 0
            self.stack_effect(1);
        } else if ConstantSubstitution::should_split(&mut self.subst, value) {
            let (a, b) = ConstantSubstitution::split(&mut self.subst, value);
            ConstantSubstitution::emit_value(&mut self.bytecode, a, &encode);
            self.stack_effect(1); // 直写 PUSH
            ConstantSubstitution::emit_value(&mut self.bytecode, b, &encode);
            self.stack_effect(1); // 直写 PUSH
            self.emit_add(); // 自己记 −1：合计净 +1，和单条常量等价
        } else {
            ConstantSubstitution::emit_value(&mut self.bytecode, value, &encode);
            self.stack_effect(1);
        }
    }

    /// 写一个寄存器操作数（编码后的字节）
    ///
    /// 所有写出寄存器的地方都必须走这里。直接写槽号会让那一处退化成明文，
    /// 而运行时照常按解码表去读——结果是静默错值，不是编译错误。
    fn emit_reg(&mut self, reg: u8) {
        // 编译期槽位审计：只允许发射「发放过的槽」或保留池 248..=255。
        // 这条能挡住「临时寄存器借了变量区序号」「拼错槽号」这类静默撞号；
        // 它挡不住绕过 emit_reg 直接写字节的层（MBA 曾经如此），
        // 那一类由各自的单测兜底（见 mba::tests::mba_register_operands_are_encoded）。
        debug_assert!(
            reg >= 248 || self.allocated.get()[reg as usize],
            "emit_reg 发射了从未发放的槽 {reg}：变量/临时槽都必须经 claim_slot/slot_for 取得",
        );
        let encoded = crate::crypto::encode_reg(reg);
        self.emit(encoded);
    }

    /// 逐字节套寄存器置换表写入**非槽号**的数据（如 NATIVE_READ_REG 的 u16 偏移）。
    ///
    /// 和 `emit_reg` 分开：偏移量的字节可以是 0..=255 任意值，不能当槽号审计。
    fn emit_encoded_byte(&mut self, byte: u8) {
        let encoded = crate::crypto::encode_reg(byte);
        self.emit(encoded);
    }

    /// NATIVE_READ_REG 的 u16 偏移量：逐字节套同一张置换表
    ///
    /// 参数偏移是 0,8,16… 这种强结构，单纯异或能被一组已知明文（形参从 0 开始）
    /// 直接解出；逐字节置换给的是「哪个编码值对应第几个形参」的成对关系，
    /// 攻击者只知道集合、不知道对应。
    fn emit_encoded_offset(&mut self, offset: u16) {
        for byte in offset.to_le_bytes() {
            self.emit_encoded_byte(byte);
        }
    }

    /// Paranoid 档是否把算术融合形态回退成栈式
    ///
    /// 单点开关：回退策略、A/B 实测、以及「将来某条指令找到廉价替身就放宽」都只改这里。
    /// 判据是 `mba_enabled`（= Paranoid）而不是 `subst.is_enabled()`——Standard 档要性能，
    /// 融合指令就是它的价格标签。
    fn use_fused_fallback(&self) -> bool {
        self.mba_enabled
    }

    /// 走一遍该算子的栈式发射（从而进入 MBA / Substitution）
    fn emit_arith_op(&mut self, op: ArithOp) {
        match op {
            ArithOp::Add => self.emit_add(),
            ArithOp::Sub => self.emit_sub(),
            ArithOp::And => self.emit_and(),
            ArithOp::Or => self.emit_or(),
            ArithOp::Xor => self.emit_xor(),
            ArithOp::Inc => self.emit_inc(),
            ArithOp::Mul => self.emit_mul(),
            ArithOp::Sar => self.emit_sar(),
        }
    }

    /// Paranoid 档的融合形态回退：`dst = dst OP imm`
    ///
    /// 融合指令（`*_REG_IMM` / `*_REG_REG`）在字节码里带着明文的操作数与目标寄存器，
    /// 顺着一条 `ADD_REG_IMM` 就能读出「这里加了 1」——它既不过 MBA 也不过
    /// `Substitution`，是保护层里最大的一块盲区。
    ///
    /// 顺序有硬约束：**先压源寄存器，最后才写回目标寄存器**。目标常常同时是源
    /// （`x = x + 1`），先写回会把还没读到的源覆盖掉。
    fn emit_fused_fallback_imm(&mut self, reg: u8, imm: u32, op: ArithOp) {
        self.emit_push_reg(reg);
        // 立即数走 `emit_constant` 而不是 `emit_push_imm_raw`：Paranoid 档
        // `ValueCryptor` 会把常量加密成解密序列，比原来融指令里那个明文 u32 更隐蔽。
        // 回退是为了「不降安全缺口」，这里不能反过来把立即数裸着发出去。
        self.emit_constant(u64::from(imm));
        self.emit_arith_op(op);
        self.emit_pop_reg(reg);
    }

    /// Paranoid 档的融合形态回退：`dst = a OP b`
    ///
    /// `dst` 可能与 `a`/`b` 相同，`a` 与 `b` 也可能相同——先压两个源再写回，
    /// 三种重名情况都成立。`SUB` 的栈序必须是「先 a 后 b」（handler 弹 b 再弹 a，
    /// 算 `a - b`）。
    fn emit_fused_fallback_reg(&mut self, dst: u8, a: u8, b: u8, op: ArithOp) {
        self.emit_push_reg(a);
        self.emit_push_reg(b);
        self.emit_arith_op(op);
        self.emit_pop_reg(dst);
    }

    /// 压一个裸立即数（不加密、不拆分）
    ///
    /// 给「保护层自己造的值」用（例如替换形态里的 `1`、回退路径里的移位量）：
    /// 这类值不承载用户数据，没必要再过一遍 ConstantSubstitution / ValueCryptor。
    fn emit_push_imm_raw(&mut self, value: u64) {
        if value <= u64::from(u8::MAX) {
            self.emit_op(stack::PUSH_IMM8);
            self.emit(value as u8);
        } else {
            self.emit_op(stack::PUSH_IMM);
            for b in value.to_le_bytes() {
                self.emit(b);
            }
        }
    }

    /// Emit zero with potential obfuscation
    pub(crate) fn emit_zero(&mut self) {
        let table = self.opcode_table.clone();
        let encode = |op: u8| table.encode(op);
        if ZeroSubstitution::should_obfuscate(&mut self.subst) {
            let x = ZeroSubstitution::get_xor_value(&mut self.subst);
            ZeroSubstitution::emit_prefix(&mut self.bytecode, x, &encode);
            // 直写段：PUSH_IMM8 x + DUP = +2，随后的 XOR −1 → 净 +1，与 emit_original 等价
            self.stack_effect(2);
            self.emit_xor();
        } else {
            ZeroSubstitution::emit_original(&mut self.bytecode, &encode);
            self.stack_effect(1); // 直写 PUSH_IMM8 0
        }
    }

    // =========================================================================
    // Type Conversions
    // =========================================================================

    /// Sign-extend 8-bit to 64-bit
    pub(crate) fn emit_sext8(&mut self) {
        self.emit_op(convert::SEXT8);
    }

    /// Sign-extend 16-bit to 64-bit
    pub(crate) fn emit_sext16(&mut self) {
        self.emit_op(convert::SEXT16);
    }

    /// Sign-extend 32-bit to 64-bit
    pub(crate) fn emit_sext32(&mut self) {
        self.emit_op(convert::SEXT32);
    }

    /// Truncate to 8-bit
    pub(crate) fn emit_trunc8(&mut self) {
        self.emit_op(convert::TRUNC8);
    }

    /// Truncate to 16-bit
    pub(crate) fn emit_trunc16(&mut self) {
        self.emit_op(convert::TRUNC16);
    }

    /// Truncate to 32-bit
    pub(crate) fn emit_trunc32(&mut self) {
        self.emit_op(convert::TRUNC32);
    }

    // =========================================================================
    // Stack Operations
    // =========================================================================

    /// Emit DUP instruction
    pub(crate) fn emit_dup(&mut self) {
        self.emit_op(stack::DUP);
    }

    /// Emit DROP instruction
    pub(crate) fn emit_drop(&mut self) {
        self.emit_op(stack::DROP);
    }

    /// Emit SWAP instruction
    pub(crate) fn emit_swap(&mut self) {
        self.emit_op(stack::SWAP);
    }

    /// Emit PUSH_REG instruction
    #[track_caller]
    pub(crate) fn emit_push_reg(&mut self, reg: u8) {
        STACK_PUSHES.with(|c| c.set(c.get() + 1));
        // 栈搬运归因：AEGIS_STK=1 时打印调用点，供统计「谁在搬栈」。
        if std::env::var_os("AEGIS_STK").is_some() {
            eprintln!("STK PUSH {} {:?}", reg, std::panic::Location::caller());
        }
        self.emit_op(stack::PUSH_REG);
        self.emit_reg(reg);
    }

    /// Emit POP_REG instruction
    #[track_caller]
    pub(crate) fn emit_pop_reg(&mut self, reg: u8) {
        STACK_POPS.with(|c| c.set(c.get() + 1));
        // 同上：AEGIS_STK=1 时打印调用点。
        if std::env::var_os("AEGIS_STK").is_some() {
            eprintln!("STK POP {} {:?}", reg, std::panic::Location::caller());
        }
        self.emit_op(stack::POP_REG);
        self.emit_reg(reg);
    }

    // =========================================================================
    // Vector Operations
    // =========================================================================

    /// Emit VEC_NEW: Stack: [capacity, elem_size] -> [vec_addr]
    pub(crate) fn emit_vec_new(&mut self) {
        self.emit_op(vector::VEC_NEW);
    }

    /// Emit VEC_LEN: Stack: [vec_addr] -> [length]
    pub(crate) fn emit_vec_len(&mut self) {
        self.emit_op(vector::VEC_LEN);
    }

    /// Emit VEC_CAP: Stack: [vec_addr] -> [capacity]
    pub(crate) fn emit_vec_cap(&mut self) {
        self.emit_op(vector::VEC_CAP);
    }

    /// Emit VEC_PUSH: Stack: [vec_addr, value] -> []
    pub(crate) fn emit_vec_push(&mut self) {
        self.emit_op(vector::VEC_PUSH);
    }

    /// Emit VEC_POP: Stack: [vec_addr] -> [value]
    pub(crate) fn emit_vec_pop(&mut self) {
        self.emit_op(vector::VEC_POP);
    }

    /// Emit VEC_GET: Stack: [vec_addr, index] -> [value]
    pub(crate) fn emit_vec_get(&mut self) {
        self.emit_op(vector::VEC_GET);
    }

    /// Emit VEC_SET: Stack: [vec_addr, index, value] -> []
    pub(crate) fn emit_vec_set(&mut self) {
        self.emit_op(vector::VEC_SET);
    }

    /// Emit VEC_REPEAT: Stack: [value, count, elem_size] -> [vec_addr]
    pub(crate) fn emit_vec_repeat(&mut self) {
        self.emit_op(vector::VEC_REPEAT);
    }

    /// Emit VEC_CLEAR: Stack: [vec_addr] -> []
    pub(crate) fn emit_vec_clear(&mut self) {
        self.emit_op(vector::VEC_CLEAR);
    }

    /// Emit VEC_RESERVE: Stack: [vec_addr, additional] -> []
    pub(crate) fn emit_vec_reserve(&mut self) {
        self.emit_op(vector::VEC_RESERVE);
    }

    // =========================================================================
    // String Operations
    // =========================================================================

    /// Emit STR_NEW: Stack: [capacity] -> [str_addr]
    pub(crate) fn emit_str_new(&mut self) {
        self.emit_op(string::STR_NEW);
    }

    /// Emit STR_LEN: Stack: [str_addr] -> [length]
    pub(crate) fn emit_str_len(&mut self) {
        self.emit_op(string::STR_LEN);
    }

    /// Emit STR_PUSH: Stack: [str_addr, byte] -> []
    pub(crate) fn emit_str_push(&mut self) {
        self.emit_op(string::STR_PUSH);
    }

    /// Emit STR_GET: Stack: [str_addr, index] -> [byte]
    pub(crate) fn emit_str_get(&mut self) {
        self.emit_op(string::STR_GET);
    }

    /// Emit STR_SET: Stack: [str_addr, index, byte] -> []
    pub(crate) fn emit_str_set(&mut self) {
        self.emit_op(string::STR_SET);
    }

    /// Emit STR_CMP: Stack: [str1_addr, str2_addr] -> [result]
    pub(crate) fn emit_str_cmp(&mut self) {
        self.emit_op(string::STR_CMP);
    }

    /// Emit STR_EQ: Stack: [str1_addr, str2_addr] -> [0/1]
    pub(crate) fn emit_str_eq(&mut self) {
        self.emit_op(string::STR_EQ);
    }

    /// Emit STR_HASH: Stack: [str_addr] -> [hash]
    pub(crate) fn emit_str_hash(&mut self) {
        self.emit_op(string::STR_HASH);
    }

    /// Emit STR_CONCAT: Stack: [str1_addr, str2_addr] -> [new_str_addr]
    pub(crate) fn emit_str_concat(&mut self) {
        self.emit_op(string::STR_CONCAT);
    }

    // =========================================================================
    // Heap Operations
    // =========================================================================

    /// Emit HEAP_ALLOC: Stack: [size] -> [address]
    pub(crate) fn emit_heap_alloc(&mut self) {
        self.emit_op(heap::HEAP_ALLOC);
    }

    /// Emit HEAP_FREE: Stack: [address] -> []
    pub(crate) fn emit_heap_free(&mut self) {
        self.emit_op(heap::HEAP_FREE);
    }

    /// Emit HEAP_LOAD64: Stack: [address] -> [value]
    pub(crate) fn emit_heap_load64(&mut self) {
        self.emit_op(heap::HEAP_LOAD64);
    }

    /// Emit HEAP_STORE64: Stack: [address, value] -> []
    pub(crate) fn emit_heap_store64(&mut self) {
        self.emit_op(heap::HEAP_STORE64);
    }

    // =========================================================================
    // Native Operations
    // =========================================================================

    /// Emit NATIVE_READ: Read from input buffer
    /// NATIVE_READ_REG <reg:u8> <offset:u16>
    pub(crate) fn emit_native_read_reg(&mut self, reg: u8, offset: u16) {
        self.emit_op(control::NATIVE_READ_REG);
        self.emit_reg(reg);
        self.emit_encoded_offset(offset);
    }

    pub(crate) fn emit_native_read(&mut self, offset: u16) {
        self.emit_op(native::NATIVE_READ);
        self.emit_u16(offset);
    }

    /// Emit NATIVE_CALL: Call external function by index
    /// Format: NATIVE_CALL <func_index: u8> <arg_count: u8>
    pub(crate) fn emit_native_call(&mut self, func_index: u8, arg_count: u8) {
        self.emit_op(native::NATIVE_CALL);
        self.emit(func_index);
        self.emit(arg_count);
        // 栈账：弹掉 arg_count 个实参，压回 1 个返回值。参数个数是操作数，
        // opcode 那张表看不见，所以在这里补记（表里 NATIVE_CALL 记的是 0）。
        self.stack_effect(1 - arg_count as i32);
    }

    // =========================================================================
    // Control Flow
    // =========================================================================

    /// Emit CMP instruction
    pub(crate) fn emit_cmp(&mut self) {
        self.emit_op(control::CMP);
    }
}

impl Compiler {
    /// MOV_REG dst, src
    pub(crate) fn emit_mov_reg(&mut self, dst: u8, src: u8) {
        self.emit_op(register::MOV_REG);
        self.emit_reg(dst);
        self.emit_reg(src);
    }

    /// MOV_IMM dst, value:u64
    pub(crate) fn emit_mov_imm(&mut self, dst: u8, value: u64) {
        self.emit_op(register::MOV_IMM);
        self.emit_reg(dst);
        trace_operand(&value.to_le_bytes());
        self.bytecode.extend_from_slice(&value.to_le_bytes());
    }

    /// ADD_REG_IMM dst, imm:u32
    pub(crate) fn emit_add_reg_imm(&mut self, dst: u8, imm: u32) {
        if self.use_fused_fallback() {
            // Paranoid：融合形态回退——这条指令本来既不进 MBA 也不进替换
            self.emit_fused_fallback_imm(dst, imm, ArithOp::Add);
            return;
        }
        note_fused_plain();
        self.emit_op(control::ADD_REG_IMM);
        self.emit_reg(dst);
        trace_operand(&imm.to_le_bytes());
        self.bytecode.extend_from_slice(&imm.to_le_bytes());
    }

    /// ADD_REG_REG dst, a, b
    pub(crate) fn emit_add_reg_reg(&mut self, dst: u8, a: u8, b: u8) {
        if self.use_fused_fallback() {
            self.emit_fused_fallback_reg(dst, a, b, ArithOp::Add);
            return;
        }
        note_fused_plain();
        self.emit_op(control::ADD_REG_REG);
        self.emit_reg(dst);
        self.emit_reg(a);
        self.emit_reg(b);
    }

    /// MUL_REG_IMM dst, imm:u32
    pub(crate) fn emit_mul_reg_imm(&mut self, dst: u8, imm: u32) {
        if self.use_fused_fallback() {
            // MUL 没有字节码替身，但回退能让乘数走 ValueCryptor 加密
            self.emit_fused_fallback_imm(dst, imm, ArithOp::Mul);
            return;
        }
        note_fused_plain();
        self.emit_op(control::MUL_REG_IMM);
        self.emit_reg(dst);
        trace_operand(&imm.to_le_bytes());
        self.bytecode.extend_from_slice(&imm.to_le_bytes());
    }

    /// MUL_REG_REG dst, a, b
    pub(crate) fn emit_mul_reg_reg(&mut self, dst: u8, a: u8, b: u8) {
        if self.use_fused_fallback() {
            self.emit_fused_fallback_reg(dst, a, b, ArithOp::Mul);
            return;
        }
        note_fused_plain();
        self.emit_op(control::MUL_REG_REG);
        self.emit_reg(dst);
        self.emit_reg(a);
        self.emit_reg(b);
    }

    pub(crate) fn emit_xor_reg_reg(&mut self, dst: u8, a: u8, b: u8) {
        if self.use_fused_fallback() {
            self.emit_fused_fallback_reg(dst, a, b, ArithOp::Xor);
            return;
        }
        note_fused_plain();
        self.emit_op(control::XOR_REG_REG);
        self.emit_reg(dst);
        self.emit_reg(a);
        self.emit_reg(b);
    }

    pub(crate) fn emit_and_reg_reg(&mut self, dst: u8, a: u8, b: u8) {
        if self.use_fused_fallback() {
            self.emit_fused_fallback_reg(dst, a, b, ArithOp::And);
            return;
        }
        note_fused_plain();
        self.emit_op(control::AND_REG_REG);
        self.emit_reg(dst);
        self.emit_reg(a);
        self.emit_reg(b);
    }

    pub(crate) fn emit_and_reg_imm(&mut self, reg: u8, imm: u32) {
        if self.use_fused_fallback() {
            self.emit_fused_fallback_imm(reg, imm, ArithOp::And);
            return;
        }
        note_fused_plain();
        self.emit_op(control::AND_REG_IMM);
        self.emit_reg(reg);
        for b in imm.to_le_bytes() {
            self.emit(b);
        }
    }

    pub(crate) fn emit_xor_reg_imm(&mut self, reg: u8, imm: u32) {
        if self.use_fused_fallback() {
            self.emit_fused_fallback_imm(reg, imm, ArithOp::Xor);
            return;
        }
        note_fused_plain();
        self.emit_op(control::XOR_REG_IMM);
        self.emit_reg(reg);
        for b in imm.to_le_bytes() {
            self.emit(b);
        }
    }

    pub(crate) fn emit_shr_reg_imm(&mut self, reg: u8, imm: u32) {
        if self.use_fused_fallback() {
            // Paranoid：字节码里不许出现 SHR（含融合形态）。回退成
            // 「读寄存器 → 强制替换形态 → 写回」：4 条指令换掉 1 条融合指令，
            // 代价按等级支付（Paranoid 本来就是最贵的一档）。
            // 最后一条改标志位的是 DIV，ZF 语义与融合形态一致。
            self.emit_push_reg(reg);
            self.emit_push_imm_raw(u64::from(imm));
            self.emit_shr_via_div();
            self.emit_pop_reg(reg);
            return;
        }
        note_fused_plain();
        self.emit_op(control::SHR_REG_IMM);
        self.emit_reg(reg);
        for b in imm.to_le_bytes() {
            self.emit(b);
        }
    }

    pub(crate) fn emit_sar_reg_imm(&mut self, reg: u8, imm: u32) {
        if self.use_fused_fallback() {
            // SAR 没有字节码替身（IDIV 向零截断 ≠ SAR 向下取整），但回退能让
            // 移位量走 ValueCryptor 加密，而不是明文写在指令里。
            self.emit_fused_fallback_imm(reg, imm, ArithOp::Sar);
            return;
        }
        note_fused_plain();
        self.emit_op(control::SAR_REG_IMM);
        self.emit_reg(reg);
        for b in imm.to_le_bytes() {
            self.emit(b);
        }
    }
}
