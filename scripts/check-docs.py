#!/usr/bin/env python3
"""文档门禁：AGENTS 预算/条目行数、CLAUDE 指针、相对链接可达、子代理契约五段、
代码围栏配对、`文件:行号` 引用有效、特性表与 Cargo.toml 一致、错误码范围与代码一致。

用法: python3 scripts/check-docs.py [--root DIR]
退出码 0=通过，1=有错误。stdlib-only，可在任意 checkout 上跑。

**刻意不查**（记下来，免得下次重复讨论）：
- 章节锚点（`file.md#小节`）：全仓只有 2 条，slug 规则（中文/emoji）实现成本高于收益。
- 不带行号的裸路径：ADR 里大量出现「故意不存在的路径」做反例（`rust-toolchain.toml`、
  `CONTRIBUTING.md`、`build_config.rs`（OUT_DIR 生成）、`vendor/.../crypto.rs`），
  逐条判定要维护白名单，实测 183 条误报 → 只查带行号的引用（那才是会腐烂的东西）。
"""
from __future__ import annotations

import os
import re
import sys
import tomllib
from pathlib import Path

# 预算：首版正文实测 2361 字符（2026-11-23），留约 14% 余量。加节前先量余量。
AGENTS_BUDGET = 2700
CLAUDE_BUDGET = 400
MAX_BULLET_LINES = 3
CONTRACT_HEADINGS = ["### SUMMARY", "### EVIDENCE", "### CHANGES", "### RISKS", "### BLOCKERS"]
LINK_RE = re.compile(r"\[[^\]]*\]\(([^)\s]+)\)")
FENCE_RE = re.compile(r"^\s*(```|~~~)")
# `path/to/file.rs:76` / `file.rs:215-216`（反引号内）。只认带行号的，见模块注释。
LINEREF_RE = re.compile(r"`([\w./\-]+\.[A-Za-z0-9_]{1,8}):(\d+)(?:-(\d+))?`")
FEATURE_ROW_RE = re.compile(r"^\|\s*`([a-zA-Z_][\w]*)`", re.M)
DEFAULT_ROW_RE = re.compile(r"^\|\s*`default\s*=\s*([^`|]+)`", re.M)
CODE_RANGE_RE = re.compile(r"E(\d{2})\s*[-–]\s*E(\d{2})")
SKIP_DIRS = {"target", "node_modules", ".git", ".venv", "__pycache__"}
# 行号引用的扩展名白名单：只查「文件内容会变长变短」的源码/文档
LINEREF_EXTS = {".rs", ".toml", ".md", ".sh", ".py", ".lock", ".yml", ".yaml", ".json"}


def check_agents(root: Path, errs: list[str]) -> int:
    p = root / "AGENTS.md"
    if not p.is_file():
        errs.append("AGENTS.md: 常令文件不存在")
        return 0
    text = p.read_text(encoding="utf-8")
    if len(text) > AGENTS_BUDGET:
        errs.append(f"AGENTS.md: 超出预算 {len(text)}/{AGENTS_BUDGET} 字符（先搬层再压，别直接提预算）")
    block: list[str] = []
    blocks: list[list[str]] = []
    for ln in text.splitlines():
        if ln.startswith("- "):
            if block:
                blocks.append(block)
            block = [ln]
        elif block and ln.strip():
            block.append(ln)
        elif block:
            blocks.append(block)
            block = []
    if block:
        blocks.append(block)
    for b in blocks:
        if len(b) > MAX_BULLET_LINES:
            errs.append(f"AGENTS.md: 常令条目前 {MAX_BULLET_LINES} 行内放不下: {b[0][:32]}…")
    return len(blocks)


def check_claude(root: Path, errs: list[str]) -> None:
    p = root / "CLAUDE.md"
    if not p.is_file():
        errs.append("CLAUDE.md: 入口文件不存在")
        return
    text = p.read_text(encoding="utf-8")
    if not any(ln.strip() == "@AGENTS.md" for ln in text.splitlines()):
        errs.append("CLAUDE.md: 缺少一行原样的 '@AGENTS.md' 导入")
    if any(ln.startswith("##") for ln in text.splitlines()):
        errs.append("CLAUDE.md: 出现二级标题，说明开始复述规则（只许指针）")
    if len(text) > CLAUDE_BUDGET:
        errs.append(f"CLAUDE.md: 超出指针预算 {len(text)}/{CLAUDE_BUDGET} 字符")


def markdown_files(root: Path) -> list[Path]:
    files = [root / n for n in ("README.md", "AGENTS.md", "CLAUDE.md", "DEVELOPMENT.md")]
    docs = root / "docs"
    if docs.is_dir():
        files.extend(sorted(docs.rglob("*.md")))
    return [f for f in files if f.is_file()]


def check_links(files: list[Path], errs: list[str]) -> int:
    total = 0
    for f in files:
        in_fence = False
        for i, ln in enumerate(f.read_text(encoding="utf-8").splitlines(), 1):
            if FENCE_RE.match(ln):
                in_fence = not in_fence
                continue
            if in_fence:
                continue
            for target in LINK_RE.findall(ln):
                if target.startswith(("#", "http://", "https://", "mailto:")):
                    continue
                total += 1
                rel = target.split("#", 1)[0]
                if not rel:
                    continue
                if not (f.parent / rel).exists():
                    errs.append(f"{f.relative_to(f.parent.parent)}:{i}: 死链 {target}")
    return total


def _rel(root: Path, f: Path) -> str:
    try:
        return f.relative_to(root).as_posix()
    except ValueError:
        return f.name


def check_fences(root: Path, files: list[Path], errs: list[str]) -> None:
    """未闭合的围栏会把后面全部内容当代码，链接/行号检查会静默失效。"""
    for f in files:
        depth = 0
        for ln in f.read_text(encoding="utf-8").splitlines():
            if FENCE_RE.match(ln):
                depth = 1 - depth
        if depth:
            errs.append(
                f"{_rel(root, f)}: 代码围栏未闭合（``` 数目为奇数），后续内容的检查会失效"
            )


def repo_paths(root: Path) -> list[str]:
    out: list[str] = []
    for base, dirs, names in os.walk(root):
        dirs[:] = [d for d in dirs if d not in SKIP_DIRS]
        rel_base = Path(base).relative_to(root).as_posix()
        for n in names:
            out.append(n if rel_base == "." else f"{rel_base}/{n}")
    return out


def resolve_ref(root: Path, paths: list[str], ref: str) -> tuple[Path | None, bool]:
    """返回 (文件, 是否歧义)。歧义时不报错——`mod.rs:315` 这种写法无法唯一定位。"""
    exact = root / ref
    if exact.is_file():
        return exact, False
    hits = [p for p in paths if p.endswith("/" + ref) or p == ref]
    if len(hits) == 1:
        return root / hits[0], False
    return None, len(hits) > 1


def check_line_refs(root: Path, files: list[Path], errs: list[str]) -> int:
    """`src/foo.rs:76` 这类引用：文件必须能定位到，行号不得超过文件总行数。"""
    paths = repo_paths(root)
    total = 0
    for f in files:
        in_fence = False
        for i, ln in enumerate(f.read_text(encoding="utf-8").splitlines(), 1):
            if FENCE_RE.match(ln):
                in_fence = not in_fence
                continue
            if in_fence:
                continue
            for ref, start, end in LINEREF_RE.findall(ln):
                if "..." in ref or ref.startswith(("/", "~", "./", "../")):
                    continue
                if Path(ref).suffix not in LINEREF_EXTS:
                    continue
                total += 1
                target, ambiguous = resolve_ref(root, paths, ref)
                if target is None:
                    if not ambiguous:
                        errs.append(f"{_rel(root, f)}:{i}: 引用的文件不存在 `{ref}`")
                    continue
                want = max(int(start), int(end) if end else 0)
                have = len(target.read_text(encoding="utf-8", errors="replace").splitlines())
                if want > have:
                    errs.append(
                        f"{_rel(root, f)}:{i}: `{ref}:{start}` 超出文件行数 {have}"
                        f"（文件变短或本来就不对）"
                    )
    return total


def check_features(root: Path, errs: list[str]) -> tuple[int, int]:
    """DEVELOPMENT 的特性表必须与 Cargo.toml 双向一致（漏一行就少一条文档事实）。"""
    cargo = root / "Cargo.toml"
    dev = root / "DEVELOPMENT.md"
    if not (cargo.is_file() and dev.is_file()):
        return 0, 0
    declared = set(tomllib.loads(cargo.read_text(encoding="utf-8")).get("features", {}))
    text = dev.read_text(encoding="utf-8")
    listed = set(FEATURE_ROW_RE.findall(text))
    m = DEFAULT_ROW_RE.search(text)
    if m:
        listed |= {s.strip().strip("`") for s in m.group(1).split(",") if s.strip()}
    for name in sorted(declared - listed - {"default"}):
        errs.append(f"DEVELOPMENT.md: Cargo.toml 的特性 `{name}` 没进特性表")
    for name in sorted(listed - declared):
        errs.append(f"DEVELOPMENT.md: 特性表写了 Cargo.toml 不存在的 `{name}`")
    covered = len(declared & (listed | {"default"}))
    return len(declared), covered


def check_error_range(root: Path, errs: list[str]) -> None:
    """文档里写 `E00-Exx` 就得与 `VmError` 最大码一致（新增错误码时最容易忘）。"""
    src = root / "src/error.rs"
    if not src.is_file():
        return
    codes = [int(v) for v in re.findall(r"^\s+[A-Z]\w+ = (\d+),", src.read_text(encoding="utf-8"), re.M)]
    if not codes:
        errs.append("src/error.rs: 没解析出任何错误码，检查脚本需要更新")
        return
    top = max(codes)
    # 只查「现在时」的对外文档；`docs/adr/**` 记的是历史（可能诚实写着当时的范围），不该被约束。
    scanned = [root / n for n in ("README.md", "AGENTS.md", "DEVELOPMENT.md") if (root / n).is_file()]
    scanned.append(src)
    for f in scanned:
        for i, ln in enumerate(f.read_text(encoding="utf-8").splitlines(), 1):
            for lo, hi in CODE_RANGE_RE.findall(ln):
                if int(hi) != top:
                    errs.append(
                        f"{_rel(root, f)}:{i}: 错误码范围写成 E{lo}-E{hi}，而 VmError 最大码是 E{top:02d}"
                    )


def check_contract(root: Path, errs: list[str]) -> None:
    p = root / "docs/subagents.md"
    if not p.is_file():
        errs.append("docs/subagents.md: 子代理契约文件不存在")
        return
    lines = [ln.strip() for ln in p.read_text(encoding="utf-8").splitlines()]
    pos = []
    for h in CONTRACT_HEADINGS:
        hit = next((i for i, ln in enumerate(lines) if ln.startswith(h)), None)
        if hit is None:
            errs.append(f"docs/subagents.md: 输出契约缺少 '{h}'")
            continue
        pos.append(hit)
    if pos != sorted(pos):
        errs.append("docs/subagents.md: 输出契约五段顺序被打乱")


def check_adr_dirs(root: Path, errs: list[str]) -> None:
    adr = root / "docs/adr"
    if not adr.is_dir():
        errs.append("docs/adr: 决议目录不存在")
    elif not any(adr.glob("*/*.md")):
        errs.append("docs/adr: 没有任何决议记录")


def main(root: Path) -> int:
    errs: list[str] = []
    bullets = check_agents(root, errs)
    check_claude(root, errs)
    check_contract(root, errs)
    check_adr_dirs(root, errs)
    check_error_range(root, errs)
    files = markdown_files(root)
    links = check_links(files, errs)
    check_fences(root, files, errs)
    refs = check_line_refs(root, files, errs)
    feats = check_features(root, errs)
    if errs:
        print("\n".join(errs))
        print(f"\n{len(errs)} 处错误")
        return 1
    print(
        f"通过: {len(files)} 份文档 / {links} 条相对链接 / {refs} 条行号引用"
        f" / 特性表 {feats[1]}/{feats[0]} / AGENTS {bullets} 条常令"
    )
    return 0


if __name__ == "__main__":
    args = sys.argv[1:]
    root = Path(args[args.index("--root") + 1]) if "--root" in args else Path(".")
    sys.exit(main(root))
