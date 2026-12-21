use axum::{body::Bytes, routing::post};
use reqwest::{Client, Response, Url};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};
use tokio::{
    net::TcpListener,
    task::JoinHandle,
    time::{Duration, sleep},
};

use super::{
    Router, StreamableHttpServerConfig, config::Config, network::Inference, router, server::Server,
};

// 要件・設計の記述を 1 つずつ確かめるテスト（rust/tests/spec.rs）。
mod spec;
// 必須テストの補強（rust/tests/coverage.rs）。
mod coverage;
// 曖昧だった要件を確定した内容で固定するテスト（rust/tests/ambiguity.rs）。
mod ambiguity;
// 対応表で未検証だった要件の確認（rust/tests/coverage3.rs）。
mod compat;
mod coverage3;
// 内容から決まる偽の Embedding と、それを使う現実的な検索のテスト（rust/tests/fake_embed.rs・realistic.rs）。
mod fake_embed;
mod realistic;
// 審査で「欠けている観点」とされた要件の側面のテスト（rust/tests/gaps.rs）。
mod gaps;
mod strengthen;
// 本文をコピーして DB に置かない（rust/tests/source.rs）。
mod doclink;
mod fileid;
mod source;
// APP-004 / DES-004 ローカル推論（rust/tests/local.rs）。
mod local;

struct Workspace(PathBuf);

impl Workspace {
    fn new() -> Self {
        let path = Path::new(".temp").join(format!("rust-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_dir_all(&self.0) {
            eprintln!("テストディレクトリの削除に失敗しました: {error}");
        }
    }
}

fn seed_legacy_sqlite(path: &Path, content: &str) {
    let db = Connection::open(path).unwrap();
    db.execute_batch(include_str!("schema.sql")).unwrap();
    db.execute_batch(
        "ALTER TABLE keys DROP COLUMN trashed_at;
        ALTER TABLE keys DROP COLUMN last_synced_at;
        INSERT INTO keys (key,doc_count,last_accessed_at,last_updated_at)
        VALUES ('test',1,'2026-01-01T00:00:00Z','2026-01-01T00:00:00Z');",
    )
    .unwrap();
    let hash = "eaf91445faaf2d667930e54d4c2d34f3e9584e160cf998d0ad4836315eeb2e9d";
    db.execute("INSERT INTO records VALUES (1,'test','guide.md',?1,'2026-01-01T00:00:00Z','2026-01-01T00:00:00Z')", [hash]).unwrap();
    db.execute("INSERT INTO chunks VALUES (1,1,0,'見出し',?1)", [content])
        .unwrap();
    db.execute("INSERT INTO series_keys VALUES (1,'main')", [])
        .unwrap();
    let vector: Vec<u8> = [1.0_f32, 0.0, 0.0]
        .into_iter()
        .flat_map(f32::to_le_bytes)
        .collect();
    db.execute("INSERT INTO embeddings VALUES (1,?1,3)", params![vector])
        .unwrap();
}

#[test]
fn open_adds_chunks_record_index_to_existing_database() {
    let workspace = Workspace::new();
    let path = workspace.0.join("old.sqlite");
    // インデックスが無い旧スキーマの DB（v0.4.1 以前に作られたもの）を用意する。
    let db = Connection::open(&path).unwrap();
    db.execute_batch(include_str!("schema.sql")).unwrap();
    db.execute_batch("DROP INDEX IF EXISTS chunks_record_id;")
        .unwrap();
    drop(db);

    let plan = |path: &Path| -> Vec<String> {
        let db = Connection::open(path).unwrap();
        let mut stmt = db
            .prepare("EXPLAIN QUERY PLAN DELETE FROM chunks WHERE record_id=?1")
            .unwrap();
        stmt.query_map([1], |row| row.get::<_, String>(3))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert!(
        plan(&path)
            .iter()
            .any(|step| step.starts_with("SCAN chunks"))
    );

    drop(crate::store::Store::open(path.to_str().unwrap(), 3).unwrap());
    let steps = plan(&path);
    assert!(
        steps.iter().all(|step| !step.starts_with("SCAN chunks")),
        "chunks が全件走査になっている: {steps:?}"
    );
}

async fn bind(app: Router) -> (Url, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, task)
}

struct Mcp {
    client: Client,
    url: Url,
    session: Option<String>,
    id: u32,
}

impl Mcp {
    async fn post(&mut self, method: &str, params: Value) -> Response {
        self.id += 1;
        let payload = if method == "notifications/initialized" {
            json!({"jsonrpc": "2.0", "method": method})
        } else {
            json!({"jsonrpc": "2.0", "id": self.id, "method": method, "params": params})
        };
        let mut request = self
            .client
            .post(self.url.clone())
            .header("Accept", "application/json, text/event-stream")
            .json(&payload);
        if let Some(session) = &self.session {
            request = request.header("Mcp-Session-Id", session);
        }
        request.send().await.unwrap()
    }

    async fn call(&mut self, name: &str, args: Value) -> Value {
        let response = self
            .post("tools/call", json!({"name": name, "arguments": args}))
            .await;
        mcp_body(response).await
    }

    async fn tool(&mut self, name: &str, args: Value) -> Value {
        let response = self.call(name, args).await;
        assert!(response.get("error").is_none(), "{response}");
        response["result"]["structuredContent"].clone()
    }

    async fn sync(&mut self, documents: Value) -> Value {
        let result = self
            .tool(
                "sync_documents",
                json!({"key":"test","series":"branch","documents":documents}),
            )
            .await;
        let id = result["job_id"].as_str().unwrap();
        // Embedding の再試行（約 3 秒）を含めて待てる長さにする。
        for _ in 0..2000 {
            let status = self.tool("get_sync_status", json!({"job_id":id})).await;
            if status["status"] != "running" {
                assert_eq!(status["status"], "done", "{status}");
                return status;
            }
            sleep(Duration::from_millis(10)).await;
        }
        panic!("同期タイムアウト");
    }
}

async fn mcp_body(response: Response) -> Value {
    let status = response.status();
    let body = response.text().await.unwrap();
    assert!(status.is_success(), "{status} {body}");
    if let Ok(json) = serde_json::from_str(&body) {
        return json;
    }
    let data = body
        .lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .find(|line| !line.trim().is_empty())
        .unwrap_or_else(|| panic!("{body}"));
    serde_json::from_str(data).unwrap()
}

/// 要件 ID（HTTP 越しの一通りの契約）: PRE-02 / NFR-03（MCP の HTTP transport での初期化と tools/list）、DIF-02（同一内容の再 upsert は Embedding を呼ばない）、SYN-01 / SYN-03（空の desired-state の受理と、欠落 path の即時切り離し）、QRY-OUT-03、RR-01、GC-01、MNG-02 / TRS-02 / TRS-05 / ERR-01（ゴミ箱への投入・KEY_TRASHED・復活）。
#[tokio::test]
async fn streamable_http_preserves_go_database_and_sync_contract() {
    let workspace = Workspace::new();
    let path = workspace.0.join("legacy.sqlite");
    let content = "# 見出し\nＡＰＰ-001 の仕様";
    seed_legacy_sqlite(&path, content);
    let mut cfg = Config::parse(include_bytes!("../doc-db.yaml.example"), Path::new("/")).unwrap();
    cfg.server.db_path = path.to_string_lossy().into_owned();
    cfg.embedding.dim = 3;

    let embed_calls = Arc::new(AtomicUsize::new(0));
    let calls = embed_calls.clone();
    let mock = Router::new()
        .route("/embeddings", post(move |body: Bytes| {
            let calls = calls.clone();
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                let body: Value = serde_json::from_slice(&body).unwrap();
                let inputs = body["input"].as_array().unwrap();
                let data: Vec<_> = (0..inputs.len()).rev().map(|index| json!({"index":index,"embedding":[1,0,0]})).collect();
                json!({"data":data}).to_string()
            }
        }))
        .route("/chat/completions", post(|| async {
            json!({"choices":[{"message":{"content":"{\"ranking\":[{\"id\":\"0\",\"score\":0.8}]}"}}]}).to_string()
        }));
    let (api_url, api_task) = bind(mock).await;
    let inference = Inference::mock(&cfg, api_url).unwrap();
    let server = Server::with_inference(cfg, inference).unwrap();
    let options = StreamableHttpServerConfig::default().enforce_origin_validation();
    let (url, task) = bind(router(server.clone(), options)).await;
    let mut mcp = Mcp {
        client: Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(8))
            .build()
            .unwrap(),
        url: url.join("mcp").unwrap(),
        id: 0,
        session: None,
    };
    let initialize = json!({"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"test","version":"1"}});
    let browser = mcp
        .client
        .post(mcp.url.clone())
        .header("Accept", "application/json, text/event-stream")
        .header("Origin", "https://example.com")
        .json(&json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":initialize}))
        .send()
        .await
        .unwrap();
    assert_eq!(browser.status(), reqwest::StatusCode::FORBIDDEN);
    let response = mcp.post("initialize", initialize).await;
    mcp.session = response
        .headers()
        .get("Mcp-Session-Id")
        .map(|header| header.to_str().unwrap().to_owned());
    assert!(mcp.session.is_some());
    assert_eq!(
        mcp_body(response).await["result"]["protocolVersion"],
        "2025-03-26"
    );
    assert!(
        mcp.post("notifications/initialized", Value::Null)
            .await
            .status()
            .is_success()
    );
    assert_eq!(
        mcp_body(mcp.post("tools/list", json!({})).await).await["result"]["tools"]
            .as_array()
            .unwrap()
            .len(),
        11
    );

    let documents = json!([{"path":"guide.md","content":content}]);
    let inputs = json!({"key":"test","series":"branch","documents":documents});
    assert_eq!(mcp.tool("upsert_documents", inputs).await["skipped"], 1);
    assert_eq!(embed_calls.load(Ordering::SeqCst), 0);

    let query = |mode| json!({"key":"test","series":"branch","query":"APP-001","mode":mode});
    // all は、質問から検出した特殊な語（ID。SPC-01）と literals に指定した語を grep する。
    let with_literals =
        json!({"key":"test","series":"branch","query":"APP-001","literals":["APP-001"]});
    let result = mcp.tool("query", with_literals).await;
    assert_eq!(
        result["results"][0]["origin_signals"],
        json!(["emb", "lex", "grep"])
    );
    // literals を指定しなくても、質問中の ID（APP-001）は自動で grep される。
    let result = mcp.tool("query", query("all")).await;
    assert_eq!(
        result["results"][0]["origin_signals"],
        json!(["emb", "lex", "grep"])
    );
    assert_eq!(
        result["results"][0]["series_keys"],
        json!(["branch", "main"])
    );
    let result = mcp.tool("query", query("rerank")).await;
    assert_eq!(result["results"][0]["score"], 0.8);
    for mode in ["emb", "lex", "grep", "hybrid"] {
        assert_eq!(
            mcp.tool("query", query(mode)).await["results"][0]["path"],
            "guide.md"
        );
    }

    let replacement = json!([{"path":"new.md","content":"新しい文書"}]);
    let result = mcp.sync(replacement).await;
    assert_eq!(result["processed"], 1);
    assert_eq!(result["deleted_paths_marked"], 0); // main が guide.md を参照している。
    assert_eq!(mcp.tool("query", query("grep")).await["results"], json!([]));
    let result = mcp.sync(json!([])).await;
    assert_eq!(result["deleted_paths_marked"], 1);
    let calls_before = embed_calls.load(Ordering::SeqCst);
    assert_eq!(
        mcp.sync(json!([{"path":"new.md","content":"新しい文書"}]))
            .await["skipped"],
        1
    );
    assert_eq!(embed_calls.load(Ordering::SeqCst), calls_before);

    let branches = json!({"key":"test","series":"branch"});
    assert_eq!(
        mcp.tool("schedule_delete_series", branches.clone()).await["already_scheduled"],
        false
    );
    assert_eq!(
        mcp.tool("schedule_delete_series", branches.clone()).await["already_scheduled"],
        true
    );
    assert_eq!(
        mcp.tool("trash_index", json!({"key":"test"})).await["trashed"],
        true
    );
    assert_eq!(
        mcp.call("query", query("grep")).await["error"]["data"]["code"],
        "KEY_TRASHED"
    );
    assert_eq!(
        mcp.tool("list_indexes", json!({})).await["indexes"],
        json!([])
    );
    assert_eq!(
        mcp.tool("list_trashed_indexes", json!({})).await["indexes"][0]["key"],
        "test"
    );
    assert_eq!(
        mcp.tool("restore_index", json!({"key":"test"})).await["restored"],
        true
    );
    assert_eq!(
        mcp.tool(
            "delete_documents",
            json!({"key":"test","series":"branch","paths":["new.md"]})
        )
        .await["deleted"],
        1
    );
    assert_eq!(
        mcp.tool("delete_series", branches).await["removed_records"],
        0
    );

    // 同梱 Python クライアントを変更せずに Go 版と同じ応答を読めることを確認する。
    let client_script = r#"
import sys
sys.path.insert(0, '.claude/skills/query-doc-db/scripts')
import docdb_client
client = docdb_client.Client(5)
client.url = sys.argv[1]
client.initialize()
assert client.call('list_indexes', {})['indexes'][0]['series'] == ['main']
"#;
    let url = mcp.url.to_string();
    let output = tokio::task::spawn_blocking(move || {
        std::process::Command::new("python3")
            .args(["-c", client_script, &url])
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    server.stop_jobs().await;
    task.abort();
    api_task.abort();
}

/// 失敗と復旧を切り替えられる OpenAI の mock。呼ばれた入力の件数を記録する。
struct FlakyEmbeddings {
    fail: Arc<std::sync::atomic::AtomicBool>,
    inputs: Arc<std::sync::Mutex<Vec<usize>>>,
}

impl FlakyEmbeddings {
    fn router(&self) -> Router {
        let (fail, inputs) = (self.fail.clone(), self.inputs.clone());
        Router::new().route(
            "/embeddings",
            post(move |body: Bytes| {
                let (fail, inputs) = (fail.clone(), inputs.clone());
                async move {
                    let body: Value = serde_json::from_slice(&body).unwrap();
                    let count = body["input"].as_array().unwrap().len();
                    inputs.lock().unwrap().push(count);
                    if fail.load(Ordering::SeqCst) {
                        return (
                            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                            "{}".to_owned(),
                        );
                    }
                    let data: Vec<_> = (0..count)
                        .map(|index| json!({"index":index,"embedding":[1,0,0]}))
                        .collect();
                    (axum::http::StatusCode::OK, json!({"data":data}).to_string())
                }
            }),
        )
    }

    fn calls(&self) -> Vec<usize> {
        self.inputs.lock().unwrap().clone()
    }
}

async fn connect(url: Url) -> Mcp {
    let mut mcp = Mcp {
        client: Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(30))
            .build()
            .unwrap(),
        url,
        id: 0,
        session: None,
    };
    let initialize = json!({"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"test","version":"1"}});
    let response = mcp.post("initialize", initialize).await;
    mcp.session = response
        .headers()
        .get("Mcp-Session-Id")
        .map(|header| header.to_str().unwrap().to_owned());
    mcp_body(response).await;
    mcp.post("notifications/initialized", Value::Null).await;
    mcp
}

/// 同梱 Python クライアントで desired-state 同期を実行し、最終のジョブ状態を返す。
async fn python_sync(url: &Url, documents: &Value) -> Value {
    let script = r#"
import json, sys
sys.path.insert(0, '.claude/skills/update-db-specs/scripts')
import docdb_client
client = docdb_client.Client(30)
client.url = sys.argv[1]
client.initialize()
result = docdb_client.sync_and_wait(client, 'test', 'branch', json.loads(sys.argv[2]), 30, 0.05)
print(json.dumps(result, ensure_ascii=False))
"#;
    let (url, documents) = (url.to_string(), documents.to_string());
    let output = tokio::task::spawn_blocking(move || {
        std::process::Command::new("python3")
            .args(["-c", script, &url, &documents])
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

// ---- Embedding の失敗と復旧（UPS-OUT / ERR-01 / SYN-02 / DIF-02 / DES §10.2） ----
//
// 以前は 1 本のテストに 6 段階を詰めていた。要件ごとの独立したテストに分けてある
// （失敗したとき、どの要件が壊れたかが分かる）。

const TWO_CHUNKS: &str = "# B\nfirst\n\n## B2\nsecond";

/// 同じ内容の 2 文書（a.md は 1 チャンク、b.md は 2 チャンク。計 3 チャンク）。
fn two_documents() -> Value {
    json!([
        {"path":"a.md","content":"# A\nalpha"},
        {"path":"b.md","content":TWO_CHUNKS},
    ])
}

/// Embedding の失敗と復旧を切り替えられる mock を使う、MCP 経由のサーバー。
struct FlakyServer {
    _workspace: Workspace,
    path: PathBuf,
    flaky: FlakyEmbeddings,
    server: Server,
    url: Url,
    mcp: Mcp,
    tasks: Vec<JoinHandle<()>>,
}

impl FlakyServer {
    async fn start(failing: bool) -> Self {
        let workspace = Workspace::new();
        let path = workspace.0.join("flaky.sqlite");
        let mut cfg =
            Config::parse(include_bytes!("../doc-db.yaml.example"), Path::new("/")).unwrap();
        cfg.server.db_path = path.to_string_lossy().into_owned();
        cfg.embedding.dim = 3;
        let flaky = FlakyEmbeddings {
            fail: Arc::new(std::sync::atomic::AtomicBool::new(failing)),
            inputs: Arc::default(),
        };
        let (api_url, api_task) = bind(flaky.router()).await;
        let inference = Inference::mock(&cfg, api_url).unwrap();
        let server = Server::with_inference(cfg, inference).unwrap();
        let options = StreamableHttpServerConfig::default().enforce_origin_validation();
        let (url, task) = bind(router(server.clone(), options)).await;
        let url = url.join("mcp").unwrap();
        let mcp = connect(url.clone()).await;
        Self {
            _workspace: workspace,
            path,
            flaky,
            server,
            url,
            mcp,
            tasks: vec![task, api_task],
        }
    }

    fn set_failing(&self, failing: bool) {
        self.flaky.fail.store(failing, Ordering::SeqCst);
    }

    /// これまでに Embedding へ送った入力（テキスト）の総数。
    fn embedded_inputs(&self) -> usize {
        self.flaky.calls().iter().sum()
    }

    fn embeddings(&self) -> i64 {
        Connection::open(&self.path)
            .unwrap()
            .query_row("SELECT COUNT(*) FROM embeddings", [], |row| row.get(0))
            .unwrap()
    }

    async fn finish(self) {
        self.server.stop_jobs().await;
        for task in self.tasks {
            task.abort();
        }
    }
}

/// UPS-OUT-01 / UPS-OUT-02 / ERR-01 / EMB-01 / DES §10.2: Embedding の失敗でも、同期のジョブは完了（done）し、
/// 文書ごとの失敗を、識別子（`code`）と、Embedding が欠けたチャンクの位置（`skipped_chunks`）つきで報告する。
/// 識別子は、Embedding の失敗が `EMBEDDING_FAILED`、それ以外（読めない `local_path` など）が `INTERNAL_ERROR`。
/// 文言は公開契約でない（ERR-01）ので、見ない。`errors`（文字列の一覧）は、失敗した文書の数だけある。
/// 検出できる破り方: 識別子を付けない／ジョブを failed にする／欠けた位置を報告しない／Embedding なしの文書を登録済みにする。
#[tokio::test]
async fn embedding_failure_in_sync_is_reported_per_document_with_identifiers() {
    let mut server = FlakyServer::start(true).await;
    let documents = json!([
        {"path":"a.md","content":"# A\nalpha"},
        {"path":"b.md","content":TWO_CHUNKS},
        {"path":"missing.md","local_path":"/nonexistent/doc-db-test.md"},
    ]);
    let job = server.mcp.sync(documents).await;
    assert_eq!(job["status"], "done", "{job}");
    assert_eq!(job["processed"], 2, "{job}");
    assert_eq!(job["failed"], 1, "{job}");
    let errors = job["document_errors"].as_array().unwrap();
    let find = |path: &str| {
        errors
            .iter()
            .find(|error| error["path"] == path)
            .unwrap_or_else(|| panic!("{path}: {job}"))
            .clone()
    };
    assert_eq!(find("a.md")["code"], "EMBEDDING_FAILED");
    assert_eq!(find("a.md")["skipped_chunks"], json!([0]));
    assert_eq!(find("b.md")["code"], "EMBEDDING_FAILED");
    assert_eq!(find("b.md")["skipped_chunks"], json!([0, 1]));
    assert_eq!(find("missing.md")["code"], "INTERNAL_ERROR");
    // 既存の errors（文字列の一覧）も、失敗した文書の数だけある（文言は見ない）。
    let texts = job["errors"].as_array().unwrap();
    assert_eq!(texts.len(), 3, "{job}");
    assert!(texts.iter().all(Value::is_string), "{job}");
    assert_eq!(server.embeddings(), 0, "失敗した Embedding は保存されない");
    server.finish().await;
}

/// ERR-01 / FNC-003: 質問の Embedding の失敗は、`error.data.code`（`EMBEDDING_FAILED`）で判別できる。
/// Embedding を使う mode（emb・all・hybrid・rerank）のすべてで、既定では、同じ識別子のエラーになる
/// （doc-link は、この識別子で別の検索へ切り替える。縮退してはならない）。上流の HTTP 状態は `http_status` に載る。
/// 検出できる破り方: ある mode で識別子を付けない／縮退を既定にする。
#[tokio::test]
async fn query_embedding_failure_is_coded_in_every_embedding_mode() {
    let mut server = FlakyServer::start(true).await;
    server.mcp.sync(two_documents()).await;
    for mode in ["emb", "all", "hybrid", "rerank"] {
        let response = server
            .mcp
            .call(
                "query",
                json!({"key":"test","series":"branch","query":"alpha","mode":mode,"top_n":20}),
            )
            .await;
        assert_eq!(
            response["error"]["data"]["code"], "EMBEDDING_FAILED",
            "{mode}: {response}"
        );
        assert_eq!(response["error"]["data"]["http_status"], 500, "{mode}");
        assert_eq!(response["error"]["code"], -32603, "{mode}");
    }
    server.finish().await;
}

/// QRY-DEG-01: `lexical_fallback: true` を MCP の引数として渡した呼び出し側だけが、`all` / `rerank` で、
/// Embedding が失敗しても、語彙一致と全文 GREP の結果を、警告つきで受け取る。`emb` は、指定しても、エラー。
/// 検出できる破り方: 引数が `search::run` に届かない（配線の漏れ）／警告を出さない／`emb` まで縮退する。
#[tokio::test]
async fn lexical_fallback_argument_reaches_the_query_through_mcp() {
    let mut server = FlakyServer::start(true).await;
    server.mcp.sync(two_documents()).await;
    for mode in ["all", "rerank"] {
        let result = server
            .mcp
            .tool(
                "query",
                json!({"key":"test","series":"branch","query":"alpha","mode":mode,"lexical_fallback":true}),
            )
            .await;
        assert_eq!(result["results"][0]["path"], "a.md", "{mode}: {result}");
        let warnings = result["warnings"].as_array().expect("警告が出る");
        assert!(
            warnings
                .iter()
                .any(|warning| warning.as_str().unwrap().contains("embedding failed")),
            "{mode}: {result}"
        );
    }
    let response = server
        .mcp
        .call(
            "query",
            json!({"key":"test","series":"branch","query":"alpha","mode":"emb","lexical_fallback":true}),
        )
        .await;
    assert_eq!(
        response["error"]["data"]["code"], "EMBEDDING_FAILED",
        "{response}"
    );
    // 統制: Embedding が成功すれば、同じ引数でも、警告は出ない（警告は、失敗したときだけ）。
    server.set_failing(false);
    let result = server
        .mcp
        .tool(
            "query",
            json!({"key":"test","series":"branch","query":"alpha","mode":"all","lexical_fallback":true}),
        )
        .await;
    assert!(result.get("warnings").is_none(), "{result}");
    server.finish().await;
}

/// FNC-003: Embedding を使わない mode（lex・grep）は、Embedding が失敗していても、保存済みの本文を返す。
#[tokio::test]
async fn lexical_and_grep_modes_work_while_embedding_fails() {
    let mut server = FlakyServer::start(true).await;
    server.mcp.sync(two_documents()).await;
    for mode in ["lex", "grep"] {
        let result = server
            .mcp
            .tool(
                "query",
                json!({"key":"test","series":"branch","query":"alpha","mode":mode}),
            )
            .await;
        assert_eq!(result["results"][0]["path"], "a.md", "{mode}: {result}");
        assert!(result.get("warnings").is_none(), "{mode}: {result}");
    }
    server.finish().await;
}

/// 同梱の Python クライアント（SKILL が使う）経由でも、同じ同期ジョブの結果（`document_errors`）を読める。
#[tokio::test]
async fn bundled_python_client_reads_the_same_failed_job_result() {
    let server = FlakyServer::start(true).await;
    let documents = json!([
        {"path":"a.md","content":"# A\nalpha"},
        {"path":"b.md","content":TWO_CHUNKS},
        {"path":"missing.md","local_path":"/nonexistent/doc-db-test.md"},
    ]);
    let job = python_sync(&server.url, &documents).await;
    assert_eq!(job["status"], "done", "{job}");
    assert_eq!(job["document_errors"].as_array().unwrap().len(), 3, "{job}");
    server.finish().await;
}

/// SYN-02 / DIF-02 / DES §10.2: Embedding が失敗した後、復旧してからの同期は、Embedding が欠けた文書を
/// skip せず補う。補うのは、欠けたチャンク（ここでは 3 チャンク）だけで、Embedding へ送る入力の総数は 3。
/// （入力を、文書ごとに 1 回で送るか、まとめて送るか、という呼び出しの形には、依存しない。）
/// 検出できる破り方: 欠けた文書を skip する（補わない）／補うときに、すでにあるチャンクまで再 Embedding する。
#[tokio::test]
async fn sync_after_recovery_fills_the_missing_embeddings_instead_of_skipping() {
    let mut server = FlakyServer::start(true).await;
    server.mcp.sync(two_documents()).await;
    assert_eq!(server.embeddings(), 0);

    server.set_failing(false);
    let sent_before = server.embedded_inputs();
    let job = server.mcp.sync(two_documents()).await;
    assert_eq!(job["processed"], 2, "{job}");
    assert_eq!(job["skipped"], 0, "{job}");
    assert_eq!(job["document_errors"], json!([]), "{job}");
    assert_eq!(
        server.embedded_inputs() - sent_before,
        3,
        "欠けた 3 チャンクだけ"
    );
    assert_eq!(server.embeddings(), 3);
    let emb = server
        .mcp
        .tool(
            "query",
            json!({"key":"test","series":"branch","query":"alpha","mode":"emb"}),
        )
        .await;
    assert_eq!(emb["results"][0]["origin_signals"], json!(["emb"]));
    server.finish().await;
}

/// DIF-02: Embedding が完全にそろった文書は、再同期で skip し、Embedding を呼ばない（課金しない）。
/// 検出できる破り方: 内容が同じでも再 Embedding する。
#[tokio::test]
async fn complete_documents_are_skipped_without_calling_embedding() {
    let mut server = FlakyServer::start(false).await;
    let job = server.mcp.sync(two_documents()).await;
    assert_eq!(job["processed"], 2, "{job}");
    assert_eq!(server.embeddings(), 3);
    let sent_before = server.embedded_inputs();
    let job = server.mcp.sync(two_documents()).await;
    assert_eq!(
        (job["processed"].clone(), job["skipped"].clone()),
        (json!(0), json!(2)),
        "{job}"
    );
    assert_eq!(
        server.embedded_inputs(),
        sent_before,
        "Embedding を呼ばない"
    );
    server.finish().await;
}

/// DES §10.2: 一部のチャンクだけが欠けた文書は、欠けたチャンクだけを再度 Embedding する（Embedding へ送る入力は 1）。
/// 公開の操作では、一部のチャンクだけが欠けた状態を作れないので、DB から 1 件の Embedding を消して再現する。
/// 検出できる破り方: 文書全体を再 Embedding する（入力が 2 になる）／補わない。
#[tokio::test]
async fn only_the_missing_chunk_is_embedded_again() {
    let mut server = FlakyServer::start(false).await;
    server.mcp.sync(two_documents()).await;
    Connection::open(&server.path)
        .unwrap()
        .execute(
            "DELETE FROM embeddings WHERE chunk_id=(SELECT c.id FROM chunks c JOIN records r ON r.id=c.record_id
             WHERE r.file_id='b.md' AND c.chunk_index=1)",
            [],
        )
        .unwrap();
    assert_eq!(server.embeddings(), 2);
    let sent_before = server.embedded_inputs();
    let job = server.mcp.sync(two_documents()).await;
    assert_eq!(
        (job["processed"].clone(), job["skipped"].clone()),
        (json!(1), json!(1)),
        "{job}"
    );
    assert_eq!(
        server.embedded_inputs() - sent_before,
        1,
        "欠けた 1 チャンクだけ"
    );
    assert_eq!(server.embeddings(), 3);
    server.finish().await;
}

/// DES §10.2: 補充が再び失敗しても、文書は series に紐づいたまま、識別子と欠けた位置つきで報告される。
/// 次に復旧すれば、補われる。
/// 検出できる破り方: 失敗した文書を series から外す（次の同期で、補う対象にならない）／位置を報告しない。
#[tokio::test]
async fn repair_failure_keeps_documents_linked_and_the_next_sync_repairs_them() {
    let mut server = FlakyServer::start(false).await;
    server.mcp.sync(two_documents()).await;
    Connection::open(&server.path)
        .unwrap()
        .execute("DELETE FROM embeddings", [])
        .unwrap();
    server.set_failing(true);
    let job = server.mcp.sync(two_documents()).await;
    assert_eq!(by_path_in(&job, "b.md")["code"], "EMBEDDING_FAILED");
    assert_eq!(by_path_in(&job, "b.md")["skipped_chunks"], json!([0, 1]));
    assert_eq!(server.embeddings(), 0);

    server.set_failing(false);
    let job = server.mcp.sync(two_documents()).await;
    assert_eq!(job["document_errors"], json!([]), "{job}");
    assert_eq!(server.embeddings(), 3);
    server.finish().await;
}

/// forge plugin の doc-db クライアントと job 検証でも、登録・同期・検索が動く。
/// forge の scripts/ のパスを環境変数 `DOCDB_FORGE_BACKEND_DIR` で渡したときだけ実行する（渡さなければ何もしない）。
#[tokio::test]
async fn forge_plugin_client_works_when_its_directory_is_given() {
    let Ok(forge) = std::env::var("DOCDB_FORGE_BACKEND_DIR") else {
        return;
    };
    let mut server = FlakyServer::start(false).await;
    server.mcp.sync(two_documents()).await;
    python_forge_check(&server.url, &forge, &two_documents()).await;
    server.finish().await;
}

fn by_path_in(job: &Value, path: &str) -> Value {
    job["document_errors"]
        .as_array()
        .unwrap()
        .iter()
        .find(|error| error["path"] == path)
        .unwrap_or_else(|| panic!("{path}: {job}"))
        .clone()
}

/// forge の `doc_backend` クライアントで同期と検索を行い、job の検証関数も通す。
async fn python_forge_check(url: &Url, backend_dir: &str, documents: &Value) {
    let script = r#"
import json, sys, time
sys.path.insert(0, sys.argv[2])
import docdb_client, sync_docdb
client = docdb_client.Client(port=int(sys.argv[1].rsplit(':', 1)[1].split('/')[0]), timeout=30)
client.initialize()
job_id = client.sync_documents('test', 'branch', json.loads(sys.argv[3]))['job_id']
for _ in range(200):
    job = client.get_sync_status(job_id)
    if job['status'] != 'running':
        break
    time.sleep(0.05)
sync_docdb._validate_job_progress(job, startup=None)
assert job['status'] == 'done', job
assert job['failed'] == 0 and job['errors'] == [], job
hits = client.query('test', 'branch', 'alpha', mode='all', top_n=5)
assert hits['results'][0]['path'] == 'a.md', hits
assert client.list_indexes()['indexes'][0]['key'] == 'test'
print('forge-ok')
"#;
    let (url, backend_dir, documents) = (
        url.to_string(),
        backend_dir.to_owned(),
        documents.to_string(),
    );
    let output = tokio::task::spawn_blocking(move || {
        std::process::Command::new("python3")
            .args(["-c", script, &url, &backend_dir, &documents])
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(
        output.status.success() && String::from_utf8_lossy(&output.stdout).contains("forge-ok"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// all は emb と lex の候補を合算して返す（top_n で切らない）。grep は literals に指定した語だけ。
/// rerank が失敗しても score は 0 にならず、警告は実際の動作（合算順の維持）を述べる。
/// 要件 ID: PHIL-01 / PHIL-02 / ALL-01 / GRP-01 / SPC-03 / RR-02。
#[tokio::test]
async fn all_returns_merged_pool_and_greps_only_literals() {
    let workspace = Workspace::new();
    let path = workspace.0.join("pool.sqlite");
    let mut cfg = Config::parse(include_bytes!("../doc-db.yaml.example"), Path::new("/")).unwrap();
    cfg.server.db_path = path.to_string_lossy().into_owned();
    cfg.embedding.dim = 3;
    // 質問 "needle" と a.md のチャンクだけが同じ向きのベクトルになる。b.md は lex だけで拾われる。
    let mock = Router::new()
        .route(
            "/embeddings",
            post(|body: Bytes| async move {
                let body: Value = serde_json::from_slice(&body).unwrap();
                let data: Vec<_> = body["input"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .enumerate()
                    .map(|(index, text)| {
                        let text = text.as_str().unwrap();
                        let vector = if text.trim() == "needle" || text.contains("alphadoc") {
                            [0, 0, 1]
                        } else {
                            [1, 0, 0]
                        };
                        json!({"index":index,"embedding":vector})
                    })
                    .collect();
                json!({"data":data}).to_string()
            }),
        )
        .route(
            "/chat/completions",
            post(|| async {
                (
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    r#"{"error":{"type":"server_error","code":"overloaded","message":"busy; key sk-proj-secret123"}}"#,
                )
            }),
        );
    let (api_url, api_task) = bind(mock).await;
    let inference = Inference::mock(&cfg, api_url).unwrap();
    let server = Server::with_inference(cfg, inference).unwrap();
    let options = StreamableHttpServerConfig::default().enforce_origin_validation();
    let (url, task) = bind(router(server.clone(), options)).await;
    let mut mcp = connect(url.join("mcp").unwrap()).await;
    let documents = json!([
        {"path":"a.md","content":"# A\nalphadoc zero\n\n## A1\nalphadoc one\n\n## A2\nalphadoc two"},
        {"path":"b.md","content":"# B\nneedle here"},
    ]);
    mcp.sync(documents).await;
    let query = |extra: Value| {
        let mut input = json!({"key":"test","series":"branch","query":"needle","top_n":1});
        input
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        input
    };
    let paths = |result: &Value| -> Vec<String> {
        let mut paths: Vec<_> = result["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|hit| hit["path"].as_str().unwrap().to_owned())
            .collect();
        paths.sort();
        paths
    };

    // 単独 signal は top_n 件で切る。
    let emb = mcp.tool("query", query(json!({"mode":"emb"}))).await;
    assert_eq!(paths(&emb), ["a.md"]);

    // all は emb の 1 件と lex の 1 件を合算して返す。合算後に top_n で切ると b.md が落ちる。
    let all = mcp.tool("query", query(json!({}))).await;
    assert_eq!(paths(&all), ["a.md", "b.md"], "{all}");
    assert_eq!(all["stage_stats"]["merged_candidates"], 2);

    // literals を指定しなければ grep しない。指定した語だけが grep の候補になる。
    let signals = |result: &Value, path: &str| -> Value {
        result["results"]
            .as_array()
            .unwrap()
            .iter()
            .find(|hit| hit["path"] == path)
            .unwrap()["origin_signals"]
            .clone()
    };
    assert_eq!(signals(&all, "b.md"), json!(["lex"]));
    let literal = mcp
        .tool("query", query(json!({"literals":["needle"]})))
        .await;
    assert_eq!(signals(&literal, "b.md"), json!(["lex", "grep"]));
    assert_eq!(literal["stage_stats"]["grep_candidates"], 1);

    // rerank の失敗: score は 0 にならず、警告は合算順を保つことを述べる。
    let rerank = mcp.tool("query", query(json!({"mode":"rerank"}))).await;
    assert_eq!(paths(&rerank), ["a.md", "b.md"], "{rerank}");
    assert!(
        rerank["results"][0]["score"].as_f64().unwrap() > 0.0,
        "{rerank}"
    );
    // 警告には、状態コードに加えて応答本文の要点（JSON の error.*）を添える。キーらしい文字列は伏せる（DES-001 §10.2）。
    assert_eq!(
        rerank["warnings"][0].as_str().unwrap(),
        "rerank failed, kept merged order: 推論 API が HTTP 500 を返しました\
         （type=server_error code=overloaded message=busy; key sk-***）",
        "{rerank}"
    );
    assert!(!rerank.to_string().contains("secret123"), "{rerank}");

    server.stop_jobs().await;
    task.abort();
    api_task.abort();
}
