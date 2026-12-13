#!/usr/bin/env python3
"""provider `local` の動作環境の確認（APP-004 ENV-401〜403・PRE-402・TBD-401、DES-004 §4.5・§6.9・M-11）。

使い方:
    check_local_env.py run <モデルのディレクトリ> <出力先の JSON>

<モデルのディレクトリ> は `provision_models.py download <DIR>` の <DIR>（Embedding と Rerank の
2 つのモデルの場所は、provision_models.py の固定の表 `MODELS` から求める）。

端末の情報（`sysctl -n hw.memsize`・`sysctl -n machdep.cpu.brand_string`・`uname -s`・`uname -m`・
`sw_vers`・`text-embeddings-router --version`）を集め、空いた loopback の port で、Embedding と Rerank の
ローカル推論サーバーを両方起動する。0.5 秒ごとに 2 つの合計のメモリ（`footprint`、無ければ `ps` の RSS）と
メモリの逼迫（`sysctl -n kern.memorystatus_vm_pressure_level`）を測り、起動から応答までの時間、決まった
64 チャンクの Embedding の時間、10 件の検索（検索の文の Embedding と Rerank）の時間を測る。
合否（DES-004 §6.9 の (1)〜(4)）と測定値・端末の情報を 1 つの JSON に書き、2 つのサーバーを必ず止める。

接続先は 127.0.0.1 だけで、環境変数のプロキシを通さない。外部へは何も送らない（ENV-402）。

終了コード（設計に定めが無いので、この script で決めた値）:
    0 = 合格、1 = 不合格、2 = 使い方の誤り、3 = 判定できない（打ち切り・測れない項目がある）、
    4 = 結果のファイルを書けない、130 = 中断された（Ctrl-C など。サーバーは止めてから終える）
Python の標準ライブラリだけで書く（プロジェクトの方針）。
"""

import argparse
import contextlib
import http.client
import importlib.util
import json
import math
import os
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request
from dataclasses import dataclass
from pathlib import Path

HERE = Path(__file__).resolve().parent


def _load_provision_models():
    """同じディレクトリの provision_models.py を読み込む（-I では script のディレクトリが sys.path に入らない）。"""
    name = "_doc_db_provision_models"
    if name in sys.modules:
        return sys.modules[name]
    spec = importlib.util.spec_from_file_location(name, HERE / "provision_models.py")
    module = importlib.util.module_from_spec(spec)
    sys.modules[name] = module
    spec.loader.exec_module(module)
    return module


PM = _load_provision_models()
# provision_models.MODELS は (Embedding, Rerank) の順（同 script の表が正本。DES-004 §6.9）
EMBEDDING_MODEL, RERANK_MODEL = PM.MODELS

# ENV-401 の必要なメモリ（バイト）。32GB（TBD-401 で確定）。実測は 64GB の Mac だけで、起動の途中の
# ピークはウォームアップの一時的な確保として含めない。None にすると (4) を「未確定」と書く。
REQUIRED_MEMORY_BYTES = 32 * 1024**3

ROUTER = "text-embeddings-router"
LOOPBACK = "127.0.0.1"
EXPECTED_DIM = 768  # cl-nagoya/ruri-v3-310m の次元数（DES-004 §6.1 の local.dim）
QUERY_PREFIX = "検索クエリ: "  # DES-004 §6.1 の local.query_prefix の既定
DOCUMENT_PREFIX = "検索文書: "  # DES-004 §6.1 の local.document_prefix の既定
BATCH_SIZE = 32  # ローカル推論サーバーの 1 回の受付の上限（既定。DES-004 §6.2・§6.5）
RERANK_CANDIDATES = 30  # top_n 10 × rerank.factor 3（APP-004 RR-403）
RERANK_TEXT_CHARS = 1000  # doc-db と同じく本文を 1000 文字で切る（DES-004 §6.5）
PRESSURE_CRITICAL = (
    4  # kern.memorystatus_vm_pressure_level: 1 = normal、2 = warn、4 = critical
)
READINESS_METHOD = (
    "GET /health が HTTP 200 を返すまで、起動から 0.5 秒ごとに確かめる（2 つとも）"
)

PASS, FAIL, UNDETERMINED, PENDING = "合格", "不合格", "判定できない", "未確定"
EXIT_PASS, EXIT_FAIL, EXIT_USAGE, EXIT_UNDETERMINED, EXIT_WRITE, EXIT_INTERRUPTED = (
    0,
    1,
    2,
    3,
    4,
    130,
)
EXIT_CODES = {
    str(EXIT_PASS): "合格",
    str(EXIT_FAIL): "不合格",
    str(EXIT_USAGE): "使い方の誤り",
    str(EXIT_UNDETERMINED): "判定できない（打ち切り・測れない項目がある）",
    str(EXIT_WRITE): "結果のファイルを書けない",
    str(EXIT_INTERRUPTED): "中断された（Ctrl-C など）",
}

TOPICS = (
    "ハイブリッド検索",
    "差分登録",
    "見出しの境界での分割",
    "語彙一致の点数",
    "全文 GREP",
    "再ランク",
    "設定ファイル",
    "削除の予約",
)
ASPECTS = (
    "の目的と、取りこぼしを避ける方針について説明する。",
    "の入力と出力の形を、例を挙げて示す。",
    "が失敗したときの扱いと、利用者への報告を述べる。",
    "の性能の目安と、測り方を記録する。",
    "を変えるときに確かめるテストを列挙する。",
    "と他の機能の関係を、層の向きに沿って整理する。",
    "の設定の項目と、省略したときの値をまとめる。",
    "の歴史的な経緯と、旧い版との違いを残す。",
)
# 決まった 64 チャンク（Embedding の測定に使う）
CHUNKS = tuple(
    f"## {topic}\n\n第{i * len(ASPECTS) + j + 1}節。{topic}{aspect}"
    f"この文は doc-db の動作環境の確認に使う決まった文書である。"
    for i, topic in enumerate(TOPICS)
    for j, aspect in enumerate(ASPECTS)
)
# 決まった 10 件の検索の文
QUERIES = (
    "差分登録で Embedding を再計算しない条件は",
    "全文 GREP の結果の扱い",
    "再ランクが失敗したときの報告",
    "設定ファイルを省略したときの値",
    "見出しの境界でチャンクを分ける方法",
    "語彙一致の点数の測り方",
    "削除の予約を変えるときのテスト",
    "ハイブリッド検索の目的",
    "旧い版との違い",
    "層の向きに沿った整理",
)


@dataclass(frozen=True)
class Settings:
    """測定の時間の設定。既定は設計の値（テストだけが短くする。利用者向けの引数には出さない）。"""

    startup_timeout: float = 600.0  # 起動を待つ上限（打ち切り。合否の基準ではない）
    sample_interval: float = 0.5  # メモリと逼迫を測る間隔
    poll_interval: float = 0.5  # 応答を確かめる間隔
    stop_grace: float = 10.0  # terminate の後、kill するまで待つ時間
    request_timeout: float = 120.0  # Embedding と Rerank の 1 回の要求の制限時間
    command_timeout: float = 15.0  # 端末の情報・測定のコマンドの制限時間


class WorkloadError(Exception):
    """Embedding か検索が失敗した（(2) を不合格にする）。"""


class Interrupted(Exception):
    """Ctrl-C・SIGTERM・SIGHUP で中断された（INTERRUPTS.check が決まった場所でだけ上げる）。"""


class Interrupts:
    """中断の印。シグナルの処理関数は印を立てるだけで、例外を投げない。

    例外を非同期に投げると、起動の途中（Popen と記録の間）や後片付けの途中に例外が上がり、
    起動したサーバーを止めないまま抜けうる（DES-004 §6.9・M-11）。そこで印だけを立て、
    待ちの合間（check）で Interrupted を上げる。後片付けは印を見ても抜けず、急ぐだけにする。
    """

    SIGNALS = (signal.SIGINT, signal.SIGTERM, signal.SIGHUP)

    def __init__(self):
        self.count = 0

    @property
    def pending(self) -> bool:
        return self.count > 0

    def handler(self, signum, frame):
        self.count += 1

    def check(self):
        if self.pending:
            raise Interrupted

    @contextlib.contextmanager
    def installed(self):
        """処理関数を据え付け、終われば元に戻す（main thread でだけ据え付けられる）。"""
        if threading.current_thread() is not threading.main_thread():
            yield
            return
        previous = {sig: signal.signal(sig, self.handler) for sig in self.SIGNALS}
        try:
            yield
        finally:
            for sig, old in previous.items():
                signal.signal(sig, old)


INTERRUPTS = Interrupts()


def pause(seconds: float) -> None:
    """seconds だけ待つ。中断されたら、待ちの合間に Interrupted を上げる。"""
    deadline = time.monotonic() + seconds
    while True:
        INTERRUPTS.check()
        left = deadline - time.monotonic()
        if left <= 0:
            return
        time.sleep(min(0.05, left))


def interruptible(func, *args, deadline=None):
    """func を別の thread で呼び、終わりを待つ間に中断を見る（HTTP の要求を待つ間も中断に応える）。"""
    box = {}

    def target():
        try:
            box["value"] = func(*args)
        except BaseException as error:  # noqa: BLE001 - 呼び出し元の thread でそのまま上げ直す
            box["error"] = error

    worker = threading.Thread(target=target, daemon=True)
    worker.start()
    while worker.is_alive():
        INTERRUPTS.check()
        if deadline is None:
            worker.join(0.05)
        else:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError
            worker.join(min(0.05, remaining))
    INTERRUPTS.check()
    if "error" in box:
        raise box["error"]
    return box["value"]


def criterion(cid: str, name: str, result: str, reason: str) -> dict:
    return {"id": cid, "name": name, "result": result, "reason": reason}


# ---------------------------------------------------------------- コマンド


class Commands:
    """外部コマンドの実行。PATH は渡された環境変数から引く。"""

    def __init__(self, environ: dict, settings: Settings):
        self.environ = environ
        self.settings = settings

    def which(self, name: str):
        return shutil.which(name, path=self.environ.get("PATH", ""))

    def run(self, argv: list) -> str:
        """実行して標準出力を返す。失敗は RuntimeError（理由つき）。"""
        path = self.which(argv[0])
        if path is None:
            raise RuntimeError(f"{argv[0]} が見つからない（PATH にない）")
        try:
            completed = subprocess.run(
                [path, *argv[1:]],
                env=self.environ,
                stdin=subprocess.DEVNULL,
                capture_output=True,
                text=True,
                timeout=self.settings.command_timeout,
            )
        except subprocess.TimeoutExpired:
            raise RuntimeError(
                f"{' '.join(argv)} が {self.settings.command_timeout} 秒で終わらない"
            ) from None
        except OSError as error:
            raise RuntimeError(f"{' '.join(argv)} を実行できない: {error}") from error
        if completed.returncode != 0:
            detail = (completed.stderr or completed.stdout).strip()[:300]
            raise RuntimeError(
                f"{' '.join(argv)} が終了コード {completed.returncode} で終わった: {detail}"
            )
        return completed.stdout


def collect_host(commands: Commands) -> dict:
    """端末の情報。取れなかった値は None とし、理由を errors に書く。"""
    host = {
        "memory_bytes": None,
        "cpu_brand": None,
        "os_name": None,
        "machine": None,
        "sw_vers": None,
        "router_version": None,
        "errors": {},
    }

    def take(key, argv, convert=lambda text: text.strip()):
        try:
            host[key] = convert(commands.run(argv))
        except (RuntimeError, ValueError) as error:
            host["errors"][key] = str(error)

    take("memory_bytes", ["sysctl", "-n", "hw.memsize"], lambda t: int(t.strip()))
    take("cpu_brand", ["sysctl", "-n", "machdep.cpu.brand_string"])
    take("os_name", ["uname", "-s"])
    take("machine", ["uname", "-m"])
    take("sw_vers", ["sw_vers"], parse_sw_vers)
    take("router_version", [ROUTER, "--version"])
    return host


def parse_sw_vers(text: str) -> dict:
    values = {}
    for line in text.splitlines():
        key, sep, value = line.partition(":")
        if sep:
            values[key.strip()] = value.strip()
    if not values:
        raise ValueError(f"sw_vers の出力を解釈できない: {text.strip()[:200]!r}")
    return values


_UNITS = {
    "": 1,
    "B": 1,
    "K": 1024,
    "KB": 1024,
    "KIB": 1024,
    "M": 1024**2,
    "MB": 1024**2,
    "MIB": 1024**2,
    "G": 1024**3,
    "GB": 1024**3,
    "GIB": 1024**3,
    "T": 1024**4,
    "TB": 1024**4,
    "TIB": 1024**4,
}
_PHYS = re.compile(r"\bphys_footprint:\s*([\d.,]+)\s*([KMGT]?i?B)?\b", re.IGNORECASE)
_FOOT = re.compile(r"\bFootprint:\s*([\d.,]+)\s*([KMGT]?i?B)?\b")


def parse_footprint(text: str) -> int:
    """footprint の出力から、そのプロセスのメモリ（バイト）を取り出す。phys_footprint を優先する。"""
    for pattern in (_PHYS, _FOOT):
        match = pattern.search(text)
        if match:
            number = float(match.group(1).replace(",", ""))
            unit = (match.group(2) or "").upper()
            return int(number * _UNITS[unit])
    raise ValueError(f"footprint の出力を解釈できない: {text.strip()[:200]!r}")


class MemoryProbe:
    """2 つのサーバーの合計のメモリ。footprint を使い、無いか読めなければ ps の RSS。"""

    def __init__(self, commands: Commands):
        self.commands = commands
        self.footprint = commands.which("footprint") is not None
        self.notes = []

    def total(self, pids: list):
        """(合計のバイト数, 方法)。測れなければ (None, 理由)。"""
        if self.footprint:
            try:
                total = 0
                for pid in pids:
                    total += parse_footprint(
                        self.commands.run(["footprint", "-f", "bytes", "-p", str(pid)])
                    )
                return total, "footprint"
            except (RuntimeError, ValueError) as error:
                if not self.notes:
                    self.notes.append(
                        f"footprint で測れず ps の RSS に切り替えた: {error}"
                    )
                self.footprint = False
        try:
            text = self.commands.run(
                ["ps", "-o", "rss=", "-p", ",".join(map(str, pids))]
            )
            values = [int(line) for line in text.split() if line.strip()]
            if not values:
                return None, "ps が値を返さない（プロセスが無い）"
            return sum(values) * 1024, "ps_rss"
        except (RuntimeError, ValueError) as error:
            return None, f"ps で測れない: {error}"


def read_pressure(commands: Commands):
    """(逼迫の値, None) か (None, 理由)。"""
    try:
        text = commands.run(["sysctl", "-n", "kern.memorystatus_vm_pressure_level"])
        return int(text.strip()), None
    except (RuntimeError, ValueError) as error:
        return None, str(error)


class Sampler(threading.Thread):
    """0.5 秒ごとに、2 つのサーバーの合計のメモリとメモリの逼迫を測る。"""

    def __init__(self, commands: Commands, pids: list, settings: Settings, t0: float):
        super().__init__(daemon=True)
        self.commands = commands
        self.pids = pids
        self.settings = settings
        self.t0 = t0
        self.probe = MemoryProbe(commands)
        self.samples = []
        self.errors = []
        self.phase = "startup"
        self.stopped = threading.Event()
        self.lock = threading.Lock()

    def sample_once(self, phase=None) -> dict:
        phase = phase or self.phase
        started = time.monotonic()
        memory, method = self.probe.total(self.pids)
        pressure, pressure_error = read_pressure(self.commands)
        sample = {
            "t": round(started - self.t0, 3),
            "phase": phase,
            "memory_bytes": memory,
            "memory_method": method if memory is not None else None,
            "pressure_level": pressure,
        }
        with self.lock:
            self.samples.append(sample)
            if memory is None:
                self.errors.append(f"メモリ: {method}")
            if pressure_error is not None:
                self.errors.append(f"メモリの逼迫: {pressure_error}")
        return sample

    def run(self):
        next_at = time.monotonic()
        while not self.stopped.is_set():
            phase = self.phase
            # 待機時は、応答直後の明示測定 1 回だけを記録する。
            if phase != "idle":
                self.sample_once(phase)
            next_at += self.settings.sample_interval
            self.stopped.wait(max(0.0, next_at - time.monotonic()))

    def stop(self):
        self.stopped.set()
        self.join(timeout=self.settings.command_timeout * 3)


# ---------------------------------------------------------------- HTTP（loopback だけ・プロキシなし）


class _NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args, **kwargs):
        return None


# 環境変数のプロキシを通さず、リダイレクトを追わない（接続先を 127.0.0.1 から変えない）
_OPENER = urllib.request.build_opener(urllib.request.ProxyHandler({}), _NoRedirect())


def loopback_url(port: int, path: str) -> str:
    url = f"http://{LOOPBACK}:{port}{path}"
    if not url.startswith(f"http://{LOOPBACK}:"):
        raise ValueError(f"loopback 以外の接続先: {url}")
    return url


def http_json(port: int, path: str, payload, timeout: float):
    """loopback のサーバーに JSON を送り（payload が None なら GET）、(status, 応答) を返す。"""
    data = None if payload is None else json.dumps(payload).encode("utf-8")
    request = urllib.request.Request(
        loopback_url(port, path),
        data=data,
        method="GET" if payload is None else "POST",
        headers={"Content-Type": "application/json"},
    )
    try:
        with _OPENER.open(request, timeout=timeout) as response:
            if payload is None:
                return response.status, None
            body = response.read()
            status = response.status
    except urllib.error.HTTPError as error:
        with error:
            if payload is None:
                return error.code, None
            body = error.read()
        return error.code, body.decode("utf-8", "replace")[:300]
    return status, json.loads(body.decode("utf-8"))


def free_ports(count: int) -> list:
    sockets = []
    try:
        for _ in range(count):
            sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            sock.bind((LOOPBACK, 0))
            sockets.append(sock)
        return [sock.getsockname()[1] for sock in sockets]
    finally:
        for sock in sockets:
            sock.close()


# ---------------------------------------------------------------- サーバーの起動と停止


class Server:
    """起動した 1 つのローカル推論サーバー（自分のプロセスグループで動かす）。"""

    def __init__(self, role: str, model, model_dir: Path, port: int, log_dir: Path):
        self.role = role
        self.model = model
        self.model_dir = model_dir
        self.port = port
        self.log_path = log_dir / f"{role}.log"
        self.process = None
        self.ready_seconds = None
        self.stop_result = None

    def command(self, router_path: str) -> list:
        return [
            router_path,
            "--model-id",
            str(self.model_dir),
            "--hostname",
            LOOPBACK,
            "--port",
            str(self.port),
        ]

    def start(self, router_path: str, environ: dict):
        with self.log_path.open("wb") as log:
            self.process = subprocess.Popen(
                self.command(router_path),
                env=environ,
                stdin=subprocess.DEVNULL,
                stdout=log,
                stderr=subprocess.STDOUT,
                start_new_session=True,  # 子孫ごと止めるため、自分のプロセスグループにする
            )

    def exited(self):
        return None if self.process is None else self.process.poll()

    def log_tail(self, limit: int = 2000) -> str:
        try:
            data = self.log_path.read_bytes()
        except OSError:
            return ""
        return data[-limit:].decode("utf-8", "replace")

    def stop(self, grace: float, hurry=lambda: False):
        """terminate して待ち、残ればプロセスグループごと kill する。結果を stop_result に書く。

        例外で抜けない（中断の印を見ても待ちを打ち切って kill へ進むだけ。hurry が真になったら急ぐ）。
        """
        if self.process is None:
            return
        pgid = self.process.pid
        how = "既に終了していた" if self.process.poll() is not None else None
        _signal_group(pgid, signal.SIGTERM)
        deadline = time.monotonic() + grace
        while time.monotonic() < deadline and not hurry():
            if self.process.poll() is not None and not _group_alive(pgid):
                break
            time.sleep(0.05)
        if self.process.poll() is None or _group_alive(pgid):
            _signal_group(pgid, signal.SIGKILL)
            how = "kill で停止した（terminate で止まらなかった）"
            self.process.wait()
            deadline = time.monotonic() + 5.0
            while _group_alive(pgid) and time.monotonic() < deadline:
                time.sleep(0.05)
        elif how is None:
            how = "terminate で停止した"
        remaining = _group_alive(pgid)
        self.stop_result = {
            "result": how,
            "exit_code": self.process.returncode,
            "processes_remaining": remaining,
        }


def stop_all(servers: list, grace: float, hurry=lambda: False) -> None:
    """すべてを止める。"""
    for server in servers:
        if server.stop_result is not None:
            continue  # 止め終えたものは止め直さない（結果の記録を上書きしない）
        server.stop(grace, hurry)


def cleanup(sampler, servers: list, settings: Settings) -> None:
    """後片付け。サーバーを先に止め、その後で測定のスレッドの終わりを待つ。

    例外で抜けない（中断の処理関数は印を立てるだけ）。後片付けの間に新たに中断されたら、
    terminate の後を待たずに kill へ進む（DES-004 §6.9・M-11: 2 つのサーバーを必ず止める）。
    """
    count_at_start = INTERRUPTS.count
    if sampler is not None:
        sampler.stopped.set()  # 合図だけ（待たない）。待つのはサーバーを止めた後
    stop_all(
        servers, settings.stop_grace, hurry=lambda: INTERRUPTS.count > count_at_start
    )
    if sampler is not None:
        sampler.stop()


def _signal_group(pgid: int, sig) -> None:
    try:
        os.killpg(pgid, sig)
    except (ProcessLookupError, PermissionError):
        pass


def _group_alive(pgid: int) -> bool:
    try:
        os.killpg(pgid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    return True


# ---------------------------------------------------------------- 測定の手順


def model_dirs(root: Path) -> dict:
    """2 つのモデルのディレクトリと、欠けているファイル。"""
    found = {}
    for role, model in (("embedding", EMBEDDING_MODEL), ("rerank", RERANK_MODEL)):
        base = PM.snapshot_dir(root, model)
        missing = [name for name in model.files if not (base / name).is_file()]
        found[role] = {
            "model": model.repo,
            "revision": model.revision,
            "dir": str(base),
            "missing_files": missing,
        }
    return found


def wait_ready(servers: list, settings: Settings, t0: float) -> None:
    """2 つが /health に 200 で応えるまで待つ。プロセスが終われば WorkloadError、上限を超えれば TimeoutError。"""
    deadline = t0 + settings.startup_timeout
    while True:
        for server in servers:
            if server.ready_seconds is not None:
                continue
            code = server.exited()
            if code is not None:
                raise WorkloadError(
                    f"{server.role} のローカル推論サーバーが、応答する前に終了した"
                    f"（終了コード {code}）"
                )
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError
            try:
                status, _ = interruptible(
                    http_json,
                    server.port,
                    "/health",
                    None,
                    min(2.0, remaining),
                    deadline=deadline,
                )
            except TimeoutError:
                if time.monotonic() >= deadline:
                    raise
                continue
            except (OSError, ValueError, http.client.HTTPException):
                continue
            now = time.monotonic()
            if now >= deadline:
                raise TimeoutError
            if status == 200:
                server.ready_seconds = round(now - t0, 3)
        if all(server.ready_seconds is not None for server in servers):
            return
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise TimeoutError
        pause(min(settings.poll_interval, remaining))


def _checked_vectors(body, count: int) -> list:
    data = body.get("data") if isinstance(body, dict) else None
    if not isinstance(data, list) or len(data) != count:
        raise WorkloadError(f"Embedding の応答の件数が {count} ではない")
    vectors = [None] * count
    for item in data:
        index = item.get("index") if isinstance(item, dict) else None
        vector = item.get("embedding") if isinstance(item, dict) else None
        if (
            not isinstance(index, int)
            or not 0 <= index < count
            or vectors[index] is not None
        ):
            raise WorkloadError(f"Embedding の応答の index が不正: {index!r}")
        if not isinstance(vector, list) or len(vector) != EXPECTED_DIM:
            got = len(vector) if isinstance(vector, list) else type(vector).__name__
            raise WorkloadError(f"Embedding の次元数が {EXPECTED_DIM} ではない: {got}")
        if not all(isinstance(v, (int, float)) and math.isfinite(v) for v in vector):
            raise WorkloadError("Embedding に有限でない値がある")
        vectors[index] = vector
    return vectors


def embed(server: Server, texts: list, settings: Settings) -> list:
    vectors = []
    for start in range(0, len(texts), BATCH_SIZE):
        batch = texts[start : start + BATCH_SIZE]
        payload = {"model": server.model.repo, "input": batch}
        status, body = _post(server, "/v1/embeddings", payload, settings)
        if status != 200:
            raise WorkloadError(f"/v1/embeddings が HTTP {status} を返した: {body}")
        vectors += _checked_vectors(body, len(batch))
    return vectors


def rerank(server: Server, query: str, texts: list, settings: Settings) -> list:
    scores = [None] * len(texts)
    for start in range(0, len(texts), BATCH_SIZE):
        batch = [text[:RERANK_TEXT_CHARS] for text in texts[start : start + BATCH_SIZE]]
        payload = {
            "query": query,
            "texts": batch,
            "raw_scores": False,
            "truncate": True,
        }
        status, body = _post(server, "/rerank", payload, settings)
        if status != 200:
            raise WorkloadError(f"/rerank が HTTP {status} を返した: {body}")
        if not isinstance(body, list):
            raise WorkloadError("/rerank の応答が配列ではない")
        for item in body:
            index = item.get("index") if isinstance(item, dict) else None
            score = item.get("score") if isinstance(item, dict) else None
            if not isinstance(index, int) or not 0 <= index < len(batch):
                raise WorkloadError(f"/rerank の応答の index が不正: {index!r}")
            if not isinstance(score, (int, float)) or not (
                math.isfinite(score) and 0.0 <= score <= 1.0
            ):
                raise WorkloadError(
                    f"/rerank の点が 0〜1 の有限の値ではない: {score!r}"
                )
            scores[start + index] = score
    if any(score is None for score in scores):
        raise WorkloadError("/rerank が点を返さなかった候補がある")
    return scores


def _post(server: Server, path: str, payload, settings: Settings):
    try:
        return interruptible(
            http_json, server.port, path, payload, settings.request_timeout
        )
    except (OSError, ValueError, http.client.HTTPException) as error:
        code = server.exited()
        ended = (
            f"（サーバーは終了コード {code} で終了している）"
            if code is not None
            else ""
        )
        raise WorkloadError(
            f"{path} に送れない、または応答を読めない: {error!r}{ended}"
        ) from error


def cosine(a: list, b: list) -> float:
    dot = sum(x * y for x, y in zip(a, b))
    norm = math.sqrt(sum(x * x for x in a)) * math.sqrt(sum(y * y for y in b))
    return dot / norm if norm else 0.0


def run_workload(embedding: Server, reranker: Server, settings: Settings) -> dict:
    """決まった 64 チャンクの Embedding と、10 件の検索（検索の文の Embedding と Rerank）の時間を測る。"""
    started = time.monotonic()
    vectors = embed(embedding, [DOCUMENT_PREFIX + chunk for chunk in CHUNKS], settings)
    embed_seconds = time.monotonic() - started
    started = time.monotonic()
    for query in QUERIES:
        (query_vector,) = embed(embedding, [QUERY_PREFIX + query], settings)
        ranked = sorted(
            range(len(CHUNKS)),
            key=lambda i: cosine(query_vector, vectors[i]),
            reverse=True,
        )[:RERANK_CANDIDATES]
        rerank(reranker, query, [CHUNKS[i] for i in ranked], settings)
    search_seconds = time.monotonic() - started
    return {
        "embedding_chunks": len(CHUNKS),
        "embedding_seconds": round(embed_seconds, 3),
        "search_queries": len(QUERIES),
        "search_rerank_candidates": RERANK_CANDIDATES,
        "search_seconds": round(search_seconds, 3),
    }


def judge(host: dict, status: dict, samples: list) -> list:
    """DES-004 §6.9 の (1)〜(4)。"""
    items = []
    # (1) OS が macOS で、CPU が Apple Silicon（uname -m が arm64）
    name = "OS が macOS で、CPU が Apple Silicon（uname -m が arm64）"
    if host["os_name"] is None or host["machine"] is None:
        reason = "; ".join(
            f"{k}: {v}"
            for k, v in host["errors"].items()
            if k in ("os_name", "machine")
        )
        items.append(
            criterion("1", name, UNDETERMINED, f"端末の情報を取れない（{reason}）")
        )
    else:
        ok = host["os_name"] == "Darwin" and host["machine"] == "arm64"
        items.append(
            criterion(
                "1",
                name,
                PASS if ok else FAIL,
                f"uname -s が {host['os_name']}、uname -m が {host['machine']}",
            )
        )
    # (2) 2 つのサーバーが起動して応答し、Embedding と検索を終えた
    items.append(
        criterion(
            "2",
            "2 つのローカル推論サーバーが起動して応答し、Embedding と検索を終えた",
            status["result"],
            status["reason"],
        )
    )
    # (3) 測定の間、メモリの逼迫が critical（4）に達しなかった
    name = "測定の間、メモリの逼迫が critical（4）に達しなかった"
    levels = [s["pressure_level"] for s in samples if s["pressure_level"] is not None]
    if status["result"] != PASS:
        items.append(
            criterion("3", name, UNDETERMINED, "(2) が合格ではないため判定できない")
        )
    elif any(level >= PRESSURE_CRITICAL for level in levels):
        reached = [
            s["t"] for s in samples if (s["pressure_level"] or 0) >= PRESSURE_CRITICAL
        ]
        items.append(
            criterion(
                "3",
                name,
                FAIL,
                f"起動から {reached[0]} 秒で critical（{max(levels)}）に達した",
            )
        )
    elif not levels:
        items.append(
            criterion("3", name, UNDETERMINED, "メモリの逼迫を 1 回も測れなかった")
        )
    else:
        items.append(
            criterion("3", name, PASS, f"{len(levels)} 回測り、最大は {max(levels)}")
        )
    # (4) 搭載メモリが ENV-401 の必要なメモリ以上
    name = "搭載メモリが ENV-401 の必要なメモリ以上"
    if REQUIRED_MEMORY_BYTES is None:
        items.append(
            criterion(
                "4",
                name,
                PENDING,
                "必要なメモリの値が未設定。合否は (1)〜(3) で決めた",
            )
        )
    elif host["memory_bytes"] is None:
        reason = host["errors"].get("memory_bytes", "")
        items.append(
            criterion("4", name, UNDETERMINED, f"搭載メモリを取れない（{reason}）")
        )
    else:
        ok = host["memory_bytes"] >= REQUIRED_MEMORY_BYTES
        items.append(
            criterion(
                "4",
                name,
                PASS if ok else FAIL,
                f"搭載 {host['memory_bytes']} バイト、必要 {REQUIRED_MEMORY_BYTES} バイト",
            )
        )
    return items


def overall(items: list) -> str:
    results = [item["result"] for item in items if item["result"] != PENDING]
    if FAIL in results:
        return FAIL
    if UNDETERMINED in results:
        return UNDETERMINED
    return PASS


def memory_summary(samples: list) -> dict:
    values = [s for s in samples if s["memory_bytes"] is not None]
    startup = [s["memory_bytes"] for s in values if s["phase"] == "startup"]
    idle = [s["memory_bytes"] for s in values if s["phase"] == "idle"]
    methods = sorted({s["memory_method"] for s in values})
    return {
        "peak_bytes": max((s["memory_bytes"] for s in values), default=None),
        "peak_during_startup_bytes": max(startup, default=None),
        "idle_bytes": idle[0] if idle else None,
        "idle_definition": "2 つが応答した直後、Embedding を始める前の 1 回の測定",
        "methods": methods,
        "samples": len(samples),
    }


def measure(model_root: Path, environ: dict, settings: Settings, log_dir: Path) -> dict:
    """端末の情報を集め、2 つのサーバーを起動して測り、必ず止める。結果の dict を返す。"""
    commands = Commands(environ, settings)
    result = {
        "schema": "doc-db-check-local-env/1",
        "started_at": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
        "model_root": str(model_root),
        "readiness_check": READINESS_METHOD,
        "startup_timeout_seconds": settings.startup_timeout,
        "required_memory_bytes": REQUIRED_MEMORY_BYTES,
    }
    host = collect_host(commands)
    result["host"] = host
    dirs = model_dirs(model_root)
    result["models"] = dirs
    status = {"result": UNDETERMINED, "reason": ""}
    samples = []
    measurements = {"startup_to_ready_seconds": None}
    servers = []
    sampler = None
    interrupted = False
    router_path = commands.which(ROUTER)
    missing = {role: info for role, info in dirs.items() if info["missing_files"]}
    if missing:
        status["reason"] = (
            "モデルのディレクトリにファイルが無いので、サーバーを起動しなかった（"
            + "; ".join(
                f"{role}: {info['dir']} に {', '.join(info['missing_files'])} が無い"
                for role, info in missing.items()
            )
            + "）。provision_models.py download <DIR> で取得してください"
        )
    elif router_path is None:
        status["reason"] = (
            f"{ROUTER} が見つからない（ローカル推論サーバーが導入されていない）"
        )
    else:
        ports = free_ports(2)
        servers = [
            Server(
                "embedding",
                EMBEDDING_MODEL,
                Path(dirs["embedding"]["dir"]),
                ports[0],
                log_dir,
            ),
            Server(
                "rerank", RERANK_MODEL, Path(dirs["rerank"]["dir"]), ports[1], log_dir
            ),
        ]
        child_env = dict(environ)
        child_env["HF_HUB_OFFLINE"] = (
            "1"  # 取得済みのディレクトリから起動し、Hub を参照しない（PRP-05）
        )
        t0 = time.monotonic()
        try:
            INTERRUPTS.check()  # 端末の情報を集める間に中断されていれば、起動しない
            for server in servers:
                server.start(router_path, child_env)
            sampler = Sampler(commands, [s.process.pid for s in servers], settings, t0)
            sampler.start()
            wait_ready(servers, settings, t0)
            measurements["startup_to_ready_seconds"] = max(
                s.ready_seconds for s in servers
            )
            sampler.phase = "idle"
            sampler.sample_once("idle")
            sampler.phase = "workload"
            measurements.update(run_workload(servers[0], servers[1], settings))
            status = {
                "result": PASS,
                "reason": "2 つが応答し、Embedding と 10 件の検索を終えた",
            }
        except TimeoutError:
            status["reason"] = (
                f"{settings.startup_timeout} 秒以内に 2 つが応答しなかった"
                "（測定を終わらせるための打ち切りで、合否の基準ではない）"
            )
        except WorkloadError as error:
            status = {"result": FAIL, "reason": str(error)}
        except (KeyboardInterrupt, Interrupted):
            interrupted = True
            status["reason"] = "中断された（Ctrl-C など）"
        except Exception as error:  # noqa: BLE001 - 想定外の失敗も、サーバーを止めてから報告する
            status["reason"] = f"想定外の失敗: {error!r}"
        finally:
            cleanup(sampler, servers, settings)
            if sampler is not None:
                samples = sampler.samples
    if INTERRUPTS.pending and not interrupted:
        # 例外を上げる場所に届く前（端末の情報を集める間・後片付けの間）の中断
        # 決まっていた結果と理由は残し、中断されたことを書き足す（終了コードは 130）
        interrupted = True
        note = "中断された（Ctrl-C など）"
        if servers:
            note += "。起動したサーバーは止めた"
        if status["reason"]:
            status = {
                "result": status["result"],
                "reason": f"{status['reason']}。その後、{note}",
            }
        else:
            status = {"result": UNDETERMINED, "reason": note}
    for server in servers:
        if server.ready_seconds is not None:
            measurements[f"{server.role}_ready_seconds"] = server.ready_seconds
    result["servers"] = {
        server.role: {
            "base_url": f"http://{LOOPBACK}:{server.port}",
            "model_dir": str(server.model_dir),
            "command": server.command(router_path),
            "stop": server.stop_result,
            "log_tail": server.log_tail() if status["result"] != PASS else None,
        }
        for server in servers
    }
    measurements["memory"] = memory_summary(samples)
    if sampler is not None:
        measurements["memory"]["notes"] = sampler.probe.notes
        measurements["measurement_errors"] = sorted(set(sampler.errors))[:20]
    measurements["samples"] = samples
    measurements["recorded_only"] = (
        "メモリ・各時間は ENV-401 の値を見直す材料として記録するだけで、合否に使わない（DES-004 §6.9）"
    )
    result["measurements"] = measurements
    items = judge(host, status, samples)
    verdict = overall(items)
    result["criteria"] = items
    result["verdict"] = verdict
    exit_code = {PASS: EXIT_PASS, FAIL: EXIT_FAIL, UNDETERMINED: EXIT_UNDETERMINED}[
        verdict
    ]
    if interrupted:
        exit_code = EXIT_INTERRUPTED
    result["exit_code"] = exit_code
    result["exit_codes"] = EXIT_CODES
    result["finished_at"] = time.strftime("%Y-%m-%dT%H:%M:%S%z")
    return result


def write_result(result: dict, output: Path) -> None:
    output.parent.mkdir(parents=True, exist_ok=True)
    temp = output.with_name(output.name + ".tmp")
    temp.write_text(
        json.dumps(result, ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
    )
    os.replace(temp, output)


def summarize(result: dict, output: Path, out, written: bool = True) -> None:
    print(f"動作環境の確認: {result['verdict']}", file=out)
    for item in result["criteria"]:
        print(
            f"  ({item['id']}) {item['result']}: {item['name']} — {item['reason']}",
            file=out,
        )
    m = result["measurements"]
    memory = m["memory"]
    print("記録するだけの値（合否に使わない）:", file=out)
    print(f"  ピークのメモリ: {_gib(memory['peak_bytes'])}", file=out)
    print(f"  待機中のメモリ: {_gib(memory['idle_bytes'])}", file=out)
    print(f"  起動から応答まで: {_sec(m.get('startup_to_ready_seconds'))}", file=out)
    print(f"  64 チャンクの Embedding: {_sec(m.get('embedding_seconds'))}", file=out)
    print(f"  10 件の検索: {_sec(m.get('search_seconds'))}", file=out)
    for role, server in result["servers"].items():
        stop = server["stop"] or {}
        print(f"  {role} のサーバー: {stop.get('result')}", file=out)
    if written:
        print(f"結果: {output}（終了コード {result['exit_code']}）", file=out)
    else:
        print(
            f"結果のファイルは書けていない: {output}（終了コード {result['exit_code']}）",
            file=out,
        )


def _gib(value) -> str:
    return (
        "測れなかった"
        if value is None
        else f"{value / 1024**3:.2f} GiB（{value} バイト）"
    )


def _sec(value) -> str:
    return "測れなかった" if value is None else f"{value} 秒"


def run(
    model_root: Path, output: Path, environ=None, settings=None, out=None, err=None
) -> int:
    """`run` の本体。environ・settings はテストのための注入口（利用者向けの引数には出さない）。"""
    environ = dict(os.environ if environ is None else environ)
    settings = settings or Settings()
    out = out or sys.stdout
    err = err or sys.stderr
    global INTERRUPTS
    INTERRUPTS = Interrupts()
    # 測る間（サーバーを起動してから止め終えるまでを含む）、中断は印を立てるだけにする
    with (
        INTERRUPTS.installed(),
        tempfile.TemporaryDirectory(prefix="check-local-env-") as log_dir,
    ):
        result = measure(model_root, environ, settings, Path(log_dir))
    try:
        write_result(result, output)
    except OSError as error:
        print(f"失敗: 結果を {output} に書けませんでした: {error}", file=err)
        result["exit_code"] = EXIT_WRITE
        summarize(result, output, out, written=False)
        return EXIT_WRITE
    summarize(result, output, out)
    return result["exit_code"]


def parse_args(argv):
    codes = "、".join(f"{code} = {label}" for code, label in EXIT_CODES.items())
    parser = argparse.ArgumentParser(
        description=(
            "provider local の動作環境を確かめる。端末の情報を集め、Embedding と Rerank の"
            "ローカル推論サーバーを loopback で起動して測り、合否と測定値を JSON に書く。"
            "外部へは何も送らない"
        ),
        epilog=f"終了コード: {codes}",
    )
    sub = parser.add_subparsers(dest="command", required=True)
    runner = sub.add_parser(
        "run",
        help="測定して、結果の JSON を書く",
        epilog=f"終了コード: {codes}",
    )
    runner.add_argument(
        "model_dir",
        type=Path,
        help="provision_models.py download で取得したモデルのディレクトリ",
    )
    runner.add_argument("output", type=Path, help="結果の JSON の出力先")
    return parser.parse_args(argv)


def main(argv=None) -> int:
    args = parse_args(argv)
    # Ctrl-C・SIGTERM・SIGHUP の扱いは run が据え付ける（起動したサーバーを止めてから終える）
    return run(args.model_dir.expanduser(), args.output.expanduser())


if __name__ == "__main__":
    sys.exit(main())
