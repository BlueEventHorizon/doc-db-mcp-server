# 競合調査 (Competitive Landscape)

調査日: 2026-12-16（前回: 2026-07-03）

doc-db-mcp-server と同種の機能（Markdown ドキュメントのハイブリッド検索 MCP サーバー）を
提供する OSS / 商用サービスをウェブ調査した結果のまとめ。

各プロジェクトの README（GitHub の README 本文）を読んで確認した事実だけを表に書く。
README に書かれていないことは「記載なし」とし、「無い」とは書かない。

## 結論

**今回の調査範囲では、完全代替品は見つからなかった。** 個々の技術要素（ハイブリッド検索、MCP 対応、
SQLite、単一バイナリ、ローカル推論、任意の rerank）は、それぞれ他プロダクトに実例がある。
これらを全て組み合わせた上で、次の 2 点を持つものは見つからなかった。

- Git branch 名を series として、同一 KEY 内に複数バージョンを共存させる
- grep を独立した recall signal として常時並列に実行し、`origin_signals` で出所を示す二層検索思想 (PHIL-01)

前回の調査（2026-07）から、ローカル推論（Embedding・rerank）と Rust 単一バイナリの組み合わせは、
doc-db の独自性ではなくなった（`mcp-md-wiki` が近い構成を取る）。

## 比較表

| プロダクト                                                                                                                                                                 | 言語/配布                                                                           | 検索方式                                                                                                             | Embedding / rerank の実行場所                                                                                           | MCP 対応                                           | doc-db との違い                                                                                                                                                                             |
| -------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **doc-db-mcp-server（本プロジェクト）**                                                                                                                                    | Rust 単一バイナリ、Homebrew 自家 tap。SQLite 1 ファイルで完結（`rusqlite` bundled） | Embedding + BM25 + 全文 GREP の 3 signal を並列実行し、`origin_signals` で出所を示す。rerank は任意（`mode=rerank`） | `provider.select` で OpenAI / ローカル（TEI）を選ぶ。`auto` は API キーが無ければローカル。Embedding・rerank とも両対応 | Streamable HTTP（11 ツール）                       | （比較の基準）branch 名を series として同一 KEY 内に共存。文書単位のハッシュ dedup                                                                                                          |
| [Qmd](https://github.com/ehc-io/qmd)                                                                                                                                       | TypeScript（README に明記なし）、npm 配布                                           | BM25 (SQLite FTS5) + ベクトル (sqlite-vec) + RRF + LLM rerank + クエリ拡張                                           | すべてローカル（node-llama-cpp + GGUF。初回に Hugging Face から取得）                                                   | stdio / Streamable HTTP                            | 最も近い設計思想。単一バイナリではなく npm パッケージ。series/branch 概念なし。BM25・ベクトル・deep の 3 ツールを分けるが、grep 相当の signal はない                                        |
| [ck (BeaconBay)](https://github.com/BeaconBay/ck)                                                                                                                          | Rust、`cargo install`（brew / apt は準備中）                                        | セマンティック (FastEmbed) + BM25 (Tantivy) + RRF。grep 互換の `regex_search` ツールも持つ                           | Embedding はローカル（FastEmbed）。rerank は記載なし                                                                    | `ck --serve`（stdio 相当、transport 名は記載なし） | rerank の記載なし。git branch の扱いは記載なし。dedup は blake3 のチャンク単位（ハッシュで再計算を避ける目的は共通）                                                                        |
| [mcp-md-wiki (St0nefish)](https://github.com/St0nefish/mcp-md-wiki)                                                                                                        | Rust 単一バイナリ、Docker 配布が中心                                                | sparse + dense のハイブリッド + RRF（Qdrant）。rerank は任意（既定 off）                                             | 既定はローカル（llama.cpp の OpenAI 互換サーバー）。外部の OpenAI 互換 API も指定可                                     | Streamable HTTP                                    | Markdown wiki（frontmatter スキーマ検証・git への書き込み・ブラウザ UI）。追跡する git branch は設定で 1 つ（`GIT_BRANCH`）。複数 branch の共存は記載なし。ベクトル DB に Qdrant が別途必要 |
| [MCP-Markdown-RAG](https://github.com/Zackriya-Solutions/MCP-Markdown-RAG)                                                                                                 | Python（`uv` で起動）                                                               | ベクトル検索のみ（Milvus、ファイル DB）。BM25・rerank は記載なし                                                     | ローカル（約 50MB のモデルを初回に取得）                                                                                | ツールは `index_documents` / `search` の 2 つ      | 検索方式が単純。GREP・series なし。変更ファイルだけを再インデックスする（ハッシュ使用の記載なし）                                                                                           |
| [ragdocs (andnp)](https://glama.ai/mcp/servers/andnp/ragdocs-mcp)                                                                                                          | Python                                                                              | FAISS + Whoosh (BM25) + グラフ探索（紹介ページの記述。README は未精査）                                              | 未確認                                                                                                                  | あり                                               | git 履歴のセマンティック検索はあるが、branch 単位の series 管理ではない                                                                                                                     |
| [docs-mcp-server (arabold)](https://github.com/arabold/docs-mcp-server)                                                                                                    | TypeScript、npm / Docker                                                            | SQLite FTS5 + sqlite-vec + RRF（重みは設定可）。Embedding 未設定なら全文検索のみ。rerank なし                        | 選択制（OpenAI / Ollama / Gemini / Vertex AI / Bedrock / Azure / OpenAI 互換）                                          | stdio / Streamable HTTP                            | 対象はライブラリのドキュメント（Web・npm・PyPI 等）。バージョンはライブラリ版のラベルで、git branch ではない。利用状況のテレメトリが既定で有効                                              |
| [MCP Toolbox for Databases (Google Cloud)](https://medium.com/google-cloud/find-the-right-docs-every-time-announcing-versioned-documentation-for-mcp-toolbox-f94e8180d304) | —                                                                                   | バージョン管理されたドキュメント検索                                                                                 | —                                                                                                                       | あり                                               | 「バージョン」はリリースバージョンの概念で、Git branch 名をそのまま series として扱う設計ではない（2026-07 時点の調査。今回は再確認していない）                                             |

### 未精査（検索結果の紹介文で存在を確認しただけ。README は読んでいない）

`LocalVectorSearchMcp`（SQLite FTS5 + sqlite-vec + RRF）、`markdown-memory`（BM25 + ONNX 埋め込み、節単位で返す）、
`docs-search-mcp`（BM25 + Ollama 埋め込み + RRF、読み取り専用）、`knowledge-rag`（ハイブリッド + cross-encoder rerank）、
`rag-mcp`（ハイブリッド + 任意 rerank）、`gnosis-mcp`（FTS5 + ベクトル + 任意 cross-encoder rerank、git 履歴も索引）。
ハイブリッド検索 + ローカル推論 + 任意 rerank の組み合わせは、すでに一般的になっている。

## 観点別の評価

### 1. ベクトル + BM25 + grep 3-signal 並列の MCP サーバー

ベクトル + BM25 のハイブリッドは一般的で、RRF 融合も多い。ck は grep 互換の `regex_search` を別ツールとして
持つが、**grep を独立 signal として常時並列実行し、`origin_signals` で出所を可視化する設計**は、
今回読んだ範囲では見当たらなかった。

### 2. Git branch 単位のバージョニング (series)

`mcp-md-wiki` は git リポジトリの 1 つの branch を追跡する。MCP Toolbox や arabold の docs-mcp-server の
「バージョン」はリリース / ライブラリ版の軸である。
**Git branch 名をそのまま series 識別子として、複数バージョンの文書を 1 つの KEY 内で共存させる**
設計は、今回読んだ範囲では見つからなかった。doc-db の独自性が高い部分。

利点:

- **branch ごとに検索を絞れる**: series を指定すれば、その branch の文書だけが対象になる。他の branch の古い仕様が混ざらない
- **複数 branch を低コストで持てる**: 内容が同じ文書は Embedding を共有する（DIF-02）。branch を増やしても、変えた文書だけを計算する
- **後始末が簡単**: branch を消すときは `delete_series` で、その branch の分だけを一括して除ける。他の branch が使う文書は残る

### 3. 単一バイナリ配布

doc-db は Rust 単一バイナリで、SQLite は `rusqlite`（bundled）。外部のベクトル DB は不要。
ck と `mcp-md-wiki` も Rust 単一バイナリであり、単一バイナリ自体は珍しくなくなった。
差は、`mcp-md-wiki` が Qdrant を別に必要とする点と、doc-db は SQLite 1 ファイルで完結する点にある。

### 4. ハッシュベース dedup による Embedding 再計算の回避

ck の blake3 によるチャンク単位の変更検出が近い。doc-db は文書単位の dedup で、
**内容が SHA-256 一致する文書は Embedding 計算をスキップし、既存 record に series を追記する**（DIF-02）。
branch を切り替えて再登録しても、内容不変なら再計算しない。OpenAI を使う場合は API 課金も発生しない。

### 5. ローカル推論

Qmd・ck・`mcp-md-wiki` はローカル推論に対応済みで、doc-db が先行しているわけではない。
doc-db は `provider.select: auto` で、API キーが無ければローカル（TEI + 日本語向けモデル）を使い、
キーがあれば OpenAI を使う。Embedding と rerank の両方をローカルで動かせる。

## doc-db-mcp-server の強み / 弱み

**強み**

- Rust 単一バイナリ + SQLite 1 ファイルで完結する配布（外部のベクトル DB 不要）
- branch 単位 series 管理によるマルチバージョン共存
- 文書単位のハッシュ dedup による Embedding 再計算の回避 (DIF-02)
- grep を独立 signal として併用し、embedding の意味的取りこぼしを補う (PHIL-01)
- OpenAI とローカルを選べる推論（Embedding・rerank とも）。ローカルでは日本語向けモデルを使う

**弱み**

- ローカル推論には、TEI と取得済みモデルの準備が必要（Qmd のように初回実行時に自動取得する方式ではない）
- ローカル推論はメモリを使う（Embedding と rerank の 2 つのモデルを常駐させる）
- ユーザーベース・エコシステムの小ささ（Qmd / ck は既に一定の認知度がある）
- Embedding の dedup が文書単位のため、文書の一部だけを変えても文書全体を再計算する（ck はチャンク単位）

## 参考ソース

- [Qmd (ehc-io)](https://github.com/ehc-io/qmd) / [上流 tobi/qmd](https://github.com/tobi/qmd)
- [ck (GitHub)](https://github.com/BeaconBay/ck)
- [mcp-md-wiki (GitHub)](https://github.com/St0nefish/mcp-md-wiki)
- [MCP-Markdown-RAG (GitHub)](https://github.com/Zackriya-Solutions/MCP-Markdown-RAG)
- [ragdocs-mcp (Glama)](https://glama.ai/mcp/servers/andnp/ragdocs-mcp)
- [docs-mcp-server (GitHub)](https://github.com/arabold/docs-mcp-server)
- [MCP Toolbox バージョン管理ドキュメント (Google Cloud Medium)](https://medium.com/google-cloud/find-the-right-docs-every-time-announcing-versioned-documentation-for-mcp-toolbox-f94e8180d304)
