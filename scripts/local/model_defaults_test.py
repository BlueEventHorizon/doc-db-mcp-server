#!/usr/bin/env python3
"""設定の既定のモデルと revision が、準備の手順の表と一致することのテスト（APP-004 EMB-402・PRP-02、DES-004 §6.9）。

DES-004 §6.9: 取得するモデルと revision は `scripts/local/provision_models.py` の固定の表 `MODELS` が正本で、
設定の `local.model`・`local.revision`・`local.rerank_model`・`local.rerank_revision` の既定値は
この表と同じ値とし、一致をテストで確かめる。比べる 3 か所:

- 正本: `provision_models.py` の `MODELS`（1 つ目が Embedding、2 つ目が Rerank）
- `rust/config.rs` の `impl Default for Local` の文字列リテラル
- `doc-db.yaml.example` の最上位の `local:` の節（コメントアウトした行は読まない）

検出できる破り方:
- 3 か所のどれか 1 か所だけの revision・モデル名を変える（準備の手順で取得したモデルと、
  DB に記録するモデルの識別子が食い違い、利用者が気づけない）
- `MODELS` の並び（Embedding が先、Rerank が後）を入れ替える
- `impl Default for Local` の形やキーを変えて値を取り出せなくする、サンプルから `local` の節や
  キーを消す（一致とみなさず、取り出せないことを示して失敗する）

外部へ通信しない。利用者の ~/.doc-db を読まない。Python の標準ライブラリだけを使う（PRP-04）。
"""

import ast
import dataclasses
import re
import sys
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent.parent
CONFIG_RS = ROOT / "rust" / "config.rs"
EXAMPLE = ROOT / "doc-db.yaml.example"
sys.path.insert(0, str(HERE))

import provision_models as pm  # noqa: E402

# 比べるキー（設定の local の節の項目名）
KEYS = ("model", "revision", "rerank_model", "rerank_revision")


def table_values(models) -> tuple:
    """正本の表から 4 つの値を取り出す。(値の dict, 問題の一覧) を返す。

    1 つ目を Embedding、2 つ目を Rerank とする（並び順への依存は、テストで確かめる）。
    """
    if len(models) != 2:
        return {}, [
            f"provision_models.py の MODELS: 2 件（Embedding・Rerank）ではなく {len(models)} 件"
        ]
    embedding, rerank = models
    return {
        "model": embedding.repo,
        "revision": embedding.revision,
        "rerank_model": rerank.repo,
        "rerank_revision": rerank.revision,
    }, []


def config_rs_values(text: str) -> tuple:
    """`impl Default for Local` のブロックの中だけから 4 つの値を取り出す。(値の dict, 問題の一覧) を返す。"""
    where = "rust/config.rs の impl Default for Local"
    block = re.search(
        r"^impl Default for Local \{\n(.*?)^\}", text, re.MULTILINE | re.DOTALL
    )
    if block is None:
        return {}, [f"{where}: ブロックが見つからない"]
    values, problems = {}, []
    for key in KEYS:
        found = re.findall(
            rf'^\s*{key}:\s*"([^"\\]*)"\.into\(\),\s*$', block.group(1), re.MULTILINE
        )
        if len(found) == 1:
            values[key] = found[0]
        elif not found:
            problems.append(f"{where}: {key} の文字列リテラルを取り出せない")
        else:
            problems.append(f"{where}: {key} が {len(found)} 回ある")
    return values, problems


def parse_yaml_scalar(raw: str) -> str:
    """1 行の値から、引用符を外し、行末のコメントを除いた値を返す。"""
    raw = raw.strip()
    if raw[:1] in ('"', "'"):
        quote = raw[0]
        end = raw.find(quote, 1)
        return raw[1:end] if end > 0 else raw[1:]
    return re.split(r"\s+#", raw, maxsplit=1)[0].strip()


def example_values(text: str) -> tuple:
    """最上位の `local:` の節の中の 4 つの値を取り出す。(値の dict, 問題の一覧) を返す。"""
    where = "doc-db.yaml.example の local の節"
    lines = text.splitlines()
    starts = [i for i, line in enumerate(lines) if re.match(r"^local:\s*(#.*)?$", line)]
    if len(starts) != 1:
        if not starts:
            return {}, [f"{where}: 最上位の local: が見つからない"]
        return {}, [f"{where}: 最上位の local: が {len(starts)} 回ある"]
    section = []
    for line in lines[starts[0] + 1 :]:
        stripped = line.strip()
        if stripped and not line[0].isspace() and not stripped.startswith("#"):
            break  # 次の最上位の節
        section.append(line)
    values, problems = {}, []
    for key in KEYS:
        found = [
            parse_yaml_scalar(match.group(1))
            for line in section
            if not line.strip().startswith("#")
            for match in [re.match(rf"^\s+{key}:(.*)$", line)]
            if match
        ]
        if len(found) == 1:
            values[key] = found[0]
        elif not found:
            problems.append(f"{where}: {key} を取り出せない")
        else:
            problems.append(f"{where}: {key} が {len(found)} 回ある")
    return values, problems


def compare(models, config_rs_text: str, example_text: str) -> list:
    """3 か所の値を比べ、食い違いと取り出せない箇所の一覧を返す（空なら一致）。

    ファイルを読まない純粋な関数。テストは、読んだテキストを置き換えて渡す。
    """
    expected, problems = table_values(models)
    sources = (
        ("rust/config.rs", config_rs_values(config_rs_text)),
        ("doc-db.yaml.example", example_values(example_text)),
    )
    for name, (values, extraction_problems) in sources:
        problems += extraction_problems
        for key in KEYS:
            if key in expected and key in values and values[key] != expected[key]:
                problems.append(
                    f"{name}: {key} が {values[key]!r}、"
                    f"provision_models.py の MODELS（正本）は {expected[key]!r}"
                )
    return problems


def replace_once(test: unittest.TestCase, text: str, old: str, new: str) -> str:
    """テキストの old をちょうど 1 か所だけ new に置き換える（置き換えが効いたことを確かめる）。"""
    test.assertEqual(text.count(old), 1, old)
    return text.replace(old, new)


class ModelDefaultsTest(unittest.TestCase):
    def setUp(self):
        self.config_rs = CONFIG_RS.read_text(encoding="utf-8")
        self.example = EXAMPLE.read_text(encoding="utf-8")
        self.models = pm.MODELS
        self.embedding, self.rerank = pm.MODELS

    def other_revision(self, revision: str) -> str:
        return ("0" if revision[0] != "0" else "1") + revision[1:]

    # (a) 実際の 3 つのファイルで食い違いが無い
    def test_real_files_agree_with_the_table(self):
        self.assertEqual(compare(self.models, self.config_rs, self.example), [])
        values, problems = config_rs_values(self.config_rs)
        self.assertEqual(problems, [])
        self.assertEqual(len(values), len(KEYS))
        values, problems = example_values(self.example)
        self.assertEqual(problems, [])
        self.assertEqual(len(values), len(KEYS))

    # 表の並び（1 つ目が Embedding、2 つ目が Rerank）への依存を確かめる
    def test_table_order_is_embedding_then_rerank(self):
        self.assertEqual(len(pm.MODELS), 2)
        self.assertNotIn("reranker", self.embedding.repo)
        self.assertIn("reranker", self.rerank.repo)
        swapped = (self.rerank, self.embedding)
        self.assertNotEqual(compare(swapped, self.config_rs, self.example), [])

    # (b) どれか 1 か所の revision を変えると失敗する
    def test_changed_revision_in_config_rs_is_reported(self):
        old = self.embedding.revision
        text = replace_once(
            self,
            self.config_rs,
            f'revision: "{old}".into(),',
            f'revision: "{self.other_revision(old)}".into(),',
        )
        problems = compare(self.models, text, self.example)
        self.assertEqual(len(problems), 1, problems)
        self.assertIn("rust/config.rs: revision", problems[0])

    def test_changed_rerank_revision_in_example_is_reported(self):
        old = self.rerank.revision
        text = replace_once(
            self,
            self.example,
            f'rerank_revision: "{old}"',
            f'rerank_revision: "{self.other_revision(old)}"',
        )
        problems = compare(self.models, self.config_rs, text)
        self.assertEqual(len(problems), 1, problems)
        self.assertIn("doc-db.yaml.example: rerank_revision", problems[0])

    def test_changed_revision_in_the_table_is_reported(self):
        models = (
            dataclasses.replace(
                self.embedding, revision=self.other_revision(self.embedding.revision)
            ),
            self.rerank,
        )
        problems = compare(models, self.config_rs, self.example)
        # 表が正本なので、残りの 2 か所の両方が食い違いとして報告される
        self.assertEqual(len(problems), 2, problems)
        self.assertTrue(all(": revision が " in p for p in problems), problems)

    # (c) モデル名の食い違いも報告する
    def test_changed_model_name_is_reported(self):
        old = self.rerank.repo
        text = replace_once(
            self,
            self.config_rs,
            f'rerank_model: "{old}".into(),',
            f'rerank_model: "{old}-v2".into(),',
        )
        problems = compare(self.models, text, self.example)
        self.assertEqual(len(problems), 1, problems)
        self.assertIn("rust/config.rs: rerank_model", problems[0])

    # (d) 取り出せないときは、一致とみなさず失敗として報告する
    def test_missing_local_section_in_example_is_reported(self):
        text = replace_once(self, self.example, "\nlocal:\n", "\nlocal_removed:\n")
        problems = compare(self.models, self.config_rs, text)
        self.assertEqual(
            problems,
            ["doc-db.yaml.example の local の節: 最上位の local: が見つからない"],
        )

    def test_missing_rerank_revision_in_config_rs_is_reported(self):
        line = f'            rerank_revision: "{self.rerank.revision}".into(),\n'
        text = replace_once(self, self.config_rs, line, "")
        problems = compare(self.models, text, self.example)
        self.assertEqual(len(problems), 1, problems)
        self.assertIn("rerank_revision の文字列リテラルを取り出せない", problems[0])

    def test_commented_out_key_in_example_is_not_read(self):
        old = f'  revision: "{self.embedding.revision}"'
        text = replace_once(self, self.example, old, "  # " + old.strip())
        problems = compare(self.models, self.config_rs, text)
        self.assertEqual(
            problems, ["doc-db.yaml.example の local の節: revision を取り出せない"]
        )

    def test_missing_impl_block_in_config_rs_is_reported(self):
        text = replace_once(
            self, self.config_rs, "impl Default for Local {", "impl Local2 {"
        )
        problems = compare(self.models, text, self.example)
        self.assertEqual(
            problems,
            ["rust/config.rs の impl Default for Local: ブロックが見つからない"],
        )

    def test_values_outside_the_local_section_are_not_read(self):
        # embedding の節の model（openai の値）を local の値と取り違えない
        _, problems = example_values(
            'embedding:\n  model: "cl-nagoya/ruri-v3-310m"\nlocal:\n  dim: 768\n'
        )
        self.assertIn(
            "doc-db.yaml.example の local の節: model を取り出せない", problems
        )

    def test_scalar_parsing(self):
        self.assertEqual(parse_yaml_scalar(' "a/b"  # comment'), "a/b")
        self.assertEqual(parse_yaml_scalar(" 'a/b'"), "a/b")
        self.assertEqual(parse_yaml_scalar(" abc  # comment"), "abc")
        self.assertEqual(parse_yaml_scalar(" abc"), "abc")


class StdlibOnlyTest(unittest.TestCase):
    # このテストが標準ライブラリ以外を import していない（PRP-04・プロジェクトの方針）
    def test_only_stdlib_is_imported(self):
        tree = ast.parse(Path(__file__).resolve().read_text(encoding="utf-8"))
        for node in ast.walk(tree):
            if isinstance(node, ast.Import):
                names = [alias.name for alias in node.names]
            elif isinstance(node, ast.ImportFrom):
                self.assertEqual(node.level, 0)
                names = [node.module]
            else:
                continue
            for name in names:
                top = name.split(".")[0]
                if top == "provision_models":
                    continue
                self.assertIn(top, sys.stdlib_module_names, name)


if __name__ == "__main__":
    unittest.main()
