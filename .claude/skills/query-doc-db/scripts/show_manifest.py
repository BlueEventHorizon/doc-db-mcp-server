#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""build-doc-db が管理する manifest (`~/.doc-db/skill-manifests/<key>.<series>.<digest>.json`) を
読み出して JSON で表示する read-only スクリプト。

query-doc-db が「格納済み文書があるか」の事前判定と、doc-db サーバ未起動時の
grep フォールバック対象一覧の取得に使う。doc-db サーバとは通信しない。

Usage:
    python3 show_manifest.py [--key generic-docs] [--series main]

stdout: {"status": "ok", "key": ..., "series": ..., "count": N, "documents": [絶対パス...]}
exit code: 0 成功 (manifest 無しは count=0) / 1 manifest 破損・KEY/series 不一致
"""

from __future__ import annotations

import argparse
import hashlib
import json
import sys
from pathlib import Path

DEFAULT_KEY = "generic-docs"
DEFAULT_SERIES = "main"
MANIFEST_DIR = Path.home() / ".doc-db" / "skill-manifests"


def _safe(text: str) -> str:
    return "".join(c if (c.isalnum() or c in "-_.") else "_" for c in text)


def manifest_path(key: str, series: str) -> Path:
    # build-doc-db/scripts/run_generic_sync.py::manifest_path と同一ロジックを維持すること
    digest = hashlib.sha256(f"{key}\0{series}".encode("utf-8")).hexdigest()[:12]
    return MANIFEST_DIR / f"{_safe(key)}.{_safe(series)}.{digest}.json"


def legacy_manifest_path(key: str) -> Path:
    # 旧形式（KEY だけで決まる名前）。中に保存された KEY・series が一致するときだけ使う
    return MANIFEST_DIR / f"{_safe(key)}.json"


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--key", default=DEFAULT_KEY)
    ap.add_argument("--series", default=DEFAULT_SERIES)
    args = ap.parse_args()

    documents: "list[str]" = []
    for p, strict in (
        (manifest_path(args.key, args.series), True),
        (legacy_manifest_path(args.key), False),
    ):
        if not p.exists():
            continue
        try:
            data = json.loads(p.read_text(encoding="utf-8"))
            if not isinstance(data, dict):
                raise ValueError("manifest はオブジェクトである必要があります")
            matches = data.get("key") == args.key and data.get("series") == args.series
            if not matches:
                if strict:
                    print(
                        f"ERROR: manifest の KEY・series が一致しません ({p})",
                        file=sys.stderr,
                    )
                    return 1
                continue
            documents = data.get("documents")
            if not isinstance(documents, list) or not all(
                isinstance(d, str) and "\0" not in d and Path(d).is_absolute()
                for d in documents
            ):
                raise ValueError("documents には絶対パスの配列が必要です")
        except (ValueError, OSError) as e:
            print(
                f"ERROR: manifest の読み込みに失敗しました ({p}): {e}", file=sys.stderr
            )
            return 1
        break

    # 存在しなくなったファイルは fallback grep の対象から除外して報告する
    # (manifest 自体の更新は build-doc-db 側の責務なのでここでは書き換えない)
    existing = [d for d in sorted(documents) if Path(d).is_file()]
    missing = len(documents) - len(existing)
    out = {
        "status": "ok",
        "key": args.key,
        "series": args.series,
        "count": len(existing),
        "documents": existing,
    }
    if missing:
        out["missing"] = missing
    json.dump(out, sys.stdout, ensure_ascii=False, indent=2)
    sys.stdout.write("\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
