---
doc_link_id: dl-badszx
---

# ADR-005 local-embedding の決定記録 dl-gay83x

## 1. ローカル推論サーバーに Text Embeddings Inference（TEI）を使う dl-0chgs1

### 1.1 コンテキスト dl-ka3n3h

doc-db の `provider=local` は、Embedding と Rerank の推論をローカル推論サーバーに任せる。そのサーバーに何を使うかを選んだ決定の時期は不明で、選定当時の比較記録はリポジトリに無い。

本節以降の理由は、現在の要件に照らして各候補の公式の README・ドキュメントを読み、選び直せるかを確認した結果であり、当時の決定の理由ではない。

確認に用いた条件は次の 5 つである。1〜4 は [APP-004][app-004] の要件、5 は設計上の選択である。

1. Embedding と Rerank の両方をローカルで行う（[Embedding][dl-1th94w] の EMB-402、[Rerank][dl-3kfw8e] の RR-401）
2. 起動時にモデルを外部から取得せず、取得済みのディレクトリから起動する（[準備の手順][dl-2qa5fd] の PRP-01）
3. 接続先は loopback に限る（[セキュリティ][dl-z8hszw] の SEC-401）
4. Apple Silicon の Mac で動く（[動作環境の確認][dl-h4x5tt] の ENV-401 の対応する OS・CPU）
5. OpenAI と同じ `/v1/embeddings` で呼べる（[DES-004 §6.2][dl-4jhag3] の Embedder の設計）

### 1.2 決定 dl-pt0v09

doc-db のローカル推論サーバー（`provider=local` の Embedding と Rerank）に、Hugging Face の Text Embeddings Inference（TEI）を使う。Embedding 用と Rerank 用に 2 プロセスを起動する。

決め手は、上記の条件 1・2・4・5 を、公式の機能だけで満たすと確認できたのが TEI だったことである。条件 3 は、どのサーバーを選んでも doc-db 側で満たすため、候補を選り分ける条件には使っていない。TEI について公式ドキュメントで確認できたのは次のとおりである。

- OpenAI 互換の `/v1/embeddings` と、cross-encoder の `/rerank` の両方がある
- `--model-id` にローカルのディレクトリを指定できる
- Apple Silicon の Metal に対応している（Homebrew のバイナリ、または `cargo install -F metal`）
- ライセンスは Apache-2.0、モデル形式は safetensors と ONNX である

接続先を loopback に限る条件（[セキュリティ][dl-z8hszw] の SEC-401）は、doc-db が TEI を空いた loopback のポートで子プロセスとして起動し、接続先を検査することで満たす。TEI 側の機能で満たすものではない。

この理由は、利用者が承認している。承認は、決定の時期と当時の理由が不明であるため、現在の要件での再確認を理由として承認する形で行われた。利用者の発言は次のとおりである。

- 「選ぶ理由: 要件は「Embedding と Rerank の両方をローカルで」「取得済みのディレクトリから外部接続なしで起動」「Apple Silicon で動く」「OpenAI と同じ /v1/embeddings で呼べる」の 4 つです。これを公式の機能だけで満たすと確認できたのは TEI でした。Ollama は Rerank の記載がなく、vLLM は macOS が実験的、Infinity は macOS の記載がありません。が理由で良いのでは？」
- 「ADR に書く TEI の採用理由をどうしますか？（決定の時期と当時の理由は不明です）」への回答: 「現在の要件での再確認を、理由として承認（推奨）」
- 「llama.cpp: 棄却の理由がありません。どう記録しますか？」への回答: 「未確認のため採否を保留と記録（推奨）」

### 1.3 検討した代替案 dl-jb54x9

調査は、2026-12-16 時点の公式の README・ドキュメントを読んだ範囲で行った。「記載が見つからなかった」は、機能が無いことの確認ではない。

| 代替案         | 棄却理由                                                                                                                                                                                                                                 |
| -------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Ollama         | 読んだ 6 ページに、Rerank の API と Metal の記載が見つからなかった。機能が無いことは確認していない。Embedding と Rerank の両方をローカルで行う条件を満たすと確認できなかったため、採用しなかった                                         |
| vLLM           | `/rerank` はある。macOS は実験的な CPU 対応のみで、ソースからのビルドが必要であり、事前ビルド済みの wheel はない（公式ドキュメントの記述）。Apple Silicon の Mac で動く条件を満たすと確認できなかったため、採用しなかった                |
| Infinity（v3） | `/rerank` はある。macOS の記載が見つからなかった。CPU イメージは linux/amd64 向けである。v3 のライセンスは独自の source-available である（README の記述）。Apple Silicon の Mac で動く条件を満たすと確認できなかったため、採用しなかった |

llama.cpp（llama-server）は、棄却していない。`--rerank` と `--embedding` に対応し、GGUF を使う有力な代替だが、次の 4 点を確認できていないため、採否は決まっていない。

- API のエンドポイントのパス
- Metal の扱い
- ruri-v3 が GGUF で使えるか
- メモリ使用量の比較

### 1.4 影響 dl-scamv4

この決定による影響は次のとおりである。

- Embedding 用と Rerank 用に、TEI を 2 プロセス起動する。必要なメモリと動作環境は、[動作環境の確認][dl-h4x5tt] の ENV-401 が定める
- モデルとハッシュの取得は Hugging Face に依存する。取得は準備の手順のときだけで、起動は取得済みのディレクトリから行う。起動中に外部への接続が 0 件であることを確かめたのは Embedding のサーバーだけで、Rerank のサーバーは確かめていない（[準備の手順][dl-2qa5fd] の PRP-05）
- モデルは safetensors 形式で、`/v1/embeddings` と `/rerank` を使う。サーバーを替える場合は、この 2 つの API と、モデルの接頭辞などの作法を引き継ぐ必要がある

この決定が前提とする制約は次のとおりである。

- 本決定の理由は、現在の要件での再確認であり、当時の比較に基づかない
- llama.cpp の採否は決まっておらず、§1.3 の 4 点が未確認である

[app-004]: ../requirements/APP-004_local_embedding_spec.md "02b76d2ac368 dl-jxy5ch"
[dl-1th94w]: ../requirements/APP-004_local_embedding_spec.md#fnc-403-embedding-dl-1th94w "3eb8aeda46e8 dl-1th94w"
[dl-3kfw8e]: ../requirements/APP-004_local_embedding_spec.md#fnc-404-rerank-dl-3kfw8e "f67c0aff1446 dl-3kfw8e"
[dl-2qa5fd]: ../requirements/APP-004_local_embedding_spec.md#fnc-405-準備の手順-dl-2qa5fd "2605db75da8b dl-2qa5fd"
[dl-h4x5tt]: ../requirements/APP-004_local_embedding_spec.md#fnc-406-動作環境の確認-dl-h4x5tt "ec5c3023f0e4 dl-h4x5tt"
[dl-z8hszw]: ../requirements/APP-004_local_embedding_spec.md#fnc-407-セキュリティ-dl-z8hszw "78f163d323a0 dl-z8hszw"
[dl-4jhag3]: ../design/DES-004_local_inference_design.md#62-推論の窓口networkrs-dl-4jhag3 "1f8b0111ed4d dl-4jhag3"
