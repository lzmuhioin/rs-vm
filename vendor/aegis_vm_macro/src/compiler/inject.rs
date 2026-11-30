//! 反分析注入（emit 期）：语句边界的不透明谓词 + paranoid 档的「真分支死块」。
//!
//! ## 为什么必须在 emit 期而不是 post-pass
//!
//! `compiler/mod.rs::apply_fixups` 在 `finalize()` 里一次性把相对偏移写死成 i16。
//! post-pass 往中间插字节会让已写死的偏移失效 —— `anti_analysis.rs` 就是这么停用的
//! （见 `docs/adr/accepted/2026-11-29-anti-debug-hardening.md`）。在 emit 期插入时，
//! label 偏移与 fixup 位置都取最终坐标，`apply_fixups` 统一算，天然正确。
//!
//! ## 注入物必须自配平
//!
//! 两种形态的栈收支都是 0，所以不会破坏 `stackcheck` 的记账：
//!
//! - standard：`OPAQUE_TRUE; DROP`（+1 −1），纯噪音；
//! - paranoid：`OPAQUE_TRUE; OPAQUE_FALSE; CMP; JZ dead; DROP; DROP; JMP after;
//!   dead: DROP; DROP; HALT_ERR 7; after:`
//!   两个不透明谓词分别恒为 1 与 0 → `CMP` 恒不相等 → `JZ` 恒不跳；死块只能被
//!   「把两个谓词改成相等（或改掉 CMP 结果）」的人踩到，踩到就拿到 `IntegrityFailed`
//!   （码值 7，与运行时 `handle_halt_err` 对齐）。`JZ` 读的是标志位、不吃栈顶，
//!   所以谓词值必须先过 `CMP`，否则分支与谓词无关。
//!
//! 为什么 paranoid 用真分支：跳转本身是 CFG 上的真实边，反编译器必须处理，
//! 而 `PUSH 1; DROP` 一行就能折叠掉。

use super::Compiler;
use crate::opcodes::{control, exec, special, stack};

/// 注入档位。与 `ProtectionLevel` 一一对应，但 `Debug` 归到 `None`（保持可读）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum InjectLevel {
    None,
    Standard,
    Paranoid,
}

impl InjectLevel {
    /// 每条语句之前注入的概率（百分比）。
    fn stmt_percent(self) -> u32 {
        match self {
            InjectLevel::None => 0,
            InjectLevel::Standard => 3,
            InjectLevel::Paranoid => 12,
        }
    }

    /// 函数序言里固定注入几次（与语句概率无关，保证每个函数至少有一条）。
    ///
    /// paranoid 只放 1 条真分支而不是 2 条：微函数（一条表达式）没有「非块尾语句」，
    /// 序言是它唯一的注入点；但 2 条真分支 = 14 条指令，在同 key 的 ABBA 实测里
    /// 把 5 指令 noop 的每次调用从 177 ns 抬到 257 ns（+45%）。1 条保住「每个函数
    /// 至少一个语义陷阱」，代价减半。
    fn prologue_probes(self) -> u32 {
        match self {
            InjectLevel::None => 0,
            InjectLevel::Standard => 1,
            InjectLevel::Paranoid => 1,
        }
    }
}

impl Compiler {
    /// 设定注入档位并初始化确定性随机源。
    ///
    /// 种子 = build seed ^ FNV-1a(函数名)：同一个函数在同一构建里形状固定（可复现），
    /// 换函数/换构建就换形状（不可统计）。
    pub(crate) fn set_inject_level(&mut self, level: InjectLevel, fn_name: &str) {
        let mut name_hash = 0xcbf2_9ce4_8422_2325u64;
        for b in fn_name.as_bytes() {
            name_hash ^= *b as u64;
            name_hash = name_hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        self.inject_level = level;
        self.inject_rng = crate::crypto::get_opcode_table().get_seed() ^ name_hash;
    }

    fn inject_rand(&mut self) -> u32 {
        self.inject_rng = self
            .inject_rng
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.inject_rng >> 33) as u32
    }

    /// 函数序言注入。放在参数提升之后、函数体之前。
    pub(crate) fn inject_prologue(&mut self) {
        // paranoid 档：先盖一枚开始时间戳（`TIMING_CHECK` 的第一次调用只记录时间），
        // 返回前再由 `inject_epilogue` 盖第二枚并比较。standard/None 不发射，
        // 因为一次时钟读 ≈20 ns，对 160 ns 的微调用就是 12%。
        if self.inject_level == InjectLevel::Paranoid {
            self.emit_op(special::TIMING_CHECK);
        }
        for _ in 0..self.inject_level.prologue_probes() {
            self.inject_probe();
        }
    }

    /// 返回前的时间戳（paranoid 专有）。
    ///
    /// 调用点有两处：`Expr::Return` 就地发射的那条 `HALT`，以及 `finalize` 补的收尾
    /// `HALT`。**不能**在 `emit_op` 里统一拦 HALT —— 那样 `finalize` 里
    /// `apply_fixups()` 之后追加的指令会打乱调用方对偏移的假设，而这里拼进去的
    /// 是一条既无 label 也无操作数的指令，放在 fixup 之后是安全的。
    pub(crate) fn inject_epilogue(&mut self) {
        if self.inject_level == InjectLevel::Paranoid {
            self.emit_op(special::TIMING_CHECK);
        }
    }

    /// 语句边界按概率注入（在语句**之前**，所以块尾表达式的返回值不受影响）。
    pub(crate) fn inject_stmt_probe(&mut self) {
        let pct = self.inject_level.stmt_percent();
        if pct == 0 {
            return;
        }
        if self.inject_rand() % 100 < pct {
            self.inject_probe();
        }
    }

    /// 注入一条自配平探针。
    ///
    /// paranoid 的形态：`OPAQUE_TRUE; OPAQUE_FALSE; CMP; JZ dead; DROP; DROP; JMP after;
    /// dead: HALT_ERR 7; after:` —— 两个不透明谓词分别是「恒 1」「恒 0」（都由 instruction_count
    /// 算出来，不是字面量），`CMP` 恒不相等 → ZF=0 → `JZ` 恒不跳。谁把这俩谓词改成相等
    /// （或直接把 CMP 结果改掉），就落进死块的 `HALT_ERR 7`（= IntegrityFailed）。
    ///
    /// 栈收支：`+1 +1 −1 −1 = 0`；`CMP` 按运行时语义**不消耗**操作数（弹回再压回），
    /// 所以两条 `DROP` 必须在 `JZ` 之后——先 DROP 会改掉栈上那两个被比较的值。
    fn inject_probe(&mut self) {
        match self.inject_level {
            InjectLevel::None => {}
            InjectLevel::Standard => {
                self.emit_op(special::OPAQUE_TRUE);
                self.emit_op(stack::DROP);
            }
            InjectLevel::Paranoid => {
                let base = self.unique_label("ad");
                let dead = format!("{base}_dead");
                let after = format!("{base}_after");
                self.emit_op(special::OPAQUE_TRUE);
                self.emit_op(special::OPAQUE_FALSE);
                self.emit_op(control::CMP);
                self.emit_jump(control::JZ, &dead);
                self.emit_op(stack::DROP);
                self.emit_op(stack::DROP);
                self.emit_jump(control::JMP, &after);
                self.mark_label(&dead);
                // 死块里把两个谓词值清掉，让落点深度与 `after` 一致（否则 mark_label(after)
                // 会看到 +2 的假失衡）；然后带着 IntegrityFailed 停机。
                self.emit_op(stack::DROP);
                self.emit_op(stack::DROP);
                self.emit_op(exec::HALT_ERR);
                // 操作数是明文错误码：7 = IntegrityFailed（见 handle_halt_err）
                self.bytecode.push(7);
                self.mark_label(&after);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::opcodes::{control, exec, special, stack};

    fn encoded(op: u8) -> u8 {
        crate::crypto::get_opcode_table().encode(op)
    }

    fn compiler_at(level: InjectLevel) -> Compiler {
        let mut c = Compiler::with_options(true, true);
        c.set_inject_level(level, "sample_fn");
        c
    }

    #[test]
    fn none_level_emits_nothing() {
        let mut c = compiler_at(InjectLevel::None);
        let before = c.pos();
        c.inject_prologue();
        c.inject_stmt_probe();
        assert_eq!(c.pos(), before, "None 档不得发射任何字节");
    }

    #[test]
    fn standard_probe_is_opaque_true_then_drop() {
        let mut c = compiler_at(InjectLevel::Standard);
        c.inject_probe();
        assert_eq!(c.bytecode, vec![encoded(special::OPAQUE_TRUE), encoded(stack::DROP)]);
    }

    #[test]
    fn paranoid_probe_is_a_real_branch_with_error_dead_block() {
        let mut c = compiler_at(InjectLevel::Paranoid);
        c.inject_probe();
        let bc = &c.bytecode;
        assert!(bc.contains(&encoded(special::OPAQUE_TRUE)), "缺少不透明谓词 TRUE");
        assert!(bc.contains(&encoded(special::OPAQUE_FALSE)), "缺少不透明谓词 FALSE");
        assert!(bc.contains(&encoded(control::CMP)), "缺少把谓词变成标志位的 CMP");
        assert!(bc.contains(&encoded(control::JZ)), "缺少真分支 JZ");
        assert!(bc.contains(&encoded(control::JMP)), "缺少跳过死块的 JMP");
        assert!(bc.contains(&encoded(exec::HALT_ERR)), "死块里没有 HALT_ERR");
        // 死块里的错误码必须是 IntegrityFailed(7)，不是随手一个数
        let at = bc
            .iter()
            .position(|b| *b == encoded(exec::HALT_ERR))
            .expect("HALT_ERR 位置");
        assert_eq!(bc[at + 1], 7, "死块错误码应为 7 = IntegrityFailed");
        // CMP 必须在 JZ 之前：否则标志位来自上一条不相关指令，分支不再由谓词决定
        let cmp_at = bc.iter().position(|b| *b == encoded(control::CMP)).unwrap();
        let jz_at = bc.iter().position(|b| *b == encoded(control::JZ)).unwrap();
        assert!(cmp_at < jz_at, "CMP 必须在 JZ 之前");
    }

    /// 注入前后栈账必须为零；否则 `stackcheck` 会在整个仓库的用例上炸。
    #[test]
    fn probes_are_stack_neutral() {
        for level in [InjectLevel::Standard, InjectLevel::Paranoid] {
            let mut c = compiler_at(level);
            c.stack_check = true;
            let before = c.stack_depth;
            c.inject_probe();
            c.inject_probe();
            assert_eq!(c.stack_depth, before, "{level:?} 档探针不配平");
            assert!(c.stack_fault.is_none(), "{level:?} 档探针触发了栈失衡告警");
        }
    }

    /// paranoid 档每次调用要成对盖两枚时间戳（序言 + 返回前）；standard 一枚都不盖，
    /// 因为一次时钟读 ≈20 ns，对 160 ns 的微调用是 12%。
    #[test]
    fn timing_check_only_in_paranoid_prologue_and_epilogue() {
        let mut paranoid = compiler_at(InjectLevel::Paranoid);
        paranoid.inject_prologue();
        let prologue = paranoid.bytecode.clone();
        assert_eq!(
            prologue
                .iter()
                .filter(|b| **b == encoded(special::TIMING_CHECK))
                .count(),
            1,
            "paranoid 序言必须恰好盖一枚时间戳"
        );

        let mut epi = compiler_at(InjectLevel::Paranoid);
        epi.inject_epilogue();
        assert!(
            epi.bytecode.contains(&encoded(special::TIMING_CHECK)),
            "paranoid 返回前必须盖第二枚时间戳"
        );

        for level in [InjectLevel::None, InjectLevel::Standard] {
            let mut c = compiler_at(level);
            c.inject_prologue();
            c.inject_epilogue();
            assert!(
                !c.bytecode.contains(&encoded(special::TIMING_CHECK)),
                "{level:?} 档不该发射 TIMING_CHECK"
            );
        }
    }
}
