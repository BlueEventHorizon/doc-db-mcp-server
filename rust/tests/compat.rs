//! 既存の呼び出し側（doc-link）との互換テスト（CMP-01）。
//!
//! doc-link は、doc-db の `sync_documents`・`get_sync_status`・`query` の 3 つだけを呼ぶ。
//! 渡す引数と、読み取る応答の項目・エラー識別子を、ここで固定する。
//! doc-link 側の実装（`docdb_client.py`・`docdb_sync.py`・`docdb_search.py`・`docdb_contract.py`）が
//! 前提にしている形で、doc-db を変えても、この形は変えない。

use super::spec::Env;
use super::*;

/// CMP-01: doc-link の呼び出しの順序と、応答の形が、変わらない。
/// - 同期: 本文を渡さず、`path` と `local_path`（絶対パス）だけの文書を渡す。応答の `job_id` で `get_sync_status` を呼ぶ。
///   `status`（running / done / failed）、`processed`・`skipped`・`failed`（整数）、`errors`（配列）、
///   契約の目印 `document_errors`（配列）を読む。
/// - 検索: `mode=all`・`top_n=20`・`literals` なしで、質問の文をそのまま渡す。`results` の各要素の
///   `path`（文字列）・`heading_path`（文字列）・`text`（文字列）・`score`（数値）を読む。
/// - 失敗: 質問の Embedding の失敗は、`error.data.code` が `EMBEDDING_FAILED`（doc-link は、この識別子で別の検索へ切り替える）。
///   存在しない KEY は `KEY_NOT_FOUND`。
#[tokio::test]
async fn doc_link_call_sequence_and_response_shapes_stay_compatible() {
    // 内容から決まる偽の Embedding を使う。検索の順位が、実際の Embedding と同じく、emb と lex の両方で決まる。
    let mut env = Env::with_fake_embedding().await;
    let workspace = Workspace::new();
    let first = workspace.0.join("a.md");
    let second = workspace.0.join("b.md");
    std::fs::write(
        &first,
        "# 名刺スキャン DLID-aaaaaaaaaaaa\n\n名刺をカメラで読み取って連絡先に登録する機能の仕様（FNC-007）。\n",
    )
    .unwrap();
    std::fs::write(
        &second,
        "# 設定の移行 DLID-bbbbbbbbbbbb\n\n設定値を新しい版へ移行する仕組み。\n",
    )
    .unwrap();

    // doc-link は、絶対パスを渡す。
    let first = std::fs::canonicalize(&first).unwrap();
    let second = std::fs::canonicalize(&second).unwrap();
    // 同期: 本文を渡さない。
    let documents = json!([
        {"path":"a.md","local_path":first.to_string_lossy()},
        {"path":"b.md","local_path":second.to_string_lossy()},
    ]);
    let started = env
        .mcp
        .tool(
            "sync_documents",
            json!({"key":"project-key","series":"main","documents":documents}),
        )
        .await;
    let job_id = started["job_id"]
        .as_str()
        .expect("job_id は文字列")
        .to_owned();
    let mut job = Value::Null;
    for _ in 0..200 {
        job = env
            .mcp
            .tool("get_sync_status", json!({"job_id":job_id}))
            .await;
        if job["status"] != "running" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(job["status"], "done", "{job}");
    for name in ["processed", "skipped", "failed"] {
        assert!(
            job[name].is_i64() || job[name].is_u64(),
            "{name} は整数: {job}"
        );
    }
    assert_eq!(job["processed"], 2, "{job}");
    assert_eq!(job["failed"], 0, "{job}");
    assert!(job["errors"].is_array(), "errors は配列（空でも）: {job}");
    assert!(
        job["document_errors"].is_array(),
        "document_errors は、契約の目印として、常にある: {job}"
    );

    // 検索: 質問の文をそのまま、mode=all・top_n=20・literals なしで渡す。
    let result = env
        .mcp
        .tool(
            "query",
            json!({"key":"project-key","series":"main","query":"名刺をスキャンする機能の仕様を知りたい","mode":"all","top_n":20}),
        )
        .await;
    let hits = result["results"].as_array().expect("results は配列");
    assert!(!hits.is_empty(), "{result}");
    for hit in hits {
        assert!(hit["path"].is_string(), "{hit}");
        assert!(hit["heading_path"].is_string(), "{hit}");
        assert!(hit["text"].is_string(), "{hit}");
        assert!(hit["score"].is_number(), "{hit}");
        assert!(
            ["a.md", "b.md"].contains(&hit["path"].as_str().unwrap()),
            "{hit}"
        );
    }
    assert_eq!(hits[0]["path"], "a.md", "質問に合う文書が先頭: {result}");
    // 見出しの末尾の [セクション ID] は、heading_path に残る（doc-link が対応づけに使う）。
    assert!(
        hits.iter().any(|hit| hit["heading_path"]
            .as_str()
            .unwrap()
            .ends_with("DLID-aaaaaaaaaaaa")),
        "{result}"
    );

    // 失敗: 質問の Embedding の失敗は EMBEDDING_FAILED（既定では縮退しない）。
    *env.fail_on.lock().unwrap() = Some("スキャンする機能".to_owned());
    let response = env
        .mcp
        .call(
            "query",
            json!({"key":"project-key","series":"main","query":"名刺をスキャンする機能の仕様を知りたい","mode":"all","top_n":20}),
        )
        .await;
    assert_eq!(
        response["error"]["data"]["code"], "EMBEDDING_FAILED",
        "{response}"
    );
    *env.fail_on.lock().unwrap() = None;

    // 失敗: 存在しない KEY は KEY_NOT_FOUND。
    let response = env
        .mcp
        .call(
            "query",
            json!({"key":"no-such-key","series":"main","query":"x","mode":"all","top_n":20}),
        )
        .await;
    assert_eq!(
        response["error"]["data"]["code"], "KEY_NOT_FOUND",
        "{response}"
    );
    env.finish().await;
}
