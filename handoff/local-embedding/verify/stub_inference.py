#!/usr/bin/env python3
"""run_verify.py を、実物のローカル推論サーバー無しで一度通すための loopback の stub（TASK-008 の自己確認用）。

実物（Text Embeddings Inference）の代わりではない。stub で通っても、実物での確認にはならない。

- GET  /health          → 200
- POST /v1/embeddings   → OpenAI 互換。入力ごとに、文字の 2-gram の hash から作った 768 次元の正規化したベクトル
- POST /rerank          → [{index, score}]（score は質問と本文の文字の重なりから作る 0〜1）

使い方: python3 stub_inference.py --embed-port 18080 --rerank-port 18081
Python 3.9+ の標準ライブラリだけで動く。
"""

from __future__ import annotations

import argparse
import hashlib
import json
import math
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

DIM = 768


def embed(text: str) -> list[float]:
    vector = [0.0] * DIM
    grams = [text[i : i + 2] for i in range(max(1, len(text) - 1))]
    for gram in grams:
        digest = hashlib.sha256(gram.encode("utf-8")).digest()
        index = int.from_bytes(digest[:4], "big") % DIM
        vector[index] += 1.0 if digest[4] % 2 else -1.0
    norm = math.sqrt(sum(v * v for v in vector)) or 1.0
    return [v / norm for v in vector]


def rerank_score(query: str, text: str) -> float:
    q = set(query)
    if not q:
        return 0.0
    return len(q & set(text)) / len(q)


class Handler(BaseHTTPRequestHandler):
    kind = "embed"

    def log_message(self, *_args):  # 標準エラーを汚さない
        pass

    def _send(self, status: int, body) -> None:
        data = json.dumps(body).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        if self.path == "/health":
            self._send(200, {})
        else:
            self._send(404, {"error": "not found"})

    def do_POST(self):
        length = int(self.headers.get("Content-Length") or 0)
        payload = json.loads(self.rfile.read(length) or b"{}")
        if self.kind == "embed" and self.path == "/v1/embeddings":
            inputs = payload.get("input")
            if isinstance(inputs, str):
                inputs = [inputs]
            if len(inputs) > 32:
                self._send(413, {"error": "batch size > 32"})
                return
            data = [
                {"object": "embedding", "index": i, "embedding": embed(text)}
                for i, text in enumerate(inputs)
            ]
            self._send(
                200, {"object": "list", "data": data, "model": payload.get("model")}
            )
        elif self.kind == "rerank" and self.path == "/rerank":
            texts = payload.get("texts") or []
            if len(texts) > 32:
                self._send(413, {"error": "batch size > 32"})
                return
            scores = [
                {"index": i, "score": rerank_score(payload.get("query", ""), text)}
                for i, text in enumerate(texts)
            ]
            scores.sort(key=lambda item: item["score"], reverse=True)
            self._send(200, scores)
        else:
            self._send(404, {"error": "not found"})


def serve(kind: str, port: int) -> ThreadingHTTPServer:
    handler = type(f"{kind.title()}Handler", (Handler,), {"kind": kind})
    server = ThreadingHTTPServer(("127.0.0.1", port), handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--embed-port", type=int, required=True)
    parser.add_argument("--rerank-port", type=int, required=True)
    args = parser.parse_args()
    serve("embed", args.embed_port)
    serve("rerank", args.rerank_port)
    print(
        f"stub: embed=127.0.0.1:{args.embed_port} rerank=127.0.0.1:{args.rerank_port}",
        flush=True,
    )
    threading.Event().wait()


if __name__ == "__main__":
    main()
