//! 審査（.temp/inventory/adequacy_*.md）で「欠けている観点」とされた、要件の側面のテスト。
//!
//! 公開された入出力（MCP の応答・検索の結果）で確かめる。内部の SQL は、公開の観測点が無いときだけ使う。
//! 1 本 1 要件を原則とし、各テストの doc コメントに、検証する要件 ID を書く。
//! 検索の結果を見るテストは、内容から決まる偽の Embedding（`Env::with_fake_embedding`）を使う。

use super::spec::{Env, chunk, doc, paths_of, wait_job, wait_until};
use super::*;
use crate::{
    config::Fetcher as FetcherConfig,
    network::{self, Fetcher},
    search::{self, Mode},
};
use axum::{
    http::{StatusCode, header},
    response::IntoResponse,
    routing::get,
};
use std::sync::atomic::AtomicBool;

/// 待っている呼び出しが、時間内に終わること。
async fn done<T>(handle: JoinHandle<T>, what: &str) -> T {
    tokio::time::timeout(Duration::from_secs(10), handle)
        .await
        .unwrap_or_else(|_| panic!("{what} が終わらない"))
        .unwrap()
}

/// KEY `test` を検索（`all`）して、見つかった文書の path（重複なし・昇順）を返す。
async fn found(env: &mut Env, series: Option<&str>, query: &str) -> Vec<String> {
    let mut input = json!({"key":"test","query":query,"mode":"all","top_n":20});
    if let Some(series) = series {
        input["series"] = json!(series);
    }
    let result = env.mcp.tool("query", input).await;
    let mut paths = paths_of(&result);
    paths.sort();
    paths.dedup();
    paths
}

// ---- 削除（DEL-01 / DEL-02）と削除予約の回収（GC-02）: 他の series の文書を巻き込まない ----

/// DEL-01: ある series から文書を外しても、同じ record を参照するほかの series では、
/// その文書が、同じ内容のまま、検索できる。外した series では、検索できなくなる。
#[tokio::test]
async fn deleting_from_one_series_keeps_the_document_searchable_in_the_other_series() {
    let mut env = Env::with_fake_embedding().await;
    env.upsert("test", "main", json!([doc("a.md", "alpha shared text")]))
        .await;
    env.upsert("test", "feat", json!([doc("a.md", "alpha shared text")]))
        .await;
    assert_eq!(
        found(&mut env, Some("main"), "alpha shared text").await,
        ["a.md"]
    );

    let result = env
        .mcp
        .tool(
            "delete_documents",
            json!({"key":"test","series":"main","paths":["a.md"]}),
        )
        .await;
    assert_eq!(result["deleted"], 1, "{result}");

    assert!(
        found(&mut env, Some("main"), "alpha shared text")
            .await
            .is_empty(),
        "外した series では、検索できなくなる"
    );
    let feat = env
        .mcp
        .tool(
            "query",
            json!({"key":"test","series":"feat","query":"alpha shared text","mode":"all"}),
        )
        .await;
    assert_eq!(paths_of(&feat), ["a.md"], "{feat}");
    assert!(
        feat["results"][0]["text"]
            .as_str()
            .unwrap()
            .contains("alpha shared text"),
        "同じ内容のまま残る: {feat}"
    );
    assert_eq!(feat["results"][0]["series_keys"], json!(["feat"]), "{feat}");
    env.finish().await;
}

/// DEL-02: 指定した series には無く、ほかの series にだけある path は、存在しない path として、
/// 削除せずに警告へ含める。ほかの series の文書は、検索できるまま残る。
#[tokio::test]
async fn a_path_existing_only_in_another_series_is_skipped_and_stays_searchable() {
    let mut env = Env::with_fake_embedding().await;
    env.upsert("test", "main", json!([doc("a.md", "alpha main text")]))
        .await;
    env.upsert("test", "feat", json!([doc("b.md", "beta feature text")]))
        .await;

    let result = env
        .mcp
        .tool(
            "delete_documents",
            json!({"key":"test","series":"main","paths":["b.md"]}),
        )
        .await;
    assert_eq!(result["deleted"], 0, "{result}");
    assert!(
        result["warnings"][0].as_str().unwrap().contains("b.md"),
        "{result}"
    );
    assert_eq!(
        found(&mut env, Some("feat"), "beta feature text").await,
        ["b.md"]
    );
    assert_eq!(
        found(&mut env, Some("main"), "alpha main text").await,
        ["a.md"]
    );
    env.finish().await;
}

/// GC-02: 削除予約の回収は、ほかの series から参照されている record には触れない。
/// どの series からも参照されなくなった record だけを、物理削除する。
#[tokio::test]
async fn reservation_sweep_keeps_a_record_still_referenced_by_another_series() {
    let mut env = Env::with_fake_embedding().await;
    env.upsert(
        "test",
        "main",
        json!([
            doc("a.md", "alpha shared text"),
            doc("b.md", "beta main only")
        ]),
    )
    .await;
    env.upsert("test", "feat", json!([doc("a.md", "alpha shared text")]))
        .await;
    env.mcp
        .tool(
            "schedule_delete_series",
            json!({"key":"test","series":"main"}),
        )
        .await;
    env.expire_reservations();

    env.server.sweep(false).await;

    // main だけが参照していた b.md は、消える。feat も参照する a.md は、feat で検索できるまま残る。
    assert!(
        !found(&mut env, None, "beta main only")
            .await
            .contains(&"b.md".to_owned()),
        "main だけが参照していた b.md が残っている"
    );
    assert_eq!(
        found(&mut env, Some("feat"), "alpha shared text").await,
        ["a.md"]
    );
    assert!(
        found(&mut env, Some("main"), "alpha shared text")
            .await
            .is_empty()
    );
    env.finish().await;
}

// ---- 同時利用（NFR-01 / NFR-02）: 同じ KEY の読み書き ----

/// NFR-01 / NFR-02: **同じ KEY** の文書を書き換えている間に、複数のクライアントが query しても、
/// どの query も成功し、書き換え中の文書を、0 件（消えた状態）でも 2 件（新旧が同時にある状態）でもなく、
/// ちょうど 1 件（どれかの版）として返す。ほかの文書は、いつも 1 件ずつ返る。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_queries_on_the_same_key_see_one_version_of_a_rewritten_document() {
    let mut env = Env::with_fake_embedding().await;
    env.upsert(
        "test",
        "main",
        json!([
            doc("base.md", "stable marker-alpha"),
            doc("pair.md", "pair marker-alpha version0")
        ]),
    )
    .await;

    let stop = Arc::new(AtomicBool::new(false));
    let mut readers = Vec::new();
    for _ in 0..3 {
        let mut client = connect(env.mcp_url.clone()).await;
        let stop = stop.clone();
        readers.push(tokio::spawn(async move {
            let mut queries = 0usize;
            while !stop.load(Ordering::SeqCst) {
                let result = client
                    .tool(
                        "query",
                        json!({"key":"test","series":"main","query":"marker-alpha","mode":"all","top_n":20}),
                    )
                    .await;
                let paths = paths_of(&result);
                let count = |name: &str| paths.iter().filter(|path| *path == name).count();
                assert_eq!(count("pair.md"), 1, "書き換え中の文書が 1 件ではない: {result}");
                assert_eq!(count("base.md"), 1, "{result}");
                queries += 1;
            }
            queries
        }));
    }

    let mut writer = connect(env.mcp_url.clone()).await;
    for version in 1..=15 {
        let result = writer
            .tool(
                "upsert_documents",
                json!({"key":"test","series":"main","documents":[
                    doc("pair.md", &format!("pair marker-alpha version{version}"))]}),
            )
            .await;
        assert_eq!(result["processed"], 1, "{result}");
    }
    stop.store(true, Ordering::SeqCst);
    let mut queries = 0;
    for reader in readers {
        queries += done(reader, "読み取り側").await;
    }
    assert!(
        queries >= 10,
        "書き込みと重なって、query が実行された: {queries}"
    );

    let last = env
        .mcp
        .tool(
            "query",
            json!({"key":"test","series":"main","query":"pair marker-alpha version15","mode":"all"}),
        )
        .await;
    let pair = last["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|hit| hit["path"] == "pair.md")
        .expect("pair.md がある");
    assert!(
        pair["text"].as_str().unwrap().contains("version15"),
        "{last}"
    );
    env.finish().await;
}

// ---- ゴミ箱（TRS-03 / TRS-05） ----

/// TRS-05: ゴミ箱から復活した KEY は、投入の前と、同じ文書・同じ検索結果（内容・順位・点）を返す。
#[tokio::test]
async fn a_restored_key_returns_the_same_search_results_as_before_trashing() {
    let mut env = Env::with_fake_embedding().await;
    env.upsert(
        "test",
        "main",
        json!([
            doc("a.md", "alpha body text"),
            json!({"path":"b.md","content":"# B\n## S\nalpha beta section"})
        ]),
    )
    .await;
    env.upsert("test", "feat", json!([doc("c.md", "alpha gamma text")]))
        .await;
    let query = json!({"key":"test","query":"alpha","mode":"all","top_n":20});
    let before = env.mcp.tool("query", query.clone()).await;
    let listed_before = env.mcp.tool("list_indexes", json!({})).await;
    assert!(before["results"].as_array().unwrap().len() >= 3, "{before}");

    env.mcp.tool("trash_index", json!({"key":"test"})).await;
    env.mcp.tool("restore_index", json!({"key":"test"})).await;

    let after = env.mcp.tool("query", query).await;
    assert_eq!(before["results"], after["results"]);
    let listed_after = env.mcp.tool("list_indexes", json!({})).await;
    for field in ["key", "doc_count", "chunk_count", "series"] {
        assert_eq!(
            listed_before["indexes"][0][field], listed_after["indexes"][0][field],
            "{field}"
        );
    }
    env.finish().await;
}

/// TRS-03 / ERR-01: ゴミ箱の KEY への操作は、どれも、識別子 `KEY_TRASHED` のエラーで拒否され、
/// メッセージは、復活の操作（`restore_index`）を案内する。
#[tokio::test]
async fn every_tool_on_a_trashed_key_fails_with_key_trashed_and_names_restore_index() {
    let mut env = Env::new().await;
    env.upsert("test", "main", json!([doc("a.md", "a body")]))
        .await;
    env.mcp.tool("trash_index", json!({"key":"test"})).await;

    let docs = json!([doc("x.md", "x body")]);
    let calls = [
        (
            "upsert_documents",
            json!({"key":"test","series":"main","documents":docs}),
        ),
        (
            "delete_documents",
            json!({"key":"test","series":"main","paths":["a.md"]}),
        ),
        ("delete_series", json!({"key":"test","series":"main"})),
        (
            "schedule_delete_series",
            json!({"key":"test","series":"main"}),
        ),
        (
            "sync_documents",
            json!({"key":"test","series":"main","documents":docs}),
        ),
        ("query", json!({"key":"test","query":"a"})),
    ];
    for (name, args) in calls {
        let response = env.mcp.call(name, args).await;
        assert_eq!(
            response["error"]["data"]["code"], "KEY_TRASHED",
            "{name}: {response}"
        );
        assert_eq!(response["error"]["data"]["key"], "test", "{name}");
        assert!(
            response["error"]["message"]
                .as_str()
                .unwrap()
                .contains("restore_index"),
            "{name}: 復活の操作を案内していない: {response}"
        );
    }
    env.finish().await;
}

// ---- 同期ジョブの状態（SYN-06） ----

/// SYN-06: 完了した同期ジョブの状態は、新しい方から 100 件まで保持する。それより古くなった job_id は、
/// 保持期限切れとして、エラーになる（新しい 100 件は、取得できる）。
#[tokio::test]
async fn sync_status_is_forgotten_beyond_the_retention_of_one_hundred_jobs() {
    let mut env = Env::new().await;
    let mut job_ids = Vec::new();
    for index in 0..101 {
        let job = env
            .mcp
            .tool(
                "sync_documents",
                json!({"key":"test","series":format!("s{index}"),"documents":[]}),
            )
            .await;
        let job_id = job["job_id"].as_str().unwrap().to_owned();
        assert_eq!(wait_job(&mut env.mcp, &job_id).await["status"], "done");
        job_ids.push(job_id);
    }

    let oldest = env
        .mcp
        .call("get_sync_status", json!({"job_id":job_ids[0]}))
        .await;
    assert_eq!(oldest["error"]["code"], -32602, "{oldest}");
    assert!(
        oldest["error"]["message"]
            .as_str()
            .unwrap()
            .contains("job_id"),
        "{oldest}"
    );
    for kept in [&job_ids[1], &job_ids[100]] {
        let status = env
            .mcp
            .tool("get_sync_status", json!({"job_id":kept}))
            .await;
        assert_eq!(status["status"], "done", "{status}");
    }
    env.finish().await;
}

// ---- 正規化（DOC-03）: 再 Embedding の抑止が、表記の違いで崩れない ----

/// DOC-03 / DIF-02: 先頭の BOM・CRLF・CR・混在した改行コードの違いは、正規化されて、同一内容と判断され、
/// 再 Embedding されずにスキップされる。
#[tokio::test]
async fn bom_and_line_ending_differences_do_not_cause_re_embedding() {
    let mut env = Env::new().await;
    let upsert = |content: &str| json!([{"path":"a.md","content":content}]);
    let first = env
        .upsert("test", "main", upsert("# T\nline1\nline2\n"))
        .await;
    assert_eq!(first["processed"], 1, "{first}");
    let calls = env.embed_calls.load(Ordering::SeqCst);

    for (what, variant) in [
        ("先頭の BOM", "\u{feff}# T\nline1\nline2\n"),
        ("CRLF", "# T\r\nline1\r\nline2\r\n"),
        ("CR", "# T\rline1\rline2\r"),
        ("混在", "# T\r\nline1\rline2\n"),
        ("BOM と CRLF", "\u{feff}# T\r\nline1\r\nline2\r\n"),
    ] {
        let result = env.upsert("test", "main", upsert(variant)).await;
        assert_eq!(result["skipped"], 1, "{what}: {result}");
        assert_eq!(result["processed"], 0, "{what}: {result}");
    }
    assert_eq!(
        env.embed_calls.load(Ordering::SeqCst),
        calls,
        "同一内容の再登録で、Embedding を呼んだ"
    );
    env.finish().await;
}

/// DOC-03: 除去するのは、**先頭の** BOM だけ。本文の途中にある BOM は、内容の一部として残るので、
/// 別の内容と判断され、再登録（Embedding）される。
#[tokio::test]
async fn a_bom_in_the_middle_is_content_and_makes_the_document_different() {
    let mut env = Env::new().await;
    env.upsert(
        "test",
        "main",
        json!([{"path":"a.md","content":"# T\nline1line2\n"}]),
    )
    .await;
    let calls = env.embed_calls.load(Ordering::SeqCst);

    let result = env
        .upsert(
            "test",
            "main",
            json!([{"path":"a.md","content":"# T\nline1\u{feff}line2\n"}]),
        )
        .await;
    assert_eq!(result["processed"], 1, "途中の BOM は内容の違い: {result}");
    assert_eq!(result["skipped"], 0, "{result}");
    assert_eq!(env.embed_calls.load(Ordering::SeqCst), calls + 1);
    env.finish().await;
}

// ---- 入力の検証（FNC-001 / FNC-002 / FNC-003） ----

/// FNC-001 / FNC-002 / FNC-003 / SYN-06: 型の違う引数は、`invalid_params`（-32602）で拒否され、データを変えない。
#[tokio::test]
async fn arguments_of_the_wrong_type_are_rejected_without_changing_data() {
    let mut env = Env::new().await;
    env.upsert("test", "main", json!([doc("a.md", "a body")]))
        .await;
    let totals = env.totals();
    let keys = env.count("SELECT COUNT(*) FROM keys");

    let cases = [
        (
            "query",
            json!({"key":"test","query":"a","top_n":"ten"}),
            "top_n が文字列",
        ),
        (
            "query",
            json!({"key":"test","query":"a","literals":"abc"}),
            "literals が文字列",
        ),
        (
            "query",
            json!({"key":"test","query":"a","lexical_fallback":"yes"}),
            "lexical_fallback が文字列",
        ),
        ("query", json!({"key":7,"query":"a"}), "key が数値"),
        ("query", json!({"key":"test","query":["a"]}), "query が配列"),
        (
            "upsert_documents",
            json!({"key":"test","series":"main","documents":"x.md"}),
            "documents が文字列",
        ),
        (
            "upsert_documents",
            json!({"key":"test","series":"main","documents":[123]}),
            "documents の要素が数値",
        ),
        (
            "sync_documents",
            json!({"key":"test","series":"main","documents":{"path":"x.md"}}),
            "documents がオブジェクト",
        ),
        (
            "delete_documents",
            json!({"key":"test","series":"main","paths":"a.md"}),
            "paths が文字列",
        ),
        ("get_sync_status", json!({"job_id":5}), "job_id が数値"),
    ];
    for (name, args, what) in cases {
        let response = env.mcp.call(name, args).await;
        assert_eq!(response["error"]["code"], -32602, "{what}: {response}");
    }
    assert_eq!(env.totals(), totals, "拒否された入力は、データを変えない");
    assert_eq!(env.count("SELECT COUNT(*) FROM keys"), keys);
    env.finish().await;
}

/// FNC-001 / UPS-OUT-02: path が空の文書と、`content` / `url` / `local_path` を 2 つ以上指定した文書は、
/// その文書だけが失敗として報告され、ほかの文書は登録される。
#[tokio::test]
async fn a_document_with_an_empty_path_or_two_sources_fails_only_that_document() {
    let mut env = Env::with_fake_embedding().await;
    let result = env
        .upsert(
            "test",
            "main",
            json!([
                {"path":"","content":"# T\nempty path body"},
                {"path":"two.md","content":"# T\ntwo sources body","local_path":"/nonexistent/two.md"},
                doc("ok.md", "valid document body")
            ]),
        )
        .await;
    assert_eq!(result["processed"], 1, "{result}");
    assert_eq!(result["failed"], 2, "{result}");
    let errors = result["errors"].as_array().unwrap();
    assert_eq!(errors.len(), 2, "{result}");
    let message = |path: &str| {
        errors
            .iter()
            .find(|error| error["path"] == path)
            .unwrap_or_else(|| panic!("{path} の失敗がない: {result}"))["error"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    assert!(
        message("").contains("file_id（または path）は必須"),
        "{result}"
    );
    assert!(message("two.md").contains("いずれか 1 つ"), "{result}");
    assert_eq!(
        found(&mut env, None, "valid document body").await,
        ["ok.md"]
    );
    assert!(
        found(&mut env, None, "two sources body")
            .await
            .iter()
            .all(|path| path == "ok.md"),
        "失敗した文書は登録されない"
    );
    env.finish().await;
}

// ---- 同時実行の排他（SYN-08）と上限（SYN-09）、切断（GC-05） ----

/// 本文に SLOW を含む文書の同期を始め、Embedding の待ちで止まった（KEY のロックを保持している）状態にして、
/// job_id を返す。準備で Embedding を呼んでいても、止まった呼び出しを数えられる。
async fn stall_sync(env: &mut Env, key: &str) -> String {
    let before = env.embed_calls.load(Ordering::SeqCst);
    let job = env
        .mcp
        .tool(
            "sync_documents",
            json!({"key":key,"series":"branch","documents":[doc("slow.md","SLOW body")]}),
        )
        .await;
    let calls = env.embed_calls.clone();
    wait_until("同期が Embedding の待ちに入る", move || {
        calls.load(Ordering::SeqCst) == before + 1
    })
    .await;
    job["job_id"].as_str().unwrap().to_owned()
}

/// 止まっている同期と、それに待たされている呼び出し。
struct Waiting {
    env: Env,
    job_id: String,
    call: JoinHandle<Value>,
}

/// KEY `test`（series `main` に a.md「a body」がある）の同期を止めた状態で、同じ KEY への `tool` を呼び、
/// 拒否も完了もされず、待たされていること、別の KEY は待たされないことを確かめる。
async fn start_waiting_call(tool: &'static str, args: Value) -> Waiting {
    let mut env = Env::new().await;
    env.upsert("test", "main", json!([doc("a.md", "a body")]))
        .await;
    let job_id = stall_sync(&mut env, "test").await;
    let mut second = connect(env.mcp_url.clone()).await;
    let call = tokio::spawn(async move { second.call(tool, args).await });
    sleep(Duration::from_millis(300)).await;
    assert!(
        !call.is_finished(),
        "{tool} が、同じ KEY の同期を待たずに終わった（または拒否された）"
    );
    let other = tokio::time::timeout(
        Duration::from_secs(5),
        env.upsert("other", "main", json!([doc("c.md", "c body")])),
    )
    .await
    .expect("別の KEY の書き込みが待たされた");
    assert_eq!(other["processed"], 1, "{other}");
    Waiting { env, job_id, call }
}

/// 同期を終わらせ、待たされていた呼び出しが、拒否されずに成功することを確かめる。
async fn finish_waiting_call(waiting: Waiting) -> (Env, Value) {
    let Waiting {
        mut env,
        job_id,
        call,
    } = waiting;
    env.gate.add_permits(1);
    let response = done(call, "待たされていた呼び出し").await;
    assert!(response.get("error").is_none(), "拒否された: {response}");
    let status = wait_job(&mut env.mcp, &job_id).await;
    assert_eq!(status["status"], "done", "{status}");
    (env, response["result"]["structuredContent"].clone())
}

/// SYN-08: 同期の実行中、同じ KEY への `delete_documents` は、拒否されず、同期の完了まで待たされる。
#[tokio::test]
async fn delete_documents_waits_for_a_running_sync_on_the_same_key() {
    let mut waiting = start_waiting_call(
        "delete_documents",
        json!({"key":"test","series":"main","paths":["a.md"]}),
    )
    .await;
    assert_eq!(
        waiting.env.grep(Some("main"), "a body").await,
        ["a.md"],
        "待たされている間は、まだ削除されていない"
    );
    let (mut env, result) = finish_waiting_call(waiting).await;
    assert_eq!(result["deleted"], 1, "{result}");
    assert!(env.grep(Some("main"), "a body").await.is_empty());
    env.finish().await;
}

/// SYN-08: 同期の実行中、同じ KEY への `delete_series` は、拒否されず、同期の完了まで待たされる。
#[tokio::test]
async fn delete_series_waits_for_a_running_sync_on_the_same_key() {
    let mut waiting =
        start_waiting_call("delete_series", json!({"key":"test","series":"main"})).await;
    assert_eq!(
        waiting.env.grep(Some("main"), "a body").await,
        ["a.md"],
        "待たされている間は、まだ削除されていない"
    );
    let (mut env, result) = finish_waiting_call(waiting).await;
    assert_eq!(result["removed_records"], 1, "{result}");
    assert!(env.grep(Some("main"), "a body").await.is_empty());
    env.finish().await;
}

/// SYN-08: 同期の実行中、同じ KEY への `schedule_delete_series` は、拒否されず、同期の完了まで待たされる
/// （待たされている間は、削除予約が記録されていない）。
#[tokio::test]
async fn schedule_delete_series_waits_for_a_running_sync_on_the_same_key() {
    let waiting = start_waiting_call(
        "schedule_delete_series",
        json!({"key":"test","series":"main"}),
    )
    .await;
    assert_eq!(
        waiting
            .env
            .count("SELECT COUNT(*) FROM pending_deletions WHERE key='test'"),
        0,
        "待たされている間は、予約されていない"
    );
    let (env, _) = finish_waiting_call(waiting).await;
    assert_eq!(
        env.count("SELECT COUNT(*) FROM pending_deletions WHERE key='test'"),
        1
    );
    env.finish().await;
}

/// SYN-08: 同期の実行中、同じ KEY への `trash_index` は、拒否されず、同期の完了まで待たされる
/// （待たされている間は、KEY が一覧に残っている）。
#[tokio::test]
async fn trash_index_waits_for_a_running_sync_on_the_same_key() {
    let mut waiting = start_waiting_call("trash_index", json!({"key":"test"})).await;
    let listed = waiting.env.mcp.tool("list_indexes", json!({})).await;
    assert!(
        listed["indexes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|index| index["key"] == "test"),
        "待たされている間は、ゴミ箱に入っていない: {listed}"
    );
    let (mut env, _) = finish_waiting_call(waiting).await;
    let listed = env.mcp.tool("list_indexes", json!({})).await;
    assert!(
        listed["indexes"]
            .as_array()
            .unwrap()
            .iter()
            .all(|index| index["key"] != "test"),
        "ゴミ箱に入った: {listed}"
    );
    env.finish().await;
}

/// SYN-08: 同じ KEY の別の `sync_documents`（別の series を含む）は、受け付けられるが、
/// 先の同期が終わるまで進まず（処理を始めず）、終わった後に完了する。
#[tokio::test]
async fn a_second_sync_on_the_same_key_waits_until_the_first_one_finishes() {
    let mut env = Env::new().await;
    let first = stall_sync(&mut env, "test").await;
    let calls = env.embed_calls.load(Ordering::SeqCst);

    let second = env
        .mcp
        .tool(
            "sync_documents",
            json!({"key":"test","series":"main","documents":[doc("b.md","b body")]}),
        )
        .await;
    let second = second["job_id"].as_str().unwrap().to_owned();
    sleep(Duration::from_millis(300)).await;
    let status = env
        .mcp
        .tool("get_sync_status", json!({"job_id":second}))
        .await;
    assert_eq!(status["status"], "running", "{status}");
    assert_eq!(
        env.embed_calls.load(Ordering::SeqCst),
        calls,
        "待たされている同期が、処理を始めた"
    );

    env.gate.add_permits(1);
    assert_eq!(wait_job(&mut env.mcp, &first).await["status"], "done");
    let status = wait_job(&mut env.mcp, &second).await;
    assert_eq!(status["status"], "done", "{status}");
    assert_eq!(env.grep(Some("main"), "b body").await, ["b.md"]);
    env.finish().await;
}

/// SYN-09: SYN-08 の排他で**待たされているジョブも**、同時に受け付ける 8 件の数に入る。
/// 9 件目は、ブロックせず、上限超過を示すエラー（-32602）で拒否される。ジョブが終われば、また受け付ける。
#[tokio::test]
async fn jobs_waiting_on_the_key_lock_count_toward_the_limit_of_eight() {
    let mut env = Env::new().await;
    let mut jobs = vec![stall_sync(&mut env, "test").await];
    for index in 0..7 {
        let job = env
            .mcp
            .tool(
                "sync_documents",
                json!({"key":"test","series":format!("w{index}"),"documents":[doc("w.md","w body")]}),
            )
            .await;
        jobs.push(job["job_id"].as_str().unwrap().to_owned());
    }
    sleep(Duration::from_millis(200)).await;
    assert_eq!(
        env.embed_calls.load(Ordering::SeqCst),
        1,
        "KEY のロックを待つ 7 件は、処理を始めていない"
    );
    for job in &jobs {
        let status = env.mcp.tool("get_sync_status", json!({"job_id":job})).await;
        assert_eq!(status["status"], "running", "{status}");
    }

    let rejected = tokio::time::timeout(
        Duration::from_secs(3),
        env.mcp.call(
            "sync_documents",
            json!({"key":"test","series":"w9","documents":[doc("x.md","x body")]}),
        ),
    )
    .await
    .expect("9 件目が、ブロックされた（拒否されなかった）");
    assert_eq!(rejected["error"]["code"], -32602, "{rejected}");
    assert!(
        rejected["error"]["message"]
            .as_str()
            .unwrap()
            .contains("上限"),
        "{rejected}"
    );

    env.gate.add_permits(1);
    for job in &jobs {
        let status = wait_job(&mut env.mcp, job).await;
        assert_eq!(status["status"], "done", "{status}");
    }
    let again = env
        .mcp
        .tool(
            "sync_documents",
            json!({"key":"test","series":"w9","documents":[doc("x.md","x body")]}),
        )
        .await;
    let again = again["job_id"].as_str().unwrap().to_owned();
    assert_eq!(wait_job(&mut env.mcp, &again).await["status"], "done");
    env.finish().await;
}

/// GC-05: `sync_documents` の応答（job_id）を受け取った後に、クライアントが切断しても、ジョブは継続し、
/// 完了して、文書が登録される。
#[tokio::test]
async fn a_sync_job_continues_after_the_client_disconnects() {
    let mut env = Env::new().await;
    let mut client = connect(env.mcp_url.clone()).await;
    let job = client
        .tool(
            "sync_documents",
            json!({"key":"test","series":"branch","documents":[doc("slow.md","SLOW body")]}),
        )
        .await;
    let job_id = job["job_id"].as_str().unwrap().to_owned();
    let calls = env.embed_calls.clone();
    wait_until("同期が Embedding の待ちに入る", move || {
        calls.load(Ordering::SeqCst) == 1
    })
    .await;
    drop(client);

    sleep(Duration::from_millis(300)).await;
    let status = env
        .mcp
        .tool("get_sync_status", json!({"job_id":job_id}))
        .await;
    assert_eq!(
        status["status"], "running",
        "切断で、ジョブが止まった: {status}"
    );

    env.gate.add_permits(1);
    let status = wait_job(&mut env.mcp, &job_id).await;
    assert_eq!(status["status"], "done", "{status}");
    assert_eq!(status["processed"], 1, "{status}");
    assert_eq!(env.grep(Some("branch"), "SLOW body").await, ["slow.md"]);
    env.finish().await;
}

// ---- エラーの識別子（ERR-01） ----

/// ERR-01: サーバー内部の失敗は、識別子 `INTERNAL_ERROR` で報告される（JSON-RPC の code は -32603 のまま）。
/// 保存先（SQLite）が壊れている場合に、query が、この識別子のエラーを返す。
#[tokio::test]
async fn an_internal_failure_is_reported_with_the_internal_error_identifier() {
    let mut env = Env::new().await;
    env.upsert("test", "main", json!([doc("a.md", "a body")]))
        .await;
    env.exec("DROP TABLE embeddings");

    let response = env
        .mcp
        .call("query", json!({"key":"test","query":"a body","mode":"all"}))
        .await;
    assert_eq!(
        response["error"]["data"]["code"], "INTERNAL_ERROR",
        "{response}"
    );
    assert_eq!(response["error"]["code"], -32603, "{response}");
    env.finish().await;
}

// ---- URL 取得の安全性（DOC-02） ----

/// DOC-02: url 取得のリダイレクト先が、`http` / `https` 以外（`file:` / `ftp:`）なら、プライベートな接続先を
/// 許可していても辿らない（リダイレクト経由で、ローカルのファイルなどを読ませない）。
/// 通常の文書は、同じ取得手段で取れる（対照）。
/// （この拒否は、HTTP クライアント自身も行う。リダイレクト方針が検査を行っていることは、次の、認証情報つきの
/// リダイレクトのテストで確かめる。）
#[tokio::test]
async fn redirecting_to_a_non_http_scheme_is_refused() {
    let app = Router::new()
        .route(
            "/ok",
            get(|| async {
                (
                    StatusCode::OK,
                    [(header::CONTENT_TYPE, "text/plain")],
                    "# ok",
                )
            }),
        )
        .route(
            "/to-file",
            get(|| async {
                (StatusCode::FOUND, [(header::LOCATION, "file:///etc/hosts")]).into_response()
            }),
        )
        .route(
            "/to-ftp",
            get(|| async {
                (
                    StatusCode::FOUND,
                    [(header::LOCATION, "ftp://example.com/doc.md")],
                )
                    .into_response()
            }),
        );
    let (url, task) = bind(app).await;
    let fetcher = Fetcher::new(&FetcherConfig {
        enabled: true,
        timeout_seconds: 5,
        allow_private: true,
    })
    .unwrap();

    assert_eq!(
        fetcher
            .fetch(url.join("ok").unwrap().as_str())
            .await
            .unwrap(),
        "# ok"
    );
    for path in ["to-file", "to-ftp"] {
        let outcome = fetcher.fetch(url.join(path).unwrap().as_str()).await;
        assert!(
            outcome.is_err(),
            "{path}: 非 HTTP(S) へのリダイレクトを辿った"
        );
    }
    task.abort();
}

/// DOC-02: リダイレクト先の URL に、認証情報（`user:password@`）が含まれていれば、辿らない。
/// 接続先の検査は、最初の URL だけでなく、リダイレクトの各回でも行う（HTTP クライアントは、認証情報つきの
/// リダイレクト先も、そのまま辿るので、方針が検査を行っていなければ、この文書が取得できてしまう）。
#[tokio::test]
async fn redirecting_to_a_url_with_credentials_is_refused() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let app = Router::new()
        .route(
            "/ok",
            get(|| async {
                (
                    StatusCode::OK,
                    [(header::CONTENT_TYPE, "text/plain")],
                    "# ok",
                )
            }),
        )
        .route(
            "/with-credentials",
            get(move || async move {
                (
                    StatusCode::FOUND,
                    [(
                        header::LOCATION,
                        format!("http://user:secret@127.0.0.1:{port}/ok"),
                    )],
                )
                    .into_response()
            }),
        )
        .route(
            "/plain",
            get(move || async move {
                (
                    StatusCode::FOUND,
                    [(header::LOCATION, format!("http://127.0.0.1:{port}/ok"))],
                )
                    .into_response()
            }),
        );
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let fetcher = Fetcher::new(&FetcherConfig {
        enabled: true,
        timeout_seconds: 5,
        allow_private: true,
    })
    .unwrap();
    let base = format!("http://127.0.0.1:{port}/");

    // 対照: 認証情報の無いリダイレクトは辿る。
    assert_eq!(
        fetcher.fetch(&format!("{base}plain")).await.unwrap(),
        "# ok"
    );
    // 認証情報つきのリダイレクト先は、辿らない。
    let outcome = fetcher.fetch(&format!("{base}with-credentials")).await;
    assert!(
        outcome.is_err(),
        "認証情報つきのリダイレクト先を辿った: {outcome:?}"
    );
    task.abort();
}

/// DOC-02: 接続先の検査（リダイレクトの各回でも同じ検査を行う）。
/// 既定では、プライベート・ループバック・リンクローカル・予約済みの IP を拒否し、公開 IP は受け入れる。
/// 認証情報つきの URL と、HTTP(S) 以外のスキームは、プライベートを許可していても拒否する。
#[test]
fn target_validation_refuses_private_addresses_and_non_http_schemes() {
    let check = |url: &str, allow_private: bool| {
        network::validate_target(&Url::parse(url).unwrap(), allow_private)
    };
    for private in [
        "http://10.0.0.1/doc.md",
        "http://172.16.0.1/doc.md",
        "http://172.31.255.255/doc.md",
        "http://192.168.1.1/doc.md",
        "http://127.0.0.1/doc.md",
        "http://0.0.0.0/doc.md",
        "http://169.254.169.254/latest/meta-data/",
        "http://100.64.0.1/doc.md",
        "http://224.0.0.1/doc.md",
        "http://[::1]/doc.md",
        "http://[fe80::1]/doc.md",
        "http://[fc00::1]/doc.md",
        "http://[::ffff:10.0.0.1]/doc.md",
    ] {
        assert!(check(private, false).is_err(), "{private} を拒否しない");
        assert!(
            check(private, true).is_ok(),
            "{private}: 許可の設定でも受け付けない"
        );
    }
    for public in [
        "http://93.184.216.34/doc.md",
        "https://8.8.8.8/doc.md",
        "https://[2001:4860:4860::8888]/doc.md",
        "https://example.com/doc.md",
    ] {
        assert!(check(public, false).is_ok(), "{public} を拒否した");
    }
    for never in [
        "file:///etc/passwd",
        "ftp://example.com/doc.md",
        "gopher://example.com/",
        "http://user:secret@93.184.216.34/doc.md",
    ] {
        assert!(check(never, false).is_err(), "{never} を受け付けた");
        assert!(
            check(never, true).is_err(),
            "{never}: 許可の設定でも拒否すべき"
        );
    }
}

// ---- 停止の後の整合（NFR-05） ----

/// NFR-05: 書き込みの途中でサーバーを停止しても、再起動したサーバーには、半端な文書（チャンクの無い record、
/// Embedding の無いチャンク）が残らない。DB は壊れておらず、登録済みの文書は検索でき、同じ同期をやり直せる。
#[tokio::test]
async fn stopping_during_a_write_leaves_only_complete_documents() {
    let mut first = Env::new().await;
    first
        .upsert("test", "main", json!([doc("base.md", "base body")]))
        .await;
    // base.md と ok.md と slow.md を同期する。slow.md の Embedding で止めて、そのまま停止する。
    let before = first.embed_calls.load(Ordering::SeqCst);
    let job = first
        .mcp
        .tool(
            "sync_documents",
            json!({"key":"test","series":"main","documents":[
                doc("base.md","base body"), doc("ok.md","ok body"), doc("slow.md","SLOW body")]}),
        )
        .await;
    let job_id = job["job_id"].as_str().unwrap().to_owned();
    let calls = first.embed_calls.clone();
    wait_until("同期が Embedding の待ちに入る", move || {
        calls.load(Ordering::SeqCst) > before
    })
    .await;
    first.server.begin_shutdown();
    first.server.stop_jobs().await;
    let status = first
        .mcp
        .tool("get_sync_status", json!({"job_id":job_id}))
        .await;
    assert_eq!(status["status"], "failed", "{status}");

    // 同じ DB で、サーバーを作り直す（DB のパスは、最初のサーバーのもの）。
    let db = first.db.to_string_lossy().into_owned();
    let mut second = Env::with(move |cfg| cfg.server.db_path = db).await;
    assert_eq!(
        first.count("SELECT COUNT(*) FROM records r WHERE NOT EXISTS (SELECT 1 FROM chunks c WHERE c.record_id=r.id)"),
        0,
        "チャンクの無い record が残っている"
    );
    assert_eq!(
        first.count("SELECT COUNT(*) FROM chunks c LEFT JOIN embeddings e ON e.chunk_id=c.id WHERE e.chunk_id IS NULL"),
        0,
        "Embedding の無いチャンクが残っている"
    );
    let integrity: String = Connection::open(&first.db)
        .unwrap()
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .unwrap();
    assert_eq!(integrity, "ok");
    assert!(
        second.grep(None, "SLOW body").await.is_empty(),
        "止まった文書は、登録されていない"
    );
    assert_eq!(second.grep(None, "base body").await, ["base.md"]);

    // 同じ同期をやり直すと、すべての文書が登録される。
    let result = second
        .mcp
        .sync(json!([
            doc("base.md", "base body"),
            doc("ok.md", "ok body"),
            doc("slow.md", "slow body")
        ]))
        .await;
    assert_eq!(result["failed"], 0, "{result}");
    let mut documents = second.grep(None, "body").await;
    documents.sort();
    assert_eq!(documents, ["base.md", "ok.md", "slow.md"]);
    second.finish().await;
    first.finish().await;
}

// ---- Embedding の上流の失敗と縮退（QRY-DEG-01 / ERR-01） ----

/// Embedding の上流が、どう失敗するか。
#[derive(Clone, Copy)]
enum Upstream {
    /// 200 で、JSON ではない本文を返す。
    InvalidJson,
    /// 200 で、設定の次元数と違う長さのベクトルを返す。
    WrongDimension,
    /// 応答が、設定の時間（1 秒）内に返らない。
    Timeout,
}

/// 上流が `kind` の形で失敗する mock に対して、`mode=all` の検索（`search::run`）を行う。
async fn search_against_failing_upstream(
    kind: Upstream,
    lexical_fallback: bool,
) -> anyhow::Result<Value> {
    let mut cfg =
        Config::parse(include_bytes!("../../doc-db.yaml.example"), Path::new("/")).unwrap();
    cfg.embedding.dim = 3;
    cfg.embedding.timeout_seconds = 1;
    let mock = Router::new().route(
        "/embeddings",
        post(move || async move {
            match kind {
                Upstream::InvalidJson => (StatusCode::OK, "<html>not json</html>".to_owned()),
                Upstream::WrongDimension => (
                    StatusCode::OK,
                    json!({"data":[{"index":0,"embedding":[1,0,0,0,0]}]}).to_string(),
                ),
                Upstream::Timeout => {
                    sleep(Duration::from_secs(3)).await;
                    (
                        StatusCode::OK,
                        json!({"data":[{"index":0,"embedding":[1,0,0]}]}).to_string(),
                    )
                }
            }
        }),
    );
    let (url, task) = bind(mock).await;
    let api = Inference::mock(&cfg, url).unwrap();
    let chunks = vec![
        chunk("a.md", "needle の説明", [1.0, 0.0, 0.0]),
        chunk("b.md", "別の内容", [0.0, 1.0, 0.0]),
    ];
    let request = search::Query {
        text: "needle".to_owned(),
        mode: Mode::All,
        top: 10,
        literals: Vec::new(),
        lexical_fallback,
    };
    let result = search::run(chunks, request, &cfg.bm25, &api).await;
    task.abort();
    result.map(|result| serde_json::to_value(&result).unwrap())
}

/// `lexical_fallback` を指定すれば、語彙一致の結果と警告で縮退し、指定しなければ `EMBEDDING_FAILED` になる。
async fn assert_degrades_only_on_request(kind: Upstream, what: &str) {
    let (with_fallback, without) = tokio::join!(
        search_against_failing_upstream(kind, true),
        search_against_failing_upstream(kind, false)
    );
    let degraded =
        with_fallback.unwrap_or_else(|error| panic!("{what}: 縮退しなかった: {error:#}"));
    assert_eq!(paths_of(&degraded), ["a.md"], "{what}: {degraded}");
    assert!(
        degraded["warnings"][0]
            .as_str()
            .unwrap()
            .starts_with("embedding failed, results are lex and grep only: "),
        "{what}: {degraded}"
    );
    let error = without.expect_err(&format!("{what}: 既定でエラーにならなかった"));
    assert!(
        error
            .chain()
            .any(|cause| cause.is::<network::EmbeddingFailed>()),
        "{what}: {error:#}"
    );
}

/// QRY-DEG-01 / ERR-01: 上流が JSON ではない応答を返す場合も、`lexical_fallback` で縮退し、既定では `EMBEDDING_FAILED`。
#[tokio::test]
async fn an_invalid_json_embedding_response_degrades_only_with_lexical_fallback() {
    assert_degrades_only_on_request(Upstream::InvalidJson, "JSON でない応答").await;
}

/// QRY-DEG-01 / ERR-01: 上流が、設定と次元数の違うベクトルを返す場合も、同様。
#[tokio::test]
async fn a_wrong_dimension_embedding_response_degrades_only_with_lexical_fallback() {
    assert_degrades_only_on_request(Upstream::WrongDimension, "次元数の違うベクトル").await;
}

/// QRY-DEG-01 / ERR-01: 上流の応答が、設定の時間内に返らない（タイムアウト）場合も、同様。
#[tokio::test]
async fn an_embedding_timeout_degrades_only_with_lexical_fallback() {
    assert_degrades_only_on_request(Upstream::Timeout, "タイムアウト").await;
}

/// TRS-04: ゴミ箱の KEY の一覧は、投入日時と、自動最終処分までの残り時間を含む。
/// 残り時間は、保持期間（`retention_days` の日数 × 86,400 秒）から、投入してからの経過を引いたもの。
/// 検出できる破り方: 日→秒の換算の誤り（86,400 以外）、1 日のずれ、投入日時を含めない。
#[tokio::test]
async fn trashed_key_listing_shows_the_trashed_time_and_the_remaining_retention() {
    let mut env = Env::new().await;
    env.upsert("listed", "main", json!([doc("a.md", "listed body")]))
        .await;
    env.mcp.tool("trash_index", json!({"key":"listed"})).await;
    let retention_seconds = 3 * 86_400_i64; // Env の retention_days は 3。

    let listing = env.mcp.tool("list_trashed_indexes", json!({})).await;
    let entries = listing["indexes"].as_array().unwrap();
    assert_eq!(entries.len(), 1, "{listing}");
    let entry = &entries[0];
    assert_eq!(entry["key"], "listed");
    assert!(
        entry["trashed_at"]
            .as_str()
            .is_some_and(|at| !at.is_empty()),
        "投入日時が含まれる: {entry}"
    );
    let remaining = entry["remaining_seconds"].as_i64().expect("残り時間は整数");
    // 投入した直後なので、保持期間より少し（テストの実行時間の分だけ）短い。
    assert!(
        (retention_seconds - 60..=retention_seconds).contains(&remaining),
        "残り時間 {remaining} は、保持期間 {retention_seconds} 秒に近い: {entry}"
    );

    // 保持期間の半分が過ぎた KEY は、残りも約半分（換算が、日数に比例すること）。
    let half = time::OffsetDateTime::now_utc() - time::Duration::seconds(retention_seconds / 2);
    let stamp = half
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap();
    env.exec(&format!(
        "UPDATE keys SET trashed_at='{stamp}' WHERE key='listed'"
    ));
    let listing = env.mcp.tool("list_trashed_indexes", json!({})).await;
    let remaining = listing["indexes"][0]["remaining_seconds"].as_i64().unwrap();
    assert!(
        (retention_seconds / 2 - 60..=retention_seconds / 2 + 60).contains(&remaining),
        "半分が過ぎたときの残り時間 {remaining}: {listing}"
    );
    env.finish().await;
}
