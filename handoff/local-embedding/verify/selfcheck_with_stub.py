#!/usr/bin/env python3
"""run_verify.py を stub_inference.py を相手に一度通す（stub での確認。実物での確認ではない）。

stub を起動し、run_verify.py を selfcheck/ の下の HOME・結果のパスで実行し、終わったら stub を必ず止める。
終了コードは run_verify.py のものを返す。
"""

from __future__ import annotations

import socket
import subprocess
import sys
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
WORK = HERE / "selfcheck"


def free_port() -> int:
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def main() -> int:
    WORK.mkdir(parents=True, exist_ok=True)
    embed_port, rerank_port = free_port(), free_port()
    stub = subprocess.Popen(
        [
            sys.executable,
            str(HERE / "stub_inference.py"),
            "--embed-port",
            str(embed_port),
            "--rerank-port",
            str(rerank_port),
        ],
        stdout=subprocess.PIPE,
        text=True,
    )
    try:
        stub.stdout.readline()  # 待受を始めた行
        time.sleep(0.2)
        run = subprocess.run(
            [
                sys.executable,
                str(HERE / "run_verify.py"),
                "--embed-url",
                f"http://127.0.0.1:{embed_port}",
                "--rerank-url",
                f"http://127.0.0.1:{rerank_port}",
                "--out",
                str(WORK / "stub-result.json"),
                "--work-dir",
                str(WORK),
            ]
            + sys.argv[1:],
        )
        return run.returncode
    finally:
        stub.terminate()
        try:
            stub.wait(timeout=5)
        except subprocess.TimeoutExpired:
            stub.kill()


if __name__ == "__main__":
    sys.exit(main())
