#!/usr/bin/env python3
"""モデルの指紋の揺れを測る（APP-004 EMB-406・TBD-403・SEC-403、DES-004 §6.4・§6.9・§8）。

doc-db が起動のたびに送っている動作テスト（rust/network.rs の probe）と同じ要求を、provider ごとに
繰り返し送り、同じモデルの実行ごとの揺れを測る。許容差の値そのものは、この script では決めない。

使い方:
    measure_fingerprint.py measure --provider local|openai [--base-url URL] <JSON>
        動作テストの文を 20 回（1 回に 1 件ずつ）Embedding し、1 回の実行の記録として <JSON> に追記する。
        ファイルが無ければ作る。既存のファイルが読めない・形が違うときは、上書きせずに失敗する。
    measure_fingerprint.py report <JSON>
        provider ごとに、記録されたすべてのベクトル（実行をまたぐ）のすべての組のコサイン類似度の
        最小値・平均と、実行の数・ベクトルの数を出す。local の実行の数が 3 未満なら注意を添える。

測り方（DES-004 §6.9）:
    local   利用者がローカル推論サーバーを起動し、measure を実行する。ローカル推論サーバーを
            起動し直して、3 回以上実行する。接続先は loopback だけで、外部へは何も送らない。
    openai  API キーで実行する（回数は求めない。1 回の測定で揺れが無かった。DES-004 §6.4）。送るのは、起動のたびに
            送っている動作テストと同じ文だけである。

送る要求: `POST {base}/v1/embeddings` に {"model", "input": [文], "encoding_format": "float"}。
文は doc-db の動作テストの文で、用途は文書（local は文書の接頭辞 `検索文書: ` を付け、openai は付けない）。
モデルと次元数は設定の既定値に固定する（local は cl-nagoya/ruri-v3-310m・768、openai は
text-embedding-3-large・3072）。

API キー（openai だけ）: 環境変数 OPENAI_API_DOCDB_KEY を優先し、未設定か空なら OPENAI_API_KEY。
キーの値は、標準出力・標準エラー・JSON のどこにも出さない。誤りの応答の本文も表示しない。

終了コード: 0 = 成功、1 = 失敗（要求の失敗・応答の不正・API キーが無い・JSON を読めない／書けない・
同じ provider の記録でモデル・接頭辞・次元数が食い違う 等。原因を標準エラーに出す）、2 = 使い方の誤り。
Python の標準ライブラリだけで書く。
"""

import argparse
import datetime
import fcntl
import http.client
import ipaddress
import json
import math
import os
import socket
import struct
import sys
import tempfile
import urllib.error
import urllib.parse
import urllib.request
from dataclasses import dataclass
from pathlib import Path

# rust/network.rs の PROBE_TEXT と同じ文（DES-004 §6.3）
PROBE_TEXT = "doc-db の動作テストと、モデルの指紋に使う決まった文です。"
VECTORS_PER_RUN = 20
# local だけに求める実行の数（DES-004 §6.9）。openai は 1 回の測定で揺れが無く、回数を求めない（§6.4）
MIN_RUNS = 3
TIMEOUT_SECONDS = (
    60  # 設定の embedding.timeout_seconds / local.timeout_seconds の既定値
)
RESPONSE_LIMIT_BYTES = 16 * 1024 * 1024
LOOPBACK_HOSTS = ("127.0.0.1", "::1", "localhost")
USER_AGENT = "doc-db-measure-fingerprint/1"
FORMAT = "doc-db-fingerprint-measurements"
FORMAT_VERSION = 1
KEY_ENV_NAMES = ("OPENAI_API_DOCDB_KEY", "OPENAI_API_KEY")

EXIT_OK = 0
EXIT_FAIL = 1


@dataclass(frozen=True)
class Profile:
    """provider ごとの、送る要求の決まり（DES-004 §6.1 の設定の既定値）。"""

    model: str
    dim: int
    prefix: str
    default_base_url: str


PROFILES = {
    "local": Profile(
        model="cl-nagoya/ruri-v3-310m",
        dim=768,
        prefix="検索文書: ",
        default_base_url="http://127.0.0.1:8080",
    ),
    "openai": Profile(
        model="text-embedding-3-large",
        dim=3072,
        prefix="",
        default_base_url="https://api.openai.com",
    ),
}


class MeasureError(Exception):
    """失敗（終了コード 1）。メッセージに API キーの値・応答の本文を含めない。"""


# ---------------------------------------------------------------- 接続先


def validate_base_url(provider: str, url: str) -> str:
    """接続先を確かめる。OpenAI の API キーを別の origin に送らない。"""
    parsed = urllib.parse.urlsplit(url)
    try:
        host = parsed.hostname or ""
        port = parsed.port
    except ValueError as error:
        raise ValueError(f"接続先 {url!r} を解釈できません: {error}") from error
    loopback_http = parsed.scheme == "http" and host in LOOPBACK_HOSTS
    if provider == "local":
        if not loopback_http:
            raise ValueError(
                f"local の接続先 {url!r} は使えません。ホストが loopback"
                f"（{' / '.join(LOOPBACK_HOSTS)}）の http に限ります（SEC-401）"
            )
    elif not (
        parsed.scheme == "https"
        and host == "api.openai.com"
        and port in (None, 443)
        and not parsed.path.rstrip("/")
    ):
        raise ValueError("openai の接続先は https://api.openai.com に限ります")
    if parsed.username is not None or parsed.password is not None:
        raise ValueError(f"接続先 {url!r} に認証情報は付けられません")
    if parsed.query or parsed.fragment:
        raise ValueError(f"接続先 {url!r} に query や fragment は付けられません")
    return url.rstrip("/")


def is_loopback_url(url: str) -> bool:
    parsed = urllib.parse.urlsplit(url)
    return parsed.scheme == "http" and (parsed.hostname or "") in LOOPBACK_HOSTS


def check_resolves_to_loopback(url: str) -> None:
    """名前は、解決した結果がすべて loopback のときだけ接続する（SEC-401）。"""
    parsed = urllib.parse.urlsplit(url)
    host = parsed.hostname or ""
    try:
        infos = socket.getaddrinfo(host, parsed.port or 80, type=socket.SOCK_STREAM)
    except OSError as error:
        raise MeasureError(
            f"接続先のホスト {host} を解決できません: {error}"
        ) from error
    addresses = sorted({info[4][0] for info in infos})
    outside = [a for a in addresses if not ipaddress.ip_address(a).is_loopback]
    if not addresses or outside:
        raise MeasureError(
            f"接続先のホスト {host} が loopback 以外（{', '.join(outside) or 'なし'}）に解決されます。"
            "接続先は loopback に限ります（SEC-401）"
        )


class _NoRedirect(urllib.request.HTTPRedirectHandler):
    """リダイレクトを追わない（3xx は HTTPError になる）。Authorization を転送先へ送らないため。"""

    def redirect_request(self, *args, **kwargs):
        return None


def build_opener(base_url: str):
    """loopback へは環境変数のプロキシを通さない（SEC-402）。どちらもリダイレクトを追わない。"""
    if is_loopback_url(base_url):
        return urllib.request.build_opener(
            urllib.request.ProxyHandler({}), _NoRedirect()
        )
    return urllib.request.build_opener(_NoRedirect())


# ---------------------------------------------------------------- 要求と応答


def select_api_key(environ) -> str:
    """OPENAI_API_DOCDB_KEY を優先し、未設定か空なら OPENAI_API_KEY（PRE-401。rust の select_api_key と同じ）。"""
    for name in KEY_ENV_NAMES:
        value = environ.get(name)
        if value:
            return value
    raise MeasureError(
        f"provider openai には API キーが要ります。環境変数 {KEY_ENV_NAMES[0]}"
        f"（未設定か空なら {KEY_ENV_NAMES[1]}）に設定してください"
    )


def check_api_key_shape(key: str) -> None:
    """HTTP のヘッダーに載せられない文字を含むキーを、送る前に拒む（値は表示しない）。"""
    if not all(0x21 <= ord(ch) <= 0x7E for ch in key):
        raise MeasureError(
            "API キーの値に、ヘッダーに載せられない文字（空白・改行・ASCII 以外）が含まれています"
            "（値は表示しません）"
        )


def post_embedding(opener, url: str, payload: dict, api_key) -> bytes:
    """1 件の Embedding の要求を送り、応答の本文を返す。失敗のメッセージに本文・キーを含めない。"""
    headers = {
        "Content-Type": "application/json",
        "Accept": "application/json",
        "User-Agent": USER_AGENT,
    }
    if api_key is not None:
        headers["Authorization"] = f"Bearer {api_key}"
    request = urllib.request.Request(
        url,
        data=json.dumps(payload, ensure_ascii=False).encode("utf-8"),
        method="POST",
        headers=headers,
    )
    try:
        with opener.open(request, timeout=TIMEOUT_SECONDS) as response:
            body = response.read(RESPONSE_LIMIT_BYTES + 1)
    except urllib.error.HTTPError as error:
        code = error.code
        error.close()  # 本文は読まない・表示しない（キーの一部を含むことがある）
        if 300 <= code < 400:
            raise MeasureError(
                f"HTTP {code} を返しました。リダイレクトは追いません（{url}）"
            ) from None
        raise MeasureError(f"HTTP {code} を返しました（{url}）") from None
    except urllib.error.URLError as error:
        reason = error.reason
        if isinstance(reason, (socket.timeout, TimeoutError)):
            raise MeasureError(
                f"制限時間（{TIMEOUT_SECONDS} 秒）内に応答がありませんでした（{url}）"
            ) from None
        detail = str(reason) if isinstance(reason, OSError) else type(reason).__name__
        raise MeasureError(f"接続できませんでした: {detail}（{url}）") from None
    except (socket.timeout, TimeoutError):
        raise MeasureError(
            f"制限時間（{TIMEOUT_SECONDS} 秒）内に応答がありませんでした（{url}）"
        ) from None
    except OSError as error:
        raise MeasureError(f"通信に失敗しました: {error}（{url}）") from None
    except http.client.HTTPException as error:
        raise MeasureError(
            f"応答を解釈できませんでした: {type(error).__name__}（{url}）"
        ) from None
    except ValueError as error:
        # ヘッダーの値の検査などは値を含めて例外を作ることがあるので、種類だけを出す
        raise MeasureError(
            f"要求を送れませんでした: {type(error).__name__}（{url}）"
        ) from None
    if len(body) > RESPONSE_LIMIT_BYTES:
        raise MeasureError(
            f"応答が大きすぎます（{RESPONSE_LIMIT_BYTES} バイトを超えました。{url}）"
        )
    return body


def is_number(value) -> bool:
    return isinstance(value, (int, float)) and not isinstance(value, bool)


def fingerprint_f32(vector, label: str) -> list:
    """起動時照合と同じ f32 の精度で解釈する。"""
    try:
        layout = struct.Struct(f"={len(vector)}f")
        rounded = list(layout.unpack(layout.pack(*vector)))
    except (OverflowError, struct.error):
        raise MeasureError(f"{label} に f32 の有限範囲外の値があります") from None
    if not all(map(math.isfinite, rounded)):
        raise MeasureError(f"{label} に有限でない値があります")
    if not any(rounded):
        raise MeasureError(f"{label} の大きさが 0 です（コサイン類似度を測れません）")
    return rounded


def parse_embedding(body: bytes, dim: int) -> list:
    """rust/network.rs の embed_once と同じく、index で並べ、次元数・有限・欠落と重複を確かめる（1 件）。"""
    try:
        reply = json.loads(body.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError) as error:
        raise MeasureError(
            f"応答を JSON として解釈できません: {type(error).__name__}"
        ) from None
    data = reply.get("data") if isinstance(reply, dict) else None
    if not isinstance(data, list):
        raise MeasureError("応答に data の配列がありません")
    ordered = [None]
    for row in data:
        if not isinstance(row, dict):
            raise MeasureError("応答の data の要素が object ではありません")
        index, embedding = row.get("index"), row.get("embedding")
        if not isinstance(index, int) or isinstance(index, bool):
            raise MeasureError("応答の index が整数ではありません")
        if not isinstance(embedding, list) or not all(map(is_number, embedding)):
            raise MeasureError("応答の embedding が数の配列ではありません")
        if len(embedding) != dim:
            raise MeasureError(
                f"応答の次元数が {len(embedding)} で、期待する {dim} と違います"
            )
        if not 0 <= index < len(ordered):
            raise MeasureError(f"応答の index {index} が範囲外です")
        if ordered[index] is not None:
            raise MeasureError(f"応答に重複する index {index} があります")
        ordered[index] = fingerprint_f32(embedding, "応答の embedding")
    if any(vector is None for vector in ordered):
        raise MeasureError("応答に欠落があります（ベクトルが返りませんでした）")
    return ordered[0]


# ---------------------------------------------------------------- 記録の JSON


def norm(vector: list) -> float:
    return math.sqrt(math.fsum(v * v for v in vector))


def new_document() -> dict:
    return {"format": FORMAT, "version": FORMAT_VERSION, "runs": []}


def validate_document(document, path: Path) -> list:
    """記録の形を確かめ、runs を返す。同じ provider の記録のモデル・接頭辞・次元数の一致も確かめる。"""
    where = f"{path}"
    if (
        not isinstance(document, dict)
        or document.get("format") != FORMAT
        or document.get("version") != FORMAT_VERSION
        or not isinstance(document.get("runs"), list)
    ):
        raise MeasureError(
            f"{where} は、この script の記録の形（format {FORMAT} の版 {FORMAT_VERSION}）ではありません"
        )
    identity = {}
    for number, run in enumerate(document["runs"], start=1):
        label = f"{where} の {number} 番目の記録"
        if not isinstance(run, dict):
            raise MeasureError(f"{label} が object ではありません")
        provider = run.get("provider")
        if not isinstance(provider, str) or provider not in PROFILES:
            raise MeasureError(f"{label} の provider {provider!r} が不明です")
        model, prefix, dim = run.get("model"), run.get("prefix"), run.get("dim")
        if not isinstance(model, str) or not isinstance(prefix, str):
            raise MeasureError(f"{label} の model・prefix が文字列ではありません")
        if not isinstance(dim, int) or isinstance(dim, bool) or dim <= 0:
            raise MeasureError(f"{label} の dim が正の整数ではありません")
        if not isinstance(run.get("measured_at"), str):
            raise MeasureError(f"{label} の measured_at が文字列ではありません")
        vectors = run.get("vectors")
        if not isinstance(vectors, list) or not vectors:
            raise MeasureError(f"{label} の vectors が空でない配列ではありません")
        for vector in vectors:
            if (
                not isinstance(vector, list)
                or len(vector) != dim
                or not all(map(is_number, vector))
            ):
                raise MeasureError(
                    f"{label} に、次元数 {dim} の数値ベクトルでないものがあります"
                )
            fingerprint_f32(vector, f"{label} のベクトル")
        current = (model, prefix, dim)
        first = identity.setdefault(provider, (current, number))
        if first[0] != current:
            raise MeasureError(
                f"{where} の provider {provider} の記録で、モデル・接頭辞・次元数が食い違います"
                f"（{first[1]} 番目: {first[0]!r}、{number} 番目: {current!r}）。"
                "別のモデルの測定は、別のファイルに記録してください"
            )
    return document["runs"]


def load_document(path: Path, missing_ok: bool) -> dict:
    if not path.exists():
        if missing_ok:
            return new_document()
        raise MeasureError(f"{path} がありません")
    try:
        text = path.read_text(encoding="utf-8")
    except (OSError, UnicodeDecodeError) as error:
        raise MeasureError(f"{path} を読めません: {error}") from None
    try:
        document = json.loads(text)
    except json.JSONDecodeError as error:
        raise MeasureError(
            f"{path} を JSON として読めません: {error}。測定値を消さないため、上書きしません"
        ) from None
    validate_document(document, path)
    return document


def write_document(path: Path, document: dict) -> None:
    """一時ファイルに書いて os.replace で置き換える（途中で失敗しても既存の記録を壊さない）。"""
    path.parent.mkdir(parents=True, exist_ok=True)
    handle = tempfile.NamedTemporaryFile(
        "w",
        encoding="utf-8",
        dir=path.parent,
        prefix=f".{path.name}.",
        suffix=".tmp",
        delete=False,
    )
    try:
        with handle:
            json.dump(document, handle, ensure_ascii=False, allow_nan=False)
            handle.write("\n")
            handle.flush()
            os.fsync(handle.fileno())
        os.replace(handle.name, path)
    except BaseException:
        try:
            os.unlink(handle.name)
        except FileNotFoundError:
            pass
        raise


# ---------------------------------------------------------------- measure / report


def load_matching_document(path: Path, provider: str) -> dict:
    profile = PROFILES[provider]
    document = load_document(path, missing_ok=True)
    for run in document["runs"]:
        if run["provider"] == provider and (
            run["model"],
            run["prefix"],
            run["dim"],
        ) != (
            profile.model,
            profile.prefix,
            profile.dim,
        ):
            raise MeasureError(
                f"{path} の provider {provider} の既存の記録は、モデル・接頭辞・次元数が今回と違います"
                f"（記録: {(run['model'], run['prefix'], run['dim'])!r}、今回: "
                f"{(profile.model, profile.prefix, profile.dim)!r}）。別のファイルに記録してください"
            )
    return document


def append_run(path: Path, provider: str, run: dict) -> int:
    # 置き換わる JSON ではなく、親ディレクトリの inode をロックする。
    # 測定自体は並行でき、同じディレクトリの保存だけを短時間直列化する。
    try:
        path.parent.mkdir(parents=True, exist_ok=True)
        directory = os.open(path.parent, os.O_RDONLY | os.O_DIRECTORY)
        try:
            fcntl.flock(directory, fcntl.LOCK_EX)
            document = load_matching_document(path, provider)
            document["runs"].append(run)
            write_document(path, document)
            return sum(1 for entry in document["runs"] if entry["provider"] == provider)
        finally:
            os.close(directory)
    except OSError as error:
        raise MeasureError(f"{path} に書けません: {error}") from None


def measure(provider: str, base_url: str, path: Path, environ, out) -> int:
    profile = PROFILES[provider]
    # 既存の記録を先に確かめる（壊れていれば、要求を送らずに失敗する）。
    load_matching_document(path, provider)
    api_key = None
    if provider == "openai":
        api_key = select_api_key(environ)
        check_api_key_shape(api_key)
    if is_loopback_url(base_url):
        check_resolves_to_loopback(base_url)
    opener = build_opener(base_url)
    url = f"{base_url}/v1/embeddings"
    payload = {
        "model": profile.model,
        "input": [profile.prefix + PROBE_TEXT],
        "encoding_format": "float",
    }
    measured_at = datetime.datetime.now(datetime.timezone.utc).isoformat(
        timespec="seconds"
    )
    vectors = []
    for number in range(1, VECTORS_PER_RUN + 1):
        try:
            body = post_embedding(opener, url, payload, api_key)
            vectors.append(parse_embedding(body, profile.dim))
        except MeasureError as error:
            raise MeasureError(
                f"{number} 回目の Embedding に失敗しました: {error}。記録は書いていません"
            ) from None
    runs = append_run(
        path,
        provider,
        {
            "provider": provider,
            "model": profile.model,
            "prefix": profile.prefix,
            "dim": profile.dim,
            "base_url": base_url,
            "measured_at": measured_at,
            "vectors": vectors,
        },
    )
    print(
        f"記録しました: provider {provider}・model {profile.model}・{VECTORS_PER_RUN} 本"
        f"（この provider の {runs} 回目の実行）→ {path}",
        file=out,
    )
    if needs_more_runs(provider, runs):
        print(
            f"続けて、{GUIDANCE}（{MIN_RUNS} 回以上）。"
            f"結果は `measure_fingerprint.py report {path}` で出せます",
            file=out,
        )
    return EXIT_OK


GUIDANCE = "ローカル推論サーバーを起動し直して、もう一度実行してください"


def needs_more_runs(provider: str, runs: int) -> bool:
    """実行の数が足りないか。回数を求めるのは local だけ（DES-004 §6.9）。"""
    return provider == "local" and runs < MIN_RUNS


def similarity_stats(vectors: list) -> tuple:
    """すべての組（i < j）のコサイン類似度の (最小値, 平均, 組の数)。"""
    units = []
    for vector in vectors:
        length = norm(vector)
        units.append([v / length for v in vector])
    smallest = math.inf
    values = []
    for i in range(len(units)):
        a = units[i]
        for j in range(i + 1, len(units)):
            value = math.fsum(x * y for x, y in zip(a, units[j]))
            values.append(value)
            if value < smallest:
                smallest = value
    if not values:
        return None, None, 0
    return smallest, math.fsum(values) / len(values), len(values)


def report(path: Path, out) -> int:
    document = load_document(path, missing_ok=False)
    runs = document["runs"]
    if not runs:
        raise MeasureError(
            f"{path} に記録がありません。先に measure を実行してください"
        )
    for provider in PROFILES:
        mine = [run for run in runs if run["provider"] == provider]
        if not mine:
            continue
        vectors = [
            fingerprint_f32(vector, "記録内のベクトル")
            for run in mine
            for vector in run["vectors"]
        ]
        smallest, mean, pairs = similarity_stats(vectors)
        first = mine[0]
        print(f"provider: {provider}", file=out)
        print(f"  model: {first['model']}", file=out)
        print(f"  接頭辞: {json.dumps(first['prefix'], ensure_ascii=False)}", file=out)
        print(f"  次元数: {first['dim']}", file=out)
        print(f"  実行の数: {len(mine)}", file=out)
        print(f"  ベクトルの数: {len(vectors)}", file=out)
        print(f"  組の数: {pairs}", file=out)
        if pairs:
            print(f"  コサイン類似度の最小値: {smallest:.12f}", file=out)
            print(f"  コサイン類似度の平均: {mean:.12f}", file=out)
        else:
            print(
                "  コサイン類似度: 組がありません（ベクトルが 1 本だけです）", file=out
            )
        if needs_more_runs(provider, len(mine)):
            print(
                f"  注意: 実行の数が {len(mine)} で、DES-004 §6.9 の {MIN_RUNS} 回以上に足りません。"
                f"{GUIDANCE}",
                file=out,
            )
    return EXIT_OK


# ---------------------------------------------------------------- 引数


def parse_args(argv):
    parser = argparse.ArgumentParser(
        description="モデルの指紋の揺れを測る（TBD-403 の材料）",
        epilog="終了コード: 0 = 成功、1 = 失敗（原因は標準エラー）、2 = 使い方の誤り",
    )
    sub = parser.add_subparsers(dest="command", required=True)
    measure_parser = sub.add_parser(
        "measure",
        help=f"動作テストの文を {VECTORS_PER_RUN} 回 Embedding し、JSON に追記する",
    )
    measure_parser.add_argument("--provider", required=True, choices=sorted(PROFILES))
    measure_parser.add_argument(
        "--base-url",
        help="接続先（既定: local は http://127.0.0.1:8080、openai は https://api.openai.com。"
        "local は loopback の http だけ、openai は https://api.openai.com だけ）",
    )
    measure_parser.add_argument("json", type=Path, help="記録を追記する JSON ファイル")
    report_parser = sub.add_parser(
        "report", help="provider ごとに、すべての組のコサイン類似度の最小値・平均を出す"
    )
    report_parser.add_argument("json", type=Path, help="measure が書いた JSON ファイル")
    args = parser.parse_args(argv)
    if args.command == "measure":
        url = args.base_url or PROFILES[args.provider].default_base_url
        try:
            args.base_url = validate_base_url(args.provider, url)
        except ValueError as error:
            parser.error(str(error))
    return args


def main(argv=None, environ=None, out=None, err=None) -> int:
    """environ は API キーを読む環境変数（テストのための注入口。省略時は os.environ）。"""
    out = out or sys.stdout
    err = err or sys.stderr
    environ = os.environ if environ is None else environ
    args = parse_args(argv)
    try:
        if args.command == "measure":
            return measure(
                args.provider, args.base_url, args.json.expanduser(), environ, out
            )
        return report(args.json.expanduser(), out)
    except MeasureError as error:
        print(f"失敗: {error}", file=err)
        return EXIT_FAIL


if __name__ == "__main__":
    sys.exit(main())
