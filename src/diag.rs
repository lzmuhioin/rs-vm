//! 运行期诊断设施（仅 debug + std）。
//!
//! 设计前提：**观测手段不能要求重新编译**。宏展开期读环境变量的开关（`AEGIS_DUMP`、
//! `AEGIS_STK`）一旦改动就要 `touch` + 重编译（≈40 秒/轮），而调试一个「产物错值」
//! 问题往往要看十几轮。这里的东西都跑在**运行期**，同一份二进制反复开关即可。
//!
//! 解码只用 `build_config` 里**本构建自己**的表：离线保存的
//! `target/.anticheat_opcode_table` 很容易属于另一次构建（熵池取 `/dev/urandom`，
//! 同一个 key 也不是同一份表），拿它解码会得出错误的指令名。
//!
//! 开关一览（都可运行期切换）：
//! - `AEGIS_BC=1`        进入执行循环时把**最终字节码**反汇编一遍（每个函数调用一次）
//! - `AEGIS_TRACEALL=1`  逐条打印**已执行**的指令（ip / base / 助记符 / 操作数 / 栈深）

/// 进入一次执行循环时的钩子：目前负责 `AEGIS_BC`。
///
/// 三个执行循环（`run_with_native_table` / `run` / `run_with_natives`）都要调它，
/// 否则换一条调用路径观测就静默失效。
#[cfg(all(debug_assertions, feature = "std"))]
#[inline]
pub fn on_enter(code: &[u8]) {
    if std::env::var_os("AEGIS_BC").is_some() {
        disassemble(code);
    }
}

/// 每条已执行指令的钩子：`AEGIS_TRACEALL`。
#[cfg(all(debug_assertions, feature = "std"))]
#[inline]
pub fn on_instruction(ip: usize, raw: u8, code: &[u8], next_ip: usize, depth: usize) {
    if std::env::var_os("AEGIS_TRACEALL").is_none() {
        return;
    }
    let base = crate::build_config::OPCODE_DECODE[raw as usize];
    eprintln!(
        "TRACE ip={ip:>4} raw={raw:02X} base={base:02X} {:<22} sp={depth}{}",
        crate::opcodes::opcode_name(base),
        operands(base, code, next_ip)
    );
}

/// 解码一条指令的操作数，返回 ` r<槽号>(<编码字节>)` / ` #<字面量>` 拼接串。
#[cfg(all(debug_assertions, feature = "std"))]
fn operands(base: u8, code: &[u8], mut p: usize) -> String {
    use crate::build_config::REG_DECODE;
    let mut out = String::new();
    let Some(spec) = crate::opcodes::operand_spec(base) else {
        return out;
    };
    for ch in spec.chars() {
        let width = if ch == 'r' {
            1
        } else {
            ch.to_digit(10).unwrap_or(0) as usize
        };
        if p + width > code.len() {
            break;
        }
        let raw_bytes = &code[p..p + width];
        if ch == 'r' {
            let slot = REG_DECODE[raw_bytes[0] as usize];
            out.push_str(&format!(" r{slot}({:02x})", raw_bytes[0]));
        } else {
            let mut v: u64 = 0;
            for (i, b) in raw_bytes.iter().enumerate() {
                v |= (*b as u64) << (8 * i);
            }
            out.push_str(&format!(" #{v}"));
        }
        p += width;
    }
    out
}

/// 把整段字节码按指令切开，打印 `ip / base / 助记符 / 操作数`。
///
/// 遇到无法识别的指令按「无操作数」处理并继续，保证任何输入都不会卡住。
#[cfg(all(debug_assertions, feature = "std"))]
pub fn disassemble(code: &[u8]) {
    use crate::build_config::OPCODE_DECODE;

    eprintln!("BC len={} 字节", code.len());
    let mut ip = 0usize;
    while ip < code.len() {
        let start = ip;
        let raw = code[ip];
        let base = OPCODE_DECODE[raw as usize];
        ip += 1;
        let mut after = ip;
        // 先按形状推进，再打印（打印用推进后的 ip 之前的字节）
        let ops = operands(base, code, ip);
        if let Some(spec) = crate::opcodes::operand_spec(base) {
            for ch in spec.chars() {
                let w = if ch == 'r' {
                    1
                } else {
                    ch.to_digit(10).unwrap_or(0) as usize
                };
                if after + w > code.len() {
                    break;
                }
                after += w;
            }
        }
        eprintln!(
            "BC {start:04X} base={base:02X} {:<22}{ops}",
            crate::opcodes::opcode_name(base)
        );
        // 只要「相对本条起点」有推进就继续；无操作数指令的 after == 本条起点+1，
        // 不能用 after <= ip 判（那会把所有无操作数指令都当卡死）。
        if after <= start {
            break;
        }
        ip = after;
    }
}

#[cfg(all(test, debug_assertions, feature = "std"))]
mod tests {
    use super::*;

    /// 反汇编必须能吃完任意字节串而不 panic/死循环（诊断工具本身不能成为故障源）。
    #[test]
    fn disassemble_terminates_on_arbitrary_bytes() {
        disassemble(&[0x00, 0xFF, 0x12, 0x34, 0x56]);
        disassemble(&[]);
    }

    /// 操作数解码：寄存器取本构建的 REG_DECODE，字面量按宽度小端拼。
    #[test]
    fn operands_decode_reg_and_literal() {
        // 随便取一个 base opcode，其形状决定读多少字节
        let code = [crate::opcodes::stack::PUSH_REG, 0xAB];
        let s = operands(crate::opcodes::stack::PUSH_REG, &code, 1);
        let slot = crate::build_config::REG_DECODE[0xAB];
        assert_eq!(s, format!(" r{slot}(ab)"));
    }
}
