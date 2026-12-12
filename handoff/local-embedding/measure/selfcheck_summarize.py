#!/usr/bin/env python3
"""summarize.py の自己確認（利用者の測定ではない）。

偽の結果のファイルを一時ディレクトリに作り、summarize.py を子のプロセスで通す。偽の結果は、なるべく
実際の script に書かせて形を合わせる:
    (b) measure_fingerprint.main を、loopback に立てた /v1/embeddings の stub に向けて実行する
        （openai も --base-url を loopback にし、ダミーのキーを注入する。本物の OpenAI へは送らない）
    (c) check_local_env.run を、check_local_env_test.py の stub（text-embeddings-router・sysctl など）で実行する
    (d) run_eval.run_queries を、偽の MCP クライアントで実行し、run_eval と同じ書き方で JSON に書く
    (a) provision_models.py の出力の行（ソースの文言）と exit_code の行を手で書く
確かめること: 全項目が出る、欠けたら「未測定」、壊れたら終了コード 2。

使い方（リポジトリのルートで）: python3 .temp/measure-local/selfcheck_summarize.py
終了コード: 0 = すべて合格、1 = 不合格がある。
"""

import importlib.util
import io
import json
import random
import shutil
import subprocess
import sys
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent.parent
SUMMARIZE = HERE / "summarize.py"


def load(name: str, path: Path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    sys.modules[name] = module
    spec.loader.exec_module(module)
    return module


MF = load("measure_fingerprint", ROOT / "scripts" / "local" / "measure_fingerprint.py")
sys.path.insert(0, str(ROOT / "scripts" / "local"))
CLE_TEST = load(
    "check_local_env_test", ROOT / "scripts" / "local" / "check_local_env_test.py"
)
CLE = CLE_TEST.cle
RUN_EVAL = load("run_eval", ROOT / "scripts" / "eval" / "run_eval.py")


# ---------------------------------------------------------------- (b) Embedding の stub


class EmbeddingStub(BaseHTTPRequestHandler):
    """決まったベクトルに小さな揺れを足して返す（実行ごとの揺れの代わり）。"""

    rng = random.Random(403)
    lock = threading.Lock()

    def log_message(self, *args):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        dim = 3072 if body["model"] == "text-embedding-3-large" else 768
        with self.lock:
            noise = [self.rng.uniform(-1e-4, 1e-4) for _ in range(dim)]
        vector = [((k * 7) % 11) / 11.0 + 0.05 + noise[k] for k in range(dim)]
        data = json.dumps({"data": [{"index": 0, "embedding": vector}]}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


def make_fingerprint(path: Path, providers=("local", "openai")) -> None:
    server = ThreadingHTTPServer(("127.0.0.1", 0), EmbeddingStub)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    url = f"http://127.0.0.1:{server.server_address[1]}"
    try:
        for provider in providers:
            # API キーの環境変数は読まない。openai にはダミーの値を注入する（送り先は stub）
            environ = (
                {"OPENAI_API_DOCDB_KEY": "selfcheck-dummy"}
                if provider == "openai"
                else {}
            )
            for _ in range(3):
                sink = io.StringIO()
                code = MF.main(
                    ["measure", "--provider", provider, "--base-url", url, str(path)],
                    environ=environ,
                    out=sink,
                    err=sink,
                )
                if code != 0:
                    raise RuntimeError(f"measure_fingerprint が失敗: {sink.getvalue()}")
    finally:
        server.shutdown()
        server.server_close()


# ---------------------------------------------------------------- (c) check_local_env


def make_check_env(work: Path, output: Path) -> None:
    bin_dir = work / "bin"
    records = work / "records"
    models = work / "models"
    bin_dir.mkdir(parents=True)
    records.mkdir()
    for name, source in (
        ("text-embeddings-router", CLE_TEST.ROUTER_STUB),
        ("sysctl", CLE_TEST.SYSCTL_STUB),
        ("uname", CLE_TEST.UNAME_STUB),
        ("sw_vers", CLE_TEST.SW_VERS_STUB),
        ("footprint", CLE_TEST.FOOTPRINT_STUB),
        ("ps", CLE_TEST.PS_STUB),
    ):
        tool = bin_dir / name
        tool.write_text(f"#!{sys.executable} -I\n{source}", encoding="utf-8")
        tool.chmod(0o755)
    for model in CLE.PM.MODELS:
        base = CLE.PM.snapshot_dir(models, model)
        for name in model.files:
            (base / name).parent.mkdir(parents=True, exist_ok=True)
            (base / name).write_bytes(b"stub")
    environ = {"PATH": str(bin_dir), "STUB_RECORD_DIR": str(records)}
    sink = io.StringIO()
    code = CLE.run(
        models, output, environ=environ, settings=CLE_TEST.FAST, out=sink, err=sink
    )
    if code not in (0, 1, 3):
        raise RuntimeError(
            f"check_local_env.run が終了コード {code}: {sink.getvalue()}"
        )
    output.with_suffix(".mac.txt").write_text("Mac-stub\n", encoding="utf-8")


# ---------------------------------------------------------------- (d) run_eval


class FakeClient:
    """query に、正解の文書を返す（種類 C の質問だけ、正解の 1 件目を落とす）。"""

    def __init__(self, queries):
        self.by_query = {q["query"]: q for q in queries}

    def call(self, tool, args):
        item = self.by_query[args["query"]]
        truth = list(item["truth"])
        if item["kind"] == "C" and args["mode"] == "all" and len(truth) > 1:
            truth = truth[1:]
        hits = [{"path": p} for p in truth] + [{"path": "README.md"}] * 20
        return {"results": hits, "warnings": []}


def make_eval(results: Path) -> None:
    spec = json.loads(
        (ROOT / "scripts" / "eval" / "queries.json").read_text(encoding="utf-8")
    )
    rows = RUN_EVAL.run_queries(FakeClient(spec["queries"]), spec["queries"], 10)
    # run_eval.main の --json と同じ書き方
    (results / "eval-local.json").write_text(
        json.dumps(rows, ensure_ascii=False, indent=1), encoding="utf-8"
    )
    (results / "eval-local.log").write_text(
        "doc-db を provider local で起動します…\nexit_code=0\n", encoding="utf-8"
    )


# ---------------------------------------------------------------- (a) provision_models


def make_provision(results: Path) -> None:
    lines = [
        f"一致: {m.repo}@{m.revision} {name}" for m in CLE.PM.MODELS for name in m.files
    ]
    text = "\n".join(lines + ["すべてのファイルが一致しました。", "exit_code=0", ""])
    (results / "provision-download.log").write_text(text, encoding="utf-8")
    (results / "provision-verify.log").write_text(text, encoding="utf-8")


# ---------------------------------------------------------------- 実行と確認


def summarize(results: Path):
    completed = subprocess.run(
        [sys.executable, "-I", str(SUMMARIZE), "--results", str(results)],
        capture_output=True,
        text=True,
        env={"PATH": "/usr/bin:/bin"},  # API キーの環境変数を渡さない
        timeout=300,
    )
    return completed.returncode, completed.stdout, completed.stderr


FAILURES = []


def check(name: str, ok: bool, detail: str = "") -> None:
    print(
        f"{'合格' if ok else '不合格'}: {name}" + ("" if ok else f"\n  {detail[:2000]}")
    )
    if not ok:
        FAILURES.append(name)


def sections(stdout: str) -> dict:
    parts = {}
    current = None
    for line in stdout.splitlines():
        if line.startswith("## "):
            current = line[3:6]  # "(a)" など
            parts[current] = []
        elif current:
            parts[current].append(line)
    return {k: "\n".join(v) for k, v in parts.items()}


def main() -> int:
    with tempfile.TemporaryDirectory(prefix="measure-local-selfcheck-") as tmp:
        tmp = Path(tmp)
        full = tmp / "full"
        full.mkdir()
        make_provision(full)
        make_fingerprint(full / "fingerprint.json")
        make_check_env(tmp / "cle", full / "check_local_env.json")
        make_eval(full)

        # 1. 全項目がそろう
        code, out, err = summarize(full)
        check("全項目: 終了コード 0", code == 0, err)
        check("全項目: 未測定が無い", "未測定" not in out, out)
        parts = sections(out)
        check(
            "全項目: (a)〜(d) の節がある",
            set(parts) >= {"(a)", "(b)", "(c)", "(d)"},
            out,
        )
        doc = MF.load_document(full / "fingerprint.json", missing_ok=False)
        for provider in ("local", "openai"):
            vectors = [
                v
                for r in doc["runs"]
                if r["provider"] == provider
                for v in r["vectors"]
            ]
            smallest, mean, _ = MF.similarity_stats(vectors)
            check(
                f"全項目: {provider} の最小値・平均が measure_fingerprint の report と一致",
                f"{smallest:.12f}" in parts.get("(b)", "")
                and f"{mean:.12f}" in parts.get("(b)", ""),
                parts.get("(b)", ""),
            )
        check(
            "全項目: 現在の FINGERPRINT_MIN_SIMILARITY を出す",
            "0.999" in parts.get("(b)", ""),
            out,
        )
        check(
            "全項目: 許容差の候補を並べる",
            "許容差の候補（" in parts.get("(b)", ""),
            out,
        )
        check(
            "全項目: (c) に Mac と搭載メモリ",
            "Mac-stub" in parts.get("(c)", "") and "16.00 GiB" in parts.get("(c)", ""),
            parts.get("(c)", ""),
        )
        check(
            "全項目: (c) に ENV-401 の 64GB の値を並記",
            "53〜56GB" in parts.get("(c)", ""),
            parts.get("(c)", ""),
        )
        check(
            "全項目: (c) の (4) は check_local_env の判定のまま",
            "未確定" in parts.get("(c)", ""),
            parts.get("(c)", ""),
        )
        check(
            "全項目: (d) に種類ごとの再現率と返却チャンク数",
            all(
                label in parts.get("(d)", "")
                for label in ("日本語の長文", "日本語の短い語", "特殊な語", "英語")
            )
            and "返却チャンク数の平均" in parts.get("(d)", ""),
            parts.get("(d)", ""),
        )

        # 2. 何も無い
        empty = tmp / "empty"
        empty.mkdir()
        code, out, err = summarize(empty)
        check("欠け（全部）: 終了コード 0", code == 0, err)
        parts = sections(out)
        for key in ("(a)", "(b)", "(c)", "(d)"):
            check(f"欠け（全部）: {key} に未測定", "未測定" in parts.get(key, ""), out)
        check("欠け（全部）: 候補を出さない", "出さない" in parts.get("(b)", ""), out)

        # 3. 一部だけ（fingerprint は local だけ）
        partial = tmp / "partial"
        partial.mkdir()
        make_fingerprint(partial / "fingerprint.json", providers=("local",))
        code, out, err = summarize(partial)
        parts = sections(out)
        check("欠け（一部）: 終了コード 0", code == 0, err)
        check(
            "欠け（一部）: openai の行が未測定",
            any(
                l.startswith("| openai | 未測定")
                for l in parts.get("(b)", "").splitlines()
            ),
            parts.get("(b)", ""),
        )
        check("欠け（一部）: 候補を出さない", "出さない" in parts.get("(b)", ""), out)
        check("欠け（一部）: (d) は未測定", "未測定" in parts.get("(d)", ""), out)

        # 4. 壊れたファイル（1 つずつ壊す）
        counter = iter(range(1, 100))

        def broken(name: str, filename: str, content: str):
            case = tmp / f"broken-{next(counter)}"
            shutil.copytree(full, case)
            (case / filename).write_text(content, encoding="utf-8")
            code, out, err = summarize(case)
            check(
                f"壊れ（{name}）: 終了コード 2",
                code == 2,
                f"code={code} out={out[:300]} err={err}",
            )
            check(
                f"壊れ（{name}）: 原因を標準エラーに出す",
                bool(err.strip()) and filename in err,
                err,
            )

        broken("fingerprint が JSON でない", "fingerprint.json", "{")
        broken(
            "fingerprint の形が違う",
            "fingerprint.json",
            json.dumps({"format": "x", "version": 1, "runs": []}),
        )
        broken(
            "check_local_env の schema が違う",
            "check_local_env.json",
            json.dumps({"schema": "other"}),
        )
        data = json.loads((full / "check_local_env.json").read_text(encoding="utf-8"))
        del data["criteria"]
        broken(
            "check_local_env の criteria が無い",
            "check_local_env.json",
            json.dumps(data),
        )
        broken("eval の結果が配列でない", "eval-local.json", json.dumps({}))
        rows = json.loads((full / "eval-local.json").read_text(encoding="utf-8"))
        del rows[0]["recall"]
        broken("eval の行に recall が無い", "eval-local.json", json.dumps(rows))
        broken("eval の出力に exit_code が無い", "eval-local.log", "途中で止まった\n")
        broken(
            "provision の出力に exit_code が無い", "provision-verify.log", "一致: x\n"
        )

    print()
    if FAILURES:
        print(f"不合格 {len(FAILURES)} 件: {FAILURES}")
        return 1
    print("すべて合格")
    return 0


if __name__ == "__main__":
    sys.exit(main())
