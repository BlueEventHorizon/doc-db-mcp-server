//! サーバー運用の要件テスト（QRY-LCK-01 / TRS-07 / NFR-06 / SYN-06 / SYN-09 / TRS-06 / DOC-01 / DOC-02 / FNC-003 の top_n）。
//!
//! `spec` の子モジュールとして置き、`spec` の補助（Env・doc_server・wait_job など）を可視性を変えずに再利用する。
//! 各テストの doc コメントに、検証する要件 ID を書く。

use super::*;
use crate::store;
use tracing_subscriber::fmt::MakeWriter;

/// テスト中の tracing の出力を溜める。
#[derive(Clone, Default)]
struct LogBuffer(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for LogBuffer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for LogBuffer {
    type Writer = LogBuffer;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

impl LogBuffer {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }

    /// 指定の語をすべて含む INFO ログの行を探す。
    fn info_line(&self, words: &[&str]) -> String {
        let text = self.text();
        text.lines()
            .find(|line| line.contains(" INFO ") && words.iter().all(|word| line.contains(word)))
            .unwrap_or_else(|| panic!("{words:?} を含む INFO ログがない:\n{text}"))
            .to_owned()
    }
}

static LOGS: std::sync::OnceLock<LogBuffer> = std::sync::OnceLock::new();

/// テストバイナリ全体で 1 つの subscriber を、最初に 1 回だけ、グローバルに入れて、INFO 以上を捕捉する。
/// テストごとにスレッド単位で差し替えると、ほかのテストが同時に出すログで、tracing の出力の有効・無効の
/// 判定（グローバルにキャッシュされる）が揺れ、ときどき行が捕捉できなくなる（不安定になる）。
/// すべてのテストのログが 1 つの buffer に入るので、各テストは、そのテスト固有の語（KEY 名・job_id・DB のパス）で
/// 行を探す。
fn capture_logs() -> (LogBuffer, ()) {
    let buffer = LOGS.get_or_init(|| {
        let buffer = LogBuffer::default();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .with_writer(buffer.clone())
            .finish();
        let _ = tracing::subscriber::set_global_default(subscriber);
        buffer
    });
    (buffer.clone(), ())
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

// ---- 運用ログ（TRS-07 / NFR-06） ----

/// TRS-07 / NFR-06 / 設計 §8.5: 自動最終処分（保持期間を過ぎたゴミ箱の KEY の物理削除）は、
/// 対象 KEY と実行日時を INFO ログに残す。保持期間内の KEY は、記録しない（消していないため）。
#[tokio::test]
async fn final_disposal_of_a_trashed_key_is_logged_with_key_and_time() {
    let (logs, _guard) = capture_logs();
    let mut env = Env::new().await;
    for key in ["dispose-gone", "dispose-kept"] {
        env.upsert(key, "main", json!([doc("a.md", &format!("{key} body"))]))
            .await;
        env.mcp.tool("trash_index", json!({"key":key})).await;
    }
    env.exec("UPDATE keys SET trashed_at='2000-01-01T00:00:00Z' WHERE key='dispose-gone'");

    env.server.sweep(true).await;

    let line = logs.info_line(&["最終処分", "key=dispose-gone"]);
    assert!(line.contains("executed_at="), "{line}");
    assert!(
        logs.text()
            .lines()
            .filter(|line| line.contains("最終処分"))
            .all(|line| !line.contains("key=dispose-kept")),
        "保持期間内の KEY は処分していない:\n{}",
        logs.text()
    );
    env.finish().await;
}

/// TRS-07 / GC-02: 削除予約の回収（どの series からも参照されない orphan record の物理削除）も、
/// 対象 KEY・series と実行日時を INFO ログに残す。
#[tokio::test]
async fn reservation_sweep_is_logged_with_key_and_time() {
    let (logs, _guard) = capture_logs();
    let mut env = Env::new().await;
    env.upsert("sweeplog", "main", json!([doc("a.md", "a body")]))
        .await;
    env.mcp
        .tool(
            "schedule_delete_series",
            json!({"key":"sweeplog","series":"main"}),
        )
        .await;
    env.expire_reservations();

    env.server.sweep(false).await;

    assert_eq!(env.records_with("a body"), 0);
    let line = logs.info_line(&["削除予約", "key=sweeplog", "series=main"]);
    assert!(line.contains("executed_at="), "{line}");
    env.finish().await;
}

/// NFR-06: サーバーの処理状況を、INFO ログに出す。初期化・登録（upsert）・同期（sync）の完了で、
/// KEY・series・件数を含める。
#[tokio::test]
async fn processing_status_is_logged_for_startup_upsert_and_sync() {
    let (logs, _guard) = capture_logs();
    let mut env = Env::new().await;
    logs.info_line(&["初期化", &env.db.to_string_lossy()]);

    env.upsert("statuslog", "main", json!([doc("a.md", "a body")]))
        .await;
    let line = logs.info_line(&["登録", "key=statuslog", "series=main"]);
    assert!(line.contains("processed=1"), "{line}");

    let job = env
        .mcp
        .tool(
            "sync_documents",
            json!({"key":"statuslog","series":"branch","documents":[doc("a.md","a body"),doc("b.md","b body")]}),
        )
        .await;
    let job_id = job["job_id"].as_str().unwrap().to_owned();
    assert_eq!(wait_job(&mut env.mcp, &job_id).await["status"], "done");
    let line = logs.info_line(&["同期", "key=statuslog", "series=branch", &job_id]);
    assert!(
        line.contains("processed=") && line.contains("skipped=") && line.contains("failed="),
        "{line}"
    );
    env.finish().await;
}

// ---- 同期ジョブの上限（SYN-09）と状態の形（SYN-06） ----

/// SYN-09: 同時に実行中・待機中にできる同期ジョブは 8 件まで。9 件目は、ブロックせず、上限超過を示す
/// 明示的なエラーで拒否する。実行中のジョブが終われば、また受け付ける。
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
    assert_eq!(response["error"]["code"], -32602, "{response}");
    assert!(
        response["error"]["message"]
            .as_str()
            .unwrap()
            .contains("上限"),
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
    let mut env = Env::with(|cfg| cfg.fetcher.allow_private = true).await;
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
        env.count("SELECT COUNT(*) FROM records WHERE path IN ('u.md','l.md')"),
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
