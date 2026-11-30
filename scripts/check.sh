#!/usr/bin/env bash
# 作用：RustAegis 单命令自查（clippy 全目标、测试、文档门禁），只读不改文件
set -euo pipefail
cd "$(dirname "$0")/.."

echo "== toolchain =="
rustc --version 2>/dev/null || echo "rustc: 不可用"
cargo --version 2>/dev/null || echo "cargo: 不可用"
cargo clippy --version 2>/dev/null || echo "clippy: 不可用"

case "${1:-}" in
  --docs-only) docs_only=1; fast=0 ;;
  --fast) docs_only=0; fast=1 ;;
  "") docs_only=0; fast=0 ;;
  *) echo "用法: $0 [--fast|--docs-only]"; exit 2 ;;
esac

if [ "$docs_only" -eq 0 ]; then
  if ! command -v cargo >/dev/null 2>&1; then
    echo "SKIP: cargo 不在 PATH（只跑文档门禁）"
    docs_only=1
  fi
fi

# 快速回路：只跑「改了代码生成就必须看」的那几组，给迭代用。
# 提交前仍须跑全量（不带参数），它不是 CI 的替代品。
if [ "$fast" -eq 1 ]; then
  echo "== fast: 编译器单测（regalloc 规格 + 编译期红灯）=="
  (cd vendor/aegis_vm_macro && cargo test --quiet)
  echo "== fast: 表达式语义对拍 + 加密执行/大常量 =="
  cargo test --quiet --test expr_semantics_parity --test value_cryptor
  echo "OK: 快速回路通过（已跳过 clippy、全量用例、文档门禁）"
  exit 0
fi

if [ "$docs_only" -eq 0 ]; then
  echo "== cargo clippy --all-targets =="
  # 三条 restriction lint 专门抓「静默吞错」：`let _ = <Result>` / `result.ok();` /
  # `map_err(|_| …)`。见 docs/adr/accepted/2026-11-29-silent-error-fail-closed.md。
  cargo clippy --all-targets -- -D warnings \
    -W clippy::let_underscore_must_use \
    -W clippy::unused_result_ok \
    -W clippy::map_err_ignore
  echo "== cargo test =="
  cargo test --quiet
  echo "== cargo test（vendor/aegis_vm_macro 编译器单测）=="
  (cd vendor/aegis_vm_macro && cargo test --quiet)

  # CI 有独立的 async_vm / wasm 两个 job。这两条以前只在 CI 上跑，本地门禁看不见：
  # 结果 `antidebug` 特性关掉后 `crate::antidebug` 编不过，本地全绿、CI 红（46353507680）。
  echo "== cargo test --features async_vm（CI 的 async_vm job）=="
  cargo test --quiet --features async_vm

  echo "== cargo build --target wasm32-unknown-unknown（no_std，CI 的 wasm job）=="
  if rustup target list --installed 2>/dev/null | grep -qx wasm32-unknown-unknown; then
    cargo build --quiet --target wasm32-unknown-unknown \
      --no-default-features --features whitebox_lite
  else
    echo "!! SKIP: 未安装 wasm32-unknown-unknown（rustup target add wasm32-unknown-unknown）"
    echo "!! 跳过不等于通过：CI 的 wasm job 会真跑这一条"
  fi
fi

echo "== 文档门禁 =="
python3 scripts/validate_adr.py docs/adr
python3 scripts/check-docs.py

if [ "$docs_only" -eq 1 ]; then
  echo "OK: 文档门禁通过（构建检查未跑）"
else
  echo "OK: 全部检查通过"
fi