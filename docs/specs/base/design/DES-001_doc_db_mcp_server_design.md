---
doc_link_id: dl-1k1nt8
---

# DES-001 doc-db MCP Server 設計書 <!-- dl-n43nhd -->

## メタデータ <!-- dl-2scaaw -->

| 項目     | 値         |
| -------- | ---------- |
| 設計ID   | DES-001    |
| 関連要件 | APP-001    |
| 作成日   | 2026-06-20 |

## 1. 概要 <!-- dl-pfcf8y -->

**製品は Rust 版（`rust/`）である。Go 実装（`cmd/docdb`・`internal/`）は、移植前の参照実装として凍結されており、比較用のテストだけが残る（`make test-go`）。** Rust 版のモジュール対応は [README のレイヤー構成](../../../../ja/README.ja.md#レイヤー構成) を参照する。本文の Go のパッケージ名・型名・関数名は、移植前の参照実装での名称であり、Rust 版では対応する `rust/` のモジュールに読み替える。MCP ツールと SQLite のデータ形式は Rust 版でも引き継ぐ。

Rust 版の待受は IPv4 ループバックに限定する。MCP の Host はループバック用の値のみを受け付け、Origin 付きリクエストは拒否する。文書 URL 取得は各接続で DNS 応答を検証し、その応答だけを接続候補にする。リダイレクト先も検証し、本文の上限は 10 MiB とする。既存の `fetcher.allow_private` を明示的に有効にするとプライベート IP も取得できる。

Markdown テキストのハイブリッド検索（ベクトル + BM25 + 全文 GREP + Rerank）を提供する汎用 MCP サーバー。Rust で実装し、SQLite を同梱するシングルバイナリとして配布する（Homebrew）。Streamable HTTP transport で MCP を提供し、起動時に選んだ OpenAI またはローカル TEI に HTTP で推論を要求する。図や §2〜§4・§8 の `go-sdk`・`modernc`・`internal/...` などの Go 由来の名称は、上記の参照実装の名称である。

**Streamable HTTP 採用理由**: MCP go-sdk の標準 transport であり、SSE と比較して双方向ストリーミングに適している。SSE transport は go-sdk のサポートが限定的（サーバー送信専用）であり、ツール呼び出しの応答返却が煩雑になる。Streamable HTTP は MCP 2025-03 仕様で推奨される transport であり、将来互換性の観点からも採用する（PRE-02/NFR-03）。

Rust 版の推論経路、モデル準備と測定の詳細契約は [DES-004][des-004] を参照する。Go 参照実装の `internal/` にはローカル推論経路を追加しない。

## 2. アーキテクチャ概要 <!-- dl-k8myz0 -->

### 2.1 二層検索アーキテクチャ (PHIL-01 / PHIL-02) <!-- dl-1yw8ar -->

本サーバーは APP-001 PHIL-01 で定義される**二層検索アーキテクチャ**を実装する:

- **Layer 1 (本サーバー)**: Embedding + BM25 + 全文 GREP の 3 signal を並列実行し、
  各 signal の上位候補を合算した「取りこぼし無き候補プール」を返す。
  signal は互いに異なる種類の miss を補完する関係であり、いずれも代替できない。
- **Layer 2 (呼び出し側 AI agent)**: 返ってきた候補プールの本文を読んで関連性を
  判断する。本サーバーは関与しない。

Rerank は Layer 1 内部の ranking 最適化オプションであり、recall を広げる
手段ではない。Rerank 未使用時も 3 signal の併用結果が返る (PHIL-02)。

```mermaid
flowchart TB
    Client["MCP クライアント\n(Claude Code 等)\n= Layer 2 AI agent"]
    Server["MCP Server\n(go-sdk / Streamable HTTP)"]
    Tools["Tool Handlers\nupsert / delete / query / trash\nsync / schedule"]
    Chunker["Chunker\nMarkdown → Chunks"]
    Embedder["Embedder\nOpenAI / ローカル TEI"]
    Fetcher["Fetcher\nURL → Content"]
    SearchEmb["emb signal\n(vector)"]
    SearchLex["lex signal\n(BM25)"]
    SearchGrep["grep signal\n(literal)"]
    Rerank["Rerank\n(optional)"]
    Merge["Candidate Merge\norigin_signals 記録"]
    Store["Store\nSQLite (modernc)\npending_deletions / keys.trashed_at 含む"]
    Trash["Trash Worker\nゴミ箱投入 KEY・orphan record の\n自動最終処分（定期実行）"]
    Sweep["起動時スイープ\n削除予約の物理削除"]

    Client <-->|"Streamable HTTP"| Server
    Server --> Tools
    Tools --> Chunker
    Tools --> Embedder
    Tools --> Fetcher
    Tools --> SearchEmb & SearchLex & SearchGrep
    SearchEmb & SearchLex & SearchGrep --> Merge
    Merge -.->|"mode=rerank のみ"| Rerank
    Embedder -->|"embedding vectors"| Store
    Fetcher -->|"raw content"| Chunker
    SearchEmb & SearchLex & SearchGrep --> Store
    Trash --> Store
    Sweep --> Store
```

### レイヤー構成と依存方向 <!-- dl-xtkxbq -->

Rust 版（`rust/`）の依存方向。矢印の先が参照される側である（各 `.rs` の `use crate::…` から確認した）。

```
main.rs     → server, config, provider_cli, startup（`mod` で全モジュールを束ねる）
server.rs   → search, network, store, chunker, config, original
search.rs   → network, store, config
original.rs → network, store, chunker
network.rs  → store, config, tei, startup
tei.rs      → config, startup
store.rs    → chunker
provider_cli.rs → config
chunker.rs, config.rs, startup.rs → （内部モジュールへの依存なし）
```

上位レイヤーのみが下位を参照する。循環依存は禁止。Go 参照実装の依存方向（`cmd/` → `internal/mcp` → `internal/store` ほか）は、§3.1 の対応表で Rust 版のモジュールに対応づける。

## 3. モジュール設計 <!-- dl-6fp3wq -->

### 3.1 パッケージ一覧 <!-- dl-qz47cg -->

本文の Go のパッケージ名・型名・関数名は、次の表で Rust 版のモジュールに読み替える。Go 参照実装にあって Rust 版で担当が移ったもの（KEY 単位排他、自動最終処分、Embedding の接続先の選択）は、備考に示す。

| Rust 版のモジュール                       | 責務                                                                                              | Go 参照実装の対応                                                   | 備考                                                                                                                 |
| ----------------------------------------- | ------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------- |
| `rust/main.rs`                            | CLI・設定読み込み・MCP 待受・起動時スイープ・定期回収の起動                                       | `cmd/docdb`                                                         | 自動最終処分の定期実行（`trash.interval_seconds`）はここのタスクが担う                                               |
| `rust/server.rs`                          | MCP ツールハンドラ・同期ジョブ状態管理・KEY 単位排他（`key_lock`）・自動最終処分の実行（`sweep`） | `internal/mcp`、`internal/trash`、`internal/store` の `WithKeyLock` | Go では `store` にあった KEY 単位排他は、Rust では `server.rs` にある                                                |
| `rust/store.rs`                           | SQLite の読み書き・トランザクション・削除予約の記録と回収                                         | `internal/store`                                                    | 書き込みは `AsyncMutex<Connection>` で直列化し、読み取りは接続プールで並行する（§4.2）                               |
| `rust/chunker.rs`                         | Markdown を見出し境界でチャンク分割                                                               | `internal/chunker`                                                  |                                                                                                                      |
| `rust/network.rs`                         | 推論窓口（`Inference`: Embedding と Rerank）・URL 取得・`local_path` の読み取り                   | `internal/embedder`、`internal/reranker`、`internal/fetcher`        | Rerank は `Reranker::Llm`（OpenAI）と `Reranker::CrossEncoder`（ローカル TEI）。provider の詳細は [DES-004][des-004] |
| `rust/search.rs`                          | 3 signal 検索（emb / BM25 lex / 全文 GREP）・候補 merge・Rerank の呼び出し                        | `internal/search`                                                   |                                                                                                                      |
| `rust/original.rs`                        | `local_path` 文書の原本を、検索時に読む                                                           | （Go 参照実装に無い）                                               | ローカル推論とあわせて追加                                                                                           |
| `rust/tei.rs`                             | ローカル TEI の子プロセスの起動と停止                                                             | （Go 参照実装に無い）                                               | [DES-004][des-004]                                                                                                   |
| `rust/config.rs`                          | YAML 設定の読み込みと検証                                                                         | `internal/config`                                                   |                                                                                                                      |
| `rust/provider_cli.rs`、`rust/startup.rs` | `provider get/set`、起動の進捗通知                                                                | （Go 参照実装に無い）                                               | ローカル推論とあわせて追加                                                                                           |

次の表は、Go 参照実装の構成である。

| パッケージ          | 責務                                                                                                                                                                   | 主な依存                                                                                         |
| ------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------ |
| `cmd/docdb`         | エントリポイント・設定読み込み・起動時スイープ実行（§8.5）・ジョブ用 root context の生成保持（§5.4）・サーバー起動                                                     | `internal/mcp`, `internal/store`, `internal/trash`                                               |
| `internal/mcp`      | MCP ツールハンドラ（upsert/delete/query/trash_index/list_trashed_indexes/restore_index/sync/schedule）・同期ジョブ状態管理                                             | `internal/store`, `internal/search`, `internal/chunker`, `internal/embedder`, `internal/fetcher` |
| `internal/store`    | SQLite の読み書き・トランザクション管理・KEY 単位排他（`WithKeyLock`、§4.3）・削除予約の記録と回収（§4.5）                                                             | `modernc.org/sqlite`                                                                             |
| `internal/chunker`  | Markdown を見出し境界でチャンク分割                                                                                                                                    | （外部依存なし）                                                                                 |
| `internal/embedder` | OpenAI Embedding API 呼び出し                                                                                                                                          | `net/http`                                                                                       |
| `internal/fetcher`  | HTTP/HTTPS URL からコンテンツ取得                                                                                                                                      | `net/http`                                                                                       |
| `internal/search`   | 3 signal 並列検索（emb / BM25 lex / 全文 GREP）・候補 merge・LLM Rerank（オプション）                                                                                  | `internal/store`                                                                                 |
| `internal/reranker` | OpenAI Chat Completions による LLM Rerank（PHIL-02: オプション）                                                                                                       | `internal/search`（interface 実装）                                                              |
| `internal/trash`    | ゴミ箱投入済み KEY・orphan record（`pending_deletions`）の自動最終処分ワーカー（定期実行。KEY 削除は `WithKeyLock` 経由、§4.3。旧 `internal/expiry`（TTL/LRU）を置換） | `internal/store`                                                                                 |

### 3.2 主要な型関係 <!-- dl-3t4e84 -->

```mermaid
classDiagram
    class Server {
        +Run(ctx) error
    }
    class UpsertHandler {
        +Handle(ctx, req) UpsertResult
    }
    class DeleteHandler {
        +Handle(ctx, req) DeleteResult
    }
    class QueryHandler {
        +Handle(ctx, req) QueryResult
    }
    class TrashHandler {
        +HandleTrashIndex(ctx, req) TrashIndexResult
        +HandleListTrashedIndexes(ctx, req) ListTrashedIndexesResult
        +HandleRestoreIndex(ctx, req) RestoreIndexResult
    }
    class Store {
        +UpsertRecord(ctx, rec) (int64, error)
        +DeleteSeries(ctx, key, series, paths) error
        +GetChunksForSearch(ctx, key, series) []Chunk
        +ListKeys(ctx) []KeyInfo
        +DeleteKey(ctx, key) error
        +TouchKey(ctx, key) error
        +WithKeyLock(ctx, key, fn) error
        +DetachSeriesFromPath(ctx, key, series, path) (bool, error)
        +TrashKey(ctx, key) (trashedAt string, error)
        +RestoreKey(ctx, key) error
        +ListTrashedKeys(ctx) []TrashedKeyInfo
        +IsTrashed(ctx, key) (bool, error)
        +ListPendingDeletionsOlderThan(ctx, cutoff) []PendingDeletionEntry
        +SweepOnePendingDeletion(ctx, entry) error
    }
    class Chunker {
        +Split(path, content) ([]Chunk, error)
    }
    class Embedder {
        +Embed(ctx, texts) []Vector
    }
    class Fetcher {
        +Fetch(ctx, url) string
    }
    class SearchPipeline {
        +Run(ctx, key, series, query, mode, topN) []SearchResult
    }
    class TrashWorker {
        +Start(ctx)
    }

    Server --> UpsertHandler
    Server --> DeleteHandler
    Server --> QueryHandler
    Server --> TrashHandler
    TrashHandler --> Store
    UpsertHandler --> Chunker
    UpsertHandler --> Embedder
    UpsertHandler --> Fetcher
    UpsertHandler --> Store
    DeleteHandler --> Store
    QueryHandler --> SearchPipeline
    SearchPipeline --> Store
    TrashWorker --> Store
```

**型定義**:

- `KeyInfo`: `ListKeys` の戻り値要素。`key string`・`series []string`・`doc_count int`・`chunk_count int`・`last_updated_at string`・`last_accessed_at string` を含む。MNG-01「KEY・series 一覧・ドキュメント数・chunk 数・最終更新日時・最終アクセス日時を取得できること」に対応する（ゴミ箱投入済み KEY は結果から除外する。FNC-007 TRS-04）。`series` は `series_keys JOIN records` の `DISTINCT`（`fetchSeriesForKey`）であり、record の紐付きが残っていない series は現れない（この帰結として生じる「未同期」と「同期済みだが空」の区別不能性は §4.5 参照）。紐づく series が 0 件の KEY では `fetchSeriesForKey` が nil slice を返すため、`list_indexes` の JSON 応答では `series` が `null` になる（Go の nil slice の直列化。空一覧 `[]` と同義であり、意味の異なる状態を表すものではない。Issue #8）。旧 `expiry_policy` フィールドは TTL/LRU 廃止（FNC-007）に伴い削除した。
- `TrashedKeyInfo`: `ListTrashedKeys` の戻り値要素。`key string`・`trashed_at string` を含む。自動最終処分までの残り時間は `trashed_at` と設定値 `trash.retention_days`（§9.2）から呼び出し元が算出する（Store 層は判定を持たず事実のみを返す方針。ADR-003）。
- `PendingDeletionEntry`: `ListPendingDeletionsOlderThan` の戻り値要素。`key string`・`series string`・`path string`・`marked_at string` を含む。

## 4. データモデル <!-- dl-rzy9af -->

### 4.1 SQLite スキーマ <!-- dl-ntx77e -->

```sql
-- インデックスキー管理
CREATE TABLE keys (
    key             TEXT PRIMARY KEY,
    doc_count       INTEGER NOT NULL DEFAULT 0,
    last_accessed_at TEXT NOT NULL,  -- RFC3339
    last_updated_at  TEXT NOT NULL,
    trashed_at      TEXT             -- RFC3339, NULL = Active（ゴミ箱未投入）。FNC-007
);
-- 旧 expiry_policy TEXT カラム（TTL/LRU 廃止に伴い FNC-007 で撤去。Rust 版のスキーマ `rust/schema.sql` は、
-- Go 製 DB との互換のため `expiry_policy` 列を残している（読み書きしない）。既存 DB へは
-- `ALTER TABLE keys ADD COLUMN trashed_at TEXT` を起動時マイグレーションで追加する。§13 参照）

-- embedding record（key + file_id ごとにコンテンツ1バージョン。file_id は旧版の列名 path。FID-01・FID-03）
CREATE TABLE records (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    key             TEXT NOT NULL,
    file_id         TEXT NOT NULL,   -- 文書の識別子（FID-01）。API の別名は path
    content_hash    TEXT NOT NULL,   -- SHA-256 hex
    created_at      TEXT NOT NULL,
    updated_at      TEXT NOT NULL,
    local_path      TEXT,            -- 実ファイルの場所（SRC-01）。NULL = 実ファイルが無い登録（content / url）と、旧版の登録。最後に登録した場所で、series の指定が無い検索が使う（SRC-05）
    chunk_size      INTEGER,         -- 登録時のチャンク分割の最大文字数（SRC-07）。本文の復元の再分割に使う。NULL = 旧版の登録（現在の設定を使う）
    UNIQUE(key, file_id, content_hash)
);

-- series_keys（record と series の多対多）
CREATE TABLE series_keys (
    record_id INTEGER NOT NULL REFERENCES records(id) ON DELETE CASCADE,
    series    TEXT NOT NULL,
    local_path TEXT,                 -- この series の実ファイルの場所（SRC-05）。実ファイルを指す record だけが持つ
    PRIMARY KEY (record_id, series)
);

-- チャンク（見出し境界で分割されたテキスト）
CREATE TABLE chunks (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    record_id    INTEGER NOT NULL REFERENCES records(id) ON DELETE CASCADE,
    chunk_index  INTEGER NOT NULL,
    heading_path TEXT NOT NULL,  -- "# A > ## B > ### C"
    text         TEXT NOT NULL,  -- 本文。records.local_path が NULL の文書だけが持つ。local_path の文書は空文字（SRC-01）
    chunk_hash   TEXT            -- 本文の SHA-256 hex（SRC-03）。旧版の登録には無い
);

-- 埋め込みベクトル（BLOB: float32 配列をリトルエンディアンでシリアライズ）
-- dim カラム: 行ごとにベクトル次元数を記録する。起動時に SELECT DISTINCT dim FROM embeddings を実行し、
-- 結果が embedding.dim と異なる場合は「モデル変更後の DB 再構築が必要」として fail-fast する。
CREATE TABLE embeddings (
    chunk_id  INTEGER PRIMARY KEY REFERENCES chunks(id) ON DELETE CASCADE,
    vector    BLOB NOT NULL,
    dim       INTEGER NOT NULL
);

-- 削除予約（sync_documents / schedule_delete_series が記録し、起動時スイープと
-- internal/trash.Worker の定期実行が回収する。§4.5 / §8.5）
-- file_id = '' は「series 全体の削除予約」を表すセンチネル。SQLite の PRIMARY KEY は NULL の
-- 重複を許容してしまうため、NULL ではなく空文字列で series 全体 / 特定 file_id を区別する。
CREATE TABLE pending_deletions (
    key       TEXT NOT NULL,
    series    TEXT NOT NULL,
    file_id   TEXT NOT NULL DEFAULT '',
    marked_at TEXT NOT NULL,
    PRIMARY KEY (key, series, file_id)
);

-- bm25_stats / bm25_df は廃止された（v0.1.2 で削除）。
-- BM25 の TF/DF は事前集計テーブルを持たず、query 時に substring match で都度計算する
-- 方式に変更されている（reference doc-db SKILL と同方式）。詳細は §6.2 を参照。
```

### 4.2 並行アクセス方針（NFR-02） <!-- dl-y7qe24 -->

SQLite WAL モードと Go 側ミューテックスの組み合わせで並行アクセスを制御する。

**Rust 版の対応**: 以下の Go の記述は、Rust 版（`rust/store.rs`）では次のとおり読み替える。WAL モードと `busy_timeout` は同じである。書き込み用の接続は 1 本で、`AsyncMutex<Connection>` により直列化する。読み取り用の接続は複数をプールし、`Semaphore` で同時に借りる数を制限する。`sync.Mutex`・`sync.RWMutex`・`database/sql` の接続プール・`runtime.GOMAXPROCS` は Go 参照実装の部品であり、Rust 版にはない。KEY 単位排他（`WithKeyLock`）は Store ではなく `rust/server.rs` の `key_lock` が担う（§4.3）。

- **WAL モード採用**: 起動時に `PRAGMA journal_mode=WAL` を実行する。WAL モードでは読み取りと書き込みが並行して実行可能になる（書き込み中も読み取りをブロックしない）。
- **接続プール（複数接続）**: `database/sql` のデフォルト接続プールを使用し `SetMaxOpenConns(N)` で複数接続を許可する（N は `runtime.GOMAXPROCS(0)` を基準に設定）。複数の読み取りゴルーチンが独立した接続を取得し WAL の並行読み取り性能を活用する。`SetMaxOpenConns(1)` は採用しない — 単一接続では WAL モードの効果がなく、読み書きが全て直列化される。
- **書き込み直列化（Go 側 Mutex）**: 書き込み操作（upsert/delete/expiry）は Store レイヤーで `sync.Mutex` によって直列化する。SQLite 自体もシングルライタだが、Go 側でトランザクション単位の整合性を保証するために明示的に保護する。読み取り操作には Go 側ロックを掛けない（WAL が担う）。
- **ビジータイムアウト**: `PRAGMA busy_timeout=5000`（5秒）を設定する。書き込みロック競合が発生した場合（内部ミューテックスが解放後に DB レベル競合が起きる稀なケース）の保険として残す。
- **注意**: `sync.RWMutex` は使用しない。WAL + 接続プールが読み取り並行を担うため、Go 側に ReaderLock を設けても実効性がなく複雑になるだけ。
- **KEY 単位排他（`WithKeyLock`）との役割分担**: 上記 `sync.Mutex`（以下 `s.mu`）は個々の SQLite 書き込みトランザクション単位の直列化を担う。これとは**別レイヤー**の排他として、同一 KEY に対する複数回の Store 呼び出しを跨いだ一連の処理を直列化する KEY 単位ロック `WithKeyLock` を Store に設ける（§4.3）。両者は独立したミューテックスであり、`WithKeyLock` の内側で個々の Store メソッドが `s.mu` を取得しても問題は生じない。

### 4.3 KEY 単位排他制御（WithKeyLock） <!-- dl-62hfx2 -->

`sync_documents`（§5.4、FNC-006 SYN-08）は「documents 処理 → 既存 path 一覧取得 → 欠落 path の切り離し・削除予約」を desired-state 判定の単一の論理処理として扱う。この間に同じ KEY へ他の書き込みが割り込むと、判定開始時点の desired-state と処理完了時点の実データがずれる。割り込みうる操作は series 単位のもの（`upsert_documents` / `delete_documents` / `delete_series` / `schedule_delete_series` / 別の `sync_documents`）に留まらず、**KEY 全体を削除する操作**（`trash_index` によるゴミ箱投入・`internal/trash.Worker` による自動最終処分の `DeleteKey`）も含む。KEY 全体削除が同時に走ると、sync 処理中の KEY 自体が消え、存在しない KEY への書き込みや削除と再挿入の競合による不整合が生じる。旧 EXP-01（TTL）・EXP-02（LRU）は FNC-007 により廃止されたが、KEY 全体削除が SYN-08 の排他対象である点は `trash_index`／自動最終処分に引き継がれている。

これを防ぐため、Store は KEY 単位の論理ロック `WithKeyLock(ctx, key, fn func() error) error` を公開する。生の `LockKey(key) (unlock func())` ペアではなくクロージャ形式を採用するのは、呼び出し側の unlock 忘れを構造的に防ぐため。

**実装方式**: バッファ 1 の channel をミューテックス代わりに使う（send がロック取得、receive が解放に相当）。`sync.Mutex.Lock()` はブロッキング呼び出しで待機中にキャンセルできないが、channel であれば `select` で `ctx.Done()` と競合させられ、**ロック待機中でもキャンセルに応答できる**（FNC-006 GC-05: `sync_documents` がロック待ちのままシャットダウンに応答できなくなることを防ぐ。§5.4）。ロック取得後（`fn` 実行中）のキャンセル対応は、`fn` 自身が受け取った `ctx` を見て中断するかどうかに委ねる。KEY ごとのロックエントリは参照カウント方式で管理し、参照中の goroutine が 0 になったエントリは map から削除する（KEY の生成・削除が繰り返されても無制限に蓄積しない）。

**呼び出しルール [MANDATORY]**:

- `WithKeyLock` は各呼び出し元が対象 KEY につき 1 回だけ呼ぶ。**`fn` の内部でネストして `WithKeyLock` を呼んではならない**（非再入のため、同一 goroutine の二重取得はデッドロックする）
- 個々の Store メソッド（`DeleteKey` / `UpsertRecord` / `DeleteSeries` / `DeleteSeriesAll` 等）は KEY 単位ロックを**内部で取得しない**。KEY 単位排他が必要な呼び出し元が、メソッド呼び出し全体を `WithKeyLock` で囲む。「一部のメソッドは自分でロックを取り、一部の呼び出し元は外側から取る」という二重構造は再入デッドロックの温床になるため、取得主体を呼び出し側に統一する
- `fn` は「対象 KEY に対する Store 呼び出し一式」を指し、単一メソッド呼び出しとは限らない。呼び出し元一覧と囲み方:
  - `upsert_documents` ハンドラ: 複数ドキュメント分の `UpsertRecord` 呼び出しを含む、ハンドラの Store 書き込み処理全体を 1 回で囲む
  - `delete_documents` ハンドラ: `HasRecord` による存在チェック（warning 構築。存在判定は、指定の series に紐づく record の有無で行う。DEL-02）から `DeleteSeries` までを囲む。**存在チェックをロック外に置いてはならない**: `sync_documents` がロック保持中に作成する path を「存在しない」と誤判定してブロックせず即完了し、削除要求を取りこぼす（TOCTOU）
  - `delete_series` ハンドラ: `DeleteSeriesAll` 呼び出しを囲む
  - `trash_index` ハンドラ: `TrashKey` 呼び出しを囲む。呼び出し直前に `IsTrashed` を再確認する（TOCTOU 対策。§4.6）
  - `restore_index` ハンドラ: `RestoreKey` 呼び出しを囲む
  - `schedule_delete_series` ハンドラ: `MarkSeriesForDeletion` 呼び出しを囲む
  - `internal/trash.Worker` の自動最終処分: ゴミ箱投入済み KEY ごとに `IsTrashed` の再確認（復活済みならスキップ）+ `DeleteKey` 呼び出しを囲む（`storeForTrash` インターフェースに `WithKeyLock` / `IsTrashed` を含める。判定ロジックは §8 参照。旧 `internal/expiry.Worker` の TTL/LRU 判定を置換）
  - `sync_documents` のバックグラウンドゴルーチン: desired-state 判定全体（documents 処理 → path 一覧取得 → series 切り離し → 削除予約の記録・解除）を 1 回で囲む（§5.4）。`fn` 内で呼ぶ各 Store メソッドは `WithKeyLock` を持たないため、構造的に再入は起こり得ない

**ロック粒度は KEY 単位**（key+series 単位ではない）とし、同一 KEY 内の異なる series 間であっても並行実行しない。`trash_index` による KEY のゴミ箱投入・自動最終処分の `DeleteKey` は KEY 全体に効くため、series 単位のロックでは「他の series はロックしていないので削除してよい」という誤った並行実行を防げない。単一 KEY 内で書き込み系操作が同時に複数走る想定は薄く（branch 運用は同一 KEY 内の逐次的な series 追加・削除が主）、並行度低下の実害は小さい。

**`query` は `WithKeyLock` を取らない（QRY-LCK-01）**: 読み取りの `query` は、同じ KEY の `sync_documents` / `upsert_documents` などの完了を待たない。ゴミ箱状態の判定と検索対象チャンクの取得は、単一の読み取りで行う（§5.7）。**実装状況（2026-12-02）**: Rust 版の `query` は KEY ロックを取らず、判定とチャンクの取得を、単一の読み取り（`store::query_chunks`）で行う。テスト: `query_does_not_wait_for_a_stalled_sync_on_the_same_key`、`query_reads_key_state_and_chunks_in_one_snapshot`。

### 4.4 Embedding Record の series_keys 管理 <!-- dl-fep7fw -->

```mermaid
flowchart TB
    U["upsert_documents\n(key, series, [{path, content/url, hash?}])"]
    HashCheck{"同一 key+path に\n同一ハッシュの\nrecord が存在?"}
    Append["series_keys に\nseries を追記\n(再 Embedding スキップ)"]
    CleanOther1["同一 key+path の\n他 record から\nseries を除去\n(空なら record 削除)"]
    NewRec["新規 record 作成\nチャンク分割・Embedding"]
    CleanOther2["同一 key+path の\n他 record から\nseries を除去\n(空なら record 削除)"]

    U --> HashCheck
    HashCheck -->|"Yes (DIF-02)"| Append
    Append --> CleanOther1
    HashCheck -->|"No (DIF-03)"| NewRec
    NewRec --> CleanOther2
```

**重要**: series の剥がし処理（CleanOtherSeries）は DIF-02（同一ハッシュの Append）でも必須。たとえば series=main が hash=H1 に紐づいていた後、hash=H2 で上書きされ H2.series=[main] になった状態で、再び hash=H1 を main で upsert すると H1 が AppendSeries で復活しても H2 に main が残ったままになる。Append/NewRec のどちらの経路でも CleanOtherSeries を実行することで「同一 key+path+series の組み合わせは常に高々1 record」を保証する。

**例外 — sync_documents の series 切り離し（FNC-006 SYN-03）**: 「series_keys が空になった record は即時物理削除」という上記の掃除は、upsert 経路（DIF-02/03）の正であり続ける。一方、`sync_documents` が desired-state から欠落した path を series から切り離す `DetachSeriesFromPath` は、この不変条件の**意図的な例外**であり、orphan（どの series からも参照されない record）を物理削除せず、起動時スイープまたは `internal/trash.Worker` の定期実行のいずれかまで保持する（自己修復を Embedding 再計算なしで成立させるため。詳細は §4.5）。

### 4.5 削除予約と orphan 回収（pending_deletions） <!-- dl-7rm6g9 -->

`sync_documents` / `schedule_delete_series`（FNC-006 SYN-03 / GC-01）は不要データを即時に物理削除せず、`pending_deletions` テーブル（§4.1）へ**削除予約**として記録する。物理削除は起動時スイープ、または保持期間経過後の `internal/trash.Worker` 定期実行のいずれかが行う（§8.5）。予約は 2 種類ある:

- **path 単位**（`path` に実 path）: `sync_documents` が desired-state から欠落した path を series から**即時に切り離した**結果、orphan になった record の物理削除予約。切り離し済みのため当該 series 指定の検索からは既に消えており、予約は残骸（record・chunks・embeddings）の回収のみを意味する
- **series 全体**（`path=''` センチネル）: `schedule_delete_series` による series 丸ごとの削除予約。path 単位と異なり**即時切り離しは行わない**（遅延方式）。誤操作時の影響範囲が branch 全体に及ぶため、「予約は起動まで完全に無害（SYN-04 の再 sync で取り消せば何も起きない）」という安全性を優先する。削除済み branch の series を検索する動線は通常存在せず、検索最新性の実害は小さい

orphan record を物理削除せず残す目的は、SYN-04 の自己修復を Embedding 再計算なし（API 課金ゼロ）で成立させること。誤って欠落させた path を同一内容で再 sync すれば、DIF-02 が既存 record を再発見して series を再紐付けする。

#### Store メソッド仕様 <!-- dl-5zkrps -->

| メソッド                                                                     | 動作                                                                                                                                                                                                                                                                                                                                                                                                                             |
| ---------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `MarkSeriesForDeletion(ctx, key, series) (alreadyScheduled, error)`          | `path=''` で 1 行 upsert（冪等）。既に予約済みなら `alreadyScheduled=true`（`schedule_delete_series` の `already_scheduled` 出力に使用）                                                                                                                                                                                                                                                                                         |
| `DetachSeriesFromPath(ctx, key, series, path) (orphaned, error)`             | 指定 key+path の record 群から当該 series の `series_keys` 行**のみ**を削除（SYN-03 の即時切り離し。当該 series 指定の検索から直ちに消える）。record・chunks・embeddings は削除しない（§4.4 の例外）。orphan が生じた場合 `orphaned=true` を返し、呼び出し元はその場合のみ `MarkDocumentForDeletion` を呼ぶ（他 series が残る record はその series の下で生き続けるため予約不要）。`records` 行は不変のため doc_count 更新は不要 |
| `MarkDocumentForDeletion(ctx, key, series, path)`                            | 指定 path で 1 行 upsert（orphan になった record の物理削除予約）                                                                                                                                                                                                                                                                                                                                                                |
| `ListPaths(ctx, key, series)`                                                | 当該 key+series に登録済みの path 一覧を返す（desired-state との差分検出に使用。読み取りのみ）                                                                                                                                                                                                                                                                                                                                   |
| `ListPendingDeletions(ctx, key, series) (paths, seriesWide, error)`          | 当該 key+series の削除予約を 1 回で取得する（`paths` = path 単位予約の一覧、`seriesWide` = series 全体予約の有無）。`sync_documents` の冒頭で呼び、補償 + 予約解除の対象 path と SYN-04 の series 全体予約解除の要否を判定する（読み取りのみ）                                                                                                                                                                                   |
| `ClearPendingDeletion(ctx, key, series, path)`                               | 該当行を削除（SYN-04 の自己修復に使用）。`path=""` で series 全体の削除予約を解除する                                                                                                                                                                                                                                                                                                                                            |
| `DeleteOrphanRecords(ctx, key, path) (removed, error)`                       | 指定 key+path の record のうち **`series_keys` が 0 件のもののみ**を物理削除する（chunks / embeddings / BM25 整合含む。既存 `deleteRecordWithBM25Tx` を再利用）。series 紐付きが残る record には一切触れないため冪等かつ常に安全。record 削除を伴うため doc_count を更新する。`WithKeyLock` は内部で取得しない（呼び出し元が `fn` 内で保持する。§8.5）                                                                           |
| `ListPendingDeletionsOlderThan(ctx, cutoff) ([]PendingDeletionEntry, error)` | `marked_at <= cutoff`（保持期間以上経過）の削除予約一覧を返す読み取り専用メソッド（ロック不要）。起動時スイープと `internal/trash.Worker` の定期実行が共通で使う（§8.5）                                                                                                                                                                                                                                                         |
| `SweepOnePendingDeletion(ctx, entry) error`                                  | 1 件（1 KEY 分）の削除予約を物理削除し予約を解除する。`path=''` なら `DeleteSeriesAll`、path 単位なら `DeleteOrphanRecords` を呼ぶ。呼び出し元がエントリごとに `WithKeyLock(entry.Key, ...)` で囲んで呼ぶ（旧 `SweepPendingDeletions` を分割した API。§8.5）                                                                                                                                                                     |

path 単位のスイープに `DeleteSeries` は**使用しない**。path 単位の予約行は「この path の orphan を回収せよ」という指示であり、`DeleteOrphanRecords` は series 紐付きが残る record に触れないため、**stale な予約行が残っていても live record を壊さない**（予約後に record が復活・再紐付けされていた場合は 0 件処理の冪等動作で行だけが消える）。`DeleteSeries` を使うと復活済み record から series を剥がして削除し得る。

**Mutex 直列化**: `MarkSeriesForDeletion` / `MarkDocumentForDeletion` / `ClearPendingDeletion` / `DetachSeriesFromPath` / `DeleteOrphanRecords` は単一トランザクションの書き込み操作であり、既存の削除系メソッドと同様に各メソッド自身が `s.mu` を取得して直列化する（§4.2。`WithKeyLock` とは別レイヤーであり、呼び出し側取得ルールの対象外）。

**stale 予約の発生源遮断 [MANDATORY]**: `DeleteKey` は当該 KEY の全 `pending_deletions` 行を、`DeleteSeriesAll` は当該 key+series の **series 全体予約（`path=''` センチネル）のみ**を、**それぞれ本体の削除と同一トランザクションで除去する**。これを行わないと、`schedule_delete_series(K, s)` → KEY 全体の自動最終処分による `DeleteKey(K)`（または `delete_series(K, s)`）→ 同名 KEY/series の再作成 → 次回スイープ、の順序で stale な series 全体予約が残存し、起動時スイープ・定期実行の `DeleteSeriesAll` が**再作成された新データを削除する**。除去範囲が両メソッドで**非対称**なのは意図的な設計である:

- `DeleteKey` は orphan record（`series_keys` 0 件）を含む当該 KEY の全 record を物理削除するため、当該 KEY の予約はすべて（path 単位含め）無意味になる → 全行除去してよい
- `DeleteSeriesAll` は `series_keys` を JOIN して対象を列挙するため **orphan record には一切触れない**。切り離し済み orphan の唯一の回収手段は path 単位予約（起動時スイープの `DeleteOrphanRecords`）であり、ここで path 単位予約まで消すと**回収手段のない orphan が永久残留する**。path 単位予約を残しても `DeleteOrphanRecords` は orphan-only のため、同名 series 再作成後の live record を壊さない（無害） → **path 単位予約は残す**

**予約解除（`ClearPendingDeletion`）の実行条件 [MANDATORY]**: `sync_documents` は、`documents` に含まれる path のうち **1 件処理が成功（processed または skipped）し、かつ削除予約が存在する path** について、以下の 2 段階で予約を解除する:

1. **`DeleteOrphanRecords` を先に実行**する。upsert 経路の `CleanOtherSeries` は個別失敗しても警告扱いで処理継続する（record 単位では processed 扱い）ため、「processed = 旧 orphan は掃除済み」とは限らない。この補償呼び出しにより、`CleanOtherSeries` の成否に関係なく旧 orphan が決定的に回収される（掃除済みなら 0 件処理の冪等動作）
2. その後 `ClearPendingDeletion` で予約行を削除する。**手順 1 がエラーを返した場合は手順 2 を実行せず**、ログに記録して予約を保持する（次回 sync、または起動時スイープ・`internal/trash.Worker` の定期実行が再試行する。スイープは orphan-only のため予約残置は無害）

処理が失敗（failed）した path の予約は保持し、上記 2 段階も実行しない。失敗 path は新 record が作られておらず、予約まで解除すると旧 orphan の回収手段が失われる。なお仮に実装が予約有無の判定を省き、成功 path 全件に `DeleteOrphanRecords` を呼んでも事故にはならない（DIF-02/03 の既存掃除の冪等な再実行にすぎない）。`ListPendingDeletions` で対象を絞るのは正しさのためではなく、無駄な呼び出しの削減と実装意図の明確化のためである。なお Rust 版では、この判定と解除は `attach` と `sync_paths`（`rust/store.rs`）に統合されており、独立した `ListPendingDeletions` メソッドはない（挙動は同等）。

**orphan record の既知の制約**: 起動時スイープまたは `internal/trash.Worker` の定期実行まで一時的に残る orphan record について:

- **series 指定の検索には現れない**（`GetChunksForSearch` の series 指定経路は `series_keys` を JOIN するため）。sync 完了直後から削除済み path は当該 series の検索結果から消える（SYN-03）
- **series 未指定の KEY 全体検索には物理削除まで現れ得る**（`series == ""` 経路は `series_keys` を JOIN しない）。KEY 全体検索は全 series 横断の広域検索であり、over-recall 思想（PHIL-01）の範囲内として許容する
- doc_count（`COUNT(DISTINCT path) FROM records`）にも物理削除まで数えられる（起動時スイープは、MCP の待受の開始前に走る。FNC-006 GC-03）
- 削除予約中の path を `sync_documents` を経由せず `upsert_documents` で復活させた場合も、当該 key・path・series の path 単位の予約行は、upsert の紐づけと同一のトランザクションで解除される（Rust 版の `attach`。`rust/store.rs`）。series 全体の予約（`path=''`）は、`upsert_documents` では解除されず、`sync_documents`（SYN-04）だけが解除する。仮に stale な予約行が残っても、スイープは orphan-only のため、復活済みの record が壊れることはない
- **`list_indexes` の series 一覧からは消える**（`fetchSeriesForKey` は `series_keys JOIN records` の `DISTINCT` であり、orphan record は `series_keys` を持たない）。desired-state が空だった series は当該 KEY の series 一覧に現れなくなるため、**`list_indexes` では「その series で一度も同期していない」と「同期済みだが desired-state が空だった」を区別できない**（FNC-004 MNG-01）。クライアントがこの一覧で未同期を判定する場合は、送信対象のドキュメント数が 0 かどうかを併せて確認して切り分ける必要がある（後者に対して同期の再実行を促しても状態は変わらない）。`list_indexes` はこの区別を公開しない。内部的には `pending_deletions` の予約行（`key` / `series` / `path`。`MarkDocumentForDeletion`）が起動時スイープまたは `internal/trash.Worker` の定期実行まで痕跡として残るため、その間はサーバー内部では「同期済みだった」ことを判別できるが、スイープ後は内部でも区別できなくなる。この一時的な内部状態を API へ公開したり、恒久的に区別可能な状態（例: series 単位の同期履歴）を新設することはしない — 後者でも当該 series の検索結果は必然的に 0 件であり、区別が必要なのは「クライアントが利用者へ出す案内文」に限られるため、その判断はクライアント側の情報（対象ファイル数）で足りる。**`query` も同様に series の登録状態を検証しない**: `handleQuery` が存在検証するのは KEY のみ（不在なら ERR-01 識別子付きエラー、ゴミ箱状態なら明示エラー）であり、series は検索パイプラインへの絞り込み条件としてそのまま渡される。したがって未登録 series を指定した `query` はエラーではなく該当 0 件の成功応答を返す（FNC-003 の安定契約。Issue #8）
- **cross-series の自己修復猶予は保証されない**: SYN-04 の「API 課金ゼロ自己修復」は、当該 orphan が回収される前に同一 series の再 sync が行われた場合の保証である。`DeleteOrphanRecords` は series を見ずに同一 key+path の orphan を全回収し、既存の `CleanOtherSeries` / `AppendAndCleanSeries` も同一 key+path の空 record を掃除するため、別 series が同じ key+path を upsert / sync すると他 series の自己修復用に残していた orphan も回収される。その後の再 sync は通常の新規登録として Embedding を再計算する（動作は常に正しく、失われるのは課金ゼロの猶予のみ）。既存掃除機構と整合した挙動である

**予約を path 粒度とし record_id / content_hash を持たせない理由（設計判断）**:

1. **別内容での復活時**: DIF-03 経路は `UpsertRecord` 直後に必ず `CleanOtherSeries` を呼び、series 条件なしで同一 key+path の空 record を物理削除する。旧 orphan は原則、新 record 作成と同一の処理内で掃除される（同一内容での復活 = DIF-02 経路は record 再利用なので orphan 自体が生じない）。`CleanOtherSeries` の個別失敗は上記 [MANDATORY] の補償（予約解除直前の `DeleteOrphanRecords`）が拾う
2. **同一 key+path に複数 orphan（複数 content_hash）が並ぶ場合**: `DeleteOrphanRecords(key, path)` は path 配下の全 record を走査して orphan を全回収するため、予約行が個々の record を識別する必要がない
3. **record_id を持たせた場合の逆リスク**: DIF-02 の自己修復は既存 record への series 再紐付け（record 再利用）であるため、record 単位の予約では「再紐付けされて生き返った record を旧予約が指したままスイープで誤削除する」事故を防ぐ整合管理が別途必要になる。path 粒度 + 「`series_keys` 0 件のみ物理削除」の組み合わせは、この整合管理なしで安全側に倒れる

### 4.6 KEY 単位ゴミ箱状態（keys.trashed_at）と TOCTOU 対策 <!-- dl-9vhh2p -->

FNC-007（ADR-003）により、TTL/LRU による自動判定廃棄（旧 EXP-01/02）を廃止し、削除は必ずユーザー主導のゴミ箱投入（`trash_index`）を経由するモデルへ置き換えた。KEY のゴミ箱状態は `keys.trashed_at`（§4.1、NULL 許容）で表現し、`internal/store.IsTrashed(ctx, key) (bool, error)` が判定を提供する。record 単位（orphan）のゴミ箱管理は既存の `pending_deletions`（§4.5）をそのまま流用し、KEY 単位とは異なるライフサイクル（前者はシステム起点、後者はユーザー操作起点）を分けて表現する。

**書き込み系 5 ツール + query の拒否判定**: `upsert_documents` / `delete_documents` / `delete_series` / `schedule_delete_series` / `sync_documents` の 5 ツールは、対象 KEY がゴミ箱状態の場合、処理を一切実行せず復活操作（`restore_index`）を促すエラーを返す（`trashed_at` も変更しない。黙って復活させない）。`query` も同様にゴミ箱状態の KEY を指定された場合、空結果ではなく明示エラーを返す（空結果では「データが無い」のか「ゴミ箱に入っている」のかをユーザーが区別できないため）。

**TOCTOU 対策 [MANDATORY]**: `IsTrashed` の判定は `WithKeyLock`（§4.3）取得**前**の事前チェックだけでは不十分である。事前チェックと実際の書き込み処理の間に `trash_index` が割り込むと、ゴミ箱投入後に書き込みが実行されてしまう（time-of-check-to-time-of-use）。これを防ぐため、5 ツール全ての書き込みハンドラおよび `sync_documents` のバックグラウンドジョブは、`IsTrashed` を **`WithKeyLock` の `fn` 内部で再確認**する（事前チェックは早期リターンによる無駄なロック取得回避の最適化として残すが、権威ある判定は `fn` 内部の再確認とする）。`WithKeyLock` の相互排他性により、`fn` 内部での再確認が完了するまで `trash_index` は同じ KEY のロックを取得できないため、再確認後に割り込みが発生する余地はない。

## 5. ユースケース設計 <!-- dl-73t4fg -->

### 5.1 ユースケース一覧 <!-- dl-xr7xk0 -->

| ユースケース                                              | 対応 MCP ツール           | 関連要件              |
| --------------------------------------------------------- | ------------------------- | --------------------- |
| ドキュメント追加・更新                                    | `upsert_documents`        | FNC-001               |
| ドキュメント削除                                          | `delete_documents`        | FNC-002               |
| series 一括削除（branch cleanup）                         | `delete_series`           | FNC-002 DEL-03        |
| ドキュメント検索                                          | `query`                   | FNC-003               |
| インデックス一覧取得（chunk_count 含む、ゴミ箱 KEY 除外） | `list_indexes`（TBD-008） | FNC-004 MNG-01        |
| KEY のゴミ箱投入                                          | `trash_index`             | FNC-007 TRS-01        |
| ゴミ箱一覧取得                                            | `list_trashed_indexes`    | FNC-007 TRS-04        |
| KEY の復活                                                | `restore_index`           | FNC-007 TRS-05        |
| desired-state 同期（削除ファイル追従）                    | `sync_documents`          | FNC-006 SYN-01〜05/08 |
| 同期ジョブの進捗取得                                      | `get_sync_status`         | FNC-006 SYN-06        |
| series 削除予約（branch 削除検知時）                      | `schedule_delete_series`  | FNC-006 GC-01         |

### 5.2 upsert_documents シーケンス <!-- dl-9ycyjn -->

**content 取得の 3 経路 (exactly-one 排他)**:

| フィールド   | 取得元                  | 用途                                                          |
| ------------ | ----------------------- | ------------------------------------------------------------- |
| `content`    | クライアント payload    | 任意のテキストを直接投入 (旧来の使い方)                       |
| `url`        | Fetcher が HTTP GET     | リモート文書の取り込み                                        |
| `local_path` | doc-db が `os.ReadFile` | **ローカル運用推奨**。大容量文書を MCP payload に載せずに済む |

**本文を DB にコピーしない（SRC-01〜06）**: `local_path` から登録した文書は、チャンクの本文を `chunks.text` に書かない（空文字）。代わりに、実ファイルの場所（`records.local_path`）と、チャンクごとの本文の SHA-256（`chunks.chunk_hash`）を保存する。ベクトルは従来どおり保存し、ブランチを切り替えても Embedding を再計算しない（DIF-02）。`content` と `url` の登録は、実ファイルが無いので、本文を DB に持つ（`records.local_path` は NULL）。

- **同じ内容を別の場所から登録し直したとき（SRC-05）**: 内容ハッシュが同じなので、Embedding は再計算しない。`records.local_path` が NULL でない record は、`local_path` から来た登録で、その series の場所（`series_keys.local_path`）と、最後に登録した場所（`records.local_path`）を、新しい方に更新する。record を共有する別の series の場所は変えない。`query` は、問い合わせの series の場所（無ければ `records.local_path`）から本文を復元するので、ある series のファイルが変わっても、別の series の検索は影響を受けない。旧版の record（`records.local_path` が NULL）には、series の場所を記録しない（SRC-06）。
- **Embedding が欠けたチャンクだけを補うとき（SRC-03）**: 登録し直したチャンクが、保存済みのチャンクと同じかを、見出し階層パスと、本文のハッシュで比べる。旧版のチャンク（ハッシュが無い）は、本文で比べる。
- **旧版で登録した文書（SRC-06）**: 場所を持たず、本文を DB に持つ。内容が同じなら、`local_path` で登録し直しても skip し、場所を持つ形にはしない（Embedding の再計算の費用を避ける。DIF-02）。場所を持つ形にしたいときは、`delete_series` してから同期し直す。
- **分割の最大文字数の保存（SRC-07）**: 登録（`save`）は、そのときの `chunker.max_chunk_size` を `records.chunk_size` に書く。本文の復元は、この値でチャンクを作り直す。したがって、設定を変えて再起動しても、内容が変わらない文書は、登録時と同じチャンクで復元でき、ハッシュは合う。同じ内容の再登録は、Embedding が揃っていればスキップなので、登録時の分割のまま保たれる。内容が変わった文書は、そのときの設定で登録し直され、値も更新される。Embedding が欠けた record の補完（`Reuse::Incomplete`）は、保存済みの値で再分割して、欠けたチャンクだけを補う。値が NULL の旧版の record は、`reuse`（スキップされる再同期を含む）が、実ファイルを指す record に限り、そのときの設定の値を書いて固定する（`save` を通らないので、ここで書かないと永久に空のままになる）。**制限**: 固定される値は、その時点の設定であり、設定を既に変えた後に更新したときは、登録時の値とは限らない（その record は、`delete_series` してから同期し直す）。また、保存するのは最大文字数だけで、チャンクの分割規則そのもの（`chunker::split` の処理）を変える版は保護しない。そのような版では、既存の record の再登録が必要になる。
- **責務の境界（SRC-04）**: 実ファイルの変更の検出と、再同期（索引を最新に保つこと）は、呼び出し側（doc-link）の責務である。doc-db は、索引が最新のときに、正しく検索することに責任を持つ。

`local_path` の安全性: 絶対パスのみ、`..` 要素禁止、シンボリックリンク解決後のパスも再検証、
サイズ上限 10 MiB、通常ファイル（regular file）限定。シンボリックリンクは拒否せず、解決先を読む（DOC-06）。`file_id`（別名 `path`。search 表示用の識別子）と分離
されており、任意の相対パスを付けられる (例: `path="docs/api.md"` / `local_path="/abs/.../api.md"`)。

```mermaid
sequenceDiagram
    participant C as MCP クライアント
    participant H as UpsertHandler
    participant F as Fetcher
    participant Ch as Chunker
    participant E as Embedder
    participant S as Store

    C->>H: upsert_documents(key, series, documents)
    loop 各 document
        alt url 指定
            H->>F: Fetch(ctx, url)
            F-->>H: content (失敗時: スキップ・エラー記録)
        end
        H->>H: normalize(content) → SHA-256 → hash
        H->>S: FindRecord(key, path, hash)
        alt 同一ハッシュあり (DIF-02)
            H->>S: AppendSeries(record_id, series)
            H->>S: CleanOtherSeries(key, path, series, except=record_id)
        else 新規 or 内容変更 (DIF-03)
            H->>Ch: Split(path, content)
            Ch-->>H: ([]Chunk, error)
            H->>E: Embed(ctx, chunk_texts)
            E-->>H: []Vector (失敗時: スキップ・エラー記録)
            H->>S: UpsertRecord(key, path, hash, series, chunks, vectors)
            H->>S: CleanOtherSeries(key, path, series, except=new_record_id)
        end
    end
    H-->>C: UpsertResult{processed, skipped, failed, errors}
```

**ハッシュ算出の正規化規則（M1）**:

コンテンツの SHA-256 は以下の正規化を行った後の `[]byte` に対して算出する:

1. **BOM 除去**: UTF-8 BOM（`0xEF 0xBB 0xBF`）が先頭にある場合は除去する
2. **改行コード統一**: `\r\n` および単独 `\r` を `\n` に変換する
3. **エンコーディング**: UTF-8 のみ。他のエンコーディングへの変換や、`Content-Type` の charset の参照はしない。不正な UTF-8 は失敗として報告する（DOC-01）

クライアントが `hash` フィールドを送付しても、**無視する**（DOC-03）。サーバーは、上の正規化を行った本文から、SHA-256 を常に算出する。クライアントの値を信頼しないのは、正規化の違い（改行コード・BOM）で hash が食い違い、DIF-02 の再 Embedding の抑止が崩れ、API 課金が発生するのを防ぐためである（テスト `hash_is_computed_by_the_server_after_normalization_and_client_hash_is_not_trusted`）。

**1 行の長さの上限（DOC-05）**: チャンク分割は、1 行が 64 KiB（65,536 バイト）以上の文書を、失敗として扱う（`rust/chunker.rs`）。その文書だけが `errors` に報告され、ほかの文書の登録は続く。65,535 バイトの行までは受け入れる（テスト `a_line_of_64_kib_or_more_fails_only_that_document`）。

**見出しとコードブロック（CHK-01）**: 見出しの行は、`#`（1〜6 個）で始まり、その後ろが空白（または行末）の行である。ただし、**コードブロックの中の行は、`#` で始まっても、見出しにしない**（本文のままにする）。シェルや Python のコメント（`# 手順`）で、チャンクが分かれたり、見出し階層パスが汚れたりするのを防ぐためである。コードブロックの規則は CommonMark に従う。

- 開き: 行頭（先頭の空白は 3 つまで）の、3 個以上の同じ文字（`` ` `` か `~`）の並び。`` ` `` の開きは、その後ろ（info string）に `` ` `` を含まない。
- 閉じ: 開きと同じ文字で、開き以上の長さの並びだけの行（後ろは空白のみ）。4 個の開きの中の 3 個、別の文字の並びは、閉じではない。
- 閉じの無いコードブロックは、文書の終わりまでが、コードブロックである。

テスト: `hash_line_inside_backtick_fence_is_not_a_heading`・`hash_line_inside_tilde_fence_is_not_a_heading`・`fence_closes_only_with_same_character_and_enough_length`・`unclosed_fence_runs_to_the_end_of_the_document`・`heading_path_is_not_polluted_by_lines_inside_a_fence`・`fence_opening_follows_commonmark_rules`（`rust/chunker.rs`）。

**既存の索引への影響**: この規則は、チャンク分割のときに働く。全チャンクに Embedding がある、内容が変わらない文書は、再同期しても skip され（DIF-02。§10.2 の手順 2）、再び分割されないので、**古い規則（コードブロックの中の `#` の行も見出し）で分割したチャンクのまま残る**。内容が変わった文書と、Embedding が欠けたチャンクを持つ文書（§10.2 の手順 3・4。分割が一致しなければ、全チャンクを登録し直す）は、新しい規則で分割される。すべてを新しい規則にしたいときは、KEY を作り直して登録し直す（Embedding の再計算の費用がかかる）。

**残る制約**: Embedding に渡す本文（`embed_text`）は、`#` で始まる行を、コードブロックの中でも取り除く（見出しの行を除くための処理で、コードブロックを区別しない）。チャンクの本文（`text`。BM25・GREP・返却に使う）には、コードブロックの中の行がすべて残る。

**部分 Embed 失敗時の一貫性方針（M2）**:

チャンクの一部が Embedding API 呼び出し失敗でスキップされた場合、**成功チャンクのみを保存する（部分 record 保存）**。理由: all-or-nothing では一時的な API 障害で全ドキュメントが登録失敗になり、リトライまで検索不能になる。歯抜け record が検索品質に与える影響は許容範囲内（失敗チャンクは次回 upsert で再登録できる）。失敗したチャンクのインデックス番号はエラー情報（UPS-OUT-01）に含めて返す。

### 5.3 query シーケンス <!-- dl-g7nst7 -->

```mermaid
sequenceDiagram
    participant C as MCP クライアント
    participant H as query ハンドラ
    participant S as Store
    participant SP as 検索パイプライン
    participant E as Embedder
    participant R as Reranker

    C->>H: query(key, series?, query, literals?, mode, top_n)
    H->>S: TouchKey(key)（最終アクセス日時の更新）
    H->>S: KEY の存在・ゴミ箱状態の判定と、チャンクの取得（単一の読み取り。KEY ロックは取らない）
    S-->>H: []Chunk（文書パス・見出し階層パス・ベクトル。local_path の文書は、本文が空で、実ファイルの場所とチャンクのハッシュを持つ）
    H->>H: 実ファイルから本文を復元する（SRC-02）。復元できない文書は、結果から外し、警告にする（SRC-04）
    H->>SP: Run(chunks, query, literals, mode, top_n)
    par CPU（語彙一致・GREP）
        SP->>SP: BM25(query) → lex、特殊な語の検出と GREP → grep
    and API（Embedding）
        SP->>E: Embed([query])
        E-->>SP: queryVector（失敗時: all / rerank は lex・grep のみに縮退し warnings、emb / hybrid はエラー）
    end
    SP->>SP: cosine(queryVector, chunkVectors) → emb
    SP->>SP: mode ごとに候補を選ぶ（all / rerank は §6.5 の合算）
    alt mode == rerank
        SP->>R: Rerank(query, 候補)
        R-->>SP: 点（失敗時: 合算した順序のまま、warnings に記録）
    end
    SP-->>H: results・stage_stats・warnings
    H-->>C: results{path, heading_path, text, score, origin_signals, score_breakdown, series_keys}, stage_stats, warnings
```

**実装状況（2026-12-02）**: Rust 版で実装済みである。KEY ロックを取らない単一の読み取り（QRY-LCK-01）、Embedding 失敗時の縮退（QRY-DEG-01）、特殊な語の検出（SPC-01）。

**本文の復元（SRC-02 / SRC-04）**: `rust/original.rs` の `hydrate` が行う。`local_path` を持つ record ごとに、実ファイルを 1 回読み（`local_path` の読み取りの規則は DOC-06 と同じ）、登録時と同じ正規化（BOM の除去・改行の統一）と、登録時の最大文字数（`records.chunk_size`。SRC-07。旧版の record は、現在の設定）の分割（`chunker::split`）でチャンクを作り直し、`chunk_index` で本文を取り出す。取り出した本文の SHA-256 が、保存済みの `chunk_hash` と違うときは、その文書のチャンクを結果から外す。実ファイルが読めないときも同じである。外した文書ごとに、`warnings` に `original unavailable, skipped: <path> (<local_path>): <理由>。再同期してください` を 1 件出す。BM25・GREP・Rerank・返却は、復元した本文を使う。分割の設定（`chunker.max_chunk_size`）を、登録後に変えても、復元は登録時の値を使うので、内容が変わらない文書は影響を受けない（SRC-07。旧版の record は、登録時の値を持たないので、現在の設定を使い、設定を変えるとハッシュが合わなくなり、同じ警告になる）。

### 5.4 sync_documents シーケンス（FNC-006 SYN-01〜08） <!-- dl-ywn5rz -->

`upsert_documents` は追加専用の操作であり、クライアント側で削除されたファイルをインデックスから除去できない。`sync_documents` はクライアントが送る当該 key・series の**完全なファイル一覧**（desired-state）を正とし、各要素は既存の DIF-01〜03（`upsertOne`、無改造）で処理、一覧に含まれない既存 path は series から即時に切り離す。大量ファイルでも応答を遅延させないため、ジョブ投入（job_id 即時返却）+ `get_sync_status` ポーリングの 2 ツール構成とする（特別な非同期基盤は使わず、通常の同期 MCP ツールの組み合わせで実現する）。

```mermaid
sequenceDiagram
    participant C as MCP クライアント
    participant H as SyncHandler
    participant J as SyncJob 状態
    participant S as Store

    C->>H: sync_documents(key, series, documents)
    H->>J: job_id 発行・running 登録
    H-->>C: job_id (即時応答)
    Note over H,S: 以降は root context 由来の goroutine で継続 (GC-05)
    H->>S: WithKeyLock(key, fn) 開始 (SYN-08。fn 内でネスト取得しない)
    H->>S: ListPendingDeletions(key, series)
    H->>S: 各 document を既存 DIF-01〜03 (upsertOne) で処理
    H->>S: ListPaths で既存 path 一覧取得、documents に無い path を検出
    H->>S: DetachSeriesFromPath (series から即時切り離し)
    H->>S: orphaned=true の path のみ MarkDocumentForDeletion
    H->>S: 成功した予約中 path に DeleteOrphanRecords → ClearPendingDeletion
    H->>S: series 全体の削除予約があれば解除 (SYN-04)
    Note over H,S: fn 完了、WithKeyLock 解放
    H->>J: done・deleted_paths_marked 更新

    loop ポーリング
        C->>H: get_sync_status(job_id)
        H-->>C: status, processed, skipped, failed, deleted_paths_marked, errors
    end
```

**前提条件**: `key`・`series` は既存 KEY に対する呼び出しで、`documents` は当該 key・series の完全な現在状態であること（クライアントの責務）。要素形式は `upsert_documents` と同一（content / url / local_path 排他、§5.2）。**空リストも正当な desired-state として受理する**（「この series に現存ファイルがない」の宣言。既存 path は全て切り離し + orphan 予約となり、誤送信でも同一内容の再 sync で Embedding 再計算なしに復元できる。即時物理削除する `delete_series` への誘導は自己修復性を失うため行わない）。削除予約中の path の復活は `sync_documents` で行うこと（§4.5 既知の制約）。

**正常フロー**: 上図の通り。変更の無いファイルは DIF-02 によりそのまま skip される。desired-state から欠落した path は series から即時に切り離され、**当該 series を指定した検索には sync 完了直後から現れない**（SYN-03）。orphan になった record（chunks / embeddings 含む）は次回起動のスイープ、または保持期間経過後の `internal/trash.Worker` 定期実行のいずれか（§8.5）まで物理的には残り、series 未指定の KEY 全体検索には現れ得る（§4.5 既知の制約）。予約解除は成功 path のみを対象に `DeleteOrphanRecords` → `ClearPendingDeletion` の 2 段階で行う（§4.5 [MANDATORY]）。同一 KEY を対象とする他の書き込み・削除操作（series を問わず。`trash_index` によるゴミ箱投入・自動最終処分による KEY 削除を含む）は、処理完了までブロックされる（§4.3 SYN-08）。

**エラーフロー**: 個別ドキュメントの Embedding 失敗は既存 `upsertOne` の挙動を継承して処理継続（失敗 path の予約は解除しない）。存在しない・保持期限切れの `job_id` で `get_sync_status` を呼んだ場合はエラーを返す（SYN-06）。サーバーシャットダウンでジョブが中断された場合は `status="failed"` になる（GC-05）。

**ジョブ状態管理（SYN-06/07）**:

```go
type SyncJobStatus struct {
    Status              string // "running" | "done" | "failed"
    Processed, Skipped, Failed int
    DeletedPathsMarked  int
    Errors              []string
}
```

`internal/trash.Worker` の `Stats` + `sync.Mutex` パターン（旧 `internal/expiry.Worker` から継承）を踏襲し、`Handlers` 構造体に `sync.Mutex` で保護された `map[string]*SyncJobStatus` を持たせる。**メモリ保持のみ、永続化しない**（SYN-07。サーバー再起動でジョブ状態が失われても、クライアントが再度 `sync_documents` を呼べば冪等に補われる）。完了済みジョブの保持上限は 100 件（`maxCompletedSyncJobs`）とし、超過分は古い順に破棄する。

**ジョブ用 context の寿命（GC-05）**: バックグラウンド処理に MCP リクエストの context をそのまま渡すと、job_id 返却でリクエストが完了した時点でキャンセルされ、ジョブが途中停止する。これを避けるため:

- サーバー起動時（`cmd/docdb`）に生成する、シャットダウンシグナルで cancel される長寿命の root context（`trash.Worker.Start` に渡すものと同じ）を `Handlers` に保持させる
- バックグラウンドゴルーチンは root context から派生させた context で実行する。クライアントが切断してもジョブは継続する
- root context の cancel（シャットダウン）時は処理を中断し、`Status` を `"failed"` に更新してから終了する
- `WithKeyLock` のロック待機中に cancel された場合も、channel ベース実装（§4.3）により `fn` を実行せず即座に戻れるため、ロック取得前・取得後のいずれの段階でもシャットダウンに応答できる

### 5.5 KEY のゴミ箱投入・復活シーケンス（FNC-007 TRS-01/05） <!-- dl-51enyp -->

```mermaid
sequenceDiagram
    actor User
    participant SKILL as manage-db-indexes
    participant MCP as internal/mcp
    participant DB as internal/store

    User->>SKILL: 管理 SKILL を実行
    SKILL->>MCP: list_indexes
    MCP->>DB: ListKeys（chunk_count 含む、ゴミ箱 KEY 除外）
    DB-->>MCP: KeyInfo[]
    MCP-->>SKILL: KEY メタデータ一覧
    SKILL-->>User: 一覧を提示

    User->>SKILL: 削除したい KEY を選択
    alt series が1件以上ある
        SKILL-->>User: 強制確認（本当に削除するか）
        User->>SKILL: 確認 OK
    else series が空
        Note over SKILL: 簡易ゴミ捨て（確認省略）
    end

    SKILL->>MCP: trash_index(key)
    MCP->>DB: WithKeyLock(key, fn)
    MCP->>DB: fn 内: IsTrashed(key) 再確認 → false
    MCP->>DB: fn 内: TrashKey(key) — trashed_at = now()
    DB-->>MCP: trashedAt
    MCP-->>SKILL: 成功（trashed_at）
    SKILL-->>User: ゴミ箱へ投入完了を報告
```

**前提条件**: 対象 KEY が存在し、まだゴミ箱に入っていない（`trashed_at IS NULL`）こと。
**正常フロー**: 上図の通り。`restore_index` は同様に `WithKeyLock` + `RestoreKey` で `trashed_at` を `NULL` に戻す。
**エラーフロー**: 対象 KEY が既にゴミ箱に入っている場合は `trash_index` がエラーを返す（多重投入防止）。存在しない KEY を指定した場合、またはゴミ箱に入っていない KEY に `restore_index` を呼んだ場合もエラーを返す。

### 5.6 自動最終処分シーケンス（FNC-007 TRS-06/07） <!-- dl-jfkmca -->

```mermaid
sequenceDiagram
    participant Worker as internal/trash.Worker
    participant DB as internal/store

    loop 定期実行（trash.interval_seconds ごと）
        Worker->>DB: ListTrashedKeys()
        DB-->>Worker: TrashedKeyInfo[]
        loop trashed_at が trash.retention_days 超過の KEY ごと
            Worker->>DB: WithKeyLock(key, fn)
            Worker->>DB: fn 内: IsTrashed(key) 再確認
            alt 再確認で false（復活済み）
                Worker->>Worker: skip（削除しない）
            else 再確認で true
                Worker->>DB: fn 内: DeleteKey(key)
                Worker->>Worker: slog.Info("trash: KEY を最終処分", key, trashed_at, deleted_at)
            end
        end

        Worker->>DB: ListPendingDeletionsOlderThan(cutoff)
        DB-->>Worker: []PendingDeletionEntry
        loop marked_at が保持期間超過の予約 1 件ごと
            Worker->>DB: WithKeyLock(entry.Key, fn)
            Worker->>DB: fn 内: SweepOnePendingDeletion(entry)
            DB-->>Worker: OK
            Worker->>Worker: slog.Info("trash: orphan record を最終処分", key, path, marked_at, deleted_at)
        end
    end
```

**前提条件**: なし（バックグラウンド定期実行）。
**正常フロー**: 上図の通り。`ListTrashedKeys` / `ListPendingDeletionsOlderThan` は読み取り専用で `WithKeyLock` を取得しない。保持期間超過の判定は `trashed_at` / `marked_at` と設定値 `trash.retention_days`（§9.2）から Worker が算出する（Store 層は事実のみを返す。§4.6）。
**エラーフロー**: 個別 KEY・record の削除失敗はログに記録し処理を継続する（silent failure 禁止。旧 `internal/expiry` の個別エラー継続パターンを踏襲）。`WithKeyLock` 内での `IsTrashed` 再確認は、ロック待機中に `restore_index` が先行して復活させた KEY を誤って削除しないための TOCTOU 対策（§4.6）。

**監査記録の永続化方針**: 自動最終処分の記録は `slog.Info` によるログ出力のみとし、DB への監査テーブルは設けない。単一ユーザー運用のログファイルで事後追跡が成立する規模であり、監査テーブル追加の運用・実装コストに見合わないと判断した。ログローテーション・削除によって記録が失われるリスクは残るが許容する。

### 5.7 ゴミ箱 KEY への操作拒否シーケンス（FNC-007 TRS-02/03） <!-- dl-pts64k -->

```mermaid
sequenceDiagram
    actor Caller as 書き込み系ツールの呼び出し元
    participant MCP as internal/mcp
    participant DB as internal/store

    Caller->>MCP: upsert_documents / delete_documents / delete_series /\nschedule_delete_series / sync_documents
    MCP->>DB: IsTrashed(key)（事前チェック）
    alt 事前チェックで true
        MCP-->>Caller: エラー（ゴミ箱に入っています。restore_index で復活してください）
    else 事前チェックで false
        MCP->>DB: WithKeyLock(key, fn)
        MCP->>DB: fn 内: IsTrashed(key) 再確認（TOCTOU 対策）
        alt 再確認で true
            MCP-->>Caller: エラー（同上）
        else 再確認で false
            MCP->>DB: fn 内: 各ツールの既存処理を実行
            MCP-->>Caller: 成功
        end
    end
```

**前提条件**: なし。
**正常フロー**: `IsTrashed` が事前チェック・`WithKeyLock` 内再確認の両方で false の場合、各ツールの既存処理をそのまま実行する。
**エラーフロー**: 上図の通り。書き込み系 5 ツールはいずれも処理を一切実行せず `trashed_at` も変更しない（黙って復活させない。復活は `restore_index` のユーザー明示操作のみで行う）。

**設計判断**: 書き込み系の対象は種類を問わずすべて（`upsert_documents` / `delete_documents` / `delete_series` / `schedule_delete_series` / `sync_documents`）。`delete_series`・`schedule_delete_series` も series_keys が空になった record を即時物理削除し得るため、他 3 ツールと同じ理由で拒否対象に含める。既存の `UpsertRecord` の `ON CONFLICT(key) DO UPDATE SET` は `trashed_at` を更新対象に含めないため、対策なしにゴミ箱 KEY へ upsert すると、データは書き込まれるのに `trashed_at` が残ったまま＝`query` から検索できない状態になり得る。書き込み自体を拒否することで、この不整合を構造的に防ぐ。

**`query` は `WithKeyLock` を取らない（QRY-LCK-01、設計判断）**: `query` は、空結果ではなく明示エラーを返す（空結果では「データが無い」のか「ゴミ箱に入っている」のかをユーザーが区別できないため）。`query` は読み取り専用パスであり、KEY 単位ロックは書き込み系操作の排他にだけ用いる（§4.2 / §4.3）。KEY ロックで直列化すると、長い `sync_documents`（Embedding API の待機を含む）の間、同じ KEY への `query` が待たされ、NFR-01（同時クエリ）を損なう。ゴミ箱状態の判定と検索対象チャンクの取得は、**単一の読み取り**（検索対象取得の SQL が `keys.trashed_at IS NULL` を条件に含める、または同一の読み取りトランザクション内で判定する）で行う。これにより、判定とチャンク取得の間に `trash_index` が割り込む競合ウィンドウは生じず、読み取りロックも要らない（旧設計は、この競合を一時的な表示ラグとして許容していた。今回、ウィンドウを塞ぐ方式に確定した）。**実装状況（2026-12-02）**: Rust 版の `query` は KEY ロックを取らず、判定とチャンクの取得を、同一の読み取りトランザクション（`store::query_chunks`）で行う。

## 6. 検索パイプライン詳細 <!-- dl-xwnsne -->

### 6.1 ベクトル検索（emb） <!-- dl-0cgr7w -->

- クエリテキストを Embedding API でベクトル化
- 対象 KEY（series 指定時はフィルタ）の全チャンクベクトルをメモリに展開
- コサイン類似度を `math` パッケージで計算（`f32` スライス）
- 上位 `top_n` 件を候補として返す（`all` / `rerank` は類似度が 0 より大きいものだけ。単独 `emb` は、類似度が 0 以下のチャンクも `top_n` 件に達するまで返す）

**Embedding モデルと次元数の確定値（EMB-02）**:

| モデル（`embedding.model`）            | 次元数 | `embeddings.dim` |
| -------------------------------------- | ------ | ---------------- |
| `text-embedding-3-large`（デフォルト） | 3072   | 3072             |
| `text-embedding-3-small`               | 1536   | 1536             |

OpenAI の既定は `text-embedding-3-large`（3072 次元）、ローカルは `cl-nagoya/ruri-v3-310m`（768 次元）。provider ごとに DB を分ける。同じ次元数でもモデルを混在させず、起動時に設定のモデル識別子と probe ベクトルを DB の記録と照合する（§7.1）。モデル変更時は DB を再構築する。

**モデル選択根拠**: `text-embedding-3-large` をデフォルトとして採用する。reference doc-db SKILL (Python 版) と同モデルにすることで日本語技術文書の検索精度を最大化する。コストは `-3-small` の約 6.5 倍だが、言い換え・抽象クエリでの recall 向上効果が大きい。コスト最適化が必要な場合は `text-embedding-3-small` (dim=1536) に切り替え可能。

**スケール上限**: システム全体のチャンク総数を強制する自動削除（旧 LRU、`expiry.max_chunks`）は FNC-007 により廃止済みで、上限を超えた場合に自動でデータを消す仕組みは持たない。key 単位では通常 1,000〜5,000 チャンク程度を想定する（1,000 チャンク × 1536 dim × 4 byte ≈ 6 MB）。10,000 チャンクでも 60 MB / クエリであり、内部ツール用途では許容範囲。100,000 チャンクを超える場合はベクトルキャッシュ（起動時 mmap またはプロセス内メモリキャッシュ）の導入を検討する。データ量の実態はユーザーが `list_indexes` の chunk_count で確認し、必要に応じて `trash_index` で削除する（§8.1）。

**設計判断**: ベクトルをすべてメモリに展開する方式を採用。SQLite に `sqlite-vec` 等のベクトル拡張を載せず、in-process で計算する。内部開発ツールであり大規模データを前提としないため（NFR-07）、これで十分。

### 6.2 BM25 語彙検索（lex） <!-- dl-8v9d71 -->

- 事前集計テーブル（`bm25_stats` / `bm25_df`）は持たない（v0.1.2 で廃止）。クエリ時に対象 key のチャンク本文へ substring match を都度実行して TF/DF を計算する（reference doc-db SKILL と同方式）
- パラメータ（k1, b）はサーバー設定ファイルで指定（デフォルト: k1=1.5, b=0.75。Okapi BM25 の経験則デフォルト値（Robertson et al.）。k1 はワード頻度のサチュレーション、b は文書長正規化を制御する）

**トークナイザ仕様（LEX-01 / LEX-02）**:

1. NFKC 正規化 + 小文字化（クエリ・本文・文書パスのすべてに同じ正規化を適用する）
2. 分割は、次の 2 つで行う。
   - **英数字の語**（確定。実装済み）: `[a-z]+-[0-9]+`（ID。例: `fnc-001`）→ `[a-z0-9_]+`（ASCII 英数字・アンダースコア）の順に、優先してマッチさせる
   - **日本語の連続**（LEX-02。実装済み）: スペースや ASCII 文字で区切られない非 ASCII の連続を、サーバーが自動で語に分ける。**字種の切れ目**（辞書なしに決められる語の境目）で、カタカナの連続（3 文字以上）と漢字の連続（2 文字以上）を 1 語にする。ひらがな・記号・空白は語の切れ目で、語にしない。3 文字以上の連続は、加えて、隣り合う 2 文字（bi-gram）も語にする（複合語の一部で当たるようにするため）。同じ語は 1 つにまとめる。辞書が不要で、単一バイナリ配布を保てる。この方式は、doc-link（`body_terms.py`、ADR-013）が、辞書なしで測定して足りるとしたものに、bi-gram を足したものである
3. 空文字列トークンは除外する

**LEX-02 の実測と実装状況（2026-12-02）**: 旧方式（非 ASCII の連続 `[^\x00-\x7F]+` を 1 語とする）では、スペースで区切られない日本語の文章（例: `名刺の登録方法について教えて`）が文全体で 1 語になり、本文にその文全体が含まれない限り、BM25 が当たらなかった。次の 3 方式を、BM25 単独（`mode=lex`、`top_n=10`）の文書再現率で比べた（社内文書のコピー 109 文書・40 問 / このリポジトリ 29 文書・41 問）。

| 方式                           | 社内コピー（長文 / 短い語 / 特殊語入り / 英語） | このリポジトリ（長文 / 短い語 / 特殊語入り / 英語） |
| ------------------------------ | ----------------------------------------------- | --------------------------------------------------- |
| 旧（1 語）                     | 0.32 / 0.62 / 0.85 / 0.80                       | 短い語 0.23（ほかは未測定）                         |
| 全文字を bi-gram               | 0.69 / 0.77 / 0.80 / 0.85                       | 0.78 / 0.90 / 0.89 / 0.67                           |
| **字種の語 + bi-gram（採用）** | **0.74 / 0.82 / 0.80 / 0.85**                   | **0.93 / 0.90 / 0.89 / 0.67**                       |
| 字種の語のみ                   | 0.67 / 0.67 / 0.80 / 0.85                       | 0.97 / 0.70 / 0.95 / 0.67                           |

採用した方式は、どちらの評価セットでも、全文字を bi-gram にする方式と同じか上で、適合率も高い（助詞をまたぐ 2 文字の組が語にならないため、雑音が減る）。**採らなかった案**: 形態素解析器は、辞書の同梱でバイナリが増え、評価セットで再現率が足りているため採らない。全文字を bi-gram にする案は、`の登` のような助詞をまたぐ組が雑音になるため採らない。**限界**: ひらがなを含む語（`書き写しの誤り`）と 1 文字の漢字は、語にならない。意味の関連は Embedding が拾い、そのものを探したい語句は、質問で引用符（`「」` など）で囲む（SPC-01）。ASCII の ID・ファイル名・識別子は、従来どおり独立した語になる。

**検索の対象テキスト（LEX-03。実装済み 2026-12-02）**: 語彙一致（BM25）の対象は、**見出し階層パスと本文**。全文 GREP の対象は、これに**文書パス（ファイル名を含む）**を加えたものである。文書パスは、実ファイルの場所（`local_path`）があればそれ、無い文書（`content`・`url`）は `path` とする。`path` は呼び出し側が付ける識別子で、ファイル名を含むとは限らない（DLID でもよい）ため。たとえば、質問に `design_token.md` と書けば、本文にその名前が書かれていなくても、そのファイルのチャンクが GREP で候補になる。文書パスを BM25 の対象にしないのは、ディレクトリ名や拡張子（`md`、`design` など）がほぼ全チャンクに一致して、BM25 に雑音が入るためである（テストで確認: `.md` を含む質問で、無関係な文書が BM25 の候補になった）。ID・クエリ全文一致のボーナス（下記）は、BM25 の対象テキストで判定する。Embedding の入力（見出し階層パス + 本文。§6.1）は変えない（保存済みのベクトルの再計算と、API 課金を避けるため）。

**ID 完全一致ボーナス（LEX-01）**:

BM25 スコアに加え、以下のボーナスを加算する:

- **ID パターン一致**: クエリ中の `[A-Z]+-\d+` 形式の ID がチャンク本文に含まれる場合 +10.0（例: `FNC-001`）
- **クエリ全文一致**: 正規化済みクエリ全体がチャンク本文に含まれる場合 +2.0

**チャンク削除時の扱い**: `bm25_stats` / `bm25_df` は廃止済み（v0.1.2）であり、BM25 は query 時の都度計算のため、チャンク削除時に BM25 側で追加の整合性維持処理は不要（`chunks` の `ON DELETE CASCADE` のみで完結する）。

### 6.3 スコア融合（hybrid） <!-- dl-846tab -->

Reciprocal Rank Fusion（RRF）を採用:

```
score(d) = Σ 1 / (k + rank_i(d))   (k = 60。Cormack et al. 2009 原論文の推奨値)
```

embedding ランクと lexical ランクを統合。加重和より外れ値に頑健で、スケール正規化不要のため採用。

**EMB フォールバックと保証（SC-01）**:

- **EMB フォールバック** (`EMB_FALLBACK_LEX_RATIO = 0.05`): lexical ヒット数 / emb ヒット数 < 0.05 の場合（日本語クエリで BM25 がほぼヒットしない場合など）、RRF ではなく embedding スコア降順でフォールバックする。（経験則による暫定値。実運用データで検証し調整する）
- **EMB top-K 保証** (`EMB_GUARANTEE_K = 5`): クロスランゲージ同義語など lexical スコアが 0 の文書が RRF で押し出されることを防ぐため、embedding 上位 5 件は fused 上位 K 件に必ず含まれるよう昇格させる。（経験則による暫定値。実運用データで検証し調整する）

**ステージ候補数トラッキング（QRY-OUT-02）**:

各検索ステージを通過した候補数を `stage_stats` としてクエリ単位で記録し、`SearchResult` に付与する:

```
stage_stats: {
  emb_candidates: N,    // embedding 検索でヒットした候補数
  lex_candidates: N,    // lexical 検索でヒットした候補数
  grep_candidates: N,   // GREP signal でヒットした候補数（§6.4）
  fused_candidates: N,  // RRF 融合後の候補数（merge 前）
  merged_candidates: N, // 3 signal 合算後のユニーク候補数（mode=all）
  rerank_candidates: N  // LLM Rerank に渡した候補数（Rerank スキップ時は 0）
}
```

### 6.4 全文 GREP signal（GRP-01 / GRP-02 / PHIL-01） <!-- dl-d0ckyw -->

#### 目的 <!-- dl-8dvay5 -->

Embedding は固有 ID・特殊用語・低頻度トークンを意味空間で散らかす。BM25 もトークナイザ
境界で割れる場合がある。GREP は **literal 一致 (substring) のみ** を見るため、これら
2 signal で取りこぼされる候補を確実に拾える。3 signal は互いに代替できない関係にある
（PHIL-01）。

#### アルゴリズム <!-- dl-kczwyv -->

```
1. 探す語の集合 T を決める
   - mode=grep: T = { query 全体 }
   - mode=all / rerank: T = SPC-01 で検出した特殊な語 ∪ literals（呼び出し側が追加指定した語）
2. 各語 t ∈ T を NFKC.lower で正規化（BM25 と同じ正規化）する
3. 全 chunk の正規化済み対象テキスト（本文 + 文書パス + 見出し階層パス。LEX-03）について、
   各 t の出現回数を数えて合計 cnt とする
4. cnt > 0 のチャンクのみを結果に含める
5. grep_score = cnt（単純な出現回数。スコア融合では使わず、ヒット有無の signal として扱う）
```

**特殊な語の検出（SPC-01。規則は暫定で、評価セットで見逃しと取りすぎを測って確定する）**: 質問の文章から、次の形の語を取り出し、T に加える。大文字小文字の区別は、検出の段階だけ保つ（照合は正規化して行う）。

- ID: 英字 + ハイフン + 数字（`FNC-001`、`DES-024`）
- ファイル名・パス: 拡張子つきの語（`.` の後に、英字で始まる 1〜8 文字の英数字）（`design_token.md`、`docdb_client.py`、`rust/search.rs`）
- snake_case: 英数字をアンダースコアで 2 語以上つないだ語（`max_chunk_size`）
- ハイフンでつないだ ASCII の複合語（`doc-db`、`sync-documents`）
- CamelCase と lowerCamelCase（`StreamManager`、`BaseViewModel`、`ContactRepository`）
- 英字と数字が混在する語（`BM25`・`SHA256`・`utf8`・`v2`・`v0.5.0`・`OAuth2`）: ASCII の語（`-` `_` `.` `/` でつながっていてもよい）で、英字と数字を 1 つ以上ずつ含むもの。数字だけの語（`2026`・`10`）と、数字を含まない普通の英単語（`CSV`・`config`）は、一般語として対象外
- 引用符で囲まれた語句（`「」` `『』` `""` `“”` バッククォート。2〜100 文字、改行を含まない）。質問を書いた側が「その語句そのものを探している」と指定したものとして扱い、下記のガードを受けず、必ず GREP する（`literals` と同じ。doc-link の引用された語句と同じ考え方）。ひらがなを含む語句など、形では見分けられない固有の語句を、呼び出し側が質問の中で指定する手段である

一般語（名詞・動詞・助詞など）は、検出の対象にしない。語の分割は行わない（検出した語、`literals` の各要素、または query 全体を 1 文字列として substring 検索）。

**一般語を自動で GREP しない理由（SPC-02）**: 一般語（例: `コンテナ`、`CSV`）はほぼ全チャンクに一致し、候補が膨らむだけで関連の手がかりにならない（実測: 一般語 1 語の質問で応答が約 9 倍になった）。一般語の関連は、Embedding と BM25（出現が少ない語ほど高い点を付ける）が拾う役目である。特殊な語は、語の形で機械的に見分けられるため、サーバーが自動で GREP する。形では見分けられない固有の語（日本語の固有名詞など）は、本文を読める Layer 2（上位 AI agent）が `literals` に追加する（SPC-03）。実測（v0.5.0。`literals` を指定した場合）: 特殊語 20 件で文書再現率 1.00。`literals` を省略した場合は 0.97（ASCII の ID は、BM25 の ID 加点でも拾えるため）。

**実装状況（2026-12-02）**: 実装済み。特殊な語の自動検出（SPC-01）と、文書パスを GREP の対象に含めること（LEX-03）。**自動検出した語のガード**: 自動検出した語は、一致するチャンクが `max(top_n × 3, 30)` 件を超える場合、GREP の対象から外す。そのような語（`ViewModel`、`StreamManager` のように、多数の文書に出る識別子）は、そのコーパスでは一般語と同じで、GREP すると候補があふれるためである（実測: ガードなしで、`all` の返却が平均 69〜111 チャンクになり、ガードありで 28〜32 チャンク）。よく出る語は、BM25（出現の多い語に低い点を付ける）が扱う。`literals` に呼び出し側が明示した語は、このガードを受けず、必ず GREP する。

#### 出力 <!-- dl-zt56hg -->

GREP signal も他 signal と同様に candidate pool に合流し、`origin_signals` に `"grep"` を
付与する。`score_breakdown` には `grep` フィールドを含める。

### 6.5 Candidate Merge（ALL-01 / QRY-OUT-03） <!-- dl-svhj7d -->

`mode=all`（デフォルト）では 3 signal の結果を以下の手順で合算する:

```
1. emb と lex は、それぞれ「チャンクの上位 top_n 件」と「文書の順位が上位 `min(top_n, 7)` 件に入る文書の最良のチャンク」を集める（emb は類似度 > 0 のもの）。grep はヒット全件を集める
   （GREP は順位なし。特殊な語（SPC-01）と `literals` に一致したチャンクの全件）
2. chunk_id 単位で重複を排除し、各 chunk に origin_signals を記録
   例: chunk X が emb と grep で見つかれば origin_signals = ["emb", "grep"]
3. 合算結果を以下の優先順でソート:
   a. signal hit 数の降順 (3 → 2 → 1)
   b. emb_score 降順（tie-break）
   c. chunk_id 昇順（決定性）
4. 合算した候補プール全体を返す（top_n では切らない。上位 AI agent は更にこれを本文判定する想定）
```

**合算後に top_n で切らない理由**: signal ごとの上位を合算した後に切ると、emb で上位を占める
1 文書の chunk が、lex や grep だけで拾われた別の文書を押し出し、文書単位で取りこぼす
（Issue #13）。返却件数は最大で `emb の top_n 件 + lex の top_n 件 + grep の全件` となり、
`top_n` を超え得る。実測（109 文書の実コーパス、`top_n=10`）で、文書の再現率は 0.42 から 1.00
（特殊語）になり、応答は 7 KB から 12 KB になった。同じ文書から取る chunk 数を制限する案は、
強い chunk と grep の hit を落とすため採らなかった。

**文書単位でも拾う理由（2026-12-02）**: 評価セット（社内文書のコピー、40 問、`top_n=10`）で、チャンクの上位 `top_n` 件だけを候補にすると、取りこぼした正解の文書は、emb の**文書順位では 4〜7 位**にいた。上位の文書がチャンクを多数持つため、**チャンクの順位では 11〜35 位**に押し出され、切られていた。そこで、チャンクの上位 `top_n` 件に加えて、文書の順位が上位 `min(top_n, 7)` 件に入る文書の最良のチャンクを候補に含める。**上限 7 の根拠**（`all` の文書再現率 / 返却チャンク数）: 社内コピーは、上限 5 で 0.95〜1.00、7 で全種類 1.00（返却 23〜28 件）、10 で全種類 1.00（返却 27〜32 件）。このリポジトリ（29 文書）は、上限 5・7・10 で、全体 0.95・0.95・0.97（返却 20.6・23.4・28.5 件）。上限を `top_n` に等しくすると、SKILL の既定（`top_n=20`）で返却が平均 59 チャンク（80 KB）になり、7 では 39 チャンク（55 KB）に収まる。代償は、返却チャンク数の増加である（v0.5.0 は、このリポジトリで平均 14.6 件、7 で 22.5 件）。

**`score` の意味**: `mode=all` / `rerank` の `score` は `max(emb, lex, grep)` で、signal ごとに
尺度が違うため、hit 同士で大小を比べられない。並び順は上記 3 の優先順であり、`score` の降順では
ない。`rerank` が成功した hit では `score` は rerank のスコアになる。

**mode ごとに埋まるフィールド**:

| mode     | 返却件数       | `score`                                                | `stage_stats` の埋まる項目                                              | `score_breakdown` の埋まる項目 |
| -------- | -------------- | ------------------------------------------------------ | ----------------------------------------------------------------------- | ------------------------------ |
| `all`    | 合算プール全体 | `max(emb, lex, grep)`                                  | `emb_candidates` `lex_candidates` `grep_candidates` `merged_candidates` | `emb` `lex` `grep`             |
| `rerank` | 合算プール全体 | rerank 成功時は rerank、失敗時は `max(emb, lex, grep)` | 上記 + `rerank_candidates`                                              | 上記 + `rerank`                |
| `emb`    | `top_n` 件     | `emb`                                                  | `emb_candidates`                                                        | `emb`                          |
| `lex`    | `top_n` 件     | `lex`                                                  | `lex_candidates`                                                        | `lex`                          |
| `grep`   | `top_n` 件     | `grep`                                                 | `grep_candidates`                                                       | `grep`                         |
| `hybrid` | `top_n` 件     | `rrf`                                                  | `emb_candidates` `lex_candidates` `fused_candidates`                    | `emb` `lex` `rrf`              |

`fused_candidates` と `rrf` は `hybrid` だけが埋める（`all` / `rerank` では 0）。

**Embedding 失敗時の縮退（QRY-DEG-01。呼び出し側が選んだときだけ）**: 既定（`lexical_fallback` を省略）では、`mode=all` / `rerank` も、質問の Embedding の取得に失敗した（再試行 3 回を尽くした。§7.1）場合は、`EMBEDDING_FAILED`（§10.2）のエラーを返す。doc-link のように、この識別子で別の検索（ToC）へ切り替える呼び出し側が、推論の失敗を見落とさないためである（縮退は、`warnings` を読まない呼び出し側には、品質の低下が見えない）。呼び出し側が `lexical_fallback: true` を指定したときだけ、`all` / `rerank` は、エラーにせず、emb の候補を空（`emb_candidates` は 0）として、lex と grep だけで合算し、`warnings` に `embedding failed, results are lex and grep only: <原因>` を記録する。`mode=emb` / `hybrid` は、指定によらず、エラーを返す。**実装状況（2026-12-02）: 実装済み**（テスト `embedding_failure_is_an_error_unless_lexical_fallback_is_requested` / `all_degrades_to_lex_and_grep_when_embedding_fails_and_fallback_is_requested`、MCP 経由は `embedding_failure_is_coded_and_next_sync_repairs_missing_chunks`）。

Layer 1 の責務は「**取りこぼしの無い候補プール**」を提供することなので、ranking の
fine-tuning は最小限とする（PHIL-01）。

### 6.6 Rerank（オプション） <!-- dl-trrn09 -->

- `openai` では OpenAI Chat Completions（既定 `gpt-6-luna`。v0.6.5 までは `gpt-4o-mini`。OpenAI が 2027-01-14 に停止するため変更した。要求に `temperature` は載せない。`gpt-6-luna` は 0 を拒否する）、`local` では TEI の cross-encoder を使う
- `mode=rerank` のときのみ実行
- §6.5 の merge 結果上位を選択した Rerank に渡し、関連度順に並び替える
- LLM には候補チャンクとクエリを JSON で渡し、`{"ranking":[{"id","score":0..1}]}` を返させる。プロンプトは固定で、設定では上書きできない
- 渡す候補は、merge 順の先頭 `top_n × rerank.factor` 件まで（RR-03。`factor` の既定は 3）。それ以降の候補は merge 順のまま後ろに続く
- 候補ごとに渡す本文は、「見出し階層パス + 本文」の先頭から、**文字数**で切り詰める（日本語でも効くこと。暫定: 1,000 文字。評価セットで調整する）
- `local` は `/rerank` にクエリとプレビューを `local.batch_size` 件ずつ送り、返った位置を候補の元の位置に対応づける
- OpenAI の Rerank が失敗した場合は、`local.rerank_base_url` を明示していればローカルで再試行し、成功時は切替を警告する。予備がない、または予備も失敗した場合は merge 順でフォールバック（RR-02）。このとき `score` は `max(emb, lex, grep)`（`mode=all` と同じ）で、警告は `rerank failed, kept merged order: <原因>`
- silent failure 禁止（RR-04）: Rerank が点を返さなかった候補・範囲外の `id`・不正な点（0〜1 の範囲外）は、黙って捨てず、`warnings` に `rerank dropped_ids=[…]` として件数と内容を記録する。点を得られなかった候補は、merge 順を保ち、点を得た候補の後ろに置く
- `score`: rerank が成功した候補の `score` は、rerank の点（0 を含む）とする
- PHIL-02: Rerank は ranking 最適化であり、recall を広げる手段ではない。`mode=all` でも
  merge 結果は同等の signal recall を持ち、Rerank の有無で候補プールは変わらない

**実装状況（2026-12-02）**: 実装済み。`rerank.factor`（RR-03）、文字数（1000 文字）での切り詰め、点を得られなかった候補・範囲外の id・不正な点の `warnings` への記録（RR-04。`rerank dropped_ids=[…]`）、点が 0 の候補の扱い。プロンプトの設定上書きは、設計から削除した（テスト `rerank_sends_top_n_times_factor_candidates_and_keeps_the_rest_after_them` ほか）。

## 7. 外部 API 連携 <!-- dl-th3wpq -->

### 7.1 推論の起動と Embedding API <!-- dl-q8sg28 -->

`main` は設定を読み、明示された provider の動作テストに成功したときだけ起動を続ける。`auto` ではキーなしならローカル、キーありなら OpenAI を先に試し、失敗時にローカルを試す。各動作テストは文書用途の固定文を送り、次元数が合い、有限で非ゼロのベクトルを要求する。制限時間は `provider.probe_timeout_seconds`（既定10秒）、最大3回、待ちは1秒・2秒。稼働中は Embedding の provider を変更しない。`local` が選ばれた場合、既定では `~/.doc-db/models/` から両モデルを読み込み、空きループバックポートで TEI を子プロセスとして起動する。両方の health 応答を待ってから Embedding の動作テストを行う。中断・起動失敗・終了時は自分の子プロセスのみを終了する。`local.manage_tei: false` では稼働中の外部 TEI を使う。

OpenAI は `server.db_path`、ローカルは `local.db_path`（省略時は拡張子の前に `.local` を挿入）を使う。同じファイルは指定できない。待受より前に、`model_identity` で provider・モデル・revision・次元・両接頭辞を完全一致で、動作テストから得た指紋をコサイン類似度 0.999 以上で照合する。記録がなければ初回に登録する。不一致なら起動を中止する。

結果の `provider` は選択した経路を示す。OpenAI probe 失敗による起動時切替では、切替理由と `keys.last_synced_at`（なければ `never`）を成功応答の警告の先頭に載せる。この列は旧 DB に NULL で追加し、文書・チャンクの失敗なしで同期が確定したときだけ記録する。従来の更新時刻や `KEY_NOT_FOUND` の扱いは変えない。

**OpenAI の設定**

- エンドポイント: `https://api.openai.com/v1/embeddings`
- モデル: 設定ファイルで指定（例: `text-embedding-3-large`）
- バッチ上限: 1 リクエストあたり最大 100 テキスト（OpenAI 制限は 2048 だが、ペイロードサイズと遅延を抑えるため 100 を上限とする）
- リトライ: 指数バックオフ（初回 1s、最大 3 回）
- タイムアウト: 60s（設定可）
- API キー: 環境変数 `OPENAI_API_DOCDB_KEY` → フォールバック `OPENAI_API_KEY`（PRE-01）

**ローカル TEI の設定**: `local.base_url` の `/v1/embeddings` を使い、検索・文書別の接頭辞を付け、`local.batch_size`（既定32）件ずつ送る。ローカル HTTP は loopback に限定し、プロキシ・リダイレクト・認証ヘッダーなしで接続する。Rerank のローカル接続も同じ制約に従う。

### 7.2 URL コンテンツ取得（Fetcher） <!-- dl-d4h0zv -->

- **既定で無効（EXT-03）**: 設定 `fetcher.enabled` が `true` のときだけ取得する。省略時は `false`。無効のとき、`url` を指定した文書は、取得を試みず、その文書だけが失敗する（メッセージに `fetcher.enabled` を含める）。以下は、有効にしたときの動作である
- 取得のタイムアウトは 30s（`fetcher.timeout_seconds`）
- リダイレクトは最大 5 回まで許可する（超えたら失敗。リダイレクト先も、プライベート IP 宛の検証を行う）。**実装状況（2026-12-02）**: 5 回まで成功し、6 回目で失敗する（テスト `redirects_are_followed_up_to_five_times`）
- `Content-Type` が `text/` 系以外はエラーとしてスキップ。`Content-Type` ヘッダが無い応答は、text として受け入れる（DOC-04。テスト `fetch_accepts_a_response_without_content_type`）
- 取得後に、正規化した本文から SHA-256 を算出し、hash として扱う（クライアントが渡す hash は、`content` 指定時を含め、常に無視する。DOC-03）
- 本文の上限は 10 MiB（超えたら失敗。DOC-02）
- 本文は UTF-8 のみとし、charset 指定は参照しない。不正な UTF-8 は、置換せず、失敗として報告する（DOC-01）。**実装状況（2026-12-02）**: url 取得と `local_path` の両方で、不正な UTF-8 は、失敗として報告する（`rust/network.rs` の `utf8_body`。テスト `invalid_utf8_body_is_reported_as_a_failure_not_replaced`）

**SSRF 対策**: 本サーバーは内部ネットワークへの配備を前提とするため、プライベート IP へのリクエストをブロックする。

- DNS 解決後の IP アドレスが以下に該当する場合はエラーとしてスキップ:
  - `127.0.0.0/8`（ループバック）
  - `10.0.0.0/8`、`172.16.0.0/12`、`192.168.0.0/16`（RFC1918 プライベート）
  - `169.254.0.0/16`（リンクローカル / AWS IMDS 等）
  - `::1`、`fc00::/7`（IPv6 ループバック / ユニークローカル）
- ホワイトリストが必要な場合は設定ファイルの `fetcher.allow_private: true` で無効化できる（デプロイ管理者が責任を持つ）。

## 8. ゴミ箱管理と自動最終処分（自動最終処分ワーカー） <!-- dl-79mz1c -->

自動最終処分ワーカー（Go 参照実装の `internal/trash.Worker`。Rust 版は `rust/main.rs` の定期処理と `rust/server.rs` の最終処分）は、バックグラウンドで起動し、定期的（`trash.interval_seconds`。デフォルト 3600 秒）に実行する。旧 `internal/expiry.Worker`（TTL/LRU による自動判定廃棄）を FNC-007（ADR-003）で廃止し、削除は必ずユーザー主導のゴミ箱投入（`trash_index`）を経由するモデルへ置き換えた。KEY のゴミ箱状態は `trashed_at`（§4.1）で表現し、削除の実行（`DeleteKey`）は KEY 単位排他の対象であり、対象 KEY ごとに `WithKeyLock` で囲んで呼び出す（FNC-006 SYN-08、§4.3。`sync_documents` 処理中の KEY を自動最終処分が同時に消す競合を防ぐ）。

**シャットダウン時の扱い**: Rust 版は、ワーカーを中断（abort）して終了を待ってから終了する（`rust/main.rs`）。Go 参照実装は、`Done()` で終了を待ってから `Store.Close()` を呼んでいた。最終処分と削除予約の回収は冪等であり、中断された分は、次回の起動時スイープ・定期実行が再試行する。中断が SQLite のトランザクションに与える影響（途中の書き込みが破損しないこと）は**未検証**であり、テストで確認する。

**設計判断（旧 TTL/LRU からの転換理由）**: `last_accessed_at`（TTL）や `total_chunks`（LRU）という推測的な指標に基づく自動判定廃棄は、実運用で投入直後の唯一の KEY を無警告のまま削除する事故を起こした。doc-db は「削除すべきかどうか」の判定を一切行わない設計へ転換し、KEY ごとの正確なメタデータ（chunk 数・doc 数・最終アクセス日時等）をユーザーの近辺まで届けることに徹し、削除の要否判断と実行はその情報を見た人間・AI エージェントに委ねる（詳細は ADR-003 参照）。

### 8.1 KEY のゴミ箱投入・復活（FNC-007 TRS-01/04/05） <!-- dl-3hmfsy -->

- **`trash_index`**: 対象 KEY を Active からゴミ箱状態へ遷移させる（`trashed_at = now()`）。既にゴミ箱状態の KEY への多重投入はエラーとする。シーケンスは §5.5 参照
- **`list_trashed_indexes`**: ゴミ箱状態の KEY 一覧を `trashed_at` 昇順（古い順）で返す。自動最終処分までの残り時間は `trashed_at` と `trash.retention_days` から算出する（§4.6）
- **`restore_index`**: ゴミ箱状態の KEY を Active に戻す（`trashed_at = NULL`）。ゴミ箱に入っていない KEY への呼び出しはエラーとする
- `list_indexes` はゴミ箱状態の KEY を結果から除外する（Active な KEY のみを提示する。FNC-004 MNG-01）

### 8.2 自動最終処分（FNC-007 TRS-06/07） <!-- dl-7vk85v -->

```
SELECT key, trashed_at FROM keys WHERE trashed_at IS NOT NULL ORDER BY trashed_at
```

上記で取得した KEY のうち、`trashed_at` から `trash.retention_days`（デフォルト 3 日）以上経過したもの（`trashed_at` ≦ 現在時刻 − 保持期間）を、KEY ごとに `WithKeyLock` + `IsTrashed` 再確認（§4.6 TOCTOU 対策）+ `DeleteKey` で物理削除する。対象 KEY のすべての records・chunks・embeddings・series_keys を削除後、`keys` レコードも削除する。シーケンスは §5.6 参照。

**監査記録**: 自動最終処分の記録は、運用ログ（INFO レベル。Go 参照実装は `slog.Info`）のみとし、DB への監査テーブルは設けない（§5.6 設計判断）。**実装状況（2026-12-02）**: Rust 版は、自動最終処分と削除予約の回収を、対象 KEY・実行日時（`executed_at`）つきの INFO ログに残す。初期化・登録・同期の完了も INFO ログに出す（TRS-07、NFR-06。テスト `final_disposal_of_a_trashed_key_is_recorded_with_key_and_time` ほか。記録の内容は `Server::sweep` の戻り値（`SweepReport`）で確かめ、ログへの書き出しは、子プロセスのテストで確かめる）

### 8.3 series 廃棄ポリシー（解決済み — 削除予約 + 起動時スイープ） <!-- dl-03yfxf -->

feature ブランチ運用ではブランチ削除後も series が残存し続ける問題があり、当初は廃棄ポリシー未確定（旧 TBD、APP-001 TBD-009）だった。FNC-006 で以下の方式により解決した:

- **`schedule_delete_series`（GC-01）**: クライアントが branch 削除等の事実を検知した時点で series 全体の削除予約を記録する（§4.5）。**即時削除はしない**
- **起動時スイープ + 定期実行（GC-02、§8.5）**: 予約された series を、サーバー起動時と `internal/trash.Worker` の定期実行の双方で物理削除する
- **自己修復（SYN-04）**: 予約後に同一 key・series へ `sync_documents` が呼ばれた場合は予約を解除する。予約は処理まで完全に無害であり、誤操作しても取り消せる

**TTL/LRU の単位を series に拡張する案は不採用**（FNC-007 により TTL/LRU 自体も廃止済み）。`last_accessed_at` という推測的指標に基づく自動廃棄を series へ広げるより、クライアントが確実に把握している事実（「この series はもう使われない」）だけを根拠にする方が、必要なデータが推測で消える事故を構造的に避けられるためである。ファイル単位の削除追従は `sync_documents` の desired-state 同期（§5.4）が担う。

### 8.4 KEY ごとのポリシーオーバーライド（廃止） <!-- dl-nt865k -->

旧 EXP-04（専用 MCP ツール `manage_index` による KEY ごとの廃棄ポリシー設定、TBD-007 旧確定）は、TTL/LRU 廃止（FNC-007）に伴い前提自体が消滅したため撤去した。KEY のライフサイクル管理は `trash_index` / `list_trashed_indexes` / `restore_index`（§8.1）に置き換わっている。

### 8.5 削除予約の最終処分（GC-02〜04） <!-- dl-qp1w9s -->

`pending_deletions`（§4.5）に記録された削除予約は、以下の 2 メソッドに分割された API で処理する（旧 `SweepPendingDeletions` は KEY をまたいで無条件一括処理する 1 メソッドであり、§4.3 の「呼び出し元が対象 KEY への Store 呼び出し一式を 1 回の `WithKeyLock` で囲む」規約と両立しなかったため分割した）:

- `ListPendingDeletionsOlderThan(ctx, cutoff)`: `marked_at <= cutoff`（保持期間以上経過）の予約一覧を返す読み取り専用メソッド（ロック不要）
- `SweepOnePendingDeletion(ctx, entry)`: 1 件（1 KEY 分）の予約を物理削除し、予約を解除する。呼び出し元がエントリごとに `WithKeyLock(entry.Key, ...)` で囲んで呼ぶ

**起動時スイープ**: 起動シーケンスは、ストアを開いた直後・**MCP の待受を始める前**に、削除予約を同期的にスイープする（GC-03。起動直後のリクエストが、削除予約処理の途中の状態を見ないようにする）。Rust 版（`rust/main.rs` の `server.sweep(false)`）は、起動時に DB の統計（keyCount / totalChunkCount）を表示しない。統計を表示する場合は、スイープの後に算出する。Go 参照実装（`cmd/docdb`）は、スイープの後に統計を表示する。
**定期実行**: `internal/trash.Worker` が §8.2 の KEY 自動最終処分と同じ実行サイクルで、上記 2 メソッドを使って定期的にスイープする（§5.6）。

- `path=''` の行（series 全体予約）: `SweepOnePendingDeletion` 内部で `DeleteSeriesAll` を呼ぶ（他 series が参照する record は保持する既存の安全な不変条件込み）
- path 単位の行: `SweepOnePendingDeletion` 内部で `DeleteOrphanRecords` を呼ぶ（orphan-only。stale な予約行が残っていても live record を壊さない。§4.5）
- 成功した行は `pending_deletions` から削除する。個別失敗は警告ログ + エラー集約で記録し**処理を継続**する（GC-04、silent failure 禁止方針）。失敗行・消し忘れ行は次回のスイープで再試行されるだけで安全（両処理とも冪等）

起動時スイープは MCP リクエストを受け付ける前の時間帯にのみ実行されるため、エントリごとの `WithKeyLock` は理論上不要だが、`internal/trash.Worker` の定期実行と処理を共通化するため両者とも一貫して `WithKeyLock` で囲む。

**ゴミ箱状態の KEY への削除予約はスキップする [MANDATORY]（レビュー反映）**: `pending_deletions.marked_at` は当該 KEY の `trashed_at`（§8.1）と完全に独立して進行する。対策なしでは、`schedule_delete_series` で series 全体予約を作った**後に**当該 KEY を `trash_index` した場合、KEY 自体はまだ猶予期間内（`restore_index` で復活可能）であっても、予約作成済みの `marked_at` が保持期間を超過していれば `SweepOnePendingDeletion` が series を物理削除してしまい、その後 `restore_index` で KEY を復活させても series データは戻らない（ADR-003 の「猶予期間中いつでも復活できる」という保証に反する）。これを防ぐため、`WithKeyLock(entry.Key, ...)` の `fn` 内で `IsTrashed(entry.Key)` を確認し、true の場合は `SweepOnePendingDeletion` を呼ばずスキップする（今回のスイープでは処理せず、次回以降 KEY が Active に戻った時点、または KEY 自体が最終処分（`DeleteKey`）された時点のいずれかで解消させる。`DeleteKey` は当該 KEY の全 `pending_deletions` 行を同一トランザクションで除去するため、スキップした予約行が孤立して残り続けることはない。§4.5 [MANDATORY] 参照）。起動時スイープ・`internal/trash.Worker` の定期実行の両方に同一の対策を適用する。

## 9. 設定 <!-- dl-nfswe9 -->

### 9.1 設定方式 <!-- dl-02dksd -->

設定は **YAML 設定ファイル** で管理する（環境変数による設定値オーバーライドは行わない）。OpenAI のキーだけ環境変数から読む。`--version`・`--help` は設定を読む前に終了し、`--show-config` は設定を表示するだけで動作テストや外部接続を行わない。

| 種別         | 渡し方        | 対象                                                                |
| ------------ | ------------- | ------------------------------------------------------------------- |
| シークレット | 環境変数      | `OPENAI_API_DOCDB_KEY`（優先） / `OPENAI_API_KEY`（フォールバック） |
| 動作設定     | YAML ファイル | Embedding モデル・タイムアウト・ポート・パス等のすべて              |

**設定ファイルパス（CFG-01）**: `~/.doc-db/doc-db.yaml`（固定）。Rust 版では、起動または `provider set` の際、未配置ならバイナリに埋め込んだ `doc-db.yaml.example` から設定を作成する。同じディレクトリの一時ファイルへ書き終えてから、既存パスを置き換えずに公開する。既存の設定が不正・読み取り不能なら、既定値で置き換えずに終了する。`--show-config` と `provider get` は未配置なら既定値を表示し、ファイルは作らない。ホームを解決できない場合は終了する。CLI フラグ・環境変数によるパス変更は提供しない。

**ロード方式（CFG-02）**: 起動時に 1 回だけ読み込み、`internal/config` パッケージが `Config` 構造体を返す。サーバー稼働中の設定再読み込みは行わない（変更時は再起動）。

**検証（CFG-03）**: パース後にバリデーションを行う。未知のキー、型不一致、必須項目欠落、値域外（ポート範囲・正の整数等）は fail-fast で起動を中止する。

> **CFG-03 の例外**: 次は省略可とする。他の項目は、必須項目欠落を fail-fast で拒否する。
>
> - `log` セクション（v0.1.12+。既存の `doc-db.yaml` に破壊的変更を強いないための後方互換措置）。省略時は `path: ~/.doc-db/doc-db.log` / `level: info` がロード時に補完される
> - `trash` セクションの各項目（TRS-06）。省略時は `retention_days: 3` / `interval_seconds: 3600`
> - `bm25.b`（省略時 0.75。0 は有効な値として扱う）
> - `fetcher.enabled`（省略時 false。URL 取得は既定で無効。EXT-03）
> - `fetcher.allow_private`（省略時 false）
> - `provider`、`local`、`embedding`、`rerank`（節および各項目を省略可。既定値は同梱設定例と DES-004 §6.1）
>
> **必須の項目（CFG-03）**: `server.port` / `server.db_path`、`chunker.max_chunk_size`、`bm25.k1`、`fetcher.timeout_seconds`。これらが欠けると起動を中止する（テスト `only_the_documented_config_keys_may_be_omitted`）。
>
> **実装状況（2026-12-01）**: Rust 版は、`bm25.b`・`fetcher.enabled`・`fetcher.allow_private` を省略できる。`bm25.b` は 0 を有効な値とし、省略時の既定は 0.75 である（2026-12-02 に対応。テスト `bm25_b_is_honored_including_zero` / `bm25_b_defaults_to_075_when_omitted`）。`trash` セクションは、省略でき、省略した項目は既定値（`retention_days: 3` / `interval_seconds: 3600`）になる（2026-12-02 に対応。テスト `trash_section_is_optional_with_documented_defaults`）。

### 9.2 設定ファイルスキーマ <!-- dl-nhbzqx -->

```yaml
# ~/.doc-db/doc-db.yaml（一部の設定を抜粋。local の全項目は doc-db.yaml.example 参照）
provider:
  select: auto
  probe_timeout_seconds: 10

local:
  base_url: "http://127.0.0.1:8080"
  # rerank_base_url: "http://127.0.0.1:8081" # 明示時は OpenAI Rerank の予備にも使う

server:
  port: 58080 # HTTP ポート（dynamic range から選定）
  db_path: "~/.doc-db/docdb.sqlite" # SQLite ファイルパス（`~/` は `$HOME` に展開される）

embedding:
  model: "text-embedding-3-large" # Embedding モデル（変更時は DB 再構築必須）
  dim: 3072 # ベクトル次元数（EMB-02 確定値）
  timeout_seconds: 60 # API タイムアウト

rerank:
  model: "gpt-6-luna" # LLM Rerank モデル
  factor: 3 # top_n × factor 件を Rerank に渡す
  timeout_seconds: 30 # API タイムアウト

chunker:
  max_chunk_size: 1500 # チャンクあたり最大文字数（CHK-03 確定値）

bm25:
  k1: 1.5 # サチュレーション係数（Robertson 経験則）
  b: 0.75 # 文書長正規化係数（0〜1。0 も有効。省略時 0.75）

fetcher:
  enabled: false # URL からの文書取得を有効にする（省略時 false。EXT-03）
  timeout_seconds: 30 # URL フェッチタイムアウト
  allow_private: false # プライベート IP へのフェッチを許可（SSRF 対策無効化。省略時 false）

trash:
  retention_days: 3 # ゴミ箱投入から自動最終処分までの保持日数（FNC-007 TRS-06。省略時 3）
  interval_seconds: 3600 # 自動最終処分ワーカーのチェック間隔（省略時 3600）

log:
  path: "~/.doc-db/doc-db.log" # ログ出力先（省略可。"stdout"/"stderr" も指定可）
  level: "info" # debug/info/warn/error（省略可）
```

### 9.3 設計判断 <!-- dl-mtqr3w -->

| 項目                         | 判断                                 | 理由                                                                                                                           |
| ---------------------------- | ------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------ |
| YAML 採用                    | TOML/JSON ではなく YAML              | コメント可・階層構造の可読性・運用者の編集容易性                                                                               |
| 環境変数オーバーライド不採用 | ファイルが唯一の正本                 | 設定の出所を一元化し、デバッグ時の挙動推定を容易にする                                                                         |
| パス固定                     | `~/.doc-db/doc-db.yaml` のみ         | CLI / env でのパス変更が増えると「実際にどの設定が使われているか」の判定コストが増す。サーバー用途では複数構成を持つ必要がない |
| API キーだけ環境変数         | シークレットは設定ファイルに書かない | 平文記録・git 誤コミットのリスク回避                                                                                           |

## 10. エラーハンドリング方針 <!-- dl-8bj3b1 -->

外部要因エラーのみキャッチし、内部バグはサイレントフォールバックせず伝播させる（APP-001 エラーケース節）。

| レイヤー                       | 方針                                                                                                                                                                                                                                        |
| ------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| 起動時                         | `OPENAI_API_DOCDB_KEY` と `OPENAI_API_KEY` の両方が未設定の場合、サーバーを即座に終了する（PRE-01 fail-fast）。実際の API 疎通確認はしない（遅延検出コストが不要）。起動後に無効キーだと判明した場合は Embedder レイヤーでエラーを返す      |
| Fetcher                        | タイムアウト・HTTP エラーをキャッチし、該当 document をスキップして error 情報を返す                                                                                                                                                        |
| Embedder                       | API エラーをキャッチし、失敗したチャンクの位置は全件保持して caller に返す（`document_errors`）。エラーの文言は、複数バッチが失敗した場合、最後のバッチの分だけが残る（Rust 版の現状。全件保持は未対応）。指数バックオフで最大 3 回リトライ |
| Reranker                       | エラー時は merge 順結果にフォールバック（RR-02）。フォールバック発生は `QueryResult.warnings` に記録し caller が観測可能にする（silent failure 禁止方針）                                                                                   |
| 検索（Embedding 失敗）         | `mode=all` / `rerank` は、lex と grep に縮退し、`warnings` に記録する（QRY-DEG-01、§6.5）。`mode=emb` / `hybrid` は、`EMBEDDING_FAILED` のエラーを返す                                                                                      |
| Store                          | DB エラーは内部バグとして伝播させる（panic または error return で MCP エラーレスポンス）。tx.Rollback 失敗は `errors.Join` で caller に伝達                                                                                                 |
| TrashWorker                    | 個別 KEY・record 削除失敗はログに記録し、サーバー停止はしない（Go 参照実装は加えて `Worker.Stats().LastKeyErrors` に記録していた。Rust 版はログのみ）                                                                                       |
| MCP 書き込み系ハンドラ / query | ゴミ箱状態の KEY への操作はエラーとして拒否する（黙って復活・スキップしない。FNC-007 TRS-02/03、§4.6）                                                                                                                                      |

**silent failure 禁止方針**: 全エラー経路で「ログのみ」で終わらせず caller / observable state
に必ず伝達する。詳細は memory `feedback_no_silent_failure.md` 参照。

### 10.1 エラー種別の機械判別（APP-001 ERR-01） <!-- dl-atjy4p -->

`internal/mcp/errcode.go` に識別子と組み立て関数を集約する。

識別子は、本節の 2 種と §10.2 の 2 種（`EMBEDDING_FAILED`・`INTERNAL_ERROR`）の計 4 種が公開契約である（ERR-01）。

**識別子（公開契約。値を変更しない）**:

| 識別子          | 意味                            | クライアントが取るべき行動                        | 生成箇所                                |
| --------------- | ------------------------------- | ------------------------------------------------- | --------------------------------------- |
| `KEY_NOT_FOUND` | 指定 KEY が存在しない           | 索引の作成（`sync_documents` 等）へ進んでよい     | `query` の KeyExists 判定（§5.3）       |
| `KEY_TRASHED`   | KEY がゴミ箱状態（TRS-02 / 03） | 索引を作成してはならず `restore_index` を案内する | `rejectIfTrashed`（§4.6。1 箇所に集約） |

**載せ方 — `*jsonrpc.Error` を返す**: go-sdk の `ToolHandlerFor` ラッパー（`mcp/server.go`）は
handler が返した error を次の 2 通りに分岐させる。

- `*jsonrpc.Error` → **そのまま JSON-RPC error として返す**（`code` / `message` / `data` が保持される）
- それ以外の error → `CallToolResult{IsError: true}` に包み、**`content[].text` の文言だけが残る**（handler が返した `res` は破棄される）

したがって後者では構造化情報を載せる余地がなく、クライアントは文言一致に退行する。ERR-01 の 2 種は前者で返す。

**識別子は Message 先頭と Data の両方に載せる**（経路によって `data` がクライアントへ届くとは限らないため）:

- `Data`（判別の正本）: `{"code": "<識別子>", "key": "<対象 KEY>"}`。JSON を直接パースするクライアント（SKILL の `docdb_client.py` 等）は `error.data.code` で厳密に分岐する
- `Message` 先頭: `<識別子>: <日本語の説明>`。MCP クライアント経由で `data` が AI agent へ提示されない場合のフォールバック
- `Code`（数値）: JSON-RPC 2.0 の予約域（-32768〜-32000）を避けたアプリケーション固有値。判別の正本は `Data.code` の文字列であり、数値は補助

**回帰テスト**: `internal/mcp/errcode_test.go` が「`*jsonrpc.Error` であること・`Message` 先頭の識別子・`Data.code` / `Data.key`」を handler 経路込みで検証する。`fmt.Errorf` へ戻す変更はこのテストが落ちる。

### 10.2 Embedding 失敗の識別子と欠けた Embedding の補充（Rust 版） <!-- dl-ddb2x1 -->

doc-link など、推論の失敗を機械で判別する client のための契約。**Rust 版（`rust/`）のみ**が対象で、比較用の Go 版には入れない（owner 承認済み）。**Rust 版と Go 版のふるまいの差**: Go 版は識別子が `KEY_NOT_FOUND` / `KEY_TRASHED` のみで、`document_errors` を返さず、Embedding が欠けた record も同一ハッシュなら skip する（DIF-02 の従来のふるまい）。既存の tool 名・入力・出力の項目は変えず、追加のみである。

**識別子（追加）**:

| 識別子             | 意味                                                                                                          | 返す場面                                                      |
| ------------------ | ------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------- |
| `EMBEDDING_FAILED` | 再試行（3 回）を尽くしても 選択した provider から Embedding を得られない。認証・通信・HTTP エラー・応答の不正 | `query` のクエリの Embedding。同期・upsert での文書のチャンク |
| `INTERNAL_ERROR`   | 上記以外のサーバー内部の失敗（保存先・ファイルの読み取りなど）                                                | 任意の tool の JSON-RPC エラー。同期・upsert の文書ごとの失敗 |

- JSON-RPC エラー: `error.data.code` が判別の正本。`message` 先頭にも `<識別子>: ` を載せる。数値の `error.code` は従来どおり `-32603`。`EMBEDDING_FAILED` には、確認できた推論 API の HTTP 状態コードを `error.data.http_status` に載せる。認証情報と推論 API の応答の生の文字列は載せない。
- 同期ジョブ（`get_sync_status`）: `document_errors: [{path, code, skipped_chunks?}]` を常に返す。ジョブが `done` でも、Embedding に失敗した文書（本文は保存済みで、一部または全部のチャンクの Embedding が欠ける）はここに載る。`failed` のジョブには `code`（`KEY_NOT_FOUND` / `KEY_TRASHED` / `INTERNAL_ERROR` など）を付ける。
- `upsert_documents` の `errors[]` の各要素にも `code` を付ける。
- 入力の不正（`-32602`）には識別子を付けない（呼び出し側の誤りであり、サーバー内部の失敗ではない）。
- 既存の `errors`（文字列の一覧。Embedding の失敗は `embed: ` で始まる）は変更しない。

**エラー文・警告に認証情報を含めない契約（doc-link など、エラー文をそのまま利用者へ見せる client のため）**: 次の出力に、API キー・`Authorization` ヘッダの値・URL に埋め込まれた資格情報を含めない。

- `error.message`、`error.data`、同期ジョブの `errors`・`document_errors`、`query` の `warnings`
- 守る方法: HTTP クライアントの失敗は URL を落として（`reqwest::Error::without_url`）文にする。推論 API が成功以外の状態を返したときの文言は、固定の「推論 API が HTTP n を返しました」とする（DES-004 §6.8）。応答本文の生の文字列は、これらの出力には載せない
- **例外（`query` の `warnings` のうち、Rerank の失敗の行）**: `rerank failed, kept merged order: <失敗の連鎖>（<要点>）` の `<要点>` に、応答本文の JSON の `error.type`・`error.code`・`error.message` を取り出した文字列を添える。次を満たす。API キーそのものと、`sk-` で始まるキーらしい文字列は `***` に伏せる。300 文字以内にする。JSON から取り出せないとき（HTML・空・形の違う JSON）は、要点を添えない。同じ要点は、伏せたうえで doc-db のログ（WARN）にも残る。目的は、状態コードだけでは区別できない原因（権限不足・キーの無効など）を、呼び出し側が利用者へ届けられるようにすることである
- 確認: `tests::all_returns_merged_pool_and_greps_only_literals`（Rerank の失敗の警告の全文と、キーが出ないこと）、`network::tests::raw_body_text_is_never_offered_as_a_warning_cause`（生の本文を要点にしないこと）

**Embedding が欠けた record の補充（DIF-02 の精緻化）**: 同一 KEY・path・内容ハッシュの record があっても、Embedding が保存されていないチャンクを持つ record は skip しない。

1. record を series へ紐づける（従来の DIF-02 と同じ）
2. 全チャンクに Embedding があれば skip（`skipped` に数える。Embedding を呼ばない）
3. 欠けたチャンクがあれば、本文を再度チャンクに分け、保存済みのチャンクと分割が一致するとき（チャンク数・欠けたチャンクの見出しと本文が一致）、欠けたチャンクの `embed_text` だけを Embedding して保存する（`processed` に数える）
4. 分割が一致しないとき（`chunker.max_chunk_size` の変更など）は、record の全チャンクを登録し直す
5. 補充が再び失敗しても、record は series に紐づいたまま `document_errors` に `EMBEDDING_FAILED` を報告する。次の同期が再び補う

**回帰テスト**: `rust/tests.rs::embedding_failure_is_coded_and_next_sync_repairs_missing_chunks` が、OpenAI の mock の失敗・復旧で、上記の識別子・`document_errors`・欠けたチャンクだけの再 Embedding・完全な文書の skip を検証する。

## 11. テスト設計 <!-- dl-safn8g -->

以下の観点の関数名・テスト名・インターフェース名には、Go 参照実装のものが含まれる。**Rust 版のテスト**は、`rust/tests.rs`・`rust/tests/`・各モジュールの `#[cfg(test)]` にある。Rust 版は、OpenAI を mock の HTTP サーバーに向け、SQLite は一時ファイルを使う（インメモリは使わない）。KEY 単位排他・ワーカーの `Done()` 待機などの Go 固有の記述は、§4.3・§8 の読み替えに従う。

### 11.1 要件・設計とテストの対応表（VER-01 / VER-02） <!-- dl-9xqpgw -->

要件の確認は、次の 3 つの方法のどれかで行う。どれで確認するかは、要件ごとに決まる。

| 方法   | 対象                                                                       | 根拠                                                          |
| ------ | -------------------------------------------------------------------------- | ------------------------------------------------------------- |
| テスト | 機能・入出力・エラー・設定・排他など、自動で確かめられる要件と、設計の細部 | Rust のテスト（`rust/tests.rs`・`rust/tests/`・各モジュール） |
| 評価   | 検索品質（PUR-01/02、QLT-01〜04、SPC-04）。実際の質問で、文書再現率を測る  | `scripts/eval/`（`make eval`。§11.2）                         |
| 手動   | 人の判断が要るもの（VER-01〜03、NFR-07/08 のような宣言・目標）             | レビュー                                                      |

- **置き場所と生成**: 対応表の本体は、本節の下の、開始と終了の 2 つの HTML コメント（`spec-matrix:start` と `spec-matrix:end`）の間に置く。`scripts/spec_test_matrix.py` が、要件定義書（APP-001）の表の要件 ID と、Rust のテストのコメントに書かれた要件 ID から生成する。`make spec-matrix` で更新し（書いたあとに `dprint fmt`）、`make spec-matrix-check` で、表が最新かを確かめる（表の桁をそろえる整形の違いは、同じ内容とみなす）。手で編集しない。

- **書式**: 1 行に 1 つの要件 ID。列は、要件 ID・要件の要旨（要件の本文の先頭 40 文字）・テスト（`ファイル::関数名`。複数可）・状態。状態は次の 5 つ。

| 状態       | 意味                                                                                              |
| ---------- | ------------------------------------------------------------------------------------------------- |
| 確認済み   | その要件 ID を書いたテストが 1 本以上ある（`#[ignore]` でないもの）                               |
| 未検証     | その要件 ID を書いたテストが無い。要件に対応するテストか評価を、足す対象                          |
| 未達       | その要件 ID を書いたテストが、`#[ignore = "未達: 理由"]` のものだけ（実装が要件を満たしていない） |
| 評価で確認 | `scripts/eval/` の評価で確かめる要件（スクリプト内の分類）                                        |
| 手動       | 人の判断が要る要件（スクリプト内の分類）                                                          |

- **テストの書き方**: 各テスト関数（`#[test]` / `#[tokio::test]`）の直前（または属性と関数の間）に、検証する要件 ID を、`// DIF-03` や `/// 要件 ID: DIF-03。設計: DES §4.4。` のコメントで書く。設計の節の参照は `DES §6.4` の形で書く（表の末尾に「設計の節とテスト」として出る）。関数の本体の中のコメントは、対象にしない。要件を満たしていない（未達の）挙動は、`#[ignore = "未達: <理由>"]` を付けたテストとして残し、`cargo test -- --ignored` で一覧を確認する。実装で満たしたら `#[ignore]` を外す（外すことが達成の証明になる）。
- **更新の義務**: 要件・設計を変更したら、同じ変更で、テストのコメントと対応表（`make spec-matrix`）を更新する（VER-03）。「未検証」「未達」は、一覧（表の末尾）に残す。分類（評価で確認・手動）を変えるときは、スクリプトの定数（`EVAL_IDS`・`MANUAL_IDS`）を直す。
- **スクリプトのテスト**: `scripts/spec_test_matrix_test.py`（`make test-scripts`）。一時ディレクトリに小さな要件定義書とテストコードを作って、抽出と状態の判定を確かめる。
- **確認できていない要件（理由）**: CFG-02（設定は起動時に 1 回だけ読み、稼働中は再読み込みしない）は、「未検証」のまま残す。設定は `run_with` の先頭の `Config::load()` で 1 回だけ読み、以降は `Server` が値を保持する構造で、再読み込みの処理そのものが無い。再読み込みで挙動が変わる観測点が無いので、「再読み込みしないこと」を、テストで確かめられない（確かめるには、稼働中のサーバーの設定をテストの中で変える手段が要り、テストのためだけの変更になる）。設定を読む箇所が増えるときは、`Config::load` の呼び出し箇所のレビューで確かめる。GC-03（起動時の削除予約の処理は、待受の前に完了する）は、子プロセスで `run_with` を動かし、ログの順序（回収 → 「MCP サーバーを起動しました」）で確かめる（`tests/coverage3.rs`）。

<!-- spec-matrix:start -->

（この表は `make spec-matrix` が生成する。手で編集しない。テストのコメントに要件 ID を書いて、再生成する。）

| 要件 ID    | 要件の要旨                                                                        | テスト                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                           | 状態       |
| ---------- | --------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------- |
| PUR-01     | 利用者が、日本語（どんな日本語でも）または英語で探したいことを伝えれば、どのよう… | scripts/eval/（make eval）                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                       | 評価で確認 |
| PUR-02     | 100% の保証は求めない。ただし、既存の技術で達成できることは、すべて達成する       | scripts/eval/（make eval）                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                       | 評価で確認 |
| PHIL-01    | サーバーは「ranking」ではなく「取りこぼしの無い候補収集」を最優先する。検…        | `tests.rs::all_returns_merged_pool_and_greps_only_literals`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      | 確認済み   |
| PHIL-02    | Rerank は ranking 最適化のオプションであり、recall を広げ…                        | `tests.rs::all_returns_merged_pool_and_greps_only_literals`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      | 確認済み   |
| PRE-01     | openai では有効な OpenAI API キーが必要（OPENAI_API…                              | `tests/spec.rs::api_key_is_required_at_startup_with_the_documented_fallback` / `tests/strengthen.rs::api_key_prefers_the_docdb_variable_over_the_generic_one`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                    | 確認済み   |
| PRE-02     | MCP クライアントが MCP Server に MCP プロトコル準拠の HT…                         | `tests.rs::streamable_http_preserves_go_database_and_sync_contract`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              | 確認済み   |
| CHK-01     | チャンクは Markdown の見出し境界（H1〜H6）で切り出す。コードブロッ…               | `chunker.rs::unicode_split_and_heading_context` / `chunker.rs::hash_line_inside_backtick_fence_is_not_a_heading` / `chunker.rs::hash_line_inside_tilde_fence_is_not_a_heading` / `chunker.rs::fence_closes_only_with_same_character_and_enough_length` / `chunker.rs::unclosed_fence_runs_to_the_end_of_the_document` / `chunker.rs::heading_path_is_not_polluted_by_lines_inside_a_fence` / `chunker.rs::fence_opening_follows_commonmark_rules` / `tests/doclink.rs::a_file_document_returns_the_same_chunks_as_the_same_text_registered_inline`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                               | 確認済み   |
| CHK-02     | 見出しを持たない文書は文書全体を 1 チャンクとして扱う                             | `chunker.rs::document_without_headings_is_one_chunk`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                             | 確認済み   |
| CHK-03     | チャンクの最大サイズは設計書で確定する                                            | `chunker.rs::unicode_split_and_heading_context`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                  | 確認済み   |
| DIF-01     | サーバーは key・path 単位で embedding record を管理す…                            | `tests/coverage.rs::hash_is_computed_by_the_server_after_normalization_and_client_hash_is_not_trusted` / `tests/doclink.rs::renaming_a_file_whose_path_is_its_identifier_replaces_the_old_document` / `tests/realistic.rs::documents_with_different_content_keep_their_own_vectors_across_series`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                | 確認済み   |
| DIF-02     | upsert 時に同一 key・path で一致するハッシュの record が…                         | `tests/coverage.rs::identical_content_is_embedded_once_per_key_and_path` / `tests/coverage.rs::hash_is_computed_by_the_server_after_normalization_and_client_hash_is_not_trusted` / `tests/doclink.rs::moving_and_renaming_a_file_under_a_stable_identifier_does_not_embed_again` / `tests/doclink.rs::filling_a_missing_embedding_after_a_size_change_does_not_embed_everything_again` / `tests/gaps.rs::bom_and_line_ending_differences_do_not_cause_re_embedding` / `tests/local.rs::local_db_does_not_re_embed_identical_documents` / `tests/realistic.rs::documents_with_different_content_keep_their_own_vectors_across_series` / `tests/realistic.rs::re_upserting_identical_content_does_not_embed_again_and_search_is_unchanged` / `tests/source.rs::a_document_registered_by_an_older_version_keeps_working_and_is_not_embedded_again` / `tests.rs::streamable_http_preserves_go_database_and_sync_contract` / `tests.rs::sync_after_recovery_fills_the_missing_embeddings_instead_of_skipping` / `tests.rs::complete_documents_are_skipped_without_calling_embedding` | 確認済み   |
| DIF-03     | upsert 時にハッシュが一致しない場合は新規 record を作成し、同一 …                 | `tests/doclink.rs::an_edited_file_replaces_the_old_text_once_it_is_synced_again` / `tests/spec.rs::content_change_moves_only_that_series_and_removes_unreferenced_record`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                        | 確認済み   |
| EMB-01     | Embedding はチャンク単位で生成する                                                | `tests.rs::embedding_failure_in_sync_is_reported_per_document_with_identifiers`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                  | 確認済み   |
| EMB-02     | openai は設定されたモデルと次元数（既定 text-embedding-3…                         | `tests/spec.rs::startup_fails_when_stored_embeddings_do_not_match_the_configured_dim`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            | 確認済み   |
| DOC-01     | 文書の本文は UTF-8 のみを受け付ける。不正な UTF-8 のバイトを含む本…               | `tests/spec/ops.rs::invalid_utf8_body_is_reported_as_a_failure_not_replaced`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     | 確認済み   |
| DOC-02     | url で取得する本文と local_path で読む本文は、それぞれ 10 M…                      | `tests/gaps.rs::redirecting_to_a_non_http_scheme_is_refused` / `tests/gaps.rs::redirecting_to_a_url_with_credentials_is_refused` / `tests/gaps.rs::target_validation_refuses_private_addresses_and_non_http_schemes` / `tests/spec/ops.rs::redirects_are_followed_up_to_five_times` / `tests/spec.rs::fetch_enforces_the_ten_mib_body_limit` / `tests/spec.rs::fetch_follows_redirects_but_stops_beyond_the_limit`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                               | 確認済み   |
| DOC-03     | クライアントが渡す hash は信頼せず、無視する。サーバーは、正規化（先頭の …        | `tests/coverage.rs::hash_is_computed_by_the_server_after_normalization_and_client_hash_is_not_trusted` / `tests/gaps.rs::bom_and_line_ending_differences_do_not_cause_re_embedding` / `tests/gaps.rs::a_bom_in_the_middle_is_content_and_makes_the_document_different`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                           | 確認済み   |
| DOC-04     | url 取得で、Content-Type が text/ 系以外の応答は、失敗と…                         | `tests/ambiguity.rs::fetch_accepts_a_response_without_content_type`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              | 確認済み   |
| DOC-05     | 1 行が 64 KiB（65,536 バイト）以上の文書は、その文書だけを失敗と…                 | `tests/ambiguity.rs::a_line_of_64_kib_or_more_fails_only_that_document`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                          | 確認済み   |
| DOC-06     | local_path は、.. を含まない絶対パスだけを受け付ける。シンボリック…               | `tests/ambiguity.rs::local_path_follows_symlinks_and_checks_the_resolved_target` / `tests/ambiguity.rs::local_path_rejects_parent_references_and_relative_paths` / `tests/doclink.rs::paths_series_and_symlinked_locations_round_trip_exactly`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   | 確認済み   |
| SRC-01     | local_path から登録した文書は、チャンクの本文を DB にコピーして持…                | `tests/coverage.rs::local_path_is_read_but_its_body_is_never_stored` / `tests/doclink.rs::removing_documents_from_the_index_never_touches_the_original_files` / `tests/source.rs::only_documents_without_an_original_file_keep_their_body_in_the_database`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                       | 確認済み   |
| SRC-02     | query は、local_path から登録した文書のチャンクの本文を、検索の…                  | `tests/doclink.rs::an_edited_file_replaces_the_old_text_once_it_is_synced_again` / `tests/doclink.rs::a_file_document_returns_the_same_chunks_as_the_same_text_registered_inline` / `tests/doclink.rs::changing_the_chunk_size_does_not_make_unchanged_files_unsearchable` / `tests/source.rs::query_returns_the_body_restored_from_the_original_file_in_every_mode` / `tests/source.rs::the_restored_body_is_normalized_like_at_registration`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   | 確認済み   |
| SRC-03     | チャンクの内容ハッシュ（本文の SHA-256）を保存する。Embedding …                   | `tests/source.rs::a_missing_embedding_of_a_file_document_is_filled_by_chunk_hash`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                | 確認済み   |
| SRC-04     | 実ファイルが読めない文書（消えた・権限がない）と、実ファイルの内容が登録時と一致… | `tests/source.rs::a_missing_original_file_is_skipped_with_a_warning_and_other_documents_still_match` / `tests/source.rs::a_changed_original_file_is_skipped_until_it_is_registered_again`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                        | 確認済み   |
| SRC-05     | 同じ内容（内容ハッシュが同じ）の文書を、別の場所の local_path から登…             | `tests/doclink.rs::moving_and_renaming_a_file_under_a_stable_identifier_does_not_embed_again` / `tests/doclink.rs::two_series_sharing_one_record_each_keep_their_own_file_location` / `tests/doclink.rs::a_database_of_an_older_version_keeps_its_locations_per_series` / `tests/source.rs::registering_the_same_content_from_another_location_updates_the_location_without_embedding`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                           | 確認済み   |
| SRC-06     | 旧版で登録した文書（実ファイルの場所を持たず、本文を DB に持つ）は、そのまま…     | `tests/source.rs::a_document_registered_by_an_older_version_keeps_working_and_is_not_embedded_again`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                             | 確認済み   |
| SRC-07     | local_path から登録した文書の本文の復元（SRC-02）は、その文書を…                  | `tests/doclink.rs::changing_the_chunk_size_does_not_make_unchanged_files_unsearchable` / `tests/doclink.rs::a_record_of_an_older_version_is_pinned_to_the_current_size_by_the_next_sync` / `tests/doclink.rs::filling_a_missing_embedding_after_a_size_change_does_not_embed_everything_again` / `tests/doclink.rs::a_database_of_an_older_version_gets_the_chunk_size_column_without_a_value`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   | 確認済み   |
| FID-01     | 文書を識別する値の正式な名前は file_id とする。KEY・series の…                    | `tests/fileid.rs::file_id_and_path_are_two_names_for_the_same_document` / `tests/fileid.rs::delete_documents_accepts_file_ids_or_paths`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                          | 確認済み   |
| FID-02     | 出力で文書の識別子を返す箇所（検索結果の各項目・upsert_documents…                 | `tests/fileid.rs::outputs_carry_the_same_value_under_both_names`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 | 確認済み   |
| FID-03     | 内部（DB・コード）の名前も file_id とする。旧版の DB（識別子の列が…               | `tests/fileid.rs::a_database_of_an_older_version_gets_the_file_id_column_once`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   | 確認済み   |
| UPS-OUT-01 | 処理結果として以下を返す: 処理したドキュメント数・スキップしたドキュメント数・…   | `tests.rs::embedding_failure_in_sync_is_reported_per_document_with_identifiers`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                  | 確認済み   |
| UPS-OUT-02 | 一部ドキュメントの Embedding が失敗した場合も処理を継続し、失敗情報を…            | `tests/coverage.rs::partial_embedding_failure_is_reported_per_chunk_and_the_next_upsert_fills_only_the_gap` / `tests/gaps.rs::a_document_with_an_empty_path_or_two_sources_fails_only_that_document` / `tests.rs::embedding_failure_in_sync_is_reported_per_document_with_identifiers`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                           | 確認済み   |
| DEL-01     | 指定 series を、指定 paths に対応する embedding rec…                              | `tests/coverage.rs::delete_documents_reports_counts_and_removes_every_chunk_embedding_and_link` / `tests/doclink.rs::removing_documents_from_the_index_never_touches_the_original_files` / `tests/gaps.rs::deleting_from_one_series_keeps_the_document_searchable_in_the_other_series` / `tests/spec.rs::delete_documents_detaches_series_removes_orphans_and_warns_on_missing_path`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                             | 確認済み   |
| DEL-02     | 存在しないパスが指定された場合はそのパスをスキップし、処理結果に警告として含める… | `tests/ambiguity.rs::delete_documents_treats_a_path_missing_from_the_series_as_missing` / `tests/coverage.rs::delete_documents_reports_counts_and_removes_every_chunk_embedding_and_link` / `tests/gaps.rs::a_path_existing_only_in_another_series_is_skipped_and_stays_searchable` / `tests/spec.rs::delete_documents_detaches_series_removes_orphans_and_warns_on_missing_path`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                | 確認済み   |
| DEL-03     | KEY 内の全 record から指定 series を一括除去する MCP ツ…                          | `tests/doclink.rs::removing_documents_from_the_index_never_touches_the_original_files` / `tests/spec.rs::delete_series_removes_unshared_records_and_keeps_shared_ones`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                           | 確認済み   |
| LEX-01     | クエリ語に基づき登録済みチャンクテキストに対して語彙一致スコアを算出する。ID …    | `search.rs::ascii_ids_stay_whole_next_to_japanese` / `tests/spec.rs::lex_adds_whole_query_bonus_and_id_bonus` / `tests/spec.rs::bm25_b_is_honored_including_zero` / `tests/spec.rs::japanese_sentence_query_reaches_documents_through_lex`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                       | 確認済み   |
| LEX-02     | 語彙一致は、日本語の文章（スペースや記号で区切られない連続した日本語）の質問でも… | `search.rs::japanese_sentence_is_split_at_script_boundaries` / `search.rs::katakana_runs_need_three_characters` / `search.rs::short_runs_are_dropped_and_punctuation_breaks_runs` / `search.rs::repeated_terms_are_counted_once`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 | 確認済み   |
| LEX-03     | 語彙一致（BM25）の対象は、チャンクの見出し階層パスと本文とする。全文 GRE…         | `tests/doclink.rs::moving_and_renaming_a_file_under_a_stable_identifier_does_not_embed_again` / `tests/spec.rs::file_name_in_question_finds_the_file_even_when_body_lacks_the_name` / `tests/spec.rs::file_name_is_matched_against_the_real_location_not_the_identifier` / `tests/spec.rs::heading_path_is_searched_by_lex`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      | 確認済み   |
| GRP-01     | literal 一致で検出する全文 GREP signal を提供する（PHIL…                          | `tests.rs::all_returns_merged_pool_and_greps_only_literals`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      | 確認済み   |
| GRP-02     | GREP signal は Embedding/BM25 で取りこぼされる特殊用…                             | `tests/coverage3.rs::grep_catches_symbol_only_terms_that_lex_and_emb_miss`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                       | 確認済み   |
| SC-01      | Embedding スコアと語彙スコアを統合して候補をソートする。統合方式は設計…           | `tests/spec.rs::hybrid_fuses_emb_and_lex_ranks_with_rrf` / `tests/spec.rs::hybrid_falls_back_to_emb_when_lex_hardly_hits`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                        | 確認済み   |
| RR-01      | mode=rerank のときだけ、統合スコア上位を並べ替える。openai は…                    | `tests.rs::streamable_http_preserves_go_database_and_sync_contract`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              | 確認済み   |
| RR-02      | openai の Rerank に失敗した場合、明示設定されているローカル Re…                   | `tests.rs::all_returns_merged_pool_and_greps_only_literals`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      | 確認済み   |
| RR-03      | Rerank に渡す候補数の上限は top_n × rerank.factor …                               | `tests/spec.rs::rerank_sends_top_n_times_factor_candidates_and_keeps_the_rest_after_them` / `tests/spec.rs::rerank_truncates_preview_by_characters_for_japanese`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 | 確認済み   |
| RR-04      | 欠けた点・範囲外の識別子・不正な点を黙って捨てず warnings に記録する。…           | `tests/spec.rs::rerank_candidates_without_a_score_are_reported_and_placed_after_the_scored_ones` / `tests/spec.rs::rerank_out_of_range_id_is_reported_in_warnings` / `tests/spec.rs::rerank_invalid_score_is_reported_and_the_candidate_is_treated_as_unscored` / `tests/spec.rs::rerank_score_zero_is_a_valid_score`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            | 確認済み   |
| ALL-01     | mode=all（デフォルト）では、Embedding と BM25 は、それぞ…                         | `search.rs::pool_keeps_best_chunk_of_each_top_document` / `search.rs::pool_caps_documents_at_seven_even_for_large_top` / `search.rs::pool_handles_short_and_empty_rankings` / `tests/realistic.rs::all_candidate_pool_is_bounded_even_when_every_chunk_matches` / `tests/spec.rs::all_orders_by_signal_count_then_emb_then_chunk_order` / `tests/spec.rs::all_merges_per_signal_top_n_and_reports_stage_stats` / `tests/spec.rs::all_includes_best_chunk_of_each_top_document` / `tests.rs::all_returns_merged_pool_and_greps_only_literals`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     | 確認済み   |
| QRY-DEG-01 | 呼び出し側が lexical_fallback: true を指定したときだけ、…                         | `tests/gaps.rs::an_invalid_json_embedding_response_degrades_only_with_lexical_fallback` / `tests/gaps.rs::a_wrong_dimension_embedding_response_degrades_only_with_lexical_fallback` / `tests/gaps.rs::an_embedding_timeout_degrades_only_with_lexical_fallback` / `tests/spec.rs::all_degrades_to_lex_and_grep_when_embedding_fails_and_fallback_is_requested` / `tests/spec.rs::embedding_failure_is_an_error_unless_lexical_fallback_is_requested` / `tests.rs::lexical_fallback_argument_reaches_the_query_through_mcp`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                       | 確認済み   |
| QRY-LCK-01 | query は、同じ KEY に対する書き込み系操作（sync_document…                         | `tests/spec/ops.rs::query_does_not_wait_for_a_stalled_sync_on_the_same_key` / `tests/spec/ops.rs::query_reads_key_state_and_chunks_in_one_snapshot`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              | 確認済み   |
| QLT-01     | 次の 4 種類の質問のすべてで、同じ品質目標（QLT-02）を満たす。①日本語の…           | scripts/eval/（make eval） / `tests/spec.rs::japanese_sentence_query_reaches_documents_through_lex`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              | 評価で確認 |
| QLT-02     | 固定の評価セットで、mode=all（top_n=10）の文書再現率が QLT-…                      | scripts/eval/（make eval）                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                       | 評価で確認 |
| QLT-03     | コマンド1つで provider を指定して評価を再実行でき、QLT-01 の種…                   | scripts/eval/（make eval）                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                       | 評価で確認 |
| QLT-04     | 呼び出し側が判定できる量に収めるため、mode=all（top_n=10）の返却…                 | scripts/eval/（make eval）                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                       | 評価で確認 |
| SPC-01     | 質問の文章の中に、特殊な語（ID・ファイル名・識別子・コード上の名前。数字・ハイ…   | `search.rs::quoted_phrases_are_extracted_from_all_quote_styles` / `search.rs::special_terms_detect_special_words_but_not_general_ones` / `search.rs::special_terms_include_words_mixing_letters_and_digits` / `tests/spec.rs::file_name_in_question_finds_the_file_even_when_body_lacks_the_name` / `tests/spec.rs::quoted_phrase_in_question_is_grepped_without_literals` / `tests/spec.rs::letter_digit_word_in_question_is_grepped_without_literals`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                          | 確認済み   |
| SPC-02     | 一般語（名詞・動詞・助詞など）は、自動では GREP しない（ほぼ全チャンクに一…       | `search.rs::special_terms_detect_special_words_but_not_general_ones` / `tests/spec.rs::general_words_are_not_grepped_automatically`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              | 確認済み   |
| SPC-03     | literals は、呼び出し側が確実に探したい語を、サーバーの検出に追加する手…          | `tests.rs::all_returns_merged_pool_and_greps_only_literals`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      | 確認済み   |
| SPC-04     | 特殊な語の検出規則は設計書で確定する。評価セットで、見逃しと取りすぎの両方を測る  | scripts/eval/（make eval）                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                       | 評価で確認 |
| QRY-OUT-01 | 検索結果には文書パス・見出し階層パス・チャンクテキスト・スコア・スコア内訳（em…   | `tests/coverage3.rs::query_results_carry_path_heading_text_scores_series_and_origin_signals`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     | 確認済み   |
| QRY-OUT-02 | 各検索ステージ（embedding / lexical / grep / rer…                                 | `tests/spec.rs::all_merges_per_signal_top_n_and_reports_stage_stats`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                             | 確認済み   |
| QRY-OUT-03 | 各チャンクが「どの signal でヒットしたか」を origin_signal…                       | `tests/spec.rs::all_orders_by_signal_count_then_emb_then_chunk_order` / `tests.rs::streamable_http_preserves_go_database_and_sync_contract`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      | 確認済み   |
| MNG-01     | KEY 別のインデックス一覧（KEY・series 一覧・doc 数・chunk…                        | `tests/coverage.rs::delete_documents_reports_counts_and_removes_every_chunk_embedding_and_link` / `tests/coverage.rs::list_indexes_reports_counts_series_and_timestamps`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                         | 確認済み   |
| MNG-02     | 指定 KEY を削除する場合、即時の物理削除ではなくゴミ箱投入操作（FNC-00…            | `tests.rs::streamable_http_preserves_go_database_and_sync_contract`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              | 確認済み   |
| SYN-01     | サーバーは sync_documents の documents を、当該 ke…                               | `tests/doclink.rs::an_empty_list_detaches_every_file_document_and_leaves_the_files_alone` / `tests.rs::streamable_http_preserves_go_database_and_sync_contract`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                  | 確認済み   |
| SYN-02     | documents の各要素には、既存の upsert_documents と同…                             | `tests.rs::sync_after_recovery_fills_the_missing_embeddings_instead_of_skipping`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 | 確認済み   |
| SYN-03     | 処理完了後、当該 key・series に既存登録されているが document…                     | `tests/doclink.rs::renaming_a_file_whose_path_is_its_identifier_replaces_the_old_document` / `tests/doclink.rs::a_file_left_out_of_the_list_disappears_from_search_and_returns_when_restored` / `tests/doclink.rs::an_empty_list_detaches_every_file_document_and_leaves_the_files_alone` / `tests/spec.rs::sync_reservations_heal_on_resync_and_sweep_collects_only_orphans` / `tests.rs::streamable_http_preserves_go_database_and_sync_contract`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              | 確認済み   |
| SYN-04     | 過去に削除予約された path が、その後の sync_documents 呼び…                       | `tests/coverage.rs::reservation_is_kept_when_the_path_fails_and_released_when_it_succeeds` / `tests/coverage.rs::changed_content_after_reservation_collects_the_old_record_before_releasing` / `tests/doclink.rs::a_file_left_out_of_the_list_disappears_from_search_and_returns_when_restored` / `tests/spec.rs::sync_reservations_heal_on_resync_and_sweep_collects_only_orphans`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              | 確認済み   |
| SYN-05     | sync_documents は処理完了を待たず、一意な job_id を即座に…                        | `tests/coverage3.rs::sync_returns_a_unique_job_id_at_once_and_runs_in_the_background`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            | 確認済み   |
| SYN-06     | get_sync_status は job_id を受け取り、ジョブの進捗（処理…                         | `tests/coverage.rs::missing_or_empty_inputs_are_rejected_without_changing_data` / `tests/gaps.rs::sync_status_is_forgotten_beyond_the_retention_of_one_hundred_jobs` / `tests/gaps.rs::arguments_of_the_wrong_type_are_rejected_without_changing_data` / `tests/spec/ops.rs::sync_status_errors_is_always_an_array`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              | 確認済み   |
| SYN-07     | ジョブの状態はメモリ上にのみ保持し、永続化しない。サーバー再起動でジョブ状態が失… | `tests/coverage3.rs::sync_job_state_is_memory_only_and_gone_after_a_restart`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     | 確認済み   |
| SYN-08     | 同一 KEY に対する sync_documents は、同じ KEY を対象と…                           | `tests/coverage.rs::writes_waiting_on_the_lock_are_rejected_when_the_key_is_trashed_meanwhile` / `tests/gaps.rs::delete_documents_waits_for_a_running_sync_on_the_same_key` / `tests/gaps.rs::delete_series_waits_for_a_running_sync_on_the_same_key` / `tests/gaps.rs::schedule_delete_series_waits_for_a_running_sync_on_the_same_key` / `tests/gaps.rs::trash_index_waits_for_a_running_sync_on_the_same_key` / `tests/gaps.rs::a_second_sync_on_the_same_key_waits_until_the_first_one_finishes` / `tests/gaps.rs::jobs_waiting_on_the_key_lock_count_toward_the_limit_of_eight` / `tests/spec.rs::sync_blocks_other_writes_on_the_same_key_but_not_on_other_keys`                                                                                                                                                                                                                                                                                                                                                                                                           | 確認済み   |
| SYN-09     | 同時に実行中、または SYN-08 の排他の待機中にできる sync_docum…                    | `tests/gaps.rs::jobs_waiting_on_the_key_lock_count_toward_the_limit_of_eight` / `tests/spec/ops.rs::ninth_concurrent_sync_is_rejected_with_an_explicit_error`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                    | 確認済み   |
| GC-01      | schedule_delete_series は指定 key・series を即…                                   | `tests/spec.rs::scheduled_series_is_deleted_after_retention_and_shared_records_survive` / `tests.rs::streamable_http_preserves_go_database_and_sync_contract`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                    | 確認済み   |
| GC-02      | series 単位（GC-01 由来）・path 単位（SYN-03 由来）いず…                          | `tests/coverage.rs::delete_series_clears_only_its_series_reservation_while_key_disposal_clears_all` / `tests/coverage.rs::reservation_is_collected_exactly_when_the_retention_period_has_passed` / `tests/gaps.rs::reservation_sweep_keeps_a_record_still_referenced_by_another_series` / `tests/spec/ops.rs::reservation_sweep_is_recorded_with_key_series_path_and_time` / `tests/spec.rs::scheduled_series_is_deleted_after_retention_and_shared_records_survive` / `tests/spec.rs::sync_reservations_heal_on_resync_and_sweep_collects_only_orphans` / `tests/spec.rs::sweep_defers_reservations_of_a_trashed_key_until_restored` / `tests/strengthen.rs::retention_period_is_counted_in_days_of_86400_seconds`                                                                                                                                                                                                                                                                                                                                                              | 確認済み   |
| GC-03      | 起動時の削除予約処理は、サーバーが MCP の待受を始める前に完了させる（起動直…      | `tests/coverage3.rs::expired_reservations_are_swept_before_the_server_answers_mcp_requests`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      | 確認済み   |
| GC-04      | 削除予約の物理削除に個別失敗した場合、ログに記録し処理を継続する。失敗した予約は… | `tests/coverage.rs::one_failing_disposal_does_not_stop_the_others_and_is_retried_next_time`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      | 確認済み   |
| GC-05      | sync_documents のバックグラウンド処理は、リクエストの生存期間から…                | `tests/gaps.rs::a_sync_job_continues_after_the_client_disconnects` / `tests/spec.rs::shutdown_marks_a_running_sync_job_failed`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   | 確認済み   |
| TRS-01     | ユーザーは管理 SKILL を通じて、KEY メタデータ（MNG-01）を見た上…                  | `tests/coverage.rs::trash_and_restore_error_paths_and_listing`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   | 確認済み   |
| TRS-02     | ゴミ箱状態の KEY を指定して query が呼ばれた場合、検索は実行せず、対…             | `tests/spec.rs::trashed_key_rejects_every_tool_with_key_trashed_and_restore_keeps_data` / `tests.rs::streamable_http_preserves_go_database_and_sync_contract`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                    | 確認済み   |
| TRS-03     | ゴミ箱状態の KEY に対して upsert_documents / sync_…                               | `tests/coverage.rs::writes_waiting_on_the_lock_are_rejected_when_the_key_is_trashed_meanwhile` / `tests/gaps.rs::every_tool_on_a_trashed_key_fails_with_key_trashed_and_names_restore_index` / `tests/spec.rs::trashed_key_rejects_every_tool_with_key_trashed_and_restore_keeps_data`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                           | 確認済み   |
| TRS-04     | ユーザーは管理 SKILL を通じて、現在ゴミ箱に入っている KEY の一覧（投…             | `tests/coverage.rs::trash_and_restore_error_paths_and_listing` / `tests/gaps.rs::trashed_key_listing_shows_the_trashed_time_and_the_remaining_retention`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                         | 確認済み   |
| TRS-05     | ユーザーは管理 SKILL を通じて、ゴミ箱内の KEY を自動最終処分前に選択…             | `tests/coverage.rs::trash_and_restore_error_paths_and_listing` / `tests/gaps.rs::a_restored_key_returns_the_same_search_results_as_before_trashing` / `tests/spec.rs::trashed_key_rejects_every_tool_with_key_trashed_and_restore_keeps_data` / `tests/spec.rs::sweep_defers_reservations_of_a_trashed_key_until_restored` / `tests.rs::streamable_http_preserves_go_database_and_sync_contract`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 | 確認済み   |
| TRS-06     | ゴミ箱に投入された KEY は、投入時点から一定期間（デフォルト 3 日）経過後…         | `server.rs::expiry_includes_the_boundary_second` / `tests/coverage.rs::trash_and_restore_error_paths_and_listing` / `tests/coverage.rs::delete_series_clears_only_its_series_reservation_while_key_disposal_clears_all` / `tests/coverage.rs::reservation_is_collected_exactly_when_the_retention_period_has_passed` / `tests/coverage.rs::one_failing_disposal_does_not_stop_the_others_and_is_retried_next_time` / `tests/spec/ops.rs::trash_section_is_optional_with_documented_defaults` / `tests/spec.rs::sweep_purges_only_expired_trashed_keys` / `tests/spec.rs::sweep_defers_reservations_of_a_trashed_key_until_restored` / `tests/strengthen.rs::retention_period_is_counted_in_days_of_86400_seconds`                                                                                                                                                                                                                                                                                                                                                                | 確認済み   |
| TRS-07     | 自動最終処分を実行したときは、対象 KEY・実行日時を、運用ログ（INFO レベ…          | `tests/spec/ops.rs::final_disposal_of_a_trashed_key_is_recorded_with_key_and_time` / `tests/spec/ops.rs::reservation_sweep_is_recorded_with_key_series_path_and_time` / `tests/spec/ops.rs::processing_status_is_logged_for_startup_upsert_and_sync`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                             | 確認済み   |
| ERR-01     | 「指定 KEY が存在しない」と「KEY がゴミ箱状態である」を、クライアントが…          | `tests/gaps.rs::every_tool_on_a_trashed_key_fails_with_key_trashed_and_names_restore_index` / `tests/gaps.rs::an_internal_failure_is_reported_with_the_internal_error_identifier` / `tests/gaps.rs::an_invalid_json_embedding_response_degrades_only_with_lexical_fallback` / `tests/gaps.rs::a_wrong_dimension_embedding_response_degrades_only_with_lexical_fallback` / `tests/gaps.rs::an_embedding_timeout_degrades_only_with_lexical_fallback` / `tests/spec.rs::trashed_key_rejects_every_tool_with_key_trashed_and_restore_keeps_data` / `tests/spec.rs::unregistered_key_is_key_not_found_and_series_is_only_a_filter` / `tests/spec.rs::embedding_failure_is_an_error_unless_lexical_fallback_is_requested` / `tests.rs::streamable_http_preserves_go_database_and_sync_contract` / `tests.rs::embedding_failure_in_sync_is_reported_per_document_with_identifiers` / `tests.rs::query_embedding_failure_is_coded_in_every_embedding_mode`                                                                                                                              | 確認済み   |
| EXT-01     | openai の Embedding と LLM Rerank は OpenAI…                                      | `tests/coverage3.rs::openai_is_used_for_embedding_and_rerank_with_the_key_and_configured_models`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 | 確認済み   |
| EXT-02     | HTTP/HTTPS クライアント — url 指定ドキュメントのコンテンツ取得…                   | `network.rs::ssrf_table_non_public_ipv4_rules_and_their_boundaries` / `network.rs::ssrf_table_ipv6_rules_and_ipv4_mapped_addresses` / `network.rs::ssrf_table_url_validation` / `tests/spec.rs::fetch_refuses_private_targets_by_default_without_connecting` / `tests/spec.rs::fetch_returns_text_rejects_non_text_and_reports_http_errors` / `tests/spec.rs::fetch_times_out_on_a_slow_server` / `tests/spec.rs::upsert_refuses_a_private_url_by_default`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                       | 確認済み   |
| EXT-03     | url 指定ドキュメントのコンテンツ取得（EXT-02）は、既定で無効とする。設…           | `tests/spec.rs::url_fetching_is_disabled_by_default_and_never_touches_the_network`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                               | 確認済み   |
| CFG-01     | 設定は、固定パス ~/.doc-db/doc-db.yaml から読む（CLI …                            | `tests/spec.rs::config_expands_home_prefix` / `tests/spec.rs::missing_config_file_is_created_and_existing_one_is_preserved`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      | 確認済み   |
| CFG-02     | 設定は、起動時に 1 回だけ読む。稼働中の再読み込みはしない（変更時は再起動する…    | —                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                | 未検証     |
| CFG-03     | 未知のキー・型の不一致・値域外・必須項目の欠落は起動を中止する。必須項目は se…    | `config.rs::example_loads_and_unknown_keys_are_rejected_naming_the_key_in_every_section` / `tests/ambiguity.rs::only_the_documented_config_keys_may_be_omitted` / `tests/spec.rs::bm25_b_defaults_to_075_when_omitted` / `tests/spec.rs::config_requires_core_sections_and_defaults_optional_inference_sections` / `tests/spec.rs::config_rejects_unknown_keys_wrong_types_and_out_of_range_values`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              | 確認済み   |
| CLI-01     | コマンドラインの引数は、--version（-v）・--show-config・…                         | `tests/ambiguity.rs::unknown_command_line_arguments_are_rejected_instead_of_starting_the_server`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 | 確認済み   |
| VER-01     | 設計書・要件定義書に書いた挙動は、実装で動作する                                  | —                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                | 手動       |
| VER-02     | 要件・設計の挙動の記述は、それを確認するテストまたは測定に対応づける。対応表は …  | —                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                | 手動       |
| VER-03     | 設計と実装が食い違ったときは、どちらを正とするかを決め、同じ変更で、もう一方を直… | —                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                | 手動       |
| NFR-01     | 複数ユーザーの同時クエリに対応すること                                            | `tests/coverage3.rs::concurrent_queries_and_writes_do_not_break_each_other` / `tests/gaps.rs::concurrent_queries_on_the_same_key_see_one_version_of_a_rewritten_document` / `tests/spec/ops.rs::query_does_not_wait_for_a_stalled_sync_on_the_same_key`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                          | 確認済み   |
| NFR-02     | インデックスストレージは並行アクセスに耐えること（詳細は設計書で確定）            | `tests/coverage3.rs::concurrent_queries_and_writes_do_not_break_each_other` / `tests/gaps.rs::concurrent_queries_on_the_same_key_see_one_version_of_a_rewritten_document`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                        | 確認済み   |
| NFR-03     | サーバーは MCP プロトコル準拠の HTTP transport で MCP …                           | `tests.rs::streamable_http_preserves_go_database_and_sync_contract`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              | 確認済み   |
| NFR-04     | API キーは必要な provider に限り環境変数で管理し、クライアントに公…               | `tests/strengthen.rs::api_key_never_appears_in_responses_even_when_the_upstream_error_body_echoes_it`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            | 確認済み   |
| NFR-05     | サーバーが停止した場合、既存インデックスデータは失われないこと（データ保護）      | `tests/coverage3.rs::indexed_data_survives_a_server_restart` / `tests/gaps.rs::stopping_during_a_write_leaves_only_complete_documents`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                           | 確認済み   |
| NFR-06     | サーバーのエラーおよび処理状況をログとして出力すること（運用性）                  | `tests/spec/ops.rs::final_disposal_of_a_trashed_key_is_recorded_with_key_and_time` / `tests/spec/ops.rs::processing_status_is_logged_for_startup_upsert_and_sync`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                | 確認済み   |
| NFR-07     | 稼働率・フェイルオーバー要件はスコープ外とする（内部開発ツールであり外部公開・本… | —                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                | 手動       |
| NFR-08     | クエリ応答時間の目標値は TBD-003 で確定する                                       | —                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                | 手動       |
| CMP-01     | 既存の呼び出し側（doc-link など）が使う、ツールの引数・応答の項目・エラ…          | `tests/compat.rs::doc_link_call_sequence_and_response_shapes_stay_compatible` / `tests/doclink.rs::paths_series_and_symlinked_locations_round_trip_exactly`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      | 確認済み   |

**件数**: 確認済み 89 / 未検証 1 / 未達 0 / 評価で確認 7 / 手動 5（要件 102 件）

**未検証・未達の ID**: `CFG-02`

**設計の節とテスト**（テストのコメントに `DES §6.4` のように書かれたもの）:

| 設計の節  | テスト                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     |
| --------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| DES §4.1  | `tests/spec.rs::startup_fails_when_stored_embeddings_do_not_match_the_configured_dim`                                                                                                                                                                                                                                                                                                                                                                                                                      |
| DES §4.4  | `tests/spec.rs::content_change_moves_only_that_series_and_removes_unreferenced_record`                                                                                                                                                                                                                                                                                                                                                                                                                     |
| DES §4.5  | `tests/coverage.rs::delete_series_clears_only_its_series_reservation_while_key_disposal_clears_all`                                                                                                                                                                                                                                                                                                                                                                                                        |
| DES §4.6  | `tests/coverage.rs::writes_waiting_on_the_lock_are_rejected_when_the_key_is_trashed_meanwhile`                                                                                                                                                                                                                                                                                                                                                                                                             |
| DES §6.2  | `tests/spec.rs::lex_adds_whole_query_bonus_and_id_bonus`                                                                                                                                                                                                                                                                                                                                                                                                                                                   |
| DES §6.3  | `tests/spec.rs::hybrid_fuses_emb_and_lex_ranks_with_rrf` / `tests/spec.rs::hybrid_falls_back_to_emb_when_lex_hardly_hits`                                                                                                                                                                                                                                                                                                                                                                                  |
| DES §6.5  | `tests/spec.rs::all_orders_by_signal_count_then_emb_then_chunk_order`                                                                                                                                                                                                                                                                                                                                                                                                                                      |
| DES §7.2  | `network.rs::ssrf_table_non_public_ipv4_rules_and_their_boundaries` / `network.rs::ssrf_table_ipv6_rules_and_ipv4_mapped_addresses` / `network.rs::ssrf_table_url_validation` / `tests/spec.rs::fetch_refuses_private_targets_by_default_without_connecting` / `tests/spec.rs::fetch_enforces_the_ten_mib_body_limit` / `tests/spec.rs::fetch_times_out_on_a_slow_server` / `tests/spec.rs::fetch_follows_redirects_but_stops_beyond_the_limit` / `tests/spec.rs::upsert_refuses_a_private_url_by_default` |
| DES §8.2  | `tests/spec.rs::sweep_purges_only_expired_trashed_keys`                                                                                                                                                                                                                                                                                                                                                                                                                                                    |
| DES §8.5  | `tests/spec.rs::sweep_defers_reservations_of_a_trashed_key_until_restored`                                                                                                                                                                                                                                                                                                                                                                                                                                 |
| DES §9    | `tests/spec.rs::config_expands_home_prefix`                                                                                                                                                                                                                                                                                                                                                                                                                                                                |
| DES §9.1  | `tests/spec/ops.rs::trash_section_is_optional_with_documented_defaults` / `tests/spec.rs::config_requires_core_sections_and_defaults_optional_inference_sections` / `tests/spec.rs::config_rejects_unknown_keys_wrong_types_and_out_of_range_values` / `tests/spec.rs::missing_config_file_is_created_and_existing_one_is_preserved`                                                                                                                                                                       |
| DES §10   | `tests/spec.rs::api_key_is_required_at_startup_with_the_documented_fallback`                                                                                                                                                                                                                                                                                                                                                                                                                               |
| DES §10.2 | `tests/coverage.rs::partial_embedding_failure_is_reported_per_chunk_and_the_next_upsert_fills_only_the_gap` / `tests.rs::embedding_failure_in_sync_is_reported_per_document_with_identifiers` / `tests.rs::sync_after_recovery_fills_the_missing_embeddings_instead_of_skipping` / `tests.rs::only_the_missing_chunk_is_embedded_again` / `tests.rs::repair_failure_keeps_documents_linked_and_the_next_sync_repairs_them`                                                                                 |

**要件表にない ID を参照しているテスト**（機能の見出し `FNC-*` など）:

| ID      | テスト                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                           |
| ------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| FNC-001 | `tests/coverage.rs::missing_or_empty_inputs_are_rejected_without_changing_data` / `tests/coverage.rs::hash_is_computed_by_the_server_after_normalization_and_client_hash_is_not_trusted` / `tests/coverage.rs::local_path_is_read_but_its_body_is_never_stored` / `tests/gaps.rs::arguments_of_the_wrong_type_are_rejected_without_changing_data` / `tests/gaps.rs::a_document_with_an_empty_path_or_two_sources_fails_only_that_document` / `tests/spec.rs::fetch_returns_text_rejects_non_text_and_reports_http_errors` / `tests/spec.rs::read_local_enforces_absolute_path_no_parent_regular_file_and_size_limit` / `tests/spec.rs::upsert_url_and_local_path_sources_continue_past_failures` |
| FNC-002 | `tests/coverage.rs::missing_or_empty_inputs_are_rejected_without_changing_data` / `tests/gaps.rs::arguments_of_the_wrong_type_are_rejected_without_changing_data`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                |
| FNC-003 | `tests/coverage.rs::missing_or_empty_inputs_are_rejected_without_changing_data` / `tests/gaps.rs::arguments_of_the_wrong_type_are_rejected_without_changing_data` / `tests/spec/ops.rs::non_positive_top_n_means_the_default_of_ten` / `tests/spec.rs::unregistered_key_is_key_not_found_and_series_is_only_a_filter` / `tests.rs::query_embedding_failure_is_coded_in_every_embedding_mode` / `tests.rs::lexical_and_grep_modes_work_while_embedding_fails`                                                                                                                                                                                                                                     |

<!-- spec-matrix:end -->

- **単体テスト対象**: `store`（SQL クエリ正確性）、`chunker`（Markdown 分割境界）、`search`（コサイン類似度・BM25・RRF の計算結果）、`embedder`（リトライロジック）
- **統合テスト対象**: `upsert_documents` の series_keys 共有フロー（同一ハッシュで Embedding スキップされること）、`query` の mode 別結果差異、ゴミ箱投入・自動最終処分の削除動作
- **モック方針**: `Embedder` と `Fetcher` はインターフェース経由でモック可能にする。SQLite は通常の単体テストではインメモリ（`file::memory:`）を使用する
- **WAL 並行テスト**: WAL モードはファイルベースでしか有効化されない。並行アクセスの統合テスト（複数ゴルーチンの同時読み書き）は `os.MkdirTemp` で作成したテンポラリディレクトリに実 SQLite ファイルを使用する。インメモリ DB では WAL の挙動を検証できないため代替不可
- **KEY 単位排他（§4.3）**: `WithKeyLock` の直接排他性（同一 KEY ブロック / 異 KEY 非ブロック / 待機中 ctx キャンセル / 参照カウントによるエントリ解放）と、MCP ハンドラ層での排他（`sync_documents` 処理中の同一 KEY への `upsert_documents` / `trash_index` / 自動最終処分相当呼び出しがブロックされること = SYN-08）を検証する
- **削除予約と orphan 回収（§4.5 / §8.5）**: 予約の冪等性、`DetachSeriesFromPath` の即時切り離し（series 指定検索から直ちに消え、record は物理残存）、stale 予約行の無害性（復活済み record をスイープが壊さないこと）、`DeleteKey` / `DeleteSeriesAll` の予約除去（非対称込み）、共有 content_hash record の保全、`DeleteOrphanRecords` の orphan-only 性を回帰テストとして常時検証する
- **sync_documents（§5.4）**: job_id 即時返却（SYN-05）、検索最新性（欠落 path が sync 完了直後の series 指定検索に現れないこと = SYN-03）、自己修復の API 課金ゼロ（Embedder spy で呼び出し 0 回 = SYN-04）、空 desired-state の受理、リクエスト context 非依存・root context キャンセルでの failed 遷移（GC-05）を検証する
- **DIF-02 不変条件**: 同一 `key + path + content_hash` で Embedding を再計算しないことを Store 層・ハンドラ層・Embedder spy の 3 テストで常時保証する（これらのテストを壊す変更は不変条件の破壊を意味する）
- **KEY ゴミ箱状態と TOCTOU 対策（§4.6 / §5.5〜§5.7、FNC-007）**: `TrashKey` / `RestoreKey` / `ListTrashedKeys` / `IsTrashed` の正常系・多重投入エラー・存在しない KEY のエラー、`trash_index` 実行後に `query` が当該 KEY へ明示エラーを返すこと（空結果ではないこと）、ゴミ箱状態の KEY に対する書き込み系 5 ツールが拒否され `trashed_at` が変化しないこと、`WithKeyLock` 内での `IsTrashed` 再確認により事前チェック後の割り込み投入・復活が正しく反映されること（TOCTOU 回帰テスト）、`TrashWorker.runOnce` が保持期間超過分のみを処理し未超過分に触れないこと、`ListPendingDeletionsOlderThan` の cutoff 絞り込み・`SweepOnePendingDeletion` の単発処理、起動時マイグレーション（`trashed_at` カラムが存在しない DB に対して `ALTER TABLE` が実行されること）を検証する
- **ゴミ箱状態 KEY への削除予約先送り（§8.5 [MANDATORY]、レビュー回帰テスト）**: `sweepPendingDeletions`/`startupSweep` が、`marked_at` 超過済みでも対象 KEY が現在ゴミ箱状態なら `SweepOnePendingDeletion` を呼ばずスキップすること、`IsTrashed` 自体のエラーは silent failure にせず記録して継続すること、KEY を `trash_index` → 保持期間内の `restore_index` で復活させた場合に series データ（chunk）が失われていないことを検証する
- **シャットダウン時の Worker 待機（Go 参照実装。Rust 版に `Done()` はない。§8）**: `internal/trash.Worker.Done()` が `Start` の goroutine 終了後に close されること（`ctx` キャンセル前は close されないこと・キャンセル後は妥当な時間内に close されること）を検証する

### 11.2 検索品質の評価（QLT-02 / QLT-03） <!-- dl-k4geck -->

検索品質は、機能のテスト（§11.1）とは別に、実際の質問で測る。`make eval`（`scripts/eval/run_eval.py`）が、評価を 1 コマンドで再実行する。

- **コーパス**: このリポジトリの公開 Markdown（`README.md`、`CLAUDE.md`、`COMPETITORS.md`、`docs/**`、`.claude/skills/**`。`CHANGELOG.md` と旧版 SKILL の `mcp版` は含めない）。公開文書なので、リポジトリに置いたまま、誰でも再実行できる。社内文書などの大きなコーパスでの測定は、同じ形式の質問ファイルを `--queries` で渡して行う。
- **質問と正解の置き場**: `scripts/eval/queries.json`。各質問に、種類（`A` 日本語の長文／`B` 日本語の短い語／`C` 特殊な語（ID・ファイル名・識別子）を含む日本語の文章／`D` 英語）と、**引き当てるべき文書**（リポジトリ内の相対パス）を付ける。正解は、文書を読んで、その質問に答えている文書だけにする。迷った点は `scripts/eval/BASELINE.md` に残す。
- **実行**: 一時ディレクトリの `HOME`・DB・設定で、指定したバイナリを起動し、コーパスを `sync_documents` で登録して、質問ごとに `emb` / `lex` / `all`（C は `literals` ありも）を実行する。`--provider openai|local` で選べる。OpenAI の経路だけが API キーを環境変数から読み、公開コーパスを OpenAI に送り、費用が発生する。ローカル評価は、実行元のホームに準備済みのモデル（または `--models-dir` の指定先）を使って、評価用 doc-db 本体が TEI を起動する。コーパスは `1b20e33` に固定する。
- **出力**: 種類ごとの**文書再現率**（正解の文書のうち、候補に含まれた割合）、正解を全件取得した質問の数、**適合率**（返した文書のうち正解の割合）、返却チャンク数・返却文書数・コーパスに占める割合・応答の大きさ。再現率だけを見ると、候補を増やせば上がるため、**候補の量と一緒に読む**。
- **閾値の考え方**: `--min-recall`（種類ごとの `all` の再現率の下限）と `--max-avg-chunks`（返却チャンク数の平均の上限）で、基準を下回ると終了コード 1 になる。数値の基準は APP-001 の QLT-02 が決める。再現率の下限と、候補の量の上限を、**セットで**決める（片方だけでは、候補を増やして再現率を稼げる）。既定は、種類ごとの再現率 0.90 以上、返却チャンク数の平均 30 以下（QLT-02 / QLT-04。`make eval` の `EVAL_ARGS` の既定）。
- **基準値**: `scripts/eval/BASELINE.md`（測定日・版・質問数・種類別の表）。変更の前後で、同じ質問を測って比べる。

## 12. 使用する既存コンポーネント <!-- dl-12b9f3 -->

初版は新規プロジェクトのため再利用対象なし。以下の表の名称は Go 参照実装のものであり、Rust 版に同名の型・メソッドはない（対応は README のレイヤー構成）。FNC-006（desired-state 同期 + 削除予約 GC）は以下の既存コンポーネントを再利用して実装されている:

| コンポーネント                                                                     | 場所              | 利用方法                                                                                                                                                                         |
| ---------------------------------------------------------------------------------- | ----------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `upsertOne`（DIF-01〜03 差分管理）                                                 | `internal/mcp`    | `sync_documents` の documents 処理で無改造再利用（SYN-02）                                                                                                                       |
| `Store.DeleteSeriesAll`                                                            | `internal/store`  | series 全体予約のスイープで再利用（series-wide 予約行の同一 tx 除去を追加、§4.5 [MANDATORY]）                                                                                    |
| `Store.deleteRecordWithBM25Tx`                                                     | `internal/store`  | `DeleteOrphanRecords` の物理削除（chunks / embeddings / BM25 整合）で再利用                                                                                                      |
| `Store.DeleteKey`                                                                  | `internal/store`  | 自動最終処分（`internal/trash.Worker`）の削除実行。呼び出し側が `WithKeyLock` で囲む（§4.3。予約行の同一 tx 全行除去を追加）                                                     |
| `expiry.Worker` の Stats パターン（`Start`, `runOnce`, `Stats`, `KeyDeleteError`） | `internal/expiry` | `internal/trash.Worker`（FNC-007）の実装土台として構造を踏襲。`SyncJobStatus`（`sync.Mutex` 保護 map）の設計も同パターンを踏襲（§5.4）。TTL/LRU の判定ロジック自体は再利用しない |
| `.claude/skills/delete-db-series/`（SKILL.md, `scripts/docdb_client.py`）          | `.claude/skills/` | 新規 SKILL `manage-db-indexes`（FNC-007）の雛形（frontmatter 構成、MCP HTTP 直叩き方式、Step 構成）として再利用                                                                  |

## 13. マイグレーション（FNC-007: TTL/LRU → ゴミ箱への移行） <!-- dl-a63gjy -->

（本節は Go 参照実装での記述である。Rust 版でも、`trashed_at` 列の追加（起動時のマイグレーション）と、`expiry:` から `trash:` への置き換えは同じである。）

**DB スキーマ**: 既存の `initSchema` は `CREATE TABLE IF NOT EXISTS` のみで、既存テーブルへのカラム追加を行わない。起動時に `PRAGMA table_info(keys)` で `trashed_at` 列の有無を確認し、無ければ `ALTER TABLE keys ADD COLUMN trashed_at TEXT` を実行してから起動を継続する（旧 `expiry_policy` カラムは残置してよい。読み書きしないため実害はない）。

**本文のコピーの廃止（SRC-01）**: 起動時に、`records.local_path` と `chunks.chunk_hash` の列の有無を `pragma_table_info` で確認し、無ければ `ALTER TABLE ... ADD COLUMN`（TEXT、NULL 可）を実行する。既存のチャンクは、列が NULL のまま、本文を DB に持ち続ける（SRC-06）。既存の DB を作り直す必要はない。

**series ごとの場所（SRC-05）**: 同じく起動時に、`series_keys.local_path` の列が無ければ `ALTER TABLE ... ADD COLUMN`（TEXT、NULL 可）を実行し、追加した時点の既存の行は、record の場所（`records.local_path`）で埋める。列の追加と埋めは、一度だけ行う（列があれば何もしない）。

**登録時の分割条件（SRC-07）**: 同じく起動時に、`records.chunk_size` の列が無ければ `ALTER TABLE ... ADD COLUMN`（INTEGER、NULL 可）を実行する。既存の record は NULL のままで、現在の設定で再分割する（登録時の値は分からない）。

**文書の識別子の列名（FID-03）**: 起動時に、`records` と `pending_deletions` に `path` 列があれば、`ALTER TABLE ... RENAME COLUMN path TO file_id` を実行する（SQLite の機能で、`UNIQUE`・`PRIMARY KEY` の制約も追従する）。列名が既に `file_id` なら何もしない（冪等）。列名を変えた DB は、旧版の doc-db（`path` の列を前提にする版）と Go 版では読めない。Go 版が必要になったときは、Go 版を `file_id` に合わせて直す。API は、入力は `file_id` と `path` のどちらでも受け付け、出力は同じ値を両方の名前で返す（FID-01・FID-02）。本書の `path` の語は、特に断りがなければ `file_id` と同じ識別子を指す。

**設定ファイル（`doc-db.yaml`）**: `expiry:` セクションの削除に伴う既存設定ファイルとの後方互換性は考慮しない（本プロジェクトは単一ユーザー運用のため、利用者自身が `doc-db.yaml` から `expiry:` セクションを手動で削除し `trash:` セクション（§9.2）に置き換える前提とする）。`KnownFields(true)`（CFG-03）により、`expiry:` セクションが残ったままの設定ファイルは起動時にエラーになる。この点は CHANGELOG に明記する。`internal/config.Config` の `ExpiryConfig` は `TrashConfig{RetentionDays int, IntervalSeconds int}` に置き換える。

## 改定履歴 <!-- dl-6bma89 -->

| 日付       | バージョン | 内容                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                         |
| ---------- | ---------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| 2026-06-20 | 0.1        | 初版作成                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     |
| 2026-06-20 | 0.2        | レビュー対応: C2(DIF-02 series 剥がし漏れ修正)・C3(WAL+接続プール方針に改訂)・H1(トークナイザ仕様追加)・H2(ID boost/EMB guarantee追加)・H3(スケール上限明記)・H5(LRU SQL修正)・H6(SSRF対策追加)・H7(起動時 fail-fast)・Chunker依存修正・WALテスト注記・series廃棄TBD追加                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     |
| 2026-06-20 | 0.3        | レビュー対応(追補): M1(ハッシュ正規化規則追加)・M2(部分 Embed 失敗方針を部分保存に確定)・§4.1(dim 検査の動作主体を明示)・§3.1(internal/mcp の embedder 依存を追記)                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                           |
| 2026-06-24 | 0.4        | §9 を YAML 設定ファイル方式に変更（`~/.doc-db/doc-db.yaml` 固定パス・環境変数オーバーライド不採用・API キーのみ環境変数）。本文中の `DOCDB_*` 環境変数参照を設定ファイルキー参照に更新                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                       |
| 2026-06-28 | 0.5        | APP-001 PHIL-01/02 (二層検索アーキ) に対応: §2.1 アーキテクチャ概要に Layer 1/2 説明と更新 mermaid 図を追加。§6.4 全文 GREP signal の設計を新規追加 (substring 一致・origin_signals 記録)。§6.5 Candidate Merge を新規追加 (3 signal 合算ロジック)。§6.6 LLM Rerank を従来の §6.4 から番号変更 + PHIL-02 (Rerank は optional) を明記。§10 エラーハンドリングを silent failure 禁止方針 (memory: no-silent-failure) に整合させ Embedder の `errors.Join` / Reranker の warnings / Expiry の Stats() 公開を反映                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                |
| 2026-07-01 | 0.6        | §5.2 upsert_documents シーケンス冒頭に content 取得 3 経路 (content / url / **local_path**) の表を追加。local_path はローカル運用時の payload 削減用途で、doc-db が絶対パスから直接ディスク読み込みする。安全性制約 (絶対パス必須・`..` 禁止・symlink 解決後再検証・10MB 上限・regular file 限定) を明記                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     |
| 2026-07-03 | 0.7        | §4.1 の `bm25_stats`/`bm25_df` スキーマ定義・§6.2 の関連更新手順を、v0.1.2 で廃止済み (実装は substring match による都度計算方式) の実態に合わせて修正                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                       |
| 2026-07-04 | 0.8        | §5.1 ユースケース一覧に未掲載だった `delete_series` / `manage_index` を追加し、既存ツール一覧として完全化                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                    |
| 2026-07-06 | 0.9        | FNC-006（desired-state 同期ジョブ + 削除予約の起動時 GC、追加設計書 v1.12 相当）を統合: §4.3 KEY 単位排他制御（WithKeyLock）・§4.5 削除予約と orphan 回収（pending_deletions、[MANDATORY] 2 件含む）を新設、§4.1 に pending_deletions スキーマ、§4.4 に sync 切り離しの意図的例外注記、§5.1 を 10 ツール化 + §5.4 sync_documents シーケンス新設、§8.3 の series 廃棄 TBD を解決（削除予約 + 起動時スイープ方式、TTL/LRU series 拡張は不採用）、§8.5 起動時スイープ新設、§11 に排他・削除予約・sync・DIF-02 不変条件の検証観点を追加、§12 に再利用コンポーネント表を追加                                                                                                                                                                                                                                                                                                                                                                                                                                                      |
| 2026-07-09 | 1.0        | FNC-007（KEY のゴミ箱管理、追加設計書 DES-003 相当）を統合し `docs/specs/expiry-visibility/` を削除（`/forge:merge-specs` 実行）。TTL/LRU 自動廃棄（旧 EXP-01/02、`internal/expiry`）・`manage_index`・`delete_index` を廃止し、`trash_index` / `list_trashed_indexes` / `restore_index` + `internal/trash.Worker`（定期実行）による user-driven ゴミ箱モデルに置き換え。§2.1/§3.1/§3.2 の図・型・パッケージ一覧を更新、§4.1 に `keys.trashed_at` カラム追加、§4.6 KEY 単位ゴミ箱状態と TOCTOU 対策（`WithKeyLock` 内での `IsTrashed` 再確認）を新設、§5.1 ユースケース一覧更新、§5.5〜§5.7 にゴミ箱投入・自動最終処分・操作拒否のシーケンスを新設、§8 を「ゴミ箱管理と自動最終処分」に全面改訂（TTL/LRU 判定ロジック削除）、§9.2 設定スキーマを `expiry:` → `trash:` に変更、§10 エラーハンドリング表更新、§11/§12 に検証観点・再利用コンポーネントを追加、§13 マイグレーション（DB スキーマ ALTER・設定ファイル非後方互換）を新設                                                                                          |
| 2026-07-10 | 1.1        | レビュー指摘 3 件に対応。(1) §5.6/§8.5: `sweepPendingDeletions`/`startupSweep` が KEY のゴミ箱猶予期間と無関係に古い series 全体予約を sweep してしまい、`restore_index` 後も series データが戻らない事故を防ぐため、KEY がゴミ箱状態の間は当該 KEY の削除予約処理を先送りする仕様を明記（`internal/trash/trash.go`・`cmd/docdb/main.go` を対応する実装に修正）。(2) §5.7: `query` は `WithKeyLock` 再確認の対象外（読み取り専用パスのため）である点と、それに伴う TOCTOU 競合ウィンドウの許容理由を明記（診断のみで実装は変更せず）。(3) §8: シャットダウン時に `internal/trash.Worker` の実行完了を待たず `Store.Close()` する問題を修正するため `Worker.Done()` を新設し、`cmd/docdb/main.go` がこれを待ってから Store を閉じるよう変更した旨を記録                                                                                                                                                                                                                                                                       |
| 2026-07-10 | 1.2        | 追加レビュー指摘 2 件に対応。(1) §8: 1.1 で導入した `Worker.Done()` 待ちが、`run()` の親 ctx（`signal.NotifyContext` で SIGINT/SIGTERM のみに連動）を worker にそのまま渡していたため、HTTP サーバー起動の即時失敗（ポート使用中等）経路では親 ctx が一切キャンセルされず `run()` が永久にハングする欠陥を修正。worker 専用の子 context（`context.WithCancel(ctx)`）を用意し、`run()` のどの終了経路でも必ず子 context 自身をキャンセルしてから `Done()` を待つ設計に変更した旨を追記。(2) `trash_index` MCP ツールの Description（`internal/mcp/mcp.go`）が「query も同様に拒否され、誤って検索・参照することはできない」と断定していた箇所を、§5.7 で既に文書化した TOCTOU 競合ウィンドウの許容方針と整合するよう表現を修正した旨を記録                                                                                                                                                                                                                                                                                    |
| 2026-07-30 | 1.3        | §4.5 orphan record の既知の制約に「`list_indexes` の series 一覧からは消える」を追加。`fetchSeriesForKey` が `series_keys JOIN records` の `DISTINCT` であるため、desired-state が空だった series は一覧に現れず、**`list_indexes` では「未同期」と「同期済みだが空」を区別できない**（FNC-004 MNG-01）。クライアントは送信対象ドキュメント数 0 件との併用で切り分ける必要がある旨と、`pending_deletions` の予約行がスイープまで内部の痕跡として残る一方でそれを API へ公開せず、恒久的に区別可能な状態も新設しない設計判断（後者でも検索結果は必然的に 0 件であり、区別が必要なのは利用者への案内文に限られる）を明記。§3.2 の `KeyInfo` 説明にも series の集計元を追記。実装変更は無く、既存実装の観測可能な性質の文書化のみ                                                                                                                                                                                                                                                                                               |
| 2026-08-01 | 1.4        | §10.1「エラー種別の機械判別」を新設（APP-001 ERR-01 / Issue #7）。識別子 `KEY_NOT_FOUND` / `KEY_TRASHED` を公開契約として定義し、`*jsonrpc.Error` で返す設計を明記（go-sdk はそれ以外の error を text だけの `CallToolResult` に包むため構造化情報を載せられない）。識別子は `Data`（判別の正本）と `Message` 先頭（`data` が届かない経路のフォールバック）の両方に載せる。生成箇所を `internal/mcp/errcode.go` に集約し、回帰テスト `errcode_test.go` で不変条件を保証する                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                  |
| 2026-11-29 | 1.5        | Issue #13 に対応。§6.4 GREP を「呼び出し側が `literals` に指定した語だけを探す」に変更（`all` / `rerank` は query を自動で GREP しない。一般語を GREP すると候補が膨らむだけのため）。§6.5 は emb・lex を各 top_n 件、grep を全件で合算し、**合算後に top_n で切らない**に変更（切ると 1 文書が他の文書を押し出して取りこぼすため）。`score` の意味（`all` では signal 間で比較不可）と mode ごとに埋まるフィールドの表を追記。§6.6 に Rerank 失敗時の `score` と警告文を明記                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                |
| 2026-12-01 | 1.6        | 目的（APP-001 PUR）と検索品質（QLT）・特殊な語（SPC）・設計と実装の一致（VER）に対応。§1 に、製品が Rust 版で Go は凍結された参照実装であることを明記。§4.3・§5.3・§5.7 で、`query` は KEY ロックを取らず、ゴミ箱判定とチャンク取得を単一の読み取りで行う方針に確定（QRY-LCK-01）。§6.1 の件数、§6.2 のトークナイザ（日本語の自動分割。文字 bi-gram を第一候補、形態素解析器は評価セットで足りなければ検討。LEX-02）と検索の対象テキスト（文書パス・見出し階層パスを含める。LEX-03）、§6.4 の特殊な語の自動検出（SPC-01。規則は暫定）、§6.5 の Embedding 失敗時の縮退（QRY-DEG-01）、§6.6 の Rerank（候補数 `top_n × factor`・プロンプトの設定上書きの削除・`warnings`・文字数での切り詰め。RR-03/04）を改訂。§7.2 のリダイレクト回数・上限・文字コード（DOC-01/02）、§8 のシャットダウン・最終処分の記録・期限判定（`<=`）、§9 の省略可の項目と既定値、§10 の Embedder・TrashWorker・縮退、§11.1 の対応表の書式（VER-02）、§12・§13 の Go 参照実装の注記を追記・修正。未対応の項目には、`実装状況（2026-12-01）` を明記した |
| 2026-12-02 | 1.8        | 判断待ちだった項目を確定した。§5.2: クライアントの `hash` は無視し、サーバーが正規化後の本文から常に算出する（DOC-03）。文字コードは UTF-8 のみ（§5.2 の古い記述を削除）。1 行 64 KiB 以上の文書の失敗（DOC-05）を明記。§5.2 の `local_path` は、シンボリックリンクの解決先を読み、解決後に検査する（DOC-06）。§7.2: `Content-Type` が無い応答は text として受け入れる（DOC-04）。§4.3: `delete_documents` の存在判定は series 単位（DEL-02。実装を修正）。§8.5 起動時スイープは、待受の開始前に行い、Rust 版は起動時に統計を表示しない（GC-03 を実態に合わせた。理由: 統計表示は Go 参照実装の機能で、Rust 版には移されていないため）。§9.1: 必須の項目と省略できる項目を明記（CFG-03）                                                                                                                                                                                                                                                                                                                                     |
| 2026-12-02 | 1.9        | §11.1 を、実装に合わせて改めた。要件・設計とテストの対応表は、§11.1 のマーカーの間に置き、テストのコメントの要件 ID から `scripts/spec_test_matrix.py`（`make spec-matrix` / `make spec-matrix-check`）が生成する。確認の方法（テスト・評価・手動）と、状態の 5 区分を定めた                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 |

| 2026-12-02 | 1.10 | 審査（テストの的確さ）で見つかった食い違いを直した。§6.4: 特殊な語の検出に、英字と数字が混在する語（`BM25`・`SHA256`・`v0.5.0` など）を加えた（数字だけの語と、数字を含まない英単語は対象外）。 |
| 2026-12-02 | 1.11 | 審査（テストの的確さ）で見つかった食い違いを直した。§5.2: コードブロック（``` と ~~~。CommonMark の規則）の中の `#` で始まる行は、見出しにしない（CHK-01）。既存の索引への影響（内容が変わらない文書は、古い規則の分割のまま残る）と、残る制約（`embed_text` は、コードブロックの中の `#` の行を取り除く）を明記した。§6.2・§6.4 の文書パスの扱い（BM25 の対象は見出し階層パスと本文、全文 GREP の対象は、それに文書パスを加えたもの）に、要件 LEX-03 の文言を合わせた。 |
| 2026-12-03 | 1.12 | 本文を DB にコピーして持たない設計に変更した（APP-001 SRC-01〜06）。§4.1: `records.local_path`・`chunks.chunk_hash` を追加し、`chunks.text` は、実ファイルが無い登録だけが持つ。§5.2: 場所の保存・ハッシュでの照合・場所の更新・旧版の扱い・責務の境界を明記。§5.3: 検索のとき、実ファイルから本文を復元し、復元できない文書は結果から外して警告する。§13: 列の追加（起動時のマイグレーション）。 §6.2: 全文 GREP の対象の文書パスを、実ファイルの場所（`local_path`）があればそれ、無い文書は `path` に変更した（LEX-03）。 |
| 2026-12-03 | 1.13 | 文書の識別子の正式な名前を `file_id` にした（APP-001 FID-01〜03）。§4.1: `records.path`・`pending_deletions.path` を `file_id` に変更。§13: 起動時の列名の変更（一度だけ・冪等）と、旧版・Go 版で読めなくなることを追記。API は、入力は `file_id` と `path` のどちらでも受け付け、出力は同じ値を両方の名前で返す。本書の他の `path` の語は、`file_id` と同じ識別子を指す。 §7.2・§9.2: URL 取得を既定で無効にした（`fetcher.enabled`。EXT-03）。 |
| 2026-12-03 | 1.14 | 実ファイルの場所を series ごとに持つ（APP-001 SRC-05）。§4.1: `series_keys.local_path` を追加。§5.2: 登録・再登録で、その series の場所を更新し、`query` は問い合わせの series の場所から本文を復元する。§13: 起動時の列の追加と、record の場所での埋め（一度だけ）。 |
| 2026-12-04 | 1.15 | 本文の復元を、登録時の分割の最大文字数で行う（APP-001 SRC-07）。§4.1: `records.chunk_size` を追加。§5.2・§6: 登録は値を保存し、復元は保存した値で再分割する（旧版の record は現在の設定）。§13: 起動時の列の追加（一度だけ）。 |

[des-004]: ../../local-embedding/design/DES-004_local_inference_design.md "ee1c91ae4f9c dl-p01qxn"
