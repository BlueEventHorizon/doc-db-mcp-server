//! 文書の識別子 `file_id`（FID-01〜03）。
//!
//! 文書を識別する値の正式な名前は `file_id`。`path` は、既存の呼び出し側（doc-link など）のための別名で、
//! どちらの名前でも受け付け、保存する実体は 1 つ。出力は、同じ値を両方の名前で返す。

use super::spec::{Env, doc};
use super::*;

fn ids(result: &Value) -> Vec<(String, String)> {
    let mut found: Vec<_> = result["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|hit| {
            (
                hit["file_id"].as_str().unwrap().to_owned(),
                hit["path"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    found.sort();
    found
}

/// FID-01: `file_id` と `path` は、同じ識別子の 2 つの名前。どちらで登録しても同じ文書になり、
/// 片方で登録した内容を、もう片方の名前で登録し直すと、同じ record のままで（再計算なし）skip になる。
/// 両方を指定するときは同じ値でなければならず、違えばその文書だけが失敗する。どちらも無いのも失敗する。
#[tokio::test]
async fn file_id_and_path_are_two_names_for_the_same_document() {
    let mut env = Env::new().await;
    let by_file_id = env
        .upsert(
            "test",
            "main",
            json!([{"file_id":"DLID-aaaa","content":"# A\nbody of a"}]),
        )
        .await;
    assert_eq!(by_file_id["processed"], 1, "{by_file_id}");
    let calls = env.embed_calls.load(Ordering::SeqCst);

    let by_path = env
        .upsert(
            "test",
            "main",
            json!([{"path":"DLID-aaaa","content":"# A\nbody of a"}]),
        )
        .await;
    assert_eq!(by_path["skipped"], 1, "{by_path}");
    let both = env
        .upsert(
            "test",
            "main",
            json!([{"file_id":"DLID-aaaa","path":"DLID-aaaa","content":"# A\nbody of a"}]),
        )
        .await;
    assert_eq!(both["skipped"], 1, "{both}");
    assert_eq!(env.embed_calls.load(Ordering::SeqCst), calls);
    assert_eq!(env.count("SELECT COUNT(*) FROM records"), 1);

    let conflicting = env
        .upsert(
            "test",
            "main",
            json!([
                {"file_id":"x.md","path":"y.md","content":"# X\nbody of x"},
                {"content":"# N\nno identifier"},
                doc("ok.md", "valid document body"),
            ]),
        )
        .await;
    assert_eq!(conflicting["processed"], 1, "{conflicting}");
    assert_eq!(conflicting["failed"], 2, "{conflicting}");
    let messages: Vec<_> = conflicting["errors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|error| error["error"].as_str().unwrap().to_owned())
        .collect();
    assert!(
        messages.iter().any(|message| message.contains("別名")),
        "{conflicting}"
    );
    assert!(
        messages
            .iter()
            .any(|message| message.contains("file_id（または path）は必須")),
        "{conflicting}"
    );
    assert_eq!(
        env.count("SELECT COUNT(*) FROM records WHERE file_id IN ('x.md','y.md','')"),
        0
    );
    env.finish().await;
}

/// FID-01: `delete_documents` も、`file_ids` と `paths` のどちらの名前でも受け付ける（両方なら同じ値）。
#[tokio::test]
async fn delete_documents_accepts_file_ids_or_paths() {
    let mut env = Env::new().await;
    env.upsert(
        "test",
        "main",
        json!([
            doc("a.md", "a body"),
            doc("b.md", "b body"),
            doc("c.md", "c body")
        ]),
    )
    .await;
    let by_file_ids = env
        .mcp
        .tool(
            "delete_documents",
            json!({"key":"test","series":"main","file_ids":["a.md"]}),
        )
        .await;
    assert_eq!(by_file_ids["deleted"], 1, "{by_file_ids}");
    let by_paths = env
        .mcp
        .tool(
            "delete_documents",
            json!({"key":"test","series":"main","paths":["b.md"]}),
        )
        .await;
    assert_eq!(by_paths["deleted"], 1, "{by_paths}");
    let both = env
        .mcp
        .tool(
            "delete_documents",
            json!({"key":"test","series":"main","file_ids":["c.md"],"paths":["c.md"]}),
        )
        .await;
    assert_eq!(both["deleted"], 1, "{both}");

    env.upsert("test", "main", json!([doc("d.md", "d body")]))
        .await;
    for arguments in [
        json!({"key":"test","series":"main","file_ids":["d.md"],"paths":["other.md"]}),
        json!({"key":"test","series":"main"}),
    ] {
        let response = env.mcp.call("delete_documents", arguments).await;
        assert_eq!(response["error"]["code"], -32602, "{response}");
    }
    assert_eq!(env.grep(Some("main"), "d body").await, ["d.md"]);
    env.finish().await;
}

/// FID-02: 出力は、同じ値を `file_id` と `path` の両方で返す。検索結果・`upsert_documents` の失敗・
/// 同期ジョブの `document_errors`。`path` だけを読む既存の呼び出し側は、そのまま動く。
#[tokio::test]
async fn outputs_carry_the_same_value_under_both_names() {
    let mut env = Env::new().await;
    env.upsert(
        "test",
        "main",
        json!([{"file_id":"DLID-aaaa","content":"# A\nfindable body"}]),
    )
    .await;
    let result = env
        .mcp
        .tool(
            "query",
            json!({"key":"test","series":"main","query":"findable body","mode":"grep"}),
        )
        .await;
    assert_eq!(
        ids(&result),
        [("DLID-aaaa".to_owned(), "DLID-aaaa".to_owned())],
        "{result}"
    );

    *env.fail_on.lock().unwrap() = Some("MARKER".to_owned());
    let upsert = env
        .upsert(
            "test",
            "main",
            json!([{"file_id":"bad-upsert","content":"# B\nMARKER body"}]),
        )
        .await;
    let error = &upsert["errors"][0];
    assert_eq!(error["file_id"], "bad-upsert", "{upsert}");
    assert_eq!(error["path"], "bad-upsert", "{upsert}");

    let job = env
        .mcp
        .sync(json!([{"file_id":"bad-sync","content":"# C\nMARKER body"}]))
        .await;
    let error = &job["document_errors"][0];
    assert_eq!(error["file_id"], "bad-sync", "{job}");
    assert_eq!(error["path"], "bad-sync", "{job}");
    assert_eq!(error["code"], "EMBEDDING_FAILED", "{job}");
    env.finish().await;
}

/// FID-03: 旧版の DB（識別子の列が `path`）は、起動時に、列名が `file_id` に変わり、データはそのまま使える。
/// 続けて何度開いても、同じ（変更は一度だけ）。
#[test]
fn a_database_of_an_older_version_gets_the_file_id_column_once() {
    let workspace = Workspace::new();
    let db = workspace.0.join("legacy.sqlite");
    seed_legacy_sqlite(&db, "# 見出し\n旧版の本文");
    // 旧版の DB は、識別子の列が `path`。今のスキーマで作った DB の列名を戻して、旧版の DB にする。
    Connection::open(&db)
        .unwrap()
        .execute_batch(
            "ALTER TABLE records RENAME COLUMN file_id TO path;
             ALTER TABLE pending_deletions RENAME COLUMN file_id TO path;",
        )
        .unwrap();
    let columns = |table: &str| -> Vec<String> {
        let connection = Connection::open(&db).unwrap();
        let mut statement = connection
            .prepare(&format!("SELECT name FROM pragma_table_info('{table}')"))
            .unwrap();
        statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert!(columns("records").contains(&"path".to_owned()));

    for _ in 0..2 {
        drop(crate::store::Store::open(db.to_str().unwrap(), 3).unwrap());
        for table in ["records", "pending_deletions"] {
            let found = columns(table);
            assert!(found.contains(&"file_id".to_owned()), "{table}: {found:?}");
            assert!(!found.contains(&"path".to_owned()), "{table}: {found:?}");
        }
    }
    let connection = Connection::open(&db).unwrap();
    let count: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM records WHERE file_id!=''",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(count >= 1, "旧版の文書が残っている");
}
