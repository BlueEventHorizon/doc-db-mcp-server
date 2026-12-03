//! サーバー運用の要件テスト（QRY-LCK-01 / TRS-07 / NFR-06 / SYN-06 / SYN-09 / TRS-06 / DOC-01 / DOC-02 / FNC-003 の top_n）。
//!
//! `spec` の子モジュールとして置き、`spec` の補助（Env・doc_server・wait_job など）を可視性を変えずに再利用する。
//! 各テストの doc コメントに、検証する要件 ID を書く。

use super::*;
use crate::store;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

/// ログの本文から、指定の語をすべて含む INFO ログの行を探す。
fn info_line(text: &str, words: &[&str]) -> String {
    text.lines()
        .find(|line| line.contains(" INFO ") && words.iter().all(|word| line.contains(word)))
        .unwrap_or_else(|| panic!("{words:?} を含む INFO ログがない:\n{text}"))
        .to_owned()
}

/// 実行日時が、RFC 3339 で、直近（1 分以内）であること。
fn assert_executed_just_now(executed_at: &str) {
    let at = OffsetDateTime::parse(executed_at, &Rfc3339)
        .unwrap_or_else(|error| panic!("{executed_at}: {error}"));
    let age = (OffsetDateTime::now_utc() - at).whole_seconds();
    assert!(
        (0..60).contains(&age),
        "{executed_at} は直近ではない（{age} 秒前）"
    );
}

// ---- query はロックを待たない（QRY-LCK-01、設計 §5.3 / §5.7 / §4.6） ----

/// QRY-LCK-01 / NFR-01: 同じ KEY の sync_documents が Embedding の待ちで止まって（KEY のロックを保持して）いても、
/// query は待たずに応答する。
#[tokio::test]
async fn query_does_not_wait_for_a_stalled_sync_on_the_same_key() {
    let mut env = Env::new().await;
    env.upsert("test", "main", json!([doc("a.md", "alpha body")]))
        .await;
    let before = env.embed_calls.load(Ordering::SeqCst);
    let job = env
        .mcp
        .tool(
            "sync_documents",
            json!({"key":"test","series":"branch","documents":[doc("slow.md","SLOW body")]}),
        )
        .await;
    let embed_calls = env.embed_calls.clone();
    wait_until("同期が Embedding の待ちに入る", move || {
        embed_calls.load(Ordering::SeqCst) == before + 1
    })
    .await;

    let result = tokio::time::timeout(
        Duration::from_secs(3),
        env.mcp
            .tool("query", json!({"key":"test","query":"alpha","mode":"all"})),
    )
    .await
    .expect("query が、同じ KEY の同期の完了を待った");
    assert_eq!(paths_of(&result), ["a.md"], "{result}");

    let job_id = job["job_id"].as_str().unwrap().to_owned();
    let status = env
        .mcp
        .tool("get_sync_status", json!({"job_id":job_id}))
        .await;
    assert_eq!(
        status["status"], "running",
        "query の間も同期は止まったまま"
    );
    env.gate.add_permits(1);
    assert_eq!(wait_job(&mut env.mcp, &job_id).await["status"], "done");
    env.finish().await;
}

/// QRY-LCK-01 / 設計 §4.6: ゴミ箱状態の判定と、検索対象チャンクの取得を、単一の読み取り（同じスナップショット）で行う。
/// KEY が無ければ「無い」、ゴミ箱なら「ゴミ箱」（チャンクは読まない）、通常ならチャンクを返す。
#[tokio::test]
async fn query_reads_key_state_and_chunks_in_one_snapshot() {
    let mut env = Env::new().await;
    env.upsert("test", "main", json!([doc("a.md", "alpha body")]))
        .await;
    let store = Store::open(env.db.to_str().unwrap(), 3).unwrap();
    let read = |key: &'static str| {
        let store = &store;
        async move {
            store
                .read(move |db| store::query_chunks(db, key, "", false))
                .await
                .unwrap()
        }
    };

    match read("test").await {
        store::QueryChunks::Active(chunks) => assert_eq!(chunks.len(), 1),
        _ => panic!("通常の KEY は、チャンクを返す"),
    }
    assert!(matches!(read("nothing").await, store::QueryChunks::Missing));
    env.mcp.tool("trash_index", json!({"key":"test"})).await;
    assert!(matches!(read("test").await, store::QueryChunks::Trashed));
    env.finish().await;
}

// ---- 運用の記録（TRS-07 / NFR-06） ----
//
// 記録の内容は、`Server::sweep` の戻り値（`SweepReport`）で確かめる。ログに書く部分（`SweepReport::log`）は、
// 戻り値を書き出すだけの薄い部分で、グローバルなログの経路を通さずに、記録の内容を確かめられる。

/// TRS-07 / NFR-06 / 設計 §8.5: 自動最終処分（保持期間を過ぎたゴミ箱の KEY の物理削除）は、
/// 対象 KEY と実行日時を記録する。保持期間内の KEY は、記録しない（消していないため）。
#[tokio::test]
async fn final_disposal_of_a_trashed_key_is_recorded_with_key_and_time() {
    let mut env = Env::new().await;
    for key in ["gone", "kept"] {
        env.upsert(key, "main", json!([doc("a.md", &format!("{key} body"))]))
            .await;
        env.mcp.tool("trash_index", json!({"key":key})).await;
    }
    env.exec("UPDATE keys SET trashed_at='2000-01-01T00:00:00Z' WHERE key='gone'");

    let report = env.server.sweep(true).await;

    assert_eq!(report.disposed_keys.len(), 1, "{report:?}");
    let disposed = &report.disposed_keys[0];
    assert_eq!(disposed.key, "gone");
    assert_eq!(disposed.trashed_at, "2000-01-01T00:00:00Z");
    assert_executed_just_now(&disposed.executed_at);
    assert!(report.reclaimed_reservations.is_empty(), "{report:?}");
    // 保持期間内の KEY は、処分していない（記録に無く、データも残っている）。
    assert_eq!(env.count("SELECT COUNT(*) FROM keys WHERE key='gone'"), 0);
    assert_eq!(env.count("SELECT COUNT(*) FROM keys WHERE key='kept'"), 1);
    env.finish().await;
}

/// TRS-07 / GC-02: 削除予約の回収（どの series からも参照されない orphan record の物理削除）も、
/// 対象 KEY・series・path（series 全体の予約は空）と実行日時を記録する。
#[tokio::test]
async fn reservation_sweep_is_recorded_with_key_series_path_and_time() {
    let mut env = Env::new().await;
    env.upsert("test", "main", json!([doc("a.md", "a body")]))
        .await;
    env.mcp
        .tool(
            "schedule_delete_series",
            json!({"key":"test","series":"main"}),
        )
        .await;
    env.expire_reservations();

    let report = env.server.sweep(false).await;

    assert_eq!(env.records_with("a body"), 0);
    assert_eq!(report.reclaimed_reservations.len(), 1, "{report:?}");
    let reclaimed = &report.reclaimed_reservations[0];
    assert_eq!(
        (
            &reclaimed.key[..],
            &reclaimed.series[..],
            &reclaimed.file_id[..]
        ),
        // series 全体の予約（schedule_delete_series）は、path が空で記録される。
        ("test", "main", "")
    );
    assert_executed_just_now(&reclaimed.executed_at);
    assert!(report.disposed_keys.is_empty(), "{report:?}");
    env.finish().await;
}

/// NFR-06 / TRS-07: サーバーの処理状況を、INFO ログに出す。初期化・登録（upsert）・同期（sync）の完了で、
/// KEY・series・件数を含める。自動最終処分・削除予約の回収は、対象 KEY・実行日時を含める。
///
/// 実際にログへ書かれることを確かめるので、子プロセスで動かす。子プロセスは、ほかのテストと
/// 切り離されていて、ログの出力先（グローバルな subscriber）を、そのテスト 1 つだけが使う。
/// （同じプロセスの中で、ほかのテストと出力先を共有すると、結果が、同時に動くほかのテストに左右される）
#[test]
fn processing_status_is_logged_for_startup_upsert_and_sync() {
    let workspace = Workspace::new();
    let log = std::fs::canonicalize(&workspace.0)
        .unwrap()
        .join("processing.log");
    run_child(
        "tests::spec::ops::child_processing_log",
        "nfr06",
        &[("DOCDB_PROCESSING_LOG", &log.to_string_lossy())],
        &[],
    );
    let text = std::fs::read_to_string(&log).unwrap();
    info_line(&text, &["初期化"]);
    // TRS-07: 自動最終処分と削除予約の回収は、対象 KEY（と series）・実行日時を、運用ログに残す。
    let line = info_line(&text, &["最終処分", "key=gone"]);
    assert!(
        line.contains("executed_at=") && line.contains("trashed_at="),
        "{line}"
    );
    let line = info_line(&text, &["削除予約を回収", "key=reserved", "series=main"]);
    assert!(line.contains("executed_at="), "{line}");
    assert!(
        !text
            .lines()
            .any(|line| line.contains("最終処分") && line.contains("key=kept")),
        "保持期間内の KEY は、処分していない:\n{text}"
    );
    let line = info_line(&text, &["登録", "key=test", "series=main"]);
    assert!(line.contains("processed=1"), "{line}");
    let line = info_line(&text, &["同期", "key=test", "series=branch"]);
    assert!(
        line.contains("processed=") && line.contains("skipped=") && line.contains("failed="),
        "{line}"
    );
}

/// 子プロセス側。処理状況を出す操作（初期化・upsert・sync・最終処分・削除予約の回収）を行い、ログをファイルへ書く。
/// 単独で実行したときは何もしない。
#[tokio::test]
async fn child_processing_log() {
    let Some(case) = child_case() else {
        return;
    };
    assert_eq!(case, "nfr06");
    let file = std::fs::File::create(std::env::var("DOCDB_PROCESSING_LOG").unwrap()).unwrap();
    tracing::subscriber::set_global_default(
        tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .with_writer(std::sync::Mutex::new(file))
            .finish(),
    )
    .unwrap();

    let mut env = Env::new().await;
    env.upsert("test", "main", json!([doc("a.md", "a body")]))
        .await;
    let job = env
        .mcp
        .tool(
            "sync_documents",
            json!({"key":"test","series":"branch","documents":[doc("a.md","a body"),doc("b.md","b body")]}),
        )
        .await;
    let job_id = job["job_id"].as_str().unwrap().to_owned();
    assert_eq!(wait_job(&mut env.mcp, &job_id).await["status"], "done");

    // 期限切れのゴミ箱の KEY（gone）と、保持期間内の KEY（kept）、期限切れの削除予約（reserved）を作って、回収する。
    for key in ["gone", "kept"] {
        env.upsert(key, "main", json!([doc("a.md", &format!("{key} body"))]))
            .await;
        env.mcp.tool("trash_index", json!({"key":key})).await;
    }
    env.exec("UPDATE keys SET trashed_at='2000-01-01T00:00:00Z' WHERE key='gone'");
    env.upsert("reserved", "main", json!([doc("a.md", "reserved body")]))
        .await;
    env.mcp
        .tool(
            "schedule_delete_series",
            json!({"key":"reserved","series":"main"}),
        )
        .await;
    env.expire_reservations();
    env.server.sweep(true).await;

    env.finish().await;
    println!("CHILD-OK");
}

// ---- 同期ジョブの上限（SYN-09）と状態の形（SYN-06） ----

/// SYN-09: 同時に実行中・待機中にできる同期ジョブは 8 件まで。9 件目は、ブロックせず（3 秒以内に応答し）、
/// 成功の応答でなく、説明つきのエラーで拒否する。実行中のジョブが終われば、また受け付ける。
/// エラーの番号（`-32602` など）と文言は、要件にないので、固定しない。
/// 検出できる破り方: 9 件目を受け付ける（上限が効かない）／9 件目が、ブロックして待たされる／拒否が、説明のないエラーになる。
#[tokio::test]
async fn ninth_concurrent_sync_is_rejected_with_an_explicit_error() {
    let mut env = Env::new().await;
    let mut jobs = Vec::new();
    for index in 0..8 {
        let job = env
            .mcp
            .tool(
                "sync_documents",
                json!({"key":format!("k{index}"),"series":"main","documents":[doc("slow.md","SLOW body")]}),
            )
            .await;
        jobs.push(job["job_id"].as_str().unwrap().to_owned());
    }
    let embed_calls = env.embed_calls.clone();
    wait_until(
        "8 件の同期が Embedding の待ちに入る",
        move || embed_calls.load(Ordering::SeqCst) == 8,
    )
    .await;

    let response = tokio::time::timeout(
        Duration::from_secs(3),
        env.mcp.call(
            "sync_documents",
            json!({"key":"k9","series":"main","documents":[doc("a.md","a body")]}),
        ),
    )
    .await
    .expect("9 件目の同期が、ブロックされた（拒否されなかった）");
    // 要件が定めるのは「ブロックせず、明示的なエラーで拒否する」こと。エラーの番号と文言は定めていない。
    // 成功の応答（ジョブの識別子つき）ではなく、エラーで、人が読める説明つきであること。
    assert!(response.get("result").is_none(), "{response}");
    assert!(
        response["error"]["message"]
            .as_str()
            .is_some_and(|message| !message.trim().is_empty()),
        "{response}"
    );

    env.gate.add_permits(8);
    for job in &jobs {
        assert_eq!(wait_job(&mut env.mcp, job).await["status"], "done");
    }
    let accepted = env
        .mcp
        .tool(
            "sync_documents",
            json!({"key":"k9","series":"main","documents":[doc("a.md","a body")]}),
        )
        .await;
    let job_id = accepted["job_id"].as_str().unwrap().to_owned();
    assert_eq!(wait_job(&mut env.mcp, &job_id).await["status"], "done");
    env.finish().await;
}

/// SYN-06: get_sync_status の `errors` は、エラーがないときも、省略せず空の配列で返す。
#[tokio::test]
async fn sync_status_errors_is_always_an_array() {
    let mut env = Env::new().await;
    let job = env
        .mcp
        .tool(
            "sync_documents",
            json!({"key":"test","series":"main","documents":[doc("a.md","a body")]}),
        )
        .await;
    let job_id = job["job_id"].as_str().unwrap().to_owned();
    let status = wait_job(&mut env.mcp, &job_id).await;
    assert_eq!(status["status"], "done", "{status}");
    assert_eq!(status["errors"], json!([]), "{status}");
    assert_eq!(status["document_errors"], json!([]), "{status}");
    env.finish().await;
}

// ---- 設定の既定値（TRS-06 / DES §9） ----

/// TRS-06 / DES §9.1: `trash` の節は省略でき、省略した項目は、既定値（retention_days は 3、
/// interval_seconds は 3600）になる。指定した値は使い、0 は不正として起動を中止する。
#[test]
fn trash_section_is_optional_with_documented_defaults() {
    let yaml = example_yaml();
    let cut = without_section(&yaml, "trash");
    assert_ne!(cut, yaml, "trash の節を取り除けていない");
    let cfg = parse_yaml(&cut).unwrap();
    assert_eq!(cfg.trash.retention_days, 3);
    assert_eq!(cfg.trash.interval_seconds, 3600);

    let partial = format!("{cut}\ntrash:\n  retention_days: 7\n");
    let cfg = parse_yaml(&partial).unwrap();
    assert_eq!(cfg.trash.retention_days, 7);
    assert_eq!(cfg.trash.interval_seconds, 3600);

    let zero = format!("{cut}\ntrash:\n  retention_days: 0\n");
    assert!(
        parse_yaml(&zero).is_err(),
        "retention_days が 0 でも起動できる"
    );
}

// ---- 本文の文字コード（DOC-01）とリダイレクト（DOC-02） ----

/// 不正な UTF-8 のバイト（0xff 0xfe）を含む本文を返すサーバー。
async fn invalid_utf8_server() -> (Url, JoinHandle<()>) {
    bind(Router::new().route(
        "/bad",
        get(|| async {
            (
                StatusCode::OK,
                [(header::CONTENT_TYPE, "text/plain")],
                vec![b'#', b' ', b'T', b'\n', 0xff, 0xfe, b'x'],
            )
                .into_response()
        }),
    ))
    .await
}

/// DOC-01: 不正な UTF-8 を含む本文は、置換して取り込まず、当該文書を失敗として結果の `errors` に報告する。
/// url 取得と local_path の両方。他の文書の処理は続け、置換文字（U+FFFD）を保存しない。
#[tokio::test]
async fn invalid_utf8_body_is_reported_as_a_failure_not_replaced() {
    let (bad_url, task) = invalid_utf8_server().await;
    let mut env = Env::with(|cfg| {
        cfg.fetcher.enabled = true;
        cfg.fetcher.allow_private = true;
    })
    .await;
    let dir = std::env::current_dir()
        .unwrap()
        .join(&env.db)
        .parent()
        .unwrap()
        .canonicalize()
        .unwrap();
    let local = dir.join("bad.md");
    fs::write(&local, [b'#', b' ', b'L', b'\n', 0xff, 0xfe, b'y']).unwrap();

    let documents = json!([
        {"path":"u.md","url":bad_url.join("bad").unwrap().to_string()},
        {"path":"l.md","local_path":local.to_string_lossy()},
        doc("c.md", "c body"),
    ]);
    let result = env.upsert("test", "main", documents.clone()).await;
    assert_eq!(result["processed"], 1, "{result}");
    assert_eq!(result["failed"], 2, "{result}");
    for path in ["u.md", "l.md"] {
        let error = result["errors"]
            .as_array()
            .unwrap()
            .iter()
            .find(|error| error["path"] == path)
            .unwrap_or_else(|| panic!("{path} が errors にない: {result}"));
        assert!(
            error["error"].as_str().unwrap().contains("UTF-8"),
            "{error}"
        );
    }
    assert_eq!(
        env.count("SELECT COUNT(*) FROM records WHERE file_id IN ('u.md','l.md')"),
        0
    );
    assert_eq!(
        env.count("SELECT COUNT(*) FROM chunks WHERE text LIKE '%' || char(65533) || '%'"),
        0,
        "置換文字を保存していない"
    );

    // sync_documents も同じ（失敗として数え、他の文書は取り込む）。
    let job = env
        .mcp
        .tool(
            "sync_documents",
            json!({"key":"test2","series":"main","documents":documents}),
        )
        .await;
    let status = wait_job(&mut env.mcp, job["job_id"].as_str().unwrap()).await;
    assert_eq!(status["status"], "done", "{status}");
    assert_eq!(status["failed"], 2, "{status}");
    assert!(
        status["errors"]
            .as_array()
            .unwrap()
            .iter()
            .all(|error| error.as_str().unwrap().contains("UTF-8")),
        "{status}"
    );
    task.abort();
    env.finish().await;
}

/// DOC-02 / 設計 §7.2: リダイレクトは最大 5 回まで許可する。5 回は成功し、6 回は失敗する。
#[tokio::test]
async fn redirects_are_followed_up_to_five_times() {
    let server = doc_server().await;
    let open = fetcher(true, 10);
    let body = open
        .fetch(&server.at("redir/5"))
        .await
        .unwrap_or_else(|error| panic!("5 回のリダイレクトは成功する: {error:#}"));
    assert_eq!(body, "redirect end");
    let error = open.fetch(&server.at("redir/6")).await.unwrap_err();
    assert!(format!("{error:#}").contains("リダイレクト"), "{error:#}");
    server.task.abort();
}

// ---- top_n（FNC-003） ----

/// FNC-003 top_n: 0 以下は、既定の 10 として扱う。正の値は、そのとおりに使う。
#[tokio::test]
async fn non_positive_top_n_means_the_default_of_ten() {
    let mut env = Env::new().await;
    let documents: Vec<_> = (0..12)
        .map(|index| doc(&format!("d{index}.md"), &format!("body {index}")))
        .collect();
    env.upsert("test", "main", json!(documents)).await;
    for (top_n, expected) in [(0, 10), (-5, 10), (3, 3)] {
        let result = env
            .mcp
            .tool(
                "query",
                json!({"key":"test","query":"body","mode":"emb","top_n":top_n}),
            )
            .await;
        assert_eq!(
            result["results"].as_array().unwrap().len(),
            expected,
            "top_n={top_n}: {result}"
        );
    }
    env.finish().await;
}
