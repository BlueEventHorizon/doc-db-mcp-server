#!/usr/bin/env python3
"""provider `local` のモデルのファイルを取得・照合する、準備の手順（APP-004 PRP-01〜04、DES-004 §4.4・§6.9・M-10）。

使い方:
    provision_models.py download <DIR>   無い・一致しないファイルだけを取得し、照合する
    provision_models.py verify <DIR>     取得せず、何も書かずに、全ファイルを照合する

取得するモデルと revision は、この script の固定の表 `MODELS` が正本である（DES-004 §6.9）。
ハッシュの期待値は Hugging Face Hub の tree の API から得る。LFS のファイルは `lfs.oid`（sha256）、
それ以外は `oid`（git の blob の sha1）。保存先の配置は Hugging Face のキャッシュと同じ
`<DIR>/models--{org}--{name}/snapshots/{revision}/{ファイル}` で、ローカル推論サーバーの
`--model-id` にこのディレクトリを指定する。

終了コード: 0 = すべて一致、1 = 無い・一致しない・取得に失敗・一覧に無いファイルがある、2 = 使い方の誤り。
Python の標準ライブラリだけで書く（PRP-04）。
"""

import argparse
import hashlib
import http.client
import json
import os
import re
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from dataclasses import dataclass
from pathlib import Path


@dataclass(frozen=True)
class Model:
    """取得するモデル 1 つ（Hub のリポジトリ・固定した revision・起動に必要なファイル）。"""

    repo: str
    revision: str
    files: tuple


# 取得するモデルと revision の正本（DES-004 §6.9）。ローカル推論サーバー 1.10.0 が起動に使うファイルだけ。
# 設定の local.model / revision / rerank_model / rerank_revision の既定値は、この表と同じ値にする。
MODELS = (
    Model(
        repo="cl-nagoya/ruri-v3-310m",
        revision="18b60fb8c2b9df296fb4212bb7d23ef94e579cd3",
        files=(
            "1_Pooling/config.json",
            "config.json",
            "config_sentence_transformers.json",
            "model.safetensors",
            "modules.json",
            "sentence_bert_config.json",
            "tokenizer.json",
        ),
    ),
    Model(
        repo="cl-nagoya/ruri-v3-reranker-310m",
        revision="bb46934ee9ed09f850b9fcff17501b3ef7ddb2b3",
        files=("config.json", "model.safetensors", "tokenizer.json"),
    ),
)

DEFAULT_HUB_URL = "https://huggingface.co"
LOOPBACK_HOSTS = ("127.0.0.1", "::1", "localhost")
USER_AGENT = "doc-db-provision-models/1"
TIMEOUT_SECONDS = 60
CHUNK_BYTES = 1024 * 1024
PROGRESS_INTERVAL_SECONDS = 2
PART_SUFFIX = ".part"


@dataclass(frozen=True)
class Expected:
    """ファイル 1 つの期待するハッシュ。algo は "sha256"（LFS）か "git-blob-sha1"（それ以外）。"""

    algo: str
    digest: str


@dataclass
class Failure:
    """照合・取得に失敗したファイル 1 つ。actual は実際の値、または取得の失敗の原因。"""

    model: Model
    path: str
    expected: str
    actual: str
    listing: bool = False  # 一覧から期待値を得られなかった（取得も照合もしていない）


class HubError(Exception):
    """Hub からの取得（一覧・ファイル）に失敗した。"""


def snapshot_dir(root: Path, model: Model) -> Path:
    org, name = model.repo.split("/", 1)
    return root / f"models--{org}--{name}" / "snapshots" / model.revision


def validate_hub_url(url: str) -> str:
    """接続先を確かめる。https 以外を許すのは、ホストが loopback のときだけ。"""
    parsed = urllib.parse.urlsplit(url)
    host = parsed.hostname or ""
    if parsed.scheme == "https" and host:
        pass
    elif parsed.scheme == "http" and host in LOOPBACK_HOSTS:
        pass
    else:
        raise ValueError(
            f"接続先 {url!r} は使えません。https か、ホストが loopback"
            f"（{' / '.join(LOOPBACK_HOSTS)}）の http に限ります"
        )
    if parsed.query or parsed.fragment:
        raise ValueError(f"接続先 {url!r} に query や fragment は付けられません")
    return url.rstrip("/")


def open_url(url: str):
    request = urllib.request.Request(url, headers={"User-Agent": USER_AGENT})
    try:
        return urllib.request.urlopen(request, timeout=TIMEOUT_SECONDS)
    except urllib.error.HTTPError as error:
        error.close()
        raise HubError(f"HTTP {error.code} {error.reason}（{url}）") from error
    except (urllib.error.URLError, OSError) as error:
        reason = getattr(error, "reason", error)
        raise HubError(f"接続できませんでした: {reason}（{url}）") from error
    except http.client.HTTPException as error:
        # 状態行・ヘッダーが壊れた応答（BadStatusLine 等）。OSError の子ではないので別に捕まえる
        raise HubError(f"応答を解釈できませんでした: {error!r}（{url}）") from error


def next_link(header: str):
    """Link ヘッダーから rel="next" の URL を取り出す。無ければ None。"""
    for part in (header or "").split(","):
        match = re.match(r"\s*<([^>]*)>\s*(.*)$", part)
        if match and re.search(r'rel\s*=\s*"?next"?', match.group(2)):
            return match.group(1)
    return None


def same_origin(a: str, b: str) -> bool:
    pa, pb = urllib.parse.urlsplit(a), urllib.parse.urlsplit(b)
    return (pa.scheme, pa.netloc) == (pb.scheme, pb.netloc)


def fetch_expected(hub: str, model: Model) -> dict:
    """tree の API（続きのページを含む）から、ファイルごとの期待値を得る。"""
    url = f"{hub}/api/models/{model.repo}/tree/{model.revision}?recursive=true"
    entries = {}
    seen = set()
    while url:
        if url in seen:
            raise HubError(f"一覧の続きのページが循環しています（{url}）")
        seen.add(url)
        with open_url(url) as response:
            try:
                body = response.read()
            except (OSError, http.client.HTTPException) as error:
                # 受信の途中の切断・timeout（IncompleteRead は OSError の子ではない）
                raise HubError(
                    f"一覧の受信の途中で失敗しました: {error!r}（{url}）"
                ) from error
            try:
                items = json.loads(body.decode("utf-8"))
            except (UnicodeDecodeError, json.JSONDecodeError) as error:
                raise HubError(
                    f"一覧の応答を解釈できません: {error}（{url}）"
                ) from error
            link = response.headers.get("Link")
        if not isinstance(items, list):
            raise HubError(f"一覧の応答が配列ではありません（{url}）")
        for item in items:
            if not isinstance(item, dict) or item.get("type") != "file":
                continue
            path = item.get("path")
            lfs = item.get("lfs")
            if isinstance(lfs, dict) and isinstance(lfs.get("oid"), str):
                entries[path] = Expected("sha256", lfs["oid"].lower())
            elif isinstance(item.get("oid"), str):
                entries[path] = Expected("git-blob-sha1", item["oid"].lower())
        following = next_link(link)
        if following is not None:
            following = urllib.parse.urljoin(url, following)
            if not same_origin(following, hub):
                raise HubError(
                    f"一覧の続きのページが別の接続先を指しています（{following}）"
                )
        url = following
    return entries


def compute(path: Path, algo: str) -> str:
    """ファイルのハッシュを、少しずつ読んで計算する（全体をメモリに載せない）。"""
    if algo == "sha256":
        digest = hashlib.sha256()
    elif algo == "git-blob-sha1":
        digest = hashlib.sha1()
        digest.update(b"blob " + str(path.stat().st_size).encode() + b"\0")
    else:
        raise ValueError(f"未知のハッシュの種類: {algo}")
    with path.open("rb") as handle:
        while chunk := handle.read(CHUNK_BYTES):
            digest.update(chunk)
    return digest.hexdigest()


def describe(expected: Expected) -> str:
    return f"{expected.algo}:{expected.digest}"


def check_file(path: Path, expected: Expected):
    """照合する。一致なら None、そうでなければ実際の値（無い・読めないときは理由）を返す。"""
    if not path.is_file():
        return "ファイルが無い"
    try:
        actual = compute(path, expected.algo)
    except OSError as error:
        return f"読めない: {error}"
    if actual == expected.digest:
        return None
    return f"{expected.algo}:{actual}"


def show_progress(out, name: str, received: int, total: int, done: bool) -> None:
    size = f"{received:,} バイト"
    if 0 < total and received <= total:
        size = f"{received:,} / {total:,} バイト ({100 * received // total}%)"
    phase = "受信完了・照合中" if done else "受信中"
    print(f"{phase}: {name} — {size}", file=out, flush=True)


def download_file(hub: str, model: Model, name: str, part: Path, progress) -> None:
    """`{hub}/{repo}/resolve/{revision}/{ファイル}` を `.part` に書く（リダイレクトは urllib のとおり追う）。"""
    quoted = urllib.parse.quote(name)
    url = f"{hub}/{model.repo}/resolve/{model.revision}/{quoted}"
    part.parent.mkdir(parents=True, exist_ok=True)
    received = 0
    with open_url(url) as response, part.open("wb") as handle:
        try:
            total = int(response.headers.get("Content-Length", "0"))
        except ValueError:
            total = 0
        if response.chunked:
            total = 0
        last_update = time.monotonic()
        try:
            while chunk := response.read(CHUNK_BYTES):
                handle.write(chunk)
                received += len(chunk)
                now = time.monotonic()
                if now - last_update >= PROGRESS_INTERVAL_SECONDS:
                    show_progress(progress, name, received, total, done=False)
                    last_update = now
        except (OSError, http.client.HTTPException) as error:
            # chunked の応答の途中の切断は IncompleteRead（OSError の子ではない）になる
            raise HubError(f"受信の途中で失敗しました: {error!r}（{url}）") from error
        if received < total:
            raise HubError(
                f"受信の途中で失敗しました: {received} / {total} バイト（{url}）"
            )
    show_progress(progress, name, received, total, done=True)


def remove_quietly(path: Path) -> None:
    try:
        path.unlink()
    except FileNotFoundError:
        pass


def provision(
    hub: str, model: Model, expected: dict, root: Path, fetch: bool, out, progress
) -> list:
    """1 つのモデルを照合する（fetch なら、無い・一致しないファイルを取得し直す）。失敗の一覧を返す。"""
    failures = []
    base = snapshot_dir(root, model)
    for name in model.files:
        want = expected[name]
        target = base / name
        mismatch = check_file(target, want)
        if mismatch is None:
            print(f"一致: {model.repo}@{model.revision} {name}", file=out)
            continue
        if not fetch:
            failures.append(Failure(model, name, describe(want), mismatch))
            continue
        part = target.with_name(target.name + PART_SUFFIX)
        remove_quietly(part)
        # 取得し直せなかったとき、一致しない古いファイルが正式な名前で残ることを報告に書く
        kept = (
            "（正式な名前の一致しないファイルは、そのまま残っています）"
            if target.exists()
            else ""
        )
        print(f"取得: {model.repo}@{model.revision} {name}", file=out, flush=True)
        try:
            download_file(hub, model, name, part, progress)
        except (HubError, OSError) as error:
            remove_quietly(part)
            failures.append(
                Failure(model, name, describe(want), f"取得の失敗: {error}{kept}")
            )
            continue
        got = check_file(part, want)
        if got is not None:
            remove_quietly(part)
            failures.append(
                Failure(
                    model,
                    name,
                    describe(want),
                    f"取得したファイルが一致しない: {got}{kept}",
                )
            )
            continue
        try:
            os.replace(part, target)
        except OSError as error:
            remove_quietly(part)
            failures.append(
                Failure(model, name, describe(want), f"正式な名前に置けない: {error}")
            )
            continue
        print(f"一致: {model.repo}@{model.revision} {name}（取得した）", file=out)
    return failures


def report(failures: list, command: str, err) -> None:
    """失敗を、起きたことのとおりに報告する（M-10）。一覧の失敗と、ファイルの失敗で書き分ける。"""
    if any(failure.listing for failure in failures):
        print(
            "失敗: Hub のファイルの一覧から期待値を得られませんでした。"
            "どのファイルも取得・照合していません。",
            file=err,
        )
        for failure in failures:
            print(
                f"- {failure.model.repo}@{failure.model.revision} {failure.path}",
                file=err,
            )
            print(f"  原因: {failure.actual}", file=err)
        print("原因を直してから、もう一度実行してください。", file=err)
        return
    print(
        f"失敗: {len(failures)} 件のファイルが、無い・一致しない・取得できない状態です。",
        file=err,
    )
    for failure in failures:
        print(
            f"- ファイル: {failure.model.repo}@{failure.model.revision} {failure.path}",
            file=err,
        )
        print(f"  期待値: {failure.expected}", file=err)
        print(f"  実際の値: {failure.actual}", file=err)
    if command == "download":
        print(
            "取得したファイルのうち一致しないものは、正式な名前で置いていません。",
            file=err,
        )
    else:
        print("verify は、何も取得・変更していません。", file=err)
    print(
        "`provision_models.py download <DIR>` を再実行すれば、一致するファイルを除いて取得し直せます。",
        file=err,
    )


def run(command: str, root: Path, hub: str, out, err) -> int:
    expected_by_model = {}
    failures = []
    for model in MODELS:
        if command == "download":
            print(f"取得対象を確認中: {model.repo}", file=err, flush=True)
        try:
            entries = fetch_expected(hub, model)
        except HubError as error:
            failures.append(
                Failure(
                    model,
                    "（ファイルの一覧）",
                    "",
                    f"一覧の取得の失敗: {error}",
                    listing=True,
                )
            )
            continue
        missing = [name for name in model.files if name not in entries]
        for name in missing:
            failures.append(
                Failure(model, name, "", "Hub のファイルの一覧に無い", listing=True)
            )
        if not missing:
            expected_by_model[model] = {name: entries[name] for name in model.files}
    if failures:
        # 期待値が決まらないファイルがあるうちは、取得も照合もしない（DES-004 §4.4）。
        report(failures, command, err)
        return 1
    for model in MODELS:
        failures += provision(
            hub, model, expected_by_model[model], root, command == "download", out, err
        )
    if failures:
        report(failures, command, err)
        return 1
    print("すべてのファイルが一致しました。", file=out)
    for model in MODELS:
        print(f"{model.repo}: {snapshot_dir(root, model)}", file=out)
    return 0


def parse_args(argv):
    common = argparse.ArgumentParser(add_help=False)
    common.add_argument(
        "dir",
        nargs="?",
        type=Path,
        default=Path("~/.doc-db/models"),
        help="モデルを置くディレクトリ（既定 ~/.doc-db/models）",
    )
    common.add_argument(
        "--hub-url",
        default=DEFAULT_HUB_URL,
        help="Hugging Face Hub の接続先（既定 https://huggingface.co。https 以外は loopback のホストだけ）",
    )
    parser = argparse.ArgumentParser(
        description="provider local のモデルのファイルを取得・照合する（準備の手順）"
    )
    sub = parser.add_subparsers(dest="command", required=True)
    sub.add_parser(
        "download",
        parents=[common],
        help="無い・一致しないファイルだけを取得し、照合する",
    )
    sub.add_parser(
        "verify", parents=[common], help="取得せずに照合する（何も書かない）"
    )
    args = parser.parse_args(argv)
    try:
        args.hub_url = validate_hub_url(args.hub_url)
    except ValueError as error:
        parser.error(str(error))
    return args


def main(argv=None, out=None, err=None) -> int:
    out = out or sys.stdout
    err = err or sys.stderr
    args = parse_args(argv)
    return run(args.command, args.dir.expanduser(), args.hub_url, out, err)


if __name__ == "__main__":
    sys.exit(main())
