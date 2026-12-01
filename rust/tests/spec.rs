//! 要件・設計の記述を 1 つずつ確かめるテスト。
//!
//! 仕様と実装が一致していて、これまでテストが無かった箇所を固定する（仕様と実装の点検の「実装は一致・未検証」）。
//! 各テストの doc コメントに、検証する要件 ID を書く。
//! 実装と仕様が食い違っている箇所（query の KEY ロック、最終処分のログ、`bm25.b = 0` など）は、
//! どちらを正とするかの判断の後に、別のテストとして足す。

use super::*;
use crate::{
    search::{self, Mode},
    store::Chunk,
};

/// テスト用のサーバー。OpenAI は mock（Embedding は常に [1,0,0]、呼び出し回数を数える）。
struct Env {
    _workspace: Workspace,
    db: PathBuf,
    server: Server,
    mcp: Mcp,
    embed_calls: Arc<AtomicUsize>,
    tasks: Vec<JoinHandle<()>>,
}

impl Env {
    async fn new() -> Self {
        let workspace = Workspace::new();
        let db = workspace.0.join("spec.sqlite");
        let mut cfg =
            Config::parse(include_bytes!("../../doc-db.yaml.example"), Path::new("/")).unwrap();
        cfg.server.db_path = db.to_string_lossy().into_owned();
        cfg.embedding.dim = 3;
        cfg.trash.retention_days = 3;
        let embed_calls = Arc::new(AtomicUsize::new(0));
        let calls = embed_calls.clone();
        let mock = Router::new().route(
            "/embeddings",
            post(move |body: Bytes| {
                let calls = calls.clone();
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    let body: Value = serde_json::from_slice(&body).unwrap();
                    let count = body["input"].as_array().unwrap().len();
                    let data: Vec<_> = (0..count)
                        .map(|index| json!({"index":index,"embedding":[1,0,0]}))
                        .collect();
                    json!({"data":data}).to_string()
                }
            }),
        );
        let (api_url, api_task) = bind(mock).await;
        let openai = OpenAi::mock(&cfg, api_url).unwrap();
        let server = Server::with_openai(cfg, openai).unwrap();
        let options = StreamableHttpServerConfig::default().enforce_origin_validation();
        let (url, task) = bind(router(server.clone(), options)).await;
        let mcp = connect(url.join("mcp").unwrap()).await;
        Self {
            _workspace: workspace,
            db,
            server,
            mcp,
            embed_calls,
            tasks: vec![task, api_task],
        }
    }

    async fn finish(self) {
        self.server.stop_jobs().await;
        for task in self.tasks {
            task.abort();
        }
    }

    async fn upsert(&mut self, key: &str, series: &str, documents: Value) -> Value {
        self.mcp
            .tool(
                "upsert_documents",
                json!({"key":key,"series":series,"documents":documents}),
            )
            .await
    }

    /// 全文一致（grep）で本文を探し、ヒットした path（重複なし・昇順）を返す。
    async fn grep(&mut self, series: Option<&str>, query: &str) -> Vec<String> {
        let mut input = json!({"key":"test","query":query,"mode":"grep"});
        if let Some(series) = series {
            input["series"] = json!(series);
        }
        let result = self.mcp.tool("query", input).await;
        let mut paths: Vec<String> = result["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|hit| hit["path"].as_str().unwrap().to_owned())
            .collect();
        paths.sort();
        paths.dedup();
        paths
    }

    fn count(&self, sql: &str) -> i64 {
        Connection::open(&self.db)
            .unwrap()
            .query_row(sql, [], |row| row.get(0))
            .unwrap()
    }

    fn exec(&self, sql: &str) {
        Connection::open(&self.db)
            .unwrap()
            .execute(sql, [])
            .unwrap();
    }

    /// 本文に `body` を含む chunk を持つ record に紐づく series（昇順・重複なし）。
    fn series_of(&self, body: &str) -> Vec<String> {
        let db = Connection::open(&self.db).unwrap();
        let mut stmt = db
            .prepare(
                "SELECT DISTINCT s.series FROM series_keys s JOIN chunks c ON c.record_id=s.record_id
                 WHERE c.text LIKE ?1 ORDER BY s.series",
            )
            .unwrap();
        stmt.query_map([format!("%{body}%")], |row| row.get::<_, String>(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    /// 本文に `body` を含む chunk を持つ record の数。
    fn records_with(&self, body: &str) -> i64 {
        Connection::open(&self.db)
            .unwrap()
            .query_row(
                "SELECT COUNT(DISTINCT r.id) FROM records r JOIN chunks c ON c.record_id=r.id WHERE c.text LIKE ?1",
                [format!("%{body}%")],
                |row| row.get(0),
            )
            .unwrap()
    }

    /// chunk・embedding・record の総数。
    fn totals(&self) -> (i64, i64, i64) {
        (
            self.count("SELECT COUNT(*) FROM records"),
            self.count("SELECT COUNT(*) FROM chunks"),
            self.count("SELECT COUNT(*) FROM embeddings"),
        )
    }

    /// 削除予約の `marked_at` を、保持期間を過ぎた時刻へ進める。
    fn expire_reservations(&self) {
        self.exec("UPDATE pending_deletions SET marked_at='2000-01-01T00:00:00Z'");
    }
}

fn doc(path: &str, body: &str) -> Value {
    json!({"path":path,"content":format!("# T\n{body}")})
}

/// DIF-03 / DES §4.4: 同じ KEY・path で内容が変わると、その series だけが新しい record に移る。
/// 他の series が旧 record を参照している間は旧 record を残し、参照が無くなったら物理削除する。
#[tokio::test]
async fn content_change_moves_only_that_series_and_removes_unreferenced_record() {
    let mut env = Env::new().await;
    assert_eq!(
        env.upsert("test", "main", json!([doc("a.md", "v1 body")]))
            .await["processed"],
        1
    );
    let shared = env
        .upsert("test", "feat", json!([doc("a.md", "v1 body")]))
        .await;
    assert_eq!(shared["skipped"], 1, "{shared}");
    assert_eq!(env.series_of("v1 body"), ["feat", "main"]);
    let calls = env.embed_calls.load(Ordering::SeqCst);

    // main だけが内容を変える: 旧 record は feat のために残り、新 record は main だけを持つ。
    let changed = env
        .upsert("test", "main", json!([doc("a.md", "v2 body")]))
        .await;
    assert_eq!(changed["processed"], 1, "{changed}");
    assert_eq!(env.series_of("v1 body"), ["feat"]);
    assert_eq!(env.series_of("v2 body"), ["main"]);
    assert_eq!(
        env.count("SELECT COUNT(*) FROM records WHERE path='a.md'"),
        2
    );
    let after_change = env.embed_calls.load(Ordering::SeqCst);
    assert_eq!(after_change, calls + 1);

    // feat も同じ内容へ変える: Embedding は再利用され、参照が無くなった旧 record は物理削除される。
    let follow = env
        .upsert("test", "feat", json!([doc("a.md", "v2 body")]))
        .await;
    assert_eq!(follow["skipped"], 1, "{follow}");
    assert_eq!(env.embed_calls.load(Ordering::SeqCst), after_change);
    assert_eq!(env.series_of("v2 body"), ["feat", "main"]);
    assert_eq!(env.records_with("v1 body"), 0);
    assert_eq!(env.totals(), (1, 1, 1));
    env.finish().await;
}

/// DEL-01 / DEL-02: delete_documents は指定 series を path の record から外し、
/// どの series からも参照されなくなった record・chunk・embedding を物理削除する。存在しない path は警告してスキップする。
#[tokio::test]
async fn delete_documents_detaches_series_removes_orphans_and_warns_on_missing_path() {
    let mut env = Env::new().await;
    env.upsert(
        "test",
        "main",
        json!([doc("a.md", "a body"), doc("b.md", "b body")]),
    )
    .await;
    env.upsert("test", "feat", json!([doc("a.md", "a body")]))
        .await;

    // main から a.md を外す: feat が参照しているので record は残る。
    let result = env
        .mcp
        .tool(
            "delete_documents",
            json!({"key":"test","series":"main","paths":["a.md"]}),
        )
        .await;
    assert_eq!(result["deleted"], 1);
    assert!(result["warnings"].is_null(), "{result}");
    assert_eq!(env.series_of("a body"), ["feat"]);
    assert_eq!(env.series_of("b body"), ["main"]);

    // feat からも外す + 存在しない path: 件数は存在した path だけ、警告に存在しない path が載る。
    let result = env
        .mcp
        .tool(
            "delete_documents",
            json!({"key":"test","series":"feat","paths":["a.md","ghost.md"]}),
        )
        .await;
    assert_eq!(result["deleted"], 1, "{result}");
    let warnings = result["warnings"].as_array().unwrap();
    assert_eq!(warnings.len(), 1, "{result}");
    assert!(warnings[0].as_str().unwrap().contains("ghost.md"));
    assert_eq!(env.records_with("a body"), 0);
    assert_eq!(env.totals(), (1, 1, 1), "b.md だけが残る");
    env.finish().await;
}

/// DEL-03: delete_series は、他の series が参照しない record を物理削除し（removed_records）、
/// 他の series が残る record は保持する（updated_records）。存在しない series は何もしない。
#[tokio::test]
async fn delete_series_removes_unshared_records_and_keeps_shared_ones() {
    let mut env = Env::new().await;
    env.upsert(
        "test",
        "main",
        json!([doc("a.md", "a body"), doc("b.md", "b body")]),
    )
    .await;
    env.upsert("test", "feat", json!([doc("b.md", "b body")]))
        .await;

    let result = env
        .mcp
        .tool("delete_series", json!({"key":"test","series":"main"}))
        .await;
    assert_eq!(result["removed_records"], 1, "{result}");
    assert_eq!(result["updated_records"], 1, "{result}");
    assert_eq!(env.records_with("a body"), 0);
    assert_eq!(env.series_of("b body"), ["feat"]);
    assert_eq!(env.totals(), (1, 1, 1));

    let result = env
        .mcp
        .tool("delete_series", json!({"key":"test","series":"ghost"}))
        .await;
    assert_eq!(result["removed_records"], 0, "{result}");
    assert_eq!(result["updated_records"], 0, "{result}");
    assert_eq!(env.totals(), (1, 1, 1));
    env.finish().await;
}

/// TRS-02 / TRS-03 / TRS-05 / ERR-01: ゴミ箱の KEY は、query を含む全ての書き込み系ツールを
/// 識別子 KEY_TRASHED で拒否し、データを変えない。復活すると、同じデータがそのまま使える。
#[tokio::test]
async fn trashed_key_rejects_every_tool_with_key_trashed_and_restore_keeps_data() {
    let mut env = Env::new().await;
    env.upsert("test", "main", json!([doc("a.md", "a body")]))
        .await;
    let before = env.totals();
    assert_eq!(
        env.mcp.tool("trash_index", json!({"key":"test"})).await["trashed"],
        true
    );

    let new_doc = json!([doc("x.md", "x body")]);
    let requests = [
        (
            "upsert_documents",
            json!({"key":"test","series":"main","documents":new_doc}),
        ),
        (
            "sync_documents",
            json!({"key":"test","series":"main","documents":new_doc}),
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
            "query",
            json!({"key":"test","series":"main","query":"a body","mode":"grep"}),
        ),
    ];
    for (name, args) in requests {
        let response = env.mcp.call(name, args).await;
        assert_eq!(
            response["error"]["data"]["code"], "KEY_TRASHED",
            "{name}: {response}"
        );
        assert_eq!(response["error"]["data"]["key"], "test", "{name}");
        let message = response["error"]["message"].as_str().unwrap();
        assert!(message.contains("restore_index"), "{name}: {message}");
    }
    assert_eq!(env.totals(), before, "拒否された操作はデータを変えない");
    assert_eq!(env.count("SELECT COUNT(*) FROM pending_deletions"), 0);

    assert_eq!(
        env.mcp.tool("restore_index", json!({"key":"test"})).await["restored"],
        true
    );
    assert_eq!(env.totals(), before, "復活後も同じデータ");
    assert_eq!(env.grep(Some("main"), "a body").await, ["a.md"]);
    let again = env
        .upsert("test", "main", json!([doc("a.md", "a body")]))
        .await;
    assert_eq!(again["skipped"], 1, "復活後は書き込める: {again}");
    env.finish().await;
}

/// ERR-01 / エラーケース表: 未登録の KEY への query は識別子 KEY_NOT_FOUND を返す。
/// FNC-003: series は絞り込みであり、未登録の series は 0 件の成功応答（series 省略は全 series を横断）。
#[tokio::test]
async fn unregistered_key_is_key_not_found_and_series_is_only_a_filter() {
    let mut env = Env::new().await;
    env.upsert("test", "main", json!([doc("a.md", "needle in a")]))
        .await;
    env.upsert("test", "feat", json!([doc("b.md", "needle in b")]))
        .await;

    let response = env
        .mcp
        .call(
            "query",
            json!({"key":"nokey","query":"needle","mode":"grep"}),
        )
        .await;
    assert_eq!(
        response["error"]["data"]["code"], "KEY_NOT_FOUND",
        "{response}"
    );
    assert_eq!(response["error"]["data"]["key"], "nokey");

    assert_eq!(env.grep(None, "needle").await, ["a.md", "b.md"]);
    assert_eq!(env.grep(Some("main"), "needle").await, ["a.md"]);
    assert_eq!(env.grep(Some("feat"), "needle").await, ["b.md"]);
    assert_eq!(
        env.grep(Some("ghost"), "needle").await,
        Vec::<String>::new(),
        "未登録の series はエラーではなく 0 件"
    );
    env.finish().await;
}

/// TRS-06 / DES §8.2: ゴミ箱に入れてから保持期間を過ぎた KEY だけが、全データごと物理削除される。
/// 保持期間内の KEY と、ゴミ箱に入れていない KEY には触れない。
#[tokio::test]
async fn sweep_purges_only_expired_trashed_keys() {
    let mut env = Env::new().await;
    for key in ["gone", "kept", "live"] {
        env.upsert(key, "main", json!([doc("a.md", &format!("{key} body"))]))
            .await;
    }
    for key in ["gone", "kept"] {
        env.mcp.tool("trash_index", json!({"key":key})).await;
    }
    env.exec("UPDATE keys SET trashed_at='2000-01-01T00:00:00Z' WHERE key='gone'");
    assert_eq!(env.totals(), (3, 3, 3));

    env.server.sweep(true).await;

    assert_eq!(env.count("SELECT COUNT(*) FROM keys WHERE key='gone'"), 0);
    assert_eq!(env.records_with("gone body"), 0);
    assert_eq!(
        env.totals(),
        (2, 2, 2),
        "gone の record・chunk・embedding が全て消える"
    );
    assert_eq!(env.records_with("kept body"), 1, "保持期間内は残る");
    assert_eq!(
        env.records_with("live body"),
        1,
        "ゴミ箱に入れていない KEY は残る"
    );
    assert_eq!(
        env.mcp.tool("restore_index", json!({"key":"kept"})).await["restored"],
        true
    );
    env.finish().await;
}

/// GC-01 / GC-02: schedule_delete_series は即時には削除せず、保持期間を過ぎてから、
/// 他の series が参照しない record だけを物理削除する（参照が残る record は保持する）。
#[tokio::test]
async fn scheduled_series_is_deleted_after_retention_and_shared_records_survive() {
    let mut env = Env::new().await;
    env.upsert(
        "test",
        "main",
        json!([doc("a.md", "a body"), doc("b.md", "b body")]),
    )
    .await;
    env.upsert("test", "feat", json!([doc("b.md", "b body")]))
        .await;
    let before = env.totals();

    let result = env
        .mcp
        .tool(
            "schedule_delete_series",
            json!({"key":"test","series":"main"}),
        )
        .await;
    assert_eq!(result["already_scheduled"], false);
    assert_eq!(
        env.totals(),
        before,
        "予約しただけでは何も消えない（GC-01）"
    );
    assert_eq!(
        env.count("SELECT COUNT(*) FROM pending_deletions WHERE path=''"),
        1
    );

    env.server.sweep(false).await;
    assert_eq!(env.totals(), before, "保持期間内は回収しない");
    assert_eq!(env.count("SELECT COUNT(*) FROM pending_deletions"), 1);

    env.expire_reservations();
    env.server.sweep(false).await;
    assert_eq!(env.records_with("a body"), 0, "main だけの record は消える");
    assert_eq!(
        env.series_of("b body"),
        ["feat"],
        "feat が参照する record は残る"
    );
    assert_eq!(env.totals(), (1, 1, 1));
    assert_eq!(env.count("SELECT COUNT(*) FROM pending_deletions"), 0);
    env.finish().await;
}

/// SYN-03 / SYN-04 / GC-02: sync で外れた path は、series との紐付けだけが即座に外れ、record は予約として残る。
/// 同じ内容を再び同期すると Embedding を再計算せずに復活し、予約が解除される。
/// 回収は「どの series からも参照されない record」だけに行い、参照が残る record には古い予約があっても触れない。
#[tokio::test]
async fn sync_reservations_heal_on_resync_and_sweep_collects_only_orphans() {
    let mut env = Env::new().await;
    let both = json!([doc("a.md", "a body"), doc("b.md", "b body")]);
    let only_a = json!([doc("a.md", "a body")]);
    assert_eq!(env.mcp.sync(both.clone()).await["processed"], 2);
    let calls = env.embed_calls.load(Ordering::SeqCst);

    // b.md を desired-state から外す: 紐付けは即座に外れ、record は残して予約する。
    let status = env.mcp.sync(only_a.clone()).await;
    assert_eq!(status["deleted_paths_marked"], 1, "{status}");
    assert_eq!(
        env.grep(Some("branch"), "b body").await,
        Vec::<String>::new()
    );
    assert_eq!(env.records_with("b body"), 1, "その場では物理削除しない");
    assert_eq!(
        env.count("SELECT COUNT(*) FROM pending_deletions WHERE path='b.md'"),
        1
    );

    // 同じ内容で再同期: Embedding は呼ばれず、予約が解除され、series に復活する。
    let status = env.mcp.sync(both.clone()).await;
    assert_eq!(
        (status["processed"].clone(), status["skipped"].clone()),
        (json!(0), json!(2)),
        "{status}"
    );
    assert_eq!(env.embed_calls.load(Ordering::SeqCst), calls);
    assert_eq!(env.series_of("b body"), ["branch"]);
    assert_eq!(env.count("SELECT COUNT(*) FROM pending_deletions"), 0);

    // 参照が残る record に古い予約が残っていても、回収は record に触れずに予約だけを消す。
    env.exec(
        "INSERT INTO pending_deletions (key,series,path,marked_at) VALUES ('test','branch','b.md','2000-01-01T00:00:00Z')",
    );
    env.server.sweep(false).await;
    assert_eq!(env.records_with("b body"), 1);
    assert_eq!(env.series_of("b body"), ["branch"]);
    assert_eq!(env.count("SELECT COUNT(*) FROM pending_deletions"), 0);

    // 外れたまま保持期間を過ぎた path は、record・chunk・embedding ごと物理削除される。
    env.mcp.sync(only_a).await;
    env.expire_reservations();
    env.server.sweep(false).await;
    assert_eq!(env.records_with("b body"), 0);
    assert_eq!(
        env.records_with("a body"),
        1,
        "desired-state に残る path は消えない"
    );
    assert_eq!(env.totals(), (1, 1, 1));
    assert_eq!(env.count("SELECT COUNT(*) FROM pending_deletions"), 0);
    env.finish().await;
}

/// DES §8.5 [MANDATORY]: ゴミ箱にある KEY の削除予約は、回収せずに先送りする。
/// KEY を復活させるまでデータは消えず、復活して Active に戻った後の回収で処理される。
#[tokio::test]
async fn sweep_defers_reservations_of_a_trashed_key_until_restored() {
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
    env.mcp.tool("trash_index", json!({"key":"test"})).await;

    env.server.sweep(false).await;
    assert_eq!(env.totals(), (1, 1, 1), "ゴミ箱にある間はデータを消さない");
    assert_eq!(
        env.count("SELECT COUNT(*) FROM pending_deletions"),
        1,
        "予約は残る"
    );

    env.mcp.tool("restore_index", json!({"key":"test"})).await;
    env.server.sweep(false).await;
    assert_eq!(env.totals(), (0, 0, 0), "Active に戻ってから回収される");
    assert_eq!(env.count("SELECT COUNT(*) FROM pending_deletions"), 0);
    env.finish().await;
}

// ---- 検索パイプライン（emb / lex / grep の合算、BM25 の加点、hybrid の RRF） ----

fn chunk(path: &str, text: &str, vector: [f32; 3]) -> Chunk {
    Chunk {
        path: path.to_owned(),
        heading_path: String::new(),
        text: text.to_owned(),
        vector: vector.to_vec(),
        series_keys: None,
    }
}

/// search::run を直接呼ぶ。質問の Embedding は常に [1,0,0]（mock）。結果は JSON で返す。
async fn run_search(
    chunks: Vec<Chunk>,
    query: &str,
    mode: &str,
    top: usize,
    literals: &[&str],
) -> Value {
    let mut cfg =
        Config::parse(include_bytes!("../../doc-db.yaml.example"), Path::new("/")).unwrap();
    cfg.embedding.dim = 3;
    let mock = Router::new().route(
        "/embeddings",
        post(|body: Bytes| async move {
            let body: Value = serde_json::from_slice(&body).unwrap();
            let count = body["input"].as_array().unwrap().len();
            let data: Vec<_> = (0..count)
                .map(|index| json!({"index":index,"embedding":[1,0,0]}))
                .collect();
            json!({"data":data}).to_string()
        }),
    );
    let (url, task) = bind(mock).await;
    let api = OpenAi::mock(&cfg, url).unwrap();
    let result = search::run(
        chunks,
        query.to_owned(),
        Mode::parse(mode).unwrap(),
        top,
        literals
            .iter()
            .map(|literal| (*literal).to_owned())
            .collect(),
        &cfg.bm25,
        &api,
    )
    .await
    .unwrap();
    task.abort();
    serde_json::to_value(&result).unwrap()
}

fn paths_of(result: &Value) -> Vec<String> {
    result["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|hit| hit["path"].as_str().unwrap().to_owned())
        .collect()
}

fn hit<'a>(result: &'a Value, path: &str) -> &'a Value {
    result["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|hit| hit["path"] == path)
        .unwrap_or_else(|| panic!("{path} が結果にない: {result}"))
}

/// 質問 "needle"（Embedding は [1,0,0]）に対して、emb と lex と grep の当たり方が異なる 6 個の chunk。
/// p0 は 3 signal、p1・p4・p5 は 3 signal（emb の値だけが異なる）、p3 は emb が 0、p2 は本文に needle が無い。
fn pool() -> Vec<Chunk> {
    vec![
        chunk("p0", "needle", [1.0, 0.0, 0.0]),
        chunk("p1", "needle", [1.0, 1.0, 0.0]),
        chunk("p2", "other", [1.0, 0.0, 0.0]),
        chunk("p3", "needle", [0.0, 1.0, 0.0]),
        chunk("p4", "needle", [1.0, 2.0, 0.0]),
        chunk("p5", "needle", [1.0, 1.0, 0.0]),
    ]
}

/// ALL-01 / DES §6.5 / QRY-OUT-03: all は emb・lex・grep の候補を合算し、
/// signal の数が多い順 → emb の点が高い順 → chunk の順で並べる。
#[tokio::test]
async fn all_orders_by_signal_count_then_emb_then_chunk_order() {
    let result = run_search(pool(), "needle", "all", 10, &["needle"]).await;
    // 3 signal: p0(emb 1.0) > p1 = p5(emb 0.707、chunk 順で p1 が先) > p4(emb 0.447)。次に 2 signal の p3、最後に 1 signal の p2。
    assert_eq!(
        paths_of(&result),
        ["p0", "p1", "p5", "p4", "p3", "p2"],
        "{result}"
    );
    assert_eq!(
        hit(&result, "p0")["origin_signals"],
        json!(["emb", "lex", "grep"])
    );
    assert_eq!(hit(&result, "p3")["origin_signals"], json!(["lex", "grep"]));
    assert_eq!(hit(&result, "p2")["origin_signals"], json!(["emb"]));
    assert!(
        hit(&result, "p3")["score_breakdown"]["emb"]
            .as_f64()
            .unwrap()
            == 0.0,
        "emb が 0 の chunk は emb で拾われない"
    );
}

/// ALL-01 / QRY-OUT-02: top_n は emb と lex の各候補数で、合算後には切らない（返却件数は top_n を超える）。
/// stage_stats の emb / lex / grep の候補数は上限で切る前の件数、merged は合算後の件数。
/// 単独 signal は top_n 件で切る。
#[tokio::test]
async fn all_merges_per_signal_top_n_and_reports_stage_stats() {
    let result = run_search(pool(), "needle", "all", 2, &["needle"]).await;
    // emb 上位 2 = p0, p2 / lex 上位 2 = p0, p1 / grep 全件 = p0, p1, p3, p4, p5。
    // p0(3) > p1(2) > 1 signal（emb の高い順に p2 1.0, p5 0.707, p4 0.447, p3 0）。
    assert_eq!(
        paths_of(&result),
        ["p0", "p1", "p2", "p5", "p4", "p3"],
        "{result}"
    );
    let stats = &result["stage_stats"];
    assert_eq!(stats["emb_candidates"], 5, "{stats}");
    assert_eq!(stats["lex_candidates"], 5, "{stats}");
    assert_eq!(stats["grep_candidates"], 5, "{stats}");
    assert_eq!(stats["merged_candidates"], 6, "{stats}");
    assert_eq!(stats["fused_candidates"], 0, "fused は hybrid だけが埋める");

    let emb = run_search(pool(), "needle", "emb", 2, &[]).await;
    assert_eq!(paths_of(&emb), ["p0", "p2"]);
    let lex = run_search(pool(), "needle", "lex", 2, &[]).await;
    assert_eq!(paths_of(&lex), ["p0", "p1"]);
}

/// LEX-01 / DES §6.2: BM25 に、質問全体が本文に含まれる加点（+2.0）と、
/// 質問中の ID が本文に含まれる加点（+10.0）を足す。
#[tokio::test]
async fn lex_adds_whole_query_bonus_and_id_bonus() {
    // 同じ語を同じ回数・同じ長さで含み、語順だけが違う本文は、基礎点が等しい。差は質問全体の加点（+2.0）だけ。
    let chunks = vec![
        chunk("q1", "alpha beta gamma", [1.0, 0.0, 0.0]),
        chunk("q2", "beta alpha gamma", [1.0, 0.0, 0.0]),
        chunk("q3", "delta", [1.0, 0.0, 0.0]),
    ];
    let result = run_search(chunks, "alpha beta", "lex", 10, &[]).await;
    let lex = |path: &str| {
        hit(&result, path)["score_breakdown"]["lex"]
            .as_f64()
            .unwrap()
    };
    assert!((lex("q1") - lex("q2") - 2.0).abs() < 1e-9, "{result}");

    // ID を含む本文は、含まない本文より 10.0 以上高い。ID を含まない本文は基礎点だけ（10 未満）。
    let chunks = vec![
        chunk("i1", "FNC-001 spec text", [1.0, 0.0, 0.0]),
        chunk("i2", "FNC-002 spec text", [1.0, 0.0, 0.0]),
        chunk("i3", "unrelated words here", [1.0, 0.0, 0.0]),
    ];
    let result = run_search(chunks, "FNC-001 spec", "lex", 10, &[]).await;
    let lex = |path: &str| {
        hit(&result, path)["score_breakdown"]["lex"]
            .as_f64()
            .unwrap()
    };
    assert!(lex("i1") - lex("i2") >= 10.0, "{result}");
    assert!(lex("i2") < 10.0, "{result}");
    assert_eq!(paths_of(&result)[0], "i1");
}

/// SC-01 / DES §6.3: hybrid は emb の順位と lex の順位を RRF（k=60）で融合する。
/// emb の順位と lex の順位がともに 1 位の chunk の点は 2/61。融合後の候補数は fused_candidates に出る。
#[tokio::test]
async fn hybrid_fuses_emb_and_lex_ranks_with_rrf() {
    let chunks = vec![
        chunk("h0", "needle needle needle", [1.0, 0.0, 0.0]),
        chunk("h1", "needle x x x x x x x x x", [1.0, 1.0, 0.0]),
        chunk("h2", "nothing", [1.0, 2.0, 0.0]),
    ];
    let result = run_search(chunks, "needle", "hybrid", 10, &[]).await;
    assert_eq!(paths_of(&result), ["h0", "h1", "h2"], "{result}");
    let rrf = |path: &str| {
        hit(&result, path)["score_breakdown"]["rrf"]
            .as_f64()
            .unwrap()
    };
    // emb の順位は h0, h1, h2。lex の順位は h0, h1（h2 は 0 点で順位なし）。
    assert!((rrf("h0") - 2.0 / 61.0).abs() < 1e-12, "{result}");
    assert!((rrf("h1") - 2.0 / 62.0).abs() < 1e-12, "{result}");
    assert!((rrf("h2") - 1.0 / 63.0).abs() < 1e-12, "{result}");
    assert_eq!(hit(&result, "h0")["score"].as_f64().unwrap(), rrf("h0"));
    assert_eq!(hit(&result, "h0")["origin_signals"], json!(["emb", "lex"]));
    assert_eq!(hit(&result, "h2")["origin_signals"], json!(["emb"]));
    let stats = &result["stage_stats"];
    assert_eq!(stats["emb_candidates"], 3, "{stats}");
    assert_eq!(stats["lex_candidates"], 2, "{stats}");
    assert_eq!(stats["fused_candidates"], 3, "{stats}");
}

/// SC-01 / DES §6.3 EMB フォールバック: lex の当たり数 / emb の当たり数が 0.05 未満なら、
/// RRF ではなく emb の点の降順で返し、警告を出す。
#[tokio::test]
async fn hybrid_falls_back_to_emb_when_lex_hardly_hits() {
    let chunks = vec![
        chunk("h0", "alpha", [1.0, 0.0, 0.0]),
        chunk("h1", "beta", [1.0, 1.0, 0.0]),
        chunk("h2", "gamma", [1.0, 2.0, 0.0]),
    ];
    let result = run_search(chunks, "zzzz", "hybrid", 10, &[]).await;
    assert_eq!(paths_of(&result), ["h0", "h1", "h2"], "{result}");
    let warning = result["warnings"][0].as_str().unwrap();
    assert!(warning.starts_with("emb fallback triggered"), "{warning}");
    let first = &hit(&result, "h0")["score_breakdown"];
    assert_eq!(
        first["rrf"], first["emb"],
        "フォールバックでは rrf に emb の点が入る"
    );
    assert_eq!(result["stage_stats"]["lex_candidates"], 0);
}
