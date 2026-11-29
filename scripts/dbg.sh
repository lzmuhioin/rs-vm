#!/usr/bin/env bash
# 快速调试回路：把「单用例 / 反汇编 / 轨迹 / 多 seed 扫描 / 快门禁」从全量 CI 里拆出来。
#
# 总原则（见 docs/adr/draft/2026-11-29-fast-debug-tooling.md）：
#   - 观测开关**运行期**生效，同一份二进制反复开关，绝不因为改开关而重编译；
#   - 产物解码只用**本构建自己**的表，不读可能属于别的构建的外部文件；
#   - 单用例是默认路径，全量门禁只在提交前跑；
#   - seed 敏感性用通过率说话，不靠人肉记忆。
#
# 用法：
#   ./scripts/dbg.sh one    <test-file> [filter]   # 单用例（秒级，带 --nocapture）
#   ./scripts/dbg.sh bc     <test-file> [filter]   # AEGIS_BC=1：运行期反汇编最终字节码
#   ./scripts/dbg.sh trace  <test-file> [filter]   # AEGIS_TRACEALL=1：逐条已执行指令
#   ./scripts/dbg.sh seeds  <test-file> [n]        # 连续 n 个固定 seed 扫通过率
#   ./scripts/dbg.sh fast                          # 快速门禁（--fast，≈60 秒）
#   ./scripts/dbg.sh gate                          # 全量门禁（提交前才跑）
#   ./scripts/dbg.sh ls     <test-file>            # 列出用例名（不执行）
set -uo pipefail
cd "$(dirname "$0")/.." || exit 1

cmd=${1:-help}
shift || true

case "$cmd" in
  one)
    t=${1:?用法: dbg.sh one <test-file> [filter]}
    f=${2:-}
    cargo test --test "$t" ${f:+"$f"} -- --nocapture
    ;;
  bc)
    t=${1:?用法: dbg.sh bc <test-file> [filter]}
    f=${2:-}
    # 运行期开关：一次编译之后随时把最终字节码摊开看，不需要重编译宏
    AEGIS_BC=1 cargo test --test "$t" ${f:+"$f"} -- --nocapture
    ;;
  trace)
    t=${1:?用法: dbg.sh trace <test-file> [filter]}
    f=${2:-}
    # 关键：AEGIS_TRACEALL 是**运行期**读的，同一份二进制可反复开关，不用重编译。
    AEGIS_TRACEALL=1 cargo test --test "$t" ${f:+"$f"} -- --nocapture
    ;;
  seeds)
    t=${1:?用法: dbg.sh seeds <test-file> [n]}
    n=${2:-6}
    fails=0
    for i in $(seq 1 "$n"); do
      k="dbg$i"
      out=$(ANTICHEAT_BUILD_KEY="$k" cargo test --quiet --test "$t" 2>&1)
      if echo "$out" | grep -qE "^test result: FAILED"; then
        name=$(echo "$out" | grep -E "^test .* FAILED" | head -1 | tr -d '\r')
        echo "seed=$k  FAIL  $name"
        fails=$((fails + 1))
      else
        echo "seed=$k  PASS"
      fi
    done
    echo "---- $t: $((n - fails))/$n 通过 ----"
    [ "$fails" -eq 0 ]
    ;;
  fast)
    ./scripts/check.sh --fast
    ;;
  gate)
    ./scripts/check.sh
    ;;
  ls)
    t=${1:?用法: dbg.sh ls <test-file>}
    cargo test --test "$t" -- --list
    ;;
  *)
    sed -n '2,26p' "$0"
    ;;
esac
