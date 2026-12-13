#!/usr/bin/env python3
"""指紋の揺れの測定 `measure_fingerprint.py` の回帰テスト（APP-004 EMB-406・TBD-403・SEC-403、DES-004 §6.9）。

外部（OpenAI・Hugging Face）へは接続しない。127.0.0.1 の空いた port に `/v1/embeddings` の stub を
スレッドで立てる。local の CLI は環境を分離して子プロセスで実行し、openai の通信は
テスト内で stub への通信に差し替える。stub は受けた要求（パス・本文・Authorization）
を記録し、決まったベクトルに要求ごとに小さな揺れを加えて返す。
"""

import ast
import contextlib
import io
import json
import math
import os
import subprocess
import sys
import tempfile
import threading
import unittest
import urllib.request
from concurrent.futures import ThreadPoolExecutor
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from unittest import mock

HERE = Path(__file__).resolve().parent
SCRIPT = HERE / "measure_fingerprint.py"
sys.path.insert(0, str(HERE))

import measure_fingerprint as mf  # noqa: E402

# 識別できる偽のキー（実物のキーではない）
FAKE_KEY = "sk-test-FAKEKEY-0123456789abcdefDOCDB"
FALLBACK_KEY = "sk-test-FALLBACK-9876543210zyxwvuDOCDB"
LOCAL_BODY = {
    "model": "cl-nagoya/ruri-v3-310m",
    "input": ["検索文書: " + mf.PROBE_TEXT],
    "encoding_format": "float",
}
OPENAI_BODY = {
    "model": "text-embedding-3-large",
    "input": [mf.PROBE_TEXT],
    "encoding_format": "float",
}
DIMS = {"cl-nagoya/ruri-v3-310m": 768, "text-embedding-3-large": 3072}


class EmbeddingStub:
    """`/v1/embeddings` に答える stub。`mode` で振る舞いを変える。要求は `requests` に記録する。"""

    def __init__(self):
        self.mode = "ok"
        self.requests = []
        self.count = 0
        self.lock = threading.Lock()
        stub = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_POST(self):
                length = int(self.headers.get("Content-Length") or 0)
                body = json.loads(self.rfile.read(length) or b"null")
                with stub.lock:
                    stub.count += 1
                    number = stub.count
                    stub.requests.append(
                        {
                            "path": self.path,
                            "body": body,
                            "authorization": self.headers.get("Authorization"),
                        }
                    )
                stub.answer(self, body, number)

            def do_GET(self):
                with stub.lock:
                    stub.requests.append(
                        {
                            "path": self.path,
                            "body": None,
                            "authorization": self.headers.get("Authorization"),
                        }
                    )
                stub.send(self, 200, b"{}")

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.url = f"http://127.0.0.1:{self.server.server_address[1]}"
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    def close(self):
        self.server.shutdown()
        self.server.server_close()

    @staticmethod
    def send(handler, status, body: bytes, headers=()):
        handler.send_response(status)
        for key, value in headers:
            handler.send_header(key, value)
        handler.send_header("Content-Type", "application/json")
        handler.send_header("Content-Length", str(len(body)))
        handler.end_headers()
        handler.wfile.write(body)

    @staticmethod
    def vector(dim: int, number: int) -> list:
        # 決まったベクトルに、要求ごとに違う小さな揺れを加える
        return [
            ((k * 7) % 13 + 1) / 13.0 + 1e-3 * (((number * 31 + k * 17) % 11) - 5) / 5
            for k in range(dim)
        ]

    def answer(self, handler, body, number):
        if self.mode == "status401":
            # 誤りの応答の本文にキーを含める（script が本文を表示しないことを確かめる）
            message = {"error": {"message": f"Incorrect API key provided: {FAKE_KEY}"}}
            return self.send(handler, 401, json.dumps(message).encode())
        if self.mode == "redirect":
            return self.send(
                handler, 302, b"{}", [("Location", f"{self.url}/redirected")]
            )
        dim = DIMS.get(body.get("model"), 768)
        vector = self.vector(dim, number)
        if self.mode == "wrong_dim":
            vector = vector[:-1]
        if self.mode == "nan":
            vector[5] = float("nan")
        reply = {"object": "list", "data": [{"index": 0, "embedding": vector}]}
        return self.send(handler, 200, json.dumps(reply).encode())


def cosine_stats(vectors: list) -> tuple:
    """テストの側で独立に計算する、すべての組のコサイン類似度の (最小値, 平均)。"""
    values = []
    for i in range(len(vectors)):
        for j in range(i + 1, len(vectors)):
            a, b = vectors[i], vectors[j]
            dot = sum(x * y for x, y in zip(a, b))
            values.append(
                dot
                / (math.sqrt(sum(x * x for x in a)) * math.sqrt(sum(y * y for y in b)))
            )
    return min(values), sum(values) / len(values)


def parse_report(text: str) -> dict:
    sections, current = {}, None
    for line in text.splitlines():
        if line.startswith("provider: "):
            current = sections.setdefault(line[len("provider: ") :], {})
        elif current is not None and ": " in line:
            key, value = line.strip().split(": ", 1)
            current[key] = value
    return sections


class MeasureFingerprintTest(unittest.TestCase):
    def setUp(self):
        self.stub = EmbeddingStub()
        self.addCleanup(self.stub.close)
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name)
        self.json = self.tmp / "out" / "fingerprint.json"

    def run_cli(self, *args, env=None):
        # 利用者の環境変数（実物の API キー・プロキシ）を引き継がない
        environ = {"PATH": os.environ.get("PATH", "/usr/bin:/bin")}
        environ.update(env or {})
        completed = subprocess.run(
            [sys.executable, "-I", str(SCRIPT), *args],
            env=environ,
            capture_output=True,
            text=True,
            timeout=120,
        )
        return completed.returncode, completed.stdout, completed.stderr

    def measure(self, provider: str, env=None, base_url=None):
        if provider == "openai" and base_url is None:
            opener = urllib.request.build_opener(
                urllib.request.ProxyHandler({}), mf._NoRedirect()
            )

            def open_stub(request, timeout):
                self.assertEqual(
                    request.full_url, "https://api.openai.com/v1/embeddings"
                )
                return opener.open(
                    urllib.request.Request(
                        f"{self.stub.url}/v1/embeddings",
                        data=request.data,
                        headers=dict(request.header_items()),
                        method=request.get_method(),
                    ),
                    timeout=timeout,
                )

            out, err = io.StringIO(), io.StringIO()
            with mock.patch.object(
                mf, "build_opener", return_value=mock.Mock(open=open_stub)
            ):
                code = mf.main(
                    ["measure", "--provider", provider, str(self.json)],
                    environ=env or {},
                    out=out,
                    err=err,
                )
            return code, out.getvalue(), err.getvalue()
        return self.run_cli(
            "measure",
            "--provider",
            provider,
            "--base-url",
            base_url or self.stub.url,
            str(self.json),
            env=env,
        )

    def document(self) -> dict:
        return json.loads(self.json.read_text(encoding="utf-8"))

    def assert_no_key(self, *texts):
        for text in texts:
            for key in (FAKE_KEY, FALLBACK_KEY):
                self.assertNotIn(key, text)
                self.assertNotIn(key[8:24], text)  # 一部だけでも出さない

    # 受け入れ基準 1: local と openai のそれぞれで 2 回ずつ、1 つの JSON に 20 件ずつ追記し、
    # report が provider ごとに、すべての組のコサイン類似度の最小値と平均を出す
    def test_two_runs_per_provider_are_appended_and_reported(self):
        env = {"OPENAI_API_DOCDB_KEY": FAKE_KEY}
        outputs = []
        code, out, err = self.measure("local", env)
        self.assertEqual(code, 0, err)
        outputs += [out, err]
        first_local = self.document()["runs"][0]
        self.assertEqual(len(first_local["vectors"]), 20)
        for provider in ("openai", "local", "openai"):
            code, out, err = self.measure(provider, env)
            self.assertEqual(code, 0, err)
            outputs += [out, err]
        runs = self.document()["runs"]
        self.assertEqual(
            [run["provider"] for run in runs], ["local", "openai", "local", "openai"]
        )
        self.assertEqual(runs[0], first_local, "1 回目の記録が残る")
        for run in runs:
            self.assertEqual(len(run["vectors"]), 20)
            expected = mf.PROFILES[run["provider"]]
            self.assertEqual(
                (run["model"], run["prefix"], run["dim"]),
                (expected.model, expected.prefix, expected.dim),
            )
            self.assertTrue(all(len(v) == run["dim"] for v in run["vectors"]))
            self.assertTrue(run["measured_at"])
        self.assertEqual(runs[0]["dim"], 768)
        self.assertEqual(runs[1]["dim"], 3072)

        # 送った要求: 1 件ずつ、local は接頭辞付き・openai は接頭辞なし。Authorization は openai だけ
        self.assertEqual(len(self.stub.requests), 80)
        by_model = {"cl-nagoya/ruri-v3-310m": [], "text-embedding-3-large": []}
        for request in self.stub.requests:
            self.assertEqual(request["path"], "/v1/embeddings")
            by_model[request["body"]["model"]].append(request)
        self.assertEqual(len(by_model["cl-nagoya/ruri-v3-310m"]), 40)
        self.assertEqual(len(by_model["text-embedding-3-large"]), 40)
        for request in by_model["cl-nagoya/ruri-v3-310m"]:
            self.assertEqual(request["body"], LOCAL_BODY)
            self.assertIsNone(
                request["authorization"], "local は Authorization を送らない"
            )
        for request in by_model["text-embedding-3-large"]:
            self.assertEqual(request["body"], OPENAI_BODY)
            self.assertEqual(request["authorization"], f"Bearer {FAKE_KEY}")

        code, out, err = self.run_cli("report", str(self.json))
        self.assertEqual(code, 0, err)
        outputs += [out, err, self.json.read_text(encoding="utf-8")]
        sections = parse_report(out)
        self.assertEqual(sorted(sections), ["local", "openai"])
        for provider in ("local", "openai"):
            section = sections[provider]
            vectors = [
                v for run in runs if run["provider"] == provider for v in run["vectors"]
            ]
            smallest, mean = cosine_stats(vectors)
            self.assertEqual(section["実行の数"], "2")
            self.assertEqual(section["ベクトルの数"], "40")
            self.assertEqual(section["組の数"], str(40 * 39 // 2))
            self.assertAlmostEqual(
                float(section["コサイン類似度の最小値"]), smallest, places=10
            )
            self.assertAlmostEqual(
                float(section["コサイン類似度の平均"]), mean, places=10
            )
            self.assertLess(smallest, mean)
        # 回数を求めるのは local だけ（DES-004 §6.9）。openai には注意を出さない
        self.assertIn("3 回以上に足りません", sections["local"]["注意"])
        self.assertNotIn("注意", sections["openai"])
        self.assertEqual(sections["local"]["model"], "cl-nagoya/ruri-v3-310m")
        self.assertEqual(sections["local"]["接頭辞"], '"検索文書: "')
        self.assertEqual(sections["openai"]["接頭辞"], '""')
        # 受け入れ基準 2（成功時）: 出力と JSON に API キーの値が無い
        self.assert_no_key(*outputs)

        # 3 回目で、local の注意が消える
        code, _, err = self.measure("local", env)
        self.assertEqual(code, 0, err)
        code, out, _ = self.run_cli("report", str(self.json))
        sections = parse_report(out)
        self.assertEqual(sections["local"]["実行の数"], "3")
        self.assertNotIn("注意", sections["local"])
        self.assertNotIn("注意", sections["openai"])

    # 受け入れ基準 2（失敗時）: 401 の本文にキーが含まれても、どこにも出さない
    def test_api_key_is_not_shown_on_failure(self):
        self.stub.mode = "status401"
        code, out, err = self.measure("openai", {"OPENAI_API_DOCDB_KEY": FAKE_KEY})
        self.assertEqual(code, 1)
        self.assertIn("HTTP 401", err)
        self.assertIn("https://api.openai.com/v1/embeddings", err)
        self.assertFalse(self.json.exists(), "失敗したら記録を書かない")
        self.assertEqual(len(self.stub.requests), 1)
        self.assert_no_key(out, err)

    def test_api_key_falls_back_to_openai_api_key(self):
        code, out, err = self.measure(
            "openai", {"OPENAI_API_DOCDB_KEY": "", "OPENAI_API_KEY": FALLBACK_KEY}
        )
        self.assertEqual(code, 0, err)
        self.assertEqual(
            {r["authorization"] for r in self.stub.requests}, {f"Bearer {FALLBACK_KEY}"}
        )
        self.stub.requests.clear()
        code, out2, err2 = self.measure(
            "openai", {"OPENAI_API_DOCDB_KEY": FAKE_KEY, "OPENAI_API_KEY": FALLBACK_KEY}
        )
        self.assertEqual(code, 0, err2)
        self.assertEqual(
            {r["authorization"] for r in self.stub.requests}, {f"Bearer {FAKE_KEY}"}
        )
        self.assert_no_key(out, err, out2, err2, self.json.read_text(encoding="utf-8"))

    def test_missing_api_key_fails_and_names_the_variables(self):
        for env in ({}, {"OPENAI_API_DOCDB_KEY": "", "OPENAI_API_KEY": ""}):
            code, out, err = self.measure("openai", env)
            self.assertEqual(code, 1)
            self.assertIn("OPENAI_API_DOCDB_KEY", err)
            self.assertIn("OPENAI_API_KEY", err)
        self.assertEqual(self.stub.requests, [])
        self.assertFalse(self.json.exists())

    def test_local_does_not_need_an_api_key(self):
        code, _, err = self.measure("local", {})
        self.assertEqual(code, 0, err)

    # 応答の不正（次元数・有限でない値）は失敗し、既存の JSON を書き換えない
    def test_invalid_response_fails_and_keeps_the_json(self):
        code, _, err = self.measure("local")
        self.assertEqual(code, 0, err)
        before = self.json.read_bytes()
        for mode, words in (("wrong_dim", "次元数"), ("nan", "有限でない")):
            self.stub.mode = mode
            code, out, err = self.measure("local")
            self.assertEqual(code, 1, mode)
            self.assertIn(words, err)
            self.assertIn("記録は書いていません", err)
            self.assertEqual(self.json.read_bytes(), before, mode)
        self.assertEqual(
            [p.name for p in self.json.parent.iterdir()],
            [self.json.name],
            "一時ファイルを残さない",
        )

    # 既存の JSON が壊れている・形が違うときは、要求を送らず、上書きしない
    def test_broken_json_is_not_overwritten(self):
        self.json.parent.mkdir(parents=True)
        for content in ("{not json", json.dumps({"runs": "x"}), ""):
            self.json.write_text(content, encoding="utf-8")
            code, _, err = self.measure("local")
            self.assertEqual(code, 1, content)
            self.assertIn(str(self.json), err)
            self.assertEqual(self.json.read_text(encoding="utf-8"), content)
            code, _, err = self.run_cli("report", str(self.json))
            self.assertEqual(code, 1)
        self.assertEqual(self.stub.requests, [])

    # 同じ provider の記録で、モデル・接頭辞・次元数が食い違えば失敗する
    def test_mismatched_records_of_the_same_provider_fail(self):
        code, _, err = self.measure("local")
        self.assertEqual(code, 0, err)
        document = self.document()
        other = dict(document["runs"][0], prefix="")
        document["runs"].append(other)
        self.json.write_text(json.dumps(document), encoding="utf-8")
        before = self.json.read_bytes()
        code, _, err = self.run_cli("report", str(self.json))
        self.assertEqual(code, 1)
        self.assertIn("食い違います", err)
        self.stub.requests.clear()
        code, _, err = self.measure("local")
        self.assertEqual(code, 1)
        self.assertEqual(self.stub.requests, [])
        self.assertEqual(self.json.read_bytes(), before)

    def test_report_without_file_or_records_fails(self):
        code, _, err = self.run_cli("report", str(self.json))
        self.assertEqual(code, 1)
        self.assertIn("ありません", err)
        self.json.parent.mkdir(parents=True)
        self.json.write_text(json.dumps(mf.new_document()), encoding="utf-8")
        code, _, err = self.run_cli("report", str(self.json))
        self.assertEqual(code, 1)
        self.assertIn("記録がありません", err)

    def test_invalid_provider_type_is_reported_without_changing_records(self):
        self.json.parent.mkdir(parents=True)
        for value in ([], {}):
            with self.subTest(value=value):
                document = mf.new_document()
                document["runs"] = [{"provider": value}]
                self.json.write_text(json.dumps(document), encoding="utf-8")
                before = self.json.read_bytes()
                for code, _, err in (
                    self.run_cli("report", str(self.json)),
                    self.measure("local"),
                ):
                    self.assertEqual(code, mf.EXIT_FAIL)
                    self.assertIn("1 番目の記録 の provider", err)
                    self.assertNotIn("Traceback", err)
                self.assertEqual(self.json.read_bytes(), before)
        self.assertEqual(self.stub.requests, [])

    def test_overlapping_measurements_both_append_a_run(self):
        begin = threading.Barrier(2)
        calls = threading.local()
        profile = mf.PROFILES["local"]
        response = json.dumps(
            {"data": [{"index": 0, "embedding": [1.0] + [0.0] * (profile.dim - 1)}]}
        ).encode()

        def fake_post(*args):
            if not getattr(calls, "started", False):
                begin.wait(timeout=5)
                calls.started = True
            return response

        def run():
            return mf.measure("local", self.stub.url, self.json, {}, io.StringIO())

        with (
            mock.patch.object(mf, "post_embedding", side_effect=fake_post),
            ThreadPoolExecutor(max_workers=2) as pool,
        ):
            futures = [pool.submit(run) for _ in range(2)]
            self.assertEqual([f.result(timeout=10) for f in futures], [0, 0])
        self.assertEqual(len(self.document()["runs"]), 2)

    # local は loopback の HTTP、OpenAI は公式の HTTPS origin に限定する。
    def test_base_url_is_restricted(self):
        for provider, url in (
            ("local", "http://192.0.2.1:8080"),
            ("local", "http://example.com:8080"),
            ("local", "https://127.0.0.1:8080"),
            ("local", "http://10.0.0.1"),
            ("openai", "http://example.com"),
            ("openai", "http://192.0.2.1:8080"),
            ("openai", "ftp://127.0.0.1"),
            ("openai", self.stub.url),
            ("openai", "https://example.com/"),
            ("openai", "https://api.openai.com:444/"),
        ):
            code, _, err = self.measure(
                provider, {"OPENAI_API_DOCDB_KEY": FAKE_KEY}, base_url=url
            )
            self.assertEqual(code, 2, (provider, url))
            self.assertIn("loopback" if provider == "local" else "api.openai.com", err)
            self.assert_no_key(err)
        self.assertEqual(self.stub.requests, [])
        self.assertFalse(self.json.exists())
        # 既定の接続先と、受け付ける形
        self.assertEqual(
            mf.parse_args(["measure", "--provider", "local", "x.json"]).base_url,
            "http://127.0.0.1:8080",
        )
        self.assertEqual(
            mf.parse_args(["measure", "--provider", "openai", "x.json"]).base_url,
            "https://api.openai.com",
        )
        for provider, url in (
            ("local", "http://localhost:8080"),
            ("local", "http://[::1]:8080"),
            ("openai", "https://api.openai.com/"),
            ("openai", "https://api.openai.com:443/"),
        ):
            self.assertEqual(
                mf.parse_args(
                    ["measure", "--provider", provider, "--base-url", url, "x.json"]
                ).base_url,
                url.rstrip("/"),
            )
        err = io.StringIO()
        with self.assertRaises(SystemExit) as raised, contextlib.redirect_stderr(err):
            mf.parse_args(["measure", "--provider", "other", "x.json"])
        self.assertEqual(raised.exception.code, 2)

    # リダイレクト（3xx）を追わない（Authorization を転送先へ送らない）
    def test_redirect_is_not_followed(self):
        self.stub.mode = "redirect"
        for provider in ("local", "openai"):
            self.stub.requests.clear()
            code, out, err = self.measure(provider, {"OPENAI_API_DOCDB_KEY": FAKE_KEY})
            self.assertEqual(code, 1, provider)
            self.assertIn("HTTP 302", err)
            self.assertIn("リダイレクトは追いません", err)
            self.assertEqual(
                [r["path"] for r in self.stub.requests], ["/v1/embeddings"]
            )
            self.assert_no_key(out, err)
        self.assertFalse(self.json.exists())

    # local は、環境変数のプロキシを設定しても通さず、stub に直接届く（SEC-402）
    def test_local_ignores_proxy_environment(self):
        proxy = "http://192.0.2.1:9"
        env = {
            "HTTP_PROXY": proxy,
            "http_proxy": proxy,
            "ALL_PROXY": proxy,
            "all_proxy": proxy,
            "NO_PROXY": "",
            "no_proxy": "",
        }
        code, _, err = self.measure("local", env)
        self.assertEqual(code, 0, err)
        self.assertEqual(len(self.stub.requests), 20)

    def test_connection_failure_is_reported(self):
        port = self.stub.server.server_address[1]
        self.stub.close()
        code, _, err = self.measure("local", base_url=f"http://127.0.0.1:{port}")
        self.assertEqual(code, 1)
        self.assertIn("接続できませんでした", err)
        self.assertFalse(self.json.exists())

    def test_help_shows_exit_codes(self):
        code, out, _ = self.run_cli("--help")
        self.assertEqual(code, 0)
        self.assertIn("終了コード", out)
        self.assertIn("measure", out)
        self.assertIn("report", out)


class SimilarityTest(unittest.TestCase):
    def test_embedding_is_rounded_to_runtime_precision(self):
        body = lambda value: json.dumps(
            {"data": [{"index": 0, "embedding": [value]}]}
        ).encode()
        self.assertEqual(mf.parse_embedding(body(1.0 + 2.0**-25), 1), [1.0])
        for value, reason in ((1e39, "有限範囲外"), (1e-50, "大きさが 0")):
            with (
                self.subTest(value=value),
                self.assertRaisesRegex(mf.MeasureError, reason),
            ):
                mf.parse_embedding(body(value), 1)

    def test_similarity_stats_matches_independent_calculation(self):
        vectors = [[1.0, 0.0, 0.0], [1.0, 1.0, 0.0], [0.5, 0.2, 0.9]]
        smallest, mean, pairs = mf.similarity_stats(vectors)
        expected = cosine_stats(vectors)
        self.assertEqual(pairs, 3)
        self.assertAlmostEqual(smallest, expected[0], places=12)
        self.assertAlmostEqual(mean, expected[1], places=12)

    def test_probe_text_matches_the_rust_constant(self):
        source = (HERE.parent.parent / "rust" / "network.rs").read_text(
            encoding="utf-8"
        )
        self.assertIn(f'pub const PROBE_TEXT: &str = "{mf.PROBE_TEXT}";', source)


class StdlibOnlyTest(unittest.TestCase):
    # script とテストが標準ライブラリ以外を import していない
    def test_only_stdlib_is_imported(self):
        allowed_local = {"measure_fingerprint"}
        for source in (SCRIPT, Path(__file__).resolve()):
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
