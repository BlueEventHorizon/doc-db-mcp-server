//! 要件・設計の記述を 1 つずつ確かめるテスト。
//!
//! 仕様と実装が一致していて、これまでテストが無かった箇所を固定する（仕様と実装の点検の「実装は一致・未検証」）。
//! 各テストの doc コメントに、検証する要件 ID を書く。
//! 実装と仕様が食い違っている箇所（query の KEY ロック、最終処分のログ、`bm25.b = 0` など）は、
//! どちらを正とするかの判断の後に、別のテストとして足す。

use super::fake_embed::fake_chunk;
use super::*;
use crate::{
    config::Fetcher as FetcherConfig,
    network::{self, Fetcher},
    search::{self, Mode},
    store::{Chunk, Store},
};
use axum::{
    http::{StatusCode, header},
    response::{IntoResponse, Response as HttpResponse},
    routing::get,
};

mod ops;

/// テスト用のサーバー。OpenAI は mock（既定の Embedding は常に [1,0,0]。`with_fake_embedding` は内容から決まる。
/// 呼び出し回数を数える）。
/// 本文に "SLOW" を含む入力の Embedding は、`gate` に許可を足すまで待たせる（同期ジョブを実行中のまま止める）。
pub(super) struct Env {
    _workspace: Workspace,
    pub(super) db: PathBuf,
    pub(super) server: Server,
    pub(super) mcp: Mcp,
    pub(super) mcp_url: Url,
    pub(super) embed_calls: Arc<AtomicUsize>,
    pub(super) gate: Arc<tokio::sync::Semaphore>,
    /// 入力のどれかにこの文字列を含む Embedding の要求を、HTTP 500 で失敗させる（None なら失敗させない）。
    pub(super) fail_on: Arc<std::sync::Mutex<Option<String>>>,
    tasks: Vec<JoinHandle<()>>,
}

impl Env {
    pub(super) async fn new() -> Self {
        Self::with(|_| {}).await
    }

    /// Embedding を、内容から決まる偽の Embedding（`fake_embed`）で返すサーバー。
    /// 検索の順位・候補の条件（類似度 > 0）が、実際の Embedding と同じように働く。
    /// 定数のベクトルで足りるテストは、`new` / `with` を使う。
    pub(super) async fn with_fake_embedding() -> Self {
        Self::build(|cfg| cfg.embedding.dim = super::fake_embed::DIM, true).await
    }

    pub(super) async fn with(tweak: impl FnOnce(&mut Config)) -> Self {
        Self::build(tweak, false).await
    }

    async fn build(tweak: impl FnOnce(&mut Config), fake: bool) -> Self {
        Self::build_in(Workspace::new(), tweak, fake).await
    }

    /// サーバーを止めて、同じ作業場所・同じ DB のまま、設定を変えて起動し直す（設定変更を挟んだ再起動）。
    pub(super) async fn restart_with(self, tweak: impl FnOnce(&mut Config)) -> Self {
        let Self {
            _workspace,
            server,
            tasks,
            ..
        } = self;
        server.stop_jobs().await;
        for task in tasks {
            task.abort();
        }
        Self::build_in(_workspace, tweak, false).await
    }

    async fn build_in(workspace: Workspace, tweak: impl FnOnce(&mut Config), fake: bool) -> Self {
        let db = workspace.0.join("spec.sqlite");
        let mut cfg =
            Config::parse(include_bytes!("../../doc-db.yaml.example"), Path::new("/")).unwrap();
        cfg.server.db_path = db.to_string_lossy().into_owned();
        cfg.embedding.dim = 3;
        cfg.trash.retention_days = 3;
        tweak(&mut cfg);
        let embed_calls = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let fail_on: Arc<std::sync::Mutex<Option<String>>> = Arc::default();
        let (calls, held, failing) = (embed_calls.clone(), gate.clone(), fail_on.clone());
        let mock = Router::new().route(
            "/embeddings",
            post(move |body: Bytes| {
                let (calls, held, failing) = (calls.clone(), held.clone(), failing.clone());
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    let body: Value = serde_json::from_slice(&body).unwrap();
                    let inputs = body["input"].as_array().unwrap();
                    let marker = failing.lock().unwrap().clone();
                    if let Some(marker) = marker
                        && inputs
                            .iter()
                            .any(|text| text.as_str().is_some_and(|text| text.contains(&marker)))
                    {
                        return (StatusCode::INTERNAL_SERVER_ERROR, "{}".to_owned());
                    }
                    if inputs
                        .iter()
                        .any(|text| text.as_str().is_some_and(|text| text.contains("SLOW")))
                    {
                        held.acquire().await.unwrap().forget();
                    }
                    let data: Vec<_> = inputs
                        .iter()
                        .enumerate()
                        .map(|(index, text)| {
                            let embedding = if fake {
                                super::fake_embed::embed(text.as_str().unwrap_or(""))
                            } else {
                                vec![1.0, 0.0, 0.0]
                            };
                            json!({"index":index,"embedding":embedding})
                        })
                        .collect();
                    (StatusCode::OK, json!({"data":data}).to_string())
                }
            }),
        );
        let (api_url, api_task) = bind(mock).await;
        let inference = Inference::mock(&cfg, api_url).unwrap();
        let server = Server::with_inference(cfg, inference).unwrap();
        let options = StreamableHttpServerConfig::default().enforce_origin_validation();
        let (url, task) = bind(router(server.clone(), options)).await;
        let mcp_url = url.join("mcp").unwrap();
        let mcp = connect(mcp_url.clone()).await;
        Self {
            _workspace: workspace,
            db,
            server,
            mcp,
            mcp_url,
            embed_calls,
            gate,
            fail_on,
            tasks: vec![task, api_task],
        }
    }

    pub(super) async fn finish(self) {
        self.server.stop_jobs().await;
        for task in self.tasks {
            task.abort();
        }
    }

    pub(super) async fn upsert(&mut self, key: &str, series: &str, documents: Value) -> Value {
        self.mcp
            .tool(
                "upsert_documents",
                json!({"key":key,"series":series,"documents":documents}),
            )
            .await
    }

    /// 全文一致（grep）で本文を探し、ヒットした path（重複なし・昇順）を返す。
    pub(super) async fn grep(&mut self, series: Option<&str>, query: &str) -> Vec<String> {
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

    pub(super) fn count(&self, sql: &str) -> i64 {
        Connection::open(&self.db)
            .unwrap()
            .query_row(sql, [], |row| row.get(0))
            .unwrap()
    }

    pub(super) fn exec(&self, sql: &str) {
        Connection::open(&self.db)
            .unwrap()
            .execute(sql, [])
            .unwrap();
    }

    /// 本文に `body` を含む chunk を持つ record に紐づく series（昇順・重複なし）。
    pub(super) fn series_of(&self, body: &str) -> Vec<String> {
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
    pub(super) fn records_with(&self, body: &str) -> i64 {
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
    pub(super) fn totals(&self) -> (i64, i64, i64) {
        (
            self.count("SELECT COUNT(*) FROM records"),
            self.count("SELECT COUNT(*) FROM chunks"),
            self.count("SELECT COUNT(*) FROM embeddings"),
        )
    }

    /// 削除予約の `marked_at` を、保持期間を過ぎた時刻へ進める。
    pub(super) fn expire_reservations(&self) {
        self.exec("UPDATE pending_deletions SET marked_at='2000-01-01T00:00:00Z'");
    }
}

pub(super) fn doc(path: &str, body: &str) -> Value {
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
        env.count("SELECT COUNT(*) FROM records WHERE file_id='a.md'"),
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
        env.count("SELECT COUNT(*) FROM pending_deletions WHERE file_id=''"),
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
        env.count("SELECT COUNT(*) FROM pending_deletions WHERE file_id='b.md'"),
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
        "INSERT INTO pending_deletions (key,series,file_id,marked_at) VALUES ('test','branch','b.md','2000-01-01T00:00:00Z')",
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
/// 要件 ID: GC-02 / TRS-05 / TRS-06。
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

pub(super) fn chunk(path: &str, text: &str, vector: [f32; 3]) -> Chunk {
    Chunk {
        file_id: path.to_owned(),
        heading_path: String::new(),
        text: text.to_owned(),
        vector: vector.to_vec(),
        series_keys: None,
        record_id: 0,
        local_path: None,
        index: 0,
        hash: None,
        chunk_size: None,
    }
}

/// search::run を直接呼ぶ。質問の Embedding は常に [1,0,0]（mock）。結果は JSON で返す。
pub(super) async fn run_search(
    chunks: Vec<Chunk>,
    query: &str,
    mode: &str,
    top: usize,
    literals: &[&str],
) -> Value {
    run_search_with(chunks, query, mode, top, literals, |_| {}).await
}

async fn run_search_with(
    chunks: Vec<Chunk>,
    query: &str,
    mode: &str,
    top: usize,
    literals: &[&str],
    tweak: impl FnOnce(&mut Config),
) -> Value {
    run_search_core(chunks, query, mode, top, literals, false, tweak).await
}

/// `run_search` の、内容から決まる偽の Embedding 版。質問のベクトルも、チャンクのベクトル
/// （`fake_embed::fake_chunk` で作る）も、同じ関数 `fake_embed::embed` で作るので、語を共有するチャンクは、
/// 実際の Embedding と同じように、正の類似度を持ち、emb の候補になる。
pub(super) async fn run_search_fake(
    chunks: Vec<Chunk>,
    query: &str,
    mode: &str,
    top: usize,
    literals: &[&str],
) -> Value {
    run_search_core(chunks, query, mode, top, literals, true, |_| {}).await
}

async fn run_search_core(
    chunks: Vec<Chunk>,
    query: &str,
    mode: &str,
    top: usize,
    literals: &[&str],
    fake: bool,
    tweak: impl FnOnce(&mut Config),
) -> Value {
    let mut cfg =
        Config::parse(include_bytes!("../../doc-db.yaml.example"), Path::new("/")).unwrap();
    cfg.embedding.dim = if fake { super::fake_embed::DIM } else { 3 };
    tweak(&mut cfg);
    let mock = Router::new().route(
        "/embeddings",
        post(move |body: Bytes| async move {
            let body: Value = serde_json::from_slice(&body).unwrap();
            let data: Vec<_> = body["input"]
                .as_array()
                .unwrap()
                .iter()
                .enumerate()
                .map(|(index, text)| {
                    let embedding = if fake {
                        super::fake_embed::embed(text.as_str().unwrap_or(""))
                    } else {
                        vec![1.0, 0.0, 0.0]
                    };
                    json!({"index":index,"embedding":embedding})
                })
                .collect();
            json!({"data":data}).to_string()
        }),
    );
    let (url, task) = bind(mock).await;
    let api = Inference::mock(&cfg, url).unwrap();
    let request = search::Query {
        text: query.to_owned(),
        mode: Mode::parse(mode).unwrap(),
        top,
        literals: literals
            .iter()
            .map(|literal| (*literal).to_owned())
            .collect(),
        lexical_fallback: false,
    };
    let result = search::run(chunks, request, &cfg.bm25, &api).await.unwrap();
    task.abort();
    serde_json::to_value(&result).unwrap()
}

pub(super) fn paths_of(result: &Value) -> Vec<String> {
    result["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|hit| hit["path"].as_str().unwrap().to_owned())
        .collect()
}

pub(super) fn hit<'a>(result: &'a Value, path: &str) -> &'a Value {
    result["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|hit| hit["path"] == path)
        .unwrap_or_else(|| panic!("{path} が結果にない: {result}"))
}

/// 検索結果の hit が持つ、emb・lex・grep の点と、origin_signals の対応を確かめる。
/// 点が 0 より大きい検索方法は、その hit の origin_signals に入る（top_n が、候補の数より大きいとき）。
pub(super) fn assert_signals_match_scores(result: &Value) {
    for hit in result["results"].as_array().unwrap() {
        for signal in ["emb", "lex", "grep"] {
            let score = hit["score_breakdown"][signal].as_f64().unwrap();
            assert_eq!(
                has_signal(hit, signal),
                score > 0.0,
                "{signal} の点（{score}）と origin_signals が食い違う: {hit}"
            );
        }
    }
}

/// ALL-01 / QRY-OUT-03: 並び順の不変条件。signal の数の降順 → emb の点の降順。
/// （同点の中の選び方は、固定しない。）
pub(super) fn assert_pool_order(result: &Value) {
    let keys: Vec<(usize, f64)> = result["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|hit| {
            (
                hit["origin_signals"].as_array().map_or(0, Vec::len),
                hit["score_breakdown"]["emb"].as_f64().unwrap(),
            )
        })
        .collect();
    for pair in keys.windows(2) {
        assert!(
            pair[0].0 > pair[1].0 || (pair[0].0 == pair[1].0 && pair[0].1 >= pair[1].1 - 1e-9),
            "並び順が、signal の数 → emb の降順になっていない: {keys:?}"
        );
    }
}

/// hit の origin_signals に、その検索方法が含まれるか。
/// （origin_signals は、空のとき、応答から省略される。）
pub(super) fn has_signal(hit: &Value, signal: &str) -> bool {
    hit["origin_signals"]
        .as_array()
        .is_some_and(|origins| origins.contains(&json!(signal)))
}

/// ALL-01 / QRY-OUT-03 / DES §6.5: all は emb・lex・grep の候補を合算し、
/// signal の数が多い順 → emb の点が高い順に並べる。
/// 内容から決まる偽の Embedding を使うので、語を共有するチャンクは、実際の Embedding と同じく、
/// 正の類似度を持ち、emb の候補になる。
#[tokio::test]
async fn all_orders_by_signal_count_then_emb_then_chunk_order() {
    let chunks = vec![
        fake_chunk("n0", "needle needle"),
        fake_chunk(
            "n1",
            "needle haystack content about something else entirely",
        ),
        // 語 needle は無いが、同じ文字の並び（ne・ee・le・ed）を共有する。emb だけで拾われる。
        fake_chunk("e0", "knee ledger"),
        fake_chunk("x0", "xyz qwv"),
    ];
    let result = run_search_fake(chunks, "needle", "all", 10, &["needle"]).await;
    let origins = |path: &str| hit(&result, path)["origin_signals"].clone();
    assert_eq!(origins("n0"), json!(["emb", "lex", "grep"]), "{result}");
    assert_eq!(origins("n1"), json!(["emb", "lex", "grep"]), "{result}");
    assert_eq!(origins("e0"), json!(["emb"]), "{result}");
    // signal の数が多いチャンクは、emb だけで拾われたチャンクより先に来る。
    let paths = paths_of(&result);
    let position = |path: &str| paths.iter().position(|p| p == path).unwrap();
    assert!(
        position("n0") < position("e0") && position("n1") < position("e0"),
        "{result}"
    );
    assert_pool_order(&result);
    assert_signals_match_scores(&result);
    // 語を持たないチャンクは、lex・grep の候補にならない（emb で拾われるかは、類似度しだい）。
    for result_hit in result["results"].as_array().unwrap() {
        if !result_hit["text"].as_str().unwrap().contains("needle") {
            assert_eq!(result_hit["origin_signals"], json!(["emb"]), "{result_hit}");
        }
    }
}

/// ALL-01 / QRY-OUT-02: top_n は emb と lex の各候補数で、合算後には切らない（返却件数は top_n を超える）。
/// grep は、一致した全件を候補にする。stage_stats の emb / lex / grep の候補数は、上限で切る前の件数、
/// merged は合算後の件数。単独 signal（emb / lex / grep）は top_n 件で切る。
#[tokio::test]
async fn all_merges_per_signal_top_n_and_reports_stage_stats() {
    let corpus = || {
        let mut chunks: Vec<Chunk> = (0..6)
            .map(|n| fake_chunk(&format!("d{n}"), &format!("needle topic{n} detail")))
            .collect();
        chunks.push(fake_chunk("u0", "xyz qwv"));
        chunks.push(fake_chunk("u1", "plain words only"));
        chunks
    };
    let result = run_search_fake(corpus(), "needle", "all", 2, &["needle"]).await;
    // grep は、一致した全件（6 件）を、top_n（2）によらず候補にする。
    for n in 0..6 {
        assert!(
            has_signal(hit(&result, &format!("d{n}")), "grep"),
            "d{n}: {result}"
        );
    }
    assert!(
        paths_of(&result).len() > 2,
        "合算後は top_n で切らない: {result}"
    );
    let stats = &result["stage_stats"];
    assert_eq!(stats["grep_candidates"], 6, "{stats}");
    assert_eq!(stats["lex_candidates"], 6, "{stats}");
    assert!(stats["emb_candidates"].as_u64().unwrap() >= 6, "{stats}");
    assert_eq!(
        stats["merged_candidates"].as_u64().unwrap() as usize,
        paths_of(&result).len(),
        "{stats}"
    );
    assert_eq!(stats["fused_candidates"], 0, "fused は hybrid だけが埋める");

    // 単独 signal は、top_n 件で切る。
    let score = |hit: &Value, signal: &str| hit["score_breakdown"][signal].as_f64().unwrap();
    let emb = run_search_fake(corpus(), "needle", "emb", 2, &[]).await;
    let emb_hits = emb["results"].as_array().unwrap();
    assert_eq!(emb_hits.len(), 2, "{emb}");
    assert!(emb_hits.iter().all(|hit| score(hit, "emb") > 0.0), "{emb}");
    assert!(
        score(&emb_hits[0], "emb") >= score(&emb_hits[1], "emb"),
        "{emb}"
    );
    let lex = run_search_fake(corpus(), "needle", "lex", 2, &[]).await;
    let lex_hits = lex["results"].as_array().unwrap();
    assert_eq!(lex_hits.len(), 2, "{lex}");
    assert!(
        lex_hits
            .iter()
            .all(|hit| hit["text"].as_str().unwrap().contains("needle")),
        "{lex}"
    );
    assert!(
        score(&lex_hits[0], "lex") >= score(&lex_hits[1], "lex"),
        "{lex}"
    );
    let grep = run_search_fake(corpus(), "needle", "grep", 2, &[]).await;
    assert_eq!(paths_of(&grep).len(), 2, "{grep}");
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

    // ID の加点（+10.0）は、ID の個数に比例する。基礎点（BM25）と質問全体の加点（+2.0）が混ざらないよう、
    // 3 つの chunk の長さを揃え（k1=1.5・b=0.75 のとき、tf=1 の語の正規化 tf はちょうど 1 になる）、
    // 質問に、どの本文にも無い語を足して、質問全体が本文に含まれないようにする。
    // すると、ID を含む chunk の lex は、idf（df=1・N=3）+ 10.0 × ID の個数 に、ちょうどなる。
    // 検出できる破り方: 加点を +10 から変える（+8 など）／ID 1 つあたりでなく 1 回だけ加える／加点をやめる。
    let idf = |documents_with_term: f64| {
        let total = 3.0;
        ((total - documents_with_term + 0.5) / (documents_with_term + 0.5) + 1.0).ln()
    };
    let lex_of = |result: &Value, path: &str| {
        hit(result, path)["score_breakdown"]["lex"]
            .as_f64()
            .unwrap()
    };
    // 1 つの ID: FNC-001（df=1）。
    let chunks = vec![
        chunk("i1", "FNC-001 spec text", [1.0, 0.0, 0.0]),
        chunk("i2", "FNC-003 spec text", [1.0, 0.0, 0.0]),
        chunk("i3", "abc def ghi jklmn", [1.0, 0.0, 0.0]),
    ];
    let result = run_search(chunks, "FNC-001 zzz", "lex", 10, &[]).await;
    assert!(
        (lex_of(&result, "i1") - (idf(1.0) + 10.0)).abs() < 1e-9,
        "ID 1 つ: idf + 10.0 のはず: {result}"
    );
    // 2 つの ID: FNC-001 と FNC-002（どちらも df=1）。加点は ID の個数だけ付く。
    let chunks = vec![
        chunk("j1", "FNC-001 FNC-002 x", [1.0, 0.0, 0.0]),
        chunk("j2", "FNC-003 spec text", [1.0, 0.0, 0.0]),
        chunk("j3", "abc def ghi jklmn", [1.0, 0.0, 0.0]),
    ];
    let result = run_search(chunks, "FNC-001 FNC-002 zzz", "lex", 10, &[]).await;
    assert!(
        (lex_of(&result, "j1") - (2.0 * idf(1.0) + 20.0)).abs() < 1e-9,
        "ID 2 つ: 2 × idf + 20.0 のはず: {result}"
    );
    // ID を含まない chunk は、点を持たない（lex の候補にならない）。
    assert!(!paths_of(&result).contains(&"j2".to_owned()), "{result}");
}

/// SC-01 / DES §6.3: hybrid は emb の順位と lex の順位を RRF（k=60）で融合する。
/// 各 chunk の点は、emb の順位の逆数（1/(60+順位)）と、lex の順位の逆数（lex が 0 より大きいときだけ）の和。
/// 期待する値は、結果が持つ emb と lex の点から、順位を求めて計算する（偽の Embedding の具体的な値に依存しない）。
#[tokio::test]
async fn hybrid_fuses_emb_and_lex_ranks_with_rrf() {
    let chunks = vec![
        fake_chunk("h0", "needle needle needle"),
        fake_chunk("h1", "needle x x x x x x x x x"),
        fake_chunk("h2", "nothing"),
    ];
    let result = run_search_fake(chunks, "needle", "hybrid", 10, &[]).await;
    let order = ["h0", "h1", "h2"];
    let score = |path: &str, signal: &str| {
        hit(&result, path)["score_breakdown"][signal]
            .as_f64()
            .unwrap()
    };
    // 順位は、点の降順（同点は、並びの先頭）。emb は全チャンクに順位が付き、lex は 0 より大きいものだけ。
    let rank = |path: &str, signal: &str| {
        let own = score(path, signal);
        let index = order.iter().position(|p| *p == path).unwrap();
        1 + order
            .iter()
            .enumerate()
            .filter(|(i, other)| {
                let other_score = score(other, signal);
                other_score > own || (other_score == own && *i < index)
            })
            .count()
    };
    let mut expected: Vec<(&str, f64)> = order
        .iter()
        .map(|path| {
            let mut value = 1.0 / (60 + rank(path, "emb")) as f64;
            if score(path, "lex") > 0.0 {
                value += 1.0 / (60 + rank(path, "lex")) as f64;
            }
            (*path, value)
        })
        .collect();
    for (path, value) in &expected {
        assert!(
            (score(path, "rrf") - value).abs() < 1e-12,
            "{path}: {} != {value}: {result}",
            score(path, "rrf")
        );
        assert_eq!(
            hit(&result, path)["score"].as_f64().unwrap(),
            score(path, "rrf")
        );
    }
    // 結果は、点の降順。
    expected.sort_by(|a, b| b.1.total_cmp(&a.1));
    assert_eq!(
        paths_of(&result),
        expected.iter().map(|(path, _)| *path).collect::<Vec<_>>(),
        "{result}"
    );
    // origin_signals は、点が 0 より大きい emb・lex。
    for path in order {
        let hit = hit(&result, path);
        assert_eq!(has_signal(hit, "emb"), score(path, "emb") > 0.0, "{path}");
        assert_eq!(has_signal(hit, "lex"), score(path, "lex") > 0.0, "{path}");
    }
    let stats = &result["stage_stats"];
    let positive = |signal: &str| order.iter().filter(|p| score(p, signal) > 0.0).count();
    assert_eq!(
        stats["emb_candidates"].as_u64().unwrap() as usize,
        positive("emb"),
        "{stats}"
    );
    assert_eq!(stats["lex_candidates"], 2, "{stats}");
    assert_eq!(stats["fused_candidates"], 3, "{stats}");
}

/// SC-01 / DES §6.3 EMB フォールバック: lex の当たり数 / emb の当たり数が 0.05 未満なら、
/// RRF ではなく emb の点の降順で返し、警告を出す。
/// 質問 "alphx" は、"alpha" と文字の並びを共有する（emb の候補になる）が、語としては一致しない（lex は 0 件）。
#[tokio::test]
async fn hybrid_falls_back_to_emb_when_lex_hardly_hits() {
    let chunks = vec![
        fake_chunk("h0", "alpha beta"),
        fake_chunk("h1", "alpha"),
        fake_chunk("h2", "gamma"),
    ];
    let result = run_search_fake(chunks, "alphx", "hybrid", 10, &[]).await;
    let stats = &result["stage_stats"];
    assert!(
        stats["emb_candidates"].as_u64().unwrap() > 0,
        "前提: emb に当たる: {stats}"
    );
    assert_eq!(
        stats["lex_candidates"], 0,
        "前提: lex に当たらない: {stats}"
    );
    let warning = result["warnings"][0].as_str().unwrap();
    assert!(warning.starts_with("emb fallback triggered"), "{warning}");
    // emb の点の降順（同点は、並びの先頭）で返り、rrf には emb の点が入る。
    let hits = result["results"].as_array().unwrap();
    for pair in hits.windows(2) {
        assert!(
            pair[0]["score_breakdown"]["emb"].as_f64().unwrap()
                >= pair[1]["score_breakdown"]["emb"].as_f64().unwrap(),
            "{result}"
        );
    }
    for result_hit in hits {
        assert_eq!(
            result_hit["score_breakdown"]["rrf"], result_hit["score_breakdown"]["emb"],
            "フォールバックでは rrf に emb の点が入る: {result_hit}"
        );
    }
    // 近いチャンク（alpha を含む h0・h1）が、遠いチャンク（gamma）より先に来る。
    let paths = paths_of(&result);
    let position = |path: &str| paths.iter().position(|p| p == path);
    assert!(
        position("h1").unwrap() < position("h2").unwrap_or(usize::MAX),
        "{result}"
    );
    assert!(
        position("h0").unwrap() < position("h2").unwrap_or(usize::MAX),
        "{result}"
    );
}

/// 設定 `bm25.b`（0〜1）は、そのとおりに効く。0 は有効な値で、文書の長さを正規化しない（LEX-01）。
/// 省略時の既定は 0.75。
#[tokio::test]
async fn bm25_b_is_honored_including_zero() {
    let chunks = || {
        vec![
            chunk("s", "needle", [1.0, 0.0, 0.0]),
            chunk("l", "needle x x x x x x x x x x x x x x", [1.0, 0.0, 0.0]),
        ]
    };
    let lex_of = |result: &Value, path: &str| {
        hit(result, path)["score_breakdown"]["lex"]
            .as_f64()
            .unwrap()
    };
    let mut scores = Vec::new();
    for b in [0.75, 0.0, 0.5, 1.0] {
        let result = run_search_with(chunks(), "needle", "lex", 10, &[], move |cfg| {
            cfg.bm25.b = b;
        })
        .await;
        if b == 0.0 {
            assert_eq!(
                lex_of(&result, "s"),
                lex_of(&result, "l"),
                "b=0 は長さを正規化しないので、同じ出現数なら同じ点になる"
            );
        } else {
            assert!(
                lex_of(&result, "s") > lex_of(&result, "l"),
                "b>0 は短い本文が有利"
            );
        }
        scores.push(lex_of(&result, "l"));
    }
    let [default, zero, half, one] = scores[..] else {
        unreachable!()
    };
    assert_ne!(zero, default, "b=0 は 0.75 と違う点になる");
    assert_ne!(half, default, "b=0.5 は 0.75 と違う点になる");
    assert_ne!(one, default, "b=1.0 は 0.75 と違う点になる");
}

/// `bm25.b` を省略した設定は、既定の 0.75 になる。
/// 要件 ID: CFG-03。
#[test]
fn bm25_b_defaults_to_075_when_omitted() {
    let yaml = example_yaml();
    assert!(yaml.contains("  b: 0.75"));
    let omitted: String = yaml
        .lines()
        .filter(|line| !line.trim_start().starts_with("b:"))
        .collect::<Vec<_>>()
        .join("\n");
    let config = parse_yaml(&omitted).unwrap();
    assert_eq!(config.bm25.b, 0.75);
    let zero = parse_yaml(&yaml.replace("  b: 0.75", "  b: 0")).unwrap();
    assert_eq!(zero.bm25.b, 0.0);
}

// ---- URL 取得と local_path（外部ネットワークには出ない。接続先は 127.0.0.1 のテスト用サーバー） ----

fn fetcher(allow_private: bool, timeout_seconds: u64) -> Fetcher {
    Fetcher::new(&FetcherConfig {
        enabled: true,
        timeout_seconds,
        allow_private,
    })
    .unwrap()
}

/// テスト用の HTTP サーバー。受けたリクエストの数を数える。
struct DocServer {
    url: Url,
    hits: Arc<AtomicUsize>,
    task: JoinHandle<()>,
}

impl DocServer {
    fn at(&self, path: &str) -> String {
        self.url.join(path).unwrap().to_string()
    }
}

fn text_response(content_type: &'static str, body: impl Into<String>) -> HttpResponse {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, content_type)],
        body.into(),
    )
        .into_response()
}

async fn doc_server() -> DocServer {
    let hits = Arc::new(AtomicUsize::new(0));
    let mut app = Router::new();
    for (path, content_type, body) in [
        ("/ok", "text/plain", "hello fetch"),
        ("/md", "text/markdown; charset=utf-8", "# T\nmarkdown body"),
        ("/json", "application/json", "{}"),
    ] {
        let hits = hits.clone();
        app = app.route(
            path,
            get(move || {
                let hits = hits.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    text_response(content_type, body)
                }
            }),
        );
    }
    let counter = hits.clone();
    app = app.route(
        "/missing",
        get(move || {
            let hits = counter.clone();
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                StatusCode::NOT_FOUND.into_response()
            }
        }),
    );
    // /redir/N は N 回リダイレクトして /redir/0 で本文を返す。
    for n in 0..=8u32 {
        let hits = hits.clone();
        app = app.route(
            &format!("/redir/{n}"),
            get(move || {
                let hits = hits.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        text_response("text/plain", "redirect end")
                    } else {
                        (
                            StatusCode::FOUND,
                            [(header::LOCATION, format!("/redir/{}", n - 1))],
                        )
                            .into_response()
                    }
                }
            }),
        );
    }
    for size in [DOCUMENT_LIMIT, DOCUMENT_LIMIT + 1] {
        let hits = hits.clone();
        app = app.route(
            &format!("/big/{size}"),
            get(move || {
                let hits = hits.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    text_response("text/plain", "a".repeat(size))
                }
            }),
        );
    }
    let counter = hits.clone();
    app = app.route(
        "/slow",
        get(move || {
            let hits = counter.clone();
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                sleep(Duration::from_secs(3)).await;
                text_response("text/plain", "late")
            }
        }),
    );
    let (url, task) = bind(app).await;
    DocServer { url, hits, task }
}

/// 取得できる本文の上限（`network.rs` の `DOCUMENT_LIMIT` と同じ 10 MiB）。
const DOCUMENT_LIMIT: usize = 10 * 1024 * 1024;

/// Content-Length を付けずに（chunked で）1 MiB ずつ送るサーバー。返すのは待受のポート。
fn chunked_server(megabytes: usize) -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        use std::io::{Read, Write};
        let Ok((mut stream, _)) = listener.accept() else {
            return;
        };
        let (mut request, mut buffer) = (Vec::new(), [0u8; 1024]);
        while !request.windows(4).any(|window| window == b"\r\n\r\n") {
            match stream.read(&mut buffer) {
                Ok(0) | Err(_) => return,
                Ok(read) => request.extend_from_slice(&buffer[..read]),
            }
        }
        let head = "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
        if stream.write_all(head.as_bytes()).is_err() {
            return;
        }
        let chunk = vec![b'a'; 1024 * 1024];
        for _ in 0..megabytes {
            let sent = stream
                .write_all(format!("{:x}\r\n", chunk.len()).as_bytes())
                .and_then(|()| stream.write_all(&chunk))
                .and_then(|()| stream.write_all(b"\r\n"));
            if sent.is_err() {
                return;
            }
        }
        let _ = stream.write_all(b"0\r\n\r\n");
    });
    port
}

/// EXT-02 / DES §7.2（SSRF 対策）: 既定（allow_private=false）では、ループバック・プライベートの接続先へ接続しない。
/// IP を直接書いた URL、名前解決の結果が公開 IP でない URL、認証情報つき URL、HTTP(S) 以外を拒否する。
/// テスト用サーバーへのリクエストは 1 件も届かない。
#[tokio::test]
async fn fetch_refuses_private_targets_by_default_without_connecting() {
    let server = doc_server().await;
    let port = server.url.port().unwrap();
    let guarded = fetcher(false, 5);
    let direct = guarded.fetch(&server.at("ok")).await.unwrap_err();
    assert!(format!("{direct:#}").contains("公開 IP"), "{direct:#}");
    for url in [
        format!("http://localhost:{port}/ok"),
        format!("http://[::1]:{port}/ok"),
        format!("http://user:pass@127.0.0.1:{port}/ok"),
        "file:///etc/hosts".to_owned(),
    ] {
        assert!(guarded.fetch(&url).await.is_err(), "{url}");
    }
    assert_eq!(server.hits.load(Ordering::SeqCst), 0);
    server.task.abort();
}

/// EXT-02 / FNC-001: allow_private=true なら取得でき、本文を返す。Content-Type が text/ 以外は拒否し、
/// HTTP のエラー状態は失敗として報告する。
#[tokio::test]
async fn fetch_returns_text_rejects_non_text_and_reports_http_errors() {
    let server = doc_server().await;
    let open = fetcher(true, 5);
    assert_eq!(open.fetch(&server.at("ok")).await.unwrap(), "hello fetch");
    assert_eq!(
        open.fetch(&server.at("md")).await.unwrap(),
        "# T\nmarkdown body",
        "text/markdown; charset=... も text/ として受け付ける"
    );
    let error = open.fetch(&server.at("json")).await.unwrap_err();
    assert!(format!("{error:#}").contains("text/"), "{error:#}");
    let error = open.fetch(&server.at("missing")).await.unwrap_err();
    assert!(format!("{error:#}").contains("HTTP 404"), "{error:#}");
    server.task.abort();
}

/// DES §7.2: 取得できる本文は 10 MiB まで。Content-Length がある本文は先に、無い（chunked の）本文は読みながら止める。
/// 要件 ID: DOC-02。
#[tokio::test]
async fn fetch_enforces_the_ten_mib_body_limit() {
    let server = doc_server().await;
    let open = fetcher(true, 30);
    let body = open
        .fetch(&server.at(&format!("big/{DOCUMENT_LIMIT}")))
        .await
        .unwrap();
    assert_eq!(body.len(), DOCUMENT_LIMIT);
    let error = open
        .fetch(&server.at(&format!("big/{}", DOCUMENT_LIMIT + 1)))
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("上限"), "{error:#}");

    let exact = chunked_server(10);
    let body = open
        .fetch(&format!("http://127.0.0.1:{exact}/"))
        .await
        .unwrap();
    assert_eq!(body.len(), DOCUMENT_LIMIT);
    let over = chunked_server(11);
    let error = open
        .fetch(&format!("http://127.0.0.1:{over}/"))
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("上限"), "{error:#}");
    server.task.abort();
}

/// DES §7.2 / 設定 `fetcher.timeout_seconds`: 応答が遅いサーバーは、タイムアウトで失敗にする。
/// 要件 ID: EXT-02。
#[tokio::test]
async fn fetch_times_out_on_a_slow_server() {
    let server = doc_server().await;
    let started = std::time::Instant::now();
    let result = fetcher(true, 1).fetch(&server.at("slow")).await;
    assert!(result.is_err());
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "タイムアウトを待たずに 3 秒かかった"
    );
    server.task.abort();
}

/// DES §7.2: リダイレクトは辿るが、回数に上限がある（設計書は「最大 5 回」）。
/// 3 回までは辿れ、6 回以上は失敗する。ちょうど上限の回数（5 回は成功、6 回は失敗）は、
/// ops の `redirects_are_followed_up_to_five_times` が確かめる。
/// 要件 ID: DOC-02。
#[tokio::test]
async fn fetch_follows_redirects_but_stops_beyond_the_limit() {
    let server = doc_server().await;
    let open = fetcher(true, 10);
    for hops in 0..=3 {
        let body = open
            .fetch(&server.at(&format!("redir/{hops}")))
            .await
            .unwrap_or_else(|error| panic!("{hops} 回のリダイレクト: {error:#}"));
        assert_eq!(body, "redirect end", "{hops} 回");
    }
    for hops in [6, 8] {
        let error = open
            .fetch(&server.at(&format!("redir/{hops}")))
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("リダイレクト"), "{error:#}");
    }
    server.task.abort();
}

/// FNC-001 local_path: 親参照（`..`）を含まない絶対パスだけを受け付ける。実在する通常ファイルで、
/// 10 MiB 以下のものだけを読む。相対パス・`..` を含むパス・存在しないパス・ディレクトリ・10 MiB 超は失敗する。
#[test]
fn read_local_enforces_absolute_path_no_parent_regular_file_and_size_limit() {
    let workspace = Workspace::new();
    let dir = std::env::current_dir()
        .unwrap()
        .join(&workspace.0)
        .canonicalize()
        .unwrap();
    fs::write(dir.join("doc.md"), "# hi\n日本語").unwrap();
    fs::create_dir(dir.join("sub")).unwrap();
    assert_eq!(
        network::read_local(&dir.join("doc.md")).unwrap(),
        "# hi\n日本語"
    );

    let failure = |path: &Path| format!("{:#}", network::read_local(path).unwrap_err());
    assert!(failure(Path::new("doc.md")).contains("絶対パス"));
    // `..` を解決すると実在するファイルになるパスでも拒否する。
    let through_parent = dir.join("sub").join("..").join("doc.md");
    assert!(through_parent.canonicalize().is_ok());
    assert!(failure(&through_parent).contains("絶対パス"));
    assert!(failure(&dir.join("none.md")).contains("解決できません"));
    assert!(
        failure(&dir).contains("通常ファイル"),
        "ディレクトリは読まない"
    );

    fs::write(dir.join("ten.md"), vec![b'a'; DOCUMENT_LIMIT]).unwrap();
    assert_eq!(
        network::read_local(&dir.join("ten.md")).unwrap().len(),
        DOCUMENT_LIMIT
    );
    fs::write(dir.join("over.md"), vec![b'a'; DOCUMENT_LIMIT + 1]).unwrap();
    assert!(failure(&dir.join("over.md")).contains("10 MiB"));
}

/// FNC-001 / エラーケース表: content・url・local_path は排他（ちょうど 1 つ）。
/// url の取得失敗や排他違反の文書は、失敗として報告し、他の文書の処理を続ける。url と local_path の本文は検索できる。
#[tokio::test]
async fn upsert_url_and_local_path_sources_continue_past_failures() {
    let server = doc_server().await;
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
    let local = dir.join("local.md");
    fs::write(&local, "# L\nlocal body").unwrap();
    let local = local.to_string_lossy().into_owned();

    let documents = json!([
        {"path":"u.md","url":server.at("md")},
        {"path":"l.md","local_path":local},
        {"path":"bad.md","url":server.at("missing")},
        {"path":"both.md","content":"# B\nx","local_path":local},
        doc("c.md", "c body"),
    ]);
    let result = env.upsert("test", "main", documents).await;
    assert_eq!(result["processed"], 3, "{result}");
    assert_eq!(result["failed"], 2, "{result}");
    let error_of = |path: &str| -> String {
        result["errors"]
            .as_array()
            .unwrap()
            .iter()
            .find(|error| error["path"] == path)
            .unwrap_or_else(|| panic!("{path}: {result}"))["error"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    assert!(error_of("bad.md").contains("404"));
    assert!(error_of("both.md").contains("いずれか 1 つ"));
    assert_eq!(env.grep(None, "markdown body").await, ["u.md"]);
    assert_eq!(env.grep(None, "local body").await, ["l.md"]);
    assert_eq!(env.grep(None, "c body").await, ["c.md"]);
    assert_eq!(
        env.count("SELECT COUNT(*) FROM records WHERE file_id IN ('bad.md','both.md')"),
        0
    );
    server.task.abort();
    env.finish().await;
}

/// EXT-02 / DES §7.2: 既定の設定（allow_private=false）のサーバーは、url がループバックを指す文書を
/// 取得せず、失敗として報告する。テスト用サーバーへのリクエストは届かない。
#[tokio::test]
async fn upsert_refuses_a_private_url_by_default() {
    let server = doc_server().await;
    let mut env = Env::with(|cfg| cfg.fetcher.enabled = true).await;
    let result = env
        .upsert(
            "test",
            "main",
            json!([{"path":"u.md","url":server.at("ok")}]),
        )
        .await;
    assert_eq!(result["processed"], 0, "{result}");
    assert_eq!(result["failed"], 1, "{result}");
    assert!(
        result["errors"][0]["error"]
            .as_str()
            .unwrap()
            .contains("公開 IP"),
        "{result}"
    );
    assert_eq!(server.hits.load(Ordering::SeqCst), 0);
    server.task.abort();
    env.finish().await;
}

/// EXT-03: URL からの取得は、既定で無効。`url` を指定した文書は、ネットワークに出ずに、その文書だけが失敗する
/// （設定の項目名を含む案内が付く）。`content`・`local_path` の文書は登録できる。
/// 設定ファイルは、`fetcher.enabled` を省略すれば無効、`true` なら有効になる。
#[tokio::test]
async fn url_fetching_is_disabled_by_default_and_never_touches_the_network() {
    let server = doc_server().await;
    // 既定（サンプルの設定）では無効。private を許可していても、`enabled` が無ければ取得しない。
    let mut env = Env::with(|cfg| cfg.fetcher.allow_private = true).await;
    let result = env
        .upsert(
            "test",
            "main",
            json!([
                {"path":"u.md","url":server.at("md")},
                doc("c.md", "c body"),
            ]),
        )
        .await;
    assert_eq!(result["processed"], 1, "{result}");
    assert_eq!(result["failed"], 1, "{result}");
    assert_eq!(result["errors"][0]["file_id"], "u.md", "{result}");
    assert!(
        result["errors"][0]["error"]
            .as_str()
            .unwrap()
            .contains("fetcher.enabled"),
        "{result}"
    );
    assert_eq!(
        server.hits.load(Ordering::SeqCst),
        0,
        "無効のとき、取得しに行かない"
    );
    assert_eq!(env.grep(None, "c body").await, ["c.md"]);
    server.task.abort();
    env.finish().await;

    let example = example_yaml();
    assert!(!parse_yaml(&example).unwrap().fetcher.enabled);
    let without = example
        .lines()
        .filter(|line| !line.trim_start().starts_with("enabled:"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!parse_yaml(&without).unwrap().fetcher.enabled);
    let enabled = example.replace("  enabled: false ", "  enabled: true ");
    assert!(parse_yaml(&enabled).unwrap().fetcher.enabled);
}

// ---- 設定と起動（CFG-01 / CFG-03 / PRE-01） ----

fn example_yaml() -> String {
    include_str!("../../doc-db.yaml.example").to_owned()
}

fn parse_yaml(yaml: &str) -> anyhow::Result<Config> {
    Config::parse(yaml.as_bytes(), Path::new("/home/docdb"))
}

/// 設定の最上位の節 `name:` を、その下のインデントされた行ごと取り除く。
pub(super) fn without_section(yaml: &str, name: &str) -> String {
    let header = format!("{name}:");
    let mut skipping = false;
    let mut kept = Vec::new();
    for line in yaml.lines() {
        if line.starts_with(&header) {
            skipping = true;
            continue;
        }
        if skipping
            && (line.starts_with(char::is_whitespace) || line.starts_with('#') || line.is_empty())
        {
            continue;
        }
        skipping = false;
        kept.push(line);
    }
    kept.join("\n")
}

/// CFG-03 / DES §9.1: 必須の節が欠けた設定は起動を中止する。既存の節のうちの例外は log・trash と、APP-004 CFG-403 の
/// embedding・rerank（openai の値。省略すると同梱の設定サンプルと同じ値）で、省略すると既定値になる
/// （trash の既定値は、ops の `trash_section_is_optional_with_documented_defaults` が確かめる）。
/// このほか、APP-004 CFG-404 の provider・local の節も省略できる。
/// APP-004 CFG-401: CFG-403 の節を除く必須の節（server・chunker・bm25・fetcher）の欠落は、引き続き起動を中止する。
/// APP-004 CFG-403・CFG-406: embedding と rerank の節を省略すると、各項目（model・dim・timeout_seconds・factor）が
/// 同梱の設定サンプルと同じ値になる（旧 CFG-03 の「embedding・rerank の節は必須」を置き換える）。
#[test]
fn config_requires_core_sections_and_defaults_optional_inference_sections() {
    let yaml = example_yaml();
    assert!(parse_yaml(&yaml).is_ok());
    let full = parse_yaml(&yaml).unwrap();
    let cut = without_section(&without_section(&yaml, "embedding"), "rerank");
    assert!(
        yaml.lines().any(|line| line.starts_with("embedding:"))
            && yaml.lines().any(|line| line.starts_with("rerank:"))
            && !cut
                .lines()
                .any(|line| line.starts_with("embedding:") || line.starts_with("rerank:")),
        "embedding と rerank の節を取り除けていない"
    );
    let defaults = parse_yaml(&cut).expect("embedding と rerank は省略できる（CFG-403）");
    assert_eq!(defaults.embedding.model, full.embedding.model);
    assert_eq!(defaults.embedding.dim, full.embedding.dim);
    assert_eq!(
        defaults.embedding.timeout_seconds,
        full.embedding.timeout_seconds
    );
    assert_eq!(defaults.rerank.model, full.rerank.model);
    assert_eq!(defaults.rerank.factor, full.rerank.factor);
    assert_eq!(defaults.rerank.timeout_seconds, full.rerank.timeout_seconds);
    for section in ["server", "chunker", "bm25", "fetcher"] {
        let cut = without_section(&yaml, section);
        assert_ne!(cut, yaml, "{section} の節を取り除けていない");
        assert!(
            parse_yaml(&cut).is_err(),
            "{section} を省略しても起動できてしまう"
        );
    }
    let cut = without_section(&yaml, "log");
    assert_ne!(cut, yaml);
    let cfg = parse_yaml(&cut).unwrap();
    assert_eq!(cfg.log.path, "/home/docdb/.doc-db/doc-db.log");
    assert_eq!(cfg.log.level, "info");
}

/// CFG-03 / DES §9.1: 未知のキー（入れ子の中も）、型の不一致、値域外の値は起動を中止する。
#[test]
fn config_rejects_unknown_keys_wrong_types_and_out_of_range_values() {
    let yaml = example_yaml();
    let mutated = |from: &str, to: &str| {
        assert!(yaml.contains(from), "{from} が設定の例に無い");
        yaml.replacen(from, to, 1)
    };
    let cases = [
        (
            "入れ子の未知キー",
            mutated(
                "  allow_private: false",
                "  allow_private: false\n  bogus: 1",
            ),
        ),
        ("port が文字列", mutated("port: 58080", "port: \"abc\"")),
        ("port が 0", mutated("port: 58080", "port: 0")),
        ("port が範囲外", mutated("port: 58080", "port: 70000")),
        ("dim が 0", mutated("dim: 3072", "dim: 0")),
        (
            "embedding の timeout が 0",
            mutated("timeout_seconds: 60", "timeout_seconds: 0"),
        ),
        ("rerank.factor が 0", mutated("factor: 3", "factor: 0")),
        (
            "max_chunk_size が 0",
            mutated("max_chunk_size: 1500", "max_chunk_size: 0"),
        ),
        ("bm25.k1 が 0", mutated("k1: 1.5", "k1: 0")),
        ("bm25.b が範囲外", mutated("b: 0.75", "b: 1.5")),
        (
            "retention_days が 0",
            mutated("retention_days: 3", "retention_days: 0"),
        ),
        (
            "log.level が不正",
            mutated("level: \"info\"", "level: \"trace\""),
        ),
    ];
    for (label, yaml) in cases {
        assert!(parse_yaml(&yaml).is_err(), "{label}: 起動できてしまう");
    }
}

/// DES §9 / 設定の例: `server.db_path` と `log.path` の先頭 `~/` は $HOME に展開される（v0.1.10+）。
/// 要件 ID: CFG-01。
#[test]
fn config_expands_home_prefix() {
    let cfg = parse_yaml(&example_yaml()).unwrap();
    assert_eq!(cfg.server.db_path, "/home/docdb/.doc-db/docdb.sqlite");
    assert_eq!(cfg.log.path, "/home/docdb/.doc-db/doc-db.log");
}

/// EMB-02 / DES §4.1: 起動時に、既存の Embedding の次元数が設定と違えば起動を中止する（モデル変更後の DB 再構築が必要）。
/// 保存形式（ベクトルの長さ ≠ 次元数 × 4）が壊れていても同じ。
#[test]
fn startup_fails_when_stored_embeddings_do_not_match_the_configured_dim() {
    let workspace = Workspace::new();
    let path = workspace.0.join("dim.sqlite");
    seed_legacy_sqlite(&path, "# 見出し\nbody"); // 次元数 3 のベクトルが 1 件。
    let open = |dim| Store::open(path.to_str().unwrap(), dim);
    assert!(open(3).is_ok());
    let error = open(4).err().expect("次元数が違うのに起動できた");
    assert!(error.to_string().contains("次元数"), "{error:#}");

    Connection::open(&path)
        .unwrap()
        .execute("UPDATE embeddings SET vector=zeroblob(8)", [])
        .unwrap();
    assert!(
        open(3).is_err(),
        "ベクトルの長さが次元数と合わないのに起動できた"
    );
}

/// このテストバイナリ自身を子プロセスとして起動し、`test` の 1 件だけを実行する。
/// 環境変数を、このプロセスの他のテストに影響させずに変えるため（`unsafe` は禁止されている）。
/// 子プロセスの標準出力を返す（出力の内容を確かめるテストのため）。
pub(super) fn run_child(test: &str, case: &str, set: &[(&str, &str)], remove: &[&str]) -> String {
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", test, "--nocapture", "--test-threads=1"])
        .env("DOCDB_SPEC_CHILD", "1")
        .env("DOCDB_SPEC_CASE", case);
    for name in remove {
        command.env_remove(name);
    }
    for (name, value) in set {
        command.env(name, value);
    }
    let output = command.output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{case}: {stdout}{stderr}");
    assert!(
        stdout.contains("CHILD-OK"),
        "{case}: 子プロセスのテストが実行されていない: {stdout}{stderr}"
    );
    stdout.into_owned()
}

pub(super) fn child_case() -> Option<String> {
    std::env::var_os("DOCDB_SPEC_CHILD")?;
    Some(std::env::var("DOCDB_SPEC_CASE").unwrap())
}

/// `api_key_is_required_at_startup_with_the_documented_fallback` の子プロセス側。単独で実行したときは何もしない。
#[test]
fn child_openai_key() {
    let Some(case) = child_case() else {
        return;
    };
    // APP-004 PRE-401: provider.select が openai のときだけ、API キーが必須（キーが無ければ起動を中止する）。
    // キーは、起動と同じく環境変数から決める（OPENAI_API_DOCDB_KEY を優先し、無いか空なら OPENAI_API_KEY）。
    let mut cfg =
        Config::parse(include_bytes!("../../doc-db.yaml.example"), Path::new("/")).unwrap();
    cfg.provider.select = crate::config::Select::Openai;
    let key = crate::network::select_api_key(|name| std::env::var(name).ok()).ok();
    match case.as_str() {
        "none" => {
            assert!(key.is_none(), "環境変数が無いのに API キーが決まった");
            let runtime = tokio::runtime::Runtime::new().unwrap();
            runtime.block_on(async move {
                // OpenAI の mock。動作テストの要求が来たら数える（キーが無ければ 0 回のはず）。
                let openai_hits = Arc::new(AtomicUsize::new(0));
                let counter = openai_hits.clone();
                let openai = Router::new().route(
                    "/embeddings",
                    post(move || {
                        counter.fetch_add(1, Ordering::SeqCst);
                        async {
                            json!({"data": [{"index": 0, "embedding": [1, 0, 0]}]}).to_string()
                        }
                    }),
                );
                let (openai_url, openai_task) = bind(openai).await;

                // PRE-401（a）・PRV-04: openai を明示してキーが無ければ、動作テストをせずに起動を中止し、
                // local へ切り替えない。原因（キーが無いこと）と、local か auto を選べることを報告する。
                let error = network::select_with(&cfg, key.clone(), openai_url.clone())
                    .await
                    .err()
                    .expect("API キーが無いのに起動できた");
                let message = format!("{error:#}");
                for needle in ["OPENAI_API_DOCDB_KEY", "OPENAI_API_KEY", "local", "auto"] {
                    assert!(message.contains(needle), "{needle} がない: {message}");
                }
                assert_eq!(
                    openai_hits.load(Ordering::SeqCst),
                    0,
                    "キーが無いのに動作テストを行った"
                );

                // PRE-401（b）・SEC-403: auto でキーが無ければ、キーを求めずに local へ進む（理由 no_api_key）。
                let local = Router::new().route(
                    "/v1/embeddings",
                    post(|| async {
                        json!({"data": [{"index": 0, "embedding": [1, 0, 0]}]}).to_string()
                    }),
                );
                let (local_url, local_task) = bind(local).await;
                cfg.provider.select = crate::config::Select::Auto;
                cfg.local.base_url = local_url.as_str().trim_end_matches('/').to_owned();
                cfg.local.dim = 3;
                let chosen = network::select_with(&cfg, key, openai_url)
                    .await
                    .expect("auto でキーが無いのに local で起動できない");
                assert_eq!(chosen.inference.provider(), network::Provider::Local);
                assert_eq!(chosen.inference.reason(), "no_api_key");
                assert_eq!(openai_hits.load(Ordering::SeqCst), 0);
                openai_task.abort();
                local_task.abort();
            });
        }
        "fallback" | "empty_primary" => assert_eq!(
            key.as_deref(),
            Some("fallback-key"),
            "OPENAI_API_DOCDB_KEY が無いか空なら OPENAI_API_KEY を使う"
        ),
        other => panic!("未知のケース: {other}"),
    }
    println!("CHILD-OK");
}

/// PRE-01 / DES §10: `OPENAI_API_DOCDB_KEY` と `OPENAI_API_KEY` の両方が未設定なら起動を中止する。
/// `OPENAI_API_DOCDB_KEY` が無いか空なら、`OPENAI_API_KEY` を使う。
/// APP-004 PRE-401・PRV-04 で置き換え: 起動を中止するのは provider.select が openai のときで、動作テストを行わず、
/// local へ切り替えない。auto でキーが無ければ local へ進む。キーの優先順位は変わらない。
#[test]
fn api_key_is_required_at_startup_with_the_documented_fallback() {
    let test = "tests::spec::child_openai_key";
    run_child(
        test,
        "none",
        &[],
        &["OPENAI_API_DOCDB_KEY", "OPENAI_API_KEY"],
    );
    run_child(
        test,
        "fallback",
        &[("OPENAI_API_KEY", "fallback-key")],
        &["OPENAI_API_DOCDB_KEY"],
    );
    run_child(
        test,
        "empty_primary",
        &[
            ("OPENAI_API_DOCDB_KEY", ""),
            ("OPENAI_API_KEY", "fallback-key"),
        ],
        &[],
    );
}

/// `missing_config_file_is_created_and_existing_one_is_preserved` の子プロセス側。
#[test]
fn child_config_load() {
    let Some(case) = child_case() else {
        return;
    };
    match case.as_str() {
        "missing" => {
            let (path, cfg) = Config::load(false).unwrap();
            assert!(!path.parent().unwrap().exists());
            assert_eq!(cfg.server.port, 58080);
            let (created, _) = Config::load(true).unwrap();
            assert_eq!(created, path);
            assert_eq!(fs::read(path).unwrap(), example_yaml().as_bytes());
        }
        "present" => {
            let (path, cfg) = Config::load(true).unwrap();
            assert!(path.ends_with(".doc-db/doc-db.yaml"));
            let home = std::env::var("HOME").unwrap();
            assert_eq!(cfg.server.db_path, format!("{home}/.doc-db/docdb.sqlite"));
            assert_eq!(cfg.server.port, 58081);
        }
        "invalid" | "dangling" => {
            assert!(Config::load(false).is_err());
            assert!(Config::load(true).is_err());
        }
        "provider_set" => {
            crate::provider_cli::set(crate::config::Select::Local).unwrap();
            let (_, cfg) = Config::load(false).unwrap();
            assert_eq!(cfg.provider.select.as_str(), "local");
            assert_eq!(cfg.server.port, 58080);
        }
        other => panic!("未知のケース: {other}"),
    }
    println!("CHILD-OK");
}

/// CFG-01 / DES §9.1: 未配置なら既定設定を作り、既存の設定やリンクは上書きしない。
#[test]
fn missing_config_file_is_created_and_existing_one_is_preserved() {
    let workspace = Workspace::new();
    let base = std::env::current_dir()
        .unwrap()
        .join(&workspace.0)
        .canonicalize()
        .unwrap();
    let empty_home = base.join("empty-home");
    fs::create_dir(&empty_home).unwrap();
    let home = base.join("home");
    fs::create_dir_all(home.join(".doc-db")).unwrap();
    let path = home.join(".doc-db/doc-db.yaml");
    let custom = example_yaml().replace("58080", "58081");
    fs::write(&path, &custom).unwrap();

    let test = "tests::spec::child_config_load";
    run_child(
        test,
        "missing",
        &[("HOME", empty_home.to_str().unwrap())],
        &[],
    );
    let provider_home = base.join("provider-home");
    fs::create_dir(&provider_home).unwrap();
    run_child(
        test,
        "provider_set",
        &[("HOME", provider_home.to_str().unwrap())],
        &[],
    );
    run_child(test, "present", &[("HOME", home.to_str().unwrap())], &[]);
    assert_eq!(fs::read_to_string(&path).unwrap(), custom);
    fs::write(&path, "server: [").unwrap();
    run_child(test, "invalid", &[("HOME", home.to_str().unwrap())], &[]);
    assert_eq!(fs::read_to_string(&path).unwrap(), "server: [");
    fs::remove_file(&path).unwrap();
    let target = home.join("missing.yaml");
    std::os::unix::fs::symlink(&target, &path).unwrap();
    run_child(test, "dangling", &[("HOME", home.to_str().unwrap())], &[]);
    assert_eq!(fs::read_link(path).unwrap(), target);
    assert!(!target.exists());
}

// ---- 同時実行（SYN-08）とシャットダウン（GC-05） ----

/// 条件が成り立つまで待つ（最大 5 秒）。
pub(super) async fn wait_until(what: &str, mut ready: impl FnMut() -> bool) {
    for _ in 0..500 {
        if ready() {
            return;
        }
        sleep(Duration::from_millis(10)).await;
    }
    panic!("待機がタイムアウトしました: {what}");
}

/// 同期ジョブが running でなくなるまで待ち、最後の状態を返す（最大 5 秒）。
pub(super) async fn wait_job(mcp: &mut Mcp, job_id: &str) -> Value {
    for _ in 0..500 {
        let status = mcp.tool("get_sync_status", json!({"job_id":job_id})).await;
        if status["status"] != "running" {
            return status;
        }
        sleep(Duration::from_millis(10)).await;
    }
    panic!("同期ジョブが終わらない: {job_id}");
}

/// 本文に SLOW を含む文書の同期を始め、Embedding の待ちで止まった（KEY のロックを保持している）状態にして、job_id を返す。
pub(super) async fn start_stalled_sync(env: &mut Env) -> String {
    let job = env
        .mcp
        .tool(
            "sync_documents",
            json!({"key":"test","series":"branch","documents":[doc("slow.md","SLOW body")]}),
        )
        .await;
    let embed_calls = env.embed_calls.clone();
    wait_until("同期が Embedding を呼ぶ", move || {
        embed_calls.load(Ordering::SeqCst) == 1
    })
    .await;
    job["job_id"].as_str().unwrap().to_owned()
}

/// SYN-08: sync_documents の実行中、同じ KEY への他の書き込みは拒否されず、sync が終わるまで待たされる。
/// 別の KEY への書き込みは待たされない（排他の粒度は KEY 単位）。
#[tokio::test]
async fn sync_blocks_other_writes_on_the_same_key_but_not_on_other_keys() {
    let mut env = Env::new().await;
    let job_id = start_stalled_sync(&mut env).await;

    // 同じ KEY の upsert は、sync が終わるまで進まない（Embedding にも届かない）。
    let mut second = connect(env.mcp_url.clone()).await;
    let blocked = tokio::spawn(async move {
        second
            .tool(
                "upsert_documents",
                json!({"key":"test","series":"main","documents":[doc("b.md","b body")]}),
            )
            .await
    });
    sleep(Duration::from_millis(300)).await;
    assert!(
        !blocked.is_finished(),
        "同じ KEY の upsert が sync を待たなかった"
    );
    assert_eq!(env.embed_calls.load(Ordering::SeqCst), 1);

    // 別の KEY は影響を受けない。
    let free = tokio::time::timeout(
        Duration::from_secs(5),
        env.upsert("other", "main", json!([doc("c.md", "c body")])),
    )
    .await
    .expect("別の KEY の upsert が待たされた");
    assert_eq!(free["processed"], 1, "{free}");
    let status = env
        .mcp
        .tool("get_sync_status", json!({"job_id":job_id}))
        .await;
    assert_eq!(status["status"], "running");
    assert!(!blocked.is_finished());

    // sync が終わると、待たされていた upsert が続きを行う。
    env.gate.add_permits(1);
    let result = tokio::time::timeout(Duration::from_secs(5), blocked)
        .await
        .expect("sync の完了後も upsert が終わらない")
        .unwrap();
    assert_eq!(result["processed"], 1, "{result}");
    let status = wait_job(&mut env.mcp, &job_id).await;
    assert_eq!(status["status"], "done", "{status}");
    assert_eq!(status["processed"], 1, "{status}");
    assert_eq!(env.embed_calls.load(Ordering::SeqCst), 3);
    assert_eq!(env.grep(None, "b body").await, ["b.md"]);
    env.finish().await;
}

/// GC-05: サーバーがシャットダウンするとき、実行中の sync ジョブは中断され、状態が failed になる
/// （進行中のまま応答が返らなくなることを避ける）。
#[tokio::test]
async fn shutdown_marks_a_running_sync_job_failed() {
    let mut env = Env::new().await;
    let job_id = start_stalled_sync(&mut env).await;
    let status = env
        .mcp
        .tool("get_sync_status", json!({"job_id":job_id}))
        .await;
    assert_eq!(status["status"], "running");

    env.server.begin_shutdown();
    let status = wait_job(&mut env.mcp, &job_id).await;
    assert_eq!(status["status"], "failed", "{status}");
    assert!(
        status["errors"][0].as_str().unwrap().contains("中断"),
        "{status}"
    );
    env.gate.add_permits(1);
    env.finish().await;
}

// ---- 日本語の文章の質問（QLT-01 / LEX-01）と、文書単位の候補（ALL-01） ----

/// QLT-01 ①・LEX-01: 助詞を含む日本語の文章で質問しても、BM25（lex）が、
/// 質問の語を含む本文に当たる。文章全体が本文にそのまま入っている必要はない。
#[tokio::test]
async fn japanese_sentence_query_reaches_documents_through_lex() {
    let chunks = vec![
        chunk(
            "j1",
            "名刺をカメラで撮影して、連絡先に登録する機能の仕様。",
            [0.0, 1.0, 0.0],
        ),
        chunk(
            "j2",
            "設定画面で、連絡先の並び替え条件を選ぶ。",
            [0.0, 1.0, 0.0],
        ),
        chunk("j3", "電話番号の国際形式の扱い。", [0.0, 1.0, 0.0]),
    ];
    let result = run_search(chunks, "名刺を登録する方法を知りたい", "lex", 10, &[]).await;
    let paths = paths_of(&result);
    assert_eq!(paths.first().map(String::as_str), Some("j1"), "{result}");
    assert!(!paths.contains(&"j3".to_owned()), "{result}");
    assert_eq!(hit(&result, "j1")["origin_signals"], json!(["lex"]));
}

/// ALL-01: 候補は、各検索方法のチャンクの上位 top_n 件に加えて、
/// 文書の順位が上位 top_n 件に入る文書の最良のチャンクを含む。
/// 上位の文書がチャンクを多数持っていても、次の文書が押し出されない。
#[tokio::test]
async fn all_includes_best_chunk_of_each_top_document() {
    // 質問の Embedding は [1,0,0]。文書 a は 3 チャンクとも類似度 1.0。b が 0.707、c が 0.447、d が 0.196。
    let chunks = vec![
        chunk("a", "zzz", [1.0, 0.0, 0.0]),
        chunk("a", "zzz", [1.0, 0.0, 0.0]),
        chunk("a", "zzz", [1.0, 0.0, 0.0]),
        chunk("b", "zzz", [1.0, 1.0, 0.0]),
        chunk("b", "zzz", [1.0, 1.0, 0.0]),
        chunk("c", "zzz", [1.0, 2.0, 0.0]),
        chunk("d", "zzz", [1.0, 5.0, 0.0]),
    ];
    let result = run_search(chunks, "needle", "all", 2, &[]).await;
    let paths = paths_of(&result);
    // チャンク順位の上位 2 件は a の 2 件。文書順位の上位 2 文書は a と b。
    assert_eq!(paths.iter().filter(|p| *p == "a").count(), 2, "{result}");
    assert_eq!(paths.iter().filter(|p| *p == "b").count(), 1, "{result}");
    assert!(!paths.contains(&"c".to_owned()), "{result}");
    assert!(!paths.contains(&"d".to_owned()), "{result}");
    assert_eq!(hit(&result, "b")["origin_signals"], json!(["emb"]));
}

/// LEX-03・SPC-01: 質問にファイル名を書けば、本文にその名前が無くても、そのファイルのチャンクが候補になる。
/// 質問の中のファイル名は、呼び出し側が literals に指定しなくても、サーバーが検出して grep する。
/// grep の対象は、その名前を持つチャンクだけ（名前を持たないチャンクは、emb などで候補に入りうるが、grep されない）。
#[tokio::test]
async fn file_name_in_question_finds_the_file_even_when_body_lacks_the_name() {
    let file = "rules/layer/ui/design_token.md";
    let chunks = vec![
        fake_chunk(file, "色の命名規則"),
        fake_chunk("rules/other.md", "別の内容"),
    ];
    let result = run_search_fake(
        chunks,
        "design_token.md に定義されている色を知りたい",
        "all",
        10,
        &[],
    )
    .await;
    assert!(has_signal(hit(&result, file), "grep"), "{result}");
    for result_hit in result["results"].as_array().unwrap() {
        if result_hit["path"] != file {
            assert!(!has_signal(result_hit, "grep"), "{result_hit}");
        }
    }
}

/// LEX-03: 文書パスは、実ファイルの場所（`local_path`）があればそれ。`path` は識別子（DLID など）でよく、
/// ファイル名を含まなくても、質問に書かれたファイル名で、そのファイルのチャンクが候補になる。
/// `local_path` を持たない文書（`content`・`url`）は、`path` で一致する。
#[tokio::test]
async fn file_name_is_matched_against_the_real_location_not_the_identifier() {
    let mut by_file = fake_chunk("DLID-aaaa", "色の命名規則");
    by_file.local_path = Some(Arc::from("/work/rules/layer/ui/design_token.md"));
    let mut other = fake_chunk("DLID-bbbb", "別の内容");
    other.local_path = Some(Arc::from("/work/rules/other.md"));
    let by_identifier = fake_chunk("inline/palette_guide.md", "配色の指針");
    let result = run_search_fake(
        vec![by_file, other, by_identifier],
        "design_token.md と palette_guide.md に定義されている色を知りたい",
        "all",
        10,
        &[],
    )
    .await;
    assert!(has_signal(hit(&result, "DLID-aaaa"), "grep"), "{result}");
    assert!(
        has_signal(hit(&result, "inline/palette_guide.md"), "grep"),
        "{result}"
    );
    for result_hit in result["results"].as_array().unwrap() {
        if result_hit["path"] == "DLID-bbbb" {
            assert!(!has_signal(result_hit, "grep"), "{result_hit}");
        }
    }
}

/// LEX-03: 見出し階層パスも BM25 の対象になる（本文に無い語でも、見出しにあれば当たる）。
#[tokio::test]
async fn heading_path_is_searched_by_lex() {
    let mut with_heading = chunk("a.md", "説明のみの本文", [0.0, 1.0, 0.0]);
    with_heading.heading_path = "ダイヤルパッド > 長押し".to_owned();
    let chunks = vec![with_heading, chunk("b.md", "別の本文", [0.0, 1.0, 0.0])];
    let result = run_search(chunks, "ダイヤルパッドの長押し", "lex", 10, &[]).await;
    assert_eq!(paths_of(&result), ["a.md"], "{result}");
}

/// SPC-02: 一般語は、literals に指定しない限り、自動では grep されない（日本語の一般語を含む。Issue #13）。
/// 一般語の関連は、emb と lex が拾う（取りこぼさない）。対照として、literals に指定すれば grep される。
#[tokio::test]
async fn general_words_are_not_grepped_automatically() {
    let chunks = || {
        vec![
            fake_chunk("a.md", "CSV の取り込み"),
            fake_chunk("b.md", "コンテナの管理画面で、登録した項目を並び替える"),
        ]
    };
    for (query, expected) in [
        ("CSV について", "a.md"),
        ("コンテナについて", "b.md"),
        ("登録の方法", "b.md"),
    ] {
        let result = run_search_fake(chunks(), query, "all", 10, &[]).await;
        for result_hit in result["results"].as_array().unwrap() {
            assert!(!has_signal(result_hit, "grep"), "{query}: {result_hit}");
        }
        // 一般語でも、その語を含む文書は、emb・lex で拾われる。
        assert!(
            has_signal(hit(&result, expected), "lex") || has_signal(hit(&result, expected), "emb"),
            "{query}: {result}"
        );
    }
    // 対照: literals に指定した語は、grep される。
    let result = run_search_fake(chunks(), "コンテナについて", "all", 10, &["コンテナ"]).await;
    assert!(has_signal(hit(&result, "b.md"), "grep"), "{result}");
}

// ---- Embedding 失敗時の縮退（QRY-DEG-01。呼び出し側が lexical_fallback を指定したときだけ） ----

/// 質問の Embedding が常に失敗する（HTTP 500）mock で、search::run を直接呼ぶ。
async fn try_search_embedding_down(
    chunks: Vec<Chunk>,
    query: &str,
    mode: &str,
    literals: &[&str],
    lexical_fallback: bool,
) -> anyhow::Result<Value> {
    let mut cfg =
        Config::parse(include_bytes!("../../doc-db.yaml.example"), Path::new("/")).unwrap();
    cfg.embedding.dim = 3;
    let mock = Router::new().route(
        "/embeddings",
        post(|| async { (StatusCode::INTERNAL_SERVER_ERROR, "down") }),
    );
    let (url, task) = bind(mock).await;
    let api = Inference::mock(&cfg, url).unwrap();
    let request = search::Query {
        text: query.to_owned(),
        mode: Mode::parse(mode).unwrap(),
        top: 10,
        literals: literals
            .iter()
            .map(|literal| (*literal).to_owned())
            .collect(),
        lexical_fallback,
    };
    let result = search::run(chunks, request, &cfg.bm25, &api).await;
    task.abort();
    result.map(|result| serde_json::to_value(&result).unwrap())
}

/// QRY-DEG-01: `lexical_fallback` を指定した all / rerank は、質問の Embedding に失敗しても、
/// エラーにせず、lex と grep だけで候補を返す。品質の低下は warnings で知らせる。
#[tokio::test]
async fn all_degrades_to_lex_and_grep_when_embedding_fails_and_fallback_is_requested() {
    let chunks = || {
        vec![
            chunk("a.md", "needle の説明", [1.0, 0.0, 0.0]),
            chunk("b.md", "別の内容", [1.0, 0.0, 0.0]),
        ]
    };
    for mode in ["all", "rerank"] {
        let result = try_search_embedding_down(chunks(), "needle", mode, &["別の"], true)
            .await
            .unwrap_or_else(|error| panic!("{mode} はエラーにならない: {error:#}"));
        assert_eq!(hit(&result, "a.md")["origin_signals"], json!(["lex"]));
        assert_eq!(hit(&result, "b.md")["origin_signals"], json!(["grep"]));
        assert_eq!(result["stage_stats"]["emb_candidates"], 0, "{result}");
        // 警告は「Embedding の失敗で、結果が語彙一致と全文 GREP だけである」旨を、記録する（文の全文は固定しない）。
        let warnings = result["warnings"].as_array().unwrap();
        assert!(
            warnings.iter().any(|warning| warning
                .as_str()
                .unwrap()
                .to_ascii_lowercase()
                .contains("embedding failed")),
            "{mode}: {result}"
        );
    }
}

/// QRY-DEG-01 / ERR-01: `lexical_fallback` を指定しなければ（既定）、質問の Embedding に失敗した
/// all / rerank / emb / hybrid は、エラー（EMBEDDING_FAILED）になる。doc-link のように、このエラーで
/// 別の検索へ切り替える呼び出し側が、OpenAI の失敗を見落とさないため。
/// emb / hybrid は、`lexical_fallback` を指定しても、エラーになる。lex / grep は、Embedding を使わないので、影響を受けない。
#[tokio::test]
async fn embedding_failure_is_an_error_unless_lexical_fallback_is_requested() {
    let chunks = || vec![chunk("a.md", "needle", [1.0, 0.0, 0.0])];
    let is_embedding_failed = |error: &anyhow::Error| {
        error
            .chain()
            .any(|cause| cause.is::<network::EmbeddingFailed>())
    };
    for mode in ["all", "rerank", "emb", "hybrid"] {
        let error = try_search_embedding_down(chunks(), "needle", mode, &[], false)
            .await
            .expect_err(&format!("{mode} は、既定ではエラーになる"));
        assert!(is_embedding_failed(&error), "{mode}: {error:#}");
    }
    for mode in ["emb", "hybrid"] {
        let error = try_search_embedding_down(chunks(), "needle", mode, &[], true)
            .await
            .expect_err(&format!(
                "{mode} は、フォールバックを指定してもエラーになる"
            ));
        assert!(is_embedding_failed(&error), "{mode}: {error:#}");
    }
    for mode in ["lex", "grep"] {
        let result = try_search_embedding_down(chunks(), "needle", mode, &[], false)
            .await
            .unwrap();
        assert_eq!(paths_of(&result), ["a.md"]);
        assert!(result.get("warnings").is_none(), "{result}");
    }
}

// ---- LLM Rerank（RR-03 / RR-04） ----

/// Embedding（常に [1,0,0]）と Chat（`ranking` を返す）を mock して、mode=rerank を実行する。
/// 戻り値は（検索結果, Rerank に送った要求の本文）。
async fn run_rerank(
    chunks: Vec<Chunk>,
    query: &str,
    top: usize,
    factor: usize,
    literals: &[&str],
    ranking: Value,
) -> (Value, Value) {
    let mut cfg =
        Config::parse(include_bytes!("../../doc-db.yaml.example"), Path::new("/")).unwrap();
    cfg.embedding.dim = 3;
    cfg.rerank.factor = factor;
    let captured: std::sync::Arc<std::sync::Mutex<Option<Value>>> = Default::default();
    let sink = captured.clone();
    let reply = json!({"choices":[{"message":{"content": ranking.to_string()}}]}).to_string();
    let mock = Router::new()
        .route(
            "/embeddings",
            post(|body: Bytes| async move {
                let body: Value = serde_json::from_slice(&body).unwrap();
                let count = body["input"].as_array().unwrap().len();
                let data: Vec<_> = (0..count)
                    .map(|index| json!({"index":index,"embedding":[1,0,0]}))
                    .collect();
                json!({"data":data}).to_string()
            }),
        )
        .route(
            "/chat/completions",
            post(move |body: Bytes| {
                let sink = sink.clone();
                let reply = reply.clone();
                async move {
                    *sink.lock().unwrap() = Some(serde_json::from_slice(&body).unwrap());
                    reply
                }
            }),
        );
    let (url, task) = bind(mock).await;
    let api = Inference::mock(&cfg, url).unwrap();
    let request = search::Query {
        text: query.to_owned(),
        mode: Mode::Rerank,
        top,
        literals: literals.iter().map(|item| (*item).to_owned()).collect(),
        lexical_fallback: false,
    };
    let result = search::run(chunks, request, &cfg.bm25, &api).await.unwrap();
    task.abort();
    let request = captured
        .lock()
        .unwrap()
        .clone()
        .expect("Rerank が呼ばれていない");
    (serde_json::to_value(&result).unwrap(), request)
}

/// 質問 "needle" に対して、p0〜p3 が merge 順（emb の高い順）に並ぶ 4 チャンク。
/// literals ["needle"] で、4 つとも候補プールに入る（p0 は 3 signal、残りは grep だけ）。
fn rerank_pool() -> Vec<Chunk> {
    vec![
        chunk("p0", "needle", [1.0, 0.0, 0.0]),
        chunk("p1", "needle", [1.0, 1.0, 0.0]),
        chunk("p2", "needle", [1.0, 2.0, 0.0]),
        chunk("p3", "needle", [1.0, 3.0, 0.0]),
    ]
}

/// RR-03: Rerank に渡す候補は、merge 順の先頭 `top_n × rerank.factor` 件まで。
/// それ以降の候補は、merge 順のまま、Rerank された候補の後ろに続く（候補プールは減らない）。
#[tokio::test]
async fn rerank_sends_top_n_times_factor_candidates_and_keeps_the_rest_after_them() {
    let ranking = json!({"ranking":[{"id":"0","score":0.2},{"id":"1","score":0.9}]});
    let (result, request) = run_rerank(rerank_pool(), "needle", 1, 2, &["needle"], ranking).await;
    let sent: Value =
        serde_json::from_str(request["messages"][1]["content"].as_str().unwrap()).unwrap();
    assert_eq!(sent["candidates"].as_array().unwrap().len(), 2, "{request}");
    assert_eq!(paths_of(&result), ["p1", "p0", "p2", "p3"], "{result}");
    assert_eq!(result["stage_stats"]["rerank_candidates"], 2);
    assert_eq!(hit(&result, "p1")["score"], 0.9);
}

/// RR-03: Rerank に渡す本文は、**文字数**で切り詰める（日本語は ASCII の空白が無いので、語数では切れない。
/// バイト数で切ると、日本語は 3 分の 1 の文字数になる）。上限の値そのものは固定せず、次を確かめる。
/// - 長い日本語の本文は、切り詰められる（全文が渡らない）。
/// - 日本語と ASCII で、渡る**文字数**が同じ（バイト数や語数で切っていない）。
/// - 渡る本文は、元の本文の先頭部分である。
/// - 上限より短い本文は、そのまま渡る。
/// 検出できる破り方: 切り詰めない／ASCII の空白で語数を数えて切る（日本語は切れない）／バイト数で切る（日本語が短くなる）。
#[tokio::test]
async fn rerank_truncates_preview_by_characters_for_japanese() {
    async fn preview_of(body: &str) -> String {
        let chunks = vec![chunk("j", body, [1.0, 0.0, 0.0])];
        let ranking = json!({"ranking":[{"id":"0","score":0.5}]});
        let (_, request) = run_rerank(chunks, "needle", 10, 3, &[], ranking).await;
        let sent: Value =
            serde_json::from_str(request["messages"][1]["content"].as_str().unwrap()).unwrap();
        sent["candidates"][0]["preview"]
            .as_str()
            .unwrap()
            .to_owned()
    }
    let japanese = "あ".repeat(3000);
    let ascii = "a".repeat(3000);
    let japanese_preview = preview_of(&japanese).await;
    let ascii_preview = preview_of(&ascii).await;

    let sent_chars = japanese_preview.chars().count();
    assert!(
        0 < sent_chars && sent_chars < 3000,
        "長い本文は切り詰められる: {sent_chars} 文字"
    );
    assert_eq!(
        sent_chars,
        ascii_preview.chars().count(),
        "文字数で切る（日本語と ASCII で、渡る文字数が同じ）"
    );
    assert_eq!(
        japanese_preview.len(),
        sent_chars * 3,
        "日本語は 1 文字 3 バイト（文字の途中で切っていない）"
    );
    assert!(
        japanese.starts_with(&japanese_preview),
        "元の本文の先頭部分"
    );

    // 上限より短い本文は、そのまま渡る。
    let short = "あいうえお".repeat(2);
    assert_eq!(preview_of(&short).await, short);
}

/// `warnings` から、`rerank dropped_ids=[…]` の記録を探して、記録された識別子を返す（設計 §6.6 の書式）。
/// 記録が無ければ `None`。文の全文は固定しない。
fn dropped_ids_in(result: &Value) -> Option<Vec<String>> {
    result["warnings"].as_array()?.iter().find_map(|warning| {
        let rest = warning.as_str()?.split("dropped_ids=[").nth(1)?;
        let list = rest.split(']').next()?;
        Some(list.split(',').map(str::to_owned).collect())
    })
}

/// その警告に、件数（数字）が含まれること（「件数と内容」の件数）。
fn warning_mentions_count(result: &Value, count: usize) -> bool {
    let wanted = count.to_string();
    result["warnings"].as_array().is_some_and(|warnings| {
        warnings.iter().any(|warning| {
            let text = warning.as_str().unwrap_or("");
            text.contains("dropped_ids")
                && text
                    .split(|character: char| !character.is_ascii_digit())
                    .any(|token| token == wanted)
        })
    })
}

/// RR-04（点を返さなかった候補）: LLM が点を返さなかった候補は、黙って捨てず、件数と内容を warnings に記録し、
/// 合算した順序を保ったまま、点を得た候補の後ろに置く。
/// （merge 順は p0・p1・p2・p3。p2・p3 だけが点を得ると、p2・p3 が先、p0・p1 が merge 順のまま後ろ。）
/// 検出できる破り方: 警告を出さない／点のない候補を先頭に置く／点のない候補の順序を崩す。
#[tokio::test]
async fn rerank_candidates_without_a_score_are_reported_and_placed_after_the_scored_ones() {
    let ranking = json!({"ranking":[{"id":"2","score":0.9},{"id":"3","score":0.1}]});
    let (result, _) = run_rerank(rerank_pool(), "needle", 2, 2, &["needle"], ranking).await;
    assert_eq!(paths_of(&result), ["p2", "p3", "p0", "p1"], "{result}");
    let mut dropped = dropped_ids_in(&result).expect("点を得られなかった候補が、警告に記録される");
    dropped.sort();
    assert_eq!(dropped, ["0", "1"], "{result}");
    assert!(warning_mentions_count(&result, 2), "{result}");
}

/// RR-04（範囲外の識別子）: LLM が、候補にない識別子を返したら、黙って捨てず、warnings に記録する。
/// 有効な点を持つ候補の順位づけは、そのまま行う。
/// 検出できる破り方: 範囲外の識別子を、黙って無視する／範囲外の識別子で、順位づけが壊れる。
#[tokio::test]
async fn rerank_out_of_range_id_is_reported_in_warnings() {
    let ranking = json!({"ranking":[
        {"id":"0","score":0.1},
        {"id":"1","score":0.2},
        {"id":"2","score":0.3},
        {"id":"3","score":0.4},
        {"id":"99","score":0.5}
    ]});
    let (result, _) = run_rerank(rerank_pool(), "needle", 2, 2, &["needle"], ranking).await;
    assert_eq!(paths_of(&result), ["p3", "p2", "p1", "p0"], "{result}");
    assert_eq!(
        dropped_ids_in(&result).expect("範囲外の識別子が記録される"),
        ["99"],
        "{result}"
    );
    // 件数は、記録した識別子の数（1）と一致する。点を得られなかった候補は 0 件（範囲外の識別子は候補ではない）。
    let warning = result["warnings"][0].as_str().unwrap();
    assert!(
        warning.contains("(1 dropped; 0 of 4 candidates had no valid score)"),
        "{warning}"
    );
}

/// RR-04（不正な点）: 範囲（0〜1）外の点は、不正として、warnings に記録し、その候補を「点を得られなかった」ものとして、
/// 点を得た候補の後ろに置く。
/// 検出できる破り方: 範囲外の点（7）を、そのまま受け入れる（その候補が先頭になる）／警告を出さない。
#[tokio::test]
async fn rerank_invalid_score_is_reported_and_the_candidate_is_treated_as_unscored() {
    let ranking = json!({"ranking":[
        {"id":"0","score":0.5},
        {"id":"1","score":7},
        {"id":"2","score":0.4},
        {"id":"3","score":0.3}
    ]});
    let (result, _) = run_rerank(rerank_pool(), "needle", 2, 2, &["needle"], ranking).await;
    assert_eq!(paths_of(&result), ["p0", "p2", "p3", "p1"], "{result}");
    assert_eq!(
        dropped_ids_in(&result).expect("不正な点が記録される"),
        ["1"],
        "{result}"
    );
    assert!(warning_mentions_count(&result, 1), "{result}");
}

/// RR-04（点 0）: Rerank が成功した候補の `score` は Rerank の点（0 を含む）。点が 0 の候補は、有効な点として扱い
/// （`max(emb, lex, grep)` にしない。「点を得られなかった」ものとして警告しない）、順位は最後になる。
/// すべての点が有効なら、dropped の警告は出ない。
/// 検出できる破り方: 点 0 を「点なし」として扱う（score が `max(...)` になる・警告が出る）。
#[tokio::test]
async fn rerank_score_zero_is_a_valid_score() {
    let ranking = json!({"ranking":[
        {"id":"0","score":0.0},
        {"id":"1","score":0.5},
        {"id":"2","score":0.6},
        {"id":"3","score":0.7}
    ]});
    let (result, _) = run_rerank(rerank_pool(), "needle", 2, 2, &["needle"], ranking).await;
    assert_eq!(paths_of(&result), ["p3", "p2", "p1", "p0"], "{result}");
    assert_eq!(hit(&result, "p0")["score"], 0.0, "{result}");
    assert_eq!(hit(&result, "p0")["score_breakdown"]["rerank"], 0.0);
    assert!(
        dropped_ids_in(&result).is_none(),
        "すべての点が有効なので、dropped の警告は出ない: {result}"
    );
}

/// SPC-01: 引用符（`「」` `『』` `""` `“”` バッククォート）で囲まれた語句は、質問を書いた側が
/// 「そのものを探す」と指定した語句として、literals を指定しなくても GREP される。
/// ひらがなを含む語句も探せる。囲まなければ、GREP されない。
#[tokio::test]
async fn quoted_phrase_in_question_is_grepped_without_literals() {
    let chunks = || {
        vec![
            fake_chunk("a.md", "書き写しの誤りを防ぐ仕組み"),
            fake_chunk("b.md", "別の内容"),
        ]
    };
    for quoted in [
        "「書き写しの誤り」",
        "『書き写しの誤り』",
        "\"書き写しの誤り\"",
        "“書き写しの誤り”",
        "`書き写しの誤り`",
    ] {
        let query = format!("{quoted}を防ぐ");
        let result = run_search_fake(chunks(), &query, "all", 10, &[]).await;
        assert!(
            has_signal(hit(&result, "a.md"), "grep"),
            "{query}: {result}"
        );
        // 語句を持たないチャンクは、grep されない（emb で候補に入るかは、類似度しだい）。
        for result_hit in result["results"].as_array().unwrap() {
            if result_hit["path"] != "a.md" {
                assert!(!has_signal(result_hit, "grep"), "{query}: {result_hit}");
            }
        }
    }

    // 囲まなければ、この語句は、そのものを探す指定にならない（GREP されない。emb で拾われる）。
    let plain = run_search_fake(chunks(), "書き写しの誤りを防ぐ", "all", 10, &[]).await;
    for result_hit in plain["results"].as_array().unwrap() {
        assert!(
            !has_signal(result_hit, "grep"),
            "囲まなければ GREP されない: {plain}"
        );
    }
    assert!(has_signal(hit(&plain, "a.md"), "emb"), "{plain}");
}

/// SPC-01: 質問の中の、英字と数字が混在する語（SHA256 など）は、literals を指定しなくても GREP される。
/// 数字だけの語（2026）は、一般語として、GREP されない。
#[tokio::test]
async fn letter_digit_word_in_question_is_grepped_without_literals() {
    let chunks = || {
        vec![
            chunk(
                "a.md",
                "ハッシュには SHA256 を使う。2026 年版。",
                [0.0, 1.0, 0.0],
            ),
            chunk("b.md", "別の内容", [0.0, 1.0, 0.0]),
        ]
    };
    let result = run_search(chunks(), "SHA256 の使い方", "all", 10, &[]).await;
    let origins = hit(&result, "a.md")["origin_signals"]
        .as_array()
        .unwrap()
        .clone();
    assert!(origins.contains(&json!("grep")), "{result}");
    assert!(!paths_of(&result).contains(&"b.md".to_owned()), "{result}");

    let digits_only = run_search(chunks(), "2026 のこと", "all", 10, &[]).await;
    for result_hit in digits_only["results"].as_array().unwrap() {
        let origins = result_hit["origin_signals"].as_array().unwrap();
        assert!(
            !origins.contains(&json!("grep")),
            "数字だけの語は GREP しない: {digits_only}"
        );
    }
}
