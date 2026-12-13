#!/usr/bin/env python3
"""準備の手順 `provision_models.py` の回帰テスト（APP-004 PRP-01〜04、DES-004 §4.4・§6.9・M-10）。

外部へ通信しない。127.0.0.1 の空いた port に Hugging Face Hub の stub（tree の API と resolve）を
スレッドで立て、小さな偽のファイルで LFS / 非 LFS の両方を含めて確かめる。
"""

import ast
import contextlib
import hashlib
import io
import json
import sys
import tempfile
import threading
import unittest
import urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from unittest.mock import patch

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import provision_models as pm  # noqa: E402

# stub で LFS として扱うファイル（それ以外は git の blob として扱う）
LFS_FILES = ("model.safetensors", "tokenizer.json")


def git_blob_sha1(data: bytes) -> str:
    return hashlib.sha1(b"blob " + str(len(data)).encode() + b"\0" + data).hexdigest()


def fake_content(model: pm.Model, name: str) -> bytes:
    return f"{model.repo}@{model.revision}:{name}\n".encode() * 3


class HubStub:
    """tree の API と resolve に答える Hub の stub。要求は `requests` に記録する。"""

    def __init__(self, page_size: int = 3):
        self.page_size = page_size
        self.files = {}  # (repo, revision) -> {path: bytes}
        self.tree_omit = set()  # (repo, path) 一覧に載せない
        self.tree_status = {}  # repo -> HTTP status
        self.resolve_status = {}  # (repo, path) -> HTTP status
        self.resolve_override = {}  # (repo, path) -> 期待値と違う中身
        self.resolve_without_length = set()  # (repo, path): 接続を閉じて受信完了を示す
        self.tree_truncated = set()  # repo: 一覧を Content-Length より短く返して閉じる
        self.resolve_broken = {}  # (repo, path) -> "chunked"（途中で切る）/ "status"（壊れた状態行）
        self.requests = []
        for model in pm.MODELS:
            self.files[(model.repo, model.revision)] = {
                name: fake_content(model, name) for name in model.files
            }
            # 必要でないファイルも一覧には載る（取得も照合もしないことを確かめる）
            self.files[(model.repo, model.revision)]["README.md"] = b"readme\n"
        stub = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_GET(self):
                stub.requests.append(self.path)
                stub.handle(self)

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.url = f"http://127.0.0.1:{self.server.server_address[1]}"
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    def close(self):
        self.server.shutdown()
        self.server.server_close()

    def resolve_requests(self):
        return [r for r in self.requests if "/resolve/" in r]

    def entry(self, path: str, data: bytes) -> dict:
        item = {
            "type": "file",
            "path": path,
            "size": len(data),
            "oid": git_blob_sha1(data),
        }
        if path.rsplit("/", 1)[-1] in LFS_FILES:
            # LFS のファイルの oid は pointer の blob のもの。期待値は lfs.oid（sha256）
            item["oid"] = git_blob_sha1(b"version https://git-lfs.github.com/spec/v1\n")
            item["lfs"] = {"oid": hashlib.sha256(data).hexdigest(), "size": len(data)}
        return item

    def send(self, handler, status, body: bytes, headers=()):
        handler.send_response(status)
        for key, value in headers:
            handler.send_header(key, value)
        handler.send_header("Content-Length", str(len(body)))
        handler.end_headers()
        handler.wfile.write(body)

    def handle(self, handler):
        parsed = urllib.parse.urlsplit(handler.path)
        path = urllib.parse.unquote(parsed.path)
        query = urllib.parse.parse_qs(parsed.query)
        for (repo, revision), files in self.files.items():
            tree = f"/api/models/{repo}/tree/{revision}"
            resolve = f"/{repo}/resolve/{revision}/"
            if path == tree:
                if repo in self.tree_status:
                    return self.send(handler, self.tree_status[repo], b"error")
                if query.get("recursive") != ["true"]:
                    return self.send(handler, 400, b"recursive required")
                items = [{"type": "directory", "path": "1_Pooling", "oid": "0" * 40}]
                items += [
                    self.entry(name, data)
                    for name, data in sorted(files.items())
                    if (repo, name) not in self.tree_omit
                ]
                start = int(query.get("cursor", ["0"])[0])
                page = items[start : start + self.page_size]
                headers = []
                if start + self.page_size < len(items):
                    following = f"{tree}?recursive=true&cursor={start + self.page_size}"
                    headers.append(("Link", f'<{self.url}{following}>; rel="next"'))
                body = json.dumps(page).encode()
                if repo in self.tree_truncated:
                    # Content-Length より短いまま接続を閉じる（read() が IncompleteRead になる）
                    handler.send_response(200)
                    handler.send_header("Content-Length", str(len(body) + 100))
                    handler.end_headers()
                    handler.wfile.write(body[: len(body) // 2])
                    handler.close_connection = True
                    return None
                return self.send(handler, 200, body, headers)
            if path.startswith(resolve):
                name = path[len(resolve) :]
                broken = self.resolve_broken.get((repo, name))
                if broken == "status":
                    # HTTP の状態行ではない応答（BadStatusLine になる）
                    handler.wfile.write(b"garbage\r\n\r\n")
                    handler.close_connection = True
                    return None
                if broken == "chunked":
                    # chunked の途中で接続を閉じる（read(amt) が IncompleteRead になる）
                    handler.send_response(200)
                    handler.send_header("Transfer-Encoding", "chunked")
                    handler.end_headers()
                    handler.wfile.write(b"100\r\npartial")
                    handler.close_connection = True
                    return None
                if (repo, name) in self.resolve_status:
                    return self.send(
                        handler, self.resolve_status[(repo, name)], b"error"
                    )
                if (repo, name) in self.resolve_override:
                    return self.send(handler, 200, self.resolve_override[(repo, name)])
                if name not in files:
                    return self.send(handler, 404, b"not found")
                if (repo, name) in self.resolve_without_length:
                    handler.send_response(200)
                    handler.end_headers()
                    handler.wfile.write(files[name])
                    return None
                return self.send(handler, 200, files[name])
        self.send(handler, 404, b"not found")


EMB, RR = pm.MODELS


class ProvisionTest(unittest.TestCase):
    def setUp(self):
        self.hub = HubStub()
        self.addCleanup(self.hub.close)
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name) / "models"

    def run_cli(self, command: str, root: Path = None):
        out, err = io.StringIO(), io.StringIO()
        code = pm.main(
            [command, str(root or self.root), "--hub-url", self.hub.url],
            out=out,
            err=err,
        )
        return code, out.getvalue(), err.getvalue()

    def target(self, model: pm.Model, name: str) -> Path:
        return pm.snapshot_dir(self.root, model) / name

    def all_files(self):
        return (
            sorted(p for p in self.root.rglob("*") if p.is_file())
            if self.root.exists()
            else []
        )

    def part_files(self):
        return [p for p in self.all_files() if p.name.endswith(pm.PART_SUFFIX)]

    def place_all(self):
        for model in pm.MODELS:
            for name in model.files:
                path = self.target(model, name)
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_bytes(fake_content(model, name))

    def test_download_progress_reports_received_bytes_with_or_without_length(self):
        name = "model.safetensors"
        self.hub.resolve_without_length.add((RR.repo, name))
        for model in pm.MODELS:
            self.hub.files[(model.repo, model.revision)][name] = b"x" * 2048
        # 途中経過を待ち時間なしで検証する。
        with patch.multiple(pm, CHUNK_BYTES=1024, PROGRESS_INTERVAL_SECONDS=0):
            code, out, err = self.run_cli("download")
        self.assertEqual(code, 0, err)
        for model in pm.MODELS:
            self.assertIn(f"取得対象を確認中: {model.repo}\n", err)
            self.assertIn(f"取得: {model.repo}@{model.revision} {name}\n", out)
        self.assertIn(f"受信中: {name} — 1,024 / 2,048 バイト (50%)\n", err)
        self.assertIn(f"受信中: {name} — 1,024 バイト\n", err)
        self.assertIn(f"受信完了・照合中: {name} — 2,048 バイト\n", err)
        code, _, err = self.run_cli("download")
        self.assertEqual(code, 0, err)
        self.assertNotIn("受信", err)  # 照合済みなら再取得しない
        code, _, err = self.run_cli("verify")
        self.assertEqual(code, 0, err)
        self.assertEqual(err, "")

    # (a) 一致 → 0
    def test_download_fetches_every_required_file_and_then_verify_passes(self):
        code, out, err = self.run_cli("download")
        self.assertEqual(code, 0, err)
        for model in pm.MODELS:
            for name in model.files:
                self.assertEqual(
                    self.target(model, name).read_bytes(), fake_content(model, name)
                )
        self.assertEqual(len(self.all_files()), sum(len(m.files) for m in pm.MODELS))
        self.assertFalse(
            any("README.md" in r for r in self.hub.requests),
            "必要でないファイルは取得しない",
        )
        self.assertTrue(
            any("cursor=" in r for r in self.hub.requests),
            "一覧の続きのページ（Link の next）を読む",
        )
        self.assertTrue(self.target(EMB, "1_Pooling/config.json").is_file())
        code, out, err = self.run_cli("verify")
        self.assertEqual(code, 0, err)
        self.assertIn("すべてのファイルが一致しました", out)

    # (b) 不一致 → 1 と期待値・実際の値
    def test_mismatch_reports_file_expected_and_actual_values(self):
        self.place_all()
        bad = b"broken\n"
        self.target(EMB, "config.json").write_bytes(bad)
        self.target(RR, "model.safetensors").write_bytes(bad)
        code, out, err = self.run_cli("verify")
        self.assertEqual(code, 1)
        self.assertIn(f"{EMB.repo}@{EMB.revision} config.json", err)
        self.assertIn(
            f"git-blob-sha1:{git_blob_sha1(fake_content(EMB, 'config.json'))}", err
        )
        self.assertIn(f"git-blob-sha1:{git_blob_sha1(bad)}", err)
        self.assertIn(f"{RR.repo}@{RR.revision} model.safetensors", err)
        self.assertIn(
            f"sha256:{hashlib.sha256(fake_content(RR, 'model.safetensors')).hexdigest()}",
            err,
        )
        self.assertIn(f"sha256:{hashlib.sha256(bad).hexdigest()}", err)
        self.assertIn("download", err)
        self.assertIn("再実行", err)
        # verify は何も書かない。一致しないファイルは置かれたままなので、置いていないとは書かない
        self.assertIn("verify は、何も取得・変更していません", err)
        self.assertNotIn("正式な名前で置いていません", err)

    # (c) 取得の失敗 → 1 と原因
    def test_fetch_failure_reports_the_cause_and_leaves_no_file(self):
        self.hub.resolve_status[(EMB.repo, "modules.json")] = 404
        self.hub.resolve_status[(RR.repo, "model.safetensors")] = 500
        code, out, err = self.run_cli("download")
        self.assertEqual(code, 1)
        self.assertIn("modules.json", err)
        self.assertIn("HTTP 404", err)
        self.assertIn("HTTP 500", err)
        self.assertFalse(self.target(EMB, "modules.json").exists())
        self.assertFalse(self.target(RR, "model.safetensors").exists())
        self.assertEqual(self.part_files(), [])
        # 失敗したファイル以外は取得できている
        self.assertTrue(self.target(EMB, "config.json").is_file())

    def test_listing_failure_reports_the_cause_and_fetches_nothing(self):
        self.hub.tree_status[RR.repo] = 500
        code, out, err = self.run_cli("download")
        self.assertEqual(code, 1)
        self.assertIn("HTTP 500", err)
        self.assertEqual(self.hub.resolve_requests(), [])
        self.assertEqual(self.all_files(), [])
        # 照合していないので「一致しない」とは書かず、一覧の失敗として 1 行で報告する
        self.assertIn("一覧から期待値を得られませんでした", err)
        self.assertNotIn("一致しない", err)
        self.assertEqual(err.count("HTTP 500"), 1)

    # 通信の途中の切断・壊れた応答は、traceback ではなく M-10 の報告で終える
    def test_truncated_listing_is_reported_and_fetches_nothing(self):
        self.hub.tree_truncated.add(RR.repo)
        code, out, err = self.run_cli("download")
        self.assertEqual(code, 1)
        self.assertIn("一覧の受信の途中で失敗しました", err)
        self.assertIn("IncompleteRead", err)
        self.assertEqual(self.hub.resolve_requests(), [])
        self.assertEqual(self.all_files(), [])

    def test_broken_transfer_is_reported_and_leaves_no_part(self):
        self.hub.resolve_broken[(EMB.repo, "model.safetensors")] = "chunked"
        self.hub.resolve_broken[(RR.repo, "config.json")] = "status"
        code, out, err = self.run_cli("download")
        self.assertEqual(code, 1)
        self.assertIn("受信の途中で失敗しました", err)
        self.assertIn("IncompleteRead", err)
        self.assertIn("応答を解釈できませんでした", err)
        self.assertIn("BadStatusLine", err)
        self.assertFalse(self.target(EMB, "model.safetensors").exists())
        self.assertFalse(self.target(RR, "config.json").exists())
        self.assertEqual(self.part_files(), [])
        # 失敗したファイル以外は取得できている（残りの取得を止めない）
        self.assertTrue(self.target(RR, "model.safetensors").is_file())

    # (d) 必要なファイルが一覧に無い → 1
    def test_required_file_missing_from_listing_fails(self):
        self.hub.tree_omit.add((EMB.repo, "1_Pooling/config.json"))
        code, out, err = self.run_cli("download")
        self.assertEqual(code, 1)
        self.assertIn("1_Pooling/config.json", err)
        self.assertIn("一覧に無い", err)
        self.assertEqual(self.hub.resolve_requests(), [])
        self.assertEqual(self.all_files(), [])

    # (e) 一致する取得済みのファイルを取得し直さない
    def test_matching_files_are_not_fetched_again(self):
        code, _, err = self.run_cli("download")
        self.assertEqual(code, 0, err)
        self.hub.requests.clear()
        code, _, err = self.run_cli("download")
        self.assertEqual(code, 0, err)
        self.assertEqual(self.hub.resolve_requests(), [])
        # 一致しない 1 つだけを取得し直す
        self.target(EMB, "tokenizer.json").write_bytes(b"stale\n")
        self.hub.requests.clear()
        code, _, err = self.run_cli("download")
        self.assertEqual(code, 0, err)
        self.assertEqual(
            self.hub.resolve_requests(),
            [f"/{EMB.repo}/resolve/{EMB.revision}/tokenizer.json"],
        )
        self.assertEqual(
            self.target(EMB, "tokenizer.json").read_bytes(),
            fake_content(EMB, "tokenizer.json"),
        )

    # (f) 一致しない .part を正式な名前で置かない
    def test_mismatching_download_is_not_placed_and_old_file_is_kept(self):
        self.place_all()
        old = b"old content\n"
        self.target(EMB, "model.safetensors").write_bytes(old)
        self.hub.resolve_override[(EMB.repo, "model.safetensors")] = b"tampered\n"
        self.hub.resolve_override[(RR.repo, "config.json")] = b"tampered\n"
        self.target(RR, "config.json").unlink()
        code, out, err = self.run_cli("download")
        self.assertEqual(code, 1)
        self.assertEqual(self.target(EMB, "model.safetensors").read_bytes(), old)
        self.assertFalse(self.target(RR, "config.json").exists())
        self.assertEqual(self.part_files(), [])
        self.assertIn(
            f"sha256:{hashlib.sha256(b'tampered' + bytes([10])).hexdigest()}", err
        )
        self.assertIn(f"git-blob-sha1:{git_blob_sha1(b'tampered' + bytes([10]))}", err)
        # 古いファイルが一致しないまま残ること（model.safetensors）を、事実どおりに報告する
        self.assertEqual(err.count("そのまま残っています"), 1)
        self.assertIn("正式な名前で置いていません", err)

    def test_leftover_part_file_is_replaced(self):
        part = self.target(EMB, "config.json").with_name("config.json" + pm.PART_SUFFIX)
        part.parent.mkdir(parents=True)
        part.write_bytes(b"interrupted")
        code, _, err = self.run_cli("download")
        self.assertEqual(code, 0, err)
        self.assertEqual(self.part_files(), [])

    # (g) LFS は sha256、非 LFS は git の blob の sha1
    def test_hash_kinds_follow_the_listing(self):
        data = b"hello\n"
        path = self.root / "f"
        path.parent.mkdir(parents=True)
        path.write_bytes(data)
        # git hash-object の既知の値
        self.assertEqual(
            pm.compute(path, "git-blob-sha1"),
            "ce013625030ba8dba906f756967f9e9ca394464a",
        )
        self.assertEqual(pm.compute(path, "sha256"), hashlib.sha256(data).hexdigest())
        entries = pm.fetch_expected(self.hub.url, EMB)
        self.assertEqual(entries["model.safetensors"].algo, "sha256")
        self.assertEqual(entries["tokenizer.json"].algo, "sha256")
        self.assertEqual(entries["config.json"].algo, "git-blob-sha1")
        self.assertEqual(entries["1_Pooling/config.json"].algo, "git-blob-sha1")
        for model in pm.MODELS:
            for name in model.files:
                want = (
                    entries if model is EMB else pm.fetch_expected(self.hub.url, model)
                )
                content = fake_content(model, name)
                path.write_bytes(content)
                self.assertIsNone(pm.check_file(path, want[name]), name)
                path.write_bytes(content + b"x")
                self.assertIsNotNone(pm.check_file(path, want[name]), name)
        # 非 LFS の期待値は、中身の素の sha1 では一致しない（blob のヘッダーを含める）
        content = fake_content(EMB, "config.json")
        path.write_bytes(content)
        plain = pm.Expected("git-blob-sha1", hashlib.sha1(content).hexdigest())
        self.assertIsNotNone(pm.check_file(path, plain))

    # (h) verify は何も取得・作成せず、不一致を 0 以外で報告する
    def test_verify_fetches_and_writes_nothing(self):
        code, out, err = self.run_cli("verify")
        self.assertNotEqual(code, 0)
        self.assertFalse(self.root.exists(), "保存先のディレクトリも作らない")
        self.assertEqual(self.hub.resolve_requests(), [])
        self.assertIn("ファイルが無い", err)
        self.place_all()
        self.target(RR, "tokenizer.json").write_bytes(b"bad\n")
        before = {p: (p.read_bytes(), p.stat().st_mtime_ns) for p in self.all_files()}
        code, out, err = self.run_cli("verify")
        self.assertNotEqual(code, 0)
        self.assertEqual(self.hub.resolve_requests(), [])
        after = {p: (p.read_bytes(), p.stat().st_mtime_ns) for p in self.all_files()}
        self.assertEqual(before, after)

    def test_hub_url_other_than_https_is_allowed_only_on_loopback(self):
        for url in ("http://example.com", "ftp://127.0.0.1", "http://10.0.0.1:8080"):
            err = io.StringIO()
            with (
                self.assertRaises(SystemExit) as raised,
                contextlib.redirect_stderr(err),
            ):
                pm.parse_args(["verify", str(self.root), "--hub-url", url])
            self.assertEqual(raised.exception.code, 2)
            self.assertIn("loopback", err.getvalue())
        for url in (
            "https://huggingface.co",
            "http://127.0.0.1:1",
            "http://[::1]:1",
            "http://localhost:1",
        ):
            self.assertEqual(
                pm.parse_args(["verify", str(self.root), "--hub-url", url]).hub_url, url
            )
        self.assertEqual(
            pm.parse_args(["download", str(self.root)]).hub_url, pm.DEFAULT_HUB_URL
        )

    def test_models_table_matches_the_design(self):
        self.assertEqual(
            [(m.repo, m.revision, m.files) for m in pm.MODELS],
            [
                (
                    "cl-nagoya/ruri-v3-310m",
                    "18b60fb8c2b9df296fb4212bb7d23ef94e579cd3",
                    (
                        "1_Pooling/config.json",
                        "config.json",
                        "config_sentence_transformers.json",
                        "model.safetensors",
                        "modules.json",
                        "sentence_bert_config.json",
                        "tokenizer.json",
                    ),
                ),
                (
                    "cl-nagoya/ruri-v3-reranker-310m",
                    "bb46934ee9ed09f850b9fcff17501b3ef7ddb2b3",
                    ("config.json", "model.safetensors", "tokenizer.json"),
                ),
            ],
        )


class StdlibOnlyTest(unittest.TestCase):
    # (i) script とテストが標準ライブラリ以外を import していない（PRP-04）
    def test_only_stdlib_is_imported(self):
        allowed_local = {"provision_models"}
        for source in (HERE / "provision_models.py", Path(__file__).resolve()):
            tree = ast.parse(source.read_text(encoding="utf-8"))
            for node in ast.walk(tree):
                if isinstance(node, ast.Import):
                    names = [alias.name for alias in node.names]
                elif isinstance(node, ast.ImportFrom):
                    self.assertEqual(node.level, 0, source)
                    names = [node.module]
                else:
                    continue
                for name in names:
                    top = name.split(".")[0]
                    if source.name.endswith("_test.py") and top in allowed_local:
                        continue
                    self.assertIn(
                        top, sys.stdlib_module_names, f"{source.name}: {name}"
                    )


if __name__ == "__main__":
    unittest.main()
