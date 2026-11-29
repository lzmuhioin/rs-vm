//! Mixed Boolean-Arithmetic (MBA) Transformations
//!
//! Transforms simple arithmetic operations into equivalent but complex
//! boolean-arithmetic expressions that are hard to reverse engineer.
//!
//! ## Theory
//!
//! MBA expressions exploit the relationship between boolean and arithmetic
//! operations. For example:
//!
//! ```text
//! x + y = (x ^ y) + 2 * (x & y)
//! x + y = (x | y) + (x & y)
//! x - y = (x ^ y) - 2 * (~x & y)
//! ```
//!
//! These are mathematically equivalent but much harder to pattern match.
//!
//! ## References
//!
//! - "Hacker's Delight" by Henry S. Warren
//! - VMProtect's mutation engine
//! - OLLVM's MBA pass

use crate::opcodes::{arithmetic, stack};

/// MBA transformation variants for ADD operation
/// x + y = ...
#[derive(Debug, Clone, Copy)]
#[allow(dead_code)]
pub enum AddVariant {
    /// Direct ADD (no transformation)
    Direct,
    /// (x ^ y) + 2 * (x & y)
    XorAndDouble,
    /// (x | y) + (x & y)
    OrAnd,
    /// (2 * (x | y)) - (x ^ y) - reserved for future use
    DoubleOrMinusXor,
}

/// MBA transformation variants for SUB operation
/// x - y = ...
#[derive(Debug, Clone, Copy)]
#[allow(dead_code)]
pub enum SubVariant {
    /// Direct SUB (no transformation)
    Direct,
    /// (x ^ y) - 2 * (~x & y)
    XorMinusNotAndDouble,
    /// x + (~y) + 1 (two's complement)
    TwosComplement,
    /// (x & ~y) - (~x & y) - reserved for future use
    MaskedDifference,
}

/// MBA transformation variants for XOR operation
/// x ^ y = ...
#[derive(Debug, Clone, Copy)]
#[allow(dead_code)]
pub enum XorVariant {
    /// Direct XOR (no transformation)
    Direct,
    /// (x | y) & ~(x & y)
    OrAndNotAnd,
    /// (x & ~y) | (~x & y) - reserved for future use
    MaskedOr,
    /// (x | y) - (x & y)
    OrMinusAnd,
}

/// MBA Transformer - generates obfuscated bytecode sequences
pub struct MbaTransformer {
    /// Entropy seed for variant selection
    seed: u64,
}

/// MBA 变体用的两个草稿寄存器。
///
/// **必须避开变量区（`define_var_internal` 用到 248 就报错，故 0..=247）与表达式
/// 临时池（`compiler/mod.rs` 的 `scratch`，248..=253）**。这两个号是直接写进字节码的
/// （`POP_REG`/`PUSH_REG` 的操作数），编译器看不见，撞上就是静默错值、不崩溃。
const SCRATCH_A: u8 = 254;
const SCRATCH_B: u8 = 255;

impl MbaTransformer {
    /// Create new transformer with given seed
    pub fn new(seed: u64) -> Self {
        Self { seed }
    }

    /// Simple LCG for deterministic randomness
    fn next_random(&mut self) -> u64 {
        self.seed = self.seed.wrapping_mul(0x5DEECE66D).wrapping_add(0xB);
        self.seed
    }

    /// Select ADD variant based on entropy
    ///
    /// 三个混淆变体全部参与（此前 `DoubleOrMinusXor` 从未被选中，等于死代码），
    /// `Direct` 降到 12.5%：直发原指令对反汇编者是最友好的形态，Paranoid 档
    /// 不该有 3/4 的算术是明文。
    fn select_add_variant(&mut self) -> AddVariant {
        match self.next_random() % 8 {
            7 => AddVariant::Direct, // 12.5%，防止字节码无界膨胀
            0 | 3 => AddVariant::XorAndDouble,
            1 | 4 | 5 => AddVariant::OrAnd,
            _ => AddVariant::DoubleOrMinusXor,
        }
    }

    /// Select SUB variant based on entropy
    fn select_sub_variant(&mut self) -> SubVariant {
        match self.next_random() % 8 {
            7 => SubVariant::Direct, // 12.5%
            0 | 3 => SubVariant::TwosComplement,
            1 | 4 | 5 => SubVariant::XorMinusNotAndDouble,
            _ => SubVariant::MaskedDifference,
        }
    }

    /// Select XOR variant based on entropy
    fn select_xor_variant(&mut self) -> XorVariant {
        match self.next_random() % 8 {
            7 => XorVariant::Direct, // 12.5%
            0 | 3 => XorVariant::OrMinusAnd,
            1 | 4 | 5 => XorVariant::OrAndNotAnd,
            _ => XorVariant::MaskedOr,
        }
    }

    /// Generate bytecode for ADD with MBA transformation
    /// Stack before: [... y x]  (x on top)
    /// Stack after:  [... result]
    pub fn emit_add(&mut self, output: &mut Vec<u8>, opcode_encoder: impl Fn(u8) -> u8) {
        let variant = self.select_add_variant();

        match variant {
            AddVariant::Direct => {
                // Simple: ADD
                output.push(opcode_encoder(arithmetic::ADD));
            }

            AddVariant::XorAndDouble => {
                // x + y = (x ^ y) + 2 * (x & y)
                // Stack: [y, x] (x is TOS)
                //
                // Save x and y to temp registers, then compute

                output.push(opcode_encoder(stack::DUP));      // [y, x, x]
                output.push(opcode_encoder(stack::POP_REG));
                output.push(crate::crypto::encode_reg(SCRATCH_B)); // R249 = x (temp register)

                output.push(opcode_encoder(stack::SWAP));     // [x, y]
                output.push(opcode_encoder(stack::DUP));      // [x, y, y]
                output.push(opcode_encoder(stack::POP_REG));
                output.push(crate::crypto::encode_reg(SCRATCH_A)); // R248 = y (temp register)

                // Now stack is [x, y], R249=x, R248=y
                // Compute x & y
                output.push(opcode_encoder(arithmetic::AND)); // [x & y]

                // Multiply by 2 (shift left 1)
                output.push(opcode_encoder(stack::PUSH_IMM8));
                output.push(1);
                output.push(opcode_encoder(arithmetic::SHL)); // [2*(x&y)]

                // Now compute x ^ y
                output.push(opcode_encoder(stack::PUSH_REG));
                output.push(crate::crypto::encode_reg(SCRATCH_B)); // push x
                output.push(opcode_encoder(stack::PUSH_REG));
                output.push(crate::crypto::encode_reg(SCRATCH_A)); // push y
                output.push(opcode_encoder(arithmetic::XOR)); // [2*(x&y), x^y]

                // Add them
                output.push(opcode_encoder(arithmetic::ADD)); // [(x^y) + 2*(x&y)]
            }

            AddVariant::OrAnd => {
                // x + y = (x | y) + (x & y)
                // Stack: [y, x]

                // Save x and y to temp registers
                output.push(opcode_encoder(stack::DUP));      // [y, x, x]
                output.push(opcode_encoder(stack::POP_REG));
                output.push(crate::crypto::encode_reg(SCRATCH_B)); // R249 = x

                output.push(opcode_encoder(stack::SWAP));     // [x, y]
                output.push(opcode_encoder(stack::DUP));      // [x, y, y]
                output.push(opcode_encoder(stack::POP_REG));
                output.push(crate::crypto::encode_reg(SCRATCH_A)); // R248 = y

                // Stack: [x, y], R249=x, R248=y
                // Compute x | y
                output.push(opcode_encoder(arithmetic::OR));  // [x | y]

                // Compute x & y
                output.push(opcode_encoder(stack::PUSH_REG));
                output.push(crate::crypto::encode_reg(SCRATCH_B));
                output.push(opcode_encoder(stack::PUSH_REG));
                output.push(crate::crypto::encode_reg(SCRATCH_A));
                output.push(opcode_encoder(arithmetic::AND)); // [x|y, x&y]

                // Add them
                output.push(opcode_encoder(arithmetic::ADD)); // [(x|y) + (x&y)]
            }

            AddVariant::DoubleOrMinusXor => {
                // x + y = 2*(x | y) - (x ^ y)
                // Stack: [y, x]

                // Save x and y
                output.push(opcode_encoder(stack::DUP));
                output.push(opcode_encoder(stack::POP_REG));
                output.push(crate::crypto::encode_reg(SCRATCH_B)); // R249 = x

                output.push(opcode_encoder(stack::SWAP));
                output.push(opcode_encoder(stack::DUP));
                output.push(opcode_encoder(stack::POP_REG));
                output.push(crate::crypto::encode_reg(SCRATCH_A)); // R248 = y

                // Compute x | y
                output.push(opcode_encoder(arithmetic::OR));  // [x | y]

                // Multiply by 2
                output.push(opcode_encoder(stack::PUSH_IMM8));
                output.push(1);
                output.push(opcode_encoder(arithmetic::SHL)); // [2*(x|y)]

                // Compute x ^ y
                output.push(opcode_encoder(stack::PUSH_REG));
                output.push(crate::crypto::encode_reg(SCRATCH_B));
                output.push(opcode_encoder(stack::PUSH_REG));
                output.push(crate::crypto::encode_reg(SCRATCH_A));
                output.push(opcode_encoder(arithmetic::XOR)); // [2*(x|y), x^y]

                // Subtract
                output.push(opcode_encoder(arithmetic::SUB)); // [2*(x|y) - (x^y)]
            }
        }
    }

    /// Generate bytecode for SUB with MBA transformation
    /// Stack before: [... y x]  (x on top, result = y - x... wait, need to check stack order)
    /// Actually: SUB pops x, then y, computes y - x... let me verify
    /// Engine: let b = pop, let a = pop, push(a - b) -> so [a, b] -> a - b
    /// So stack [y, x] with x on top -> y - x
    pub fn emit_sub(&mut self, output: &mut Vec<u8>, opcode_encoder: impl Fn(u8) -> u8) {
        let variant = self.select_sub_variant();

        match variant {
            SubVariant::Direct => {
                output.push(opcode_encoder(arithmetic::SUB));
            }

            SubVariant::TwosComplement => {
                // x - y = x + (~y + 1) = x + (-y)
                // Stack: [x, y] where we want x - y
                // Actually with [y, x] on stack (x top), SUB gives y - x
                // So if we want y - x:
                // y - x = y + (~x + 1)

                // Stack: [y, x] (x on top)
                output.push(opcode_encoder(arithmetic::NOT)); // [y, ~x]
                output.push(opcode_encoder(arithmetic::INC)); // [y, ~x+1] = [y, -x]
                output.push(opcode_encoder(arithmetic::ADD)); // [y + (-x)] = [y - x]
            }

            SubVariant::XorMinusNotAndDouble => {
                // a - b = (a ^ b) - 2 * (~a & b)
                // Stack: [a, b] (b on top), we compute a - b

                // Save a and b
                output.push(opcode_encoder(stack::DUP));
                output.push(opcode_encoder(stack::POP_REG));
                output.push(crate::crypto::encode_reg(SCRATCH_B)); // R249 = b

                output.push(opcode_encoder(stack::SWAP));
                output.push(opcode_encoder(stack::DUP));
                output.push(opcode_encoder(stack::POP_REG));
                output.push(crate::crypto::encode_reg(SCRATCH_A)); // R248 = a

                // Stack: [b, a], R249=b, R248=a
                output.push(opcode_encoder(stack::SWAP)); // [a, b]

                // Compute a ^ b
                output.push(opcode_encoder(arithmetic::XOR)); // [a ^ b]

                // Compute ~a & b
                output.push(opcode_encoder(stack::PUSH_REG));
                output.push(crate::crypto::encode_reg(SCRATCH_A)); // push a
                output.push(opcode_encoder(arithmetic::NOT)); // [a^b, ~a]
                output.push(opcode_encoder(stack::PUSH_REG));
                output.push(crate::crypto::encode_reg(SCRATCH_B)); // push b
                output.push(opcode_encoder(arithmetic::AND)); // [a^b, ~a & b]

                // Multiply by 2
                output.push(opcode_encoder(stack::PUSH_IMM8));
                output.push(1);
                output.push(opcode_encoder(arithmetic::SHL)); // [a^b, 2*(~a & b)]

                // Subtract
                output.push(opcode_encoder(arithmetic::SUB)); // [(a^b) - 2*(~a & b)]
            }

            SubVariant::MaskedDifference => {
                // a - b = (a & ~b) - (~a & b)
                // This is a bit-level subtraction

                // Save operands
                output.push(opcode_encoder(stack::DUP));
                output.push(opcode_encoder(stack::POP_REG));
                output.push(crate::crypto::encode_reg(SCRATCH_B)); // R249 = b (top of stack)

                output.push(opcode_encoder(stack::SWAP));
                output.push(opcode_encoder(stack::DUP));
                output.push(opcode_encoder(stack::POP_REG));
                output.push(crate::crypto::encode_reg(SCRATCH_A)); // R248 = a

                output.push(opcode_encoder(stack::DROP)); // drop extra
                output.push(opcode_encoder(stack::DROP)); // drop extra

                // Compute a & ~b
                output.push(opcode_encoder(stack::PUSH_REG));
                output.push(crate::crypto::encode_reg(SCRATCH_A)); // push a
                output.push(opcode_encoder(stack::PUSH_REG));
                output.push(crate::crypto::encode_reg(SCRATCH_B)); // push b
                output.push(opcode_encoder(arithmetic::NOT)); // [a, ~b]
                output.push(opcode_encoder(arithmetic::AND)); // [a & ~b]

                // Compute ~a & b
                output.push(opcode_encoder(stack::PUSH_REG));
                output.push(crate::crypto::encode_reg(SCRATCH_A)); // push a
                output.push(opcode_encoder(arithmetic::NOT)); // [a&~b, ~a]
                output.push(opcode_encoder(stack::PUSH_REG));
                output.push(crate::crypto::encode_reg(SCRATCH_B)); // push b
                output.push(opcode_encoder(arithmetic::AND)); // [a&~b, ~a & b]

                // Subtract
                output.push(opcode_encoder(arithmetic::SUB)); // [(a&~b) - (~a&b)]
            }
        }
    }

    /// Generate bytecode for XOR with MBA transformation
    pub fn emit_xor(&mut self, output: &mut Vec<u8>, opcode_encoder: impl Fn(u8) -> u8) {
        let variant = self.select_xor_variant();

        match variant {
            XorVariant::Direct => {
                output.push(opcode_encoder(arithmetic::XOR));
            }

            XorVariant::OrAndNotAnd => {
                // x ^ y = (x | y) & ~(x & y)

                // Save operands
                output.push(opcode_encoder(stack::DUP));
                output.push(opcode_encoder(stack::POP_REG));
                output.push(crate::crypto::encode_reg(SCRATCH_B)); // R249 = y (top)

                output.push(opcode_encoder(stack::SWAP));
                output.push(opcode_encoder(stack::DUP));
                output.push(opcode_encoder(stack::POP_REG));
                output.push(crate::crypto::encode_reg(SCRATCH_A)); // R248 = x

                // Compute x | y
                output.push(opcode_encoder(arithmetic::OR)); // [x | y]

                // Compute x & y
                output.push(opcode_encoder(stack::PUSH_REG));
                output.push(crate::crypto::encode_reg(SCRATCH_A));
                output.push(opcode_encoder(stack::PUSH_REG));
                output.push(crate::crypto::encode_reg(SCRATCH_B));
                output.push(opcode_encoder(arithmetic::AND)); // [x|y, x&y]

                // NOT and AND
                output.push(opcode_encoder(arithmetic::NOT)); // [x|y, ~(x&y)]
                output.push(opcode_encoder(arithmetic::AND)); // [(x|y) & ~(x&y)]
            }

            XorVariant::MaskedOr => {
                // x ^ y = (x & ~y) | (~x & y)

                // Save operands
                output.push(opcode_encoder(stack::DUP));
                output.push(opcode_encoder(stack::POP_REG));
                output.push(crate::crypto::encode_reg(SCRATCH_B)); // R249 = y

                output.push(opcode_encoder(stack::SWAP));
                output.push(opcode_encoder(stack::DUP));
                output.push(opcode_encoder(stack::POP_REG));
                output.push(crate::crypto::encode_reg(SCRATCH_A)); // R248 = x

                output.push(opcode_encoder(stack::DROP));
                output.push(opcode_encoder(stack::DROP));

                // Compute x & ~y
                output.push(opcode_encoder(stack::PUSH_REG));
                output.push(crate::crypto::encode_reg(SCRATCH_A)); // x
                output.push(opcode_encoder(stack::PUSH_REG));
                output.push(crate::crypto::encode_reg(SCRATCH_B)); // y
                output.push(opcode_encoder(arithmetic::NOT)); // ~y
                output.push(opcode_encoder(arithmetic::AND)); // x & ~y

                // Compute ~x & y
                output.push(opcode_encoder(stack::PUSH_REG));
                output.push(crate::crypto::encode_reg(SCRATCH_A)); // x
                output.push(opcode_encoder(arithmetic::NOT)); // ~x
                output.push(opcode_encoder(stack::PUSH_REG));
                output.push(crate::crypto::encode_reg(SCRATCH_B)); // y
                output.push(opcode_encoder(arithmetic::AND)); // ~x & y

                // OR them
                output.push(opcode_encoder(arithmetic::OR)); // (x&~y) | (~x&y)
            }

            XorVariant::OrMinusAnd => {
                // x ^ y = (x | y) - (x & y)

                // Save operands
                output.push(opcode_encoder(stack::DUP));
                output.push(opcode_encoder(stack::POP_REG));
                output.push(crate::crypto::encode_reg(SCRATCH_B));

                output.push(opcode_encoder(stack::SWAP));
                output.push(opcode_encoder(stack::DUP));
                output.push(opcode_encoder(stack::POP_REG));
                output.push(crate::crypto::encode_reg(SCRATCH_A));

                // Compute x | y
                output.push(opcode_encoder(arithmetic::OR));

                // Compute x & y
                output.push(opcode_encoder(stack::PUSH_REG));
                output.push(crate::crypto::encode_reg(SCRATCH_A));
                output.push(opcode_encoder(stack::PUSH_REG));
                output.push(crate::crypto::encode_reg(SCRATCH_B));
                output.push(opcode_encoder(arithmetic::AND));

                // Subtract
                output.push(opcode_encoder(arithmetic::SUB)); // (x|y) - (x&y)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_add_variants() {
        let mut mba = MbaTransformer::new(12345);
        let mut output = Vec::new();

        // Test that each call produces deterministic output
        mba.emit_add(&mut output, |x| x);
        assert!(!output.is_empty());

        let first_output = output.clone();
        output.clear();

        // Same seed should produce same sequence
        let mut mba2 = MbaTransformer::new(12345);
        mba2.emit_add(&mut output, |x| x);
        assert_eq!(first_output, output);
    }

    #[test]
    fn test_variant_selection() {
        let _mba = MbaTransformer::new(0);

        // Different seeds should eventually produce different variants
        let mut variants_seen = std::collections::HashSet::new();
        for seed in 0..100 {
            let mut m = MbaTransformer::new(seed);
            let v = m.select_add_variant();
            variants_seen.insert(std::mem::discriminant(&v));
        }

        // Should see multiple variants
        assert!(variants_seen.len() > 1);
    }

    /// 三个混淆变体必须都真的会被选中，且 `Direct` 必须是少数。
    ///
    /// 这条是「门槛失效」的报警器：`DoubleOrMinusXor` / `MaskedDifference` /
    /// `MaskedOr` 曾经因为选择器只写了前两个分支而**从未被发射过**（死代码，
    /// 也从没被任何用例执行过）。写成统计断言后，谁再把 Direct 调回 75%
    /// 或者漏掉一个分支，这里立刻红。
    #[test]
    fn all_obfuscated_variants_reachable_direct_is_rare() {
        const N: usize = 8000;
        let mut add = std::collections::HashMap::new();
        let mut sub = std::collections::HashMap::new();
        let mut xor = std::collections::HashMap::new();
        let mut m = MbaTransformer::new(0xC0FFEE);

        for _ in 0..N {
            let k = format!("{:?}", m.select_add_variant());
            *add.entry(k).or_insert(0usize) += 1;
            let k = format!("{:?}", m.select_sub_variant());
            *sub.entry(k).or_insert(0usize) += 1;
            let k = format!("{:?}", m.select_xor_variant());
            *xor.entry(k).or_insert(0usize) += 1;
        }

        for (name, m) in [("ADD", &add), ("SUB", &sub), ("XOR", &xor)] {
            let total: usize = m.values().sum();
            let direct = *m.get("Direct").unwrap_or(&0);
            let direct_pct = 100.0 * direct as f64 / total as f64;
            assert!(
                direct_pct < 20.0,
                "{name} 的 Direct 占比 {direct_pct:.1}% 过高（期望 ~12.5%），明文算术暴露太多"
            );
            // 除 Direct 外必须有 3 个不同变体各出现
            let obf: Vec<_> = m.iter().filter(|(k, _)| k.as_str() != "Direct").collect();
            assert_eq!(obf.len(), 3, "{name} 的混淆变体只有 {} 个被选中过: {:?}", obf.len(), obf);
            for (k, c) in obf {
                assert!(
                    *c * 100 / total >= 5,
                    "{name}::{k} 只占 {}%，选择器分配不均",
                    *c * 100 / total
                );
            }
        }
    }

    /// MBA 直接写进字节码的寄存器操作数**必须**经 `crypto::encode_reg`。
    ///
    /// 运行时的 `read_reg` 一律按寄存器置换表解码。MBA 原来写的是原始 254/255，
    /// 解码后变成 165/150 这类槽——实测 0xFF 被解成 150，正好是 `_i`，于是
    /// 「外层循环只跑一轮」。而且只在部分 seed 下复现：identity 置换时恰好不撞。
    ///
    /// 这里用逆表核对操作数的**解码语义**，所以与具体 seed / 置换内容无关。
    #[test]
    fn mba_register_operands_are_encoded() {
        let mut inv = [0u8; 256];
        for slot in 0..=255u8 {
            inv[crate::crypto::encode_reg(slot) as usize] = slot;
        }

        let mut mba = MbaTransformer::new(12345);
        let mut out = Vec::new();
        let identity = |op: u8| op; // 本测试只关心操作数，不关心 opcode 编码
        mba.emit_add(&mut out, identity);
        mba.emit_sub(&mut out, identity);
        mba.emit_xor(&mut out, identity);

        let mut i = 0;
        let mut seen = 0;
        while i < out.len() {
            let op = out[i];
            if op == stack::POP_REG || op == stack::PUSH_REG {
                let raw = *out.get(i + 1).expect("寄存器指令缺操作数");
                let slot = inv[raw as usize];
                assert!(
                    slot == SCRATCH_A || slot == SCRATCH_B,
                    "MBA 写入了未编码的寄存器操作数 {raw:#04x}（解码为槽 {slot}），\
                     会与活变量撞号：必须 push(crypto::encode_reg(..))"
                );
                seen += 1;
                i += 2;
                continue;
            }
            i += 1;
        }
        assert!(seen > 0, "没有生成任何寄存器形态，测试失效");
    }
}
