#!/usr/bin/env python3
"""TASK-014 の利用者の測定の結果を集め、TBD-401・TBD-403・QLT-401 の材料を Markdown で出す。

使い方（リポジトリのルートで）:
    python3 .temp/measure-local/summarize.py [--results DIR] [--store-rs PATH] [--queries PATH]

読むもの（既定は .temp/measure-local/results/ の下。名前は PROCEDURE.md のとおり）:
    (a) provision-download.log / provision-verify.log   準備の手順の出力と `exit_code=N` の行
    (b) fingerprint.json                                 measure_fingerprint.py measure が書いた記録
    (c) check_local_env*.json（と同じ名前の .mac.txt）  check_local_env.py run が書いた結果
    (d) eval-local.json / eval-local.log                 run_eval.py --provider local --json の結果と出力

確定の値は決めない。候補と材料を並べるだけで、決めるのは利用者の承認である。

終了コード:
    0 = まとめを出した（欠けている結果は「未測定」と出す。黙って埋めない）
    2 = 結果のファイルが壊れている・形が違う、または比較に使うファイル（rust/store.rs 等）を読めない
        （原因は標準エラーに出す）
Python の標準ライブラリだけで書く。API キーの環境変数は読まない。外部へ何も送らない。
"""

import argparse
import decimal
import importlib.util
import json
import math
import re
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent.parent  # .temp/measure-local → リポジトリのルート

UNMEASURED = "未測定"
EXIT_OK = 0
EXIT_BROKEN = 2

# APP-004 ENV-401 の 64GB の Mac の値（比較の物差し。バイトではなく GB の記述のまま）
ENV401_64GB = {
    "embedding_idle": "17GB",
    "embedding_startup_peak": "53〜56GB",
    "rerank_idle": "2.6GB",
}
# APP-004 QLT-401・QLT-402 の測定値（(1) の評価セット）。種類は queries.json の kinds の記号
QLT401_LOCAL = {"A": 1.00, "B": 1.00, "C": 0.92, "D": 0.97, "all": 0.97}
QLT401_OPENAI = {"A": 0.97, "B": 0.90, "C": 0.95, "D": 0.97, "all": 0.95}
QLT402_LOCAL = 22.7
QLT402_OPENAI = 22.8
MIN_RECALL = 0.90  # QLT-401 の基準
MAX_AVG_CHUNKS = 30.0  # QLT-402 の基準
GIB = 1024**3


class Broken(Exception):
    """結果のファイルが壊れている（終了コード 2）。"""


def load_module(name: str, path: Path):
    """リポジトリの script を読み込む（記録の形の検査と計算を、測った側と同じものにするため）。"""
    try:
        spec = importlib.util.spec_from_file_location(name, path)
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
    except (OSError, SyntaxError, ImportError) as error:
        raise Broken(f"{path} を読み込めません: {error}") from None
    return module


def read_text(path: Path) -> str:
    try:
        return path.read_text(encoding="utf-8")
    except (OSError, UnicodeDecodeError) as error:
        raise Broken(f"{path} を読めません: {error}") from None


def read_json(path: Path):
    text = read_text(path)
    try:
        return json.loads(text)
    except json.JSONDecodeError as error:
        raise Broken(f"{path} を JSON として読めません: {error}") from None


def read_exit_code(path: Path) -> int:
    """手順の `{ …; echo "exit_code=$?"; } 2>&1 | tee` で書いた出力の、最後の exit_code の行。"""
    codes = re.findall(r"^exit_code=(\d+)\s*$", read_text(path), flags=re.MULTILINE)
    if not codes:
        raise Broken(
            f"{path} に `exit_code=N` の行がありません（PROCEDURE.md の形で記録していないか、途中で止まりました）"
        )
    return int(codes[-1])


def fmt(value, digits=2) -> str:
    return UNMEASURED if value is None else f"{value:.{digits}f}"


def gib(value) -> str:
    return "測れなかった" if value is None else f"{value / GIB:.2f} GiB"


def sec(value) -> str:
    return "測れなかった" if value is None else f"{value} 秒"


# ---------------------------------------------------------------- (a) 準備の手順


def section_provision(results: Path) -> list:
    out = ["## (a) 準備の手順（provision_models.py）", ""]
    out += ["| 手順 | 終了コード | すべて一致 | 記録 |", "|---|---|---|---|"]
    for command in ("download", "verify"):
        path = results / f"provision-{command}.log"
        if not path.exists():
            out.append(f"| {command} | {UNMEASURED} | {UNMEASURED} | なし |")
            continue
        code = read_exit_code(path)
        matched = "すべてのファイルが一致しました。" in read_text(path)
        out.append(
            f"| {command} | {code} | {'はい' if matched else 'いいえ'} | `{path.name}` |"
        )
    out.append("")
    return out


# ---------------------------------------------------------------- (b) TBD-403


def current_min_similarity(store_rs: Path) -> float:
    match = re.search(
        r"pub const FINGERPRINT_MIN_SIMILARITY: f64 = ([0-9.]+);", read_text(store_rs)
    )
    if not match:
        raise Broken(f"{store_rs} に FINGERPRINT_MIN_SIMILARITY の定義が見つかりません")
    return float(match.group(1))


def pair_stats(mf, runs: list) -> dict:
    """すべての組の最小値・平均と、同じ実行の中の組・実行をまたぐ組の最小値。"""
    units, labels = [], []
    for number, run in enumerate(runs):
        for vector in run["vectors"]:
            length = mf.norm(vector)
            units.append([v / length for v in vector])
            labels.append(number)
    values = []
    within = across = math.inf
    for i in range(len(units)):
        a = units[i]
        for j in range(i + 1, len(units)):
            value = math.fsum(x * y for x, y in zip(a, units[j]))
            values.append(value)
            if labels[i] == labels[j]:
                within = min(within, value)
            else:
                across = min(across, value)
    return {
        "runs": len(runs),
        "vectors": len(units),
        "pairs": len(values),
        "min": min(values) if values else None,
        "mean": math.fsum(values) / len(values) if values else None,
        "min_within": None if within is math.inf else within,
        "min_across": None if across is math.inf else across,
    }


def candidates_below(smallest: float) -> list:
    """smallest より小さい、桁を切った値（小数 3〜6 桁）。候補として並べるだけ。"""
    found = []
    value = decimal.Decimal(repr(smallest))
    for digits in (3, 4, 5, 6):
        step = decimal.Decimal(1).scaleb(-digits)
        cut = value.quantize(step, rounding=decimal.ROUND_FLOOR)
        if cut >= value:
            cut -= step
        if cut not in found:
            found.append(cut)
    return found


def section_fingerprint(results: Path, store_rs: Path) -> list:
    current = current_min_similarity(store_rs)
    out = ["## (b) TBD-403 指紋の許容差の材料（measure_fingerprint.py）", ""]
    out.append(
        f"- 現在の `FINGERPRINT_MIN_SIMILARITY`（`rust/store.rs`）: {current}（暫定の値。DES-004 §6.4）"
    )
    out.append(
        "- DES-004 §6.9: 許容差は 1 つとし、両方の provider の最小値より小さい値で決める。各 provider は 3 回以上の実行"
    )
    path = results / "fingerprint.json"
    stats = {}
    if path.exists():
        mf = load_module(
            "_measure_fingerprint",
            ROOT / "scripts" / "local" / "measure_fingerprint.py",
        )
        try:
            document = mf.load_document(path, missing_ok=False)
        except mf.MeasureError as error:
            raise Broken(str(error)) from None
        for provider in ("local", "openai"):
            mine = [run for run in document["runs"] if run["provider"] == provider]
            if mine:
                stats[provider] = pair_stats(mf, mine)
                stats[provider]["model"] = mine[0]["model"]
    else:
        out.append(f"- 記録 `{path.name}` が無い")
    out += [
        "",
        "| provider | モデル | 実行の数 | ベクトルの数 | 組の数 | 最小値 | 平均 | 同じ実行の中の最小値 | 実行をまたぐ最小値 | 3 回以上 | 現在の値で一致と判定されるか |",
        "|---|---|---|---|---|---|---|---|---|---|---|",
    ]
    for provider in ("local", "openai"):
        s = stats.get(provider)
        if s is None:
            out.append(f"| {provider} | {UNMEASURED} |" + f" {UNMEASURED} |" * 9)
            continue
        if s["min"] is None:
            judged = "判定できない（組が無い）"
        elif s["min"] >= current:
            judged = "はい（最小値 ≥ 現在の値）"
        else:
            judged = "いいえ（最小値 < 現在の値。起動を中止する組がある）"
        out.append(
            f"| {provider} | {s['model']} | {s['runs']} | {s['vectors']} | {s['pairs']} "
            f"| {fmt(s['min'], 12)} | {fmt(s['mean'], 12)} | {fmt(s['min_within'], 12)} "
            f"| {fmt(s['min_across'], 12)} | {'はい' if s['runs'] >= 3 else 'いいえ'} | {judged} |"
        )
    out.append("")
    complete = all(
        provider in stats and stats[provider]["min"] is not None
        for provider in ("local", "openai")
    )
    if complete:
        smallest = min(stats["local"]["min"], stats["openai"]["min"])
        out.append(
            f"両方の最小値のうち小さい方: {smallest:.12f}（1 との差 {1 - smallest:.3e}）"
        )
        out.append("")
        out.append(
            "許容差の候補（両方の最小値より小さい値を、小数の桁で切ったもの。決めるのは利用者の承認）:"
        )
        out.append("")
        for value in candidates_below(smallest):
            out.append(f"- {value}")
        short = [p for p in ("local", "openai") if stats[p]["runs"] < 3]
        if short:
            out += [
                "",
                f"注意: {', '.join(short)} の実行の数が 3 未満で、DES-004 §6.9 の測り方に足りない",
            ]
    else:
        out.append(
            "許容差の候補: 出さない（local と openai の両方の測定がそろっていない）"
        )
    out.append("")
    return out


# ---------------------------------------------------------------- (c) TBD-401


def check_env_result(path: Path) -> dict:
    data = read_json(path)
    problems = []
    if not isinstance(data, dict) or data.get("schema") != "doc-db-check-local-env/1":
        raise Broken(
            f"{path} は check_local_env.py の結果（schema doc-db-check-local-env/1）ではありません"
        )
    host = data.get("host")
    measurements = data.get("measurements")
    criteria = data.get("criteria")
    if not isinstance(host, dict):
        problems.append("host が object ではない")
    if not isinstance(measurements, dict) or not isinstance(
        measurements.get("memory"), dict
    ):
        problems.append("measurements.memory が object ではない")
    elif not isinstance(measurements.get("samples"), list):
        problems.append("measurements.samples が配列ではない")
    if not isinstance(criteria, list) or not all(
        isinstance(c, dict) and {"id", "result", "reason"} <= set(c) for c in criteria
    ):
        problems.append("criteria が id・result・reason を持つ object の配列ではない")
    if not isinstance(data.get("verdict"), str):
        problems.append("verdict が文字列ではない")
    if not isinstance(data.get("exit_code"), int):
        problems.append("exit_code が整数ではない")
    if problems:
        raise Broken(f"{path} の形が違います: {'; '.join(problems)}")
    memory = host.get("memory_bytes")
    if memory is not None and (not isinstance(memory, int) or isinstance(memory, bool)):
        raise Broken(f"{path} の host.memory_bytes が整数ではありません")
    return data


def section_check_env(results: Path) -> list:
    out = ["## (c) TBD-401 必要なメモリの材料（check_local_env.py）", ""]
    out.append(
        f"- ENV-401 の 64GB の Mac の値（既存の測定）: Embedding の待機中 {ENV401_64GB['embedding_idle']}、"
        f"起動の途中のピーク {ENV401_64GB['embedding_startup_peak']}、Rerank の待機中 {ENV401_64GB['rerank_idle']}"
    )
    out.append(
        "- check_local_env.py のメモリは、Embedding と Rerank の 2 つのサーバーの合計（`footprint`、無ければ `ps` の RSS）"
    )
    out.append("")
    paths = sorted(results.glob("check_local_env*.json"))
    out += [
        "| 結果 | Mac | 搭載メモリ | チップ | macOS | ローカル推論サーバーの版 | (1) | (2) | (3) | (4) | 全体 | 終了コード | ピーク | 起動の途中のピーク | 待機中 | 逼迫の最大 | 起動から応答まで | 64 チャンクの Embedding | 10 件の検索 |",
        "|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|",
        "| ENV-401（既存） | 64GB の Mac | 64GB | — | — | 1.10.0 | — | — | — | — | — | — | — "
        f"| Embedding {ENV401_64GB['embedding_startup_peak']} | Embedding {ENV401_64GB['embedding_idle']}・Rerank {ENV401_64GB['rerank_idle']} | — | — | — | — |",
    ]
    passed_memory = []
    peaks = []
    for path in paths:
        data = check_env_result(path)
        host, m = data["host"], data["measurements"]
        memory = m["memory"]
        sidecar = path.with_suffix(".mac.txt")
        mac = read_text(sidecar).strip() if sidecar.exists() else "記録なし"
        by_id = {str(c["id"]): c["result"] for c in data["criteria"]}
        levels = [
            s.get("pressure_level")
            for s in m["samples"]
            if isinstance(s, dict) and isinstance(s.get("pressure_level"), int)
        ]
        sw = host.get("sw_vers") if isinstance(host.get("sw_vers"), dict) else {}
        out.append(
            f"| `{path.name}` | {mac} | {gib(host.get('memory_bytes'))} | {host.get('cpu_brand') or '取れなかった'} "
            f"| {sw.get('ProductVersion', '取れなかった')} | {host.get('router_version') or '取れなかった'} "
            f"| {by_id.get('1', '—')} | {by_id.get('2', '—')} | {by_id.get('3', '—')} | {by_id.get('4', '—')} "
            f"| {data['verdict']} | {data['exit_code']} | {gib(memory.get('peak_bytes'))} "
            f"| {gib(memory.get('peak_during_startup_bytes'))} | {gib(memory.get('idle_bytes'))} "
            f"| {max(levels) if levels else '測れなかった'} | {sec(m.get('startup_to_ready_seconds'))} "
            f"| {sec(m.get('embedding_seconds'))} | {sec(m.get('search_seconds'))} |"
        )
        if all(by_id.get(i) == "合格" for i in ("1", "2", "3")) and host.get(
            "memory_bytes"
        ):
            passed_memory.append(host["memory_bytes"])
        if memory.get("peak_bytes") is not None:
            peaks.append(memory["peak_bytes"])
    out.append("")
    if not paths:
        out.append(
            f"- 搭載メモリの少ない Mac での結果: {UNMEASURED}（`check_local_env*.json` が無い）"
        )
    else:
        out.append(
            "- (1)〜(3) に合格した Mac の搭載メモリの最小値: "
            + (
                gib(min(passed_memory))
                if passed_memory
                else "なし（合格した結果が無い）"
            )
        )
        out.append(
            "- 測ったピーク（2 つのサーバーの合計）の最大値: "
            + (gib(max(peaks)) if peaks else "測れなかった")
        )
        out.append(
            "- 必要なメモリの値は、上の材料から利用者が決める（この script は決めない）。ENV-403: 16GB か 32GB の Mac で合格しなければリリースしない"
        )
    out.append("")
    return out


# ---------------------------------------------------------------- (d) QLT-401・QLT-402


def eval_rows(path: Path) -> list:
    rows = read_json(path)
    if not isinstance(rows, list) or not rows:
        raise Broken(
            f"{path} は run_eval.py --json の結果（空でない配列）ではありません"
        )
    for index, row in enumerate(rows):
        ok = (
            isinstance(row, dict)
            and isinstance(row.get("kind"), str)
            and isinstance(row.get("config"), str)
            and isinstance(row.get("recall"), (int, float))
            and not isinstance(row.get("recall"), bool)
            and isinstance(row.get("chunks"), int)
            and not isinstance(row.get("chunks"), bool)
        )
        if not ok:
            raise Broken(
                f"{path} の {index} 番目の行が、kind・config（文字列）・recall（数）・chunks（整数）を持つ object ではありません"
            )
    return rows


def kind_labels(queries: Path) -> dict:
    spec = read_json(queries)
    kinds = spec.get("kinds") if isinstance(spec, dict) else None
    if not isinstance(kinds, dict) or not kinds:
        raise Broken(f"{queries} に kinds がありません")
    return kinds


def section_eval(results: Path, queries: Path) -> list:
    out = ["## (d) QLT-401・QLT-402 評価（run_eval.py --provider local）", ""]
    out.append(
        f"- 基準: `all`（top_n=10）の文書再現率が種類ごとに {MIN_RECALL:.2f} 以上（QLT-401）、返却チャンク数の平均が {MAX_AVG_CHUNKS:.0f} 以下（QLT-402）"
    )
    out.append(
        "- openai の値は APP-004 QLT-401・QLT-402 の測定値（物差し。測り直していない）"
    )
    log = results / "eval-local.log"
    code = read_exit_code(log) if log.exists() else None
    out.append(
        f"- run_eval.py の終了コード: {UNMEASURED if code is None else code}"
        + (
            ""
            if code is None
            else "（0 = 基準を満たした、1 = 下回った、2 = 実行できなかった）"
        )
    )
    out.append("")
    kinds = kind_labels(queries)
    path = results / "eval-local.json"
    rows = eval_rows(path) if path.exists() else None
    out += [
        "| 質問の種類 | 質問数 | local（今回） | 基準 0.90 以上 | local（APP-004 の測定値） | openai（物差し） |",
        "|---|---|---|---|---|---|",
    ]
    all_rows = [] if rows is None else [r for r in rows if r["config"] == "all"]
    for kind, label in kinds.items():
        sel = [r for r in all_rows if r["kind"] == kind]
        recall = sum(r["recall"] for r in sel) / len(sel) if sel else None
        met = (
            UNMEASURED
            if recall is None
            else ("はい" if recall >= MIN_RECALL else "いいえ")
        )
        out.append(
            f"| {label}（{kind}） | {len(sel) if sel else UNMEASURED} | {fmt(recall)} | {met} "
            f"| {fmt(QLT401_LOCAL.get(kind))} | {fmt(QLT401_OPENAI.get(kind))} |"
        )
    overall = sum(r["recall"] for r in all_rows) / len(all_rows) if all_rows else None
    out.append(
        f"| 全体 | {len(all_rows) if all_rows else UNMEASURED} | {fmt(overall)} | — "
        f"| {fmt(QLT401_LOCAL['all'])} | {fmt(QLT401_OPENAI['all'])} |"
    )
    out.append("")
    chunks = sum(r["chunks"] for r in all_rows) / len(all_rows) if all_rows else None
    met = (
        UNMEASURED
        if chunks is None
        else ("はい" if chunks <= MAX_AVG_CHUNKS else "いいえ")
    )
    out += [
        "| 項目 | local（今回） | 基準 30 以下 | local（APP-004 の測定値） | openai（物差し） |",
        "|---|---|---|---|---|",
        f"| `all` の返却チャンク数の平均 | {fmt(chunks, 1)} | {met} | {QLT402_LOCAL} | {QLT402_OPENAI} |",
        "",
    ]
    if rows is None:
        out.append(f"- 質問ごとの結果 `{path.name}` が無い（{UNMEASURED}）")
        out.append("")
    else:
        unknown = sorted({r["kind"] for r in rows} - set(kinds))
        if unknown:
            out.append(
                f"- 注意: 結果に、質問のファイルに無い種類がある: {', '.join(unknown)}（評価セットが変わった可能性。QLT-401 は openai の測り直しを求める）"
            )
            out.append("")
    return out


# ---------------------------------------------------------------- main


def build(results: Path, store_rs: Path, queries: Path) -> str:
    lines = ["# TASK-014 測定の結果のまとめ", ""]
    lines.append(f"- 結果の置き場: `{results}`")
    lines.append(
        "- この文書は材料を並べるだけで、TBD-401・TBD-403 の確定の値は決めない（決めるのは利用者の承認）"
    )
    lines.append("")
    lines += section_provision(results)
    lines += section_fingerprint(results, store_rs)
    lines += section_check_env(results)
    lines += section_eval(results, queries)
    return "\n".join(lines)


def main(argv=None, out=None, err=None) -> int:
    out = out or sys.stdout
    err = err or sys.stderr
    parser = argparse.ArgumentParser(
        description="TASK-014 の測定の結果をまとめる（TBD-401・TBD-403・QLT-401 の材料）"
    )
    parser.add_argument("--results", type=Path, default=HERE / "results")
    parser.add_argument("--store-rs", type=Path, default=ROOT / "rust" / "store.rs")
    parser.add_argument(
        "--queries", type=Path, default=ROOT / "scripts" / "eval" / "queries.json"
    )
    args = parser.parse_args(argv)
    try:
        text = build(args.results, args.store_rs, args.queries)
    except Broken as error:
        print(f"失敗: {error}", file=err)
        return EXIT_BROKEN
    print(text, file=out)
    return EXIT_OK


if __name__ == "__main__":
    sys.exit(main())
