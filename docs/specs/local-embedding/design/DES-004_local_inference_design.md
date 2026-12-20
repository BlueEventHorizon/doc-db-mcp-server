---
feature_type: temporary-feature
feature_note:
  - 本設計書が、本設計書の対象範囲における現在の設計である。旧設計書の記述は現在の設計ではなく、矛盾の有無に関わらず本設計書へ置き換わっている。本設計書と対応する要件定義書（APP-004）が食い違う場合は要件定義書に従う。
  - 旧仕様ファイルは本 feature 実装完了まで書き換えない。新規ファイル / 新規ディレクトリとして切り出すこと。
  - 本 feature 実装完了後、旧設計書との齟齬を解消する（merge）。merge は意味の統合であり、文書の物理的な結合ではない。
  - 旧設計書と同一スコープの内容は旧設計書側へ移す。スコープが異なる内容は分離したまま維持し、この文書を残す。
doc_link_id: dl-p01qxn
---

# DES-004 ローカル推論（Embedding / Rerank）設計書 <!-- dl-0fz34e -->

用語集: [GLS-001][gls-001]

## 1. 概要 <!-- dl-daddwg -->

[APP-004][app-004] を満たす設計である。起動時に[provider]を 1 つ決め、その[provider]の DB を開き、[モデルの識別子]を照合してから待受を始める。Embedding と Rerank は、[provider]ごとの推論の窓口（`Inference`）を通して呼ぶ。検索・登録の処理（[DES-001][des-001] の search / server）は、窓口だけを知り、どの[provider]かを知らない。

置き換える旧設計の範囲:

| 旧設計                                                                                                                           | 置き換えた後 |
| -------------------------------------------------------------------------------------------------------------------------------- | ------------ |
| [DES-001][des-001] §4.1 起動時の検査（次元数だけの検査）と、スキーマへの `model_identity` 表の追加                               | §6.3・§6.4   |
| [DES-001][des-001] §6.1 のモデルと次元数の表（EMB-02）                                                                           | §6.1・§6.4   |
| [DES-001][des-001] §6.6 LLM Rerank                                                                                               | §6.5         |
| [DES-001][des-001] §7.1 OpenAI への接続（接続先・batch・再試行・timeout）                                                        | §6.2・§6.5   |
| [DES-001][des-001] §9.1 の必須の項目の一覧（CFG-03）と、§9.2 の設定のスキーマ（embedding / rerank の節）                         | §6.1         |
| [DES-001][des-001] §10 の表の「起動時」の行（キーが無ければ終了し、疎通を確かめない）                                            | §6.3         |
| [DES-001][des-001] §10 の表の「Reranker」の行（失敗したら merge 順に戻す）                                                       | §6.5         |
| [DES-001][des-001] §10.2 の `EMBEDDING_FAILED` の文言                                                                            | §6.8         |
| [DES-001][des-001] §11.2 の実行（OpenAI の API キーで測る）                                                                      | §6.10        |
| [DES-002][des-002] §3.3 の `caveats`・`test` の行、§5.1 の caveats の API キーの項目（ほかの 4 項目は残す）、§7.1 の `brew test` | §6.9         |

## 2. シナリオ表 <!-- dl-wbb9zt -->

| シナリオID | 要件ID                   | 型       | きっかけ／条件                                       | 応答                                                                                                                   |
| ---------- | ------------------------ | -------- | ---------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------- |
| S1         | PRV-01〜04・06           | イベント | `doc-db` を引数なしで起動する                        | [provider]を決め、DB を開き、[モデルの識別子]を照合し、待受を始める。理由をログに出す                                  |
| S1a        | PRV-02                   | 異常     | `auto` で OpenAI の[動作テスト]が不合格              | `local` に切り替え、WARN を出す                                                                                        |
| S1b        | PRV-04・エラーケース     | 異常     | 明示した[provider]が使えない／`local` に接続できない | 起動を中止し、原因と手順を出す                                                                                         |
| S1c        | EMB-404・EMB-406         | 異常     | 記録と設定が違う／指紋が一致しない                   | 起動を中止し、違いと、DB を作り直す手順を出す                                                                          |
| S1d        | EMB-407                  | 状態     | [モデルの識別子]の記録が無い DB                      | 現在の[モデルの識別子]を記録して続ける                                                                                 |
| S1e        | SEC-401                  | 異常     | 接続先が loopback でない                             | 起動を中止する                                                                                                         |
| S2         | EMB-403・EMB-405・PDB-03 | イベント | 文書を登録・同期する                                 | 文書の接頭辞を付け、上限の件数ずつ Embedding し、選んだ[provider]の DB に保存する                                      |
| S3         | EMB-403・PRV-05・PRV-07  | イベント | 検索する                                             | 検索の文の接頭辞を付けて Embedding し、結果に[provider]を付ける。切り替え後なら警告を付ける                            |
| S3a        | PRV-05                   | 異常     | 検索の文の Embedding が失敗                          | QRY-DEG-01 のとおり縮退するか、`EMBEDDING_FAILED`                                                                      |
| S4         | RR-401〜404              | イベント | `mode=rerank` で検索する                             | 候補を Rerank し、点の順に並べる（cross-encoder は `local.batch_size` 件ずつ送る。LLM は従来どおり 1 回で渡す）        |
| S4a        | RR-405・RR-402           | 異常     | `openai` の Rerank が失敗                            | 接続先を明示していれば[ローカル推論サーバー]で Rerank、だめならスキップ                                                |
| S5         | INS-402                  | イベント | `--version` / `--help` / `--show-config`             | `--version`・`--help` は設定の読み込みより前、`--show-config` は設定を読んだ後・[動作テスト]と接続の前に処理して終える |
| S6         | PRP-01〜05               | イベント | 利用者が[準備の手順]を実行する                       | 必要なファイルだけを取得し、ハッシュを照合する                                                                         |
| S7         | ENV-401〜403             | イベント | 利用者が動作環境の確認を実行する                     | 測定し、基準と比べた合否を 1 つのファイルに書く                                                                        |
| S8         | QLT-401〜403             | イベント | 評価を実行する                                       | 指定した[provider]で評価セットを測る                                                                                   |

常時型の要件（SEC-402・SEC-403・CFG-401〜406・CMP-401・ERR-401・PDB-01・PDB-02）は、§5 の事前条件・事後条件に書く。

## 3. クラス定義 <!-- dl-aq1r3s -->

| 責務名                           | 保持データ                                                                           | メソッド                                                                    | 協調相手                         | 要件ID                             |
| -------------------------------- | ------------------------------------------------------------------------------------ | --------------------------------------------------------------------------- | -------------------------------- | ---------------------------------- |
| 決め方係（ProviderSelector）     | 設定、API キーの有無                                                                 | `select()`                                                                  | 埋め込み係、推論窓口、接続先検査 | PRV-01〜06・PRE-401                |
| 埋め込み係（Embedder）           | 接続先、モデル、次元数、接頭辞、1 回の件数、制限時間                                 | `embed(texts, purpose)`、`probe()`                                          | 推論 API                         | EMB-402〜405・PRV-03・SEC-401・402 |
| 並べ替え係（Reranker）           | 接続先、モデル、制限時間、1 回の件数（cross-encoder だけ）                           | `rerank(query, candidates)`                                                 | 推論 API                         | RR-401〜404                        |
| 推論窓口（Inference）            | 選んだ[provider]、選んだ理由、埋め込み係、主の並べ替え係、予備の並べ替え係、revision | `embed_query()`、`embed_documents()`、`rerank()`、`identity()`              | 埋め込み係、並べ替え係           | RR-405・PRV-05・PRV-07             |
| 照合係（IdentityCheck）          | DB に記録した[モデルの識別子]                                                        | `verify_or_record(store, identity, fingerprint)`                            | Store                            | EMB-404・406・407                  |
| 接続先検査（LoopbackGuard）      | なし                                                                                 | `check(url)`（起動時。決め方係が呼ぶ）、接続時の名前の解決（`LoopbackDns`） | なし                             | SEC-401                            |
| 準備係（provision_models.py）    | 固定した revision と必要なファイルの一覧                                             | `download`、`verify`                                                        | Hugging Face Hub                 | PRP-01〜05                         |
| 評価係（run_eval.py）            | 評価セット（質問・正解の文書）、基準値                                               | `run(provider)`                                                             | doc-db                           | QLT-401〜403                       |
| 環境確認係（check_local_env.py） | 対応する OS・CPU、必要なメモリ（32GB）                                               | `run`                                                                       | [ローカル推論サーバー]           | ENV-401〜403                       |

```mermaid
classDiagram
    class ProviderSelector {
      +select(config, api_key) Selection
    }
    class Selection {
      inference
      fingerprint
    }
    class Inference {
      provider
      reason
      revision
      +identity()
      +embed_query(text)
      +embed_documents(texts)
      +rerank(query, candidates)
    }
    class Embedder {
      endpoint
      model
      dim
      prefixes
      batch_size
      +embed(texts, purpose)
      +probe()
    }
    class Reranker {
      endpoint
      batch_size（cross-encoder だけ）
      +rerank(query, candidates)
    }
    class IdentityCheck {
      +verify_or_record(store, identity, fingerprint)
    }
    class LoopbackGuard {
      +check(url)
    }
    ProviderSelector ..> Embedder : 動作テスト
    ProviderSelector --> Selection : 返す
    Selection "1" *-- "1" Inference
    Inference "1" *-- "1" Embedder
    Inference "1" *-- "1..2" Reranker
    IdentityCheck ..> Selection : 識別子と指紋を受け取る
    ProviderSelector ..> LoopbackGuard : 起動時の check
    Embedder ..> LoopbackGuard : 接続時の名前の解決（LoopbackDns。local のとき）
    Reranker ..> LoopbackGuard : 接続時の名前の解決（LoopbackDns。cross-encoder のとき）
```

## 4. シーケンス図 <!-- dl-nznq1b -->

### 4.1 S1 起動 <!-- dl-5n1vsb -->

```mermaid
sequenceDiagram
    participant U as 利用者
    participant M as main
    participant S as ProviderSelector
    participant E as Embedder
    participant G as LoopbackGuard
    participant I as IdentityCheck
    participant D as Store
    U->>M: doc-db
    M->>M: 設定を読む（CFG-401）
    M->>S: select(config, api_key)
    alt openai を明示し、API キーが無い
        S-->>M: 起動を中止（S1b。原因はキーが無いこと。動作テストは行わない）
    else 決め方が openai または auto でキーあり
        S->>E: probe()（OpenAI）
        alt 合格
            opt Rerank の接続先を明示した（予備の cross-encoder を作る）
                S->>G: check(Rerank の接続先)
                alt loopback でない
                    S-->>M: 起動を中止（S1e）
                end
            end
            S-->>M: Selection（openai・理由・指紋）
        else 不合格で openai を明示
            S-->>M: 起動を中止（S1b）
        else 不合格で auto
            S->>G: check(local の Embedding と Rerank の接続先)
            alt loopback でない
                S-->>M: 起動を中止（S1e）
            end
            S->>E: probe()（local）
            alt 合格
                S-->>M: Selection（local・理由 probe_failed・指紋。WARN、S1a）
            else 不合格
                S-->>M: 起動を中止（S1b。OpenAI と local の両方の原因）
            end
        end
    else local を明示、または auto でキーなし
        S->>G: check(local の Embedding と Rerank の接続先)
        alt loopback でない
            S-->>M: 起動を中止（S1e）
        end
        S->>E: probe()（local）
        alt 合格
            S-->>M: Selection（local・理由・指紋）
        else 不合格
            S-->>M: 起動を中止（S1b）
        end
    end
    M->>M: DB の場所を決める（M-19）
    M->>D: open(その provider の DB)
    M->>I: verify_or_record(D, 推論窓口のモデルの識別子, 指紋)
    alt 記録なし
        I->>D: 記録する（S1d）
    else 記録・指紋が違う
        I-->>M: 起動を中止（S1c）
    end
    M->>M: 待受を始める（INFO で provider と理由）
```

### 4.2 S2・S3・S4 登録と検索 <!-- dl-n81mm3 -->

```mermaid
sequenceDiagram
    participant C as MCP クライアント
    participant V as server
    participant Q as search
    participant N as Inference
    participant R as Reranker
    C->>V: sync / upsert
    V->>N: embed_documents(チャンク)
    N->>N: 文書の接頭辞、1 回の件数ずつ
    V->>V: その provider の DB に保存
    C->>V: query(mode)
    V->>Q: run(chunks, query, N)
    Q->>N: embed_query(質問)
    alt 失敗
        Q-->>V: QRY-DEG-01（縮退かエラー）
    end
    opt mode=rerank
        Q->>N: rerank(質問, 候補)
        N->>R: 主の Reranker（cross-encoder は local.batch_size 件ずつ、LLM は 1 回で）
        alt 主が失敗し、予備がある（openai のとき）
            N->>R: 予備の Reranker（RR-405）
        else 予備も無いか失敗
            N-->>Q: 失敗（RR-402 でスキップ）
        end
    end
    V-->>C: 結果（provider、切り替え後の警告）
```

### 4.3 S5 引数の処理 <!-- dl-hph5s1 -->

```mermaid
sequenceDiagram
    participant U as 利用者
    participant M as main
    U->>M: doc-db --version / --help / --show-config
    alt --version・--help
        M-->>U: 版・使い方（設定を読まない。M-8）
    else --show-config
        M->>M: 設定を読む（M-15）
        alt 設定に誤りがある
            M-->>U: 誤りを表示して終了
        else 誤りが無い
            M-->>U: provider.select・各 DB の場所・モデル（動作テスト・接続をしない）
        end
    end
```

### 4.4 S6 準備の手順 <!-- dl-wx14nx -->

```mermaid
sequenceDiagram
    participant U as 利用者
    participant P as provision_models.py
    participant H as Hugging Face Hub
    U->>P: download DIR（または verify DIR）
    P->>H: ファイルの一覧とハッシュ（固定した revision）
    alt 取得に失敗、または必要なファイルが一覧に無い
        P-->>U: 失敗（終了コード 1）
    end
    alt verify
        P->>P: 全ファイルを照合（sha256 / git の blob の sha1）
    else download
        P->>P: 取得済みのファイルを照合（一致するものは取得し直さない）
        loop 無いファイル、または一致しないファイルごと
            P->>H: 取得（{ファイル}.part に書く）
            P->>P: .part を照合
            alt 一致した
                P->>P: 正式な名前に変える（一致しない古いファイルを置き換える）
            else 一致しない、または取得に失敗
                P->>P: .part を消す（正式な名前のファイルは置かない・変えない）
            end
        end
    end
    alt 無い・一致しない・取得に失敗したファイルがある
        P-->>U: ファイル・期待値・実際の値（取得の失敗は原因）と、download の再実行で一致するファイルを除いて取得し直せる旨（終了コード 1）
    else すべて一致
        P-->>U: すべて一致（終了コード 0）
    end
```

### 4.5 S7 動作環境の確認 <!-- dl-75q2zs -->

```mermaid
sequenceDiagram
    participant U as 利用者
    participant K as check_local_env.py
    participant T as ローカル推論サーバー（Embedding と Rerank）
    U->>K: run（モデルのディレクトリ、出力先）
    K->>K: 端末の情報（OS・CPU・搭載メモリ・版）
    K->>T: 2 つを起動（空いた loopback の port）
    loop 0.5 秒ごと
        K->>K: メモリとメモリの逼迫を測る
    end
    alt 600 秒以内に応答しない
        K->>K: 「判定できない」とする
    else 応答した
        K->>T: 決まった 64 チャンクの Embedding、10 件の検索（Rerank を含む）
        K->>K: §6.9 の (1)〜(4) で合否を決める
    end
    K->>T: 止める
    K-->>U: 結果の JSON（合否・測定値）
```

### 4.6 S8 評価 <!-- dl-qfyzpc -->

```mermaid
sequenceDiagram
    participant U as 利用者
    participant E as run_eval.py
    participant V as doc-db
    U->>E: run_eval.py --provider openai|local
    E->>E: 一時の HOME・DB・設定（provider.select をその値に）を書く（M-21）
    E->>E: コーパスを固定したコミットから git で一時の HOME の下へ取り出す（§6.10）
    alt 取り出せない（コミットが無い・shallow clone 等）・正解の文書がコーパスに無い
        E-->>U: 実行できなかった（終了コード 2。doc-db を起動しない）
    end
    E->>V: 起動する
    alt 起動を中止した（その provider が使えない）
        E-->>U: 実行できなかった（終了コード 2）
    end
    E->>V: コーパスを登録し、質問ごとに query
    E->>V: 止める
    alt 基準を下回った
        E-->>U: 質問の種類ごとの文書再現率（終了コード 1）
    else 基準を満たした
        E-->>U: 質問の種類ごとの文書再現率（終了コード 0）
    end
```

## 5. 契約 <!-- dl-zdm4ke -->

### 5.1 共有データ定義 <!-- dl-se8gf6 -->

| データ名               | 意味                           | 正本                                       | 書き手     | 読み手                 | ライフサイクル                                        |
| ---------------------- | ------------------------------ | ------------------------------------------ | ---------- | ---------------------- | ----------------------------------------------------- |
| 設定                   | 利用者の設定                   | `~/.doc-db/doc-db.yaml`                    | 利用者     | main、決め方係         | 起動時に 1 回読む                                     |
| 選んだ[provider]と理由 | 起動時の決定                   | 推論窓口（メモリ）                         | 決め方係   | server、search、ログ   | 起動で決まり、停止まで変わらない（PRV-05）            |
| [モデルの識別子]の記録 | DB の Embedding を作ったモデル | その[provider]の DB の `model_identity` 表 | 照合係     | 照合係                 | 最初の起動で作る。以後は変えない（DB を作り直すまで） |
| [provider]ごとの DB    | 文書・チャンク・Embedding      | SQLite ファイル（§6.4）                    | server     | server、search         | [provider]ごとに独立                                  |
| モデルのファイル       | 取得した重みなど               | 利用者が決めたディレクトリ                 | 準備係     | [ローカル推論サーバー] | [準備の手順]で作る                                    |
| 環境確認の結果         | 測定と合否                     | 利用者が指定した JSON ファイル             | 環境確認係 | 利用者                 | 実行ごとに作る                                        |

### 5.2 モジュール表 <!-- dl-wpk3n9 -->

| ID   | アクター   | 区分 | 処理                                   | 入力                                                                                                                       | 出力                                                                              | 事前条件                                                                                                                                                                                                                  | 事後条件                                                                                                                                            | 失敗時                                                                                                                                                                                                                                                              | 要件ID                       |
| ---- | ---------- | ---- | -------------------------------------- | -------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------- |
| M-1  | 決め方係   | 契約 | `select`                               | 設定、API キー（環境変数）                                                                                                 | 推論窓口（選んだ[provider]・理由を持つ）と指紋                                    | 設定が CFG-401 を満たす。API キーは環境変数からだけ読み、設定ファイル・ログ・クライアントに出さない（SEC-403）                                                                                                            | 推論窓口の埋め込み係は[動作テスト]に合格している。指紋は、その合格した[動作テスト]で返ったベクトル（外部への要求を足さない）                        | 起動を中止し、§6.3 の場合ごとの報告を出す（`openai` を明示してキーが無いときは[動作テスト]を行わない）                                                                                                                                                              | PRV-01〜04・06・SEC-403      |
| M-2  | 埋め込み係 | 契約 | `probe`                                | 決まった文                                                                                                                 | 指紋のベクトル                                                                    | なし                                                                                                                                                                                                                      | 次元数が一致し、すべて有限で、ゼロベクトルではない                                                                                                  | 3 回試して不合格（各回の制限時間は `probe_timeout_seconds`）                                                                                                                                                                                                        | PRV-03                       |
| M-3  | 埋め込み係 | 契約 | `embed(texts, purpose)`                | チャンクか質問                                                                                                             | ベクトル（入力と同じ順）                                                          | 件数が 1 回の上限以下                                                                                                                                                                                                     | 用途の接頭辞を付けて送った。`local` は `Authorization` を送らず、環境変数のプロキシを通さずに送った（SEC-402・SEC-403）                             | `EmbeddingFailed`（3 回試す）                                                                                                                                                                                                                                       | EMB-403・405・SEC-402・403   |
| M-4  | 並べ替え係 | 契約 | `rerank`                               | 質問、候補（最大 `top×factor`）                                                                                            | 候補ごとの点（`None` あり）と、捨てた識別子                                       | 候補が 1 件以上                                                                                                                                                                                                           | 点は有限・0〜1。不正な行は捨てた識別子に入る。cross-encoder は環境変数のプロキシを通さずに送った（SEC-402）                                         | エラー（呼び出し元が RR-405 / RR-402）                                                                                                                                                                                                                              | RR-401〜404・SEC-402         |
| M-5  | 推論窓口   | 契約 | `rerank`                               | 同上                                                                                                                       | 点、警告                                                                          | なし                                                                                                                                                                                                                      | 主が失敗し予備があれば、予備の結果と警告                                                                                                            | 主も予備も失敗ならエラー                                                                                                                                                                                                                                            | RR-402・405                  |
| M-6  | 照合係     | 契約 | `verify_or_record`                     | DB、[モデルの識別子]（推論窓口が設定から作る）、M-1 の指紋                                                                 | なし                                                                              | DB が開いている                                                                                                                                                                                                           | 記録が設定と一致し、指紋が許容差内。記録が無ければ記録した                                                                                          | 起動を中止（違いと手順）                                                                                                                                                                                                                                            | EMB-404・406・407            |
| M-7  | 接続先検査 | 契約 | `check`                                | URL                                                                                                                        | なし                                                                              | なし                                                                                                                                                                                                                      | http で、ホストが loopback（名前は解決したすべてが loopback）                                                                                       | 起動を中止                                                                                                                                                                                                                                                          | SEC-401                      |
| M-8  | main       | 契約 | 引数の処理                             | 引数                                                                                                                       | 版・使い方・設定の表示                                                            | なし                                                                                                                                                                                                                      | `--version`・`--help` は設定を読まない。`--show-config` は接続しない                                                                                | 設定の誤りは表示して終了                                                                                                                                                                                                                                            | INS-402                      |
| M-9  | server     | 内部 | 結果に[provider]を付ける               | 推論窓口                                                                                                                   | `provider`、切り替え後の警告                                                      | なし                                                                                                                                                                                                                      | `auto` で切り替えたときだけ警告と KEY の最終の同期の時刻。`provider` は追加の項目で、既存の項目の名前・意味は変えない（CMP-401）                    | 時刻を読めなければ警告に書く                                                                                                                                                                                                                                        | PRV-07・CMP-401              |
| M-10 | 準備係     | 契約 | `download` / `verify`                  | 保存先、モデル                                                                                                             | ファイル、照合の結果                                                              | なし                                                                                                                                                                                                                      | 必要なファイルがすべてハッシュと一致                                                                                                                | 失敗で終了し、ファイル・期待値・実際の値（取得の失敗は原因）と、`download` の再実行で一致するファイルを除いて取得し直せる旨を出す。一致しないファイルは正式な名前で置かない                                                                                         | PRP-01〜05                   |
| M-11 | 環境確認係 | 契約 | `run`                                  | モデルのディレクトリ、出力先                                                                                               | 結果の JSON                                                                       | [ローカル推論サーバー]が導入済み                                                                                                                                                                                          | OS・CPU・起動と応答・メモリの逼迫・必要なメモリ（32GB）と比べた合否と、測定値を書いた。2 つの[ローカル推論サーバー]を止めた。外部へ何も送っていない | 測れなかった項目は理由つきで「判定できない」                                                                                                                                                                                                                        | ENV-401〜403                 |
| M-12 | 推論窓口   | 契約 | `embed_documents`                      | チャンクの本文の並び                                                                                                       | ベクトルの並び（入力と同じ順）                                                    | なし                                                                                                                                                                                                                      | 1 回の件数（`batch_size`）ずつ埋め込み係の `embed(…, 文書)` を呼んだ（M-17）。[provider]を切り替えない（PRV-05）                                    | 失敗した batch の位置と原因を返す。呼び出し元の server は、[DES-001][des-001] §5.2・§10 のとおり、取れた分を保存し、失敗した位置を `document_errors` に入れる                                                                                                       | EMB-403・405・PRV-05         |
| M-13 | 推論窓口   | 契約 | `embed_query`                          | 質問                                                                                                                       | ベクトル                                                                          | なし                                                                                                                                                                                                                      | 埋め込み係の `embed(…, 検索)` を 1 回呼んだ。[provider]を切り替えない（PRV-05）                                                                     | `EmbeddingFailed`（呼び出し元の search が QRY-DEG-01 で扱う）                                                                                                                                                                                                       | EMB-403・PRV-05              |
| M-14 | search     | 契約 | `run(chunks, query, 推論窓口)`         | チャンク、質問・mode・top・literals・`lexical_fallback`、推論窓口                                                          | 結果（hits・warnings）                                                            | なし                                                                                                                                                                                                                      | [DES-001][des-001] §6 のとおり検索した。Embedding は M-13、Rerank は M-5 を通し、M-5 の警告を warnings に足した                                     | M-13 の失敗は、`lexical_fallback: true` で `all` / `rerank` なら lex と grep に縮退し、それ以外は `EMBEDDING_FAILED`（QRY-DEG-01）。`EMBEDDING_FAILED` の識別子・`data.code`・`http_status` は変えず、文言は選んだ[provider]から取得できなかった旨とする（ERR-401） | PRV-05・RR-402・405・ERR-401 |
| M-15 | main       | 内部 | 設定を読む                             | 設定ファイル                                                                                                               | 設定                                                                              | なし                                                                                                                                                                                                                      | CFG-401〜406 を満たす設定を得た                                                                                                                     | 起動を中止（ファイルと箇所）                                                                                                                                                                                                                                        | CFG-401                      |
| M-16 | main       | 内部 | 待受を始める                           | 推論窓口                                                                                                                   | なし                                                                              | M-6 が通った                                                                                                                                                                                                              | 選んだ[provider]と理由を INFO（`auto` で切り替えたときは WARN）で出した                                                                             | 待受に失敗したら起動を中止                                                                                                                                                                                                                                          | PRV-06                       |
| M-17 | 推論窓口   | 内部 | 1 回の件数ずつに分ける                 | チャンクの本文の並び                                                                                                       | `batch_size` 件以下の組の並び                                                     | なし                                                                                                                                                                                                                      | 組を順に並べると元の並びになる                                                                                                                      | なし                                                                                                                                                                                                                                                                | EMB-405                      |
| M-18 | server     | 内部 | その[provider]の DB に保存             | チャンクとベクトル                                                                                                         | なし                                                                              | なし                                                                                                                                                                                                                      | 起動時に開いた、選んだ[provider]の DB（PDB-03）に、[DES-001][des-001] §5.2 のとおり保存した                                                         | DB のエラーは呼び出し元へ伝える                                                                                                                                                                                                                                     | PDB-03                       |
| M-19 | main       | 内部 | DB の場所を決める                      | 選んだ[provider]、設定                                                                                                     | DB のパス                                                                         | なし                                                                                                                                                                                                                      | `openai` は `server.db_path`、`local` は `local.db_path`（省略時は §6.4 の既定の名前）。2 つは別のファイル（PDB-01・PDB-02）                        | 2 つが同じパスなら、設定の読み込みで起動を中止する（M-15）                                                                                                                                                                                                          | PDB-01・02                   |
| M-20 | 評価係     | 契約 | `run_eval.py --provider openai\|local` | `--provider`（省略時 `openai`）、既存の引数（`--binary`・`--queries`・`--top-n`・`--min-recall`・`--max-avg-chunks` など） | 質問の種類ごとの文書再現率と返却チャンク数（標準出力。指定すれば Markdown・JSON） | `openai` は API キーが環境変数にある。`local` は利用者が[ローカル推論サーバー]を起動している（設定の既定の接続先）。どちらも、コーパスの固定したコミットを含むリポジトリの完全な履歴がある（shallow clone でない。§6.10） | 一時の環境を消した（`--keep-tmp` を除く）。利用者の `~/.doc-db` に触れていない                                                                      | 終了コード 0 = 基準を満たした、1 = 基準を下回った、2 = 実行できなかった（その[provider]が使えない・コーパスが欠ける等。原因を標準エラーに出す）                                                                                                                     | QLT-401〜403                 |
| M-21 | 評価係     | 内部 | 一時の環境を作る                       | `--provider`、空いた loopback の port                                                                                      | 一時の HOME・DB・設定                                                             | なし                                                                                                                                                                                                                      | 設定の `provider.select` が `--provider` の値。`local` は `local` の接続先を既定のまま使う                                                          | 書けなければ終了コード 2                                                                                                                                                                                                                                            | QLT-403                      |

## 6. 詳細設計 <!-- dl-2p0r12 -->

### 6.1 設定（CFG-401〜406） <!-- dl-898fef -->

既存の節に加え、`provider` と `local` の節を加える。すべて `deny_unknown_fields` とする。

```yaml
provider:
  select: auto # openai | local | auto（省略時 auto）
  probe_timeout_seconds: 10 # 動作テストの 1 回の制限時間（省略時 10）
embedding: # openai の値。節ごと省略できる
  model: text-embedding-3-large # 省略時
  dim: 3072 # 省略時
  timeout_seconds: 60 # 省略時
rerank:
  model: gpt-4o-mini # openai の値。省略時（現行の既定のまま）
  factor: 3 # 両 provider 共通（CFG-406）。省略時 3
  timeout_seconds: 30 # openai の値。省略時
local: # 節ごと省略できる
  base_url: http://127.0.0.1:8080
  model: cl-nagoya/ruri-v3-310m
  revision: 18b60fb8c2b9df296fb4212bb7d23ef94e579cd3
  dim: 768
  query_prefix: "検索クエリ: "
  document_prefix: "検索文書: "
  batch_size: 32
  timeout_seconds: 60
  # rerank_base_url: http://127.0.0.1:8081 # 省略時はこの値。明示すると RR-405 の予備が作られるので、省略時と同じ動作にするには書かない
  rerank_model: cl-nagoya/ruri-v3-reranker-310m
  rerank_revision: bb46934ee9ed09f850b9fcff17501b3ef7ddb2b3
  rerank_timeout_seconds: 30
  db_path: "" # 省略時は §6.4
```

理由: 既存の `embedding` / `rerank` の節を `openai` の値として残すと、既存の設定ファイルがそのまま起動できる（CFG-402）。`local` の値を別の節に置くので、`dim` がどの[provider]の値かが曖昧にならない（CFG-405）。`rerank_base_url` は、明示したかどうかを `Option` で保持し、RR-405 の予備は明示したときだけ作る（CFG-405）。

### 6.2 推論の窓口（network.rs） <!-- dl-4jhag3 -->

- `Embedder` は列挙型 `OpenAi(..)` / `Local(..)` とする。どちらも OpenAI 互換の `POST {base}/v1/embeddings`（OpenAI は `https://api.openai.com/v1/embeddings`）に `{"model", "input"}` を送り、応答は既存の解析（index で並べ直し、次元数と有限を検査）を使う。`Local` は `Authorization` を送らない
- 用途（`Purpose::Query` / `Purpose::Document`）に応じて、`local` は接頭辞を前に付ける。`openai` は接頭辞を付けない（モデルが求めないため）
- `Local` の Embedding と、cross-encoder の Rerank（`local` の主と、`openai` の予備の両方）の HTTP クライアントは `no_proxy()`（SEC-402）・リダイレクトなし・`LoopbackDns`（名前を解決した結果がすべて loopback でなければ接続しない。既存の `PublicDns` と同じ作り）とする
- 1 回の件数（`batch_size`）: `local` は `local.batch_size`（既定 32。[ローカル推論サーバー]の受付の上限）。`openai` は 100 で固定し、設定では変えない（[DES-001][des-001] §7.1 の値を引き継ぐ。`openai` の動きを変えないため）
- 再試行は既存と同じ（3 回、1 秒・2 秒の待ち）。尽きたら `EmbeddingFailed`

### 6.3 [provider の決め方]と[動作テスト]（PRV-01〜06） <!-- dl-1e6y64 -->

`local` が選ばれた場合、既定では doc-db が `PATH` 上の TEI を子プロセスとして2つ起動する。モデルの既定先は `~/.doc-db/models/`（`local.models_dir` で変更可能）。起動には取得済みの固定スナップショットと空きループバックポートを使い、外部取得しない。両方の `/health` の成功を `local.tei_startup_timeout_seconds`（既定600秒）まで待つ。子プロセスは起動失敗・起動中の中断・終了時に停止する。`local.manage_tei: false` では外部管理の TEI に接続し、停止しない。TEI を使う理由と、検討した代替案は [ADR-005][adr-005] に記録している。

- [動作テスト]の文は固定の `doc-db の動作テストと、モデルの指紋に使う決まった文です。` とし、用途は文書（`local` は文書の接頭辞を付ける）とする。返ったベクトルを指紋として照合係に渡す（[動作テスト]と EMB-406 で、外部への要求を 1 回で済ませる）
- 3 回試す。1 回ごとの制限時間は `probe_timeout_seconds`。間の待ちは 1 秒・2 秒
- 理由は `explicit` / `no_api_key` / `probe_passed` / `probe_failed: <原因>` の 4 つ。ログ（PRV-06）と、切り替えたときの警告（§6.6）の判定に使う
- `openai` を明示して API キーが無いときは、[動作テスト]を行わずに起動を中止する（[DES-001][des-001] §10 の「キーが無ければ終了する」を引き継ぐ）
- 起動を中止するときの報告（[APP-004][app-004] のエラーケース）:
  - `openai` を明示して使えない: 原因（キーが無い、または[動作テスト]の失敗の内容）と、`provider.select` に `local` か `auto` を選べること
  - `local` に接続できない（`local` の明示、`auto` でキーが無い、`auto` で OpenAI が不合格のいずれも）: 接続先と、[ローカル推論サーバー]を起動する手順の案内。`auto` で OpenAI が不合格だったときは、OpenAI の原因も並べる
  - 接続先が loopback でない: 接続先と、接続先を loopback に限ること

### 6.4 [provider]ごとの DB と[モデルの識別子]（PDB-01〜03・EMB-404〜407） <!-- dl-9dpd8m -->

- `openai` の DB は `server.db_path`（PDB-02）。`local` の DB は `local.db_path`、省略時は `server.db_path` の拡張子の前に `.local` を入れた名前（`docdb.sqlite` → `docdb.local.sqlite`。拡張子が無ければ末尾に `.local`）
- 表 `model_identity(name TEXT PRIMARY KEY, value TEXT NOT NULL)` を加える。行は `provider`・`model`・`revision`・`dim`・`query_prefix`・`document_prefix`・`fingerprint`（指紋のベクトルの JSON）
- [モデルの識別子]は、推論窓口が設定から組み立てる（`identity()`。revision は推論窓口が持つ）。行は[provider]によらず同じ 7 つを作る。`openai` の `revision`・`query_prefix`・`document_prefix` は空文字とする（OpenAI はモデルの revision を公開せず、接頭辞を付けないため）
- 照合: 指紋以外の行は文字列で完全一致。指紋は、記録した指紋とのコサイン類似度が許容差以上なら一致とする。許容差は **0.999** とする（TBD-403 で確定）
  - 許容差が要る根拠（測定済み）: 同じモデル・同じ文でも、Hub から取得して起動した実行と、手元のディレクトリから起動した実行で、ある 2 文のコサイン類似度が 0.7401 と 0.7400 になった（2026-12-09。float16 と Metal の計算による）。完全一致で照合すると、同じモデルでも起動を中止してしまう
  - 確定の根拠（2026-12-12 の `scripts/local/measure_fingerprint.py` の測定）: `local` は[ローカル推論サーバー]を起動し直して 3 回 × 20 本（1770 組）で、コサイン類似度の最小値 1.0。`openai` は 1 回 × 20 本（190 組）で最小値 1.0。許容差は `local` の測定で決めた。`openai` は 1 回で揺れが無く、許容差に影響しないため、3 回は測らなかった（利用者の判断）
  - 値の意味: 同じ端末で起動し直した測定の最小値は 1.0 で、0.999 はそれに余裕を持たせた値である。別のチップや CPU 版での揺れは測っていない（そこで起動を中止されたときは、その指紋の類似度を測り、この値を見直す）。照合の目的は、取り違えによって Embedding の検索が黙って無意味になることを防ぐことで、悪意のある置き換えの検出ではない
  - 照合の費用: 照合は起動時に 1 回だけで、指紋には[動作テスト]の結果をそのまま使う。照合のために Embedding を増やさず、登録・検索の処理にも加えない
- 記録が無い DB（EMB-407）: その時点の[モデルの識別子]（指紋を含む）を書く。既存の次元数の検査（[DES-001][des-001] §4.1）は残す

### 6.5 Rerank（RR-401〜405） <!-- dl-hww146 -->

- `Reranker` は列挙型 `Llm(..)`（既存の LLM Rerank）/ `CrossEncoder(..)` とする
- `CrossEncoder` は `POST {rerank_base_url}/rerank` に `{"query", "texts", "raw_scores": false, "truncate": true}` を送り、`[{index, score}]` を受ける。本文は既存と同じく見出しと本文を 1000 文字で切る。`local.batch_size`（Embedding と共有する。既定 32。2 つの[ローカル推論サーバー]の受付の上限は、どちらも既定で 32）件ずつ送り、index を元の位置へ戻して合わせる。上限を超えて拒まれたときは、Rerank の失敗として RR-402 に従う
- 接続先: cross-encoder の Rerank を作るとき（`local`、または `openai` で `rerank_base_url` を明示したとき）は、起動時に決め方係がその接続先を接続先検査（M-7）に通し（`local` は Embedding の接続先と一緒に）、不合格なら起動を中止する（SEC-401）。HTTP クライアントは §6.2 と同じ作り（`no_proxy()`・リダイレクトなし・`LoopbackDns`）とし、接続の時点でも解決したアドレスを検査する（SEC-402）。`openai` の予備は検索の途中で初めて使うので、起動時に検査しないと loopback でない接続先へ文書と質問が送られうるため
- 検査: index が範囲外・重複、点が有限でないか 0〜1 の外 → その行を捨て、識別子を `dropped` に入れる（既存の `RerankOutcome` をそのまま使う）
- 推論窓口は、主（`openai` なら `Llm`、`local` なら `CrossEncoder`）と予備（`openai` で `rerank_base_url` を明示したときだけ `CrossEncoder`）を持つ。主が失敗したら予備を使い、`warnings` に `rerank fell back to local: <原因>` を書く。予備も失敗したら既存の `rerank failed, kept merged order` に落ちる（RR-402）

### 6.6 検索の結果（PRV-07・CMP-401） <!-- dl-fj6431 -->

- 結果に `provider`（`"openai"` / `"local"`）を加える（追加の項目なので、既存のクライアントは無視できる）
- 理由が `probe_failed` のときは、`warnings` の先頭に `provider switched to local at startup (<原因>); last sync of key <KEY>: <keys.last_synced_at>` を加える。同期の時刻は、文書・チャンクの失敗がなく `sync_documents` の差分処理が確定したときに、変更の有無にかかわらず既存の KEY に記録する。`upsert_documents` だけでは記録せず、最終更新日時 `keys.last_updated_at` の意味も変えない。旧 DB には NULL の列を追加し、成功応答では時刻の記録がなければ `never` と表示する。未登録の KEY には従来どおり `KEY_NOT_FOUND` を返し、成功応答の `warnings` は付けない

### 6.7 起動の順序（INS-402） <!-- dl-1tryem -->

`--version` と `--help` は設定を読む前に処理する。`--show-config` は既存設定、未配置なら組み込みの既定設定から `provider.select`・各 DB の場所・モデルを表示する。設定ファイルの作成、[動作テスト]、接続は行わない。

### 6.8 エラー（ERR-401） <!-- dl-5shq0k -->

`EMBEDDING_FAILED` の識別子・`data.code`・`http_status` は変えない。文言の「OpenAI から」を「選んだ[provider]（`openai` / `local`）から」に変える。`ApiStatus` の文言も「推論 API が HTTP n を返しました」にする。

### 6.9 配布（INS-401・INS-403・ENV-401・PRP） <!-- dl-vbyv13 -->

- `scripts/local/provision_models.py`（準備係。Python 標準ライブラリだけ。PRP-01〜04）。取得するモデルと revision は、この script の固定の表が正本である。設定の `local.model`・`local.revision`・`local.rerank_model`・`local.rerank_revision` は、[モデルの識別子]の記録とログ・`--show-config` の表示に使う値で、既定値はこの表と同じ値とし、一致をテストで確かめる。使い方は `provision_models.py download <DIR>` と `provision_models.py verify <DIR>`
  - 対象と必要なファイル（[ローカル推論サーバー] 1.10.0 が起動に使うファイル。README・評価の値・`tokenizer.model` などは取得も照合もしない）:

    | モデル（revision）                                                              | 必要なファイル                                                                                                                                                  |
    | ------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------- |
    | `cl-nagoya/ruri-v3-310m`（`18b60fb8c2b9df296fb4212bb7d23ef94e579cd3`）          | `1_Pooling/config.json`・`config.json`・`config_sentence_transformers.json`・`model.safetensors`・`modules.json`・`sentence_bert_config.json`・`tokenizer.json` |
    | `cl-nagoya/ruri-v3-reranker-310m`（`bb46934ee9ed09f850b9fcff17501b3ef7ddb2b3`） | `config.json`・`model.safetensors`・`tokenizer.json`                                                                                                            |

  - ハッシュの取得元: `GET https://huggingface.co/api/models/{repo}/tree/{revision}?recursive=true` の各ファイルの項目。LFS のファイルは `lfs.oid`（sha256）、それ以外は `oid`（git の blob の sha1）を期待値とする。revision を commit の hash で固定しているので、期待値は変わらない。必要なファイルが一覧に無ければ失敗とする
  - 照合: LFS のファイルはファイル全体の sha256、それ以外は `"blob {バイト数}\0"` にファイルの中身を続けたものの sha1 を計算し、期待値と比べる
  - 保存先の配置: Hugging Face のキャッシュと同じ `<DIR>/models--{org}--{name}/snapshots/{revision}/{ファイル}`。[ローカル推論サーバー]は、このディレクトリを `--model-id` に指定して起動する（Hub を参照しない。PRP-05）
  - `download`: まず取得済みのファイルを照合する。一致するファイルは取得し直さない（PRP-02）。無いファイルと、一致しないファイルを `https://huggingface.co/{repo}/resolve/{revision}/{ファイル}` から `{ファイル}.part` に取得し、`.part` を照合する。一致したものだけを正式な名前に変える（一致しない古いファイルを置き換える）。一致しない・取得に失敗した `.part` は消し、正式な名前のファイルを置かない（一致しないファイルを使わない）
  - `download` の進捗は、ファイルごとに受信済みバイト数を標準エラー出力へ表示する。応答から総量が分かる場合は総量と割合も表示する。受信完了と照合成功は別々に表示する。
  - `verify`: 取得しない。ハッシュの一覧を得るため Hub の API には接続し、全ファイルを照合する（PRP-03）
  - 失敗（ファイルが無い・一致しない・取得に失敗した・一覧に無い）は、ファイル・期待値・実際の値（取得の失敗は原因）を出し、`download` を再実行すれば一致するファイルを除いて取得し直せることを案内して、終了コード 1 で終える（M-10。[APP-004][app-004] のエラーケース）
  - Homebrew Formula では `share/doc-db/provision_models.py` に同梱し、caveats から `python3` で実行する方法を案内する。TEI 本体とモデルは Formula には同梱しない
- `scripts/local/check_local_env.py`（環境確認係）: `sysctl hw.memsize`・`machdep.cpu.brand_string`・`uname -m`・`sw_vers`・`text-embeddings-router --version` を集め、空いた loopback の port で、Embedding と Rerank の[ローカル推論サーバー]を両方起動する（`local` は両方を同時に使うため）。0.5 秒ごとに、2 つの合計のメモリを `footprint`（無ければ `ps` の RSS）で、macOS のメモリの逼迫を `sysctl kern.memorystatus_vm_pressure_level` で測る。起動から応答までの時間、決まった 64 チャンクの Embedding と、10 件の検索（Rerank を含む）の時間を測る。結果を JSON に書き、2 つの[ローカル推論サーバー]を止める
  - 合否（ENV-401 の基準と比べる）: 次の (1)〜(4) をすべて満たせば合格。(1) OS が macOS で、CPU が Apple Silicon（`uname -m` が `arm64`）である（ENV-401 の対応する OS・CPU）。(2) 2 つの[ローカル推論サーバー]が起動して応答し、Embedding と検索を終えた。(3) 測定の間、メモリの逼迫が critical（4）に達しなかった。(4) 搭載メモリが、ENV-401 の必要なメモリ（32GB = 32 × 1024³ バイト）以上である。必要なメモリの値を未設定（`None`）にしたときは、この項目を「未確定」と書き、合否を (1)〜(3) で決める。
  - 記録するだけの値: ピークのメモリ・待機中のメモリ・起動から応答までの時間・Embedding と検索の時間（ENV-401 の値を見直す材料。合否には使わない）
  - 起動を待つ上限は 600 秒とし、超えたら「判定できない」とする（測定を終わらせるための打ち切りで、合否の基準ではない）
  - 応答の確認: 2 つの[ローカル推論サーバー]それぞれに、起動から 0.5 秒ごとに `GET /health` を送り、HTTP 200 が返ったら応答したとする
  - 起動の環境: `HF_HUB_OFFLINE=1` を付けて起動し、Hugging Face Hub を参照させない（PRP-01・PRP-05）
  - 測定の内容: 決まった 64 チャンクを、文書の接頭辞を付けて `local.batch_size` の既定（32）件ずつ Embedding する。決まった 10 件の検索の文を、検索の文の接頭辞を付けて Embedding し、コサイン類似度の上位 30 件（`top_n` 10 × `rerank.factor` 3。RR-403）を、本文を 1000 文字で切って `/rerank` に送る
  - 項目ごとの判定: (1)〜(4) の各項目は「合格」「不合格」「判定できない」（(4) は必要なメモリを未設定にしたとき「未確定」）のどれかとする。(3) は、逼迫を 1 回も測れないとき、または (2) が合格でない（測定を最後まで行えなかった）ときは「判定できない」とする
  - 全体の判定: 「未確定」を除いた項目に「不合格」があれば不合格、無くて「判定できない」があれば判定できない、それ以外は合格
  - 終了コード: 0 = 合格、1 = 不合格、2 = 使い方の誤り、3 = 判定できない、4 = 結果のファイルを書けない、130 = 中断された（Ctrl-C・SIGTERM・SIGHUP。起動したサーバーを止めてから終える）。結果の JSON には、中断の前に決まっていた結果と理由を残し、中断されたことを書き足す
- Formula の `test`: [DES-002][des-002] §7.1 の 2 つの確認（`doc-db --version` の出力が Formula の版と一致すること、同梱の `doc-db.yaml.example` を読み込めること）を残す。サーバーの起動には、API キーを使わず、Ruby の `TCPServer` で loopback に `/v1/embeddings` の stub（768 次元の決まった値）を立てる。同梱の `doc-db.yaml.example` を元に、`provider.select: local`、`local.base_url` を stub、DB を一時のパスに書き換えた設定で起動し、MCP initialize のサーバー名と版を照合する（INS-403）
- `doc-db.yaml.example`: §6.1 の `provider` と `local` の節を、省略時と同じ値とコメントで加える（既存の節は変えない。CFG-402）
- `scripts/local/measure_fingerprint.py`（指紋の揺れの測定。TBD-403 の値を決めた道具。Python 標準ライブラリだけ）: `--provider local|openai` を取る。[動作テスト]の文を 20 回 Embedding し、ベクトルを JSON に追記する。`local` は利用者が起動した[ローカル推論サーバー]に送り、利用者が起動し直して 3 回以上実行する（外部へは何も送らない）。`openai` は API キーで OpenAI に送る（送るのは起動のたびに送っている[動作テスト]と同じ文だけ）。`report` で、[provider]ごとに、すべての組のコサイン類似度の最小値・平均を出す。許容差は 1 つとし、測定の最小値より小さい値で決め、根拠と測定値を本書 §6.4 に書く。0.999 は `local` の 3 回の測定で決めた。`openai` は 1 回の測定で揺れが無く、3 回は測らなかった（利用者の判断。§6.4）
- caveats: [DES-002][des-002] §5.1 の項目（設定ファイル `doc-db.yaml.example` のホームへのコピー、doc-db サーバーの起動、Claude Code の `claude mcp add --transport http`、Claude Desktop の `url` 形式の登録。GUI-01〜04）を残し、API キーの項目（FML-05）を INS-401 の項目に置き換える。INS-401 の項目は、[provider の決め方]、OpenAI API キー（任意。`openai` で使う場合）、[準備の手順]と[ローカル推論サーバー]の起動のコマンド、ENV-401 の動作環境である。対応する OS と CPU は、検証した **macOS・Apple Silicon（Metal）** とする（Intel の Mac は検証していないので対象外）。必要なメモリは 32GB とし、実測は 64GB の Mac だけ（待機中 Embedding 17GB・Rerank 2.6GB、起動の途中に一時的に増える）で、それより少ない Mac では確かめていないことを併記する（ENV-401）

### 6.10 評価（QLT-403） <!-- dl-q4820m -->

ローカル評価は一時の doc-db 自身が TEI を起動する。実行元のホームに準備済みの `~/.doc-db/models/` を読み取り専用で参照し、`--models-dir` で別の保存先を指定できる。実モデルで起動・同期・Rerank・停止だけを検証する場合は `scripts/local/smoke_managed_tei.py` を使用する。

既存の `scripts/eval/run_eval.py`（一時の HOME・DB・設定で doc-db を起動し、コーパスを登録して質問ごとに query する）に `--provider openai|local`（省略時 `openai`。従来の動き）を加える（M-20・M-21）。`local` のときは API キーを求めず、子のプロセスへ API キーを渡さない。終了コードは従来どおり 0・1・2 とする。コーパスは、作業ツリーの文書ではなく、`run_eval.py` に固定したコミット（`1b20e33`。QLT-401 の `local` の値を測ったコミット）の文書を、評価のたびに git から一時の環境へ取り出して使う。作業ツリーの文書は変更とともに増減し、それを相手に測ると、実装の変化とコーパスの変化を区別できず、基準値と比べられないためである。取り出せない（コミットが無い・shallow clone 等）ときは、終了コード 2 とする。評価セットを変えるときだけ、固定するコミットを更新して基準値を測り直す。

## 7. 追跡表 <!-- dl-qttj43 -->

| 要件ID           | 設計要素                                 |
| ---------------- | ---------------------------------------- |
| PRE-401・PRE-402 | S1、M-1、§6.9                            |
| PRV-01〜04・06   | S1・S1a・S1b、M-1・M-2、§6.3             |
| PRV-05           | S3a、M-12・M-13、§6.2                    |
| PRV-07           | S3、M-9、§6.6                            |
| PDB-01〜03       | M-18・M-19、§6.4                         |
| EMB-402〜407     | S1c・S1d・S2、M-3・M-6、§6.1・§6.2・§6.4 |
| RR-401〜405      | S4・S4a、M-4・M-5、§6.5                  |
| PRP-01〜05       | §4.4、S6、M-10、§6.9                     |
| ENV-401〜403     | §4.5、S7、M-11、§6.9                     |
| SEC-401〜403     | M-1・M-3・M-4、S1e、M-7、§6.2            |
| INS-401〜403     | §4.3、S5、M-8、§6.7・§6.9                |
| EXT-401〜403     | §6.2・§6.5・§6.9                         |
| CFG-401〜406     | §6.1                                     |
| QLT-401〜403     | §4.6、S8、M-20・M-21、§6.10              |
| CMP-401・ERR-401 | M-9・M-14、§6.6・§6.8                    |

## 8. 未確定事項 <!-- dl-wr8bez -->

なし。[APP-004][app-004] の TBD-401（必要なメモリ 32GB。§6.9）と TBD-403（指紋の許容差 0.999。§6.4）は、2026-12-13 に利用者の判断で確定した。

[gls-001]: ../glossary/GLS-001_local_embedding_glossary.md "09acd16d948b dl-f7rb85"
[app-004]: ../requirements/APP-004_local_embedding_spec.md "44989a973bb9 dl-jxy5ch"
[des-001]: ../../base/design/DES-001_doc_db_mcp_server_design.md "54e6e7cb11bc dl-1k1nt8"
[des-002]: ../../install/design/DES-002_install_design.md "69bc7de494d8 dl-kc5xj5"
[adr-005]: ../adr/ADR-005_local_embedding.md "e13361433e4d dl-badszx"
