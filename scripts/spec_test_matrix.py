#!/usr/bin/env python3
"""要件・設計とテストの対応表を生成する（APP-001 VER-02、DES-001 §11.1）。

- 要件定義書の表から、要件 ID を集める（廃止の EXP-*、未確定事項の TBD-* は除く）。
- Rust のテスト（`#[test]` / `#[tokio::test]`）の直前・直後のコメントに書かれた要件 ID と、
  設計書の節の参照（`DES §6.4`）を集める。
- 要件 ID ごとに、テスト名と状態（確認済み / 未検証 / 未達 / 評価で確認 / 手動）を、Markdown の表にする。

使い方:
  python3 scripts/spec_test_matrix.py            表を標準出力へ
  python3 scripts/spec_test_matrix.py --write    設計書の `<!-- spec-matrix:start -->` と `<!-- spec-matrix:end -->` の間を置き換える
  python3 scripts/spec_test_matrix.py --check    設計書の表が最新か確かめる（違えば終了コード 1）

Python 標準ライブラリだけを使う（外部依存は追加しない）。
"""

import argparse
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DEFAULT_REQUIREMENTS = (
    ROOT / "docs/specs/base/requirements/APP-001_doc_db_mcp_server_requirements.md"
)
DEFAULT_DESIGN = ROOT / "docs/specs/base/design/DES-001_doc_db_mcp_server_design.md"
DEFAULT_RUST_DIR = ROOT / "rust"

START = "<!-- spec-matrix:start -->"
END = "<!-- spec-matrix:end -->"
SECTION_HEADING = re.compile(r"^###\s+11\.1\b")

# 表から外す要件 ID の接頭辞（廃止 / 未確定事項）。
EXCLUDED_PREFIXES = ("EXP-", "TBD-")

# テストでは確かめず、`scripts/eval/` の評価で確かめる要件。
EVAL_IDS = {"PUR-01", "PUR-02", "QLT-01", "QLT-02", "QLT-03", "QLT-04", "SPC-04"}
EVAL_EVIDENCE = "scripts/eval/（make eval）"
# 人の判断が要る要件（テストにも評価にも落とせない）。
MANUAL_IDS = {"VER-01", "VER-02", "VER-03", "NFR-07", "NFR-08"}

SUMMARY_CHARS = 40

ID_PATTERN = r"[A-Z]+(?:-[A-Z]+)*-\d+"
REQUIREMENT_ROW = re.compile(rf"^\|\s*(?:\*\*)?({ID_PATTERN})(?:\*\*)?\s*\|(.*)\|\s*$")
COMMENT_ID = re.compile(rf"(?<![A-Za-z0-9-])({ID_PATTERN})(?![A-Za-z0-9])")
DESIGN_REF = re.compile(r"DES\s*§\s*(\d+(?:\.\d+)*)")
TEST_ATTRIBUTE = re.compile(r"^\s*#\[(?:tokio::)?test(?:\(.*\))?\]\s*$")
FUNCTION = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?fn\s+(\w+)")


def parse_requirements(path):
    """要件定義書の表から、要件 ID と要旨を、文書の出現順に返す（[(id, 要旨), ...]）。"""
    found, seen = [], set()
    for line in Path(path).read_text(encoding="utf-8").splitlines():
        match = REQUIREMENT_ROW.match(line)
        if not match:
            continue
        requirement_id = match.group(1)
        if requirement_id.startswith(EXCLUDED_PREFIXES) or requirement_id in seen:
            continue
        seen.add(requirement_id)
        cells = re.split(r"(?<!\\)\|", match.group(2))
        found.append((requirement_id, summarize(cells[0])))
    return found


def summarize(text):
    """要旨にする。強調（`**`）とコードの囲み（`` ` ``）は除く（40 文字で切ると、囲みが閉じなくなり、表が崩れるため）。"""
    text = " ".join(text.replace("**", "").replace("`", "").split())
    if len(text) > SUMMARY_CHARS:
        text = text[:SUMMARY_CHARS] + "…"
    return text


def comment_text(line):
    return re.sub(r"^\s*//[/!]?", "", line)


def parse_tests(rust_dir):
    """Rust のテストを集める。[{name, ids, design, ignored}, ...] を、ファイルと出現の順に返す。"""
    rust_dir = Path(rust_dir)
    tests = []
    for path in sorted(rust_dir.rglob("*.rs")):
        lines = path.read_text(encoding="utf-8").splitlines()
        relative = path.relative_to(rust_dir).as_posix()
        for index, line in enumerate(lines):
            if not TEST_ATTRIBUTE.match(line):
                continue
            block = [line]
            above = index - 1
            while above >= 0 and lines[above].strip().startswith(("//", "#[")):
                block.append(lines[above])
                above -= 1
            below = index + 1
            while below < len(lines) and lines[below].strip().startswith(("//", "#[")):
                block.append(lines[below])
                below += 1
            function = FUNCTION.match(lines[below]) if below < len(lines) else None
            if not function:
                continue
            comments = "\n".join(
                comment_text(item) for item in block if item.strip().startswith("//")
            )
            attributes = "\n".join(
                item for item in block if item.strip().startswith("#[")
            )
            tests.append(
                {
                    "name": f"{relative}::{function.group(1)}",
                    "ids": list(dict.fromkeys(COMMENT_ID.findall(comments))),
                    "design": list(dict.fromkeys(DESIGN_REF.findall(comments))),
                    "ignored": "#[ignore" in attributes,
                }
            )
    return tests


def classify(requirements, tests):
    """要件 ID ごとの（テスト名の一覧、状態）を返す。"""
    by_id = {}
    for test in tests:
        for requirement_id in test["ids"]:
            by_id.setdefault(requirement_id, []).append(test)
    rows = []
    for requirement_id, summary in requirements:
        linked = by_id.get(requirement_id, [])
        names = [
            test["name"] + ("（ignore）" if test["ignored"] else "") for test in linked
        ]
        if requirement_id in EVAL_IDS:
            status, names = "評価で確認", [EVAL_EVIDENCE] + names
        elif requirement_id in MANUAL_IDS:
            status = "手動"
        elif any(not test["ignored"] for test in linked):
            status = "確認済み"
        elif linked:
            status = "未達"
        else:
            status = "未検証"
        rows.append((requirement_id, summary, names, status))
    return rows, by_id


def cell(text):
    return text.replace("|", "\\|").replace("\n", " ")


def code_list(names):
    """テスト名を、コードの書式で ` / ` 区切りにする（重複は 1 つにまとめる）。"""
    return " / ".join("`" + name + "`" for name in dict.fromkeys(names))


def render(requirements, tests):
    rows, by_id = classify(requirements, tests)
    known = {requirement_id for requirement_id, _ in requirements}
    lines = [
        START,
        "（この表は `make spec-matrix` が生成する。手で編集しない。テストのコメントに要件 ID を書いて、再生成する。）",
        "",
        "| 要件 ID | 要件の要旨 | テスト | 状態 |",
        "| --- | --- | --- | --- |",
    ]
    for requirement_id, summary, names, status in rows:
        joined = (
            " / ".join("`" + name + "`" if "::" in name else name for name in names)
            or "—"
        )
        lines.append(
            f"| {requirement_id} | {cell(summary)} | {cell(joined)} | {status} |"
        )
    counts = {}
    for _, _, _, status in rows:
        counts[status] = counts.get(status, 0) + 1
    order = ["確認済み", "未検証", "未達", "評価で確認", "手動"]
    lines += [
        "",
        "**件数**: "
        + " / ".join(f"{status} {counts.get(status, 0)}" for status in order)
        + f"（要件 {len(rows)} 件）",
        "",
    ]
    unverified = [
        requirement_id
        for requirement_id, _, _, status in rows
        if status in ("未検証", "未達")
    ]
    lines.append(
        "**未検証・未達の ID**: "
        + (", ".join(f"`{item}`" for item in unverified) if unverified else "なし")
    )
    design = {}
    for test in tests:
        for section in test["design"]:
            design.setdefault(section, []).append(test["name"])
    if design:
        lines += [
            "",
            "**設計の節とテスト**（テストのコメントに `DES §6.4` のように書かれたもの）:",
            "",
            "| 設計の節 | テスト |",
            "| --- | --- |",
        ]
        for section in sorted(
            design, key=lambda value: [int(part) for part in value.split(".")]
        ):
            lines.append(
                "| DES §" + section + " | " + cell(code_list(design[section])) + " |"
            )
    unknown = {
        item: names
        for item, names in by_id.items()
        if item not in known and re.fullmatch(r"FNC-\d+", item)
    }
    if unknown:
        lines += [
            "",
            "**要件表にない ID を参照しているテスト**（機能の見出し `FNC-*` など）:",
            "",
            "| ID | テスト |",
            "| --- | --- |",
        ]
        for item in sorted(unknown):
            lines.append(
                "| "
                + item
                + " | "
                + cell(code_list([test["name"] for test in unknown[item]]))
                + " |"
            )
    lines.append(END)
    return "\n".join(lines)


def normalize(block):
    """dprint などが表の桁をそろえても、同じ内容と判定できるように、表の空白を正規化する。"""
    result = []
    for line in block.strip().splitlines():
        stripped = line.strip()
        if not stripped:
            continue
        if stripped.startswith("|"):
            cells = [
                item.strip() for item in re.split(r"(?<!\\)\|", stripped.strip("|"))
            ]
            cells = [
                "---" if re.fullmatch(r":?-{3,}:?", item) else item for item in cells
            ]
            result.append("| " + " | ".join(cells) + " |")
        else:
            result.append(stripped)
    return "\n".join(result)


def current_block(text):
    start, end = text.find(START), text.find(END)
    if start < 0 or end < start:
        return None
    return text[start : end + len(END)]


def write_block(text, block):
    existing = current_block(text)
    if existing is not None:
        return text.replace(existing, block)
    lines = text.splitlines(keepends=True)
    for index, line in enumerate(lines):
        if SECTION_HEADING.match(line):
            lines[index + 1 : index + 1] = ["\n", block + "\n"]
            return "".join(lines)
    raise SystemExit("設計書に §11.1 の見出しもマーカーもありません")


def main(argv=None):
    parser = argparse.ArgumentParser(
        description="要件・設計とテストの対応表を生成する（VER-02）"
    )
    parser.add_argument("--requirements", default=str(DEFAULT_REQUIREMENTS))
    parser.add_argument("--design", default=str(DEFAULT_DESIGN))
    parser.add_argument("--rust-dir", default=str(DEFAULT_RUST_DIR))
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument(
        "--write",
        action="store_true",
        help="設計書のマーカーの間を、生成した表で置き換える",
    )
    mode.add_argument(
        "--check",
        action="store_true",
        help="設計書の表が最新か確かめる（違えば終了コード 1）",
    )
    args = parser.parse_args(argv)

    requirements = parse_requirements(args.requirements)
    if not requirements:
        print("要件 ID が 1 件も見つかりません: " + args.requirements, file=sys.stderr)
        return 2
    block = render(requirements, parse_tests(args.rust_dir))
    design = Path(args.design)
    if args.write:
        design.write_text(
            write_block(design.read_text(encoding="utf-8"), block), encoding="utf-8"
        )
        print(f"対応表を書きました: {args.design}")
        return 0
    if args.check:
        existing = current_block(design.read_text(encoding="utf-8"))
        if existing is None:
            print(
                f"設計書に {START} と {END} のマーカーがありません。make spec-matrix で作ってください",
                file=sys.stderr,
            )
            return 1
        if normalize(existing) != normalize(block):
            print(
                "対応表が古いです。make spec-matrix で更新してください", file=sys.stderr
            )
            return 1
        print("対応表は最新です")
        return 0
    print(block)
    return 0


if __name__ == "__main__":
    sys.exit(main())
