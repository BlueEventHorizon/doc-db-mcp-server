//! APP-004 / DES-004（ローカル推論）の要件を確かめるテスト。
//! ローカル推論サーバーは、loopback に立てる axum の stub で置き換える。

use super::*;
use crate::{
    config::{Select, local_db_path},
    network::{self, Inference, Provider},
    search::{self, Mode},
    store,
};
use std::sync::Mutex;

use super::spec::{child_case, chunk, paths_of, run_child};

type Seen = Arc<Mutex<Vec<(String, Option<String>, Value)>>>;

fn base_config() -> Config {
    let mut cfg =
        Config::parse(include_bytes!("../../doc-db.yaml.example"), Path::new("/")).unwrap();
    cfg.embedding.dim = 3;
    cfg.local.dim = 3;
    cfg.local.batch_size = 2;
    cfg.provider.probe_timeout_seconds = 2;
    cfg
}

/// ローカル推論サーバーの stub。`/v1/embeddings` は入力ごとに `vector` を返し、`/rerank` は `scores` を返す。
/// 受けた要求（パス・Authorization・本文）を `seen` に記録する。
async fn local_stub(vector: [f32; 3], rerank: Option<Value>, seen: Seen) -> (Url, JoinHandle<()>) {
    let (embed_seen, rerank_seen) = (seen.clone(), seen);
    let mut app = Router::new().route(
        "/v1/embeddings",
        post(move |headers: axum::http::HeaderMap, body: Bytes| {
            let seen = embed_seen.clone();
            async move {
                let body: Value = serde_json::from_slice(&body).unwrap();
                let count = body["input"].as_array().unwrap().len();
                seen.lock().unwrap().push((
                    "/v1/embeddings".to_owned(),
                    headers
                        .get("authorization")
                        .map(|value| value.to_str().unwrap().to_owned()),
                    body,
                ));
                let data: Vec<_> = (0..count)
                    .map(|index| json!({"index": index, "embedding": vector}))
                    .collect();
                json!({"data": data}).to_string()
            }
        }),
    );
    if let Some(reply) = rerank {
        app = app.route(
            "/rerank",
            post(move |body: Bytes| {
                let seen = rerank_seen.clone();
                let reply = reply.clone();
                async move {
                    let body: Value = serde_json::from_slice(&body).unwrap();
                    let count = body["texts"].as_array().unwrap().len();
                    seen.lock().unwrap().push(("/rerank".to_owned(), None, body));
                    // `reply` が配列ならそのまま、数値なら件数分の点（index の降順の点）を返す。
                    match reply {
                        Value::Array(_) => reply.to_string(),
                        _ => {
                            let rows: Vec<_> = (0..count)
                                .map(|index| json!({"index": index, "score": 1.0 / (index as f64 + 1.0)}))
                                .collect();
                            json!(rows).to_string()
                        }
                    }
                }
            }),
        );
    }
    bind(app).await
}

fn point_local_at(cfg: &mut Config, url: &Url) {
    let base = url.as_str().trim_end_matches('/').to_owned();
    cfg.local.base_url = base.clone();
    cfg.local.rerank_base_url = Some(base);
}

/// EMB-403・SEC-403（DES-004 §6.2・M-3）: local の Embedding（`Embedder::Local`）は、文書と検索の文に
/// 別々の接頭辞を付け、`Authorization` を送らない（API キーを持たない）。
#[tokio::test]
async fn local_embedding_adds_purpose_prefixes_and_sends_no_credentials() {
    let seen: Seen = Arc::default();
    let (url, task) = local_stub([1.0, 0.0, 0.0], None, seen.clone()).await;
    let mut cfg = base_config();
    point_local_at(&mut cfg, &url);
    let api = Inference::mock_local(&cfg).unwrap();
    let documents = api.embed_documents(&["本文"]).await;
    assert!(documents.error.is_none() && documents.failed.is_empty());
    api.embed_query("質問").await.unwrap();
    task.abort();
    let seen = seen.lock().unwrap();
    assert_eq!(seen[0].2["input"], json!(["検索文書: 本文"]));
    assert_eq!(seen[1].2["input"], json!(["検索クエリ: 質問"]));
    assert!(
        seen.iter()
            .all(|(_, authorization, _)| authorization.is_none())
    );
}

/// RR-401・RR-403・RR-404: cross-encoder の Rerank は、1 回の上限ずつ送り、位置を戻して合わせる。
/// 範囲外の点・不正な index は捨てて、識別子を dropped に入れる。
#[tokio::test]
async fn local_rerank_splits_batches_and_drops_invalid_rows() {
    let seen: Seen = Arc::default();
    // stub は、どの要求にも同じ 3 行を返す。
    // 1 回目（2 件、位置 0〜1）: index 0 は 0.9、index 1 は範囲外の点（1.5）、index 5 は範囲外の index（位置 5）。
    // 2 回目（1 件、位置 2）: index 0 は 0.9、index 1・5 は範囲外の index（位置 3・7）。
    let reply =
        json!([{"index": 0, "score": 0.9}, {"index": 1, "score": 1.5}, {"index": 5, "score": 0.1}]);
    let (url, task) = local_stub([1.0, 0.0, 0.0], Some(reply), seen.clone()).await;
    let mut cfg = base_config();
    point_local_at(&mut cfg, &url);
    let api = Inference::mock_local(&cfg).unwrap();
    let chunks = vec![
        chunk("a.md", "a", [1.0, 0.0, 0.0]),
        chunk("b.md", "b", [1.0, 0.0, 0.0]),
        chunk("c.md", "c", [1.0, 0.0, 0.0]),
    ];
    let outcome = api.rerank("q", &chunks, &[0, 1, 2]).await.unwrap();
    task.abort();
    let rerank_calls: Vec<_> = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|(path, _, _)| path == "/rerank")
        .map(|(_, _, body)| body["texts"].as_array().unwrap().len())
        .collect();
    assert_eq!(rerank_calls, vec![2, 1], "batch_size（2）ずつ送る");
    assert_eq!(outcome.scores, vec![Some(0.9), None, Some(0.9)]);
    // 範囲外の点（位置 1。点も得られない）と、範囲外の index を位置に戻した識別子（3・5・7）を、すべて記録する。
    assert_eq!(outcome.dropped, vec!["1", "3", "5", "7"]);
}

/// RR-405: openai の Rerank が失敗し、ローカルの Rerank の接続先を明示していれば、ローカルで並べ、警告を付ける。
#[tokio::test]
async fn openai_rerank_failure_falls_back_to_explicit_local_rerank() {
    let seen: Seen = Arc::default();
    let (local_url, local_task) = local_stub([1.0, 0.0, 0.0], Some(json!(1)), seen.clone()).await;
    // OpenAI の mock: Embedding は返すが、chat/completions は 500。
    let openai = Router::new()
        .route(
            "/embeddings",
            post(|| async { json!({"data": [{"index": 0, "embedding": [1, 0, 0]}]}).to_string() }),
        )
        .route(
            "/chat/completions",
            post(|| async { (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "boom") }),
        );
    let (openai_url, openai_task) = bind(openai).await;
    let mut cfg = base_config();
    point_local_at(&mut cfg, &local_url);
    let api = Inference::mock(&cfg, openai_url).unwrap();
    let chunks = vec![chunk("a.md", "needle", [1.0, 0.0, 0.0])];
    let request = search::Query {
        text: "needle".to_owned(),
        mode: Mode::Rerank,
        top: 10,
        literals: Vec::new(),
        lexical_fallback: false,
    };
    let result =
        serde_json::to_value(search::run(chunks, request, &cfg.bm25, &api).await.unwrap()).unwrap();
    local_task.abort();
    openai_task.abort();
    let warnings = result["warnings"].to_string();
    assert!(warnings.contains("rerank fell back to local"), "{warnings}");
    assert!(
        seen.lock()
            .unwrap()
            .iter()
            .any(|(path, _, _)| path == "/rerank")
    );
}

/// RR-402（主）・RR-405（DES-004 §4.2・§6.5・M-5）: openai の LLM の Rerank が失敗し、明示した予備の cross-encoder も
/// 失敗したときは、検索をエラーにせず、Rerank をスキップして合算した順序のまま返し、`warnings` に
/// `rerank failed, kept merged order` と、主の原因（HTTP 500）と予備の原因（HTTP 404）の両方を記録する。
/// 検出できる破り方: 予備の失敗を検索のエラーにする、予備の失敗で warnings を出さない・予備で並べたと記録する、
/// 予備の原因を落とす（最外の文脈だけを出す）、合算した順序を崩す。
#[tokio::test]
async fn openai_and_explicit_local_rerank_both_failing_keeps_merged_order_with_both_causes() {
    let seen: Seen = Arc::default();
    // `/rerank` の経路を持たない stub（予備の Rerank の要求は HTTP 404 で失敗する）。
    let (local_url, local_task) = local_stub([1.0, 0.0, 0.0], None, seen.clone()).await;
    let openai = Router::new()
        .route(
            "/embeddings",
            post(|| async { json!({"data": [{"index": 0, "embedding": [1, 0, 0]}]}).to_string() }),
        )
        .route(
            "/chat/completions",
            post(|| async { (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "boom") }),
        );
    let (openai_url, openai_task) = bind(openai).await;
    let mut cfg = base_config();
    point_local_at(&mut cfg, &local_url);
    assert!(cfg.local.rerank_base_url.is_some(), "予備を明示している");
    let api = Inference::mock(&cfg, openai_url).unwrap();
    let chunks = || {
        vec![
            chunk("a.md", "needle alpha", [1.0, 0.0, 0.0]),
            chunk("b.md", "needle", [0.0, 1.0, 0.0]),
            chunk("c.md", "other", [0.0, 0.0, 1.0]),
        ]
    };
    let query = |mode| search::Query {
        text: "needle".to_owned(),
        mode,
        top: 10,
        literals: Vec::new(),
        lexical_fallback: false,
    };
    let paths = |result: &Value| -> Vec<String> {
        result["results"]
            .as_array()
            .unwrap_or_else(|| panic!("results が無い: {result}"))
            .iter()
            .map(|hit| hit["path"].to_string())
            .collect()
    };
    let merged = serde_json::to_value(
        search::run(chunks(), query(Mode::All), &cfg.bm25, &api)
            .await
            .unwrap(),
    )
    .unwrap();
    let result = serde_json::to_value(
        search::run(chunks(), query(Mode::Rerank), &cfg.bm25, &api)
            .await
            .unwrap_or_else(|error| panic!("予備も失敗したときに検索がエラーになった: {error:#}")),
    )
    .unwrap();
    local_task.abort();
    openai_task.abort();
    let warnings = result["warnings"].to_string();
    assert!(
        warnings.contains("rerank failed, kept merged order"),
        "{warnings}"
    );
    assert!(warnings.contains("HTTP 500"), "主の原因: {warnings}");
    // 予備を試したことは、予備の原因（HTTP 404）が出ていることで分かる（経路の無い要求は seen に残らない）。
    assert!(warnings.contains("HTTP 404"), "予備の原因: {warnings}");
    assert!(!warnings.contains("fell back"), "{warnings}");
    assert_eq!(paths(&result), paths(&merged), "合算した順序のまま");
}

/// CFG-405: ローカルの Rerank の接続先を明示していなければ、openai の Rerank の失敗で予備へ切り替えない（RR-402）。
#[tokio::test]
async fn openai_rerank_failure_without_explicit_local_rerank_keeps_merged_order() {
    let openai = Router::new()
        .route(
            "/embeddings",
            post(|| async { json!({"data": [{"index": 0, "embedding": [1, 0, 0]}]}).to_string() }),
        )
        .route(
            "/chat/completions",
            post(|| async { (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "boom") }),
        );
    let (openai_url, task) = bind(openai).await;
    let cfg = base_config();
    assert!(cfg.local.rerank_base_url.is_none());
    let api = Inference::mock(&cfg, openai_url).unwrap();
    let request = search::Query {
        text: "needle".to_owned(),
        mode: Mode::Rerank,
        top: 10,
        literals: Vec::new(),
        lexical_fallback: false,
    };
    let result = serde_json::to_value(
        search::run(
            vec![chunk("a.md", "needle", [1.0, 0.0, 0.0])],
            request,
            &cfg.bm25,
            &api,
        )
        .await
        .unwrap(),
    )
    .unwrap();
    task.abort();
    let warnings = result["warnings"].to_string();
    assert!(
        warnings.contains("rerank failed, kept merged order"),
        "{warnings}"
    );
    assert!(!warnings.contains("fell back"), "{warnings}");
}

/// PRV-01〜04: provider の決め方。
#[tokio::test]
async fn provider_selection_follows_the_documented_rules() {
    let seen: Seen = Arc::default();
    let (local_url, local_task) = local_stub([1.0, 0.0, 0.0], Some(json!(1)), seen).await;
    let healthy = Router::new().route(
        "/embeddings",
        post(|| async { json!({"data": [{"index": 0, "embedding": [0, 1, 0]}]}).to_string() }),
    );
    let (healthy_url, healthy_task) = bind(healthy).await;
    let broken = Router::new().route(
        "/embeddings",
        post(|| async { (axum::http::StatusCode::UNAUTHORIZED, "no") }),
    );
    let (broken_url, broken_task) = bind(broken).await;
    let mut cfg = base_config();
    point_local_at(&mut cfg, &local_url);
    let key = || Some("test-credential".to_owned());

    // auto・キーなし → local（理由 no_api_key）。
    cfg.provider.select = Select::Auto;
    let chosen = network::select_with(&cfg, None, healthy_url.clone())
        .await
        .unwrap();
    assert_eq!(chosen.inference.provider(), Provider::Local);
    assert_eq!(chosen.inference.reason(), "no_api_key");
    assert!(!chosen.inference.switched());

    // auto・キーあり・合格 → openai。
    let chosen = network::select_with(&cfg, key(), healthy_url.clone())
        .await
        .unwrap();
    assert_eq!(chosen.inference.provider(), Provider::Openai);
    assert_eq!(chosen.fingerprint, vec![0.0, 1.0, 0.0]);

    // auto・キーあり・不合格 → local（切り替え。理由に原因）。
    let chosen = network::select_with(&cfg, key(), broken_url.clone())
        .await
        .unwrap();
    assert_eq!(chosen.inference.provider(), Provider::Local);
    assert!(chosen.inference.switched());
    assert!(
        chosen.inference.reason().starts_with("probe_failed"),
        "{}",
        chosen.inference.reason()
    );

    // openai を明示・不合格 → 切り替えずにエラー（PRV-04）。
    cfg.provider.select = Select::Openai;
    let error = network::select_with(&cfg, key(), broken_url.clone())
        .await
        .err()
        .expect("切り替えてしまった");
    assert!(
        format!("{error:#}").contains("OpenAI の動作テスト"),
        "{error:#}"
    );

    // local を明示・接続できない → エラー（エラーケース）。
    local_task.abort();
    let _ = local_task.await;
    cfg.provider.select = Select::Local;
    let error = network::select_with(&cfg, key(), healthy_url.clone())
        .await
        .err()
        .expect("起動できてしまった");
    assert!(
        format!("{error:#}").contains("ローカル推論サーバー"),
        "{error:#}"
    );
    healthy_task.abort();
    broken_task.abort();
}

/// SEC-401: 接続先は loopback に限る。IP の literal は設定の読み込みで、名前は解決した結果で確かめる。
#[tokio::test]
async fn local_endpoints_must_be_loopback() {
    let yaml = include_str!("../../doc-db.yaml.example");
    // 同梱の設定サンプルの `local.base_url` の行を置き換える（サンプルには `local` の節があるので、節を書き足すと
    // 同じキーが 2 つになる）。
    let sample_line = "  base_url: \"http://127.0.0.1:8080\"";
    assert_eq!(
        yaml.matches(sample_line).count(),
        1,
        "設定のサンプルに local.base_url の行が 1 つある"
    );
    let with_base_url =
        |url: &str| yaml.replacen(sample_line, &format!("  base_url: \"{url}\""), 1);
    for url in [
        "http://10.0.0.1:8080",
        "http://192.168.1.2:8080",
        "https://127.0.0.1:8080",
        "http://user:pw@127.0.0.1:8080",
    ] {
        let mutated = with_base_url(url);
        assert!(
            Config::parse(mutated.as_bytes(), Path::new("/")).is_err(),
            "{url} は拒否されるはず"
        );
    }
    for url in [
        "http://127.0.0.1:8080",
        "http://[::1]:8080",
        "http://localhost:8080",
    ] {
        let mutated = with_base_url(url);
        let cfg = Config::parse(mutated.as_bytes(), Path::new("/"))
            .unwrap_or_else(|error| panic!("{url} は受理されるはず: {error:#}"));
        assert_eq!(cfg.local.base_url, url, "置き換えた接続先が読まれている");
    }
    assert!(
        network::check_loopback("http://localhost:8080")
            .await
            .is_ok()
    );
    assert!(
        network::check_loopback("http://example.com:8080")
            .await
            .is_err()
    );
}

/// PDB-01・PDB-02: local の DB は、既定で openai の DB の拡張子の前に `.local` を入れた別のファイル。
#[test]
fn local_db_path_is_a_separate_file_next_to_the_openai_db() {
    assert_eq!(
        local_db_path("/home/u/.doc-db/docdb.sqlite"),
        "/home/u/.doc-db/docdb.local.sqlite"
    );
    assert_eq!(local_db_path("/home/u/db"), "/home/u/db.local");
    let cfg = Config::parse(
        include_bytes!("../../doc-db.yaml.example"),
        Path::new("/home/u"),
    )
    .unwrap();
    assert_eq!(cfg.local.db_path, "/home/u/.doc-db/docdb.local.sqlite");
    assert_ne!(cfg.local.db_path, cfg.server.db_path);
}

/// EMB-404・EMB-406・EMB-407: 記録が無ければ記録し、記録と設定、または指紋が違えば起動を中止する。
#[test]
fn model_identity_is_recorded_then_enforced() {
    let mut db = Connection::open_in_memory().unwrap();
    db.execute_batch(include_str!("../schema.sql")).unwrap();
    let identity = |model: &str| {
        vec![
            ("provider", "local".to_owned()),
            ("model", model.to_owned()),
            ("revision", "r1".to_owned()),
            ("dim", "3".to_owned()),
            ("query_prefix", "q: ".to_owned()),
            ("document_prefix", "d: ".to_owned()),
        ]
    };
    assert!(store::verify_or_record_identity(&mut db, &identity("m"), &[1.0, 0.0, 0.0]).unwrap());
    // 同じ設定・誤差の範囲の指紋は通る。
    assert!(
        !store::verify_or_record_identity(&mut db, &identity("m"), &[1.0, 0.001, 0.0]).unwrap()
    );
    // 設定のモデルが違う。
    let error = store::verify_or_record_identity(&mut db, &identity("other"), &[1.0, 0.0, 0.0])
        .unwrap_err();
    assert!(format!("{error:#}").contains("model"), "{error:#}");
    // 同じ名前で別のモデル（指紋が違う）。
    let error =
        store::verify_or_record_identity(&mut db, &identity("m"), &[0.0, 1.0, 0.0]).unwrap_err();
    assert!(format!("{error:#}").contains("指紋"), "{error:#}");
}

#[test]
fn invalid_fingerprint_is_not_recorded_on_first_start() {
    let mut db = Connection::open_in_memory().unwrap();
    db.execute_batch(include_str!("../schema.sql")).unwrap();
    let identity = [("model", "m".to_owned())];
    for fingerprint in [&[][..], &[0.0, -0.0], &[1.0, f32::NAN]] {
        assert!(store::verify_or_record_identity(&mut db, &identity, fingerprint).is_err());
        let rows: i64 = db
            .query_row("SELECT count(*) FROM model_identity", [], |row| row.get(0))
            .unwrap();
        assert_eq!(rows, 0);
    }
    assert!(store::verify_or_record_identity(&mut db, &identity, &[1.0, 0.0]).unwrap());
}

/// EMB-406・DES-004 §6.4: 指紋の許容差は 0.999 で確定した（TBD-403）。記録した指紋とのコサイン類似度が
/// 0.999 のすぐ上なら一致とし、すぐ下なら起動を中止する。定数の値や比較の向きが変わると失敗する。
#[test]
fn fingerprint_tolerance_boundary_is_0_999() {
    assert_eq!(store::FINGERPRINT_MIN_SIMILARITY, 0.999);
    let identity = vec![
        ("provider", "local".to_owned()),
        ("model", "m".to_owned()),
        ("revision", "r1".to_owned()),
        ("dim", "3".to_owned()),
        ("query_prefix", "q: ".to_owned()),
        ("document_prefix", "d: ".to_owned()),
    ];
    // 記録 [1, 0, 0] とのコサイン類似度が cos θ になる単位ベクトル。
    let at = |similarity: f64| {
        let angle = similarity.acos();
        [angle.cos() as f32, angle.sin() as f32, 0.0]
    };
    let mut db = Connection::open_in_memory().unwrap();
    db.execute_batch(include_str!("../schema.sql")).unwrap();
    assert!(store::verify_or_record_identity(&mut db, &identity, &[1.0, 0.0, 0.0]).unwrap());
    // すぐ上: 一致（記録し直さない）。
    assert!(!store::verify_or_record_identity(&mut db, &identity, &at(0.9995)).unwrap());
    // すぐ下: 起動を中止する。
    let error = store::verify_or_record_identity(&mut db, &identity, &at(0.9985)).unwrap_err();
    assert!(format!("{error:#}").contains("指紋"), "{error:#}");
}

/// PRV-07・CMP-401: 検索の結果に、使った provider を付ける。
#[tokio::test]
async fn query_result_reports_the_provider() {
    let seen: Seen = Arc::default();
    let (url, task) = local_stub([1.0, 0.0, 0.0], None, seen).await;
    let mut cfg = base_config();
    point_local_at(&mut cfg, &url);
    let api = Inference::mock_local(&cfg).unwrap();
    let workspace = Workspace::new();
    // DES-004 M-19: local は local.db_path を開く。利用者の場所に DB を作らないよう、一時のディレクトリに向ける。
    cfg.local.db_path = workspace
        .0
        .join("docdb.local.sqlite")
        .to_string_lossy()
        .into_owned();
    let server = Server::with_inference(cfg, api).unwrap();
    let (mcp_url, mcp_task) = bind(router(server, StreamableHttpServerConfig::default())).await;
    let mut mcp = Mcp {
        client: Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(8))
            .build()
            .unwrap(),
        url: mcp_url.join("mcp").unwrap(),
        id: 0,
        session: None,
    };
    let response = mcp
        .post("initialize", json!({"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"test","version":"1"}}))
        .await;
    mcp.session = response
        .headers()
        .get("Mcp-Session-Id")
        .map(|header| header.to_str().unwrap().to_owned());
    mcp_body(response).await;
    mcp.post("notifications/initialized", Value::Null).await;
    mcp.tool(
        "upsert_documents",
        json!({"key": "k", "series": "main", "documents": [{"path": "a.md", "content": "# A\nneedle"}]}),
    )
    .await;
    let result = mcp
        .tool(
            "query",
            json!({"key": "k", "series": "main", "query": "needle"}),
        )
        .await;
    task.abort();
    mcp_task.abort();
    assert_eq!(result["provider"], "local", "{result}");
}

/// OpenAI の mock。`healthy` なら動作テストに合格する 3 次元の Embedding を、そうでなければ HTTP 401 を返す。
async fn openai_stub(healthy: bool) -> (Url, JoinHandle<()>) {
    let app = if healthy {
        Router::new().route(
            "/embeddings",
            post(|| async { json!({"data": [{"index": 0, "embedding": [0, 1, 0]}]}).to_string() }),
        )
    } else {
        Router::new().route(
            "/embeddings",
            post(|| async { (axum::http::StatusCode::UNAUTHORIZED, "no") }),
        )
    };
    bind(app).await
}

#[tokio::test]
async fn auto_switches_to_local_when_openai_probe_cannot_produce_a_fingerprint() {
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let observed = attempts.clone();
    let (openai_url, openai_task) = bind(Router::new().route(
        "/embeddings",
        post(move || async move {
            observed.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            json!({"data": [{"index": 0, "embedding": [0, 0, 0]}]}).to_string()
        }),
    ))
    .await;
    let (local_url, local_task) = local_stub([1.0, 0.0, 0.0], None, Arc::default()).await;
    let mut cfg = base_config();
    cfg.provider.select = Select::Auto;
    point_local_at(&mut cfg, &local_url);
    let selected = network::select_with(&cfg, Some("test-credential".to_owned()), openai_url)
        .await
        .unwrap();
    assert_eq!(selected.inference.provider(), Provider::Local);
    assert!(selected.inference.reason().contains("ゼロベクトル"));
    assert_eq!(attempts.load(std::sync::atomic::Ordering::Relaxed), 3);
    openai_task.abort();
    local_task.abort();
}

/// SEC-401（DES-004 M-7）: 名前を解決したアドレスの並びは、1 つ以上あり、すべて loopback のときだけ合格する。
/// 起動時の検査（check_loopback）と接続時の解決（LoopbackDns）が使う判定を、外部の DNS に依存せずに確かめる。
#[test]
fn resolved_addresses_pass_only_when_all_are_loopback() {
    let addresses = |list: &[&str]| -> Vec<std::net::SocketAddr> {
        list.iter()
            .map(|address| address.parse().unwrap())
            .collect()
    };
    assert!(network::all_loopback(&addresses(&["127.0.0.1:8081"])));
    assert!(network::all_loopback(&addresses(&[
        "127.0.0.1:8081",
        "[::1]:8081"
    ])));
    assert!(!network::all_loopback(&[]), "解決結果が空なら不合格");
    assert!(
        !network::all_loopback(&addresses(&["127.0.0.1:8081", "10.0.0.1:8081"])),
        "1 つでも loopback 以外があれば不合格"
    );
    assert!(!network::all_loopback(&addresses(&[
        "[::1]:8081",
        "[2001:db8::1]:8081"
    ])));
    assert!(!network::all_loopback(&addresses(&["192.168.1.2:8081"])));
}

/// SEC-401（DES-004 M-7）: 名前は、解決した結果が loopback 以外を含めば、起動時の検査で不合格になる。
/// 名前の解決を差し替え、外部の DNS に頼らずに「解決できた上で loopback 以外だった」場合を確かめる
/// （DNS を引けない環境で「解決できない」に置き換わって成功してしまわないように）。
#[tokio::test]
async fn names_resolving_to_non_loopback_addresses_fail_the_startup_check() {
    let resolve_to = |ips: Vec<&'static str>| {
        move |_host: String, port: u16| async move {
            Ok(ips
                .iter()
                .map(|ip| std::net::SocketAddr::new(ip.parse().unwrap(), port))
                .collect())
        }
    };
    for ips in [vec!["10.0.0.1"], vec!["127.0.0.1", "10.0.0.1"], vec![]] {
        let error =
            network::check_loopback_with("http://rerank.example:8081", resolve_to(ips.clone()))
                .await
                .err()
                .unwrap_or_else(|| panic!("{ips:?} に解決される名前で合格してしまった"));
        assert!(
            format!("{error:#}").contains("rerank.example は loopback 以外に解決されます"),
            "{ips:?}: {error:#}"
        );
    }
    network::check_loopback_with(
        "http://rerank.example:8081",
        resolve_to(vec!["127.0.0.1", "::1"]),
    )
    .await
    .expect("すべて loopback に解決される名前は合格する");
}

/// S1e（SEC-401・RR-405・CFG-405）: openai の経路（明示、または auto で合格）で、予備の Rerank の接続先
/// （local.rerank_base_url）を明示し、それが loopback でなければ、動作テストに合格しても起動を中止する。
/// 設定の読み込み（IP の literal の検査）を経ずに値を入れ、起動時の検査が openai の経路で呼ばれることを確かめる。
#[tokio::test]
async fn openai_with_explicit_non_loopback_rerank_url_aborts_startup() {
    let (openai_url, task) = openai_stub(true).await;
    let mut cfg = base_config();
    let key = || Some("test-credential".to_owned());
    // IP の literal（形の検査で不合格）と、名前（解決して検査する。既存の local_endpoints_must_be_loopback と
    // 同じ example.com。DNS を引けない環境でも「名前を解決できません」で中止するので、結果は環境によらない）。
    for (url, host) in [
        ("http://10.0.0.1:8081", "10.0.0.1"),
        ("http://example.com:8081", "example.com"),
    ] {
        cfg.local.rerank_base_url = Some(url.to_owned());
        for select in [Select::Openai, Select::Auto] {
            cfg.provider.select = select;
            let error = network::select_with(&cfg, key(), openai_url.clone())
                .await
                .err()
                .unwrap_or_else(|| {
                    panic!("{url} {select:?}: loopback でない予備の接続先で起動できてしまった")
                });
            let message = format!("{error:#}");
            assert!(
                message.contains(host) && message.contains("loopback に限ります"),
                "{url} {select:?}: {message}"
            );
        }
    }
    // 対照: 予備の接続先が loopback（IP の literal と、解決すると loopback になる名前）なら起動できる。
    for url in ["http://127.0.0.1:8081", "http://localhost:8081"] {
        cfg.local.rerank_base_url = Some(url.to_owned());
        for select in [Select::Openai, Select::Auto] {
            cfg.provider.select = select;
            let chosen = network::select_with(&cfg, key(), openai_url.clone())
                .await
                .unwrap_or_else(|error| panic!("{url} {select:?}: {error:#}"));
            assert_eq!(chosen.inference.provider(), Provider::Openai);
        }
    }
    task.abort();
}

/// CFG-405・RR-405: local.rerank_base_url を明示しない openai の起動では、予備の cross-encoder を作らないので、
/// Rerank の接続先を検査しない（検査の対象が無い）。local の接続先が loopback でない値でも、openai の経路では
/// local の接続先を検査せずに起動できる。
#[tokio::test]
async fn openai_without_explicit_rerank_url_skips_the_rerank_check() {
    let mut cfg = base_config();
    assert!(cfg.local.rerank_base_url.is_none());
    assert_eq!(network::openai_rerank_check_target(&cfg), None);
    cfg.local.rerank_base_url = Some("http://127.0.0.1:9".to_owned());
    assert_eq!(
        network::openai_rerank_check_target(&cfg),
        Some("http://127.0.0.1:9")
    );
    cfg.local.rerank_base_url = None;

    let (openai_url, task) = openai_stub(true).await;
    // 検査されれば不合格になる値（設定の読み込みを経ずに入れる）。
    cfg.local.base_url = "http://10.0.0.1:8080".to_owned();
    for select in [Select::Openai, Select::Auto] {
        cfg.provider.select = select;
        let chosen =
            network::select_with(&cfg, Some("test-credential".to_owned()), openai_url.clone())
                .await
                .unwrap_or_else(|error| panic!("{select:?}: {error:#}"));
        assert_eq!(chosen.inference.provider(), Provider::Openai);
    }
    task.abort();
}

/// PRV-02・PRV-06（DES-004 §6.3）: auto で OpenAI の動作テストが不合格になり、local にも接続できないとき、
/// 起動を中止する報告に、OpenAI の原因と local の原因の両方を並べる。
#[tokio::test]
async fn auto_reports_both_causes_when_openai_and_local_both_fail() {
    let (openai_url, task) = openai_stub(false).await;
    // 接続できない local: 空いた loopback の port を取り、閉じてから使う。
    let closed = {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        listener.local_addr().unwrap()
    };
    let mut cfg = base_config();
    cfg.local.base_url = format!("http://{closed}");
    cfg.provider.select = Select::Auto;
    let error = network::select_with(&cfg, Some("test-credential".to_owned()), openai_url)
        .await
        .err()
        .expect("OpenAI も local も使えないのに起動できてしまった");
    task.abort();
    let message = format!("{error:#}");
    assert!(
        message.contains("OpenAI の原因") && message.contains("HTTP 401"),
        "OpenAI の原因が無い: {message}"
    );
    assert!(
        message.contains(&format!(
            "ローカル推論サーバー（http://{closed}）に接続できない"
        )),
        "local の原因が無い: {message}"
    );
}

/// 動作テストに不合格になる local の stub（`/v1/embeddings` は `delay` だけ待って `body` を返す）に対して、
/// local を明示して起動する。エラーの文・受けた要求の回数・かかった時間を返す。
/// 動作テストの制限時間は 1 秒、Embedding の制限時間は 60 秒（別の値であることを確かめるため）。
async fn failing_probe(body: String, delay: Duration) -> (String, usize, Duration) {
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let app = Router::new().route(
        "/v1/embeddings",
        post(move || {
            let counter = counter.clone();
            let body = body.clone();
            async move {
                counter.fetch_add(1, Ordering::SeqCst);
                sleep(delay).await;
                body
            }
        }),
    );
    let (url, task) = bind(app).await;
    let mut cfg = base_config();
    cfg.local.base_url = url.as_str().trim_end_matches('/').to_owned();
    cfg.local.timeout_seconds = 60;
    cfg.provider.probe_timeout_seconds = 1;
    cfg.provider.select = Select::Local;
    let started = std::time::Instant::now();
    let error = network::select_with(&cfg, None, Url::parse("http://127.0.0.1:9/").unwrap())
        .await
        .err()
        .expect("動作テストに合格してしまった");
    let elapsed = started.elapsed();
    task.abort();
    (format!("{error:#}"), calls.load(Ordering::SeqCst), elapsed)
}

/// PRV-03（DES-004 §6.3・M-2）: 次元数が設定と違うベクトルを返すと、動作テストは不合格。
/// 失敗は 3 回試し、間に 1 秒・2 秒待つ（合計 3 秒以上）。
#[tokio::test]
async fn probe_fails_on_dimension_mismatch_after_three_attempts() {
    let body = json!({"data": [{"index": 0, "embedding": [1, 0, 0, 0]}]}).to_string();
    let (message, calls, elapsed) = failing_probe(body, Duration::ZERO).await;
    assert!(message.contains("値または次元数が不正です"), "{message}");
    assert_eq!(calls, 3, "3 回試す");
    assert!(
        elapsed >= Duration::from_secs(3),
        "1 秒・2 秒の待ち: {elapsed:?}"
    );
}

/// PRV-03（DES-004 §6.3・M-2）: 有限でない値を返すと、動作テストは不合格。
/// JSON は無限大・NaN を表せないので、f32 の範囲を超える数（1e39）を返す。f32 へ読むと無限大になる。
#[tokio::test]
async fn probe_fails_on_non_finite_values_after_three_attempts() {
    assert!(
        serde_json::from_str::<f32>("1e39").unwrap().is_infinite(),
        "1e39 は f32 では無限大として読まれる（この手段の前提）"
    );
    let body = json!({"data": [{"index": 0, "embedding": [1e39, 0, 0]}]}).to_string();
    let (message, calls, elapsed) = failing_probe(body, Duration::ZERO).await;
    assert!(message.contains("値または次元数が不正です"), "{message}");
    assert_eq!(calls, 3, "3 回試す");
    assert!(
        elapsed >= Duration::from_secs(3),
        "1 秒・2 秒の待ち: {elapsed:?}"
    );
}

/// PRV-03（DES-004 §6.3・M-2）: 制限時間（provider.probe_timeout_seconds = 1 秒）内に返らなければ、動作テストは不合格。
/// Embedding の制限時間（60 秒）ではなく、動作テストの制限時間が効く。stub は 5 秒待ってから正しい値を返すので、
/// 動作テストの制限時間が効かなければ 1 回目が成功して動作テストに合格してしまい、このテストは失敗する。
#[tokio::test]
async fn probe_fails_on_timeout_using_the_probe_timeout() {
    let body = json!({"data": [{"index": 0, "embedding": [1, 0, 0]}]}).to_string();
    let (message, calls, elapsed) = failing_probe(body, Duration::from_secs(5)).await;
    assert_eq!(calls, 3, "3 回試す: {message}");
    assert!(
        elapsed >= Duration::from_secs(3) && elapsed < Duration::from_secs(10),
        "1 回 1 秒の制限 × 3 回と、1 秒・2 秒の待ち: {elapsed:?} {message}"
    );
}

/// 文書の Embedding の stub。入力ごとに、1 つ目の成分を入力の文字数にしたベクトルを返す（順序を確かめるため）。
/// `fail` を含む入力がある要求には HTTP 500 を返す。受けた要求ごとの入力の並びを `requests` に記録する。
async fn length_stub(
    fail: &'static str,
    requests: Arc<Mutex<Vec<Vec<String>>>>,
) -> (Url, JoinHandle<()>) {
    let app = Router::new().route(
        "/v1/embeddings",
        post(move |body: Bytes| {
            let requests = requests.clone();
            async move {
                let body: Value = serde_json::from_slice(&body).unwrap();
                let input: Vec<String> = body["input"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|text| text.as_str().unwrap().to_owned())
                    .collect();
                requests.lock().unwrap().push(input.clone());
                if input.iter().any(|text| text.contains(fail)) {
                    return (
                        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                        "boom".to_owned(),
                    );
                }
                let data: Vec<_> = input
                    .iter()
                    .enumerate()
                    .map(|(index, text)| {
                        json!({"index": index, "embedding": [text.chars().count() as f32, 1.0, 0.0]})
                    })
                    .collect();
                (axum::http::StatusCode::OK, json!({"data": data}).to_string())
            }
        }),
    );
    bind(app).await
}

/// EMB-405・PRV-05（DES-004 M-12・M-17）: 文書の Embedding は、推論窓口が batch_size（2）件以下の組に分けて送り、
/// 結果は入力と同じ順に並ぶ（5 件 → 要求 3 回・各 2 件以下）。
#[tokio::test]
async fn embed_documents_splits_by_batch_size_and_keeps_the_input_order() {
    let requests: Arc<Mutex<Vec<Vec<String>>>> = Arc::default();
    let (url, task) = length_stub("FAIL", requests.clone()).await;
    let mut cfg = base_config();
    point_local_at(&mut cfg, &url);
    let prefix = cfg.local.document_prefix.chars().count();
    let api = Inference::mock_local(&cfg).unwrap();
    let texts = ["1", "22", "333", "4444", "55555"];
    let result = api.embed_documents(&texts).await;
    task.abort();
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 3, "{requests:?}");
    assert!(
        requests.iter().all(|input| input.len() <= 2),
        "{requests:?}"
    );
    let sent: Vec<String> = requests.iter().flatten().cloned().collect();
    let expected: Vec<String> = texts
        .iter()
        .map(|text| format!("{}{text}", cfg.local.document_prefix))
        .collect();
    assert_eq!(sent, expected, "組を順に並べると元の並びになる");
    assert!(result.failed.is_empty() && result.error.is_none());
    let firsts: Vec<f32> = result
        .vectors
        .iter()
        .map(|vector| vector.as_ref().unwrap()[0])
        .collect();
    let lengths: Vec<f32> = (1..=5).map(|length| (prefix + length) as f32).collect();
    assert_eq!(firsts, lengths, "結果は入力と同じ順");
}

/// EMB-405・PRV-05（DES-004 M-12）: 2 回目の組だけが失敗すると、その位置（2・3）と原因が返り、
/// 他の組（0・1・4）の結果は返る。provider は切り替えない（失敗した組は再試行の後に諦め、次の組も同じ接続先へ送る）。
#[tokio::test]
async fn embed_documents_reports_the_failed_batch_positions_and_keeps_the_others() {
    let requests: Arc<Mutex<Vec<Vec<String>>>> = Arc::default();
    let (url, task) = length_stub("FAIL", requests.clone()).await;
    let mut cfg = base_config();
    point_local_at(&mut cfg, &url);
    let api = Inference::mock_local(&cfg).unwrap();
    let result = api.embed_documents(&["a", "b", "FAIL", "c", "d"]).await;
    task.abort();
    assert_eq!(result.failed, vec![2, 3]);
    let error = result.error.expect("原因が返る");
    assert!(
        error.downcast_ref::<network::EmbeddingFailed>().is_some(),
        "{error:#}"
    );
    assert!(format!("{error}").contains("HTTP 500"), "{error}");
    let present: Vec<bool> = result.vectors.iter().map(Option::is_some).collect();
    assert_eq!(present, vec![true, true, false, false, true]);
    // 1 組目は 1 回、2 組目は 3 回試し、3 組目は 1 回。
    assert_eq!(requests.lock().unwrap().len(), 5);
}

/// EMB-405・PRV-05（DES-004 M-12、DES-001 §5.2 M2・§10.2）: server を通した同期で、2 回目の組だけが失敗すると、
/// 取れた分（チャンク 0・1・4）の Embedding が保存され、失敗した位置（2・3）が document_errors の
/// skipped_chunks に入る。文書は失敗にせず、本文は全チャンク保存される。
#[tokio::test]
async fn sync_saves_the_other_batches_and_reports_the_failed_batch_in_document_errors() {
    let requests: Arc<Mutex<Vec<Vec<String>>>> = Arc::default();
    let (url, task) = length_stub("FAILMARK", requests).await;
    let mut cfg = base_config();
    point_local_at(&mut cfg, &url);
    let api = Inference::mock_local(&cfg).unwrap();
    let workspace = Workspace::new();
    // DES-004 M-19: local は local.db_path を開く。利用者の場所に DB を作らないよう、一時のディレクトリに向ける。
    let db_path = workspace.0.join("docdb.local.sqlite");
    cfg.local.db_path = db_path.to_string_lossy().into_owned();
    let server = Server::with_inference(cfg, api).unwrap();
    let (mcp_url, mcp_task) = bind(router(server, StreamableHttpServerConfig::default())).await;
    let mut mcp = Mcp {
        client: Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(15))
            .build()
            .unwrap(),
        url: mcp_url.join("mcp").unwrap(),
        id: 0,
        session: None,
    };
    let response = mcp
        .post("initialize", json!({"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"test","version":"1"}}))
        .await;
    mcp.session = response
        .headers()
        .get("Mcp-Session-Id")
        .map(|header| header.to_str().unwrap().to_owned());
    mcp_body(response).await;
    mcp.post("notifications/initialized", Value::Null).await;
    mcp.tool(
        "upsert_documents",
        json!({"key": "test", "series": "branch", "documents": [{"path": "seed.md", "content": "# Seed\nseed"}]}),
    )
    .await;
    let body = "# S0\nbody 0\n# S1\nbody 1\n# S2\nbody 2 FAILMARK\n# S3\nbody 3\n# S4\nbody 4\n";
    let status = mcp
        .sync(json!([{"path": "five.md", "content": body}]))
        .await;
    task.abort();
    mcp_task.abort();
    assert_eq!(status["processed"], 1, "{status}");
    assert_eq!(status["failed"], 0, "文書は失敗にしない: {status}");
    let error = &status["document_errors"][0];
    assert_eq!(error["path"], "five.md", "{status}");
    assert_eq!(error["code"], "EMBEDDING_FAILED", "{status}");
    assert_eq!(error["skipped_chunks"], json!([2, 3]), "{status}");
    let errors = status["errors"].to_string();
    assert!(
        errors.contains("embed: ") && errors.contains("HTTP 500"),
        "{status}"
    );
    // DES-004 §6.8: HTTP の失敗の文言は、provider を限定しない「推論 API が HTTP n を返しました」。
    assert!(
        errors.contains("推論 API が HTTP 500 を返しました") && !errors.contains("OpenAI"),
        "{status}"
    );

    let db = Connection::open(&db_path).unwrap();
    assert_eq!(store::last_synced_at(&db, "test").unwrap(), None);
    let indexes = |sql: &str| -> Vec<i64> {
        let mut stmt = db.prepare(sql).unwrap();
        stmt.query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    let file_chunks =
        "FROM chunks c JOIN records r ON r.id = c.record_id WHERE r.file_id = 'five.md'";
    assert_eq!(
        indexes(&format!("SELECT c.chunk_index {file_chunks} ORDER BY 1")),
        vec![0, 1, 2, 3, 4],
        "本文は全チャンク保存される"
    );
    assert_eq!(
        indexes(&format!(
            "SELECT c.chunk_index {file_chunks} AND c.id IN (SELECT chunk_id FROM embeddings) ORDER BY 1"
        )),
        vec![0, 1, 4],
        "取れた分の Embedding だけが保存される"
    );
}

/// PDB-01（主）・PDB-02・CFG-405（DES-004 §5.2 M-19・§6.4）: local を選んで起動しても、設定の `embedding.*`
/// （openai の値）と `server.db_path` は読み込み時の値のまま変わらない。DB は `local.db_path` に開き、
/// 次元数は `local.dim` で検査する。openai の DB は作らない。
/// 検出できる破り方: 設定を local の値で書き換える（設定の値が変わる）、DB の場所か次元数を `server.db_path`・
/// `embedding.dim` から取る（openai の DB ができるか、既存の 3 次元の Embedding と食い違って起動に失敗する）。
#[tokio::test]
async fn starting_with_local_opens_the_local_db_with_the_local_dim_and_keeps_the_config() {
    let workspace = Workspace::new();
    let seen: Seen = Arc::default();
    let (url, task) = local_stub([1.0, 0.0, 0.0], Some(json!(1)), seen).await;
    let mut cfg = base_config();
    point_local_at(&mut cfg, &url);
    cfg.provider.select = Select::Local;
    // openai の次元数を、local（3）と違う値にする。
    cfg.embedding.dim = 5;
    // どちらの DB も一時のディレクトリに置く（利用者の場所に DB を作らない）。
    let openai_db = workspace.0.join("docdb.sqlite");
    let local_db = workspace.0.join("docdb.local.sqlite");
    cfg.server.db_path = openai_db.to_string_lossy().into_owned();
    cfg.local.db_path = local_db.to_string_lossy().into_owned();
    // local の DB に、3 次元の Embedding を持つ既存のデータを置く。5 次元で開けば、次元数の検査で起動に失敗する。
    seed_legacy_sqlite(&local_db, "# 見出し\n本文");
    let loaded = (
        cfg.embedding.model.clone(),
        cfg.embedding.dim,
        cfg.embedding.timeout_seconds,
        cfg.server.db_path.clone(),
    );

    let server = Server::start(cfg)
        .await
        .unwrap_or_else(|error| panic!("local で起動できない: {error:#}"));
    task.abort();

    let config = server.config();
    assert_eq!(
        (
            config.embedding.model.clone(),
            config.embedding.dim,
            config.embedding.timeout_seconds,
            config.server.db_path.clone(),
        ),
        loaded,
        "embedding.* と server.db_path は読み込み時の値のまま"
    );
    assert!(
        !openai_db.exists(),
        "openai の DB（server.db_path）を作らない"
    );
    let db = Connection::open(&local_db).unwrap();
    let recorded = |name: &str| -> String {
        db.query_row(
            "SELECT value FROM model_identity WHERE name=?1",
            [name],
            |row| row.get(0),
        )
        .unwrap()
    };
    assert_eq!(recorded("provider"), "local");
    assert_eq!(recorded("model"), config.local.model);
    assert_eq!(recorded("dim"), "3", "local.dim で開いた DB に記録する");
}

/// 推論窓口 `inference` で server を立て、KEY `k` に文書を 1 件登録した後、最終アクセス時刻の更新
/// （`store::touch`）を失敗させるトリガーを別の接続で DB に作ってから、query の `warnings` を返す。
/// DB は一時のディレクトリに置く（`server.db_path` と `local.db_path` の両方を向ける）。
async fn query_warnings_with_failing_touch(mut cfg: Config, inference: Inference) -> Vec<String> {
    let workspace = Workspace::new();
    cfg.server.db_path = workspace
        .0
        .join("docdb.sqlite")
        .to_string_lossy()
        .into_owned();
    cfg.local.db_path = workspace
        .0
        .join("docdb.local.sqlite")
        .to_string_lossy()
        .into_owned();
    let db_path = inference.provider().db_path(&cfg).to_owned();
    let server = Server::with_inference(cfg, inference).unwrap();
    let (mcp_url, mcp_task) = bind(router(server, StreamableHttpServerConfig::default())).await;
    let mut mcp = Mcp {
        client: Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(8))
            .build()
            .unwrap(),
        url: mcp_url.join("mcp").unwrap(),
        id: 0,
        session: None,
    };
    let response = mcp
        .post("initialize", json!({"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"test","version":"1"}}))
        .await;
    mcp.session = response
        .headers()
        .get("Mcp-Session-Id")
        .map(|header| header.to_str().unwrap().to_owned());
    mcp_body(response).await;
    mcp.post("notifications/initialized", Value::Null).await;
    mcp.tool(
        "upsert_documents",
        json!({"key": "k", "series": "main", "documents": [{"path": "a.md", "content": "# A\nneedle"}]}),
    )
    .await;
    // 本番のコードを変えずに、最終アクセス時刻の更新だけを失敗させる。
    let mut db = Connection::open(&db_path).unwrap();
    assert_eq!(store::last_synced_at(&db, "k").unwrap(), None);
    db.execute(
        "UPDATE keys SET last_updated_at='2020-01-01T00:00:00Z' WHERE key='k'",
        [],
    )
    .unwrap();
    assert_eq!(
        store::sync_file_ids(&mut db, "k", "main", &["a.md".to_owned()].into(), true).unwrap(),
        0
    );
    assert!(store::last_synced_at(&db, "k").unwrap().is_some());
    let updated: String = db
        .query_row(
            "SELECT last_updated_at FROM keys WHERE key='k'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(updated, "2020-01-01T00:00:00Z");
    db.execute_batch(
        "CREATE TRIGGER fail_touch BEFORE UPDATE OF last_accessed_at ON keys
             BEGIN SELECT RAISE(ABORT, 'touch is disabled by the test'); END;",
    )
    .unwrap();
    let result = mcp
        .tool(
            "query",
            json!({"key": "k", "series": "main", "query": "needle"}),
        )
        .await;
    mcp_task.abort();
    serde_json::from_value(result["warnings"].clone())
        .unwrap_or_else(|error| panic!("warnings を読めない: {error} {result}"))
}

/// PRV-07（主）（DES-004 §6.6・M-9）: auto で OpenAI の動作テストに不合格になり local へ切り替えて起動したとき、
/// 最終アクセス時刻の更新に失敗しても、`warnings` の先頭は切り替えの警告
/// （`provider switched to local at startup (<原因>); last sync of key <KEY>: <時刻>`）である。
/// `TouchKey failed` の警告は消えずに、その次に並ぶ。
/// 検出できる破り方: 切り替えの警告を入れた後に別の警告を先頭へ入れる（`TouchKey failed` が先頭を取る）、
/// 更新の失敗で切り替えの警告か `TouchKey failed` を落とす、警告の文言から原因・KEY・最終の同期の時刻を落とす。
#[tokio::test]
async fn switched_startup_puts_the_switch_warning_first_even_when_touch_fails() {
    let seen: Seen = Arc::default();
    let (local_url, local_task) = local_stub([1.0, 0.0, 0.0], None, seen).await;
    let (openai_url, openai_task) = openai_stub(false).await;
    let mut cfg = base_config();
    point_local_at(&mut cfg, &local_url);
    cfg.provider.select = Select::Auto;
    // auto・キーあり・OpenAI が不合格 → local へ切り替える（本物の OpenAI と環境変数の API キーは使わない）。
    let selection = network::select_with(&cfg, Some("test-credential".to_owned()), openai_url)
        .await
        .unwrap_or_else(|error| panic!("local へ切り替えて起動できない: {error:#}"));
    openai_task.abort();
    assert!(selection.inference.switched());
    let warnings = query_warnings_with_failing_touch(cfg, selection.inference).await;
    local_task.abort();
    let first = warnings.first().map(String::as_str).unwrap_or_default();
    assert!(
        first.starts_with("provider switched to local at startup (probe_failed: "),
        "{warnings:?}"
    );
    assert!(first.contains("HTTP 401"), "原因を含む: {warnings:?}");
    assert!(first.contains("; last sync of key k: "), "{warnings:?}");
    assert!(
        !first.ends_with(": never") && !first.contains("unknown"),
        "登録した KEY の最終の同期の時刻: {warnings:?}"
    );
    assert_eq!(
        warnings.get(1).map(String::as_str),
        Some("TouchKey failed: サーバーログを確認してください"),
        "{warnings:?}"
    );
}

/// PRV-07（DES-004 §6.6・M-9）: 切り替えていない起動（local の明示）では、最終アクセス時刻の更新に失敗しても、
/// 切り替えの警告は `warnings` に無く、`TouchKey failed` が従来どおり先頭に来る。
/// 検出できる破り方: 切り替えの有無によらず警告を付ける、切り替えていないときの警告の順序を変える。
#[tokio::test]
async fn non_switched_startup_has_no_switch_warning() {
    let seen: Seen = Arc::default();
    let (local_url, local_task) = local_stub([1.0, 0.0, 0.0], None, seen).await;
    let mut cfg = base_config();
    point_local_at(&mut cfg, &local_url);
    cfg.provider.select = Select::Local;
    let selection = network::select_with(&cfg, None, Url::parse("http://127.0.0.1:9/").unwrap())
        .await
        .unwrap_or_else(|error| panic!("local で起動できない: {error:#}"));
    assert!(!selection.inference.switched());
    let warnings = query_warnings_with_failing_touch(cfg, selection.inference).await;
    local_task.abort();
    assert!(
        warnings
            .iter()
            .all(|warning| !warning.starts_with("provider switched to local at startup")),
        "{warnings:?}"
    );
    assert_eq!(
        warnings.first().map(String::as_str),
        Some("TouchKey failed: サーバーログを確認してください"),
        "{warnings:?}"
    );
}

// ---- 試作に無かったテスト（CFG-402・PDB-03・M-19・EMB-407・PRV-06・INS-402・ERR-401・EMB-403・RR-401〜404・SEC-402） ----

/// 本 feature より前の形の設定ファイル（`provider` と `local` の節が無い）。同梱の設定のサンプルは、
/// 新しい節を加えて変わっていく（DES-004 §6.9）ので、既存の形を、ここで固定して持つ。
const LEGACY_YAML: &str = r#"server:
  port: 58080
  db_path: "~/.doc-db/docdb.sqlite"

embedding:
  model: "text-embedding-3-large"
  dim: 3072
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
  enabled: false
  timeout_seconds: 30
  allow_private: false

trash:
  retention_days: 3
  interval_seconds: 3600

log:
  path: "~/.doc-db/doc-db.log"
  level: "info"
"#;

/// 両方の DB を一時のディレクトリに向ける（利用者の場所に DB を作らない）。
fn use_workspace(cfg: &mut Config, workspace: &Workspace) {
    cfg.server.db_path = workspace
        .0
        .join("docdb.sqlite")
        .to_string_lossy()
        .into_owned();
    cfg.local.db_path = workspace
        .0
        .join("docdb.local.sqlite")
        .to_string_lossy()
        .into_owned();
}

/// 推論窓口 `inference` で server を立て、初期化済みの MCP の接続を返す。
async fn serve(cfg: Config, inference: Inference) -> (Mcp, JoinHandle<()>) {
    let server = Server::with_inference(cfg, inference).unwrap();
    let (url, task) = bind(router(server, StreamableHttpServerConfig::default())).await;
    (connect(url.join("mcp").unwrap()).await, task)
}

/// 受けた要求の数を数えるだけの loopback の「プロキシ」。接続を受けたら数えて、すぐ閉じる。
async fn proxy_counter() -> (String, Arc<AtomicUsize>, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = hits.clone();
    let task = tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            counter.fetch_add(1, Ordering::SeqCst);
            drop(socket);
        }
    });
    (format!("http://{address}"), hits, task)
}

/// 環境変数のプロキシ（大文字と小文字）をすべて `proxy` に向ける。
fn proxy_env(proxy: &str) -> Vec<(&'static str, String)> {
    [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
    ]
    .into_iter()
    .map(|name| (name, proxy.to_owned()))
    .collect()
}

/// プロキシの除外（NO_PROXY）は、子プロセスへ渡さない（`no_proxy()` が効いていることを確かめるため）。
const NO_PROXY_VARS: &[&str] = &["NO_PROXY", "no_proxy"];

/// プロキシの除外に加えて、API キー（親プロセスから引き継ぐものを含む）も子プロセスへ渡さない。
/// API キーの検査より前に処理する・検査しないこと（INS-402）を、キーの無い環境で確かめるため。
const NO_PROXY_OR_API_KEY_VARS: &[&str] = &[
    "NO_PROXY",
    "no_proxy",
    "OPENAI_API_DOCDB_KEY",
    "OPENAI_API_KEY",
];

/// `run_child` を、待つ間も親の stub が応答できるよう、ブロックしてよいスレッドで動かす。標準出力を返す。
async fn child(
    test: &'static str,
    case: &'static str,
    set: Vec<(&'static str, String)>,
    remove: &'static [&'static str],
) -> String {
    tokio::task::spawn_blocking(move || {
        let set: Vec<(&str, &str)> = set
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect();
        run_child(test, case, &set, remove)
    })
    .await
    .unwrap()
}

/// CFG-402（主）・PRV-01・CFG-404（DES-004 §6.1・§6.3）: `provider` と `local` の節を書かない既存の形の設定ファイルを、
/// そのまま読める。`provider.select` は `auto`、動作テストの制限時間は 10 秒、`local` の各値は §6.1 の省略時の値になり、
/// 既存の項目の値は変わらない。OpenAI API キーがあり動作テストに合格すれば、`openai` が選ばれ、
/// その DB は `server.db_path`（PDB-02）である。
/// 検出できる破り方: 新しい節を必須にする（読めない）、省略時の値を設計と違う値にする、`auto` 以外を既定にする、
/// 節が無いときに `openai` を選ばない。
#[tokio::test]
async fn existing_config_without_the_new_sections_loads_and_selects_openai() {
    assert!(
        !LEGACY_YAML.contains("provider:") && !LEGACY_YAML.contains("local:"),
        "既存の形（新しい節が無い）であること"
    );
    let mut cfg = Config::parse(LEGACY_YAML.as_bytes(), Path::new("/home/u"))
        .unwrap_or_else(|error| panic!("既存の形の設定を読めない: {error:#}"));
    assert_eq!(cfg.provider.select, Select::Auto);
    assert_eq!(cfg.provider.probe_timeout_seconds, 10);
    let local = &cfg.local;
    assert_eq!(local.base_url, "http://127.0.0.1:8080");
    assert_eq!(local.model, "cl-nagoya/ruri-v3-310m");
    assert_eq!(local.revision, "18b60fb8c2b9df296fb4212bb7d23ef94e579cd3");
    assert_eq!(local.dim, 768);
    assert_eq!(local.query_prefix, "検索クエリ: ");
    assert_eq!(local.document_prefix, "検索文書: ");
    assert_eq!(local.batch_size, 32);
    assert_eq!(local.timeout_seconds, 60);
    assert_eq!(
        local.rerank_base_url, None,
        "明示していない（RR-405 の予備を作らない）"
    );
    assert_eq!(local.rerank_url(), "http://127.0.0.1:8081");
    assert_eq!(local.rerank_model, "cl-nagoya/ruri-v3-reranker-310m");
    assert_eq!(
        local.rerank_revision,
        "bb46934ee9ed09f850b9fcff17501b3ef7ddb2b3"
    );
    assert_eq!(local.rerank_timeout_seconds, 30);
    assert_eq!(local.db_path, "/home/u/.doc-db/docdb.local.sqlite");
    // 既存の項目は、書いたとおりの値のまま。
    assert_eq!(cfg.server.db_path, "/home/u/.doc-db/docdb.sqlite");
    assert_eq!(cfg.embedding.model, "text-embedding-3-large");
    assert_eq!(cfg.embedding.dim, 3072);
    assert_eq!(cfg.rerank.model, "gpt-4o-mini");

    // OpenAI の動作テストに合格する mock（3 次元）で決める。本物の OpenAI と環境変数の API キーは使わない。
    cfg.embedding.dim = 3;
    let (openai_url, task) = openai_stub(true).await;
    let chosen = network::select_with(&cfg, Some("test-credential".to_owned()), openai_url)
        .await
        .unwrap_or_else(|error| panic!("既存の形の設定で起動できない: {error:#}"));
    task.abort();
    assert_eq!(chosen.inference.provider(), Provider::Openai);
    assert_eq!(chosen.inference.reason(), "probe_passed");
    assert_eq!(
        chosen.inference.provider().db_path(&cfg),
        "/home/u/.doc-db/docdb.sqlite",
        "openai の DB は既存の server.db_path（PDB-02）"
    );
}

/// CFG-404（主）・CFG-401・CFG-403・CFG-406（DES-004 §6.1・§6.9）: 同梱の設定サンプル `doc-db.yaml.example` は、
/// `provider` と `local` の節を持ち、そのまま設定として受理され（CFG-401）、その節の値は、節を書かない設定を読んだときの
/// 省略時の値（`rust/config.rs` の `Default`）と一致する。`local.rerank_base_url` はサンプルで明示しない
/// （明示すると RR-405 の予備が作られる意味に変わる。CFG-405）ので、どちらも `None` である。
/// あわせて、`embedding`・`rerank`（CFG-403・CFG-406）の値も、省略時の値と一致する。
/// 検出できる破り方: サンプルから `provider` か `local` の節を消す、サンプルの値と `Config` の既定値の片方だけを変える
/// （例: `local.revision` の更新漏れ）、サンプルで `rerank_base_url` を明示する、サンプルを受理されない形にする。
#[test]
fn example_has_provider_and_local_sections_matching_the_defaults() {
    let yaml = include_str!("../../doc-db.yaml.example");
    for header in ["provider:", "local:"] {
        assert_eq!(
            yaml.lines().filter(|line| *line == header).count(),
            1,
            "設定のサンプルに {header} の節が 1 つある"
        );
    }
    let home = Path::new("/home/u");
    let sample = Config::parse(yaml.as_bytes(), home)
        .unwrap_or_else(|error| panic!("設定のサンプルが受理されない: {error:#}"));
    assert!(
        !LEGACY_YAML.contains("provider:") && !LEGACY_YAML.contains("local:"),
        "比べる相手は、provider と local の節を書かない設定であること"
    );
    let defaults = Config::parse(LEGACY_YAML.as_bytes(), home).unwrap();

    assert_eq!(sample.provider.select, defaults.provider.select);
    assert_eq!(sample.provider.select, Select::Auto);
    assert_eq!(
        sample.provider.probe_timeout_seconds,
        defaults.provider.probe_timeout_seconds
    );
    let (s, d) = (&sample.local, &defaults.local);
    assert_eq!(s.base_url, d.base_url);
    assert_eq!(s.model, d.model);
    assert_eq!(s.revision, d.revision);
    assert_eq!(s.dim, d.dim);
    assert_eq!(s.query_prefix, d.query_prefix);
    assert_eq!(s.document_prefix, d.document_prefix);
    assert_eq!(s.batch_size, d.batch_size);
    assert_eq!(s.timeout_seconds, d.timeout_seconds);
    assert_eq!(
        s.rerank_base_url, None,
        "サンプルは rerank_base_url を明示しない（RR-405 の予備を作らない）"
    );
    assert_eq!(d.rerank_base_url, None);
    assert_eq!(s.rerank_url(), d.rerank_url());
    assert_eq!(s.rerank_model, d.rerank_model);
    assert_eq!(s.rerank_revision, d.rerank_revision);
    assert_eq!(s.rerank_timeout_seconds, d.rerank_timeout_seconds);
    assert_eq!(s.db_path, d.db_path);
    assert_ne!(s.db_path, sample.server.db_path, "M-19・PDB-01");

    // embedding と rerank は、比べる相手（LEGACY_YAML）が値を書いているので、`Default` と直接比べる。
    let (embedding, rerank) = (
        crate::config::Embedding::default(),
        crate::config::Rerank::default(),
    );
    assert_eq!(sample.embedding.model, embedding.model);
    assert_eq!(sample.embedding.dim, embedding.dim);
    assert_eq!(sample.embedding.timeout_seconds, embedding.timeout_seconds);
    assert_eq!(sample.rerank.model, rerank.model);
    assert_eq!(sample.rerank.factor, rerank.factor);
    assert_eq!(sample.rerank.timeout_seconds, rerank.timeout_seconds);
}

/// M-19・PDB-01（DES-004 §5.2 M-15・M-19）: `server.db_path` と `local.db_path` が同じパスの設定は、設定の読み込みで
/// 失敗し、文言は PDB-01 と `local.db_path` を示す。`~/` を展開した結果が同じ場合も同じ。別のパスなら読める。
/// 検出できる破り方: 同じパスの検査を外す（2 つの provider の、次元数の違うベクトルが 1 つの DB に混ざる）、
/// `~/` を展開する前の文字列で比べる（展開すると同じになるパスを見逃す）。
#[test]
fn same_path_for_the_openai_and_local_db_is_rejected_at_config_load() {
    let home = Path::new("/home/u");
    for local_path in [
        "/home/u/.doc-db/docdb.sqlite",
        "~/.doc-db/docdb.sqlite",
        "~/.doc-db/./docdb.sqlite",
    ] {
        let yaml = format!("{LEGACY_YAML}\nlocal:\n  db_path: \"{local_path}\"\n");
        let error = Config::parse(yaml.as_bytes(), home)
            .err()
            .unwrap_or_else(|| panic!("{local_path}: 同じパスなのに読めてしまった"));
        let message = format!("{error:#}");
        assert!(
            message.contains("PDB-01") && message.contains("local.db_path"),
            "{local_path}: {message}"
        );
    }
    let yaml = format!("{LEGACY_YAML}\nlocal:\n  db_path: \"~/.doc-db/other.sqlite\"\n");
    let cfg = Config::parse(yaml.as_bytes(), home).unwrap();
    assert_eq!(cfg.local.db_path, "/home/u/.doc-db/other.sqlite");
}

#[cfg(unix)]
#[test]
fn aliases_for_the_same_database_are_rejected_at_config_load() {
    let workspace = Workspace::new();
    let home = fs::canonicalize(&workspace.0).unwrap();
    let dir = home.join(".doc-db");
    fs::create_dir(&dir).unwrap();
    let file = dir.join("docdb.sqlite");
    fs::write(&file, "").unwrap();
    std::os::unix::fs::symlink(&file, dir.join("symlink.sqlite")).unwrap();
    fs::hard_link(&file, dir.join("hardlink.sqlite")).unwrap();
    std::os::unix::fs::symlink(&dir, home.join("alias")).unwrap();
    for local_path in [
        "~/.doc-db/symlink.sqlite",
        "~/.doc-db/hardlink.sqlite",
        "~/alias/docdb.sqlite",
    ] {
        let yaml = format!("{LEGACY_YAML}\nlocal:\n  db_path: \"{local_path}\"\n");
        let error = Config::parse(yaml.as_bytes(), &home)
            .err()
            .expect("同じ DB への別名は拒否する");
        assert!(format!("{error:#}").contains("PDB-01"), "{error:#}");
    }
}

/// PDB-03（主）・DIF-02（DES-004 §5.2 M-18）: local の DB の中でも、同じ KEY・path・内容の文書は再 Embedding しない。
/// 2 回目の登録（同じ series）と、series を変えた登録で、ローカル推論サーバーへの Embedding の要求の回数が増えず、
/// 既存の record に series を追記する。保存先は local の DB で、openai の DB は作らない。
/// 検出できる破り方: local の経路でハッシュの照合を飛ばす（2 回目に要求が増える）、series の追記をせず
/// record を作り直す（record が増えるか、series が片方だけになる）、openai の DB に保存する。
#[tokio::test]
async fn local_db_does_not_re_embed_identical_documents() {
    let seen: Seen = Arc::default();
    let (url, task) = local_stub([1.0, 0.0, 0.0], None, seen.clone()).await;
    let workspace = Workspace::new();
    let mut cfg = base_config();
    point_local_at(&mut cfg, &url);
    use_workspace(&mut cfg, &workspace);
    let (openai_db, local_db) = (
        PathBuf::from(&cfg.server.db_path),
        PathBuf::from(&cfg.local.db_path),
    );
    let api = Inference::mock_local(&cfg).unwrap();
    let (mut mcp, mcp_task) = serve(cfg, api).await;
    let embedding_requests = || {
        seen.lock()
            .unwrap()
            .iter()
            .filter(|(path, _, _)| path == "/v1/embeddings")
            .count()
    };
    let upsert = |series: &str| {
        json!({"key": "k", "series": series, "documents": [
            {"path": "a.md", "content": "# A\nalpha\n\n## B\nbeta"}
        ]})
    };

    let first = mcp.tool("upsert_documents", upsert("main")).await;
    assert_eq!(
        (first["processed"].clone(), first["skipped"].clone()),
        (json!(1), json!(0)),
        "{first}"
    );
    let after_first = embedding_requests();
    assert!(after_first > 0, "1 回目は Embedding する");

    let second = mcp.tool("upsert_documents", upsert("main")).await;
    assert_eq!(
        (second["processed"].clone(), second["skipped"].clone()),
        (json!(0), json!(1)),
        "{second}"
    );
    assert_eq!(
        embedding_requests(),
        after_first,
        "同じ内容の 2 回目で、要求が増えた"
    );

    let other_series = mcp.tool("upsert_documents", upsert("feature")).await;
    assert_eq!(other_series["skipped"], 1, "{other_series}");
    assert_eq!(
        embedding_requests(),
        after_first,
        "series を変えた登録で、要求が増えた"
    );
    task.abort();
    mcp_task.abort();

    let db = Connection::open(&local_db).unwrap();
    let records: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM records WHERE file_id='a.md'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(records, 1, "record を作り直さない");
    let mut statement = db
        .prepare(
            "SELECT s.series FROM series_keys s JOIN records r ON r.id = s.record_id
             WHERE r.file_id='a.md' ORDER BY 1",
        )
        .unwrap();
    let series: Vec<String> = statement
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        series,
        ["feature", "main"],
        "既存の record に series を追記する"
    );
    let (chunks, embeddings): (i64, i64) = db
        .query_row(
            "SELECT (SELECT COUNT(*) FROM chunks), (SELECT COUNT(*) FROM embeddings)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        chunks, embeddings,
        "全チャンクの Embedding が local の DB にある"
    );
    assert!(
        !openai_db.exists(),
        "openai の DB（server.db_path）を作らない"
    );
}

/// `Server::start` に渡す、local を明示した設定。DB は `workspace` に置き、接続先は `url` の stub。
fn local_start_config(url: &Url, workspace: &Workspace) -> Config {
    let mut cfg = base_config();
    point_local_at(&mut cfg, url);
    use_workspace(&mut cfg, workspace);
    cfg.provider.select = Select::Local;
    cfg
}

/// DB の `model_identity` の行（name の順）。
fn identity_rows(path: &Path) -> Vec<(String, String)> {
    let db = Connection::open(path).unwrap();
    let mut statement = db
        .prepare("SELECT name, value FROM model_identity ORDER BY name")
        .unwrap();
    statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

/// EMB-407（主）・EMB-404（DES-004 §4.1・§5.2 M-6・§6.4、S1d）: [モデルの識別子] の記録が無い既存の DB
/// （本 feature より前の版が作った DB。`model_identity` の表も無い）を、起動（`Server::start`）で開くと、
/// 最初の起動で現在の識別子（7 行）を記録し、次の起動では照合して通り、記録を書き換えない。
/// その後、設定の識別子（`local.model`・接頭辞）を変えて起動すると、起動を中止し、違いと手順を示す。
/// 検出できる破り方: 記録が無い DB で起動を中止する、最初の起動で記録しない（次の起動で照合されない）、
/// 起動のたびに記録を上書きする（設定を変えても起動できてしまう）。
#[tokio::test]
async fn legacy_db_records_the_identity_on_first_start_and_verifies_it_on_the_next() {
    let seen: Seen = Arc::default();
    let (url, task) = local_stub([1.0, 0.0, 0.0], Some(json!(1)), seen).await;
    let workspace = Workspace::new();
    let local_db = PathBuf::from(&local_start_config(&url, &workspace).local.db_path);
    seed_legacy_sqlite(&local_db, "# 見出し\n本文");
    Connection::open(&local_db)
        .unwrap()
        .execute_batch("DROP TABLE model_identity;")
        .unwrap();

    drop(
        Server::start(local_start_config(&url, &workspace))
            .await
            .unwrap_or_else(|error| panic!("記録の無い既存の DB で起動できない: {error:#}")),
    );
    let recorded = identity_rows(&local_db);
    let names: Vec<&str> = recorded.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(
        names,
        [
            "dim",
            "document_prefix",
            "fingerprint",
            "model",
            "provider",
            "query_prefix",
            "revision"
        ]
    );
    let value = |name: &str| {
        recorded
            .iter()
            .find(|(recorded_name, _)| recorded_name == name)
            .map(|(_, value)| value.clone())
            .unwrap()
    };
    assert_eq!(value("provider"), "local");
    assert_eq!(value("model"), "cl-nagoya/ruri-v3-310m");
    assert_eq!(value("dim"), "3");
    assert_eq!(value("document_prefix"), "検索文書: ");
    assert_eq!(
        serde_json::from_str::<Vec<f32>>(&value("fingerprint")).unwrap(),
        [1.0, 0.0, 0.0],
        "動作テストで返ったベクトルを指紋として記録する"
    );

    drop(
        Server::start(local_start_config(&url, &workspace))
            .await
            .unwrap_or_else(|error| panic!("記録と同じ設定で起動できない: {error:#}")),
    );
    assert_eq!(
        identity_rows(&local_db),
        recorded,
        "照合だけで、記録を書き換えない"
    );

    let mut changed_model = local_start_config(&url, &workspace);
    changed_model.local.model = "other/model".to_owned();
    let mut changed_prefix = local_start_config(&url, &workspace);
    changed_prefix.local.document_prefix = "passage: ".to_owned();
    for (cfg, name) in [
        (changed_model, "model"),
        (changed_prefix, "document_prefix"),
    ] {
        let error = Server::start(cfg)
            .await
            .err()
            .unwrap_or_else(|| panic!("{name} を変えたのに起動できてしまった"));
        let message = format!("{error:#}");
        assert!(
            message.contains(&format!("{name}: 記録=")) && message.contains("DB を作り直す"),
            "{name}: {message}"
        );
    }
    task.abort();
    assert_eq!(
        identity_rows(&local_db),
        recorded,
        "中止した起動は記録を変えない"
    );
}

/// テストの中だけで有効な subscriber で、ログを文字列に集める（グローバルの subscriber を設定しない）。
#[derive(Clone, Default)]
struct CapturedLog(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for CapturedLog {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl CapturedLog {
    fn subscriber(&self) -> impl tracing::Subscriber + Send + Sync + use<> {
        let writer = self.clone();
        tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .with_writer(move || writer.clone())
            .finish()
    }

    /// 「provider を決めました」の行。1 行だけあることを確かめて返す。
    fn selection_line(&self) -> String {
        let text = String::from_utf8(self.0.lock().unwrap().clone()).unwrap();
        let lines: Vec<&str> = text
            .lines()
            .filter(|line| line.contains("provider を決めました"))
            .collect();
        assert_eq!(lines.len(), 1, "{text}");
        lines[0].to_owned()
    }
}

/// PRV-06（主）（DES-004 §5.2 M-16・§6.3）: 起動のログは、選んだ provider と理由を含み、選んだとき
/// （明示・キーが無い・動作テストに合格）は INFO、`auto` で OpenAI の動作テストに不合格のため local へ切り替えたときは
/// WARN で、原因を含む。`Server::start` がこのログを出すことも確かめる。
/// 検出できる破り方: 切り替えても INFO にする、選んだときに WARN にする、provider か理由をログから落とす、
/// 起動の手順からログの呼び出しを消す、識別子の照合（M-6）より前にログを出す（照合に失敗した起動でも出る）。
#[tokio::test]
async fn startup_log_reports_provider_and_reason_at_info_or_warn_when_switched() {
    let seen: Seen = Arc::default();
    let (local_url, local_task) = local_stub([1.0, 0.0, 0.0], Some(json!(1)), seen).await;
    let (healthy_url, healthy_task) = openai_stub(true).await;
    let (broken_url, broken_task) = openai_stub(false).await;
    let mut cfg = base_config();
    point_local_at(&mut cfg, &local_url);
    let key = || Some("test-credential".to_owned());

    let explicit = Inference::mock_local(&cfg).unwrap();
    cfg.provider.select = Select::Auto;
    let no_key = network::select_with(&cfg, None, healthy_url.clone())
        .await
        .unwrap()
        .inference;
    let passed = network::select_with(&cfg, key(), healthy_url)
        .await
        .unwrap()
        .inference;
    let switched = network::select_with(&cfg, key(), broken_url)
        .await
        .unwrap()
        .inference;
    healthy_task.abort();
    broken_task.abort();

    let line_for = |inference: &Inference| {
        let log = CapturedLog::default();
        tracing::subscriber::with_default(log.subscriber(), || {
            crate::server::log_selection(inference);
        });
        log.selection_line()
    };
    for (inference, provider, reason) in [
        (&explicit, "local", "explicit"),
        (&no_key, "local", "no_api_key"),
        (&passed, "openai", "probe_passed"),
    ] {
        let line = line_for(inference);
        assert!(
            line.contains(" INFO ") && !line.contains("WARN"),
            "{reason}: {line}"
        );
        assert!(
            line.contains(&format!("provider=\"{provider}\""))
                && line.contains(&format!("reason=\"{reason}\"")),
            "{reason}: {line}"
        );
    }
    let line = line_for(&switched);
    assert!(
        line.contains(" WARN ") && !line.contains("INFO"),
        "切り替えたときは WARN: {line}"
    );
    assert!(
        line.contains("provider=\"local\"")
            && line.contains("reason=\"probe_failed: ")
            && line.contains("HTTP 401"),
        "provider と、理由（原因を含む）: {line}"
    );

    // 起動の手順（Server::start）が、このログを出す。current_thread の実行なので、待つ間も同じスレッドで記録される。
    let workspace = Workspace::new();
    let log = CapturedLog::default();
    let guard = tracing::subscriber::set_default(log.subscriber());
    let started = Server::start(local_start_config(&local_url, &workspace)).await;
    drop(guard);
    local_task.abort();
    drop(started.unwrap_or_else(|error| panic!("local で起動できない: {error:#}")));
    let line = log.selection_line();
    assert!(
        line.contains(" INFO ")
            && line.contains("provider=\"local\"")
            && line.contains("reason=\"explicit\""),
        "{line}"
    );

    // M-16 の事前条件は M-6（識別子の照合）が通ったこと。識別子が記録と食い違って中止する起動では、このログを出さない。
    let (local_url, local_task) =
        local_stub([1.0, 0.0, 0.0], Some(json!(1)), Seen::default()).await;
    let mut changed = local_start_config(&local_url, &workspace);
    changed.local.model = "other/model".to_owned();
    let log = CapturedLog::default();
    let guard = tracing::subscriber::set_default(log.subscriber());
    let aborted = Server::start(changed).await;
    drop(guard);
    local_task.abort();
    assert!(aborted.is_err(), "識別子が食い違うのに起動できてしまった");
    let text = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    assert!(
        !text.contains("provider を決めました"),
        "照合に失敗した起動で、provider を決めたログが出た: {text}"
    );
}

/// `version_help_and_show_config_neither_need_config_nor_connect` の子プロセス側。単独で実行したときは何もしない。
#[tokio::test]
async fn child_arguments() {
    let Some(case) = child_case() else {
        return;
    };
    async fn run(argument: &str) -> anyhow::Result<()> {
        crate::run_with(&[argument.to_owned()]).await
    }
    match case.as_str() {
        "no_config" => {
            for argument in ["--version", "--help"] {
                run(argument)
                    .await
                    .unwrap_or_else(|error| panic!("{argument}: {error:#}"));
            }
            run("--show-config").await.unwrap();
            crate::run_with(&["provider".into(), "get".into()])
                .await
                .unwrap();
            let path = std::env::home_dir().unwrap().join(".doc-db/doc-db.yaml");
            assert!(!path.parent().unwrap().exists());
            // API キーを与えない初回起動では、設定生成後にローカルモデル不足で止まる。
            let error = crate::run_with(&[]).await.unwrap_err();
            assert!(format!("{error:#}").contains("ローカルモデルがありません"));
            assert_eq!(
                std::fs::read(path).unwrap(),
                include_bytes!("../../doc-db.yaml.example")
            );
        }
        "show_config" => run("--show-config")
            .await
            .unwrap_or_else(|error| panic!("--show-config: {error:#}")),
        other => panic!("未知のケース: {other}"),
    }
    println!("CHILD-OK");
}

/// INS-402（主）・PRV-06（DES-004 §4.3・§5.2 M-8・§6.7、S5）: `--version`・`--help` は、設定ファイルが無い HOME でも
/// 成功する。`--show-config` は、設定を読んで `provider.select`（`auto` を含む）・各 DB の場所・モデルを表示し、
/// ローカル推論サーバーにも OpenAI にも接続しない。
/// 子プロセスで、HOME を一時のディレクトリに向ける。local の接続先は、要求を数える stub に向ける。
/// 子プロセスには API キーを渡さない（親プロセスの `OPENAI_API_DOCDB_KEY`・`OPENAI_API_KEY` も外す）。環境変数の
/// プロキシは、要求を数える loopback のプロキシに向ける（OpenAI の接続先は設定で変えられないため。本物の OpenAI には届かない）。
/// 検出できる破り方: `--version`・`--help` の前に設定を読むか API キーを検査する（設定・キーの無い環境で失敗する）、
/// `--show-config` で API キーを検査する（キーの無い環境で失敗する）、`--show-config` で provider を決める
/// （`auto` でキーが無いので local を選び、要求が local の stub に届く）、表示から決め方・DB の場所・モデルを落とす。
#[tokio::test(flavor = "multi_thread")]
async fn version_help_and_show_config_neither_need_config_nor_connect() {
    let workspace = Workspace::new();
    let base = std::env::current_dir().unwrap().join(&workspace.0);
    let empty_home = base.join("empty-home");
    fs::create_dir_all(&empty_home).unwrap();
    let home = base.join("home");
    fs::create_dir_all(home.join(".doc-db")).unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = hits.clone();
    let stub = Router::new().fallback(move || {
        let counter = counter.clone();
        async move {
            counter.fetch_add(1, Ordering::SeqCst);
            "{}"
        }
    });
    let (stub_url, stub_task) = bind(stub).await;
    let (proxy, proxy_hits, proxy_task) = proxy_counter().await;
    let stub_base = stub_url.as_str().trim_end_matches('/');
    let yaml = format!(
        "{LEGACY_YAML}\nprovider:\n  select: auto\nlocal:\n  base_url: \"{stub_base}\"\n  rerank_base_url: \"{stub_base}\"\n  db_path: \"~/.doc-db/local.sqlite\"\n"
    );
    fs::write(home.join(".doc-db/doc-db.yaml"), yaml).unwrap();
    let env = |home: &Path| {
        let mut env = proxy_env(&proxy);
        env.push(("HOME", home.to_str().unwrap().to_owned()));
        env
    };
    let test = "tests::local::child_arguments";

    // API キーの無い環境で動かす（キーを検査すれば失敗する。auto のまま provider を決めれば local の stub に届く）。
    let output = child(
        test,
        "no_config",
        env(&empty_home),
        NO_PROXY_OR_API_KEY_VARS,
    )
    .await;
    assert!(
        // 子プロセスのテストの見出し（`test … ... `）と同じ行に続くことがあるので、行末で見る。
        output
            .lines()
            .any(|line| line.ends_with(&format!(" {}", crate::VERSION)) || line == crate::VERSION),
        "--version が版を出さない: {output}"
    );
    assert!(
        output.contains("使い方: doc-db"),
        "--help が使い方を出さない: {output}"
    );

    let output = child(test, "show_config", env(&home), NO_PROXY_OR_API_KEY_VARS).await;
    let home_text = home.to_str().unwrap();
    for expected in [
        "provider.select: auto".to_owned(),
        // scripts/doc_db_server.sh が起動の待ち時間を決めるために読む行（DES-004 §6.3）。
        "provider.probe_timeout_seconds: 10".to_owned(),
        format!("server.db_path:  {home_text}/.doc-db/docdb.sqlite"),
        format!("local.db_path:   {home_text}/.doc-db/local.sqlite"),
        "openai.model:    text-embedding-3-large (3072 dim)".to_owned(),
        "local.model:     cl-nagoya/ruri-v3-310m@18b60fb8c2b9df296fb4212bb7d23ef94e579cd3 (768 dim)"
            .to_owned(),
    ] {
        assert!(
            output.lines().any(|line| line == expected),
            "「{expected}」の行が無い: {output}"
        );
    }
    stub_task.abort();
    proxy_task.abort();
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "ローカル推論サーバーに接続した"
    );
    assert_eq!(
        proxy_hits.load(Ordering::SeqCst),
        0,
        "プロキシ経由で接続した（OpenAI への動作テストなど）"
    );
}

/// `startup_that_fails_the_identity_check_never_listens` の子プロセス側。単独で実行したときは何もしない。
/// 起動の本体（`run_with`）を動かし、それが終わるまでの間、設定のポートへの接続を繰り返し試みる。
#[tokio::test(flavor = "multi_thread")]
async fn child_identity_mismatch() {
    let Some(case) = child_case() else {
        return;
    };
    assert_eq!(case, "identity_mismatch");
    let port: u16 = std::env::var("DOCDB_STARTUP_PORT")
        .unwrap()
        .parse()
        .unwrap();
    let server = tokio::spawn(async { crate::run_with(&[]).await });
    let mut attempts = 0_usize;
    let mut connected = 0_usize;
    while !server.is_finished() {
        attempts += 1;
        if tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .is_ok()
        {
            connected += 1;
        }
        sleep(Duration::from_millis(1)).await;
    }
    let error = server
        .await
        .unwrap()
        .expect_err("モデルの識別子が記録と食い違うのに起動できてしまった");
    let message = format!("{error:#}");
    assert!(
        message.contains("model: 記録=") && message.contains("DB を作り直す"),
        "照合の失敗ではない理由で起動が終わった: {message}"
    );
    assert!(attempts > 0, "接続を一度も試みていない");
    assert_eq!(
        connected, 0,
        "照合に失敗した起動で、ポート {port} が待受になった（{attempts} 回のうち {connected} 回接続できた）"
    );
    println!("CHILD-OK");
}

/// PRV-02（主）・EMB-404・PRV-06（DES-004 §2 S1・§4.1・§5.2 M-16 の事前条件「M-6 が通った」）: 待受は、provider の
/// 決定・動作テスト・モデルの識別子の照合（`Server::start`）が通った後に始める。識別子が DB の記録と食い違って
/// 起動を中止するときは、設定の `server.port` を一度も待受にしない。
/// 子プロセスで、HOME を一時のディレクトリに向けて起動の本体（`run_with`）を動かす（利用者の `~/.doc-db` を読まない・
/// 書かない。API キーは渡さない。ローカル推論サーバーは loopback の stub）。DB は、先に同じ stub と既定の
/// `local.model` で起動して識別子を記録しておき、子プロセスには `local.model` を変えた設定を渡す。stub は動作テストへの
/// 応答を 300 ミリ秒遅らせ、待受を先に始める実装なら、その間にポートへ確実に接続できるようにする。
/// 検出できる破り方: `TcpListener::bind` を `Server::start` の前に戻す（照合の前に待受が始まり、子プロセスの接続が成功する）。
#[tokio::test(flavor = "multi_thread")]
async fn startup_that_fails_the_identity_check_never_listens() {
    let workspace = Workspace::new();
    let home = std::env::current_dir()
        .unwrap()
        .join(&workspace.0)
        .join("home");
    fs::create_dir_all(home.join(".doc-db")).unwrap();
    let stub = Router::new().route(
        "/v1/embeddings",
        post(|body: Bytes| async move {
            sleep(Duration::from_millis(300)).await;
            let body: Value = serde_json::from_slice(&body).unwrap();
            let count = body["input"].as_array().unwrap().len();
            let data: Vec<_> = (0..count)
                .map(|index| json!({"index": index, "embedding": [1, 0, 0]}))
                .collect();
            json!({"data": data}).to_string()
        }),
    );
    let (stub_url, stub_task) = bind(stub).await;
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let stub_base = stub_url.as_str().trim_end_matches('/');
    let yaml = |model: &str| {
        format!(
            "{}\nprovider:\n  select: local\nlocal:\n  base_url: \"{stub_base}\"\n  rerank_base_url: \"{stub_base}\"\n  model: \"{model}\"\n  dim: 3\n  db_path: \"~/.doc-db/docdb.local.sqlite\"\n",
            LEGACY_YAML.replace("port: 58080", &format!("port: {port}"))
        )
    };

    // 既定のモデルで起動して、DB に識別子を記録する。
    let recorded = Config::parse(yaml("cl-nagoya/ruri-v3-310m").as_bytes(), &home).unwrap();
    drop(
        Server::start(recorded)
            .await
            .unwrap_or_else(|error| panic!("記録のための起動ができない: {error:#}")),
    );
    assert_eq!(
        identity_rows(&home.join(".doc-db/docdb.local.sqlite"))
            .into_iter()
            .find(|(name, _)| name == "model")
            .map(|(_, value)| value)
            .as_deref(),
        Some("cl-nagoya/ruri-v3-310m")
    );

    // 子プロセスには、モデルを変えた設定を渡す（識別子の照合 M-6 に失敗する）。
    fs::write(home.join(".doc-db/doc-db.yaml"), yaml("other/model")).unwrap();
    let set = vec![
        ("HOME", home.to_str().unwrap().to_owned()),
        ("DOCDB_STARTUP_PORT", port.to_string()),
    ];
    child(
        "tests::local::child_identity_mismatch",
        "identity_mismatch",
        set,
        NO_PROXY_OR_API_KEY_VARS,
    )
    .await;
    stub_task.abort();
}

/// `local_inference_requests_bypass_environment_proxies` の子プロセス側。単独で実行したときは何もしない。
#[tokio::test]
async fn child_proxy() {
    let Some(case) = child_case() else {
        return;
    };
    for name in [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
    ] {
        assert!(
            std::env::var_os(name).is_some(),
            "{name} が設定されていない"
        );
    }
    for name in NO_PROXY_VARS {
        assert!(std::env::var_os(name).is_none(), "{name} が設定されている");
    }
    let url = Url::parse(&std::env::var("DOCDB_LOCAL_STUB").unwrap()).unwrap();
    match case.as_str() {
        // 対照: 環境変数のプロキシを使う既定の HTTP クライアントなら、loopback の stub への要求もプロキシへ行く。
        "control" => {
            let response = Client::builder()
                .timeout(Duration::from_secs(5))
                .build()
                .unwrap()
                .post(url.join("v1/embeddings").unwrap())
                .json(&json!({"model": "m", "input": ["x"]}))
                .send()
                .await;
            assert!(
                response.is_err(),
                "プロキシ（接続をすぐ閉じる）を通らずに応答が返った: {response:?}"
            );
        }
        "inference" => {
            let mut cfg = base_config();
            point_local_at(&mut cfg, &url);
            let api = Inference::mock_local(&cfg).unwrap();
            api.embed_query("質問")
                .await
                .unwrap_or_else(|error| panic!("検索の文の Embedding: {error:#}"));
            let documents = api.embed_documents(&["本文"]).await;
            assert!(documents.error.is_none(), "{:?}", documents.error);
            api.rerank("q", &[chunk("a.md", "a", [1.0, 0.0, 0.0])], &[0])
                .await
                .unwrap_or_else(|error| panic!("cross-encoder の Rerank: {error:#}"));
        }
        other => panic!("未知のケース: {other}"),
    }
    println!("CHILD-OK");
}

/// SEC-402（主）（DES-004 §5.2 M-3・M-4・§6.2・§6.5）: HTTP_PROXY・HTTPS_PROXY・ALL_PROXY（と小文字）を、要求を数える
/// loopback のプロキシに向けた子プロセスで、local の Embedding（文書と検索の文）と cross-encoder の Rerank の要求は、
/// プロキシを通らずにローカル推論サーバーの stub へ直接届き、プロキシには 1 件も届かない。NO_PROXY は渡さない。
/// 対照として、既定の HTTP クライアントは、同じ環境で同じ stub への要求をプロキシへ送ることを確かめる
/// （環境変数のプロキシが効く環境で確かめていることの前提）。環境変数は親プロセスで変えない。
/// 検出できる破り方: local の HTTP クライアントから `no_proxy()` を外す（要求がプロキシへ行き、届かずに失敗する）。
#[tokio::test(flavor = "multi_thread")]
async fn local_inference_requests_bypass_environment_proxies() {
    let seen: Seen = Arc::default();
    let (url, task) = local_stub([1.0, 0.0, 0.0], Some(json!(1)), seen.clone()).await;
    let (proxy, proxy_hits, proxy_task) = proxy_counter().await;
    let mut env = proxy_env(&proxy);
    env.push(("DOCDB_LOCAL_STUB", url.to_string()));
    let test = "tests::local::child_proxy";

    child(test, "control", env.clone(), NO_PROXY_VARS).await;
    let through_proxy = proxy_hits.load(Ordering::SeqCst);
    assert!(
        through_proxy > 0,
        "対照の要求がプロキシに届かない（環境変数のプロキシが効いていない）"
    );
    assert!(
        seen.lock().unwrap().is_empty(),
        "対照の要求が stub に直接届いた"
    );

    child(test, "inference", env, NO_PROXY_VARS).await;
    task.abort();
    proxy_task.abort();
    assert_eq!(
        proxy_hits.load(Ordering::SeqCst),
        through_proxy,
        "ローカル推論サーバーへの要求がプロキシに届いた"
    );
    let paths: Vec<String> = seen
        .lock()
        .unwrap()
        .iter()
        .map(|(path, _, _)| path.clone())
        .collect();
    assert_eq!(
        paths,
        ["/v1/embeddings", "/v1/embeddings", "/rerank"],
        "Embedding（検索の文・文書）と Rerank が stub に直接届く"
    );
}

/// ERR-401（主）・CMP-401・PRV-05（DES-004 §5.2 M-14・§6.8）: local で検索の文の Embedding が失敗したとき
/// （`lexical_fallback` なし）、エラーは、識別子 `EMBEDDING_FAILED`・`data.code`・`http_status`・JSON-RPC の code が
/// openai の経路と同じ形である（エラーの object 全体が一致する）。文言は、選んだ provider から取得できなかった
/// 意味であり、OpenAI に限らない（ERR-401 の意味の変更）。
/// 検出できる破り方: local の経路で識別子か `http_status` を変える・落とす、provider ごとに文言を分ける、
/// 文言を「OpenAI から Embedding を取得できませんでした」に戻す（両経路で同じでも検出する）。
#[tokio::test]
async fn local_query_embedding_failure_keeps_the_embedding_failed_shape() {
    // 検索の文（接頭辞「検索クエリ」付き）の要求だけを HTTP 500 で失敗させる（文書の登録は通す）。
    let requests: Arc<Mutex<Vec<Vec<String>>>> = Arc::default();
    let (url, task) = length_stub("検索クエリ", requests).await;
    let workspace = Workspace::new();
    let mut cfg = base_config();
    point_local_at(&mut cfg, &url);
    use_workspace(&mut cfg, &workspace);
    let api = Inference::mock_local(&cfg).unwrap();
    let (mut mcp, mcp_task) = serve(cfg, api).await;
    mcp.tool(
        "upsert_documents",
        json!({"key": "k", "series": "main", "documents": [{"path": "a.md", "content": "# A\nalpha"}]}),
    )
    .await;
    let local = mcp
        .call(
            "query",
            json!({"key": "k", "series": "main", "query": "alpha"}),
        )
        .await;
    task.abort();
    mcp_task.abort();

    // 同じ失敗を、openai の経路（OpenAI の mock が HTTP 500 を返す）で起こす。
    let mut openai = FlakyServer::start(false).await;
    openai.mcp.sync(two_documents()).await;
    openai.set_failing(true);
    let reference = openai
        .mcp
        .call(
            "query",
            json!({"key": "test", "series": "branch", "query": "alpha"}),
        )
        .await;
    openai.finish().await;

    let error = &local["error"];
    assert_eq!(error["data"]["code"], "EMBEDDING_FAILED", "{local}");
    assert_eq!(error["data"]["http_status"], 500, "{local}");
    assert_eq!(error["code"], -32603, "{local}");
    let message = error["message"].as_str().unwrap_or_default();
    assert!(
        message.starts_with("EMBEDDING_FAILED: ")
            && message.contains("選んだ provider")
            && !message.contains("OpenAI から"),
        "文言が選んだ provider の意味でない: {local}"
    );
    assert_eq!(
        error, &reference["error"],
        "local と openai で、エラーの形が違う"
    );
}

/// EMB-403（openai の側と、接頭辞の設定）・SEC-403（DES-004 §6.2・§6.4・M-3）: openai の Embedding は、文書にも検索の文にも
/// 接頭辞を付けず、API キーを `Authorization` で送る。記録する接頭辞の行は空文字。local の接頭辞は設定の値に従う
/// （既定の値の付け方は `local_embedding_adds_purpose_prefixes_and_sends_no_credentials`）。
/// 検出できる破り方: openai にも local の接頭辞を付ける、local の接頭辞を設定から取らない（固定の文字列にする）。
#[tokio::test]
async fn openai_sends_no_prefix_and_local_prefixes_follow_the_config() {
    let seen: Seen = Arc::default();
    let sink = seen.clone();
    let openai = Router::new().route(
        "/embeddings",
        post(move |headers: axum::http::HeaderMap, body: Bytes| {
            let sink = sink.clone();
            async move {
                let body: Value = serde_json::from_slice(&body).unwrap();
                let count = body["input"].as_array().unwrap().len();
                let authorization = headers
                    .get("authorization")
                    .map(|value| value.to_str().unwrap().to_owned());
                sink.lock()
                    .unwrap()
                    .push(("/embeddings".to_owned(), authorization, body));
                let data: Vec<_> = (0..count)
                    .map(|index| json!({"index": index, "embedding": [1, 0, 0]}))
                    .collect();
                json!({"data": data}).to_string()
            }
        }),
    );
    let (openai_url, openai_task) = bind(openai).await;
    let mut cfg = base_config();
    let api = Inference::mock(&cfg, openai_url).unwrap();
    assert!(api.embed_documents(&["本文"]).await.error.is_none());
    api.embed_query("質問").await.unwrap();
    openai_task.abort();
    {
        let seen = seen.lock().unwrap();
        let inputs: Vec<Value> = seen
            .iter()
            .map(|(_, _, body)| body["input"].clone())
            .collect();
        assert_eq!(
            inputs,
            [json!(["本文"]), json!(["質問"])],
            "openai は接頭辞を付けない"
        );
        assert!(
            seen.iter()
                .all(|(_, authorization, _)| authorization.as_deref()
                    == Some("Bearer test-credential")),
            "openai は API キーを送る"
        );
    }
    let identity = api.identity();
    for name in ["query_prefix", "document_prefix", "revision"] {
        assert!(
            identity.contains(&(name, String::new())),
            "{name} は空文字: {identity:?}"
        );
    }

    let local_seen: Seen = Arc::default();
    let (local_url, local_task) = local_stub([1.0, 0.0, 0.0], None, local_seen.clone()).await;
    point_local_at(&mut cfg, &local_url);
    cfg.local.query_prefix = "query: ".to_owned();
    cfg.local.document_prefix = "passage: ".to_owned();
    let api = Inference::mock_local(&cfg).unwrap();
    assert!(api.embed_documents(&["本文"]).await.error.is_none());
    api.embed_query("質問").await.unwrap();
    local_task.abort();
    let inputs: Vec<Value> = local_seen
        .lock()
        .unwrap()
        .iter()
        .map(|(_, _, body)| body["input"].clone())
        .collect();
    assert_eq!(inputs, [json!(["passage: 本文"]), json!(["query: 質問"])]);
    let identity = api.identity();
    assert!(identity.contains(&("query_prefix", "query: ".to_owned())));
    assert!(identity.contains(&("document_prefix", "passage: ".to_owned())));
}

/// 本文の `rank-N`（N は 1 桁）から、Rerank の stub が返す点（N / 10）を決める。印が無ければ 0。
fn rank_of(text: &str) -> f64 {
    text.split("rank-")
        .nth(1)
        .and_then(|rest| rest.chars().next())
        .and_then(|digit| digit.to_digit(10))
        .map_or(0.0, |digit| f64::from(digit) / 10.0)
}

/// `rank-1`〜`rank-3` の印を持つ 3 文書を登録し、mode=all と mode=rerank の結果（文書の順）を返す。
async fn all_and_rerank_paths(cfg: Config, inference: Inference) -> (Vec<String>, Value) {
    let (mut mcp, task) = serve(cfg, inference).await;
    mcp.tool(
        "upsert_documents",
        json!({"key": "k", "series": "main", "documents": [
            {"path": "a.md", "content": "# A\nneedle rank-1"},
            {"path": "b.md", "content": "# B\nneedle rank-2"},
            {"path": "c.md", "content": "# C\nneedle rank-3"},
        ]}),
    )
    .await;
    let query = |mode: &str| json!({"key": "k", "series": "main", "query": "needle", "mode": mode});
    let all = mcp.tool("query", query("all")).await;
    let reranked = mcp.tool("query", query("rerank")).await;
    task.abort();
    (paths_of(&all), reranked)
}

/// RR-401（主）（DES-004 §4.2・§6.5、S4）: mode=rerank の検索（server 経由）は、local なら cross-encoder（`/rerank`）、
/// openai なら LLM（`chat/completions`）で並べ替え、点の高い順に返す。並べ替えた順は、mode=all の順と違う
/// （stub は、mode=all で後ろに来る文書ほど高い点を返す）。各 hit の `score` は Rerank の点。
/// 検出できる破り方: provider と Rerank の組み合わせを取り違える（local で LLM を呼ぶ・openai で cross-encoder を呼ぶ）、
/// Rerank の点で並べない。
#[tokio::test]
async fn rerank_mode_uses_the_cross_encoder_for_local_and_the_llm_for_openai() {
    // local: cross-encoder の stub。点は本文の rank-N から決める。
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let (embed_calls, rerank_calls) = (calls.clone(), calls.clone());
    let local = Router::new()
        .route(
            "/v1/embeddings",
            post(move |body: Bytes| {
                let calls = embed_calls.clone();
                async move {
                    calls.lock().unwrap().push("/v1/embeddings".to_owned());
                    let body: Value = serde_json::from_slice(&body).unwrap();
                    let count = body["input"].as_array().unwrap().len();
                    let data: Vec<_> = (0..count)
                        .map(|index| json!({"index": index, "embedding": [1, 0, 0]}))
                        .collect();
                    json!({"data": data}).to_string()
                }
            }),
        )
        .route(
            "/rerank",
            post(move |body: Bytes| {
                let calls = rerank_calls.clone();
                async move {
                    calls.lock().unwrap().push("/rerank".to_owned());
                    let body: Value = serde_json::from_slice(&body).unwrap();
                    let rows: Vec<_> = body["texts"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .enumerate()
                        .map(|(index, text)| json!({"index": index, "score": rank_of(text.as_str().unwrap())}))
                        .collect();
                    json!(rows).to_string()
                }
            }),
        );
    let (local_url, local_task) = bind(local).await;
    let workspace = Workspace::new();
    let mut cfg = base_config();
    point_local_at(&mut cfg, &local_url);
    use_workspace(&mut cfg, &workspace);
    let api = Inference::mock_local(&cfg).unwrap();
    let (all, reranked) = all_and_rerank_paths(cfg, api).await;
    local_task.abort();
    assert_eq!(paths_of(&reranked), ["c.md", "b.md", "a.md"], "{reranked}");
    assert_ne!(
        all,
        paths_of(&reranked),
        "並べ替えが起きていない（mode=all と同じ順）"
    );
    assert_eq!(reranked["results"][0]["score"], 0.3, "{reranked}");
    assert_eq!(reranked["provider"], "local");
    assert!(
        calls.lock().unwrap().iter().any(|path| path == "/rerank"),
        "cross-encoder が呼ばれていない"
    );

    // openai: LLM の stub。点は候補の preview の rank-N から決める。
    let llm_calls = Arc::new(AtomicUsize::new(0));
    let counter = llm_calls.clone();
    let openai = Router::new()
        .route(
            "/embeddings",
            post(|body: Bytes| async move {
                let body: Value = serde_json::from_slice(&body).unwrap();
                let count = body["input"].as_array().unwrap().len();
                let data: Vec<_> = (0..count)
                    .map(|index| json!({"index": index, "embedding": [1, 0, 0]}))
                    .collect();
                json!({"data": data}).to_string()
            }),
        )
        .route(
            "/chat/completions",
            post(move |body: Bytes| {
                let counter = counter.clone();
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    let body: Value = serde_json::from_slice(&body).unwrap();
                    let input: Value =
                        serde_json::from_str(body["messages"][1]["content"].as_str().unwrap())
                            .unwrap();
                    let ranking: Vec<_> = input["candidates"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|candidate| {
                            json!({"id": candidate["id"], "score": rank_of(candidate["preview"].as_str().unwrap())})
                        })
                        .collect();
                    let content = json!({"ranking": ranking}).to_string();
                    json!({"choices": [{"message": {"content": content}}]}).to_string()
                }
            }),
        );
    let (openai_url, openai_task) = bind(openai).await;
    let workspace = Workspace::new();
    let mut cfg = base_config();
    use_workspace(&mut cfg, &workspace);
    let api = Inference::mock(&cfg, openai_url).unwrap();
    let (all, reranked) = all_and_rerank_paths(cfg, api).await;
    openai_task.abort();
    assert_eq!(paths_of(&reranked), ["c.md", "b.md", "a.md"], "{reranked}");
    assert_ne!(
        all,
        paths_of(&reranked),
        "並べ替えが起きていない（mode=all と同じ順）"
    );
    assert_eq!(reranked["results"][0]["score"], 0.3, "{reranked}");
    assert_eq!(reranked["provider"], "openai");
    assert!(llm_calls.load(Ordering::SeqCst) > 0, "LLM が呼ばれていない");
}

/// local の推論窓口で search::run を実行する。質問の Embedding は [1,0,0]。`/rerank` は、要求の本文を
/// `rerank` に渡し、`Some(行の並び)` ならそれを返し、`None` なら HTTP 500 を返す。
/// `rerank.factor` は `factor`、`local.batch_size` は `base_config` の 2。
/// 戻り値は（結果, `/rerank` が受けた要求の本文の並び）。
async fn local_search(
    chunks: Vec<store::Chunk>,
    top: usize,
    factor: usize,
    literals: &[&str],
    rerank: fn(&Value) -> Option<Value>,
) -> (Value, Vec<Value>) {
    let bodies = Arc::new(Mutex::new(Vec::<Value>::new()));
    let sink = bodies.clone();
    let app = Router::new()
        .route(
            "/v1/embeddings",
            post(|body: Bytes| async move {
                let body: Value = serde_json::from_slice(&body).unwrap();
                let count = body["input"].as_array().unwrap().len();
                let data: Vec<_> = (0..count)
                    .map(|index| json!({"index": index, "embedding": [1, 0, 0]}))
                    .collect();
                json!({"data": data}).to_string()
            }),
        )
        .route(
            "/rerank",
            post(move |body: Bytes| {
                let sink = sink.clone();
                async move {
                    let body: Value = serde_json::from_slice(&body).unwrap();
                    let reply = rerank(&body);
                    sink.lock().unwrap().push(body);
                    match reply {
                        Some(rows) => (axum::http::StatusCode::OK, rows.to_string()),
                        None => (
                            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                            "boom".to_owned(),
                        ),
                    }
                }
            }),
        );
    let (url, task) = bind(app).await;
    let mut cfg = base_config();
    point_local_at(&mut cfg, &url);
    cfg.rerank.factor = factor;
    let api = Inference::mock_local(&cfg).unwrap();
    let request = search::Query {
        text: "needle".to_owned(),
        mode: Mode::Rerank,
        top,
        literals: literals
            .iter()
            .map(|literal| (*literal).to_owned())
            .collect(),
        lexical_fallback: false,
    };
    let result = search::run(chunks, request, &cfg.bm25, &api).await.unwrap();
    task.abort();
    let bodies = bodies.lock().unwrap().clone();
    (serde_json::to_value(result).unwrap(), bodies)
}

/// RR-402（local の側）（DES-004 §4.2・§6.5、S4a）: local の cross-encoder の Rerank が失敗すると（予備は無い）、
/// Rerank をスキップし、合算した順のまま返し、失敗を warnings に記録する。
/// （openai の側は `openai_rerank_failure_without_explicit_local_rerank_keeps_merged_order`。）
/// 検出できる破り方: local の Rerank の失敗で検索をエラーにする、警告を出さない、順序を崩す。
#[tokio::test]
async fn local_rerank_failure_keeps_the_merged_order_with_a_warning() {
    let chunks = || {
        vec![
            chunk("p0", "needle", [1.0, 0.0, 0.0]),
            chunk("p1", "needle", [1.0, 1.0, 0.0]),
            chunk("p2", "needle", [1.0, 2.0, 0.0]),
        ]
    };
    let (result, bodies) = local_search(chunks(), 10, 3, &["needle"], |_| None).await;
    assert!(!bodies.is_empty(), "Rerank が呼ばれていない");
    assert_eq!(
        paths_of(&result),
        ["p0", "p1", "p2"],
        "合算した順のまま: {result}"
    );
    let warnings = result["warnings"].to_string();
    assert!(
        warnings.contains("rerank failed, kept merged order") && warnings.contains("HTTP 500"),
        "{warnings}"
    );
    assert_eq!(result["results"][0]["score_breakdown"]["rerank"], 0.0);
}

/// RR-403（local の側）（DES-004 §6.5）: cross-encoder に渡す候補は、合算した順の先頭 `top_n × rerank.factor` 件まで
/// （top 2 × factor 2 = 4 件。5 件目は送らず、Rerank した候補の後ろに残る）。`local.batch_size`（2）件ずつ分けて送る。
/// 渡す本文は文字数で切り詰める（1000 文字）。
/// （openai の側は `rerank_sends_top_n_times_factor_candidates_and_keeps_the_rest_after_them`・
/// `rerank_truncates_preview_by_characters_for_japanese`。）
/// 検出できる破り方: 上限を超えて送る、受付の上限を超える件数を 1 回で送る、本文を切り詰めない。
#[tokio::test]
async fn local_rerank_sends_at_most_top_n_times_factor_in_batches_and_truncates_by_characters() {
    let long = format!("needle p0 {}", "あ".repeat(3000));
    let chunks = vec![
        chunk("p0", &long, [1.0, 0.0, 0.0]),
        chunk("p1", "needle p1", [1.0, 1.0, 0.0]),
        chunk("p2", "needle p2", [1.0, 2.0, 0.0]),
        chunk("p3", "needle p3", [1.0, 3.0, 0.0]),
        chunk("p4", "needle p4", [1.0, 4.0, 0.0]),
    ];
    let (result, bodies) = local_search(chunks, 2, 2, &["needle"], |body| {
        let rows: Vec<_> = (0..body["texts"].as_array().unwrap().len())
            .map(|index| json!({"index": index, "score": 0.5}))
            .collect();
        Some(json!(rows))
    })
    .await;
    assert_eq!(result["stage_stats"]["rerank_candidates"], 4, "{result}");
    let sizes: Vec<usize> = bodies
        .iter()
        .map(|body| body["texts"].as_array().unwrap().len())
        .collect();
    assert_eq!(sizes, [2, 2], "batch_size（2）ずつ、合計 4 件");
    let sent: Vec<String> = bodies
        .iter()
        .flat_map(|body| body["texts"].as_array().unwrap().clone())
        .map(|text| text.as_str().unwrap().to_owned())
        .collect();
    let paths = paths_of(&result);
    let unsent = paths.last().unwrap();
    assert!(
        sent.iter()
            .all(|text| !text.contains(&format!("needle {unsent}"))),
        "送っていない候補（{unsent}）が最後に残る: {result}"
    );
    let truncated = sent
        .iter()
        .find(|text| text.contains("needle p0"))
        .expect("長い本文の候補を送っていない");
    assert_eq!(truncated.chars().count(), 1000, "1000 文字で切り詰める");
    assert!(
        long.starts_with(truncated.trim_start()),
        "元の本文の先頭部分"
    );
}

/// RR-404（local の側）（DES-004 §6.5）: cross-encoder が、点を返さなかった候補・範囲外の識別子・不正な点（範囲外）を
/// 返したら、黙って捨てず、件数と内容（識別子）を warnings に記録する。点を得られなかった候補は、合算した順を保って
/// 点を得た候補の後ろに置く。点を得た候補の `score` は Rerank の点。
/// （openai の側は `rerank_candidates_without_a_score_are_reported_and_placed_after_the_scored_ones` ほか。）
/// 検出できる破り方: 不正な行を黙って捨てる、点の無い候補を前に置く、範囲外の点を受け入れる。
#[tokio::test]
async fn local_rerank_reports_missing_out_of_range_and_invalid_scores() {
    // 合算した順は missing・bad・valid（emb の高い順）。batch は [missing, bad]・[valid]。
    let chunks = vec![
        chunk("missing", "needle missing", [1.0, 0.0, 0.0]),
        chunk("bad", "needle bad", [1.0, 1.0, 0.0]),
        chunk("valid", "needle valid", [1.0, 2.0, 0.0]),
    ];
    let (result, bodies) = local_search(chunks, 10, 3, &["needle"], |body| {
        let texts = body["texts"].as_array().unwrap();
        let mut rows = Vec::new();
        for (index, text) in texts.iter().enumerate() {
            let text = text.as_str().unwrap();
            if text.contains("valid") {
                rows.push(json!({"index": index, "score": 0.8}));
            } else if text.contains("bad") {
                // 範囲（0〜1）外の点。
                rows.push(json!({"index": index, "score": 1.5}));
            }
            // missing には点を返さない。
        }
        if texts
            .iter()
            .any(|text| text.as_str().unwrap().contains("missing"))
        {
            // 範囲外の識別子（この batch の候補は 2 件）。
            rows.push(json!({"index": 99, "score": 0.5}));
        }
        Some(json!(rows))
    })
    .await;
    assert_eq!(bodies.len(), 2, "batch_size（2）ずつ送る");
    assert_eq!(paths_of(&result), ["valid", "missing", "bad"], "{result}");
    assert_eq!(result["results"][0]["score"], 0.8, "{result}");
    let warnings = result["warnings"].to_string();
    assert!(
        warnings.contains(
            "rerank dropped_ids=[0,1,99] (3 dropped; 2 of 3 candidates had no valid score)"
        ),
        "{warnings}"
    );
}
