#!/usr/bin/env python3
"""評価 `run_eval.py` の回帰テスト（APP-004 QLT-403（主）・QLT-401・QLT-402・SEC-403、DES-004 §4.6・§6.10・M-20・M-21）。

外部へ通信しない。doc-db の実物のバイナリを起動しない。doc-db の代わりに、このテストが一時ディレクトリに書く
偽の doc-db（Python の script）を `--binary` に渡す。偽の doc-db は、一時の設定の port で、127.0.0.1 だけで
MCP の initialize・sync_documents・get_sync_status・query に答え、自分の環境変数と設定の本文を記録する。
利用者の ~/.doc-db を読まない・書かない。Python の標準ライブラリだけを使う。

検出できる破り方:
- write_config が字下げした `db_path:` の行をすべて書き換え、server.db_path と local.db_path が同じパスになる
  （M-19 の検査で doc-db が起動を中止する）／local.db_path を一時の HOME の外（利用者の ~/.doc-db）に向ける
- provider.select を書かない・`--provider` と違う値を書く・同じキーを 2 つ書く（M-21）
- `--provider local` で API キーを求めて終了コード 2 にする、親の環境の API キーを子の doc-db へ渡す（SEC-403）
- `--provider openai`（省略時）で API キーを子へ渡さない、キーが無いのに起動する、キーの値を表示する
- 起動の待ち時間を、DES-004 §6.3 の動作テストの最長（既定で 33 秒）以下にする（試行回数を固定した待ちに戻す、
  start_server が渡された待ち時間を使わない、main が設定から求めた待ち時間を渡さない等）
- 終了コード 0（合格）・1（基準を下回る）・2（実行できない）の取り違え（M-20）。質問のファイルを読めない・中身の形が
  崩れている（truth の欠け・質問の無い種類・空の queries 等）・結果を書けないときに、未捕捉の例外（Python の
  終了コード 1）で終わる
- コーパスを、固定したコミット（CORPUS_COMMIT）ではなく作業ツリーの文書から集める／取り出せないのに続ける
- Makefile の eval が `--provider $(EVAL_PROVIDER)` を渡さない・基準値の EVAL_ARGS を落とす、help に API キーを
  必須とする記述が残る（QLT-403）
"""

import ast
import contextlib
import hashlib
import io
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent.parent
sys.path.insert(0, str(HERE))

import run_eval  # noqa: E402

SENTINEL_KEYS = {
    "OPENAI_API_DOCDB_KEY": "sk-test-docdb-sentinel",
    "OPENAI_API_KEY": "sk-test-openai-sentinel",
}

# 偽の doc-db。MODE・DELAY・RECORD はテストが書き込む。
FAKE_DOCDB = r"""#!{python}
import json, os, re, sys, time
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path

MODE = {mode!r}
DELAY = {delay!r}
RECORD = {record!r}

config_path = Path(os.environ["HOME"]) / ".doc-db" / "doc-db.yaml"
config = config_path.read_text(encoding="utf-8") if config_path.exists() else None
with open(RECORD, "a", encoding="utf-8") as f:
    f.write(json.dumps({{"argv": sys.argv[1:], "env": dict(os.environ), "config": config}}) + "\n")
if sys.argv[1:] == ["--version"]:
    print("doc-db 0.0.0-fake")
    sys.exit(0)
if MODE == "exit":
    print("provider を使えません（偽）", file=sys.stderr)
    sys.exit(1)
time.sleep(DELAY)
port = int(re.search(r"^\s+port:\s*(\d+)", config, re.MULTILINE).group(1))


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def reply(self, body):
        data = json.dumps(body).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Mcp-Session-Id", "fake-session")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if "id" not in request:
            self.send_response(202)
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        if request["method"] == "initialize":
            return self.reply({{"jsonrpc": "2.0", "id": request["id"], "result": {{"serverInfo": {{"name": "doc-db"}}}}}})
        name = request["params"]["name"]
        if name == "sync_documents":
            # 登録を頼まれた文書（path・local_path・中身の SHA-256）を、別のファイルに記録する
            import hashlib
            documents = request["params"]["arguments"]["documents"]
            with open(RECORD + ".sync", "w", encoding="utf-8") as f:
                json.dump([
                    {{"path": d["path"], "local_path": d["local_path"],
                      "sha256": hashlib.sha256(Path(d["local_path"]).read_bytes()).hexdigest()}}
                    for d in documents
                ], f)
            result = {{"job_id": "job-1"}}
        elif name == "get_sync_status":
            result = {{"status": "done", "errors": [], "document_errors": []}}
        elif name == "query":
            hits = [{{"path": "README.md"}}] if MODE == "ok" else []
            result = {{"results": hits, "warnings": []}}
        else:
            result = {{}}
        self.reply({{"jsonrpc": "2.0", "id": request["id"], "result": {{"structuredContent": result}}}})


HTTPServer(("127.0.0.1", port), Handler).serve_forever()
"""

QUERIES = {
    "kinds": {"A": "日本語の長文"},
    "queries": [
        {"id": "T1", "kind": "A", "query": "質問", "truth": ["README.md"]},
    ],
}


class Harness:
    """偽の doc-db と質問の file を一時ディレクトリに置き、run_eval.main を呼ぶ。"""

    def __init__(self, test: unittest.TestCase):
        tmp = tempfile.TemporaryDirectory()
        test.addCleanup(tmp.cleanup)
        self.dir = Path(tmp.name)
        self.record = self.dir / "record.jsonl"
        self.queries = self.dir / "queries.json"
        self.queries.write_text(json.dumps(QUERIES), encoding="utf-8")

    def binary(self, mode: str, delay: float = 0.0) -> Path:
        path = self.dir / f"doc-db-{mode}"
        path.write_text(
            FAKE_DOCDB.format(
                python=sys.executable, mode=mode, delay=delay, record=str(self.record)
            ),
            encoding="utf-8",
        )
        path.chmod(0o755)
        return path

    def run(self, args: list, environ: dict) -> tuple:
        """run_eval.main を、置き換えた環境変数で呼ぶ。(終了コード, 標準出力, 標準エラー) を返す。"""
        out, err = io.StringIO(), io.StringIO()
        with (
            mock.patch.dict(os.environ, environ, clear=True),
            contextlib.redirect_stdout(out),
            contextlib.redirect_stderr(err),
        ):
            code = run_eval.main(["--queries", str(self.queries)] + args)
        return code, out.getvalue(), err.getvalue()

    def records(self) -> list:
        if not self.record.exists():
            return []
        return [
            json.loads(line)
            for line in self.record.read_text(encoding="utf-8").splitlines()
        ]

    def server_record(self) -> dict:
        found = [r for r in self.records() if r["argv"] != ["--version"]]
        assert len(found) == 1, found
        return found[0]


def base_environ() -> dict:
    """API キーを含まない、テストの親の環境。"""
    return {"PATH": os.environ.get("PATH", "")}


class WriteConfigTest(unittest.TestCase):
    """(a)(b) 一時の設定（DES-004 M-19・M-21。APP-004 QLT-403・PDB-01・PDB-02）。"""

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.home = Path(tmp.name).resolve()

    def written(self, *args) -> str:
        path = run_eval.write_config(self.home, 50123, *args)
        self.assertEqual(path, self.home / ".doc-db" / "doc-db.yaml")
        return path.read_text(encoding="utf-8")

    def uncommented(self, text: str, section: str, key: str) -> list:
        """節の直下の、コメントでない key の行の数を数えるために、値の一覧を返す。"""
        values, current = [], None
        for line in text.splitlines():
            match = run_eval.SECTION_RE.match(line)
            if match:
                current = match.group(1)
                continue
            if current == section and re.match(rf"^\s+{key}:", line):
                values.append(line)
        return values

    # (a) 実際の doc-db.yaml.example から: server.db_path と local.db_path が一時の HOME の下の別のパス
    def test_db_paths_are_distinct_and_under_the_temporary_home(self):
        for provider in ("openai", "local"):
            text = self.written(provider)
            server_db = run_eval.section_value(text, "server", "db_path")
            local_db = run_eval.section_value(text, "local", "db_path")
            self.assertIsNotNone(server_db, provider)
            self.assertIsNotNone(local_db, provider)
            self.assertNotEqual(server_db, local_db, provider)
            for value in (server_db, local_db):
                self.assertEqual(Path(value).parent, self.home, value)
            self.assertEqual(len(self.uncommented(text, "server", "db_path")), 1)
            self.assertEqual(len(self.uncommented(text, "local", "db_path")), 1)
            self.assertEqual(
                run_eval.section_value(text, "server", "port"), "50123", provider
            )
            self.assertEqual(
                run_eval.section_value(text, "log", "path"),
                f"{self.home}/doc-db.log",
            )
            self.assertNotIn(
                "~/.doc-db",
                "\n".join(
                    line
                    for line in text.splitlines()
                    if not line.strip().startswith("#")
                ),
            )

    # (a) 置き換えは節に限る: 字下げした db_path: をすべて書き換える作りを検出する
    def test_db_path_replacement_is_limited_to_its_section(self):
        sample = (
            "server:\n"
            '  db_path: "~/.doc-db/docdb.sqlite"\n'
            "local:\n"
            '  db_path: "~/.doc-db/custom.sqlite"\n'
            "chunker:\n"
            "  max_chunk_size: 1500\n"
        )
        text = run_eval.render_config(
            sample, run_eval.config_overrides(self.home, 1, "local")
        )
        self.assertEqual(
            run_eval.section_value(text, "server", "db_path"),
            f"{self.home}/docdb.sqlite",
        )
        self.assertEqual(
            run_eval.section_value(text, "local", "db_path"),
            f"{self.home}/docdb.local.sqlite",
        )
        self.assertEqual(text.count("db_path:"), 2, text)

    # (b) --provider を省略すると provider.select は openai、local なら local（同じキーを 2 つにしない）
    def test_provider_select_follows_the_argument(self):
        for args, expected in (
            ((), "openai"),
            (("openai",), "openai"),
            (("local",), "local"),
        ):
            text = self.written(*args)
            self.assertEqual(
                run_eval.section_value(text, "provider", "select"), expected, args
            )
            self.assertEqual(len(self.uncommented(text, "provider", "select")), 1)
            # provider の節のほかの項目（probe_timeout_seconds）は残す
            self.assertEqual(
                run_eval.section_value(text, "provider", "probe_timeout_seconds"), "10"
            )

    def test_missing_sections_and_keys_are_added_once(self):
        sample = 'server:\n  port: 1\n  db_path: "x"\nprovider:\n  probe_timeout_seconds: 5\n'
        text = run_eval.render_config(
            sample, run_eval.config_overrides(self.home, 2, "local")
        )
        self.assertEqual(run_eval.section_value(text, "provider", "select"), "local")
        self.assertEqual(
            run_eval.section_value(text, "local", "db_path"),
            f"{self.home}/docdb.local.sqlite",
        )
        self.assertEqual(len(re.findall(r"^provider:", text, re.MULTILINE)), 1)
        self.assertEqual(len(re.findall(r"^local:", text, re.MULTILINE)), 1)
        self.assertEqual(text.count("select:"), 1)


class StartupWaitTest(unittest.TestCase):
    """(d) 起動の待ち時間が、DES-004 §6.3 の動作テストの最長より長い（APP-004 QLT-403）。"""

    @staticmethod
    def longest_probe(t: float) -> float:
        # provider を明示した起動の動作テストの最長: t × 3 回と、間の待ち 1 秒・2 秒
        return t * 3 + 1 + 2

    def test_wait_with_the_default_is_longer_than_33_seconds(self):
        self.assertEqual(self.longest_probe(10), 33)
        self.assertGreater(
            run_eval.startup_wait_seconds(run_eval.DEFAULT_PROBE_TIMEOUT_SECONDS), 33
        )
        # 実際の設定のサンプルから作った一時の設定の値で
        text = run_eval.render_config(
            (ROOT / "doc-db.yaml.example").read_text(encoding="utf-8"),
            run_eval.config_overrides(Path("/tmp/x"), 1, "local"),
        )
        self.assertEqual(run_eval.probe_timeout_seconds(text), 10)
        self.assertGreater(
            run_eval.startup_wait_seconds(run_eval.probe_timeout_seconds(text)), 33
        )

    def test_wait_follows_the_configured_probe_timeout(self):
        for t in (1, 10, 30, 60):
            # 動作テストの最長に、DB を開いてモデルの識別子を照合する余裕を足す
            self.assertGreater(run_eval.startup_wait_seconds(t), self.longest_probe(t))
        text = "provider:\n  probe_timeout_seconds: 25   # comment\n"
        self.assertEqual(run_eval.probe_timeout_seconds(text), 25)
        self.assertEqual(run_eval.probe_timeout_seconds("server:\n  port: 1\n"), 10)

    def test_start_server_closes_log_if_spawn_fails(self):
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp)
            with mock.patch.object(
                run_eval.subprocess, "Popen", side_effect=OSError("spawn failed")
            ) as popen:
                with self.assertRaisesRegex(OSError, "spawn failed"):
                    run_eval.start_server(home / "doc-db", home, {}, 0, None, 1)
            self.assertTrue(popen.call_args.kwargs["stderr"].closed)

    def test_start_server_keeps_trying_until_the_wait_seconds(self):
        # 待受を始めない（生きているが答えない）偽の doc-db を相手に、start_server が渡された待ち時間まで
        # initialize を試し続けることを、時計を差し替えて確かめる（試行回数を固定した約 30 秒の待ちに戻すと失敗する）。
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp)
            binary = home / "doc-db-silent"
            binary.write_text(
                f"#!{sys.executable}\nimport time\ntime.sleep(120)\n", encoding="utf-8"
            )
            binary.chmod(0o755)
            clock = {"now": 0.0}

            def sleep(seconds):
                clock["now"] += seconds

            fake_time = mock.Mock(monotonic=lambda: clock["now"], sleep=sleep)
            with mock.patch.object(run_eval, "time", fake_time):
                with self.assertRaises(RuntimeError) as raised:
                    run_eval.start_server(
                        binary,
                        home,
                        {"PATH": os.environ.get("PATH", "")},
                        run_eval.free_port(),
                        run_eval.load_client_module(),
                        50,
                    )
        self.assertIn("50 秒待ちました", str(raised.exception))
        self.assertGreaterEqual(clock["now"], 50)
        self.assertLess(clock["now"], 50 + 1)

    def test_main_passes_the_wait_derived_from_the_config(self):
        # main は動作テストの待ち時間と TEI の準備時間を設定から求める。
        h = Harness(self)
        original = run_eval.write_config

        def write_config_with_probe_25(home, port, provider):
            config = original(home, port, provider)
            text = config.read_text(encoding="utf-8")
            changed = run_eval.render_config(
                text,
                {
                    "provider": {"probe_timeout_seconds": "25"},
                    "local": {"tei_startup_timeout_seconds": "119"},
                },
            )
            config.write_text(changed, encoding="utf-8")
            return config

        with (
            mock.patch.object(run_eval, "write_config", write_config_with_probe_25),
            mock.patch.object(
                run_eval, "start_server", side_effect=RuntimeError("止める（テスト）")
            ) as start,
        ):
            code, _, err = h.run(
                ["--binary", str(h.binary("ok")), "--provider", "local"],
                base_environ(),
            )
        self.assertEqual(code, 2, err)
        self.assertEqual(start.call_count, 1)
        wait = start.call_args.args[5]
        self.assertNotEqual(25, run_eval.DEFAULT_PROBE_TIMEOUT_SECONDS)
        self.assertEqual(wait, run_eval.startup_wait_seconds(25) + 119)
        self.assertGreater(wait, self.longest_probe(25))


class RunTest(unittest.TestCase):
    """(c)(e) 偽の doc-db を相手に main を通す（APP-004 QLT-403・SEC-403、DES-004 M-20）。"""

    def setUp(self):
        self.h = Harness(self)

    def args(self, binary: Path, *extra) -> list:
        return [
            "--binary",
            str(binary),
            "--min-recall",
            "0.90",
            "--max-avg-chunks",
            "30",
            *extra,
        ]

    # (c) --provider local: API キーの環境変数が無くても実行でき、子の環境に API キーが無い
    def test_local_runs_without_api_key_and_passes_none_to_the_child(self):
        code, out, err = self.h.run(
            self.args(self.h.binary("ok", delay=1.0), "--provider", "local"),
            base_environ(),
        )
        self.assertEqual(code, 0, err)
        record = self.h.server_record()
        for name in run_eval.API_KEY_VARS:
            self.assertNotIn(name, record["env"])
        self.assertEqual(
            run_eval.section_value(record["config"], "provider", "select"), "local"
        )
        self.assertIn("- provider: local", out)

    # (c) 親の環境に API キーがあっても、local では子へ渡さない
    def test_local_strips_api_keys_inherited_from_the_parent(self):
        code, out, err = self.h.run(
            self.args(self.h.binary("ok"), "--provider", "local"),
            {**base_environ(), **SENTINEL_KEYS},
        )
        self.assertEqual(code, 0, err)
        for record in self.h.records():
            for name in run_eval.API_KEY_VARS:
                self.assertNotIn(name, record["env"], record["argv"])
            for value in SENTINEL_KEYS.values():
                self.assertNotIn(value, json.dumps(record["env"]))

    # openai（省略時）は従来どおり: キーを子へ渡す。キーの値は表示しない
    def test_openai_is_the_default_and_passes_the_key(self):
        code, out, err = self.h.run(
            self.args(self.h.binary("ok")), {**base_environ(), **SENTINEL_KEYS}
        )
        self.assertEqual(code, 0, err)
        record = self.h.server_record()
        self.assertEqual(
            record["env"].get("OPENAI_API_DOCDB_KEY"),
            SENTINEL_KEYS["OPENAI_API_DOCDB_KEY"],
        )
        self.assertNotIn("OPENAI_API_KEY", record["env"])
        self.assertEqual(
            run_eval.section_value(record["config"], "provider", "select"), "openai"
        )
        for value in SENTINEL_KEYS.values():
            self.assertNotIn(value, out + err)
        # --version の子にはキーを渡さない
        version = [r for r in self.h.records() if r["argv"] == ["--version"]]
        self.assertEqual(len(version), 1)
        self.assertNotIn("OPENAI_API_DOCDB_KEY", version[0]["env"])

    def test_openai_falls_back_to_openai_api_key(self):
        environ = {**base_environ(), "OPENAI_API_KEY": SENTINEL_KEYS["OPENAI_API_KEY"]}
        code, _, err = self.h.run(
            self.args(self.h.binary("ok"), "--provider", "openai"), environ
        )
        self.assertEqual(code, 0, err)
        self.assertEqual(
            self.h.server_record()["env"].get("OPENAI_API_DOCDB_KEY"),
            SENTINEL_KEYS["OPENAI_API_KEY"],
        )

    # (e) 終了コード 0（基準を満たす）
    def test_exit_code_0_when_the_criteria_are_met(self):
        code, out, err = self.h.run(
            self.args(self.h.binary("ok"), "--provider", "local"), base_environ()
        )
        self.assertEqual(code, 0, err)
        self.assertNotIn("FAIL:", err)

    # (e) 終了コード 1（基準を下回る）
    def test_exit_code_1_when_recall_is_below_the_minimum(self):
        code, out, err = self.h.run(
            self.args(self.h.binary("empty"), "--provider", "local"), base_environ()
        )
        self.assertEqual(code, 1, err)
        self.assertIn("FAIL:", err)

    # (e) 終了コード 2（実行できない）: openai でキーが無い。doc-db を起動しない
    def test_exit_code_2_when_openai_has_no_key(self):
        code, out, err = self.h.run(self.args(self.h.binary("ok")), base_environ())
        self.assertEqual(code, 2)
        self.assertIn("OPENAI_API_DOCDB_KEY", err)
        self.assertEqual(self.h.records(), [])

    # (e) 終了コード 2（実行できない）: その provider が使えず doc-db が起動を中止した
    def test_exit_code_2_when_the_server_stops_at_startup(self):
        code, out, err = self.h.run(
            self.args(self.h.binary("exit"), "--provider", "local"), base_environ()
        )
        self.assertEqual(code, 2)
        self.assertIn("起動直後に終了しました", err)
        self.assertIn("provider を使えません（偽）", err)

    def test_exit_code_2_when_the_binary_is_missing(self):
        code, _, err = self.h.run(
            self.args(self.h.dir / "no-such-doc-db", "--provider", "local"),
            base_environ(),
        )
        self.assertEqual(code, 2)
        self.assertIn("バイナリがありません", err)

    # (e) 終了コード 2（実行できない）: 質問のファイルを読めない（パスの誤り・壊れた JSON・キーの欠け）。
    # 未捕捉の例外で終わると Python の終了コード 1（＝基準を下回った）と区別できない（M-20）
    def test_exit_code_2_when_the_queries_file_cannot_be_read(self):
        broken = self.h.dir / "broken.json"
        broken.write_text("{not json", encoding="utf-8")
        lacking = self.h.dir / "lacking.json"
        lacking.write_text(json.dumps({"kinds": {}}), encoding="utf-8")
        for path in (self.h.dir / "no-such.json", broken, lacking):
            code, _, err = self.h.run(
                self.args(
                    self.h.binary("ok"), "--provider", "local", "--queries", str(path)
                ),
                base_environ(),
            )
            self.assertEqual(code, 2, f"{path.name}: {err}")
            self.assertIn("質問のファイルを読めません", err)
        self.assertEqual(self.h.records(), [])

    # (e) 終了コード 2（実行できない）: 質問のファイルの中身の形が崩れている（編集の途中など）。
    # doc-db を起動する前に検査する。検査が無いと KeyError・ZeroDivisionError で終了コード 1 になる（M-20）
    def test_exit_code_2_when_the_queries_are_malformed(self):
        question = {"id": "T1", "kind": "A", "query": "質問", "truth": ["README.md"]}
        cases = {
            "truth の欠け": {
                "kinds": {"A": "a"},
                "queries": [{k: v for k, v in question.items() if k != "truth"}],
            },
            "空の truth": {"kinds": {"A": "a"}, "queries": [{**question, "truth": []}]},
            "質問の無い種類": {"kinds": {"A": "a", "B": "b"}, "queries": [question]},
            "kinds に無い kind": {
                "kinds": {"A": "a"},
                "queries": [{**question, "kind": "Z"}],
            },
            "空の queries": {"kinds": {"A": "a"}, "queries": []},
            "空の kinds": {"kinds": {}, "queries": [question]},
            "object でない質問": {"kinds": {"A": "a"}, "queries": ["T1"]},
            "query の欠け": {
                "kinds": {"A": "a"},
                "queries": [{k: v for k, v in question.items() if k != "query"}],
            },
        }
        for name, spec in cases.items():
            path = self.h.dir / "malformed.json"
            path.write_text(json.dumps(spec, ensure_ascii=False), encoding="utf-8")
            code, _, err = self.h.run(
                self.args(
                    self.h.binary("ok"), "--provider", "local", "--queries", str(path)
                ),
                base_environ(),
            )
            self.assertEqual(code, 2, f"{name}: {err}")
            self.assertIn("質問のファイルの形が正しくありません", err, name)
        self.assertEqual(self.h.records(), [])
        # 正しい形は通る（検査が正しい質問を拒まない）
        self.assertEqual(
            run_eval.queries_problems(QUERIES["kinds"], QUERIES["queries"]), []
        )
        self.assertEqual(
            run_eval.queries_problems(
                {"A": "a"}, [{**question, "literals": ["README"]}]
            ),
            [],
        )

    # (e) 終了コード 2（実行できない）: 結果を書けない
    def test_exit_code_2_when_the_result_cannot_be_written(self):
        unwritable = self.h.dir / "no-such-dir" / "result.json"
        code, _, err = self.h.run(
            self.args(
                self.h.binary("ok"), "--provider", "local", "--json", str(unwritable)
            ),
            base_environ(),
        )
        self.assertEqual(code, 2, err)
        self.assertIn("結果を書けません", err)

    # コーパスは固定したコミットから取り出す。作業ツリーの文書を読むと、文書の増減で値が動き、基準値と比べられない
    def test_corpus_comes_from_the_fixed_commit_not_the_working_tree(self):
        code, out, err = self.h.run(
            self.args(self.h.binary("ok"), "--provider", "local"), base_environ()
        )
        self.assertEqual(code, 0, err)
        synced = json.loads(
            Path(str(self.h.record) + ".sync").read_text(encoding="utf-8")
        )
        paths = {d["path"] for d in synced}
        # 固定したコミット（1b20e33）の文書の数。作業ツリーでは、この後に足した文書で増えている
        self.assertEqual(len(paths), 29, sorted(paths))
        # そのコミットより後に足した文書は入らない
        self.assertNotIn(
            "docs/specs/local-embedding/design/DES-004_local_inference_design.md",
            paths,
        )
        self.assertTrue(
            (
                ROOT
                / "docs/specs/local-embedding/design/DES-004_local_inference_design.md"
            ).exists()
        )
        # 読ませるのは一時の HOME の下に取り出したもので、作業ツリーのファイルではない
        for document in synced:
            self.assertFalse(
                Path(document["local_path"]).is_relative_to(ROOT),
                document["local_path"],
            )
        # 中身は、全文書がそのコミットの版と一致する（作業ツリーと中身が違う文書を含むことも確かめ、
        # 一覧だけコミットから取り中身を作業ツリーから読む誤りを検出できるようにする）
        differs_from_working_tree = []
        for document in synced:
            committed = subprocess.run(
                [
                    "git",
                    "-C",
                    str(ROOT),
                    "show",
                    f"{run_eval.CORPUS_COMMIT}:{document['path']}",
                ],
                capture_output=True,
                check=True,
            ).stdout
            self.assertEqual(
                document["sha256"],
                hashlib.sha256(committed).hexdigest(),
                document["path"],
            )
            working = ROOT / document["path"]
            if not working.exists() or working.read_bytes() != committed:
                differs_from_working_tree.append(document["path"])
        self.assertTrue(differs_from_working_tree)
        # 取り出したコーパスは、評価の後に一時の環境ごと消える（--keep-tmp を付けていない。M-20）
        for document in synced:
            self.assertFalse(
                Path(document["local_path"]).exists(), document["local_path"]
            )
        self.assertIn(f"commit {run_eval.CORPUS_COMMIT[:7]} の 29 文書", out)

    # (e) 終了コード 2（実行できない）: 固定したコミットを取り出せない（shallow clone 等）。doc-db を起動しない
    def run_recording_tmp(self, args: list) -> tuple:
        """main を呼び、作られた一時の HOME のパスも返す。(終了コード, 標準エラー, 一時の HOME の並び)。"""
        made = []
        real_mkdtemp = tempfile.mkdtemp

        def recording_mkdtemp(*a, **k):
            path = real_mkdtemp(*a, **k)
            made.append(Path(path))
            return path

        with mock.patch.object(run_eval.tempfile, "mkdtemp", recording_mkdtemp):
            code, _, err = self.h.run(args, base_environ())
        return code, err, made

    def test_exit_code_2_when_the_corpus_commit_cannot_be_extracted(self):
        with mock.patch.object(run_eval, "CORPUS_COMMIT", "0" * 40):
            code, err, made = self.run_recording_tmp(
                self.args(self.h.binary("ok"), "--provider", "local")
            )
        self.assertEqual(code, 2, err)
        self.assertIn("取り出せません", err)
        self.assertEqual(self.h.records(), [])
        # 失敗の経路でも、一時の HOME（取り出しの途中のものを含む）は消える（M-20）
        self.assertTrue(made)
        for path in made:
            self.assertFalse(path.exists(), path)

    # 同梱の queries.json の正解は、すべて固定したコミットのコーパスにある。文書を移動・改番して
    # 正解のパスだけを新しい名前にすると、make eval が終了コード 2 になる
    def test_shipped_truth_documents_are_in_the_fixed_corpus(self):
        spec = json.loads((HERE / "queries.json").read_text(encoding="utf-8"))
        root = run_eval.extract_corpus(self.h.dir / "shipped-corpus")
        files = set(run_eval.corpus(root))
        missing = sorted(
            {p for q in spec["queries"] for p in q["truth"] if p not in files}
        )
        self.assertEqual(missing, [])

    # (e) 終了コード 2: 正解の文書が、固定したコミットのコーパスに無い。doc-db を起動せず、一時の HOME は消える
    def test_exit_code_2_when_a_truth_is_not_in_the_fixed_corpus(self):
        spec = json.loads(json.dumps(QUERIES))
        # この feature で足した文書（固定したコミットには無い。作業ツリーにはある）
        spec["queries"][0]["truth"] = [
            "docs/specs/local-embedding/design/DES-004_local_inference_design.md"
        ]
        self.h.queries.write_text(json.dumps(spec), encoding="utf-8")
        code, err, made = self.run_recording_tmp(
            self.args(self.h.binary("ok"), "--provider", "local")
        )
        self.assertEqual(code, 2, err)
        self.assertIn("正解の文書がコーパス", err)
        self.assertEqual(self.h.records(), [])
        self.assertTrue(made)
        for path in made:
            self.assertFalse(path.exists(), path)

    def test_unknown_provider_is_rejected(self):
        with contextlib.redirect_stderr(io.StringIO()):
            with self.assertRaises(SystemExit) as raised:
                run_eval.main(["--provider", "auto"])
        self.assertEqual(raised.exception.code, 2)


@unittest.skipIf(shutil.which("make") is None, "make がありません")
class MakefileTest(unittest.TestCase):
    """Makefile の eval と help（APP-004 QLT-403）。"""

    def make(self, *args) -> str:
        result = subprocess.run(
            ["make", "--no-print-directory", *args],
            cwd=ROOT,
            capture_output=True,
            text=True,
            check=True,
        )
        return result.stdout

    def test_eval_passes_the_provider_and_keeps_the_criteria(self):
        for extra, provider in (((), "openai"), (("EVAL_PROVIDER=local",), "local")):
            command = self.make("-n", "eval", *extra)
            self.assertIn(f"--provider {provider}", command)
            self.assertIn("--min-recall 0.90", command)
            self.assertIn("--max-avg-chunks 30", command)

    def test_help_does_not_require_an_api_key(self):
        help_text = self.make("help")
        eval_lines = [line for line in help_text.splitlines() if "make eval" in line]
        self.assertEqual(len(eval_lines), 1, help_text)
        self.assertNotIn("要 OPENAI_API_DOCDB_KEY", help_text)
        self.assertNotRegex(help_text, r"要[^。]*API")
        self.assertIn("local", eval_lines[0])
        self.assertIn("ローカル推論サーバー", eval_lines[0])


class StdlibOnlyTest(unittest.TestCase):
    # script とテストが標準ライブラリ以外を import していない（プロジェクトの方針）
    def test_only_stdlib_is_imported(self):
        for source in (HERE / "run_eval.py", Path(__file__).resolve()):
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
                    if source.name.endswith("_test.py") and top == "run_eval":
                        continue
                    self.assertIn(
                        top, sys.stdlib_module_names, f"{source.name}: {name}"
                    )


if __name__ == "__main__":
    unittest.main()
