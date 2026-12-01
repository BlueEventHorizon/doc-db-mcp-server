#!/usr/bin/env python3
"""検索品質の評価（APP-001 QLT-02 / QLT-03）。

このリポジトリ自身の Markdown 文書をコーパスにして、日本語の長文・短い語・特殊な語を含む文章・英語の
質問（scripts/eval/queries.json）で、引き当てるべき文書が候補に含まれるか（文書再現率）を測る。

使い方:
    make build && make eval
    python3 scripts/eval/run_eval.py --binary ./doc-db [--min-recall 0.95] [--max-avg-chunks 40]

準備と注意:
- OpenAI API キーを、環境変数 OPENAI_API_DOCDB_KEY（なければ OPENAI_API_KEY）で渡す。キーは表示しない。
- コーパス（このリポジトリの公開文書）を、一時ディレクトリの DB に登録するため、OpenAI の Embedding API を
  呼ぶ（費用はごく小さい）。一時ディレクトリの HOME・DB・設定を使い、利用者の ~/.doc-db には触れない。
- Python 3.9+ の標準ライブラリだけで動く（外部パッケージは使わない）。

終了コード: 0=合格、1=基準を下回った、2=評価を実行できなかった。
"""

from __future__ import annotations

import argparse
import glob
import importlib.util
import json
import os
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
EVAL_DIR = Path(__file__).resolve().parent
CLIENT_PATH = (
    ROOT / ".claude" / "skills" / "query-doc-db" / "scripts" / "docdb_client.py"
)

# コーパス: このリポジトリの公開 Markdown。履歴だけの CHANGELOG と、重複する旧 SKILL（mcp版）、
# 作業用ディレクトリは含めない。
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


def load_client_module():
    spec = importlib.util.spec_from_file_location("docdb_client", CLIENT_PATH)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def corpus() -> list[str]:
    found: set[str] = set()
    for pattern in CORPUS_GLOBS:
        for path in glob.glob(str(ROOT / pattern), recursive=True):
            rel = "/" + os.path.relpath(path, ROOT).replace(os.sep, "/")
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


def write_config(home: Path, port: int) -> None:
    """同梱の設定サンプルから、一時ディレクトリ用の設定を作る（PyYAML は使わず、行単位で置換）。"""
    lines = []
    for line in (ROOT / "doc-db.yaml.example").read_text(encoding="utf-8").splitlines():
        if re.match(r"\s+port:\s*\d+", line):
            line = f"  port: {port}"
        elif re.match(r"\s+db_path:", line):
            line = f'  db_path: "{home}/docdb.sqlite"'
        elif re.match(r"\s+path:\s*\"~/\.doc-db/doc-db\.log\"", line):
            line = f'  path: "{home}/doc-db.log"'
        lines.append(line)
    config_dir = home / ".doc-db"
    config_dir.mkdir(parents=True, exist_ok=True)
    (config_dir / "doc-db.yaml").write_text("\n".join(lines) + "\n", encoding="utf-8")


def start_server(binary: Path, home: Path, key: str, port: int, module):
    log = open(home / "server.log", "ab")
    proc = subprocess.Popen(
        [str(binary)],
        env={
            "PATH": os.environ.get("PATH", ""),
            "HOME": str(home),
            "OPENAI_API_DOCDB_KEY": key,
        },
        stdout=subprocess.DEVNULL,
        stderr=log,
    )
    client = module.Client(300)
    client.url = f"http://127.0.0.1:{port}/mcp"
    for _ in range(150):
        if proc.poll() is not None:
            raise RuntimeError(
                f"サーバーが起動直後に終了しました（終了コード {proc.returncode}）。ログ: {home / 'server.log'}"
            )
        try:
            client.initialize()
            return proc, client
        except Exception:
            time.sleep(0.2)
    raise RuntimeError("サーバーに接続できませんでした")


def register_corpus(client, files: list[str]) -> None:
    documents = [{"path": rel, "local_path": str(ROOT / rel)} for rel in files]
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


def main() -> int:
    parser = argparse.ArgumentParser(
        description="doc-db の検索品質を評価する（APP-001 QLT-02/03）"
    )
    parser.add_argument(
        "--binary",
        default=str(ROOT / "doc-db"),
        help="評価する doc-db のバイナリ（既定: ./doc-db。make build で作る）",
    )
    parser.add_argument("--queries", default=str(EVAL_DIR / "queries.json"))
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
    args = parser.parse_args()

    binary = Path(args.binary).resolve()
    if not binary.exists():
        print(
            f"ERROR: バイナリがありません: {binary}（先に make build を実行してください）",
            file=sys.stderr,
        )
        return 2
    key = os.environ.get("OPENAI_API_DOCDB_KEY") or os.environ.get("OPENAI_API_KEY")
    if not key:
        print(
            "ERROR: 環境変数 OPENAI_API_DOCDB_KEY（または OPENAI_API_KEY）が必要です",
            file=sys.stderr,
        )
        return 2

    spec = json.loads(Path(args.queries).read_text(encoding="utf-8"))
    kinds, queries = spec["kinds"], spec["queries"]
    files = corpus()
    missing_truth = sorted({p for q in queries for p in q["truth"] if p not in files})
    if missing_truth:
        print(
            f"ERROR: 正解の文書がコーパスにありません: {missing_truth}", file=sys.stderr
        )
        return 2

    module = load_client_module()
    home = Path(tempfile.mkdtemp(prefix="docdb-eval-"))
    proc = None
    try:
        port = free_port()
        write_config(home, port)
        proc, client = start_server(binary, home, key, port, module)
        version = subprocess.run(
            [str(binary), "--version"],
            capture_output=True,
            text=True,
            env={"PATH": os.environ.get("PATH", ""), "HOME": str(home)},
        ).stdout.strip()
        print(
            f"コーパス {len(files)} 文書を登録します（doc-db {version}）…",
            file=sys.stderr,
        )
        register_corpus(client, files)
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
        f"- コーパス: {len(files)} 文書、質問: {len(queries)} 件、top_n: {args.top_n}",
    ]
    if args.label:
        meta.insert(0, f"- 対象: {args.label}")
    text = report(rows, kinds, "検索品質の評価", meta, len(files))
    print(text)
    if args.markdown:
        Path(args.markdown).write_text(text, encoding="utf-8")
    if args.json:
        Path(args.json).write_text(
            json.dumps(rows, ensure_ascii=False, indent=1), encoding="utf-8"
        )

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
