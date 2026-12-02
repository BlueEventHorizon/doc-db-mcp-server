#!/usr/bin/env python3
"""scripts/spec_test_matrix.py の回帰テスト。一時ディレクトリに小さな要件定義書とテストコードを作る。
実際のリポジトリの内容には依存しない。実行: python3 scripts/spec_test_matrix_test.py（make test-scripts）"""

import contextlib
import io
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import spec_test_matrix as matrix  # noqa: E402

REQUIREMENTS = """# 要件定義書

| ID | 要件 |
| --- | --- |
| PUR-01 | 日本語・英語のどんな質問でも、必要な文書を引き当てる |
| LEX-02 | 日本語の文章でも語彙一致が働く |
| **ALL-01** | **候補を合算して返す** |
| TRS-07 | 最終処分を記録する |
| QLT-02 | 品質は評価セットで測る |
| VER-01 | 設計に書いた挙動は動作する |
| DEL-02 | 存在しないパスは警告にする |
| EXP-01 | 廃止された要件 |
| TBD-001 | 未確定事項 |
| top_n | integer |

| 日付 | 変更者 | 内容 |
| --- | --- | --- |
| 2026-12-01 | k2moons | 初版 |
"""

RUST = """
/// 要件 ID: LEX-02。設計: DES §6.2。
#[test]
fn japanese_terms() {}

#[tokio::test]
// TRS-07
async fn disposal_is_logged() {}

#[test]
#[ignore = "未達: 実装中"]
// ALL-01
fn merged_pool() {}

// FNC-001 と SHA-256 と UTF-8 は、要件表の ID ではない
#[test]
fn mentions_unknown_ids() {}

/// DEL-02 だが、テストではない関数
fn helper() {}

// LEX-02 / DES §6.2 / DES §10.1
#[test]
fn second_test_for_lex() {
    // 本体の中のコメント（TRS-07）は、対象にしない
}
"""

DESIGN = """# 設計書

### 11.1 要件・設計とテストの対応表

説明。

### 11.2 評価
"""


class Fixture:
    def __enter__(self):
        self.directory = tempfile.TemporaryDirectory()
        root = Path(self.directory.name)
        self.requirements = root / "requirements.md"
        self.design = root / "design.md"
        self.rust = root / "rust"
        (self.rust / "tests").mkdir(parents=True)
        self.requirements.write_text(REQUIREMENTS, encoding="utf-8")
        self.design.write_text(DESIGN, encoding="utf-8")
        (self.rust / "search.rs").write_text(RUST, encoding="utf-8")
        (self.rust / "tests" / "extra.rs").write_text(
            "#[test]\n// PUR-01\nfn goal() {}\n", encoding="utf-8"
        )
        return self

    def __exit__(self, *exc):
        self.directory.cleanup()

    def args(self, *extra):
        return [
            "--requirements",
            str(self.requirements),
            "--design",
            str(self.design),
            "--rust-dir",
            str(self.rust),
            *extra,
        ]


def run(argv):
    out, err = io.StringIO(), io.StringIO()
    with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
        code = matrix.main(argv)
    return code, out.getvalue(), err.getvalue()


class ParseRequirements(unittest.TestCase):
    def test_collects_table_ids_in_order_and_excludes_retired_and_tbd(self):
        with Fixture() as fx:
            ids = [item for item, _ in matrix.parse_requirements(fx.requirements)]
        self.assertEqual(
            ids, ["PUR-01", "LEX-02", "ALL-01", "TRS-07", "QLT-02", "VER-01", "DEL-02"]
        )

    def test_summary_drops_code_quotes_so_a_trimmed_summary_never_leaves_one_open(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "r.md"
            path.write_text(
                "| LEX-09 | `query` は、" + "あ" * 50 + "(`sync` を含む) |\n",
                encoding="utf-8",
            )
            summary = dict(matrix.parse_requirements(path))["LEX-09"]
        self.assertNotIn("`", summary)
        self.assertTrue(summary.startswith("query は、"))

    def test_summary_is_trimmed_and_bold_removed(self):
        with Fixture() as fx:
            summaries = dict(matrix.parse_requirements(fx.requirements))
        self.assertEqual(summaries["ALL-01"], "候補を合算して返す")
        long_text = "あ" * 60
        fx_text = f"| LEX-09 | {long_text} |\n"
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "r.md"
            path.write_text(fx_text, encoding="utf-8")
            summary = dict(matrix.parse_requirements(path))["LEX-09"]
        self.assertEqual(summary, "あ" * matrix.SUMMARY_CHARS + "…")


class ParseTests(unittest.TestCase):
    def test_extracts_ids_and_design_refs_from_comments_around_test_attributes(self):
        with Fixture() as fx:
            tests = {test["name"]: test for test in matrix.parse_tests(fx.rust)}
        self.assertEqual(tests["search.rs::japanese_terms"]["ids"], ["LEX-02"])
        self.assertEqual(tests["search.rs::japanese_terms"]["design"], ["6.2"])
        # 属性の下のコメント（tokio::test のあと）も拾う。
        self.assertEqual(tests["search.rs::disposal_is_logged"]["ids"], ["TRS-07"])
        self.assertTrue(tests["search.rs::merged_pool"]["ignored"])
        self.assertFalse(tests["search.rs::disposal_is_logged"]["ignored"])
        self.assertEqual(tests["tests/extra.rs::goal"]["ids"], ["PUR-01"])

    def test_non_test_functions_are_ignored(self):
        with Fixture() as fx:
            names = [test["name"] for test in matrix.parse_tests(fx.rust)]
        self.assertNotIn("search.rs::helper", names)


class Classification(unittest.TestCase):
    def rows(self):
        with Fixture() as fx:
            requirements = matrix.parse_requirements(fx.requirements)
            tests = matrix.parse_tests(fx.rust)
        rows, _ = matrix.classify(requirements, tests)
        return {item: (names, status) for item, _, names, status in rows}

    def test_status_per_requirement(self):
        rows = self.rows()
        self.assertEqual(rows["LEX-02"][1], "確認済み")
        self.assertEqual(rows["TRS-07"][1], "確認済み")
        self.assertEqual(
            rows["DEL-02"][1],
            "未検証",
            "コメントにだけある ID は、テスト関数でなければ数えない",
        )
        # テストが 1 本もなく ignore だけなら「未達」。
        self.assertEqual(rows["ALL-01"][1], "未達")
        self.assertEqual(rows["ALL-01"][0], ["search.rs::merged_pool（ignore）"])
        # 評価で確かめる要件と手動の要件は、固定の分類。
        self.assertEqual(rows["QLT-02"][1], "評価で確認")
        self.assertEqual(rows["VER-01"][1], "手動")
        self.assertEqual(rows["PUR-01"][1], "評価で確認")
        self.assertIn("tests/extra.rs::goal", rows["PUR-01"][0])

    def test_multiple_tests_are_all_listed(self):
        names = self.rows()["LEX-02"][0]
        self.assertEqual(
            names, ["search.rs::japanese_terms", "search.rs::second_test_for_lex"]
        )


class Render(unittest.TestCase):
    def block(self):
        with Fixture() as fx:
            return matrix.render(
                matrix.parse_requirements(fx.requirements), matrix.parse_tests(fx.rust)
            )

    def test_table_counts_unverified_list_and_references(self):
        block = self.block()
        self.assertTrue(block.startswith(matrix.START) and block.endswith(matrix.END))
        self.assertIn(
            "| LEX-02 | 日本語の文章でも語彙一致が働く | `search.rs::japanese_terms` / `search.rs::second_test_for_lex` | 確認済み |",
            block,
        )
        self.assertIn(
            "**件数**: 確認済み 2 / 未検証 1 / 未達 1 / 評価で確認 2 / 手動 1（要件 7 件）",
            block,
        )
        self.assertIn("**未検証・未達の ID**: `ALL-01`, `DEL-02`", block)
        self.assertIn("| DES §6.2 |", block)
        self.assertIn("| DES §10.1 |", block)
        # 要件表にない ID は、FNC-* だけを別表にする（SHA-256・UTF-8 は拾わない）。
        self.assertIn("| FNC-001 |", block)
        self.assertNotIn("SHA-256", block)
        self.assertNotIn("UTF-8", block)

    def test_output_is_deterministic(self):
        self.assertEqual(self.block(), self.block())


class WriteAndCheck(unittest.TestCase):
    def test_check_fails_without_markers_then_write_inserts_under_the_heading(self):
        with Fixture() as fx:
            code, _, err = run(fx.args("--check"))
            self.assertEqual(code, 1)
            self.assertIn("マーカー", err)
            code, _, _ = run(fx.args("--write"))
            self.assertEqual(code, 0)
            text = fx.design.read_text(encoding="utf-8")
            heading = text.index("### 11.1")
            self.assertTrue(heading < text.index(matrix.START) < text.index("説明。"))
            self.assertIn("### 11.2 評価", text)
            code, out, _ = run(fx.args("--check"))
            self.assertEqual(code, 0, out)

    def test_write_replaces_an_existing_block_and_keeps_the_rest(self):
        with Fixture() as fx:
            run(fx.args("--write"))
            before = fx.design.read_text(encoding="utf-8")
            (fx.rust / "tests" / "more.rs").write_text(
                "#[test]\n// DEL-02\nfn deletes() {}\n", encoding="utf-8"
            )
            self.assertEqual(
                run(fx.args("--check"))[0], 1, "テストを足したら、表は古い"
            )
            run(fx.args("--write"))
            after = fx.design.read_text(encoding="utf-8")
            self.assertNotEqual(before, after)
            self.assertEqual(after.count(matrix.START), 1)
            self.assertIn("`tests/more.rs::deletes`", after)
            self.assertTrue(after.startswith("# 設計書"))
            self.assertEqual(run(fx.args("--check"))[0], 0)

    def test_check_ignores_table_padding_changes_by_a_formatter(self):
        with Fixture() as fx:
            run(fx.args("--write"))
            text = fx.design.read_text(encoding="utf-8")
            padded = text.replace("| --- |", "| ------ |").replace(
                "| 要件 ID |", "|  要件 ID  |"
            )
            self.assertNotEqual(text, padded)
            fx.design.write_text(padded, encoding="utf-8")
            self.assertEqual(run(fx.args("--check"))[0], 0)

    def test_stdout_mode_prints_the_block_and_does_not_touch_the_design(self):
        with Fixture() as fx:
            code, out, _ = run(fx.args())
            self.assertEqual(code, 0)
            self.assertIn(matrix.START, out)
            self.assertEqual(fx.design.read_text(encoding="utf-8"), DESIGN)

    def test_no_requirements_is_an_error(self):
        with Fixture() as fx:
            fx.requirements.write_text("# 要件なし\n", encoding="utf-8")
            code, _, err = run(fx.args())
            self.assertEqual(code, 2)
            self.assertIn("要件 ID が 1 件も見つかりません", err)


if __name__ == "__main__":
    unittest.main()
