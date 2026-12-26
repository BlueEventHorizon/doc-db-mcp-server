# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## プロジェクト概要

Markdown ドキュメントの **ハイブリッド検索 MCP サーバー**（Rust / SQLite / Embedding + BM25 + 全文 GREP + Rerank）。推論には OpenAI またはローカル TEI を使う。
Streamable HTTP transport で MCP 2025-03 プロトコルを話す。単一バイナリで配布し、
Homebrew 自家 tap (`blueeventhorizon/doc-db`) からインストールする。

**canonical version は `VERSION` ファイル**。`CHANGELOG.md` の最新見出しがこれと一致する必要がある。
現バージョンは常に `cat VERSION` で確認する（会話中に古い値を口述しない）。

## よく使うコマンド

ビルド・テスト・検証は `Makefile` の target を使う。

`dprint.jsonc` がプロジェクトルートにある。コミット前に `dprint fmt` を必ず走らせる
（未整形のまま commit すると他人の fmt commit で無関係 diff が混入する）。

## アーキテクチャの要点

### 二層検索 (PHIL-01)

本サーバーは「関連候補を **取りこぼしなく** 返す」に責任を持ち、
本文の最終判定は **上位 AI agent 側**に委ねる二層構成。

- **Layer 1（本サーバー）**: Embedding + BM25 + GREP を並列実行し **over-recall** な候補プールを返す
- **Layer 2（AI agent）**: `origin_signals` / `heading_path` / 本文で最終判定

LLM Rerank は **ranking 最適化オプション**であり、recall を広げる手段ではない (PHIL-02)。
検索結果の各 chunk には必ず `origin_signals: ["emb","lex","grep"]` が付き、どの signal で拾われたかが分かる (QRY-OUT-03)。

### レイヤー方向

上位のみが下位を参照する。循環依存なし。

`cmd/docdb` と `internal` は互換性比較用の Go 実装。Rust の MCP 統合テストは `rust/tests.rs` にある。

### データモデルの中核概念

- **KEY**: インデックスの名前空間（例: `myrepo-specs` / `myrepo-rules`）。opaque な文字列
- **series**: 同一 KEY 内の複数バージョン識別子。**Git branch 名がそのまま入る想定**
- **path**: `upsert_documents` 時に指定する文書の識別子（相対パス）
- **record**: `(key, path, content_hash)` で 1 意。`series_keys` に紐づく series リストを持つ

### ハッシュベース dedup (DIF-02) — 不変条件

**同一 `key + path` で内容が SHA-256 一致するファイルは Embedding を再計算しない。**
既存 record の `series_keys` に新 series を追記して skip 扱いする。

このため同じ provider の DB で branch を切り替えて再 upsert しても、内容不変ならば Embedding を再実行しない。OpenAI を使う場合は API 課金も発生しない。
テストで常時検証されている:

- `internal/store/store_test.go::TestAppendAndCleanSeries_DIF02` — Store 層の series 追記 + 空 record 物理削除
- `internal/mcp/mcp_test.go::TestUpsert_DIF02_SameHashSkips` — MCP handler 層の skip + series_keys 両紐付き
- `internal/mcp/upsert_integration_test.go::TestUpsertIntegration_DIF02_DoesNotCallEmbedder` — Embedder spy で API 呼び出しゼロを保証

**この不変条件を壊す変更は必ずテストが落ちる**。逆に言えばこれらのテストは常に緑を保つ必要がある。

### 3 signal 検索モード

`query` の `mode` のデフォルトは `all`。`all` である背景は PHIL-01（recall 優先）。変更する際は要件書 APP-001 に立ち返る。

## 設定と起動

- **設定ファイル**: `~/.doc-db/doc-db.yaml`（固定パス、Rust 版では初回起動または `provider set` で未配置なら自動作成。不正な既存設定は fail-fast = CFG-01 / CFG-03）
- **推論**: `provider.select: openai | local | auto`（既定 `auto`）。起動時に決定し、`openai` では OpenAI API、`local` では取得済みモデル（既定 `~/.doc-db/models/`）から doc-db がローカル TEI の子プロセスを起動する。DB は provider ごとに分ける
- **API キー**: OpenAI を使う場合だけ `OPENAI_API_DOCDB_KEY`（未設定なら `OPENAI_API_KEY`）環境変数で渡す。YAML には書かない
- **サンプル**: `doc-db.yaml.example`（同梱、Formula が `share/doc-db/` にインストール）
- **db_path**: `~/` プレフィックスは v0.1.10+ で `$HOME` に展開される

## リリースワークフロー（毎バージョン必須）

手順は `release-doc-db` スキル（`.claude/skills/release-doc-db/SKILL.md`）にある。リリースに関わる作業（version bump、tag、Formula の `revision:` / Bottle）の前に必ず読む。**現在どの段階にいるかを常に把握し、次の段階を能動的に提案する**こと。

- `revision:` が未確定（40 桁の 0）の main は単独で push しない。タグと同時に `git push --atomic origin main vX.Y.Z` で公開する
- 公開済みの tag は付け替えない（`--amend` + `git tag -f` をしない）。Release の同名の添付は無断で差し替えない

## `.claude/skills/` の構成

このリポジトリには 10 の SKILL がある。**doc-db を使う側** (`update-db-*` / `query-db-*` /
`delete-db-series` / `manage-db-indexes` / `build-doc-db` / `query-doc-db`) と
**doc-db を配布する側** (`setup-homebrew-formula` / `release-doc-db`) が同居している。

doc-db を使う側の SKILL は **doc-db サーバの HTTP エンドポイント
(`http://localhost:<port>/mcp`) を Python stdlib のみで直接叩く**（v0.1.11+）。
Claude Code の MCP 登録は不要。他プロジェクトへディレクトリを rsync すれば単独で動く設計。

`build-doc-db` / `query-doc-db` は `.doc_structure.yaml` に依らない**汎用文書の格納・検索**
（KEY 固定 `generic-docs`・series 固定 `main` のプロジェクト横断グローバル格納庫）。
`sync_documents` の desired-state 特性で前回格納分が切り離されないよう、登録済み一覧を
`~/.doc-db/skill-manifests/<key>.<series>.<digest>.json` の manifest に永続化し、毎回 manifest 全体を同期する。

- **`docdb_client.py`**（8 SKILL に同梱。うち 7 本は同一で、`manage-db-indexes` はインデックス管理用コマンドも持つ）: MCP Streamable HTTP handshake を stdlib のみで実装。
  `sync`（v0.2.0+ 推奨）は desired-state 同期を 1 回投入 + `get_sync_status` ポーリングで進捗を
  stderr に表示（削除ファイルにも追従）。`upsert`（旧方式、削除非追従）は 30 件バッチで残置
- **`resolve_docs.py`** (5 SKILL に同一コピー): `.doc_structure.yaml` v3.0 を stdlib のみでパース。
  forge の `resolve_doc_structure.py::parse_config` 互換の行ベース YAML parser を内蔵

**依存**: Python 3.9+ stdlib のみ。**PyYAML など外部パッケージを追加しない**（プロジェクト方針）。

将来は forge に統合予定（現状は本プロジェクト内で自己完結）。

## 参照すべき仕様書

コード改変前に該当する設計書を必ず読む（recall 優先の設計思想があるため、要件と設計を跨いでいる）:

| 変更対象                                                | 参照                                                                            |
| ------------------------------------------------------- | ------------------------------------------------------------------------------- |
| MCP tool の入出力 / 3 signal の挙動                     | `docs/specs/base/design/DES-001`                                                |
| 要件レベルの ID (FNC / DIF / QRY / GRP / ALL / PHIL 等) | `docs/specs/base/requirements/APP-001`                                          |
| Homebrew Formula / インストール手順                     | `docs/specs/install/design/DES-002` / `docs/specs/install/requirements/APP-002` |
| AI agent から doc-db を使う実装ガイド                   | `docs/AI_INTEGRATION_GUIDE.md`                                                  |

## 避けるべきこと

- **`revision:` を手動更新し忘れる**: bump commit で 40 桁 0 に戻さないと、次リリース後に古い commit を指し続ける
- **PyYAML など外部 Python 依存の追加**: SKILL 群は stdlib のみで動く前提。Ruby / Go 側の依存追加は別議論
- **silent failure**: エラー catch 後の continue / 空値 fallback は必ず log + caller 伝播（feedback rule）
- **DIF-02 の不変条件を壊す変更**: 上記 3 テストが必ず落ちる。逆にこれらのテストを緑に保つよう実装する
- **`.doc_structure.yaml` を PyYAML で読む前提のコード**: forge の行ベース parser 互換の実装を維持する
