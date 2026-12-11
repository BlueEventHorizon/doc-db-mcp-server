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

use super::spec::chunk;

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
    // 1 回目（2 件）: index 0 は 0.9、index 1 は範囲外の点。2 回目（1 件）: index 0 は 0.5、index 5 は範囲外の index。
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
    assert!(
        outcome.dropped.contains(&"1".to_owned()),
        "{:?}",
        outcome.dropped
    );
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
    for url in [
        "http://10.0.0.1:8080",
        "http://192.168.1.2:8080",
        "https://127.0.0.1:8080",
        "http://user:pw@127.0.0.1:8080",
    ] {
        let mutated = format!("{yaml}\nlocal:\n  base_url: \"{url}\"\n");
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
        let mutated = format!("{yaml}\nlocal:\n  base_url: \"{url}\"\n");
        assert!(
            Config::parse(mutated.as_bytes(), Path::new("/")).is_ok(),
            "{url} は受理されるはず"
        );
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

    let db = Connection::open(&db_path).unwrap();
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
    Connection::open(&db_path)
        .unwrap()
        .execute_batch(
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
