#!/usr/bin/env python3
"""実物のローカル推論サーバーで、doc-db の登録と検索を確かめる（local-embedding 実装戦略 フェーズ 1 検証ポイント 5）。

TASK-008 の検証用 script。リポジトリには追跡しない（.temp/ の下）。手順は同じディレクトリの PROCEDURE.md。

対応する要件: APP-004 EMB-402（主）・EMB-403・RR-401・PRV-02・PRV-07・EXT-402・PRP-05。

シナリオ:
  A（provider.select: local）: 子プロセスに API キーを渡さずに doc-db を起動し、
     docs/specs/local-embedding/ の Markdown を sync_documents で登録し、query を mode=all と mode=rerank で行う。
     合否: sync と query が成功し、mode=rerank の warnings に Rerank の失敗（"rerank failed" と "rerank dropped_ids"。
     "rerank " で始まる文）が無く、先頭の結果に Rerank の点（0〜1）が付いている。
  B（provider.select: auto、API キーを無効）: ダミーの API キーを渡し、HTTPS_PROXY などを何も待受していない
     loopback の port に向けて、OpenAI の動作テストを外部へ通信せずに不合格にする。
     合否: ログに WARN の「provider を決めました」と reason="probe_failed: ..." の行があり、
     query（mode=all）の warnings[0] が "provider switched to local at startup" で始まる。

本番の ~/.doc-db/ は読まない・書かない。一時の HOME は .temp/verify-local/home-<シナリオ> に作り直す。
docdb_client.py の Client は既定で ~/.doc-db/doc-db.yaml から port を読むので、読み込んだ module の
CONFIG_PATH を一時の HOME の設定に差し替えてから使う。

終了コード: 0 = 両方合格、1 = どれか不合格、2 = 実行できない（バイナリが無い・ローカル推論サーバーに接続できない など）。
API キーの値は表示しない・記録しない（シナリオ B のダミーの値も記録しない）。
Python 3.9+ の標準ライブラリだけで動く。
"""

from __future__ import annotations

import argparse
import importlib.util
import json
import os
import re
import shutil
import signal
import socket
import subprocess
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
HERE = Path(__file__).resolve().parent
CLIENT_PATH = (
    ROOT / ".claude" / "skills" / "query-db-specs" / "scripts" / "docdb_client.py"
)
EXAMPLE_CONFIG = ROOT / "doc-db.yaml.example"
DOCS_DIR = ROOT / "docs" / "specs" / "local-embedding"

KEY = "verify-local"
SERIES = "verify"
# DES-004 §6.3: 動作テストは 1 回 probe_timeout_seconds（既定 10 秒）× 3 回 + 待ち 1 秒・2 秒 = 最長 33 秒。
# auto で OpenAI が不合格の後に local の動作テストが続くと最長 66 秒。それより長く待つ。
DEFAULT_STARTUP_TIMEOUT = 150.0
DUMMY_API_KEY = "sk-doc-db-verify-dummy-invalid"  # 本物のキーではない。記録・表示しない

QUERIES_ALL = [
    "ローカル推論サーバーの接続先を loopback に限る理由",
    "auto のときに provider を決める動作テストの手順",
    "モデルの指紋の許容差はどう決めるか",
]
QUERIES_RERANK = [
    "準備の手順でモデルのファイルのハッシュを照合する方法",
    "Rerank が失敗したときのフォールバック",
    "provider ごとに DB を分ける理由",
]
SWITCH_WARNING_PREFIX = "provider switched to local at startup"
# doc-db の Rerank の失敗の warnings は 2 つの形がある（rust/search.rs）: 要求が失敗した
# "rerank failed, kept merged order: …" と、応答は来たが点の無い・不正な行があった
# "rerank dropped_ids=[…] (…)"（RR-04）。どちらも "rerank " で始まる
RERANK_WARNING_PREFIX = "rerank "
TOP_RECORDED = 5

# 起動中の子プロセス。例外・SIGTERM・SIGHUP のときも必ず止める。
CHILDREN: list[subprocess.Popen] = []


class Unrunnable(Exception):
    """実行できない（終了コード 2）。"""


class Interrupted(BaseException):
    """SIGTERM・SIGHUP を受けた。finally で子プロセスを止めてから終える。"""


def _on_signal(signum, _frame):
    raise Interrupted(f"signal {signum}")


# ---------------------------------------------------------------- 準備


def load_client_module():
    """scripts/eval/run_eval.py の load_client_module と同じやり方で docdb_client を読み込む。"""
    spec = importlib.util.spec_from_file_location("docdb_client", CLIENT_PATH)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def disable_proxies_for_this_process() -> None:
    """この script 自身の HTTP（doc-db とローカル推論サーバーへ。どちらも loopback）が、
    呼び出し元の環境変数のプロキシを通らないようにする（urlopen は既定の opener を使う）。"""
    urllib.request.install_opener(
        urllib.request.build_opener(urllib.request.ProxyHandler({}))
    )


def free_port() -> int:
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def check_inference_server(name: str, base_url: str) -> dict:
    """ローカル推論サーバーの GET /health が HTTP 200 を返すかを確かめる。"""
    url = base_url.rstrip("/") + "/health"
    try:
        with urllib.request.urlopen(url, timeout=5) as resp:
            status = resp.status
    except urllib.error.HTTPError as error:
        status = error.code
    except (urllib.error.URLError, OSError) as error:
        raise Unrunnable(
            f"{name} のローカル推論サーバー（{base_url}）に接続できません: {getattr(error, 'reason', error)}。"
            " PROCEDURE.md の手順でサーバーを起動してください"
        ) from error
    if status != 200:
        raise Unrunnable(
            f"{name} のローカル推論サーバー（{url}）が HTTP {status} を返しました（起動の途中かもしれません）"
        )
    return {"url": url, "status": status}


def ensure_not_user_doc_db(path: Path) -> None:
    """一時の HOME・DB が利用者の ~/.doc-db/ ではないことを確かめる（受け入れ基準）。"""
    user_doc_db = (Path.home() / ".doc-db").resolve()
    resolved = path.resolve()
    if resolved == user_doc_db or user_doc_db in resolved.parents:
        raise Unrunnable(f"一時のパスが利用者の ~/.doc-db/ の下です: {resolved}")
    if resolved == Path.home().resolve():
        raise Unrunnable(f"一時の HOME が利用者の HOME と同じです: {resolved}")


# ---------------------------------------------------------------- 設定


SECTION_RE = re.compile(r"^([A-Za-z_][A-Za-z0-9_]*):\s*(#.*)?$")
KEY_RE = re.compile(r"^  ([A-Za-z_][A-Za-z0-9_]*):")


def render_config(example: str, overrides: dict[str, dict[str, str]]) -> str:
    """同梱の設定サンプルの、節を指定して値を置き換える（PyYAML は使わない）。

    - 節（列 0 の `name:`）の中の、字下げ 2 の `key:` の行だけを置き換える。コメントの行（`  # key:`）は触らない
    - 節に無いキーは、その節の最後の字下げした行の後に足す。節が無ければ末尾に節ごと足す
    - 置き換えた後、各節で同じキーが 2 つ無いことを確かめる
    """
    lines = example.splitlines()
    out: list[str] = []
    pending = {section: dict(values) for section, values in overrides.items()}
    section: str | None = None
    last_indented: int | None = None  # out の中の、現在の節の最後の字下げした行の位置

    def flush(current: str | None) -> None:
        if current is None or not pending.get(current):
            return
        extra = [f"  {key}: {value}" for key, value in pending.pop(current).items()]
        at = (last_indented + 1) if last_indented is not None else len(out)
        out[at:at] = extra

    for line in lines:
        header = SECTION_RE.match(line)
        if header:
            flush(section)
            section = header.group(1)
            out.append(line)
            last_indented = len(out) - 1
            continue
        match = KEY_RE.match(line)
        if section is not None and match and match.group(1) in pending.get(section, {}):
            key = match.group(1)
            line = f"  {key}: {pending[section].pop(key)}"
        out.append(line)
        if section is not None and line.startswith((" ", "\t")) and line.strip():
            last_indented = len(out) - 1
    flush(section)
    for rest_section, values in pending.items():
        if values:
            out.append(f"{rest_section}:")
            out.extend(f"  {key}: {value}" for key, value in values.items())

    # 同じキーが 2 つ無いこと（TASK-007 で直したテストと同じ注意）
    seen: dict[str, set[str]] = {}
    section = None
    for line in out:
        header = SECTION_RE.match(line)
        if header:
            section = header.group(1)
            if section in seen:
                raise ValueError(f"設定の節 {section} が 2 つあります")
            seen[section] = set()
            continue
        match = KEY_RE.match(line)
        if section is not None and match:
            if match.group(1) in seen[section]:
                raise ValueError(f"設定の {section}.{match.group(1)} が 2 つあります")
            seen[section].add(match.group(1))
    return "\n".join(out) + "\n"


def quoted(value: str) -> str:
    return json.dumps(value, ensure_ascii=False)


# ---------------------------------------------------------------- doc-db の起動と停止


def child_env(home: Path, extra: dict[str, str]) -> dict[str, str]:
    """子プロセスの環境。呼び出し元の環境を引き継がない（API キー・プロキシ・NO_PROXY を渡さない）。"""
    env = {"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "HOME": str(home)}
    for name in ("LANG", "LC_ALL", "TMPDIR"):
        if os.environ.get(name):
            env[name] = os.environ[name]
    env.update(extra)
    return env


def stop(proc: subprocess.Popen | None) -> None:
    if proc is None:
        return
    if proc.poll() is None:
        proc.terminate()
        try:
            proc.wait(timeout=15)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=5)
    if proc in CHILDREN:
        CHILDREN.remove(proc)


def tail(path: Path, lines: int = 20) -> list[str]:
    if not path.exists():
        return []
    return path.read_text(encoding="utf-8", errors="replace").splitlines()[-lines:]


def start_doc_db(
    binary: Path, home: Path, port: int, env: dict, module, startup_timeout: float
):
    stderr_path = home / "server.stderr.log"
    stderr = open(stderr_path, "ab")
    started = time.monotonic()
    proc = subprocess.Popen(
        [str(binary)], env=env, stdout=stderr, stderr=subprocess.STDOUT, cwd=str(home)
    )
    stderr.close()
    CHILDREN.append(proc)
    client = module.Client(10)
    client.url = f"http://127.0.0.1:{port}/mcp"
    last_error = ""
    while time.monotonic() - started < startup_timeout:
        if proc.poll() is not None:
            return (
                proc,
                None,
                time.monotonic() - started,
                (f"doc-db が起動の途中で終了しました（終了コード {proc.returncode}）"),
            )
        try:
            client.initialize()
            client.timeout = 600
            return proc, client, time.monotonic() - started, None
        except Exception as error:  # noqa: BLE001 — 待受の前は接続を拒まれる。待ち続ける
            last_error = str(error)
            time.sleep(0.5)
    return (
        proc,
        None,
        time.monotonic() - started,
        (
            f"doc-db が {startup_timeout:.0f} 秒以内に待受を始めませんでした（最後の誤り: {last_error[:200]}）"
        ),
    )


# ---------------------------------------------------------------- 記録


def summarize_hits(response: dict) -> list[dict]:
    hits = response.get("results") or []
    return [
        {
            "path": hit.get("path"),
            "heading_path": hit.get("heading_path"),
            "score": hit.get("score"),
            "origin_signals": hit.get("origin_signals", []),
            "rerank": (hit.get("score_breakdown") or {}).get("rerank"),
        }
        for hit in hits[:TOP_RECORDED]
    ]


def run_query(client, mode: str, text: str) -> dict:
    record: dict = {"mode": mode, "query": text}
    try:
        response = client.call(
            "query",
            {"key": KEY, "series": SERIES, "query": text, "mode": mode, "top_n": 10},
        )
    except Exception as error:  # noqa: BLE001 — 失敗の内容をそのまま記録する
        record.update({"ok": False, "error": str(error)})
        return record
    record.update(
        {
            "ok": True,
            "provider": response.get("provider"),
            "count": len(response.get("results") or []),
            "top": summarize_hits(response),
            "warnings": response.get("warnings", []),
            "stage_stats": response.get("stage_stats"),
        }
    )
    return record


def run_sync(module, client, documents: list[dict]) -> dict:
    try:
        status = module.sync_and_wait(client, KEY, SERIES, documents, 900)
    except Exception as error:  # noqa: BLE001
        return {"ok": False, "error": str(error)}
    errors = status.get("errors") or []
    document_errors = status.get("document_errors") or []
    ok = (
        status.get("status") == "done"
        and int(status.get("failed", 0) or 0) == 0
        and not errors
        and not document_errors
    )
    return {
        "ok": ok,
        "status": status.get("status"),
        "total": status.get("total"),
        "processed": status.get("processed"),
        "skipped": status.get("skipped"),
        "failed": status.get("failed"),
        "errors": errors,
        "document_errors": document_errors,
    }


def documents_to_sync() -> list[dict]:
    files = sorted(
        path
        for path in DOCS_DIR.rglob("*.md")
        if "tasks" not in path.relative_to(DOCS_DIR).parts
    )
    if not files:
        raise Unrunnable(f"登録する Markdown がありません: {DOCS_DIR}")
    return [
        {"path": str(path.relative_to(ROOT)), "local_path": str(path)} for path in files
    ]


# ---------------------------------------------------------------- シナリオ


def prepare_home(
    work_dir: Path, scenario: str, args, select: str, binary: Path
) -> dict:
    home = work_dir / f"home-{scenario}"
    if home.exists():
        shutil.rmtree(home)
    (home / ".doc-db").mkdir(parents=True)
    ensure_not_user_doc_db(home)
    port = free_port()
    paths = {
        "home": home,
        "config": home / ".doc-db" / "doc-db.yaml",
        "server_db": home / "data" / "docdb.sqlite",
        "local_db": home / "data" / "docdb.local.sqlite",
        "log": home / "doc-db.log",
    }
    for key in ("server_db", "local_db", "log"):
        ensure_not_user_doc_db(paths[key])
    # doc-db は DB の親ディレクトリを作らない（無いと SQLite が開けずに起動を中止する）。
    paths["server_db"].parent.mkdir(parents=True, exist_ok=True)
    text = render_config(
        EXAMPLE_CONFIG.read_text(encoding="utf-8"),
        {
            "server": {"port": str(port), "db_path": quoted(str(paths["server_db"]))},
            "provider": {"select": select},
            "local": {
                "base_url": quoted(args.embed_url),
                "rerank_base_url": quoted(args.rerank_url),
                "db_path": quoted(str(paths["local_db"])),
            },
            "log": {"path": quoted(str(paths["log"])), "level": quoted("info")},
        },
    )
    paths["config"].write_text(text, encoding="utf-8")
    # --show-config は設定を読むだけで、動作テストも接続もしない（INS-402）。設定が読めることを先に確かめる。
    shown = subprocess.run(
        [str(binary), "--show-config"],
        env=child_env(home, {}),
        capture_output=True,
        text=True,
        timeout=30,
    )
    if shown.returncode != 0:
        raise Unrunnable(
            f"シナリオ {scenario} の設定を doc-db が読めません: {shown.stderr.strip() or shown.stdout.strip()}"
        )
    return {"port": port, "paths": paths, "show_config": shown.stdout.splitlines()}


def scenario_a(args, binary: Path, module, work_dir: Path) -> dict:
    prepared = prepare_home(work_dir, "A", args, "local", binary)
    paths = prepared["paths"]
    result: dict = {
        "scenario": "A",
        "title": "provider.select: local（API キーを渡さない）",
        "provider_select": "local",
        "api_key_passed_to_child": False,
        "home": str(paths["home"]),
        "config_path": str(paths["config"]),
        "server_db_path": str(paths["server_db"]),
        "local_db_path": str(paths["local_db"]),
        "log_path": str(paths["log"]),
        "show_config": prepared["show_config"],
        "failures": [],
    }
    module.CONFIG_PATH = paths["config"]
    env = child_env(
        paths["home"], {}
    )  # OPENAI_API_DOCDB_KEY・OPENAI_API_KEY を渡さない
    proc = None
    try:
        proc, client, elapsed, error = start_doc_db(
            binary, paths["home"], prepared["port"], env, module, args.startup_timeout
        )
        result["startup_seconds"] = round(elapsed, 1)
        if error:
            result["failures"].append(error)
            return result
        result["sync"] = run_sync(module, client, documents_to_sync())
        if not result["sync"]["ok"]:
            result["failures"].append("sync_documents が成功しませんでした")
        queries = [run_query(client, "all", text) for text in QUERIES_ALL]
        queries += [run_query(client, "rerank", text) for text in QUERIES_RERANK]
        result["queries"] = queries
        for record in queries:
            label = f"query（mode={record['mode']}・{record['query']}）"
            if not record["ok"]:
                result["failures"].append(f"{label} が失敗しました: {record['error']}")
                continue
            if record.get("provider") != "local":
                result["failures"].append(
                    f"{label} の provider が local ではありません: {record.get('provider')}"
                )
            if record["count"] == 0:
                result["failures"].append(f"{label} の結果が 0 件です")
            if record["mode"] == "rerank":
                bad = [
                    w for w in record["warnings"] if w.startswith(RERANK_WARNING_PREFIX)
                ]
                if bad:
                    result["failures"].append(
                        f"{label} の warnings に Rerank の失敗があります: {bad}"
                    )
                # 点を得た候補は先頭に並ぶ（rust/search.rs）。先頭に 0〜1 の点が付いていなければ、Rerank は効いていない
                first = (record.get("top") or [{}])[0].get("rerank")
                if not isinstance(first, (int, float)) or not 0.0 < first <= 1.0:
                    result["failures"].append(
                        f"{label} の先頭の結果に Rerank の点（0〜1）が付いていません: {first!r}"
                    )
    finally:
        stop(proc)
        result["log_tail"] = tail(paths["log"])
        result["stderr_tail"] = tail(paths["home"] / "server.stderr.log")
    return result


def scenario_b(args, binary: Path, module, work_dir: Path) -> dict:
    prepared = prepare_home(work_dir, "B", args, "auto", binary)
    paths = prepared["paths"]
    dead_proxy = (
        f"http://127.0.0.1:{free_port()}"  # 何も待受していない loopback の port
    )
    result: dict = {
        "scenario": "B",
        "title": "provider.select: auto（API キーを無効にする）",
        "provider_select": "auto",
        "api_key_passed_to_child": "ダミーの値（値は記録しない）",
        "openai_blocked_by": f"HTTPS_PROXY・https_proxy・HTTP_PROXY・http_proxy・ALL_PROXY・all_proxy = {dead_proxy}（何も待受していない）。NO_PROXY・no_proxy は渡さない",
        "home": str(paths["home"]),
        "config_path": str(paths["config"]),
        "server_db_path": str(paths["server_db"]),
        "local_db_path": str(paths["local_db"]),
        "log_path": str(paths["log"]),
        "show_config": prepared["show_config"],
        "failures": [],
    }
    module.CONFIG_PATH = paths["config"]
    proxy_env = {
        name: dead_proxy
        for name in (
            "HTTPS_PROXY",
            "https_proxy",
            "HTTP_PROXY",
            "http_proxy",
            "ALL_PROXY",
            "all_proxy",
        )
    }
    env = child_env(paths["home"], {"OPENAI_API_DOCDB_KEY": DUMMY_API_KEY, **proxy_env})
    proc = None
    try:
        proc, client, elapsed, error = start_doc_db(
            binary, paths["home"], prepared["port"], env, module, args.startup_timeout
        )
        result["startup_seconds"] = round(elapsed, 1)
        if error:
            result["failures"].append(error)
            return result
        # 切り替えの警告には KEY の最終の同期の時刻が入る。登録してから検索する（KEY が無いと検索できない）。
        result["sync"] = run_sync(module, client, documents_to_sync()[:2])
        if not result["sync"]["ok"]:
            result["failures"].append("sync_documents が成功しませんでした")
        record = run_query(client, "all", QUERIES_ALL[0])
        result["query"] = record
        if not record["ok"]:
            result["failures"].append(
                f"query（mode=all）が失敗しました: {record['error']}"
            )
        else:
            first = record["warnings"][0] if record["warnings"] else None
            result["warnings_0"] = first
            if not (first or "").startswith(SWITCH_WARNING_PREFIX):
                result["failures"].append(
                    f"query の warnings[0] が切り替えの警告ではありません: {first!r}"
                )
            if record.get("provider") != "local":
                result["failures"].append(
                    f"query の provider が local ではありません: {record.get('provider')}"
                )
    finally:
        stop(proc)
        log_lines = tail(paths["log"], 10_000)
        switch_lines = [
            line
            for line in log_lines
            if " WARN " in f" {line} "
            and "provider を決めました" in line
            and re.search(r'reason="?probe_failed: ', line)
        ]
        result["log_switch_lines"] = switch_lines
        result["log_probe_warn_lines"] = [
            line
            for line in log_lines
            if " WARN " in f" {line} " and "OpenAI の動作テスト" in line
        ]
        if not switch_lines:
            result["failures"].append(
                'ログに WARN の「provider を決めました」と reason="probe_failed: ..." の行がありません'
            )
        result["log_tail"] = log_lines[-20:]
        result["stderr_tail"] = tail(paths["home"] / "server.stderr.log")
    return result


# ---------------------------------------------------------------- main


def main() -> int:
    parser = argparse.ArgumentParser(
        description="実物のローカル推論サーバーで doc-db の登録と検索を確かめる（TASK-008）"
    )
    parser.add_argument(
        "--binary",
        default=str(ROOT / "target" / "debug" / "doc-db"),
        help="確かめる doc-db のバイナリ（既定: target/debug/doc-db。cargo build --locked で作る）",
    )
    parser.add_argument(
        "--embed-url",
        default="http://127.0.0.1:8080",
        help="Embedding のローカル推論サーバー",
    )
    parser.add_argument(
        "--rerank-url",
        default="http://127.0.0.1:8081",
        help="Rerank のローカル推論サーバー",
    )
    parser.add_argument(
        "--out",
        default=str(HERE / "result.json"),
        help="結果の JSON（既定: .temp/verify-local/result.json）",
    )
    parser.add_argument(
        "--work-dir",
        default=str(HERE),
        help="一時の HOME（home-A・home-B）を作るディレクトリ（既定: .temp/verify-local）",
    )
    parser.add_argument(
        "--startup-timeout",
        type=float,
        default=DEFAULT_STARTUP_TIMEOUT,
        help=f"doc-db の待受を待つ秒数（既定 {DEFAULT_STARTUP_TIMEOUT:.0f}。動作テストの最長 66 秒より長く）",
    )
    parser.add_argument(
        "--scenario",
        choices=["A", "B", "all"],
        default="all",
        help="実行するシナリオ（既定: all）",
    )
    args = parser.parse_args()

    signal.signal(signal.SIGTERM, _on_signal)
    signal.signal(signal.SIGHUP, _on_signal)
    disable_proxies_for_this_process()

    out = Path(args.out).resolve()
    report: dict = {
        "task": "TASK-008",
        "started_at": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
        "binary": None,
        "embed_url": args.embed_url,
        "rerank_url": args.rerank_url,
        "scenarios": [],
    }
    code = 0
    try:
        binary = Path(args.binary).resolve()
        if not binary.exists():
            raise Unrunnable(
                f"doc-db のバイナリがありません: {binary}。先に `cargo build --locked` を実行してください"
            )
        report["binary"] = str(binary)
        version = subprocess.run(
            [str(binary), "--version"],
            capture_output=True,
            text=True,
            timeout=30,
            env={"PATH": "/usr/bin:/bin"},
        )
        report["doc_db_version"] = version.stdout.strip()
        work_dir = Path(args.work_dir).resolve()
        ensure_not_user_doc_db(work_dir)
        report["inference_servers"] = [
            check_inference_server("Embedding", args.embed_url),
            check_inference_server("Rerank", args.rerank_url),
        ]
        module = load_client_module()
        runners = {"A": scenario_a, "B": scenario_b}
        names = ["A", "B"] if args.scenario == "all" else [args.scenario]
        for name in names:
            print(f"== シナリオ {name} を実行します …", file=sys.stderr)
            scenario = runners[name](args, binary, module, work_dir)
            scenario["passed"] = not scenario["failures"]
            report["scenarios"].append(scenario)
        report["home_and_db_are_not_user_doc_db"] = True
        code = 0 if all(s["passed"] for s in report["scenarios"]) else 1
    except Unrunnable as error:
        report["unrunnable"] = str(error)
        code = 2
    except (Interrupted, KeyboardInterrupt) as error:
        report["interrupted"] = str(error) or "KeyboardInterrupt"
        code = 2
    finally:
        for proc in list(CHILDREN):
            stop(proc)
    report["exit_code"] = code
    report["finished_at"] = time.strftime("%Y-%m-%dT%H:%M:%S%z")
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(
        json.dumps(report, ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
    )

    print(f"結果: {out}")
    if "unrunnable" in report:
        print(f"実行できません: {report['unrunnable']}")
    if "interrupted" in report:
        print(f"中断されました: {report['interrupted']}")
    for scenario in report["scenarios"]:
        verdict = "合格" if scenario["passed"] else "不合格"
        print(f"- シナリオ {scenario['scenario']}（{scenario['title']}）: {verdict}")
        print(f"    HOME: {scenario['home']}")
        print(f"    DB: {scenario['server_db_path']} / {scenario['local_db_path']}")
        if "startup_seconds" in scenario:
            print(f"    起動から待受まで: {scenario['startup_seconds']} 秒")
        sync = scenario.get("sync")
        if sync:
            print(
                f"    sync: status={sync.get('status')} processed={sync.get('processed')} "
                f"skipped={sync.get('skipped')} failed={sync.get('failed')} "
                f"document_errors={len(sync.get('document_errors') or [])}"
            )
        for record in scenario.get("queries", []) + (
            [scenario["query"]] if "query" in scenario else []
        ):
            if record["ok"]:
                print(
                    f"    query mode={record['mode']} 件数={record['count']} provider={record.get('provider')} "
                    f"warnings={record['warnings']}"
                )
            else:
                print(f"    query mode={record['mode']} 失敗: {record['error']}")
        for line in scenario.get("log_switch_lines", []):
            print(f"    log: {line}")
        for failure in scenario["failures"]:
            print(f"    NG: {failure}")
    print(f"終了コード: {code}")
    return code


if __name__ == "__main__":
    sys.exit(main())
