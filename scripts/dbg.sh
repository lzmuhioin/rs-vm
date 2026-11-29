#!/usr/bin/env bash
# 快速调试回路：把「单用例 / 可读轨迹 / 多 seed 扫描」从全量门禁里拆出来。
#
# 为什么需要它：`./scripts/check.sh` 全量 5–6 分钟，而且很多诊断开关是**编译期**
# 读的（宏展开时），每验证一个假设就要 touch + 重编译。真正需要的是：
#   1. 只跑目标用例（秒级）；
#   2. 轨迹在**运行期**可开关、且带本构建自己的 opcode 助记符（不会拿错表）；
#   3. 多 seed 扫描一条命令跑完 —— 单 seed 全绿根本不算验收（本仓踩过）。
#
# 用法：
#   ./scripts/dbg.sh one   <test-file> [filter]   # 单用例，带 --nocapture
#   ./scripts/dbg.sh trace <test-file> [filter]   # AEGIS_TRACEALL=1 运行期全指令轨迹
#   ./scripts/dbg.sh seeds <test-file> [n]        # 连续 n 个固定 seed 扫描同一用例
#   ./scripts/dbg.sh gate                        # 全量门禁（提交前才跑）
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
  gate)
    ./scripts/check.sh
    ;;
  *)
    sed -n '2,20p' "$0"
    ;;
esac
