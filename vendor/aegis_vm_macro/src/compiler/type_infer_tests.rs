//! 类型推断的边界测试。
//!
//! 核心约束：proc-macro 只看到 `#[vm_protect]` 修饰的函数体，**看不到** crate 里其它
//! 函数的签名，也看不到函数体外声明的结构体。所以「外部函数返回值」的类型是不可知的，
//! 汇编器不许替用户猜 —— 猜错的代价是静默错码（实测 `let x = ret_neg(); x / 2`
//! 把 -8 当无符号除，得到 9223372036854775804，差了一个符号位），或者一条完全离题
//! 的报错（`let p = ret_pair(n); p.lo` 说「Cannot infer struct type from variable 'p'」）。

#[cfg(test)]
mod tests {
    use crate::compiler::CompileError;
    use quote::quote;

    /// 编译一段源码（带栈平衡断言），返回字节码或编译错误。
    fn compile_checked(src: proc_macro2::TokenStream) -> Result<Vec<u8>, CompileError> {
        let func: syn::ItemFn = syn::parse2(src).expect("测试源码应能解析成函数");
        crate::compiler::compile_function_checked(&func, false, false, true, crate::compiler::InjectLevel::None).map(|(code, _)| code)
    }

    fn message(err: CompileError) -> String {
        err.0
    }

    /// 未标注的外部函数返回值参与除法 —— 必须报错，且文案要说清原因和改法。
    #[test]
    fn division_on_untyped_external_call_is_rejected() {
        let err = compile_checked(quote! {
            fn f(n: u64) -> u64 {
                let x = ext(n);
                (x / 2) as u64
            }
        })
        .expect_err("未标注的外部返回值不允许参与除法");

        let msg = message(err);
        assert!(msg.contains("`x` 的类型"), "要点名变量：{msg}");
        assert!(msg.contains("let x: u64"), "要给出改法：{msg}");
        assert!(msg.contains("let x: i64"), "要给出两种改法：{msg}");
    }

    /// 同样的位置，只要标注了类型就能编译（标注是唯一的类型信息来源）。
    #[test]
    fn annotated_signed_division_compiles() {
        compile_checked(quote! {
            fn f(n: u64) -> u64 {
                let x: i64 = ext(n);
                (x / 2) as u64
            }
        })
        .expect("标注 i64 后除法应可用");
    }

    /// 不需要判符号的运算不受影响：加减乘、比较都照旧。
    #[test]
    fn arithmetic_on_untyped_external_call_still_compiles() {
        compile_checked(quote! {
            fn f(n: u64) -> u64 {
                let x = ext(n);
                let y = x + 1;
                let z = y * 2;
                if z > 0 { z } else { 0 }
            }
        })
        .expect("加减乘与比较不该被这道检查波及");
    }

    /// 用户报的场景：字段访问落在不可知类型上。
    #[test]
    fn field_access_on_untyped_external_call_is_rejected() {
        let err = compile_checked(quote! {
            fn f(n: u64) -> u64 {
                let p = ext(n);
                p.lo as u64
            }
        })
        .expect_err("不可知类型上不许算字段偏移");

        let msg = message(err);
        assert!(msg.contains("`p` 的类型"), "要点名变量：{msg}");
        // 更要紧的是说清「原生结构体为什么不能直接用」
        assert!(msg.contains("8 字节"), "要说明 64 位通道的限制：{msg}");
        assert!(msg.contains("布局"), "要说明布局不一致：{msg}");
    }

    /// 标注了宏看不到定义的类型，也是不可知 —— 以前标注会被静默丢弃。
    #[test]
    fn annotation_of_invisible_type_is_unknown_not_discarded() {
        for src in [
            quote! {
                fn f(n: u64) -> u64 {
                    let p: Pair = ext(n);
                    p.lo as u64
                }
            },
            quote! {
                fn f(n: u64) -> u64 {
                    let p: Pair = ext(n);
                    (p / 2) as u64
                }
            },
        ] {
            let err = compile_checked(src).expect_err("宏看不到 Pair 的定义，标注不能让它可用");
            let msg = message(err);
            assert!(msg.contains("`p` 的类型"), "要点名变量：{msg}");
            assert!(
                msg.contains("结构体声明在受保护函数体之外") || msg.contains("函数体外声明"),
                "要指出这是「宏看不到定义」的情况：{msg}"
            );
        }
    }

    /// 函数体内声明的结构体仍要能用 —— 本次改动不能把这条路也堵掉。
    #[test]
    fn struct_declared_inside_function_still_supports_field_access() {
        compile_checked(quote! {
            fn f(n: u64) -> u64 {
                struct S { a: u64, b: u64 }
                let s = S { a: n, b: 2 };
                s.a
            }
        })
        .expect("函数体内声明的结构体必须仍能访问字段");
    }

    /// 标注已知结构体时，标注要真的生效（而不是被当成 Unknown）。
    #[test]
    fn annotation_of_visible_struct_keeps_struct_type() {
        compile_checked(quote! {
            fn f(n: u64) -> u64 {
                struct S { a: u64 }
                let s: S = S { a: n };
                s.a
            }
        })
        .expect("标注宏看得见的结构体应保留 Struct 类型");
    }

    /// `x /= 2` 以前无条件走无符号的 DIV，`i64` 变量也一样。这里只断言它能编译；
    /// 实际选对了哪条指令由运行期测试 `tests/native_return_abi.rs` 断言
    /// （编译产物里的 opcode 会被置换，数字节没有意义）。
    #[test]
    fn div_assign_on_signed_compiles() {
        compile_checked(quote! {
            fn f(n: u64) -> u64 {
                let mut x: i64 = -8;
                x /= 2;
                x as u64
            }
        })
        .expect("i64 的 /= 应可编译");
    }
}
