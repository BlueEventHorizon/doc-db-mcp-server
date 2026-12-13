#!/usr/bin/env python3
"""動作環境の確認 `check_local_env.py` の回帰テスト（APP-004 ENV-402・PRE-402・TBD-401、DES-004 §4.5・§6.9・M-11）。

実機のコマンドも、実物のローカル推論サーバーも起動しない。一時のディレクトリに、
`text-embeddings-router`（loopback で /health・/v1/embeddings・/rerank に応える Python の stub）と、
`sysctl`・`uname`・`sw_vers`・`footprint`・`ps` の代わりを置き、check_local_env.run に渡す環境変数の
PATH をそのディレクトリだけにする。stub の振る舞いは環境変数（STUB_*）で決める。
"""

import ast
import contextlib
import io
import json
import os
import signal
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import check_local_env as cle  # noqa: E402

# ローカル推論サーバーの代わり。孫のプロセスも 1 つ起動する（子孫ごと止まることを確かめるため）。
ROUTER_STUB = r"""
import json, os, signal, subprocess, sys, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

args = sys.argv[1:]
if args == ["--version"]:
    print("text-embeddings-router 1.10.0-stub")
    sys.exit(0)
opts = dict(zip(args[0::2], args[1::2]))
role = "rerank" if "reranker" in opts["--model-id"] else "embedding"
mode = os.environ.get("STUB_MODE_" + role.upper(), "ok")
record_dir = os.environ["STUB_RECORD_DIR"]
if mode == "ignore_term":
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
if mode == "exit_early":
    sys.exit(7)
grandchild = subprocess.Popen(
    [sys.executable, "-I", "-c", "import time; time.sleep(600)"]
)
record = os.path.join(record_dir, role + ".json")
info = {"pid": os.getpid(), "grandchild": grandchild.pid, "argv": args, "requests": []}


def save():
    with open(record + ".tmp", "w") as f:
        json.dump(info, f)
    os.replace(record + ".tmp", record)


save()
started = time.monotonic()
DIM = 768


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def reply(self, status, body):
        data = json.dumps(body).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def note(self):
        info["requests"].append(
            {"path": self.path, "client": self.client_address[0],
             "host": self.headers.get("Host")}
        )
        save()

    def do_GET(self):
        self.note()
        ready = mode != "never_ready" and time.monotonic() - started > 0.2
        self.reply(200 if ready else 503, {})

    def do_POST(self):
        self.note()
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if mode == "crash_on_request":
            os._exit(9)
        if self.path == "/v1/embeddings":
            texts = body["input"]
            if len(texts) > 32:
                return self.reply(413, {"error": "batch too large"})
            data = []
            for i, text in enumerate(texts):
                seed = sum(text.encode()) % 97 + 1
                data.append({"index": i, "embedding": [((seed * (k + 1)) % 13) / 13.0 + 0.01 for k in range(DIM)]})
            return self.reply(200, {"data": data})
        if self.path == "/rerank":
            texts = body["texts"]
            if len(texts) > 32:
                return self.reply(413, {"error": "batch too large"})
            if body.get("raw_scores") is not False or body.get("truncate") is not True:
                return self.reply(422, {"error": "unexpected flags"})
            return self.reply(200, [{"index": i, "score": 1.0 / (i + 1)} for i in range(len(texts))])
        self.reply(404, {})


server = ThreadingHTTPServer((opts["--hostname"], int(opts["--port"])), Handler)
server.serve_forever()
"""

SYSCTL_STUB = r"""
import os, sys
key = sys.argv[-1]
values = {
    "hw.memsize": os.environ.get("STUB_MEMSIZE", str(64 * 1024**3)),
    "machdep.cpu.brand_string": "Apple M-stub",
    "kern.memorystatus_vm_pressure_level": os.environ.get("STUB_PRESSURE", "1"),
}
if key not in values:
    sys.exit(1)
print(values[key])
"""

UNAME_STUB = r"""
import os, sys
print(os.environ.get("STUB_OS", "Darwin") if sys.argv[1] == "-s" else os.environ.get("STUB_ARCH", "arm64"))
"""

SW_VERS_STUB = r"""
print("ProductName:\t\tmacOS\nProductVersion:\t\t26.0\nBuildVersion:\t\t25A000")
"""

FOOTPRINT_STUB = r"""
import sys
pid = sys.argv[sys.argv.index("-p") + 1]
print("======================================================================")
print(f"text-embeddings-router [{pid}]: 64-bit    Footprint: 1048576 B (16384 bytes per page)")
print("======================================================================")
print("    phys_footprint: 2097152 B")
"""

PS_STUB = r"""
import sys
pids = sys.argv[sys.argv.index("-p") + 1].split(",")
for _ in pids:
    print("  512")
"""

FAST = cle.Settings(
    startup_timeout=10.0,
    sample_interval=0.1,
    poll_interval=0.1,
    stop_grace=2.0,
    request_timeout=10.0,
    command_timeout=10.0,
)


def pid_alive(pid: int) -> bool:
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    return True


class CheckLocalEnvTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name)
        self.bin = self.tmp / "bin"
        self.bin.mkdir()
        self.records = self.tmp / "records"
        self.records.mkdir()
        self.models = self.tmp / "models"
        self.output = self.tmp / "out" / "result.json"
        self.place_models()
        for name, source in (
            ("text-embeddings-router", ROUTER_STUB),
            ("sysctl", SYSCTL_STUB),
            ("uname", UNAME_STUB),
            ("sw_vers", SW_VERS_STUB),
            ("footprint", FOOTPRINT_STUB),
            ("ps", PS_STUB),
        ):
            self.tool(name, source)
        self.environ = {"PATH": str(self.bin), "STUB_RECORD_DIR": str(self.records)}
        self.addCleanup(self.kill_leftovers)

    def tool(self, name: str, source: str):
        path = self.bin / name
        path.write_text(f"#!{sys.executable} -I\n{source}", encoding="utf-8")
        path.chmod(0o755)

    def place_models(self):
        for model in (cle.EMBEDDING_MODEL, cle.RERANK_MODEL):
            base = cle.PM.snapshot_dir(self.models, model)
            for name in model.files:
                (base / name).parent.mkdir(parents=True, exist_ok=True)
                (base / name).write_bytes(b"stub")

    def stub_records(self) -> dict:
        return {
            path.stem: json.loads(path.read_text())
            for path in self.records.glob("*.json")
        }

    def started_pids(self) -> list:
        pids = []
        for info in self.stub_records().values():
            pids += [info["pid"], info["grandchild"]]
        return pids

    def kill_leftovers(self):
        # テストが失敗しても、stub を残さない
        for pid in self.started_pids():
            with contextlib.suppress(ProcessLookupError):
                os.kill(pid, signal.SIGKILL)

    def assert_no_process_left(self, expected_servers: int = 2):
        pids = self.started_pids()
        self.assertEqual(len(pids), expected_servers * 2, self.stub_records())
        deadline = time.monotonic() + 5
        while any(pid_alive(p) for p in pids) and time.monotonic() < deadline:
            time.sleep(0.05)
        self.assertEqual(
            [p for p in pids if pid_alive(p)], [], "起動したプロセスが残っている"
        )

    def run_check(self, settings=FAST, **env):
        environ = dict(self.environ, **env)
        out, err = io.StringIO(), io.StringIO()
        code = cle.run(
            self.models,
            self.output,
            environ=environ,
            settings=settings,
            out=out,
            err=err,
        )
        result = json.loads(self.output.read_text(encoding="utf-8"))
        return code, result, out.getvalue(), err.getvalue()

    def results(self, result: dict) -> dict:
        return {item["id"]: item["result"] for item in result["criteria"]}

    # 合格（必要なメモリ 32GB ちょうどの端末。TBD-401 で確定した値）
    def test_pass_with_exactly_the_required_memory(self):
        code, result, out, err = self.run_check(STUB_MEMSIZE=str(32 * 1024**3))
        self.assertEqual(code, cle.EXIT_PASS, out + err)
        self.assertEqual(result["verdict"], "合格")
        self.assertEqual(
            self.results(result), {"1": "合格", "2": "合格", "3": "合格", "4": "合格"}
        )
        self.assertEqual(result["required_memory_bytes"], 32 * 1024**3)
        m = result["measurements"]
        self.assertIsNotNone(m["startup_to_ready_seconds"])
        self.assertEqual(m["embedding_chunks"], 64)
        self.assertEqual(m["search_queries"], 10)
        self.assertIsNotNone(m["embedding_seconds"])
        self.assertIsNotNone(m["search_seconds"])
        # footprint の phys_footprint（2 MiB）× 2 つ
        self.assertEqual(m["memory"]["peak_bytes"], 2 * 2097152)
        self.assertEqual(m["memory"]["idle_bytes"], 2 * 2097152)
        self.assertEqual(m["memory"]["methods"], ["footprint"])
        host = result["host"]
        self.assertEqual(host["memory_bytes"], 32 * 1024**3)
        self.assertEqual(host["cpu_brand"], "Apple M-stub")
        self.assertEqual(host["sw_vers"]["ProductName"], "macOS")
        self.assertEqual(host["router_version"], "text-embeddings-router 1.10.0-stub")
        self.assertIn("合格", out)
        for server in result["servers"].values():
            self.assertEqual(server["stop"]["processes_remaining"], False)
        self.assert_no_process_left()

    # 境界: 32GB に 1 バイト足りない端末は (4) が不合格（全体も不合格）
    def test_fail_when_memory_is_one_byte_short_of_32gb(self):
        code, result, _, _ = self.run_check(STUB_MEMSIZE=str(32 * 1024**3 - 1))
        self.assertEqual(self.results(result)["4"], "不合格")
        self.assertEqual(code, cle.EXIT_FAIL)

    # 必要なメモリを未設定（None）にすると (4) は「未確定」で、合否は (1)〜(3) で決まる
    def test_item_4_is_pending_when_the_required_memory_is_unset(self):
        with mock.patch.object(cle, "REQUIRED_MEMORY_BYTES", None):
            code, result, _, _ = self.run_check()
        self.assertEqual(self.results(result)["4"], "未確定")
        self.assertEqual(code, cle.EXIT_PASS)

    # 不合格: (1) Apple Silicon でない
    def test_fail_when_not_apple_silicon(self):
        code, result, _, _ = self.run_check(STUB_ARCH="x86_64")
        self.assertEqual(code, cle.EXIT_FAIL)
        self.assertEqual(result["verdict"], "不合格")
        self.assertEqual(self.results(result)["1"], "不合格")
        self.assertIn("x86_64", result["criteria"][0]["reason"])
        self.assert_no_process_left()

    # 不合格: (3) メモリの逼迫が critical に達した
    def test_fail_when_memory_pressure_reaches_critical(self):
        code, result, _, _ = self.run_check(STUB_PRESSURE="4")
        self.assertEqual(code, cle.EXIT_FAIL)
        self.assertEqual(self.results(result)["3"], "不合格")
        self.assertEqual(self.results(result)["2"], "合格")
        self.assert_no_process_left()

    # 打ち切り: 応答しないサーバー → 判定できない。terminate を無視しても kill で止める
    def test_timeout_is_undetermined_and_leaves_no_process(self):
        settings = cle.Settings(
            startup_timeout=1.0,
            sample_interval=0.1,
            poll_interval=0.1,
            stop_grace=0.5,
            request_timeout=5.0,
            command_timeout=10.0,
        )
        code, result, _, _ = self.run_check(
            settings, STUB_MODE_EMBEDDING="never_ready", STUB_MODE_RERANK="ignore_term"
        )
        self.assertEqual(code, cle.EXIT_UNDETERMINED)
        self.assertEqual(result["verdict"], "判定できない")
        self.assertEqual(self.results(result)["2"], "判定できない")
        self.assertIn("打ち切り", result["criteria"][1]["reason"])
        self.assertIn("kill", result["servers"]["rerank"]["stop"]["result"])
        self.assert_no_process_left()

    def test_health_response_after_deadline_is_not_accepted(self):
        ready = mock.Mock(ready_seconds=0.25)
        waiting = mock.Mock(ready_seconds=None, port=8081)
        waiting.exited.return_value = None
        settings = cle.Settings(startup_timeout=1.0)
        with (
            mock.patch.object(cle.time, "monotonic", side_effect=[0.75, 1.01]),
            mock.patch.object(cle, "interruptible", return_value=(200, None)) as get,
            self.assertRaises(TimeoutError),
        ):
            cle.wait_ready([ready, waiting], settings, 0.0)
        get.assert_called_once_with(
            cle.http_json, 8081, "/health", None, 0.25, deadline=1.0
        )
        self.assertIsNone(waiting.ready_seconds)

    def test_deadline_ends_wait_even_when_the_http_worker_has_not_returned(self):
        release = cle.threading.Event()
        try:
            with self.assertRaises(TimeoutError):
                cle.interruptible(release.wait, 2.0, deadline=time.monotonic() + 0.05)
        finally:
            release.set()

    def test_health_does_not_read_the_response_body(self):
        response = mock.MagicMock(status=200)
        response.__enter__.return_value = response
        with mock.patch.object(cle._OPENER, "open", return_value=response):
            self.assertEqual(cle.http_json(8080, "/health", None, 0.5), (200, None))
        response.read.assert_not_called()

    def test_sample_keeps_its_phase_when_readiness_changes_during_measurement(self):
        sampler = cle.Sampler(mock.Mock(), [], cle.Settings(), time.monotonic())

        def finish_startup(pids):
            sampler.phase = "idle"
            return 500, "footprint"

        with (
            mock.patch.object(sampler.probe, "total", side_effect=finish_startup),
            mock.patch.object(cle, "read_pressure", return_value=(1, None)),
        ):
            sampler.sample_once()
            sampler.probe.total.side_effect = None
            sampler.probe.total.return_value = (170, "footprint")
            sampler.sample_once("idle")
        memory = cle.memory_summary(sampler.samples)
        self.assertEqual(memory["peak_during_startup_bytes"], 500)
        self.assertEqual(memory["idle_bytes"], 170)

    def test_startup_timeout_is_undetermined_even_if_pressure_reached_critical(self):
        settings = cle.Settings(startup_timeout=1.0, sample_interval=0.1)
        code, result, _, _ = self.run_check(
            settings, STUB_MODE_EMBEDDING="never_ready", STUB_PRESSURE="4"
        )
        self.assertEqual(code, cle.EXIT_UNDETERMINED)
        self.assertEqual(self.results(result)["2"], "判定できない")
        self.assertEqual(self.results(result)["3"], "判定できない")
        self.assert_no_process_left()

    # 途中の失敗: Embedding の要求でサーバーが落ちる → (2) 不合格。孫も残らない
    def test_server_failure_midway_fails_and_leaves_no_process(self):
        code, result, _, _ = self.run_check(STUB_MODE_EMBEDDING="crash_on_request")
        self.assertEqual(code, cle.EXIT_FAIL)
        self.assertEqual(self.results(result)["2"], "不合格")
        self.assertIn("/v1/embeddings", result["criteria"][1]["reason"])
        self.assert_no_process_left()

    def test_server_exiting_before_ready_fails(self):
        code, result, _, _ = self.run_check(STUB_MODE_RERANK="exit_early")
        self.assertEqual(code, cle.EXIT_FAIL)
        self.assertIn("終了コード 7", result["criteria"][1]["reason"])
        # exit_early の stub は記録を残さないので、Embedding の 1 つだけを確かめる
        self.assert_no_process_left(expected_servers=1)

    # 例外・Ctrl-C の経路でも止める
    def test_unexpected_error_and_interrupt_stop_the_servers(self):
        with mock.patch.object(cle, "run_workload", side_effect=RuntimeError("boom")):
            code, result, _, _ = self.run_check()
        self.assertEqual(code, cle.EXIT_UNDETERMINED)
        self.assertIn("boom", result["criteria"][1]["reason"])
        self.assert_no_process_left()
        for path in self.records.glob("*.json"):
            path.unlink()
        with mock.patch.object(cle, "run_workload", side_effect=KeyboardInterrupt):
            code, result, _, _ = self.run_check()
        self.assertEqual(code, cle.EXIT_INTERRUPTED)
        self.assertIn("中断", result["criteria"][1]["reason"])
        self.assert_no_process_left()

    # 本物のシグナルを、この process に送る（run が据え付けた処理関数が受ける）
    @staticmethod
    def send(*signums):
        for signum in signums:
            os.kill(os.getpid(), signum)

    def assert_interrupted_and_stopped(self, code, result, check_records=True):
        self.assertEqual(code, cle.EXIT_INTERRUPTED)
        self.assertEqual(result["exit_code"], cle.EXIT_INTERRUPTED)
        self.assertIn("中断", result["criteria"][1]["reason"])
        self.assertEqual(sorted(result["servers"]), ["embedding", "rerank"])
        for server in result["servers"].values():
            self.assertIsNotNone(server["stop"])
            self.assertFalse(server["stop"]["processes_remaining"])
        if check_records:
            self.assert_no_process_left()

    # 起動の途中（1 つ目を起動した直後）の Ctrl-C でも、起動した 2 つを記録して止める
    def test_interrupt_while_starting_stops_the_servers(self):
        real_start = cle.Server.start
        groups = []

        def start_then_interrupt(server, router_path, environ):
            real_start(server, router_path, environ)
            groups.append(
                server.process.pid
            )  # start_new_session なので pid = プロセスグループ
            if server.role == "embedding":
                self.send(signal.SIGINT)

        with mock.patch.object(cle.Server, "start", start_then_interrupt):
            code, result, _, _ = self.run_check()
        # stub が自分の記録を書く前に止められることがあるので、プロセスグループで確かめる
        self.assert_interrupted_and_stopped(code, result, check_records=False)
        self.assertEqual(len(groups), 2)
        for pgid in groups:
            with self.assertRaises(
                ProcessLookupError, msg=f"グループ {pgid} が残っている"
            ):
                os.killpg(pgid, 0)
        for pid in self.started_pids():  # 記録を書けた stub（と孫）も残っていない
            self.assertFalse(pid_alive(pid), pid)

    # 測定の途中の SIGHUP でも止めて、中断（130）として終える
    def test_hangup_during_workload_stops_the_servers(self):
        real_embed = cle.embed

        def embed_then_hangup(server, texts, settings):
            self.send(signal.SIGHUP)
            return real_embed(server, texts, settings)

        with mock.patch.object(cle, "embed", embed_then_hangup):
            code, result, _, _ = self.run_check()
        self.assert_interrupted_and_stopped(code, result)

    # 後片付けの途中に続けて中断されても抜けずに止め切り、待たずに kill へ進む
    def test_repeated_interrupts_during_cleanup_still_stop_the_servers(self):
        real_stop_all, real_sampler_stop = cle.stop_all, cle.Sampler.stop

        def stop_all_after_signals(servers, grace, hurry):
            self.send(signal.SIGINT, signal.SIGTERM, signal.SIGHUP)
            return real_stop_all(servers, grace, hurry)

        def sampler_stop_after_signal(sampler):
            self.send(signal.SIGINT)
            return real_sampler_stop(sampler)

        settings = cle.Settings(
            startup_timeout=10.0,
            sample_interval=0.1,
            poll_interval=0.1,
            stop_grace=30.0,  # 待てば 30 秒かかる。急ぐので、すぐ kill へ進む
            request_timeout=10.0,
            command_timeout=10.0,
        )
        with (
            mock.patch.object(cle, "stop_all", stop_all_after_signals),
            mock.patch.object(cle.Sampler, "stop", sampler_stop_after_signal),
        ):
            started = time.monotonic()
            code, result, _, _ = self.run_check(settings)
            elapsed = time.monotonic() - started
        self.assert_interrupted_and_stopped(code, result)
        self.assertLess(elapsed, 25.0)
        for server in result["servers"].values():
            self.assertIn("kill", server["stop"]["result"])

    # 結果のファイルを書けなければ終了コード 4 で、要約にも書けていないことと 4 を出す
    def test_write_failure_reports_exit_code_4(self):
        (self.tmp / "out").write_text("ファイルなのでディレクトリを作れない")
        out, err = io.StringIO(), io.StringIO()
        code = cle.run(
            self.models,
            self.output,
            environ=self.environ,
            settings=FAST,
            out=out,
            err=err,
        )
        self.assertEqual(code, cle.EXIT_WRITE)
        self.assertIn("書けませんでした", err.getvalue())
        self.assertIn("結果のファイルは書けていない", out.getvalue())
        self.assertIn("終了コード 4", out.getvalue())
        self.assertNotIn("終了コード 0", out.getvalue())
        self.assert_no_process_left()

    # モデルのディレクトリが無ければ、起動せずに判定できない
    def test_missing_model_directory_starts_nothing(self):
        (
            cle.PM.snapshot_dir(self.models, cle.RERANK_MODEL) / "model.safetensors"
        ).unlink()
        code, result, _, _ = self.run_check()
        self.assertEqual(code, cle.EXIT_UNDETERMINED)
        self.assertEqual(self.stub_records(), {})
        reason = result["criteria"][1]["reason"]
        self.assertIn("rerank", reason)
        self.assertIn("model.safetensors", reason)
        self.assertEqual(result["models"]["embedding"]["missing_files"], [])
        self.assertEqual(self.results(result)["3"], "判定できない")

    # footprint が無ければ ps の RSS で測る
    def test_falls_back_to_ps_without_footprint(self):
        (self.bin / "footprint").unlink()
        code, result, _, _ = self.run_check()
        self.assertEqual(code, cle.EXIT_PASS)
        self.assertEqual(result["measurements"]["memory"]["methods"], ["ps_rss"])
        self.assertEqual(result["measurements"]["memory"]["peak_bytes"], 2 * 512 * 1024)
        self.assert_no_process_left()

    # 接続先は loopback だけで、環境変数のプロキシを通さない
    def test_connects_only_to_loopback_without_proxy(self):
        proxy = {"HTTP_PROXY": "http://192.0.2.1:9", "http_proxy": "http://192.0.2.1:9"}
        with mock.patch.dict(os.environ, proxy):
            code, result, _, _ = self.run_check()
        self.assertEqual(code, cle.EXIT_PASS)
        records = self.stub_records()
        self.assertEqual(sorted(records), ["embedding", "rerank"])
        for info in records.values():
            opts = dict(zip(info["argv"][0::2], info["argv"][1::2]))
            self.assertEqual(opts["--hostname"], "127.0.0.1")
            self.assertTrue(info["requests"])
            for request in info["requests"]:
                self.assertEqual(request["client"], "127.0.0.1")
                self.assertTrue(request["host"].startswith("127.0.0.1:"), request)
        paths = [r["path"] for r in records["embedding"]["requests"]]
        # 64 チャンクを 32 件ずつ 2 回、10 件の検索の文を 1 件ずつ
        self.assertEqual(paths.count("/v1/embeddings"), 2 + 10)
        self.assertEqual(
            [r["path"] for r in records["rerank"]["requests"]].count("/rerank"), 10
        )
        for server in result["servers"].values():
            self.assertTrue(server["base_url"].startswith("http://127.0.0.1:"))
        # モデルのディレクトリは provision_models.py の配置
        self.assertEqual(
            records["embedding"]["argv"][1],
            str(cle.PM.snapshot_dir(self.models, cle.EMBEDDING_MODEL)),
        )
        self.assert_no_process_left()

    def test_help_shows_usage_and_exit_codes(self):
        out = io.StringIO()
        with self.assertRaises(SystemExit) as raised, contextlib.redirect_stdout(out):
            cle.parse_args(["run", "--help"])
        self.assertEqual(raised.exception.code, 0)
        self.assertIn("model_dir", out.getvalue())
        self.assertIn("終了コード", out.getvalue())
        err = io.StringIO()
        with self.assertRaises(SystemExit) as raised, contextlib.redirect_stderr(err):
            cle.parse_args(["run", str(self.models)])
        self.assertEqual(raised.exception.code, cle.EXIT_USAGE)

    def test_parse_footprint_units(self):
        self.assertEqual(
            cle.parse_footprint("x [1]: 64-bit    Footprint: 17 GB"), 17 * 1024**3
        )
        self.assertEqual(
            cle.parse_footprint("phys_footprint: 1,024 B\nFootprint: 9 MB"), 1024
        )
        with self.assertRaises(ValueError):
            cle.parse_footprint("nothing")


class StdlibOnlyTest(unittest.TestCase):
    # script とテストが標準ライブラリ以外を import していない
    def test_only_stdlib_is_imported(self):
        allowed_local = {"check_local_env"}
        sources = (HERE / "check_local_env.py", Path(__file__).resolve())
        for source in sources:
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
        # stub の source も標準ライブラリだけ
        for stub in (
            ROUTER_STUB,
            SYSCTL_STUB,
            UNAME_STUB,
            SW_VERS_STUB,
            FOOTPRINT_STUB,
            PS_STUB,
        ):
            for node in ast.walk(ast.parse(stub)):
                if isinstance(node, ast.Import):
                    for alias in node.names:
                        self.assertIn(alias.name.split(".")[0], sys.stdlib_module_names)
                elif isinstance(node, ast.ImportFrom):
                    self.assertIn(node.module.split(".")[0], sys.stdlib_module_names)


if __name__ == "__main__":
    unittest.main()
