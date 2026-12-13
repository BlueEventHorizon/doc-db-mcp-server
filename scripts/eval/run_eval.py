#!/usr/bin/env python3
"""検索品質の評価（APP-001 QLT-02 / QLT-03）。

このリポジトリ自身の Markdown 文書をコーパスにして、日本語の長文・短い語・特殊な語を含む文章・英語の
質問（scripts/eval/queries.json）で、引き当てるべき文書が候補に含まれるか（文書再現率）を測る。
コーパスは、固定したコミット（CORPUS_COMMIT）の文書を git から一時ディレクトリへ取り出したもので、作業ツリーの
文書は読まない（いつ測っても同じ文書が相手になり、基準値と比べられる）。リポジトリの完全な履歴が要る。

使い方:
    make build && make eval                       # provider openai（既定）
    make build && make eval EVAL_PROVIDER=local   # provider local
    python3 scripts/eval/run_eval.py --binary ./doc-db [--provider openai|local] [--min-recall 0.95] [--max-avg-chunks 40]

準備と注意（provider は --provider で 1 つ指定する。省略時は openai。APP-004 QLT-403・DES-004 M-20）:
- openai: OpenAI API キーを、環境変数 OPENAI_API_DOCDB_KEY（なければ OPENAI_API_KEY）で渡す。キーは表示しない。
  コーパス（このリポジトリの公開文書）を一時ディレクトリの DB に登録するため、OpenAI の Embedding API を
  呼ぶ（費用はごく小さい）。
- local: API キーは要らない。子の doc-db へも渡さない（SEC-403）。導入済みの TEI と取得済みの
  モデル（既定 ~/.doc-db/models、または --models-dir）を使い、一時の doc-db が TEI を起動する。
- どちらも、一時ディレクトリの HOME・DB・設定（provider.select を --provider の値にする。M-21）を使い、
  利用者の設定や DB は使わない。ローカルモデルは読み取り専用で参照する。
- Python 3.9+ の標準ライブラリだけで動く（外部パッケージは使わない）。

終了コード: 0=合格、1=基準を下回った、2=評価を実行できなかった（その provider が使えない・コーパスが欠ける等）。
"""

from __future__ import annotations

import argparse
import glob
import importlib.util
import io
import json
import os
import re
import shutil
import socket
import subprocess
import sys
import tarfile
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
EVAL_DIR = Path(__file__).resolve().parent
CLIENT_PATH = (
    ROOT / ".claude" / "skills" / "query-doc-db" / "scripts" / "docdb_client.py"
)

# コーパス: このリポジトリの公開 Markdown を、固定したコミットから取り出したもの（作業ツリーの文書は読まない）。
# 作業ツリーの文書は変更とともに増減するので、それを相手に測ると、実装の変化とコーパスの変化を区別できず、
# 基準値（BASELINE.md・APP-004 QLT-401）と比べられない。評価セット（queries.json）を変えるときだけ、この値を
# 更新し、基準値を測り直す。1b20e33 は APP-004 QLT-401 の local の値を測ったコミット（29 文書）。
CORPUS_COMMIT = "1b20e333ed18c9ea9aeaf607bf77d99faeb0189a"
# 履歴だけの CHANGELOG と、重複する旧 SKILL（mcp版）、作業用ディレクトリは含めない。
CORPUS_GLOBS = [
    "README.md",
    "CLAUDE.md",
    "COMPETITORS.md",
    "docs/**/*.md",
    ".claude/skills/**/*.md",
]
CORPUS_EXCLUDE_PARTS = (
    "/mcp版/",
    "/.temp/",
    "/worktrees/",
    "/target/",
    "/node_modules/",
)
KEY = "eval"
SERIES = "main"
CONFIGS = [
    ("emb", "emb", False),
    ("lex", "lex", False),
    ("all", "all", False),
    ("all+literals", "all", True),
]
PROVIDERS = ("openai", "local")
# provider openai の API キーの環境変数（APP-004 PRE-401。前を優先する）
API_KEY_VARS = ("OPENAI_API_DOCDB_KEY", "OPENAI_API_KEY")

# 起動を待つ時間（DES-004 §6.3・§4.1）。doc-db は、provider を決め（動作テスト）、DB を開いてモデルの識別子を
# 照合した後に待ち受けを始める（M-16）。--provider で provider を明示するので、動作テストは 1 つの provider
# だけで、最長は 1 回の制限時間 t（provider.probe_timeout_seconds。既定 10）× 3 回と、間の待ち 1 秒・2 秒の
# 3t+3 秒（既定で 33 秒）。これに、DB を開く・モデルの識別子を照合する・待ち受けを始めるための余裕
# STARTUP_MARGIN_SECONDS を足す（既定で 63 秒）。
DEFAULT_PROBE_TIMEOUT_SECONDS = 10
PROBE_ATTEMPTS = 3
PROBE_RETRY_WAITS_SECONDS = (1, 2)
STARTUP_MARGIN_SECONDS = 30
STARTUP_POLL_SECONDS = 0.2

SECTION_RE = re.compile(r"^([A-Za-z_]\w*):\s*(#.*)?$")


def load_client_module():
    spec = importlib.util.spec_from_file_location("docdb_client", CLIENT_PATH)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def extract_corpus(dest: Path, commit: str | None = None) -> Path:
    """このリポジトリの git から commit（省略時は CORPUS_COMMIT）の木を dest に取り出し、dest を返す（失敗は RuntimeError）。"""
    commit = commit or CORPUS_COMMIT
    result = subprocess.run(
        ["git", "-C", str(ROOT), "archive", "--format=tar", commit],
        capture_output=True,
    )
    if result.returncode != 0:
        detail = result.stderr.decode("utf-8", errors="replace").strip()
        raise RuntimeError(
            f"コーパスのコミット {commit} を git から取り出せません（{detail}）。"
            "このリポジトリの完全な履歴（shallow clone でない）が要ります"
        )
    dest.mkdir(parents=True, exist_ok=True)
    with tarfile.open(fileobj=io.BytesIO(result.stdout)) as archive:
        try:
            archive.extractall(dest, filter="data")
        except TypeError:  # filter を持たない古い Python 3.9（自分のリポジトリの archive なので中身は信頼できる）
            archive.extractall(dest)
    return dest


def corpus(root: Path) -> list[str]:
    """root（固定したコミットを取り出したディレクトリ）の下のコーパスの文書の相対パスを返す。"""
    found: set[str] = set()
    for pattern in CORPUS_GLOBS:
        for path in glob.glob(str(root / pattern), recursive=True):
            rel = "/" + os.path.relpath(path, root).replace(os.sep, "/")
            if any(part in rel + "/" for part in CORPUS_EXCLUDE_PARTS):
                continue
            if rel.endswith(("/CHANGELOG.md", "/test_traceability.md")):
                continue
            found.add(rel.lstrip("/"))
    return sorted(found)


def free_port() -> int:
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def config_overrides(home: Path, port: int, provider: str) -> dict:
    """一時の設定で置き換える値（節 → {キー: 値の文字列}）。DES-004 M-21。

    DB は provider ごとに別のファイルにする（M-19。server.db_path と local.db_path が同じパスなら、
    doc-db は起動を中止する）。値はどちらも一時の HOME の下に置き、利用者の ~/.doc-db に触れない。
    """
    return {
        "server": {
            "port": str(port),
            "db_path": json.dumps(f"{home}/docdb.sqlite"),
        },
        "provider": {"select": provider},
        "local": {"db_path": json.dumps(f"{home}/docdb.local.sqlite")},
        "log": {"path": json.dumps(f"{home}/doc-db.log")},
    }


def render_config(text: str, overrides: dict) -> str:
    """設定のサンプルの本文の、指定した節の直下のキーの値を置き換える（PyYAML は使わず、行単位）。

    - 置き換えるのは、その節の直下（節の最初の項目と同じ字下げ）の、コメントでない行だけ。別の節の同じ名前の
      キー（server.db_path と local.db_path など）や、コメントアウトした行は書き換えない
    - 節の中にキーが無ければ、節の最後の項目の後に足す。節が無ければ、末尾に節ごと足す（同じキーを 2 つにしない）
    """
    lines = text.splitlines()
    out: list[str] = []
    done: dict[str, set] = {section: set() for section in overrides}
    section = None
    indent = None
    last_item = None  # 現在の節の、最後の項目の out の位置

    def close_section():
        if section not in overrides:
            return
        missing = [k for k in overrides[section] if k not in done[section]]
        position = (last_item if last_item is not None else len(out) - 1) + 1
        pad = indent or "  "
        for offset, key in enumerate(missing):
            out.insert(position + offset, f"{pad}{key}: {overrides[section][key]}")
            done[section].add(key)

    for line in lines:
        match = SECTION_RE.match(line)
        if match:
            close_section()
            section, indent, last_item = match.group(1), None, None
            out.append(line)
            if section in overrides:
                last_item = len(out) - 1
            continue
        stripped = line.strip()
        if section is not None and stripped and not stripped.startswith("#"):
            item = re.match(r"^(\s+)([A-Za-z_]\w*):", line)
            if item:
                if indent is None:
                    indent = item.group(1)
                if item.group(1) == indent and section in overrides:
                    key = item.group(2)
                    if key in overrides[section] and key not in done[section]:
                        line = f"{indent}{key}: {overrides[section][key]}"
                        done[section].add(key)
            out.append(line)
            if section in overrides:
                last_item = len(out) - 1
            continue
        out.append(line)
    close_section()
    for name, values in overrides.items():
        missing = [k for k in values if k not in done[name]]
        if missing:
            out.append(f"{name}:")
            out += [f"  {key}: {values[key]}" for key in missing]
    return "\n".join(out) + "\n"


def section_value(text: str, section: str, key: str) -> str | None:
    """設定の本文から、節の直下のキーの値（引用符と行末のコメントを除く）を返す。無ければ None。"""
    current = None
    for line in text.splitlines():
        match = SECTION_RE.match(line)
        if match:
            current = match.group(1)
            continue
        if current != section or line.strip().startswith("#"):
            continue
        item = re.match(rf"^\s+{re.escape(key)}:(.*)$", line)
        if item:
            raw = item.group(1).strip()
            if raw[:1] in ('"', "'"):
                end = raw.find(raw[0], 1)
                return raw[1:end] if end > 0 else raw[1:]
            return re.split(r"\s+#", raw, maxsplit=1)[0].strip()
    return None


def write_config(home: Path, port: int, provider: str = "openai") -> Path:
    """同梱の設定サンプルから、一時ディレクトリ用の設定を作り、そのパスを返す（DES-004 M-21）。"""
    text = (ROOT / "doc-db.yaml.example").read_text(encoding="utf-8")
    config_dir = home / ".doc-db"
    config_dir.mkdir(parents=True, exist_ok=True)
    path = config_dir / "doc-db.yaml"
    path.write_text(
        render_config(text, config_overrides(home, port, provider)), encoding="utf-8"
    )
    return path


def probe_timeout_seconds(config_text: str) -> float:
    """設定の provider.probe_timeout_seconds（無ければ既定の 10 秒）。"""
    value = section_value(config_text, "provider", "probe_timeout_seconds")
    return float(value) if value else float(DEFAULT_PROBE_TIMEOUT_SECONDS)


def startup_wait_seconds(probe_timeout: float) -> float:
    """起動を待つ時間（秒）。動作テストの最長（3t+3 秒）に余裕を足す（上の定数の説明を参照）。"""
    longest_probe = PROBE_ATTEMPTS * probe_timeout + sum(PROBE_RETRY_WAITS_SECONDS)
    return longest_probe + STARTUP_MARGIN_SECONDS


def api_key_for(provider: str, environ) -> str | None:
    """provider が求める API キーを返す。local は求めないので常に None（SEC-403）。"""
    if provider != "openai":
        return None
    for name in API_KEY_VARS:
        if environ.get(name):
            return environ[name]
    return None


def child_env(home: Path, key: str | None) -> dict:
    """子の doc-db の環境を、許可した変数だけで新しく組み立てる（親の環境から引き継ぐのは PATH だけ）。

    親の環境を写さないので、親にある API キーや他の秘密の変数は子に入らない。API キーは key を渡したとき
    （provider openai）だけ入れる（SEC-403。local は API キーを使わない）。親の環境を写す作りに変えると、
    この保証は無くなる。
    """
    env = {"PATH": os.environ.get("PATH", ""), "HOME": str(home)}
    if key:
        env["OPENAI_API_DOCDB_KEY"] = key
    return env


def start_server(
    binary: Path, home: Path, env: dict, port: int, module, wait_seconds: float
):
    with (home / "server.log").open("ab") as log:
        proc = subprocess.Popen(
            [str(binary)],
            env=env,
            stdout=subprocess.DEVNULL,
            stderr=log,
        )
    client = module.Client(300)
    client.url = f"http://127.0.0.1:{port}/mcp"
    deadline = time.monotonic() + wait_seconds
    while True:
        if proc.poll() is not None:
            raise RuntimeError(
                f"サーバーが起動直後に終了しました（終了コード {proc.returncode}。その provider が使えない可能性があります）。"
                f"ログ: {home / 'server.log'}"
            )
        try:
            client.initialize()
            return proc, client
        except Exception:
            if time.monotonic() >= deadline:
                break
            time.sleep(STARTUP_POLL_SECONDS)
    proc.terminate()
    try:
        proc.wait(timeout=10)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait()
    raise RuntimeError(
        f"サーバーに接続できませんでした（{wait_seconds:.0f} 秒待ちました）"
    )


def register_corpus(client, files: list[str], root: Path) -> None:
    documents = [{"path": rel, "local_path": str(root / rel)} for rel in files]
    job = client.call(
        "sync_documents", {"key": KEY, "series": SERIES, "documents": documents}
    )
    job_id = job["job_id"]
    deadline = time.time() + 900
    while time.time() < deadline:
        status = client.call("get_sync_status", {"job_id": job_id})
        if status.get("status") in ("done", "failed"):
            problems = (status.get("errors") or []) + (
                status.get("document_errors") or []
            )
            if status.get("status") == "failed" or problems:
                raise RuntimeError(
                    f"コーパスの登録に失敗しました: status={status.get('status')} {json.dumps(problems, ensure_ascii=False)[:500]}"
                )
            return
        time.sleep(2)
    raise RuntimeError("コーパスの登録がタイムアウトしました")


def queries_problems(kinds, queries) -> list[str]:
    """質問のファイルの形の誤りを返す（無ければ空）。

    評価の途中や基準の判定で未捕捉の例外（Python の終了コード 1 = 基準を下回った、と区別できない）に
    ならないよう、doc-db を起動する前に確かめる（DES-004 M-20）。
    """
    if not isinstance(kinds, dict) or not kinds:
        return ["kinds が空でない object ではありません"]
    if not isinstance(queries, list) or not queries:
        return ["queries が空でない配列ではありません"]
    problems = []
    for index, item in enumerate(queries):
        where = f"queries[{index}]"
        if not isinstance(item, dict):
            problems.append(f"{where} が object ではありません")
            continue
        where = f"queries[{index}]（id {item.get('id')!r}）"
        for field in ("id", "query"):
            if not isinstance(item.get(field), str) or not item.get(field):
                problems.append(f"{where} の {field} が空でない文字列ではありません")
        if item.get("kind") not in kinds:
            problems.append(
                f"{where} の kind {item.get('kind')!r} が kinds にありません"
            )
        truth = item.get("truth")
        if (
            not isinstance(truth, list)
            or not truth
            or not all(isinstance(p, str) for p in truth)
        ):
            problems.append(f"{where} の truth が空でない文字列の配列ではありません")
        literals = item.get("literals")
        if literals is not None and (
            not isinstance(literals, list)
            or not all(isinstance(p, str) for p in literals)
        ):
            problems.append(f"{where} の literals が文字列の配列ではありません")
    used = {item.get("kind") for item in queries if isinstance(item, dict)}
    for kind in kinds:
        if kind not in used:
            problems.append(f"kinds の {kind!r} に質問がありません")
    return problems


def run_queries(client, queries: list[dict], top_n: int) -> list[dict]:
    rows = []
    for item in queries:
        truth = set(item["truth"])
        for name, mode, use_literals in CONFIGS:
            if use_literals and not item.get("literals"):
                continue
            args = {
                "key": KEY,
                "series": SERIES,
                "query": item["query"],
                "mode": mode,
                "top_n": top_n,
            }
            if use_literals:
                args["literals"] = item["literals"]
            response = client.call("query", args)
            hits = response.get("results", [])
            docs = [hit["path"] for hit in hits]
            found = truth & set(docs)
            rows.append(
                {
                    "id": item["id"],
                    "kind": item["kind"],
                    "config": name,
                    "chunks": len(hits),
                    "docs": len(set(docs)),
                    "recall": len(found) / len(truth),
                    "precision": len(found) / len(set(docs)) if docs else 0.0,
                    "all_found": found == truth,
                    "missing": sorted(truth - found),
                    "kb": len(json.dumps(response, ensure_ascii=False).encode("utf-8"))
                    / 1024,
                    "warnings": response.get("warnings", []),
                }
            )
    return rows


def report(
    rows: list[dict],
    kinds: dict[str, str],
    title: str,
    meta: list[str],
    corpus_size: int,
) -> str:
    out = (
        [f"# {title}", ""]
        + meta
        + [
            "",
            "| 質問の種類 | 設定 | 質問数 | 文書再現率（平均） | 正解を全件取得した質問 | 適合率（平均） | 返却チャンク数（平均） | 返却文書数（平均） | コーパスに占める割合 | 応答（KB、平均） |",
            "|---|---|---|---|---|---|---|---|---|---|",
        ]
    )
    for kind, label in kinds.items():
        for name, _, _ in CONFIGS:
            sel = [r for r in rows if r["kind"] == kind and r["config"] == name]
            if not sel:
                continue
            n = len(sel)
            out.append(
                f"| {label} | {name} | {n} | {sum(r['recall'] for r in sel) / n:.2f} | {sum(r['all_found'] for r in sel)}/{n} "
                f"| {sum(r['precision'] for r in sel) / n:.2f} | {sum(r['chunks'] for r in sel) / n:.1f} | {sum(r['docs'] for r in sel) / n:.1f} "
                f"| {sum(r['docs'] for r in sel) / n / corpus_size:.0%} | {sum(r['kb'] for r in sel) / n:.1f} |"
            )
    allsel = [r for r in rows if r["config"] == "all"]
    if allsel:
        out += [
            "",
            f"`all` 全体: 質問 {len(allsel)} 件、文書再現率 {sum(r['recall'] for r in allsel) / len(allsel):.2f}、"
            f"返却チャンク数（平均）{sum(r['chunks'] for r in allsel) / len(allsel):.1f}、応答（KB、平均）{sum(r['kb'] for r in allsel) / len(allsel):.1f}",
        ]
    misses = [
        r for r in rows if r["config"] in ("all", "all+literals") and not r["all_found"]
    ]
    out += [
        "",
        "## 取りこぼした質問（`all` / `all+literals` で、正解が 1 件でも欠けたもの）",
        "",
    ]
    out += [
        f"- {r['id']} [{r['config']}] 欠けた正解: {', '.join(r['missing'])}"
        for r in misses
    ] or ["- なし"]
    return "\n".join(out) + "\n"


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="doc-db の検索品質を評価する（APP-001 QLT-02/03）"
    )
    parser.add_argument(
        "--binary",
        default=str(ROOT / "doc-db"),
        help="評価する doc-db のバイナリ（既定: ./doc-db。make build で作る）",
    )
    parser.add_argument(
        "--provider",
        choices=PROVIDERS,
        default="openai",
        help="評価する provider（既定 openai）。一時の設定の provider.select に書く（APP-004 QLT-403）",
    )
    parser.add_argument("--queries", default=str(EVAL_DIR / "queries.json"))
    parser.add_argument(
        "--models-dir",
        type=Path,
        default=Path("~/.doc-db/models"),
        help="local 用の取得済みモデルの場所（既定 ~/.doc-db/models）",
    )
    parser.add_argument(
        "--top-n", type=int, default=10, help="query の top_n（既定 10）"
    )
    parser.add_argument(
        "--min-recall",
        type=float,
        default=None,
        help="`all` の文書再現率の、質問の種類ごとの下限。下回れば終了コード 1",
    )
    parser.add_argument(
        "--max-avg-chunks",
        type=float,
        default=None,
        help="`all` の返却チャンク数（平均）の上限。超えれば終了コード 1",
    )
    parser.add_argument(
        "--markdown", default=None, help="結果の表を Markdown でこのパスにも書く"
    )
    parser.add_argument(
        "--json", default=None, help="質問ごとの結果を JSON でこのパスに書く"
    )
    parser.add_argument(
        "--label", default="", help="結果の見出しに付ける名前（例: コミット識別子）"
    )
    parser.add_argument(
        "--keep-tmp", action="store_true", help="一時ディレクトリを残す（デバッグ用）"
    )
    args = parser.parse_args(argv)

    binary = Path(args.binary).resolve()
    if not binary.exists():
        print(
            f"ERROR: バイナリがありません: {binary}（先に make build を実行してください）",
            file=sys.stderr,
        )
        return 2
    key = api_key_for(args.provider, os.environ)
    if args.provider == "openai" and not key:
        print(
            "ERROR: --provider openai には、環境変数 OPENAI_API_DOCDB_KEY（または OPENAI_API_KEY）が必要です"
            "（--provider local は API キーを使いません）",
            file=sys.stderr,
        )
        return 2

    # 質問のファイル（利用者が --queries で渡す）を読めないときも「実行できなかった」（終了コード 2。M-20）。
    try:
        spec = json.loads(Path(args.queries).read_text(encoding="utf-8"))
        kinds, queries = spec["kinds"], spec["queries"]
    except (OSError, ValueError, KeyError, TypeError) as error:
        print(
            f"ERROR: 質問のファイルを読めません: {args.queries}（{type(error).__name__}: {error}）",
            file=sys.stderr,
        )
        return 2
    problems = queries_problems(kinds, queries)
    if problems:
        print(
            f"ERROR: 質問のファイルの形が正しくありません: {args.queries}\n- "
            + "\n- ".join(problems),
            file=sys.stderr,
        )
        return 2

    # MCP のクライアントの読み込みと一時の環境（M-21）を作れないときも、終了コード 2。
    try:
        module = load_client_module()
        home = Path(tempfile.mkdtemp(prefix="docdb-eval-"))
    except Exception as error:  # noqa: BLE001 — 評価を実行できなかった理由を、そのまま知らせる
        print(f"ERROR: 評価の準備ができません: {error}", file=sys.stderr)
        return 2
    proc = None
    try:
        # コーパスは固定したコミットから一時の HOME の下へ取り出す（作業ツリーの文書は読まない）
        corpus_root = extract_corpus(home / "corpus")
        files = corpus(corpus_root)
        missing_truth = sorted(
            {p for q in queries for p in q["truth"] if p not in files}
        )
        if missing_truth:
            print(
                f"ERROR: 正解の文書がコーパス（commit {CORPUS_COMMIT[:7]}）にありません: {missing_truth}",
                file=sys.stderr,
            )
            return 2
        port = free_port()
        config = write_config(home, port, args.provider)
        config_text = config.read_text(encoding="utf-8")
        managed_wait = 0.0
        if args.provider == "local":
            config_text = render_config(
                config_text,
                {
                    "local": {
                        "manage_tei": "true",
                        "models_dir": json.dumps(
                            str(args.models_dir.expanduser().resolve())
                        ),
                    }
                },
            )
            config.write_text(config_text, encoding="utf-8")
            managed_wait = float(
                section_value(config_text, "local", "tei_startup_timeout_seconds")
                or 600
            )
        wait = startup_wait_seconds(probe_timeout_seconds(config_text)) + managed_wait
        print(
            f"doc-db を provider {args.provider} で起動します（最長 {wait:.0f} 秒待ちます）…",
            file=sys.stderr,
        )
        proc, client = start_server(
            binary, home, child_env(home, key), port, module, wait
        )
        version = subprocess.run(
            [str(binary), "--version"],
            capture_output=True,
            text=True,
            env=child_env(home, None),
        ).stdout.strip()
        print(
            f"コーパス {len(files)} 文書を登録します（doc-db {version}、provider {args.provider}）…",
            file=sys.stderr,
        )
        register_corpus(client, files, corpus_root)
        rows = run_queries(client, queries, args.top_n)
    except Exception as error:  # noqa: BLE001 — 評価を実行できなかった理由を、そのまま知らせる
        print(f"ERROR: {error}", file=sys.stderr)
        log = home / "server.log"
        if log.exists():
            tail = log.read_text(encoding="utf-8", errors="replace").splitlines()[-15:]
            print("--- サーバーログ（末尾）---\n" + "\n".join(tail), file=sys.stderr)
        return 2
    finally:
        if proc is not None:
            proc.terminate()
            try:
                proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                proc.kill()
        if not args.keep_tmp:
            shutil.rmtree(home, ignore_errors=True)

    meta = [
        f"- バイナリ: doc-db {version}",
        f"- provider: {args.provider}",
        f"- コーパス: commit {CORPUS_COMMIT[:7]} の {len(files)} 文書、質問: {len(queries)} 件、top_n: {args.top_n}",
    ]
    if args.label:
        meta.insert(0, f"- 対象: {args.label}")
    text = report(rows, kinds, "検索品質の評価", meta, len(files))
    print(text)
    # 結果を書けないときは、基準の判定をせずに終了コード 2（1 = 基準を下回った、と取り違えさせない。M-20）。
    try:
        if args.markdown:
            Path(args.markdown).write_text(text, encoding="utf-8")
        if args.json:
            Path(args.json).write_text(
                json.dumps(rows, ensure_ascii=False, indent=1), encoding="utf-8"
            )
    except OSError as error:
        print(f"ERROR: 結果を書けません: {error}", file=sys.stderr)
        return 2

    failed = False
    allsel = [r for r in rows if r["config"] == "all"]
    if args.min_recall is not None:
        for kind, label in kinds.items():
            sel = [r for r in allsel if r["kind"] == kind]
            recall = sum(r["recall"] for r in sel) / len(sel)
            if recall < args.min_recall:
                print(
                    f"FAIL: {label} の文書再現率 {recall:.2f} が下限 {args.min_recall} を下回りました",
                    file=sys.stderr,
                )
                failed = True
    if args.max_avg_chunks is not None:
        avg = sum(r["chunks"] for r in allsel) / len(allsel)
        if avg > args.max_avg_chunks:
            print(
                f"FAIL: 返却チャンク数（平均）{avg:.1f} が上限 {args.max_avg_chunks} を超えました",
                file=sys.stderr,
            )
            failed = True
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
