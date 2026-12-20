<!-- bilingual-docs: source=README.md sha256=51e52ac2e858 -->

[English](../README.md) | 日本語

# doc-db MCP Server

[![License MIT](https://img.shields.io/badge/license-MIT-blue.svg)](../LICENSE)
[![MCP](https://img.shields.io/badge/MCP-Compatible-green.svg)](https://modelcontextprotocol.io/)

Markdown ドキュメントを **Embedding + BM25 + 全文 GREP** の 3 signal で横断検索し、
必要に応じて **Rerank** で並べ替える汎用 MCP サーバー（Streamable HTTP transport）。Embedding と Rerank の推論は、**OpenAI の API** でも、**自分の Mac 上のローカル推論（TEI［Hugging Face の Text Embeddings Inference］+ 日本語モデル `ruri-v3`）** でも動かせます。ローカルなら API キーは要らず、動かしている間は、文書も質問も Mac の外へ出ません（モデルの初回取得だけ、Hugging Face に接続します）。

AI アシスタント（Claude Code 等）が、プロジェクトの仕様書・設計書・ルールから、作業に必要な文書を**取りこぼさず**見つけられるようにする。単一バイナリで配布し、Homebrew で導入できる（現バージョンは `VERSION` / `CHANGELOG.md` が canonical）。

## 特長

- 質問は、日本語・英語のどんな自然な文章でもよい。ID・ファイル名・識別子を含んでいても探せる
- 意味（Embedding）・用語（BM25）・文字列（GREP）の 3 つの方法を並行して使い、候補を取りこぼさない
- 推論は、OpenAI とローカル（Apple Silicon Mac 上の TEI）から選べる。ローカルは API キー不要で、動かしている間は、文書も質問も Mac の外へ出ない。既定の `auto` は、キーが無ければローカルを選ぶ
- 同じ内容の文書は Embedding を共有する。branch を切り替えても、再計算の費用は差分だけ
- 文書の一覧を渡して同期するだけで、削除したファイルにも追従する

![二層の設計。AI が質問を送り、doc-db が候補を漏れなく返し、AI が本文を読んで必要な文書を選ぶ](../docs/images/two-layer.svg)

## 何の問題を解決するのか

AI アシスタント（Claude Code 等）は、プロジェクトの仕様書・設計書・ルールドキュメントを
「その都度読んで」作業する。ファイル数が増えると:

- どのドキュメントが関連するか判断できない
- すべて読み込むとコンテキスト上限を超える
- キーワードが一致しないと関連文書が見つからない

**doc-db** は MCP ツールとしてこれを解決する。事前にインデックスした Markdown を、
自然言語クエリ・ID 文字列・自由語のいずれからでも取り出せるようにする。

## 設計思想（PHIL-01 二層アーキ）

doc-db は「関連文書の**候補**を漏れなく返す」ことに責任を持ち、
「本当に必要な文書か」の最終判定は **上位 AI agent 側**に委ねる二層構成を取る。

- **Layer 1（本サーバー）**: Embedding + BM25 + GREP を並列実行し **over-recall**
  な候補プールを返す。取りこぼしを最重要視する。
- **Layer 2（AI agent）**: 返された chunk の `origin_signals` / `heading_path` /
  本文を見て、本文まで読むべき文書を選定する。

LLM Rerank は **ranking 最適化のためのオプション**であり、recall を広げる手段では
ない（PHIL-02）。

詳細: [`docs/AI_INTEGRATION_GUIDE.md`](../docs/AI_INTEGRATION_GUIDE.md)

## 検索の仕組み（どの技術が何を担当するか）

1 回の `query` で、次の方法を**並行して**使い、見つかった候補を 1 つにまとめて返す。どの方法で見つけたかは、各チャンクの `origin_signals` に入る。

![検索の仕組み。質問を、意味・用語・文字列の 3 つの方法で並行して探し、見つけた方法を添えて 1 つにまとめて返す](../docs/images/search-signals.svg)

| 方法                          | 何をするか                                                                                       | 得意                                     | 苦手                         | 使う入力                                   |
| ----------------------------- | ------------------------------------------------------------------------------------------------ | ---------------------------------------- | ---------------------------- | ------------------------------------------ |
| Embedding（`emb`）            | 質問とチャンクを、意味を表すベクトルにして、近さで探す                                           | 言い換え・自然な文章・英語と日本語の違い | ID・ファイル名・低頻度の語   | 質問の文章全体                             |
| BM25（`lex`）                 | 質問の語が本文に出る回数で点を付ける（よく出る語は低く、珍しい語は高く）                         | 用語・名詞                               | 意味の言い換え               | 質問の文章（サーバーが語に分ける）         |
| 全文 GREP（`grep`）           | 質問から自動検出した識別子らしい語や、明示された語句を、本文・見出し・文書パスから部分一致で探す | ID・ファイル名・識別子                   | 意味の近さ                   | 自動検出した語 + 引用した語句 + `literals` |
| Rerank（`mode=rerank`、任意） | 集まった候補を、質問との関連度で並べ替える（OpenAI は LLM、ローカルは cross-encoder）            | 順位の精度                               | 候補を増やすこと（できない） | 候補の先頭 `top_n × rerank.factor` 件      |

- **日本語**: 日本語は語の区切りがないので、BM25 は、字種の切れ目（漢字 2 文字以上・カタカナ 3 文字以上の連続）で語に分け、長い連続は 2 文字ずつの語も数える。ひらがな（助詞など）は語にしない。質問は、日本語・英語のどんな文章でもよい。そのものを探したい語句（ひらがなを含む固有の語句など）は、質問の中で `「」` や `` ` `` で囲むと、全文 GREP で探す。
- **ID・ファイル名・識別子**: 質問の中に、`FNC-001`、`design_token.md`、`max_chunk_size`、`StreamManager` のような語があれば、サーバーが形で見分けて GREP する。多数のチャンクに出る語（一致が `max(top_n × 3, 30)` 件を超える語）は、GREP の対象から外し、BM25 に任せる。形では見分けられない固有名（日本語の固有名詞など）は、呼び出し側が `literals` に追加する。
- **候補の集め方**: emb と lex は、チャンクの上位 `top_n` 件に加えて、上位 `min(top_n, 7)` 件の文書それぞれの最良のチャンクを候補にする。チャンクを多数持つ文書が上位を占めても、ほかの文書が押し出されない。
- **失敗したとき**: 質問の Embedding に失敗すると、既定では `EMBEDDING_FAILED` のエラーを返す（呼び出し側が、推論プロバイダーの失敗を見落とさないため）。`lexical_fallback: true` を指定した呼び出し側には、`all` / `rerank` が、BM25 と GREP の結果を返し、`warnings` に知らせる。Rerank に失敗したら、並べ替えずに合算した順序で返し、`warnings` に知らせる。
- **最終判定**: 本サーバーは、取りこぼしのない候補を返すことに責任を持つ。必要な文書かどうかの判定は、呼び出し側の AI が、`origin_signals`・見出し・本文を見て行う。

### 各方法の中身（何を作って、どう探すか）

**登録するとき: 文書を「チャンク」に分ける**

- Markdown を、見出しの区切りで小さな単位（チャンク）に分けます。長い節は、さらに等分します。
- 各チャンクは、親の見出しをたどった名前（見出し階層パス。例: `設計 > 検索 > BM25`）を持ちます。どの文書のどの節かが、検索結果で分かります。

**Embedding: 意味の近さで探す**

- チャンクの「見出し階層パス + 本文」を、AI モデルで「意味を表す数値の並び（ベクトル）」に変えて保存します。質問も同じ方法で変え、近いものを探します。
- 言葉が違っても、意味が近ければ見つかります（「登録のやり方」と「追加手順」など）。
- 内容が変わっていない文書は、再計算しません（[重複 Embedding 排除](#ハッシュベース-dedup-dif-02--embedding-は-series-間で共有される)）。

**BM25: 用語の出現で探す。質問から「語」を作る**

質問に出てくる語が、各チャンクに何回出るかで点を付けます。多くのチャンクに出る語は点が低く、珍しい語は点が高くなります。

日本語は語の区切りがないので、辞書は使わず、文字の種類の切れ目で語を作ります。

```
質問: 「名刺の登録方法について教えて」
  漢字が続く部分（名刺、登録方法）を語にする
  長い語は、2 文字ずつにも分ける（登録、録方、方法）
  ひらがな（の・について・て）は、語にしない
  → 語: 名刺, 登録方法, 登録, 録方, 方法
```

英数字は、つながった部分を 1 語にします（`FNC-001` のような ID も 1 語）。比べる前に、全角・半角と大文字・小文字をそろえます。質問に `FNC-001` のような ID があれば、その ID を含むチャンクに加点します。ひらがなを含む語（「書き写しの誤り」など）は語にならないので、そのものを探すときは、次の GREP の仕組み（`「」` で囲む）を使います。

**全文 GREP: 識別子らしい語や明示した語句を、その文字列で探す**

既定の `mode: all` と `mode: rerank` では、doc-db 本体が質問文から**識別子らしい見た目の語だけ**を自動抽出します。Rust の正規表現などで文字の並びを判定しており、AI や辞書で専門用語かどうかを判断したり、同義語を追加したりはしません。

| 見つける形                   | 例                                  |
| ---------------------------- | ----------------------------------- |
| ID・ハイフンでつないだ語     | `FNC-001`、`doc-db`                 |
| 拡張子つきのファイル名・パス | `design_token.md`、`rust/search.rs` |
| snake_case                   | `max_chunk_size`                    |
| CamelCase                    | `StreamManager`                     |
| 英字と数字が混ざった語       | `BM25`、`SHA256`、`v0.5.0`          |

たとえば「LaunchAgent の再起動手順を教えて」なら、`LaunchAgent` は大文字・小文字の並びから自動検出されますが、`再起動手順` は自動では GREP しません。後者もその文字列で探すなら、質問を `LaunchAgent の「再起動手順」を教えて` と書くか、呼び出し側が `literals` に渡します。自動検出した語が多くのチャンクに一致する場合は除外しますが、引用や `literals` で明示した語句はこの制限を受けません。

BM25 は質問を語に分けて、**見出しと本文**での出現から順位を付けます。GREP は正規化した文字列の**部分一致**を調べ、見出しと本文に加えて**文書パス**も探します。たとえば `design_token.md` が本文に書かれていなくても、ファイル名で拾えます。`mode: grep` を明示した場合は、自動抽出せず、質問欄の文字列全体を検索します。

**候補をまとめる**

- 3 つの方法の結果を合わせます。同じチャンクは 1 つにまとめ、見つけた方法を `origin_signals` に全部入れます。複数の方法で見つかったものを先に並べます。
- 1 つの文書が上位を占めて、ほかの文書を押し出さないよう、上位の文書は、その文書の最良のチャンクも必ず候補に入れます。

**Rerank: 並べ替えの精度を上げる（任意）**

- `mode=rerank` のとき、候補の上位について、質問との関連度を AI モデルに採点させて並べ替えます。OpenAI では LLM、ローカルでは、質問と候補を組にして採点する専用モデル（cross-encoder）を使います。
- 並べ替えるだけで、候補は増えません。失敗したときは、並べ替えずに返し、`warnings` で知らせます。OpenAI の Rerank が失敗しても、ローカルの接続先（`local.rerank_base_url`）を設定してあれば、ローカルで再試行します。

**さらに詳しく知りたい方へ**

- 設計の詳細（語の作り方の評価、各しきい値の根拠、返す項目）: [DES-001 §6 検索パイプライン詳細](../docs/specs/base/design/DES-001_doc_db_mcp_server_design.md)
- 検索技術の一般的な解説（lexical / dense / hybrid / reranking の違い）: [要件定義書・設計書を見落とさないための検索技術](../docs/要件定義書・設計書を見落とさないための検索技術.md)

## 主な特徴

| 特徴                    | 説明                                                                                                                                                    |
| ----------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **3 signal 並列検索**   | Embedding / BM25 / 全文 GREP を並列実行し `origin_signals` を各 chunk に付与（GREP は、質問から検出した特殊な語と `literals` の語を探す）               |
| **ID・ファイル名対応**  | `FNC-001` のような ID、`design_token.md` のようなファイル名、`StreamManager` のような識別子は、質問の文章から自動で検出して GREP する（文書パスも対象） |
| **Rerank（任意）**      | 3 signal で集めた候補を、OpenAI の LLM またはローカルの cross-encoder で再ランク（`mode=rerank`）                                                       |
| **local_path 経路**     | 大容量 Markdown は本文送信なしでサーバー側から絶対パスで読み込み可（v0.1.8+）                                                                           |
| **重複 Embedding 排除** | 同一内容は hash で検出し Embedding を共有。branch/series を低コストで多重管理                                                                           |
| **series 削除**         | branch 単位で `delete_series` により record から除去（v0.1.9+）                                                                                         |
| **desired-state 同期**  | `sync_documents` で削除ファイルにも追従（欠落 path を即時切り離し。v0.2.0+）                                                                            |
| **シングルバイナリ**    | Rust と同梱 SQLite。Homebrew tap で 1 コマンド導入                                                                                                      |
| **ゴミ箱経由の削除**    | KEY 削除は即時物理削除せずゴミ箱投入。保持期間（デフォルト 3 日）経過後に自動最終処分。期間内は復活可能                                                 |
| **SSRF 防御**           | URL 登録（既定は無効）は、プライベート IP を既定で拒否                                                                                                  |

## アーキテクチャ

MCP クライアントから見た全体構成:

```mermaid
flowchart TD
    Client["MCP クライアント<br/>(Claude Code / Desktop 等)"]
    Client -->|"Streamable HTTP (MCP 2025-03)<br/>http://localhost:58080/mcp"| Tools

    subgraph "MCP Server (rmcp) — 11 tools"
        Tools["upsert_documents / delete_documents / delete_series<br/>query / list_indexes / trash_index / list_trashed_indexes / restore_index<br/>sync_documents / get_sync_status / schedule_delete_series"]
        Chunker["Chunker<br/>(見出し境界チャンク分割)"]
        Embedder["Embedder<br/>(OpenAI / ローカル TEI)"]
        SearchPipeline["Search Pipeline<br/>emb + lex + grep 並列"]
        Reranker["Reranker<br/>(LLM / cross-encoder)"]
        Store["Store (SQLite)<br/>WAL / chunks / embeddings"]

        Tools --> Chunker
        Tools --> Embedder
        Tools --> SearchPipeline
        SearchPipeline --> Reranker
        Chunker --> Store
        Embedder --> Store
        SearchPipeline --> Store
    end

    Trash["Trash Worker<br/>(ゴミ箱の自動最終処分)"] -.->|"保持期間超過分を物理削除"| Store
```

`query` 内部の 3 signal 検索パイプライン（PHIL-01 の詳細）:

```mermaid
flowchart LR
    Query(["クエリ"]) --> Emb["Embedding 検索<br/>(ベクトル類似度)"]
    Query --> Lex["BM25 検索<br/>(語彙頻度)"]
    Query -->|"特殊な語 + literals"| Grep["全文 GREP<br/>(literal 一致)"]

    Emb --> Merge["候補プール統合<br/>(origin_signals 付与)"]
    Lex --> Merge
    Grep --> Merge

    Merge -->|"mode=rerank のみ"| Rerank["Rerank<br/>(ranking 最適化)"]
    Merge -->|"mode=all (デフォルト)"| Result(["検索結果"])
    Rerank --> Result
```

### レイヤー構成

| モジュール             | 責務                                                        |
| ---------------------- | ----------------------------------------------------------- |
| `rust/main.rs`         | CLI、MCP 待受、定期回収ワーカー                             |
| `rust/server.rs`       | MCP ツール、KEY 単位の排他制御、同期ジョブ                  |
| `rust/search.rs`       | Embedding / BM25 / 全文 GREP / LLM Rerank                   |
| `rust/chunker.rs`      | Markdown の見出し境界チャンク分割                           |
| `rust/network.rs`      | OpenAI / ローカル TEI、URL 取得、ローカルファイルの読み取り |
| `rust/tei.rs`          | ローカル推論（TEI）の子プロセスの起動と停止                 |
| `rust/original.rs`     | `local_path` の文書の本文を、検索のときに実ファイルから復元 |
| `rust/provider_cli.rs` | `doc-db provider get/set`                                   |
| `rust/store.rs`        | SQLite、WAL、差分登録と削除予約のトランザクション           |
| `rust/config.rs`       | YAML 設定（`~/.doc-db/doc-db.yaml`）                        |

上位レイヤーのみが下位を参照する。循環依存なし。

## インストール

### Homebrew（推奨）

```bash
brew tap blueeventhorizon/doc-db https://github.com/BlueEventHorizon/doc-db-mcp-server
brew install blueeventhorizon/doc-db/doc-db
if [ -n "${ZSH_VERSION:-}" ]; then rehash; fi
doc-db --version
```

3行目は zsh のコマンドキャッシュを更新する `rehash` です。`doc-db` を `.doc-db` に補正するか聞かれた場合は、`n` を押してください。`.doc-db` はディレクトリ名です。

インストール時もアップデート時も、Formula に対応する **Bottle（ビルド済みパッケージ）** があれば、手元でのビルドは不要です。配布対象は Apple Silicon の macOS 15（Sequoia）と 26（Tahoe）です。対応する Bottle がない場合は、Homebrew が Rust と CMake を使ってソースからビルドします。`cargo install` を手動で実行する必要はありません。

#### ローカル推論で初回起動する（Apple Silicon Mac）

doc-db をインストールしたら、下のコマンドをまとめて貼り付けてください。TEI と Python を用意し、モデルを取得・照合できた場合だけ doc-db を起動します。設定ファイルの編集や TEI の手動起動は不要です。[動作確認済みの構成とメモリの注意](#ローカル推論サーバーを準備する)も参照してください。

```bash
brew install text-embeddings-inference python &&
doc-db provider set local &&
"$(brew --prefix)/bin/python3" "$(brew --prefix doc-db)/share/doc-db/provision_models.py" download &&
doc-db
```

初回は Hugging Face からモデルを取得し、進捗を表示します。モデルの既定の保存先は `~/.doc-db/models/` です。doc-db が Embedding と Rerank の両方を起動し、`doc-db ... 起動 (127.0.0.1:58080)` と出たら、[MCP クライアントを登録](#4-mcp-クライアントへの登録)できます。2回目以降は `doc-db` を起動するだけです。既存の LaunchAgent で動かす場合は `doc-db` の代わりに [再起動手順](#macos-での自動起動任意) を使います。

**OpenAI を使う場合**は、TEI のインストールとモデル取得は不要です。`doc-db provider set openai` で切り替え、[API キーを環境変数で設定](#2-推論方式の選択)してから `doc-db` を起動します。

インストールを検証したい場合は `brew test blueeventhorizon/doc-db/doc-db` で、バージョン、設定例、一時データベースでの MCP 初期化を確認できます。

#### アップデート（Homebrew）

```bash
brew update                                    # tap（Formula）を最新にする
brew upgrade blueeventhorizon/doc-db/doc-db    # 新しい版に入れ替える
doc-db --version                               # インストールされた版を確認
```

- `brew upgrade` が入れ替えるのはバイナリだけです。**動いている doc-db は、起動した時点の古い版のままです。** アップデート後に再起動してください。
  - LaunchAgent で自動起動している場合: [macOS での自動起動](#macos-での自動起動任意)の「アップデート後の再起動」を参照。
  - 手動で起動している場合: プロセスを止めて、`doc-db` を起動し直す。
- `brew upgrade` は `~/.doc-db/` 配下（設定ファイル・SQLite・ログ）を変更しません。Formula はバイナリ、設定例、モデル準備スクリプトを配置します。
- 設定項目の追加や DB の再構築が必要な変更は、[CHANGELOG.md](../CHANGELOG.md) に書かれます。アップデート前に確認してください。

### ソースからビルド

Rust の安定版ツールチェーン、C コンパイラ、CMake が必要です。

```bash
git clone https://github.com/BlueEventHorizon/doc-db-mcp-server.git
cd doc-db-mcp-server
make build            # Cargo.lock に固定された依存関係でビルド
./doc-db --version    # VERSION ファイルの値が表示される
```

## セットアップ

### 1. 設定ファイル配置

Rust 版の doc-db は **`~/.doc-db/doc-db.yaml`**（固定パス）を使います。ファイルがなければ、初回起動時または `doc-db provider set` の実行時に、同梱の設定例から自動作成します。既存の設定は上書きせず、不正な設定はエラーにします。`doc-db --show-config` はファイルがなくても既定値を表示し、ファイルは作成しません。

旧版を使っている場合や、初回起動の前に設定を手で編集したい場合は、設定例を手動で配置できます。

```bash
mkdir -p ~/.doc-db
cp -n "$(brew --prefix doc-db)/share/doc-db/doc-db.yaml.example" ~/.doc-db/doc-db.yaml
# ソースからビルドした場合は、このリポジトリの doc-db.yaml.example を使う
```

設定例の抜粋（全項目と既定値は [doc-db.yaml.example](../doc-db.yaml.example) を参照）:

```yaml
server:
  port: 58080
  db_path: "~/.doc-db/docdb.sqlite" # `~/` は $HOME に展開される（v0.1.10+）
provider:
  select: auto # openai | local | auto
local:
  base_url: "http://127.0.0.1:8080"
  # manage_tei: false # 自分で稼働させる TEI に接続する場合に指定。既定の接続先で省略すると、doc-db が TEI を起動する
  # db_path を省略すると、server.db_path の拡張子の前に .local を入れたパスを使う
embedding:
  model: "text-embedding-3-large" # 変更時は DB 再構築が必要
  dim: 3072 # -3-large=3072 / -3-small=1536
  timeout_seconds: 60
rerank:
  model: "gpt-4o-mini"
  factor: 3
  timeout_seconds: 30
chunker:
  max_chunk_size: 1500
bm25:
  k1: 1.5
  b: 0.75
fetcher:
  enabled: false # URL からの文書取得（url 指定）を有効にする。省略時は無効
  timeout_seconds: 30
  allow_private: false
trash:
  retention_days: 3 # ゴミ箱投入から自動最終処分までの保持日数
  interval_seconds: 3600 # 自動最終処分ワーカーのチェック間隔
log:
  path: "~/.doc-db/doc-db.log" # 省略可（省略時デフォルト値と同じ）。"stdout"/"stderr" も指定可
  level: "info" # debug/info/warn/error
```

設定を変える場合は、作成された設定ファイルを編集してください。未知のキー・不正な値・必須項目の欠落があると起動しません。

### 2. 推論方式の選択

`provider.select` で推論方式を選びます。

YAML を直接編集せずに、`doc-db provider get` で設定値を確認し、`doc-db provider set local`（または `openai` / `auto`）で変更できます。使い方は `doc-db provider --help` を参照してください。`set` は設定のみを変更します。反映には doc-db の再起動が必要で、再起動後に選ばれた方式は起動ログで確認できます。

- `openai`: 起動時に OpenAI への動作テストが必要。API キーは `OPENAI_API_DOCDB_KEY`（未設定なら `OPENAI_API_KEY`）で渡し、YAML には書きません。
- `local`: API キーは不要。初回の準備後は、doc-db が Embedding・Rerank 用の TEI を起動します。
- `auto`（既定）: キーがなければ `local`。キーがあれば OpenAI を動作テストし、失敗した場合は `local` で起動を試みます。決定は起動時の1回で、ログで確認できます。

`openai` と `local` は別の DB を使います。既存の OpenAI インデックスは `server.db_path` に残ります。`local` に移る場合は別の DB に各 KEY・series を同期し直してください。OpenAI のベクトルをローカル DB にコピーしては使えません。

#### ローカル推論サーバーを準備する

検証した構成は **macOS・Apple Silicon（Metal）、Text Embeddings Inference（TEI）1.10.0** です。必要メモリは **32GB** としていますが、実測は **64GB の Mac のみ**で、それより少ない Mac での動作は未検証です。64GB 機の起動途中には Embedding 側が一時的に 53〜56GB を確保しました。

[TEI](https://github.com/huggingface/text-embeddings-inference/tree/v1.10.0) の `text-embeddings-router` を `brew install text-embeddings-inference` で用意し、Python 3 で固定 revision のモデルを取得します。取得時は Hugging Face に接続します。

```bash
python3 "$(brew --prefix doc-db)/share/doc-db/provision_models.py" download
# ソースからビルドした場合: python3 scripts/local/provision_models.py download
```

モデルの取得中は、ファイルごとに受信済みのバイト数を表示します。総量が分かる場合は割合も表示し、受信後はハッシュを照合します。

モデルの既定の保存先は `~/.doc-db/models/` です。別の場所を使う場合は `download <保存先>` と `local.models_dir` に同じ場所を指定します。旧手順で `~/.cache/doc-db/models` に取得済みなら、`local.models_dir` でその場所を指定でき、再取得は不要です。

```bash
doc-db provider set local
```

`doc-db` は `PATH` 上の TEI を二つの空きループバックポートで起動し、両方の応答を待ってから MCP の待受を始めます。起動時にモデルはダウンロードしません。停止時は doc-db が起動した TEI も停止します。

別途管理する TEI を使う場合は `local.manage_tei: false` と接続先を指定します。既存のカスタム接続先を指定して `manage_tei` を省略した場合も、従来どおり外部管理の TEI に接続します。

### 3. doc-db を起動する

選択した推論方式の準備ができたら `doc-db` を起動します。`doc-db --show-config` は解決した設定を表示しますが、通信はせず、実際に選ばれた provider は表示しません。

**ログはサーバー自身が `log.path` を開いて書き込む**（v0.1.12+）。従来のような
`doc-db > /tmp/doc-db.log 2>&1 &` というシェルリダイレクトは不要:

```bash
doc-db &                  # ログは ~/.doc-db/doc-db.log (デフォルト) に書き込まれる
make show-log             # ログを tail -f で追跡
make show-config          # 解決済みの config/log/db パスを確認
doc-db --show-config      # 同上（make を経由しない直接呼び出し）
```

Rust 版は `127.0.0.1` で待ち受けます。同じマシン上の信頼できるクライアントから `http://localhost:58080/mcp` に接続してください。ブラウザーからの Origin 付きリクエストは拒否します。`local_path` はサーバープロセスが読み取れる通常ファイルを参照できます。

既存の SQLite を引き継ぐときは、Go 版を停止してデータベースをバックアップしてから Rust 版を起動してください。

### macOS での自動起動（任意）

Mac へのログイン時に doc-db を自動起動する場合は、LaunchAgent を設定する。
provider の選択、API キーの渡し方、起動確認、設定変更・停止の手順は、
[macOS 自動起動手順](../docs/doc-db-mac-autostart.md)を参照。

手順書の plist の `com.local.doc-db` は例示名です。`launchctl` を直接実行する場合は、実際に登録したラベルと plist のパスを使います。

#### アップデート後の再起動

`brew upgrade` の後に、新しい版で動かし直します。

- **このリポジトリを clone している場合**: 作業ディレクトリで `make` を使う（`scripts/doc_db_server.sh`）。

  ```bash
  make server-status     # 動いているプロセス、待受ポート、インストール済みの版を表示（古い版のままなら警告）
  make server-restart    # 再起動
  make server-stop       # 登録を外して止める（kill だけでは KeepAlive で再起動してしまう）
  make server-start      # 登録して起動する
  ```

  一致する plist が1つなら、スクリプトが自動検出します。識別できない場合は `DOCDB_LAUNCH_LABEL` を指定します。plist のパスが
  標準（`~/Library/LaunchAgents/<ラベル>.plist`）でない場合は `DOCDB_LAUNCH_PLIST` も指定します。

  ```bash
  DOCDB_LAUNCH_LABEL=com.blueeventhorizon.doc-db make server-restart
  ```

  ラベルが違うと `エラー: plist がありません: ~/Library/LaunchAgents/com.local.doc-db.plist` で失敗します。
  登録済みのラベルは、`launchctl list | grep -i doc-db` で確認できます。

- **Homebrew だけで入れた場合**: `make` と `scripts/` は Homebrew で配布されません。手順書の
  「4. 設定を変更した場合」の `launchctl bootout` → `launchctl bootstrap` で、登録し直してください。

### 4. MCP クライアントへの登録

Streamable HTTP transport のため **URL 形式**で登録する（subprocess `command` は使わない）。

**Claude Code（user scope）**:

```bash
claude mcp add --transport http -s user doc-db http://localhost:58080/mcp
```

**Claude Desktop** (`~/Library/Application Support/Claude/claude_desktop_config.json`):

```json
{
  "mcpServers": {
    "doc-db": {
      "url": "http://localhost:58080/mcp"
    }
  }
}
```

## MCP ツール一覧

| ツール                   | 説明                                                                                                                                                 |
| ------------------------ | ---------------------------------------------------------------------------------------------------------------------------------------------------- |
| `upsert_documents`       | ドキュメントを登録・更新。`content` / `url` / `local_path` の 3 経路（排他）                                                                         |
| `delete_documents`       | 指定 series の特定 file_id（別名 path）のドキュメントを削除                                                                                          |
| `delete_series`          | KEY 内の全 record から指定 series を一括除去（v0.1.9+、branch cleanup 用）                                                                           |
| `query`                  | 3 signal 検索（Embedding + BM25 + GREP。GREP は特殊な語の自動検出と `literals`）＋任意 Rerank                                                        |
| `list_indexes`           | 登録済み KEY 一覧を取得（chunk 数を含む。ゴミ箱状態の KEY は除外）                                                                                   |
| `trash_index`            | KEY をゴミ箱投入（即時物理削除はしない。保持期間経過後に自動最終処分。`delete_index` を置換）                                                        |
| `list_trashed_indexes`   | 現在ゴミ箱に入っている KEY 一覧と自動最終処分までの残り時間を取得                                                                                    |
| `restore_index`          | ゴミ箱内の KEY を自動最終処分前に利用可能な状態へ戻す                                                                                                |
| `sync_documents`         | desired-state 同期（v0.2.0+）。documents を完全な現在状態とみなし、一覧に無い既存 path を series から即時切り離す。job_id を即時返却する非同期ジョブ |
| `get_sync_status`        | sync ジョブの進捗・完了・エラーを job_id でポーリング（v0.2.0+）                                                                                     |
| `schedule_delete_series` | series 全体の削除予約（v0.2.0+）。即時削除せず起動時スイープと自動最終処分ワーカーの定期実行で物理削除。再 sync で取り消し可能                       |

### `query` の mode

| mode     | 説明                                                                                         |
| -------- | -------------------------------------------------------------------------------------------- |
| `all`    | **デフォルト（v0.1.5+）**。3 signal を並列実行し、合算した候補を `origin_signals` 付きで返す |
| `rerank` | 3 signal で候補収集後、LLM で再ランク                                                        |
| `emb`    | Embedding 類似度のみ                                                                         |
| `lex`    | BM25 のみ（質問から作った語が、本文に何回出るか）                                            |
| `grep`   | 全文 GREP（NFKC + lowercase substring）のみ。query 全体を探す                                |
| `hybrid` | legacy 互換: Embedding + BM25 の RRF 融合（GREP なし）                                       |

各 hit は `origin_signals: ["emb","lex","grep"]` を含み、どの signal で拾われたかを
上位 agent が判定できる（QRY-OUT-03）。

`all` / `rerank` は、次のように候補を集めて合算する（仕組みの全体は「検索の仕組み」を参照）。

- emb と lex は、それぞれ「チャンクの上位 `top_n` 件」と「文書の順位が上位 `min(top_n, 7)` 件に入る文書の最良のチャンク」を集める。
- GREP は、形から自動検出した識別子らしい語、質問内で引用した語句、`literals` で明示した語句に一致するチャンクを集める。一般語は自動では GREP しない。
- 合算後は切らないので、**返却件数は `top_n` を超える**（合算後に切ると、1 文書が他の文書を押し出して取りこぼすため）。

### `upsert_documents` の 3 経路

| 経路         | 用途                                                                                    |
| ------------ | --------------------------------------------------------------------------------------- |
| `content`    | 文字列を直接送る。小さいドキュメントや動的生成向け                                      |
| `url`        | HTTP(S) から取得（SSRF 防御付き。`fetcher.enabled: true` のときだけ使える。既定は無効） |
| `local_path` | サーバーが絶対パスから直接読む（大容量 Markdown 向け・payload 大幅削減。v0.1.8+）       |

`local_path` は絶対パスのみ、`..` 要素を含むパスを reject、シンボリックリンク解決後の
実パスも再検証、10MB 上限、regular file 限定。

**`local_path` で登録した文書は、本文を DB にコピーしません**。DB に持つのは、ベクトル・見出し階層パス・
チャンクのハッシュ・実ファイルの場所だけで、検索のたびに実ファイルを読んで本文を取り出します
（`content` / `url` で登録した文書は、実ファイルが無いので、本文を DB に持ちます）。
ブランチを切り替えても、同じ内容のファイルは Embedding を再計算しません。
実ファイルが消えたり登録後に変わったりして復元できないチャンクは、検索結果から外れ、`warnings` に
`original unavailable, skipped: ...` が出ます。再同期（doc-link が行う）で直ります。
旧版で登録した文書は、そのまま検索できます（実ファイルの場所を持つ形にするには、`delete_series` してから同期し直します）。

### series による多バージョン管理

`key` はインデックスの名前空間、`series` は同一 KEY 内の複数バージョン識別子。

```
key: "myrepo"
  series: "main"      → main ブランチのスナップショット
  series: "feature-x" → feature ブランチのスナップショット
```

#### ハッシュベース dedup (DIF-02) — Embedding は series 間で共有される

![series と重複排除。main を同期して Embedding を作り、feature を同期しても同じ内容は再利用し、変えた文書だけ計算する](../docs/images/series-dedup.svg)

同一 `key + path` に対して、**内容が完全一致 (SHA-256 ハッシュ一致) するファイルは
Embedding を再計算しない**。既存 record の `series_keys` に新しい series 名だけを
追記して終わる（推論プロバイダーへの Embedding 呼び出しゼロ）。

具体的な挙動:

| シナリオ                                  | 挙動                                                            |
| ----------------------------------------- | --------------------------------------------------------------- |
| **branch 切替 → 同一内容を再 upsert**     | 既存 record に `series_keys += [新 branch]` するだけ。skip 扱い |
| **branch 切替 → 内容変更 (SHA-256 変化)** | 新 record を作成し、旧 record からは当該 series を除去 (DIF-03) |
| **branch 削除 (`delete_series`)**         | `series_keys` から除去。当該 record の series が空なら物理削除  |
| **series が全て残る record**              | そのまま保持 (他 branch から参照されているため)                 |

コスト効果: 600 ファイル × 10 branch を管理しても、branch 間の差分がわずかなら
実 Embedding 呼び出しは差分ファイル分のみ。API 課金は「全ファイル × 全 branch」に
ならない。

#### テスト保証

Rust の MCP 統合テストは、Go 版の形式で保存した Embedding を別の series から再利用し、API 呼び出しがゼロであることを検証します。Go 版の比較用テストは `make test-go` で実行できます。

- `internal/store/store_test.go::TestAppendAndCleanSeries_DIF02` — Store 層の
  「同ハッシュ既存時は series 追記のみ、旧 record は series が空になれば物理削除」
- `internal/mcp/mcp_test.go::TestUpsert_DIF02_SameHashSkips` — MCP handler 層の
  「別 series に同一内容 upsert → Skipped=1、series_keys に両 branch 紐付き」
- `internal/mcp/upsert_integration_test.go::TestUpsertIntegration_DIF02_DoesNotCallEmbedder`
  — Embedder spy で「同一ハッシュ経路で Embedding API が呼ばれない」ことを保証

branch cleanup は `delete_series` (v0.1.9+) または SKILL `/delete-db-series <name>` で。

#### desired-state 同期 (v0.2.0+)

`upsert_documents` は追加専用のため、クライアント側で削除されたファイルには追従できない。
`sync_documents` に **完全な現在のファイル一覧** を渡すと、一覧に無い既存 path が series
から即時に切り離され、当該 series 指定の検索から直ちに消える。切り離しで orphan になった
record は物理削除予約として記録され、保持期間（`trash.retention_days`。設定例は 3 日）
経過後に起動時スイープまたは自動最終処分ワーカーの定期実行で物理削除される（それまでは
同一内容の再 sync で Embedding 再計算なしに復元できる = 自己修復）。branch 削除の検知時は
`schedule_delete_series` で series 全体を予約できる（即時削除しない・再 sync で取り消し可能）。

## AI エージェントからの利用（同梱 SKILL 参考実装）

doc-db は「クライアント側が自分の文書一覧を管理し、サーバーへ同期・検索する」設計のため、
実際の運用にはクライアント実装が必要になる。本リポジトリの
[`.claude/skills/`](../.claude/skills/README.md) に **Claude Code 用の SKILL 8 種を
参考実装として同梱**している:

| SKILL                      | 役割                                                                     |
| -------------------------- | ------------------------------------------------------------------------ |
| `/update-db-specs`         | 仕様文書一式を desired-state 同期（追加・更新・**削除に追従**。v0.2.0+） |
| `/update-db-rules`         | ルール文書一式を同上                                                     |
| `/query-db-specs`          | 仕様文書を 3 signal 検索                                                 |
| `/query-db-rules`          | ルール文書を 3 signal 検索                                               |
| `/delete-db-series <name>` | 指定 series（Git branch 等）を一括除去（branch cleanup）                 |
| `/manage-db-indexes`       | KEY メタデータ提示・ゴミ箱投入・一覧確認・復活を対話的に行う             |
| `/build-doc-db`            | 汎用文書を KEY `generic-docs` に格納・取り消し・一覧確認                 |
| `/query-doc-db`            | `generic-docs` に格納した汎用文書を 3 signal 検索                        |

特徴:

- **Python 3.9+ stdlib のみ**で MCP Streamable HTTP を直接叩く（Claude Code への
  MCP 登録も外部パッケージも不要）
- 対象文書は各プロジェクトのルートに置く **`.doc_structure.yaml`**（specs / rules の
  ディレクトリ定義）から解決する。KEY・series は「プロジェクト名 + git branch」で自動決定
- `/build-doc-db` / `/query-doc-db` は `.doc_structure.yaml` に依らず、KEY `generic-docs`・
  series `main` 固定のプロジェクト横断の格納庫を使う（登録一覧は
  `~/.doc-db/skill-manifests/<key>.<series>.<digest>.json` に永続化）
- 8 ディレクトリを rsync すれば**他プロジェクトでもそのまま動く**

セットアップ・`.doc_structure.yaml` の書式・独自クライアントの作り方は
[`.claude/skills/README.md`](../.claude/skills/README.md) と
[`docs/AI_INTEGRATION_GUIDE.md`](../docs/AI_INTEGRATION_GUIDE.md) を参照。

## ドキュメント

| 文書                                                                                                                  | 内容                                                                                                           |
| --------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------- |
| **[`docs/AI_INTEGRATION_GUIDE.md`](../docs/AI_INTEGRATION_GUIDE.md)**                                                 | **AI skill / agent 向け統合ガイド（PHIL-01 二層アーキ・mode 使い分け・origin_signals 解釈・典型フロー・FAQ）** |
| [`.claude/skills/README.md`](../.claude/skills/README.md)                                                             | 同梱 SKILL 参考実装のガイド（配布方法・`.doc_structure.yaml` の書式）                                          |
| `docs/specs/base/requirements/APP-001`                                                                                | 基本機能要件定義書                                                                                             |
| `docs/specs/base/design/DES-001`                                                                                      | 基本設計書（アーキテクチャ・データモデル・3 signal 検索（§6）・YAML 設定）                                     |
| [`docs/要件定義書・設計書を見落とさないための検索技術.md`](../docs/要件定義書・設計書を見落とさないための検索技術.md) | 検索技術（lexical / dense / hybrid / reranking）の一般的な解説                                                 |
| `docs/specs/install/requirements/APP-002`                                                                             | インストール要件定義書（Homebrew 自家 tap）                                                                    |
| `docs/specs/install/design/DES-002`                                                                                   | インストール設計書（Formula・整合性検証・caveats）                                                             |
| [`CHANGELOG.md`](../CHANGELOG.md)                                                                                     | バージョン履歴（keep-a-changelog 形式）                                                                        |
| `VERSION`                                                                                                             | canonical バージョン文字列（plain text）                                                                       |

## 開発

```bash
make build                 # Rust 版のバイナリビルド
make test                  # Rust 版の単体・MCP 統合テスト（Python 3 が必要）
make test-go               # 移植前の Go 版の比較用テスト
make test-scripts          # scripts/ の回帰テスト（サーバー管理、対応表、SKILL の manifest、ローカル推論の準備、評価）
make eval                  # このリポジトリの文書で、検索品質（質問ごとの文書再現率）を測る。EVAL_PROVIDER=local で provider を選ぶ
make spec-matrix           # 要件・設計とテストの対応表を生成して DES-001 §11.1 に書く（書いたあとに dprint fmt）
make spec-matrix-check     # 対応表が最新かを確かめる（テストのコメントに書いた要件 ID から生成）
cargo audit --deny unsound --deny yanked
make verify-version        # VERSION / CHANGELOG / .version-config.yaml / Formula tag 整合性
make verify-tag            # main の第1親履歴、タグ時点の VERSION / Formula、固定 SHA を検証
make show-config           # 解決済み設定 (log/db パス等) を表示
make show-log              # 設定済みログファイルを tail -f で追跡
```

RustSec の監査では、公式 SDK `rmcp` の間接依存 `chrono` に保守終了の警告が出ます。監査結果に警告を残し、既知の脆弱性、unsound、yanked の検出時は CI を失敗させます。[RustSec アドバイザリ](https://rustsec.org/advisories/RUSTSEC-2026-0543)

## ライセンス

MIT
