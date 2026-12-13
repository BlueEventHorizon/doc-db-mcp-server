#!/usr/bin/env python3
"""一時 HOME と実モデルで、doc-db による TEI の起動・検索・停止を確かめる。"""

import argparse
import re
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "scripts/eval"))
import run_eval


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=ROOT / "doc-db")
    parser.add_argument("--models-dir", type=Path, default=Path("~/.doc-db/models"))
    args = parser.parse_args()
    models = args.models_dir.expanduser().resolve()
    with tempfile.TemporaryDirectory(prefix="docdb-managed-tei-") as directory:
        home = Path(directory)
        port = run_eval.free_port()
        config = run_eval.write_config(home, port, "local")
        (config.parent / "models").symlink_to(models, target_is_directory=True)
        proc = None
        try:
            proc, client = run_eval.start_server(
                args.binary.resolve(),
                home,
                run_eval.child_env(home, None),
                port,
                run_eval.load_client_module(),
                660,
            )
            print("MCP initialize: OK", flush=True)
            job = client.call(
                "sync_documents",
                {
                    "key": "smoke",
                    "series": "main",
                    "documents": [
                        {
                            "path": "smoke.md",
                            "content": "# 受け入れ確認\nローカル検索の動作を確認するための文書です。",
                        }
                    ],
                },
            )
            deadline = time.monotonic() + 60
            while time.monotonic() < deadline:
                status = client.call("get_sync_status", {"job_id": job["job_id"]})
                if status["status"] in ("done", "failed"):
                    break
                time.sleep(0.5)
            else:
                raise RuntimeError("同期がタイムアウトしました")
            if (
                status["status"] != "done"
                or status.get("errors")
                or status.get("document_errors")
            ):
                raise RuntimeError(f"同期に失敗しました: {status}")
            result = client.call(
                "query",
                {
                    "key": "smoke",
                    "series": "main",
                    "query": "ローカル検索の動作確認",
                    "mode": "rerank",
                    "top_n": 1,
                },
            )
            hits = result.get("results", [])
            if (
                result.get("provider") != "local"
                or not hits
                or hits[0]["score_breakdown"].get("rerank") is None
            ):
                raise RuntimeError(f"ローカル Rerank に失敗しました: {result}")
            print("実モデルで同期・Rerank: OK", flush=True)
        except Exception:
            for name in ("server.log", "doc-db.log"):
                log = home / name
                if log.exists():
                    print(log.read_text(errors="replace")[-4000:], file=sys.stderr)
            raise
        finally:
            if proc is not None:
                proc.terminate()
                try:
                    proc.wait(timeout=20)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait()
                    raise
        output = (home / "doc-db.log").read_text()
        ports = {
            int(p)
            for p in re.findall(
                r"(?:embedding|rerank)=http://127\.0\.0\.1:(\d+)", output
            )
        }
        if proc.returncode != 0 or len(ports) != 2:
            raise RuntimeError(f"TEI の起動・正常終了を確認できません: {output}")
        for value in ports | {port}:
            with socket.socket() as sock:
                if sock.connect_ex(("127.0.0.1", value)) == 0:
                    raise RuntimeError(f"停止後も待受があります: {value}")
        print("doc-db と TEI 2プロセスの待受停止: OK")


if __name__ == "__main__":
    main()
