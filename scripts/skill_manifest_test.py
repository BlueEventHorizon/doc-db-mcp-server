#!/usr/bin/env python3
"""build-doc-db の manifest（`run_generic_sync.py`）と、query-doc-db の `show_manifest.py` の回帰テスト。

doc-db サーバーには接続しない。検証する不具合（レビューの指摘 3・4）:
- KEY が異なる（安全化で同じ名前になる）manifest が衝突する / 同じ KEY の series が共有される
- 読み込み時に、保存された KEY・series を照合しない
- 並行する add が、互いの追加を落とす（読み込み → 保存の直列化がない）
"""

import contextlib
import importlib.util
import io
from unittest.mock import patch
from types import SimpleNamespace
import json
import multiprocessing
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SKILLS = ROOT / ".claude" / "skills"


def load(name: str, path: Path):
    sys.path.insert(
        0, str(path.parent)
    )  # run_generic_sync が import する docdb_client 用
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


sync = load(
    "run_generic_sync", SKILLS / "build-doc-db" / "scripts" / "run_generic_sync.py"
)
show = load("show_manifest", SKILLS / "query-doc-db" / "scripts" / "show_manifest.py")


def append_with_lock(args):
    """ロックの下で、manifest に 1 件足す（add と同じ「読み込み → 追加 → 保存」）。"""
    directory, name = args
    sync.MANIFEST_DIR = Path(directory)
    with sync.manifest_lock("k", "main"):
        current = sync.load_manifest("k", "main")
        sync.save_manifest("k", "main", current + [name])


class ManifestTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        sync.MANIFEST_DIR = show.MANIFEST_DIR = Path(self.tmp.name)

    def test_invalid_documents_stop_add_and_listing(self):
        path = sync.manifest_path("k", "main")
        new = path.parent / "new.md"
        new.write_text("new")
        args = SimpleNamespace(command="add", key="k", series="main", paths=[str(new)])
        for fields in (
            {},
            *({"documents": v} for v in (None, "x", [1], [""], ["a.md"])),
        ):
            with self.subTest(fields=fields), patch.object(sync, "sync_all") as send:
                path.write_text(json.dumps(dict(key="k", series="main", **fields)))
                with self.assertRaises(SystemExit):
                    sync.execute(args, {".md"})
                send.assert_not_called()
                with patch.object(sys, "argv", ["show", "--key", "k"]):
                    self.assertEqual(show.main(), 1)
        sync.save_manifest("k", "main", [])
        self.assertEqual(sync.load_manifest("k", "main"), [])

    def test_partial_embedding_failure_is_not_success(self):
        args = SimpleNamespace(
            entries_json="[]", timeout=1, wait=1, key="k", series="main", job_id="j"
        )
        for path in SKILLS.glob("*/scripts/docdb_client.py"):
            client = load("client", path)
            with (
                self.subTest(path=path),
                patch.object(client, "Client") as api,
                patch.object(client, "sync_and_wait") as wait,
                contextlib.redirect_stdout(io.StringIO()),
            ):
                for extra, expected in [
                    ({"errors": ["embed"]}, 2),
                    ({"document_errors": [{"code": "EMBEDDING_FAILED"}]}, 2),
                    ({"warnings": ["warning"]}, 0),
                ]:
                    status = dict(status="done", processed=1, failed=0, **extra)
                    wait.return_value = status.copy()
                    api.return_value.call.return_value = status.copy()
                    self.assertEqual(client.cmd_sync(args), expected)
                    self.assertEqual(client.cmd_sync_status(args), expected)
                api.return_value.call.return_value = {"status": "running"}
                self.assertEqual(client.cmd_sync_status(args), 0)

    def test_keys_that_sanitize_to_the_same_name_do_not_collide(self):
        self.assertNotEqual(
            sync.manifest_path("team/docs", "main"),
            sync.manifest_path("team_docs", "main"),
        )
        sync.save_manifest("team/docs", "main", ["/a.md"])
        self.assertEqual(sync.load_manifest("team_docs", "main"), [])
        self.assertEqual(sync.load_manifest("team/docs", "main"), ["/a.md"])

    def test_series_of_one_key_do_not_share_a_manifest(self):
        sync.save_manifest("k", "main", ["/a.md"])
        self.assertEqual(sync.load_manifest("k", "feature"), [])
        sync.save_manifest("k", "feature", ["/b.md"])
        self.assertEqual(sync.load_manifest("k", "main"), ["/a.md"])

    def test_a_manifest_whose_stored_key_or_series_differs_is_refused(self):
        sync.save_manifest("k", "main", ["/a.md"])
        path = sync.manifest_path("k", "main")
        data = json.loads(path.read_text(encoding="utf-8"))
        data["series"] = "other"
        path.write_text(json.dumps(data), encoding="utf-8")
        with self.assertRaises(SystemExit):
            sync.load_manifest("k", "main")

    def test_a_legacy_manifest_is_taken_over_only_when_key_and_series_match(self):
        legacy = sync.legacy_manifest_path("k")
        legacy.write_text(
            json.dumps({"key": "k", "series": "main", "documents": ["/old.md"]}),
            encoding="utf-8",
        )
        self.assertEqual(sync.load_manifest("k", "feature"), [])
        self.assertEqual(sync.load_manifest("k", "main"), ["/old.md"])
        sync.save_manifest("k", "main", ["/old.md", "/new.md"])
        self.assertFalse(legacy.exists(), "引き継いだ旧形式のファイルは除く")
        self.assertEqual(sync.load_manifest("k", "main"), ["/new.md", "/old.md"])

    def test_a_legacy_manifest_of_another_series_is_left_alone(self):
        legacy = sync.legacy_manifest_path("k")
        legacy.write_text(
            json.dumps({"key": "k", "series": "feature", "documents": ["/f.md"]}),
            encoding="utf-8",
        )
        sync.save_manifest("k", "main", ["/m.md"])
        self.assertTrue(legacy.exists())
        self.assertEqual(sync.load_manifest("k", "feature"), ["/f.md"])

    def test_show_manifest_uses_the_same_path_as_the_writer(self):
        for key, series in [("generic-docs", "main"), ("team/docs", "feature x")]:
            self.assertEqual(
                show.manifest_path(key, series), sync.manifest_path(key, series)
            )

    def test_concurrent_adds_do_not_lose_each_other(self):
        names = [f"/doc{i}.md" for i in range(8)]
        with multiprocessing.Pool(4) as pool:
            pool.map(append_with_lock, [(self.tmp.name, name) for name in names])
        self.assertEqual(sorted(sync.load_manifest("k", "main")), sorted(names))


if __name__ == "__main__":
    unittest.main()
