//! 要件・設計とテストの対応表（`make spec-matrix`）で「未検証」だった要件の確認。
//!
//! GRP-02 / QRY-OUT-01 / SYN-05 / SYN-07 / NFR-05 / NFR-01 / NFR-02 / EXT-01。
//! 各テストの doc コメントに、検証する要件 ID を書く。
//! 起動の順序（GC-03）は、子プロセスで `run_with`（起動の本体）を動かして確かめる。
//! 設定を 1 回だけ読むこと（CFG-02）は、確かめられる観測点が無いので、ここでは扱わない（DES-001 §11.1）。

use super::fake_embed::fake_chunk;
use super::spec::{
    Env, child_case, chunk, doc, has_signal, hit, paths_of, run_child, run_search_fake,
    start_stalled_sync, wait_job, without_section,
};
use super::*;
use crate::search::{self, Mode};

// ---- GREP が、BM25 と Embedding で拾えない語を捕捉する（GRP-02） ----

/// GRP-02: GREP は、BM25 の語にならない語（記号だけの文字列）や、低頻度の語を、`literals` で必ず捕捉する。
/// 意味類似は解さない（その語を持たないチャンクを、grep で拾わない）。
/// 記号だけの文字列は、BM25 の語にならず、Embedding も手がかりにならないので、grep が頼りになる。
#[tokio::test]
async fn grep_catches_symbol_only_terms_that_lex_and_emb_miss() {
    let chunks = || {
        vec![
            fake_chunk("a.md", "演算子 <<=>> の説明"),
            fake_chunk("b.md", "別の内容"),
        ]
    };
    // BM25 の語にならないので、lex は候補にならない。literals が無ければ、grep もされない。
    let result = run_search_fake(chunks(), "<<=>>", "lex", 10, &[]).await;
    assert!(paths_of(&result).is_empty(), "{result}");
    let result = run_search_fake(chunks(), "<<=>>", "all", 10, &[]).await;
    for result_hit in result["results"].as_array().unwrap() {
        assert!(!has_signal(result_hit, "grep"), "{result}");
    }
    // literals に指定すれば、GREP が、その語を含むチャンクを捕捉する。含まないチャンクは、grep しない。
    let result = run_search_fake(chunks(), "<<=>>", "all", 10, &["<<=>>"]).await;
    assert!(has_signal(hit(&result, "a.md"), "grep"), "{result}");
    for result_hit in result["results"].as_array().unwrap() {
        if result_hit["path"] != "a.md" {
            assert!(!has_signal(result_hit, "grep"), "{result_hit}");
        }
    }
    assert_eq!(result["stage_stats"]["lex_candidates"], 0);
    assert_eq!(result["stage_stats"]["grep_candidates"], 1);

    // 低頻度の語（1 つのチャンクにしか無い語）も、literals で捕捉する。
    let rare = || {
        vec![
            fake_chunk("a.md", "ふつうの本文 zqxj"),
            fake_chunk("b.md", "ふつうの本文"),
        ]
    };
    let result = run_search_fake(rare(), "ふつうの本文", "grep", 10, &[]).await;
    assert_eq!(paths_of(&result).len(), 2, "mode=grep は質問全体を探す");
    let result = run_search_fake(rare(), "探す", "all", 10, &["zqxj"]).await;
    assert!(has_signal(hit(&result, "a.md"), "grep"), "{result}");
    for result_hit in result["results"].as_array().unwrap() {
        if result_hit["path"] != "a.md" {
            assert!(!has_signal(result_hit, "grep"), "{result_hit}");
        }
    }
}

// ---- 検索結果の項目（QRY-OUT-01） ----

/// QRY-OUT-01: 検索結果の各チャンクに、文書パス・見出し階層パス・チャンクテキスト・スコア・
/// スコア内訳（emb / lex / grep / rerank）・所属 series_keys を含める（origin_signals も含む）。
#[tokio::test]
async fn query_results_carry_path_heading_text_scores_series_and_origin_signals() {
    let mut env = Env::new().await;
    env.upsert(
        "test",
        "branch",
        json!([{"path":"guide/a.md","content":"# 概要\n## 手順\nneedle の説明本文です。"}]),
    )
    .await;
    let result = env
        .mcp
        .tool(
            "query",
            json!({"key":"test","series":"branch","query":"needle","mode":"all","literals":["needle"]}),
        )
        .await;
    let hits = result["results"].as_array().unwrap();
    let found = hits
        .iter()
        .find(|hit| hit["heading_path"] == "概要 > 手順")
        .unwrap_or_else(|| panic!("見出し階層パス「概要 > 手順」のチャンクがない: {result}"));
    assert_eq!(found["path"], "guide/a.md");
    assert!(
        found["text"]
            .as_str()
            .unwrap()
            .contains("needle の説明本文です。")
    );
    assert!(found["score"].as_f64().unwrap() > 0.0, "{found}");
    let breakdown = found["score_breakdown"].as_object().unwrap();
    for field in ["emb", "lex", "grep", "rerank"] {
        assert!(
            breakdown.get(field).is_some_and(Value::is_number),
            "score_breakdown.{field} がない: {found}"
        );
    }
    assert!(breakdown["lex"].as_f64().unwrap() > 0.0, "{found}");
    assert!(breakdown["grep"].as_f64().unwrap() > 0.0, "{found}");
    assert_eq!(found["series_keys"], json!(["branch"]));
    assert_eq!(found["origin_signals"], json!(["emb", "lex", "grep"]));
    env.finish().await;
}

// ---- 同期ジョブ（SYN-05 / SYN-07） ----

/// SYN-05: sync_documents は、処理の完了を待たず、一意な job_id を即座に返す。処理は非同期に進み、
/// get_sync_status で進捗を取得できる（別の KEY の同期も、待たずに別の job_id を返す）。
#[tokio::test]
async fn sync_returns_a_unique_job_id_at_once_and_runs_in_the_background() {
    let mut env = Env::new().await;
    // 同期が Embedding の待ちで止まっている間に、sync_documents の応答は返っている。
    let first = start_stalled_sync(&mut env).await;
    assert!(!first.is_empty());
    let status = env
        .mcp
        .tool("get_sync_status", json!({"job_id":first}))
        .await;
    assert_eq!(status["status"], "running", "{status}");

    let second = tokio::time::timeout(
        Duration::from_secs(5),
        env.mcp.tool(
            "sync_documents",
            json!({"key":"other","series":"main","documents":[doc("c.md","c body")]}),
        ),
    )
    .await
    .expect("別の KEY の sync_documents が待たされた");
    let second = second["job_id"].as_str().unwrap().to_owned();
    assert!(!second.is_empty());
    assert_ne!(second, first, "job_id は一意");

    env.gate.add_permits(1);
    assert_eq!(wait_job(&mut env.mcp, &first).await["status"], "done");
    assert_eq!(wait_job(&mut env.mcp, &second).await["status"], "done");
    env.finish().await;
}

/// 同じ DB で、サーバーを作り直す（旧サーバーのジョブを止めてから、新しいサーバーを同じ DB で起動する）。
async fn restart(first: &Env) -> Env {
    first.server.begin_shutdown();
    first.server.stop_jobs().await;
    let db = first.db.to_string_lossy().into_owned();
    Env::with(move |cfg| cfg.server.db_path = db).await
}

/// SYN-07: ジョブの状態は、メモリ上にだけ保持し、永続化しない。サーバーを作り直すと、
/// 古い job_id は get_sync_status でエラーになる（登録したデータは残る）。
#[tokio::test]
async fn sync_job_state_is_memory_only_and_gone_after_a_restart() {
    let first = Env::new().await;
    let mut first = first;
    let job = first
        .mcp
        .tool(
            "sync_documents",
            json!({"key":"test","series":"main","documents":[doc("a.md","a body")]}),
        )
        .await;
    let job_id = job["job_id"].as_str().unwrap().to_owned();
    assert_eq!(wait_job(&mut first.mcp, &job_id).await["status"], "done");

    let mut second = restart(&first).await;
    let response = second
        .mcp
        .call("get_sync_status", json!({"job_id":job_id}))
        .await;
    assert_eq!(response["error"]["code"], -32602, "{response}");
    assert!(
        response["error"]["message"]
            .as_str()
            .unwrap()
            .contains("job_id"),
        "{response}"
    );
    assert_eq!(second.grep(None, "a body").await, ["a.md"]);
    second.finish().await;
    first.finish().await;
}

// ---- データ保護（NFR-05） ----

/// NFR-05: サーバーが停止しても、既存のインデックスデータは失われない。
/// 作り直したサーバーが、同じ一覧・同じ検索結果を返し、同じ内容の再登録で Embedding を呼ばない（ハッシュも残る）。
#[tokio::test]
async fn indexed_data_survives_a_server_restart() {
    let mut first = Env::new().await;
    let docs = json!([doc("a.md", "alpha body"), doc("b.md", "## S\nbeta body")]);
    first.upsert("test", "main", docs.clone()).await;
    first
        .upsert("test", "feat", json!([doc("c.md", "gamma body")]))
        .await;
    let query = json!({"key":"test","query":"alpha","mode":"all","literals":["alpha"]});
    let listed_before = first.mcp.tool("list_indexes", json!({})).await;
    let found_before = first.mcp.tool("query", query.clone()).await;
    let mut documents = paths_of(&found_before);
    documents.dedup();
    assert_eq!(documents, ["a.md", "b.md", "c.md"], "{found_before}");

    let mut second = restart(&first).await;
    let listed_after = second.mcp.tool("list_indexes", json!({})).await;
    for field in ["key", "doc_count", "chunk_count", "series"] {
        assert_eq!(
            listed_before["indexes"][0][field], listed_after["indexes"][0][field],
            "{field}: {listed_before} / {listed_after}"
        );
    }
    let found_after = second.mcp.tool("query", query).await;
    let comparable = |result: &Value| -> Vec<(String, String, Value, Value)> {
        result["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|hit| {
                (
                    hit["path"].as_str().unwrap().to_owned(),
                    hit["heading_path"].as_str().unwrap().to_owned(),
                    hit["series_keys"].clone(),
                    hit["score_breakdown"]["emb"].clone(),
                )
            })
            .collect()
    };
    assert_eq!(comparable(&found_before), comparable(&found_after));

    // ハッシュも残っているので、同じ内容の再登録は、Embedding を呼ばずにスキップされる。
    let calls = second.embed_calls.load(Ordering::SeqCst);
    let again = second.upsert("test", "main", docs).await;
    assert_eq!(again["skipped"], 2, "{again}");
    assert_eq!(second.embed_calls.load(Ordering::SeqCst), calls);
    second.finish().await;
    first.finish().await;
}

// ---- 同時利用（NFR-01 / NFR-02） ----

/// NFR-01 / NFR-02: 複数のクライアントが、同時に query と書き込みを行っても、互いを壊さない。
/// 全ての要求が成功し、query は登録済みの文書をすべて返し、書き込みは 1 件ずつ反映される。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_queries_and_writes_do_not_break_each_other() {
    let mut env = Env::new().await;
    let seed: Vec<Value> = (0..5)
        .map(|n| doc(&format!("d{n}.md"), &format!("alpha seed {n}")))
        .collect();
    env.upsert("test", "main", json!(seed)).await;

    let mut readers = Vec::new();
    for _ in 0..6 {
        let mut mcp = connect(env.mcp_url.clone()).await;
        readers.push(tokio::spawn(async move {
            let mut rounds = Vec::new();
            for _ in 0..5 {
                let result = mcp
                    .tool("query", json!({"key":"test","query":"alpha","mode":"all"}))
                    .await;
                let mut paths = paths_of(&result);
                paths.sort();
                paths.dedup();
                rounds.push(paths);
            }
            rounds
        }));
    }
    let mut writers = Vec::new();
    for n in 0..4 {
        let mut mcp = connect(env.mcp_url.clone()).await;
        writers.push(tokio::spawn(async move {
            mcp.tool(
                "upsert_documents",
                json!({"key":format!("k{n}"),"series":"main","documents":[doc("w.md",&format!("writer body {n}"))]}),
            )
            .await
        }));
    }
    let expected: Vec<String> = (0..5).map(|n| format!("d{n}.md")).collect();
    for reader in readers {
        let rounds = tokio::time::timeout(Duration::from_secs(20), reader)
            .await
            .expect("query が終わらない")
            .unwrap();
        for paths in rounds {
            assert_eq!(paths, expected);
        }
    }
    for writer in writers {
        let result = tokio::time::timeout(Duration::from_secs(20), writer)
            .await
            .expect("書き込みが終わらない")
            .unwrap();
        assert_eq!(result["processed"], 1, "{result}");
    }
    // 5 文書 + 4 つの KEY の 1 文書ずつ。すべて 1 チャンクで、Embedding も揃っている。
    assert_eq!(env.totals(), (9, 9, 9));
    env.finish().await;
}

// ---- OpenAI API の利用（EXT-01） ----

/// EXT-01: OpenAI API を、Embedding の生成と LLM Rerank に使う。
/// どちらも API キーを Bearer で送り、設定のモデルを指定する。
#[tokio::test]
async fn openai_is_used_for_embedding_and_rerank_with_the_key_and_configured_models() {
    let mut cfg =
        Config::parse(include_bytes!("../../doc-db.yaml.example"), Path::new("/")).unwrap();
    cfg.embedding.dim = 3;
    let seen: Arc<std::sync::Mutex<Vec<(String, String, Value)>>> = Arc::default();
    let (embeddings, chat) = (seen.clone(), seen.clone());
    let reply = json!({"choices":[{"message":{"content":
        json!({"ranking":[{"id":"0","score":0.5}]}).to_string()}}]})
    .to_string();
    let mock = Router::new()
        .route(
            "/embeddings",
            post(move |headers: axum::http::HeaderMap, body: Bytes| {
                let embeddings = embeddings.clone();
                async move {
                    let body: Value = serde_json::from_slice(&body).unwrap();
                    let count = body["input"].as_array().unwrap().len();
                    embeddings.lock().unwrap().push((
                        "/embeddings".to_owned(),
                        headers["authorization"].to_str().unwrap().to_owned(),
                        body,
                    ));
                    let data: Vec<_> = (0..count)
                        .map(|index| json!({"index":index,"embedding":[1,0,0]}))
                        .collect();
                    json!({"data":data}).to_string()
                }
            }),
        )
        .route(
            "/chat/completions",
            post(move |headers: axum::http::HeaderMap, body: Bytes| {
                let chat = chat.clone();
                let reply = reply.clone();
                async move {
                    chat.lock().unwrap().push((
                        "/chat/completions".to_owned(),
                        headers["authorization"].to_str().unwrap().to_owned(),
                        serde_json::from_slice(&body).unwrap(),
                    ));
                    reply
                }
            }),
        );
    let (url, task) = bind(mock).await;
    let api = Inference::mock(&cfg, url).unwrap();
    let chunks = vec![chunk("a.md", "needle", [1.0, 0.0, 0.0])];
    let request = search::Query {
        text: "needle".to_owned(),
        mode: Mode::Rerank,
        top: 10,
        literals: Vec::new(),
        lexical_fallback: false,
    };
    search::run(chunks, request, &cfg.bm25, &api).await.unwrap();
    task.abort();

    let seen = seen.lock().unwrap();
    let request = |path: &str| {
        seen.iter()
            .find(|(seen_path, _, _)| seen_path == path)
            .unwrap_or_else(|| panic!("{path} が呼ばれていない"))
    };
    let (_, authorization, body) = request("/embeddings");
    assert_eq!(authorization, "Bearer test-credential");
    assert_eq!(body["model"], cfg.embedding.model.as_str());
    assert_eq!(body["input"], json!(["needle"]));
    let (_, authorization, body) = request("/chat/completions");
    assert_eq!(authorization, "Bearer test-credential");
    assert_eq!(body["model"], cfg.rerank.model.as_str());
    assert_eq!(body["response_format"]["type"], "json_object");
}

// ---- 起動の順序（GC-03） ----

/// 子プロセスで、起動の本体（`run_with`）を動かす。最初の MCP 応答が返った時点で、
/// ログの順序（起動時の削除予約の回収 → 「MCP サーバーを起動しました」）と、
/// データの状態（期限切れの予約が回収済み）を確かめる。単独で実行したときは何もしない。
#[tokio::test]
async fn child_startup() {
    let Some(case) = child_case() else {
        return;
    };
    assert_eq!(case, "gc03");
    let port: u16 = std::env::var("DOCDB_STARTUP_PORT")
        .unwrap()
        .parse()
        .unwrap();
    let db = std::env::var("DOCDB_STARTUP_DB").unwrap();
    let server = tokio::spawn(async { crate::run_with(&[]).await });

    let client = Client::builder()
        .no_proxy()
        .timeout(Duration::from_millis(300))
        .build()
        .unwrap();
    let url = format!("http://127.0.0.1:{port}/mcp");
    let initialize = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":
        {"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"test","version":"1"}}});
    let mut answered = false;
    for _ in 0..200 {
        assert!(!server.is_finished(), "起動の本体が、応答の前に終わった");
        let response = client
            .post(&url)
            .header("Accept", "application/json, text/event-stream")
            .json(&initialize)
            .send()
            .await;
        if response.is_ok_and(|response| response.status().is_success()) {
            answered = true;
            break;
        }
        sleep(Duration::from_millis(50)).await;
    }
    assert!(answered, "サーバーが MCP の要求に応答しない");

    // 最初の応答が返った時点で、期限切れの削除予約は回収済みである。
    let db = Connection::open(db).unwrap();
    let pending: i64 = db
        .query_row("SELECT COUNT(*) FROM pending_deletions", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(pending, 0, "期限切れの削除予約が、応答の時点で残っている");

    // 回収は、「MCP サーバーを起動しました」（待受の開始）より前に行われている。
    // （起動後に動く回収ワーカーの回収は、これより後に出る。）
    let log_path = format!("{}/.doc-db/doc-db.log", std::env::var("HOME").unwrap());
    let log = fs::read_to_string(&log_path).unwrap();
    let position = |needle: &str| {
        log.lines()
            .position(|line| line.contains(needle))
            .unwrap_or_else(|| panic!("ログに「{needle}」がない:\n{log}"))
    };
    assert!(
        position("削除予約を回収しました") < position("MCP サーバーを起動しました"),
        "削除予約の回収が、待受の開始より後になっている:\n{log}"
    );
    println!("CHILD-OK");
    std::process::exit(0);
}

/// GC-03: 起動時の削除予約の処理は、サーバーが待受を始める（MCP の要求に応答する）前に完了する
/// （起動直後の query に、期限切れの予約が残した record が混ざらない）。
/// 起動には動作テスト（APP-004 PRV-03）が入るため、子プロセスは provider.select を local に明示し（PRV-04）、
/// loopback に立てたローカル推論サーバーの stub に答えさせる。API キーは渡さない（APP-004 PRE-401（b）・SEC-403）。
#[tokio::test(flavor = "multi_thread")]
async fn expired_reservations_are_swept_before_the_server_answers_mcp_requests() {
    let mut env = Env::new().await;
    env.mcp
        .sync(json!([doc("a.md", "a body"), doc("b.md", "b body")]))
        .await;
    env.mcp.sync(json!([doc("a.md", "a body")])).await;
    env.expire_reservations();
    assert_eq!(env.count("SELECT COUNT(*) FROM pending_deletions"), 1);
    assert_eq!(env.records_with("b body"), 1);

    // 実際のサーバーと同じ手順で、`$HOME/.doc-db/doc-db.yaml` を読んで起動する。
    let workspace = Workspace::new();
    let home = workspace.0.join("home");
    fs::create_dir_all(home.join(".doc-db")).unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    // 起動時の動作テスト（APP-004 PRV-03）に答える、ローカル推論サーバーの stub（3 次元）。
    let stub = Router::new().route(
        "/v1/embeddings",
        post(|body: Bytes| async move {
            let body: Value = serde_json::from_slice(&body).unwrap();
            let count = body["input"].as_array().unwrap().len();
            let data: Vec<_> = (0..count)
                .map(|index| json!({"index":index,"embedding":[1,0,0]}))
                .collect();
            json!({"data":data}).to_string()
        }),
    );
    let (stub_url, stub_task) = bind(stub).await;
    // 同梱の設定サンプルの provider と local の節を取り除いてから、stub に向けた節を書き足す
    // （サンプルにも節があるので、そのまま書き足すと同じキーが 2 つになる）。
    let sample = include_str!("../../doc-db.yaml.example");
    let sample = without_section(&without_section(sample, "provider"), "local");
    assert!(
        !sample
            .lines()
            .any(|line| line.starts_with("provider:") || line.starts_with("local:")),
        "provider と local の節を取り除けていない"
    );
    let yaml = format!(
        "{}\nprovider:\n  select: local\nlocal:\n  base_url: \"{}\"\n  rerank_base_url: \"{}\"\n  dim: 3\n  db_path: \"{}\"\n",
        sample.replace("port: 58080", &format!("port: {port}")),
        stub_url.as_str().trim_end_matches('/'),
        stub_url.as_str().trim_end_matches('/'),
        env.db.display()
    );
    fs::write(home.join(".doc-db/doc-db.yaml"), yaml).unwrap();
    let (home_value, port_value, db_value) = (
        home.to_str().unwrap().to_owned(),
        port.to_string(),
        env.db.to_str().unwrap().to_owned(),
    );
    tokio::task::spawn_blocking(move || {
        run_child(
            "tests::coverage3::child_startup",
            "gc03",
            &[
                ("HOME", home_value.as_str()),
                ("DOCDB_STARTUP_PORT", port_value.as_str()),
                ("DOCDB_STARTUP_DB", db_value.as_str()),
            ],
            &["OPENAI_API_DOCDB_KEY", "OPENAI_API_KEY"],
        )
    })
    .await
    .unwrap();
    stub_task.abort();
    assert_eq!(
        env.records_with("b body"),
        0,
        "期限切れの record が回収されていない"
    );
    assert_eq!(env.count("SELECT COUNT(*) FROM pending_deletions"), 0);
    env.finish().await;
}
