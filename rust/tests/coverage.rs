//! 必須テストの補強（要件テストと設計テスト）。
//!
//! `spec.rs` で確かめていない、要件・設計の記述を固定する（`.temp/test_matrix.md` の「なし」「有（不十分）」の行）。
//! 各テストの doc コメントに、検証する要件 ID（または設計の節）を書く。
//! 実装と要件・設計が食い違っている箇所（query のロック、最終処分のログ、同期ジョブ上限、文字コード、
//! リダイレクト回数など）は、ここでは扱わない。

use super::spec::{Env, doc, start_stalled_sync, wait_job};
use super::*;
use sha2::{Digest, Sha256};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

/// 結果が JSON-RPC の invalid_params（-32602）で、メッセージに `contains` を含むこと。
fn assert_invalid(response: &Value, contains: &str) {
    assert_eq!(response["error"]["code"], -32602, "{response}");
    let message = response["error"]["message"].as_str().unwrap_or_default();
    assert!(message.contains(contains), "{contains} がない: {response}");
}

fn sha256_hex(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// RFC3339 の時刻（UTC の秒単位）の文字列を、Unix 秒に直す。
fn unix(timestamp: &str) -> i64 {
    OffsetDateTime::parse(timestamp, &Rfc3339)
        .unwrap_or_else(|error| panic!("RFC3339 ではない: {timestamp}: {error}"))
        .unix_timestamp()
}

async fn finished<T>(handle: JoinHandle<T>, what: &str) -> T {
    tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .unwrap_or_else(|_| panic!("{what} が終わらない"))
        .unwrap()
}

// ---- 入力の検証（FNC-001 / FNC-002 / FNC-003 / FNC-007） ----

/// FNC-001 / FNC-002 / FNC-003 / SYN-06: key・series・documents・paths・query が欠けるか空だと、
/// どのツールも invalid_params で拒否し、データを変えない。存在しない job_id も同様。
#[tokio::test]
async fn missing_or_empty_inputs_are_rejected_without_changing_data() {
    let mut env = Env::new().await;
    env.upsert("test", "main", json!([doc("a.md", "a body")]))
        .await;
    let before = (env.totals(), env.count("SELECT COUNT(*) FROM keys"));

    let docs = json!([doc("x.md", "x body")]);
    let cases = [
        (
            "upsert_documents",
            json!({"key":"","series":"main","documents":docs}),
            "key は必須",
        ),
        (
            "upsert_documents",
            json!({"key":"test","series":"","documents":docs}),
            "series は必須",
        ),
        (
            "upsert_documents",
            json!({"key":"test","series":"main","documents":[]}),
            "documents が空",
        ),
        (
            "upsert_documents",
            json!({"key":"test","documents":docs}),
            "series",
        ),
        (
            "sync_documents",
            json!({"key":"","series":"main","documents":docs}),
            "key は必須",
        ),
        (
            "sync_documents",
            json!({"key":"test","series":"","documents":docs}),
            "series は必須",
        ),
        (
            "delete_documents",
            json!({"key":"","series":"main","paths":["a.md"]}),
            "key は必須",
        ),
        (
            "delete_documents",
            json!({"key":"test","series":"","paths":["a.md"]}),
            "series は必須",
        ),
        (
            "delete_documents",
            json!({"key":"test","series":"main","paths":[]}),
            "file_ids（または paths）は必須",
        ),
        (
            "delete_series",
            json!({"key":"","series":"main"}),
            "key は必須",
        ),
        (
            "delete_series",
            json!({"key":"test","series":""}),
            "series は必須",
        ),
        (
            "schedule_delete_series",
            json!({"key":"","series":"main"}),
            "key は必須",
        ),
        (
            "schedule_delete_series",
            json!({"key":"test","series":""}),
            "series は必須",
        ),
        ("query", json!({"key":"","query":"a"}), "key は必須"),
        ("query", json!({"key":"test","query":""}), "query は必須"),
        (
            "query",
            json!({"key":"test","query":"a","mode":"nonsense"}),
            "検索モード",
        ),
        ("trash_index", json!({"key":""}), "key は必須"),
        ("restore_index", json!({"key":""}), "key は必須"),
        ("get_sync_status", json!({"job_id":"no-such-job"}), "job_id"),
    ];
    for (name, args, expected) in cases {
        let response = env.mcp.call(name, args.clone()).await;
        assert_invalid(&response, expected);
    }
    assert_eq!(
        (env.totals(), env.count("SELECT COUNT(*) FROM keys")),
        before,
        "拒否された入力はデータを変えない"
    );
    assert_eq!(env.count("SELECT COUNT(*) FROM pending_deletions"), 0);
    env.finish().await;
}

// ---- 差分管理（DIF-02）と正規化 ----

/// DIF-02: 同じ key・path で内容が同じなら、series・取得経路が違っても Embedding を呼ばず、series だけを足す。
/// path が違う、または key が違えば、内容が同じでも別の record として Embedding する（共有の単位は key + path）。
#[tokio::test]
async fn identical_content_is_embedded_once_per_key_and_path() {
    let mut env = Env::new().await;
    let first = env
        .upsert("test", "main", json!([doc("a.md", "same body")]))
        .await;
    assert_eq!(first["processed"], 1, "{first}");
    assert_eq!(env.embed_calls.load(Ordering::SeqCst), 1);

    for series in ["main", "feat", "v1.0"] {
        let result = env
            .upsert("test", series, json!([doc("a.md", "same body")]))
            .await;
        assert_eq!(result["skipped"], 1, "{series}: {result}");
        assert_eq!(result["processed"], 0, "{series}: {result}");
    }
    assert_eq!(
        env.embed_calls.load(Ordering::SeqCst),
        1,
        "同一内容の再 upsert で Embedding を呼ばない"
    );
    assert_eq!(env.series_of("same body"), ["feat", "main", "v1.0"]);
    assert_eq!(
        env.totals(),
        (1, 1, 1),
        "record・chunk・embedding は共有される"
    );

    let other_path = env
        .upsert("test", "main", json!([doc("b.md", "same body")]))
        .await;
    assert_eq!(
        other_path["processed"], 1,
        "path が違えば別 record: {other_path}"
    );
    let other_key = env
        .upsert("other", "main", json!([doc("a.md", "same body")]))
        .await;
    assert_eq!(
        other_key["processed"], 1,
        "key が違えば別 record: {other_key}"
    );
    assert_eq!(env.embed_calls.load(Ordering::SeqCst), 3);
    assert_eq!(env.totals(), (3, 3, 3));
    env.finish().await;
}

/// FNC-001 / DIF-01 / DIF-02 / DOC-03: 内容のハッシュは、BOM を除き、CRLF・CR を LF にそろえた本文から、
/// サーバーが SHA-256 で算出する。改行コードや BOM だけが違う本文は同一内容として扱われ、再 Embedding されない
/// （壊れると Embedding の課金が増える）。クライアントが渡す `hash` は、ハッシュの算出にも dedup にも使われない。
#[tokio::test]
async fn hash_is_computed_by_the_server_after_normalization_and_client_hash_is_not_trusted() {
    let mut env = Env::new().await;
    let lf = "# T\nline1\nline2";
    assert_eq!(
        env.upsert("test", "main", json!([{"path":"a.md","content":lf}]))
            .await["processed"],
        1
    );
    let calls = env.embed_calls.load(Ordering::SeqCst);
    let stored: String = Connection::open(&env.db)
        .unwrap()
        .query_row("SELECT content_hash FROM records", [], |row| row.get(0))
        .unwrap();
    assert_eq!(stored, sha256_hex(lf), "正規化後の本文の SHA-256");

    let variants = [
        ("CRLF", "# T\r\nline1\r\nline2".to_owned()),
        ("CR", "# T\rline1\rline2".to_owned()),
        ("BOM", format!("\u{feff}{lf}")),
        ("BOM+CRLF", "\u{feff}# T\r\nline1\r\nline2".to_owned()),
    ];
    for (name, content) in variants {
        let result = env
            .upsert("test", "main", json!([{"path":"a.md","content":content}]))
            .await;
        assert_eq!(result["skipped"], 1, "{name}: {result}");
    }
    assert_eq!(env.embed_calls.load(Ordering::SeqCst), calls);
    assert_eq!(env.count("SELECT COUNT(*) FROM records"), 1);
    assert_eq!(
        env.count("SELECT COUNT(*) FROM chunks WHERE instr(text, char(13)) > 0 OR instr(text, char(65279)) > 0"),
        0,
        "保存される本文に CR と BOM は残らない"
    );

    // 嘘の hash を添えても、dedup は本文で決まる（一致する本文は skip、違う本文は登録）。
    let skipped = env
        .upsert(
            "test",
            "main",
            json!([{"path":"a.md","content":lf,"hash":"0000"}]),
        )
        .await;
    assert_eq!(skipped["skipped"], 1, "{skipped}");
    let changed_body = "# T\nchanged";
    let processed = env
        .upsert(
            "test",
            "main",
            json!([{"path":"a.md","content":changed_body,"hash":sha256_hex(lf)}]),
        )
        .await;
    assert_eq!(processed["processed"], 1, "{processed}");
    let hashes: Vec<String> = {
        let db = Connection::open(&env.db).unwrap();
        let mut stmt = db
            .prepare("SELECT content_hash FROM records ORDER BY id")
            .unwrap();
        stmt.query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert_eq!(
        hashes,
        [sha256_hex(changed_body)],
        "旧 record は参照が無くなって消え、新 record のハッシュは本文から算出される"
    );
    env.finish().await;
}

/// FNC-001 / SRC-01 (local_path の本文は保存されない): local_path で登録しても、DB のファイル（WAL を含む）に、
/// 本文は書かれない。実ファイルの場所は書かれる（検索のとき、実ファイルを読むため）。
/// 本文は同じ内容の content と同じハッシュになる。
#[tokio::test]
async fn local_path_is_read_but_its_body_is_never_stored() {
    let mut env = Env::new().await;
    let directory = Workspace::new();
    let file = fs::canonicalize(&directory.0)
        .unwrap()
        .join("secret-location.md");
    let content = "# T\nbody from disk";
    fs::write(&file, content).unwrap();
    let absolute = file.to_string_lossy().into_owned();

    let result = env
        .upsert(
            "test",
            "main",
            json!([{"path":"doc.md","local_path":absolute}]),
        )
        .await;
    assert_eq!(result["processed"], 1, "{result}");
    assert_eq!(env.grep(Some("main"), "body from disk").await, ["doc.md"]);
    let stored: String = Connection::open(&env.db)
        .unwrap()
        .query_row("SELECT content_hash FROM records", [], |row| row.get(0))
        .unwrap();
    assert_eq!(stored, sha256_hex(content));

    let body = "body from disk".as_bytes();
    let mut location_found = false;
    for name in [
        env.db.to_string_lossy().into_owned(),
        format!("{}-wal", env.db.display()),
    ] {
        if let Ok(bytes) = fs::read(&name) {
            assert!(
                !bytes.windows(body.len()).any(|window| window == body),
                "{name} に本文が保存されている"
            );
            location_found |= bytes
                .windows(absolute.len())
                .any(|window| window == absolute.as_bytes());
        }
    }
    assert!(location_found, "実ファイルの場所が保存されていない");
    let again = env
        .upsert("test", "feat", json!([{"path":"doc.md","content":content}]))
        .await;
    assert_eq!(
        again["skipped"], 1,
        "local_path と content は同じ内容: {again}"
    );
    env.finish().await;
}

// ---- Embedding の一部失敗（DES §10.2） ----

/// DES §10.2 / UPS-OUT-02: 100 件ずつの Embedding のうち、後ろのバッチだけが失敗しても、文書は保存される。
/// 成功したバッチのチャンクには Embedding が付き、失敗したチャンクは番号つきで報告される。
/// 次の upsert は、欠けたチャンクだけを 1 回の呼び出しで補う（skip しない）。
#[tokio::test]
async fn partial_embedding_failure_is_reported_per_chunk_and_the_next_upsert_fills_only_the_gap() {
    let mut env = Env::new().await;
    let mut body = String::from("# Big\n");
    for index in 0..150 {
        body.push_str(&format!("## S{index}\nsection number {index} text\n"));
        if index == 120 {
            body.push_str("FAILMARK\n");
        }
    }
    let document = json!([{"path":"big.md","content":body}]);
    *env.fail_on.lock().unwrap() = Some("FAILMARK".to_owned());

    let result = env.upsert("test", "main", document.clone()).await;
    assert_eq!(result["processed"], 1, "{result}");
    assert_eq!(result["failed"], 0, "文書は失敗にしない: {result}");
    let total = env.count("SELECT COUNT(*) FROM chunks");
    assert!(total > 100, "100 件を超えるチャンクが必要: {total}");
    assert_eq!(
        env.count("SELECT COUNT(*) FROM embeddings"),
        100,
        "最初のバッチ（100 件）だけに Embedding が付く"
    );
    let error = &result["errors"][0];
    assert_eq!(error["path"], "big.md", "{result}");
    assert_eq!(error["code"], "EMBEDDING_FAILED", "{result}");
    let skipped: Vec<i64> = error["skipped_chunks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|index| index.as_i64().unwrap())
        .collect();
    assert_eq!(skipped, (100..total).collect::<Vec<_>>(), "{result}");
    assert_eq!(
        env.grep(Some("main"), "section number 149 text").await,
        ["big.md"],
        "失敗したチャンクの本文も保存され、grep で探せる"
    );

    // 復旧後: skip せず、欠けたチャンクだけを 1 回の呼び出しで補う。
    *env.fail_on.lock().unwrap() = None;
    let calls = env.embed_calls.load(Ordering::SeqCst);
    let filled = env.upsert("test", "main", document.clone()).await;
    assert_eq!(filled["processed"], 1, "{filled}");
    assert_eq!(filled["skipped"], 0, "{filled}");
    assert!(filled["errors"].is_null(), "{filled}");
    assert_eq!(env.embed_calls.load(Ordering::SeqCst), calls + 1);
    assert_eq!(env.count("SELECT COUNT(*) FROM embeddings"), total);

    // 補充済みの文書は、これまでどおり skip する。
    let again = env.upsert("test", "main", document).await;
    assert_eq!(again["skipped"], 1, "{again}");
    assert_eq!(env.embed_calls.load(Ordering::SeqCst), calls + 1);
    env.finish().await;
}

// ---- 削除（DEL-01 / DEL-02） ----

/// DEL-01 / DEL-02 / MNG-01: delete_documents の戻り値は、実際に存在した path の件数と、
/// 存在しない path ごとの警告。複数チャンクの文書は、全チャンクと Embedding・series の紐付けが物理削除され、
/// KEY の文書数も更新される。存在しない path だけの指定は何も変えない。
#[tokio::test]
async fn delete_documents_reports_counts_and_removes_every_chunk_embedding_and_link() {
    let mut env = Env::new().await;
    let multi = "## S1\none\n## S2\ntwo\n## S3\nthree";
    env.upsert(
        "test",
        "main",
        json!([doc("a.md", multi), doc("b.md", "b body")]),
    )
    .await;
    let chunks_of_b = env.count(
        "SELECT COUNT(*) FROM chunks c JOIN records r ON r.id=c.record_id WHERE r.file_id='b.md'",
    );
    assert!(env.count("SELECT COUNT(*) FROM chunks") > chunks_of_b + 1);

    let result = env
        .mcp
        .tool(
            "delete_documents",
            json!({"key":"test","series":"main","paths":["a.md","ghost-1.md","ghost-2.md"]}),
        )
        .await;
    assert_eq!(result["deleted"], 1, "{result}");
    let warnings = result["warnings"].as_array().unwrap();
    assert_eq!(warnings.len(), 2, "存在しない path ごとに警告: {result}");
    for ghost in ["ghost-1.md", "ghost-2.md"] {
        assert!(
            warnings.iter().any(|w| w.as_str().unwrap().contains(ghost)),
            "{ghost} の警告がない: {result}"
        );
    }
    assert_eq!(
        env.count("SELECT COUNT(*) FROM records WHERE file_id='a.md'"),
        0
    );
    assert_eq!(env.count("SELECT COUNT(*) FROM chunks"), chunks_of_b);
    assert_eq!(
        env.count("SELECT COUNT(*) FROM embeddings"),
        chunks_of_b,
        "a.md の Embedding も消える"
    );
    assert_eq!(
        env.count("SELECT COUNT(*) FROM series_keys"),
        1,
        "a.md の series の紐付けも消える"
    );
    let indexes = env.mcp.tool("list_indexes", json!({})).await;
    assert_eq!(indexes["indexes"][0]["doc_count"], 1, "{indexes}");

    let before = env.totals();
    let nothing = env
        .mcp
        .tool(
            "delete_documents",
            json!({"key":"test","series":"main","paths":["ghost-3.md"]}),
        )
        .await;
    assert_eq!(nothing["deleted"], 0, "{nothing}");
    assert_eq!(
        nothing["warnings"].as_array().unwrap().len(),
        1,
        "{nothing}"
    );
    assert_eq!(env.totals(), before);
    env.finish().await;
}

// ---- インデックス一覧（MNG-01） ----

/// MNG-01: list_indexes は KEY ごとに、KEY・series 一覧・文書数・チャンク数・最終更新日時・最終アクセス日時を返す。
/// KEY は昇順。series が 1 つも無い KEY は series が null、文書数とチャンク数は 0。
/// 最終更新日時は書き込みで、最終アクセス日時は query で更新される。ゴミ箱の KEY は含まれない。
#[tokio::test]
async fn list_indexes_reports_counts_series_and_timestamps() {
    let mut env = Env::new().await;
    env.upsert(
        "k",
        "main",
        json!([doc("a.md", "a body"), doc("b.md", "## S1\nx\n## S2\ny")]),
    )
    .await;
    env.upsert("k", "feat", json!([doc("c.md", "c body")]))
        .await;
    env.upsert("j", "main", json!([doc("d.md", "d body")]))
        .await;
    env.upsert("trashed", "main", json!([doc("e.md", "e body")]))
        .await;
    env.mcp.tool("trash_index", json!({"key":"trashed"})).await;
    env.mcp
        .tool(
            "delete_documents",
            json!({"key":"j","series":"main","paths":["d.md"]}),
        )
        .await;

    let listed = env.mcp.tool("list_indexes", json!({})).await;
    let indexes = listed["indexes"].as_array().unwrap();
    let keys: Vec<_> = indexes.iter().map(|index| index["key"].clone()).collect();
    assert_eq!(
        keys,
        [json!("j"), json!("k")],
        "昇順で、ゴミ箱の KEY は含まれない: {listed}"
    );

    let j = &indexes[0];
    assert_eq!(j["doc_count"], 0, "{listed}");
    assert_eq!(j["chunk_count"], 0, "{listed}");
    assert!(j["series"].is_null(), "series が無い KEY は null: {listed}");

    let k = &indexes[1];
    assert_eq!(k["series"], json!(["feat", "main"]), "{listed}");
    assert_eq!(k["doc_count"], 3, "{listed}");
    let chunks_of_k = env
        .count("SELECT COUNT(*) FROM chunks c JOIN records r ON r.id=c.record_id WHERE r.key='k'");
    assert!(chunks_of_k > 3, "b.md は複数チャンク: {chunks_of_k}");
    assert_eq!(k["chunk_count"], chunks_of_k, "{listed}");

    // 最終更新日時は書き込みで、最終アクセス日時は query で更新される（別々に）。
    let old = "2000-01-01T00:00:00Z";
    env.exec(&format!(
        "UPDATE keys SET last_updated_at='{old}', last_accessed_at='{old}' WHERE key='k'"
    ));
    let listed = env.mcp.tool("list_indexes", json!({})).await;
    assert_eq!(listed["indexes"][1]["last_updated_at"], old);
    assert_eq!(listed["indexes"][1]["last_accessed_at"], old);

    env.mcp
        .tool(
            "query",
            json!({"key":"k","series":"main","query":"a body","mode":"grep"}),
        )
        .await;
    let listed = env.mcp.tool("list_indexes", json!({})).await;
    let (updated, accessed) = (
        listed["indexes"][1]["last_updated_at"].as_str().unwrap(),
        listed["indexes"][1]["last_accessed_at"].as_str().unwrap(),
    );
    assert_eq!(updated, old, "query は最終更新日時を変えない");
    assert!(
        unix(accessed) > unix(old) + 86_400,
        "query は最終アクセス日時を更新する: {accessed}"
    );

    env.upsert("k", "main", json!([doc("f.md", "f body")]))
        .await;
    let listed = env.mcp.tool("list_indexes", json!({})).await;
    let (updated, accessed) = (
        listed["indexes"][1]["last_updated_at"].as_str().unwrap(),
        listed["indexes"][1]["last_accessed_at"].as_str().unwrap(),
    );
    assert!(
        unix(updated) > unix(old) + 86_400,
        "書き込みは最終更新日時を更新する: {updated}"
    );
    assert!(unix(accessed) > unix(old) + 86_400);
    assert_eq!(listed["indexes"][1]["doc_count"], 4);
    env.finish().await;
}

// ---- ゴミ箱（TRS-01〜06） ----

/// TRS-01 / TRS-04 / TRS-05 / TRS-06: trash_index と restore_index のエラー経路、list_trashed_indexes の内容と順序、
/// 保持期間を過ぎても回収前なら復活できること。回収後の KEY は復活できない。
#[tokio::test]
async fn trash_and_restore_error_paths_and_listing() {
    let mut env = Env::new().await;
    for key in ["k1", "k2", "k3"] {
        env.upsert(key, "main", json!([doc("a.md", &format!("{key} body"))]))
            .await;
    }

    // 存在しない KEY・すでにゴミ箱にある KEY・ゴミ箱に無い KEY。
    let response = env.mcp.call("trash_index", json!({"key":"nokey"})).await;
    assert_invalid(&response, "存在しない");
    let response = env.mcp.call("restore_index", json!({"key":"nokey"})).await;
    assert_invalid(&response, "ゴミ箱にありません");
    let response = env.mcp.call("restore_index", json!({"key":"k1"})).await;
    assert_invalid(&response, "ゴミ箱にありません");
    for key in ["k1", "k2", "k3"] {
        let trashed = env.mcp.tool("trash_index", json!({"key":key})).await;
        assert_eq!(trashed["trashed"], true, "{trashed}");
        assert!(unix(trashed["trashed_at"].as_str().unwrap()) > 0);
    }
    let response = env.mcp.call("trash_index", json!({"key":"k1"})).await;
    assert_invalid(&response, "すでにゴミ箱");

    // 投入日時を 1 日前・投入直後・4 日前（保持期間 3 日を過ぎている）にする。
    env.exec(
        "UPDATE keys SET trashed_at=strftime('%Y-%m-%dT%H:%M:%SZ','now','-1 day') WHERE key='k1'",
    );
    env.exec(
        "UPDATE keys SET trashed_at=strftime('%Y-%m-%dT%H:%M:%SZ','now','-4 day') WHERE key='k3'",
    );
    let listed = env.mcp.tool("list_trashed_indexes", json!({})).await;
    let entries = listed["indexes"].as_array().unwrap();
    let keys: Vec<_> = entries.iter().map(|entry| entry["key"].clone()).collect();
    assert_eq!(
        keys,
        [json!("k3"), json!("k1"), json!("k2")],
        "投入日時の昇順: {listed}"
    );
    let remaining = |index: usize| entries[index]["remaining_seconds"].as_i64().unwrap();
    assert_eq!(
        remaining(0),
        0,
        "保持期間を過ぎた KEY は 0（負にならない）: {listed}"
    );
    assert!(
        (2 * 86_400 - 60..=2 * 86_400).contains(&remaining(1)),
        "投入から 1 日後は残り約 2 日: {listed}"
    );
    assert!(
        (3 * 86_400 - 60..=3 * 86_400).contains(&remaining(2)),
        "投入直後は残り約 3 日: {listed}"
    );
    for entry in entries {
        assert!(unix(entry["trashed_at"].as_str().unwrap()) > 0);
    }

    // 保持期間を過ぎていても、回収前なら復活できる。回収されると、復活できない。
    env.server.sweep(true).await;
    assert_eq!(
        env.count("SELECT COUNT(*) FROM keys WHERE key='k3'"),
        0,
        "k3 だけ回収"
    );
    assert_eq!(env.records_with("k1 body"), 1);
    assert_eq!(env.records_with("k2 body"), 1);
    let response = env.mcp.call("restore_index", json!({"key":"k3"})).await;
    assert_invalid(&response, "ゴミ箱にありません");
    assert_eq!(
        env.mcp.tool("restore_index", json!({"key":"k1"})).await["restored"],
        true
    );
    let listed = env.mcp.tool("list_trashed_indexes", json!({})).await;
    assert_eq!(listed["indexes"].as_array().unwrap().len(), 1, "{listed}");
    assert_eq!(listed["indexes"][0]["key"], "k2");

    // 復活した KEY は、もう一度ゴミ箱へ入れられ、投入日時は入れ直した時点になる。
    let again = env.mcp.tool("trash_index", json!({"key":"k1"})).await;
    assert_eq!(again["trashed"], true, "{again}");
    env.finish().await;
}

/// TRS-03 / SYN-08 / DES §4.6: 書き込み系ツールが KEY のロックを待っているあいだに、その KEY がゴミ箱へ入れられても、
/// 待っていた操作はロックを得た後の再確認で、KEY_TRASHED として拒否され、データを変えない（TOCTOU 対策）。
/// 同期ジョブも、ロックを得た後の確認で KEY_TRASHED により失敗する。
#[tokio::test]
async fn writes_waiting_on_the_lock_are_rejected_when_the_key_is_trashed_meanwhile() {
    let mut env = Env::new().await;
    env.upsert("test", "branch", json!([doc("a.md", "a body")]))
        .await;
    env.embed_calls.store(0, Ordering::SeqCst);
    let stalled = start_stalled_sync(&mut env).await;

    // KEY のロックは、止まった同期ジョブが持っている。先に trash_index が待ち、その後ろに書き込み系が並ぶ。
    let url = env.mcp_url.clone();
    let mut trasher = connect(url.clone()).await;
    let trash =
        tokio::spawn(async move { trasher.call("trash_index", json!({"key":"test"})).await });
    sleep(Duration::from_millis(300)).await;
    assert!(!trash.is_finished(), "trash_index はロックを待つはず");

    let requests = [
        (
            "upsert_documents",
            json!({"key":"test","series":"main","documents":[doc("w.md","rejected upsert text")]}),
        ),
        (
            "delete_documents",
            json!({"key":"test","series":"branch","paths":["a.md"]}),
        ),
        ("delete_series", json!({"key":"test","series":"branch"})),
        (
            "schedule_delete_series",
            json!({"key":"test","series":"branch"}),
        ),
    ];
    let mut waiting = Vec::new();
    for (name, args) in requests {
        let mut client = connect(url.clone()).await;
        waiting.push((
            name,
            tokio::spawn(async move { client.call(name, args).await }),
        ));
    }
    let queued_sync = env
        .mcp
        .tool(
            "sync_documents",
            json!({"key":"test","series":"main","documents":[doc("s.md","rejected sync text")]}),
        )
        .await;
    sleep(Duration::from_millis(300)).await;
    for (name, handle) in &waiting {
        assert!(!handle.is_finished(), "{name} はロックを待つはず");
    }

    env.gate.add_permits(1);
    let trashed = finished(trash, "trash_index").await;
    assert_eq!(
        trashed["result"]["structuredContent"]["trashed"], true,
        "{trashed}"
    );
    for (name, handle) in waiting {
        let response = finished(handle, name).await;
        assert_eq!(
            response["error"]["data"]["code"], "KEY_TRASHED",
            "{name}: {response}"
        );
    }
    let first = wait_job(&mut env.mcp, &stalled).await;
    assert_eq!(
        first["status"], "done",
        "先に始まった同期は完了する: {first}"
    );
    let second = wait_job(&mut env.mcp, queued_sync["job_id"].as_str().unwrap()).await;
    assert_eq!(second["status"], "failed", "{second}");
    assert_eq!(second["code"], "KEY_TRASHED", "{second}");

    assert_eq!(
        env.records_with("rejected upsert text"),
        0,
        "拒否された upsert は何も保存しない"
    );
    assert_eq!(env.records_with("rejected sync text"), 0);
    assert_eq!(
        env.count("SELECT COUNT(*) FROM pending_deletions WHERE file_id=''"),
        0,
        "拒否された schedule_delete_series は予約しない"
    );
    assert_eq!(
        env.count("SELECT COUNT(*) FROM keys WHERE trashed_at IS NOT NULL"),
        1
    );
    env.finish().await;
}

// ---- 削除予約（SYN-03 / SYN-04 / GC-01〜04、DES §4.5 / §8.5） ----

/// SYN-04: 過去に削除予約された path が同期に再び含まれても、その path の処理が失敗したら、予約は解除されず、
/// series にも復活しない。同じ内容の処理が成功したとき、Embedding を再計算せずに復活し、予約が解除される。
#[tokio::test]
async fn reservation_is_kept_when_the_path_fails_and_released_when_it_succeeds() {
    let mut env = Env::new().await;
    let documents = json!([doc("a.md", "a body")]);
    env.mcp.sync(documents.clone()).await;
    let calls = env.embed_calls.load(Ordering::SeqCst);

    let status = env.mcp.sync(json!([])).await;
    assert_eq!(status["deleted_paths_marked"], 1, "{status}");
    assert_eq!(
        env.count("SELECT COUNT(*) FROM pending_deletions WHERE file_id='a.md'"),
        1
    );

    // path は desired-state に含まれるが、処理が失敗する（読めない local_path）。
    let status = env
        .mcp
        .sync(json!([{"path":"a.md","local_path":"/nonexistent/doc-db-coverage.md"}]))
        .await;
    assert_eq!(status["failed"], 1, "{status}");
    assert_eq!(
        env.count("SELECT COUNT(*) FROM pending_deletions WHERE file_id='a.md'"),
        1,
        "処理が失敗した path の予約は解除しない"
    );
    assert_eq!(env.records_with("a body"), 1, "record は残っている");
    assert!(
        env.series_of("a body").is_empty(),
        "まだ series に復活しない"
    );

    let status = env.mcp.sync(documents).await;
    assert_eq!(status["skipped"], 1, "{status}");
    assert_eq!(status["processed"], 0, "{status}");
    assert_eq!(
        env.embed_calls.load(Ordering::SeqCst),
        calls,
        "Embedding は再計算しない"
    );
    assert_eq!(env.count("SELECT COUNT(*) FROM pending_deletions"), 0);
    assert_eq!(env.series_of("a body"), ["branch"]);
    env.finish().await;
}

/// SYN-04: 予約された path が、内容を変えて再び同期されると、予約が解除される前に、
/// 物理削除待ちの旧 record が回収される（回収漏れが生じない）。新しい内容だけが series に紐づく。
#[tokio::test]
async fn changed_content_after_reservation_collects_the_old_record_before_releasing() {
    let mut env = Env::new().await;
    env.mcp.sync(json!([doc("a.md", "old body")])).await;
    env.mcp.sync(json!([])).await;
    assert_eq!(env.records_with("old body"), 1, "予約中は旧 record が残る");
    assert_eq!(env.count("SELECT COUNT(*) FROM pending_deletions"), 1);

    let status = env.mcp.sync(json!([doc("a.md", "new body")])).await;
    assert_eq!(status["processed"], 1, "{status}");
    assert_eq!(
        env.count("SELECT COUNT(*) FROM pending_deletions"),
        0,
        "予約が解除される"
    );
    assert_eq!(env.records_with("old body"), 0, "旧 record は回収される");
    assert_eq!(env.series_of("new body"), ["branch"]);
    assert_eq!(env.totals(), (1, 1, 1));
    env.finish().await;
}

/// DES §4.5 / §8.5: delete_series は、その series 全体の予約（path が空）だけを除く。path 単位の予約と、他の series の予約は残る。
/// KEY の最終処分（DeleteKey）は、その KEY の予約をすべて除き、他の KEY の予約には触れない。
/// 要件 ID: GC-02 / TRS-06。
#[tokio::test]
async fn delete_series_clears_only_its_series_reservation_while_key_disposal_clears_all() {
    let mut env = Env::new().await;
    env.upsert("test", "main", json!([doc("a.md", "a body")]))
        .await;
    env.upsert("test", "feat", json!([doc("b.md", "b body")]))
        .await;
    env.upsert("other", "main", json!([doc("c.md", "c body")]))
        .await;
    let now = "strftime('%Y-%m-%dT%H:%M:%SZ','now')";
    for (key, series, path) in [
        ("test", "main", "a.md"),
        ("test", "main", ""),
        ("test", "feat", ""),
        ("test", "feat", "b.md"),
        ("other", "main", ""),
    ] {
        env.exec(&format!(
            "INSERT INTO pending_deletions (key,series,file_id,marked_at) VALUES ('{key}','{series}','{path}',{now})"
        ));
    }
    assert_eq!(env.count("SELECT COUNT(*) FROM pending_deletions"), 5);

    let result = env
        .mcp
        .tool("delete_series", json!({"key":"test","series":"main"}))
        .await;
    assert_eq!(result["removed_records"], 1, "{result}");
    assert_eq!(
        env.count(
            "SELECT COUNT(*) FROM pending_deletions WHERE key='test' AND series='main' AND file_id=''"
        ),
        0,
        "その series 全体の予約は消える"
    );
    assert_eq!(
        env.count("SELECT COUNT(*) FROM pending_deletions WHERE key='test' AND series='main' AND file_id='a.md'"),
        1,
        "path 単位の予約は残る"
    );
    assert_eq!(
        env.count("SELECT COUNT(*) FROM pending_deletions WHERE series='feat'"),
        2,
        "他の series の予約は残る"
    );
    assert_eq!(env.count("SELECT COUNT(*) FROM pending_deletions"), 4);

    // KEY を最終処分する: その KEY の予約はすべて消え、他の KEY の予約は残る。
    env.mcp.tool("trash_index", json!({"key":"test"})).await;
    env.exec("UPDATE keys SET trashed_at='2000-01-01T00:00:00Z' WHERE key='test'");
    env.server.sweep(true).await;
    assert_eq!(env.count("SELECT COUNT(*) FROM keys WHERE key='test'"), 0);
    assert_eq!(
        env.count("SELECT COUNT(*) FROM pending_deletions WHERE key='test'"),
        0
    );
    assert_eq!(
        env.count("SELECT COUNT(*) FROM pending_deletions WHERE key='other'"),
        1,
        "他の KEY の予約は残る"
    );
    assert_eq!(env.records_with("c body"), 1);
    env.finish().await;
}

/// GC-02 / TRS-06: 保持期間の境界。保持期間ちょうど経過した予約は回収され、あと少し残る予約は回収されない。
#[tokio::test]
async fn reservation_is_collected_exactly_when_the_retention_period_has_passed() {
    let mut env = Env::with(|cfg| cfg.trash.retention_days = 1).await;
    env.mcp.sync(json!([doc("a.md", "a body")])).await;
    env.mcp.sync(json!([])).await;
    let marked_at = |offset: &str| {
        format!(
            "UPDATE pending_deletions SET marked_at=strftime('%Y-%m-%dT%H:%M:%SZ', CAST(strftime('%s','now') AS INTEGER) - 86400 {offset}, 'unixepoch')"
        )
    };

    // 保持期間が終わるまで 60 秒ある予約は、回収しない。
    env.exec(&marked_at("+ 60"));
    env.server.sweep(false).await;
    assert_eq!(env.records_with("a body"), 1);
    assert_eq!(env.count("SELECT COUNT(*) FROM pending_deletions"), 1);

    // ちょうど保持期間（1 日）が経過した予約は、回収する（境界は含む）。
    env.exec(&marked_at(""));
    env.server.sweep(false).await;
    assert_eq!(
        env.records_with("a body"),
        0,
        "ちょうど経過した予約は回収される"
    );
    assert_eq!(env.count("SELECT COUNT(*) FROM pending_deletions"), 0);
    env.finish().await;
}

/// GC-04 / TRS-06: 削除予約・最終処分の個別の失敗は、ログに記録して処理を継続する。
/// 失敗したものは残り、原因が取り除かれた次の回収で処理される。
#[tokio::test]
async fn one_failing_disposal_does_not_stop_the_others_and_is_retried_next_time() {
    let mut env = Env::new().await;

    // 削除予約: key "bad" の record の削除だけが失敗する。
    for key in ["bad", "good"] {
        env.upsert(key, "main", json!([doc("a.md", &format!("{key} body"))]))
            .await;
        env.exec(&format!(
            "DELETE FROM series_keys WHERE record_id IN (SELECT id FROM records WHERE key='{key}')"
        ));
        env.exec(&format!(
            "INSERT INTO pending_deletions (key,series,file_id,marked_at) VALUES ('{key}','main','a.md','2000-01-01T00:00:00Z')"
        ));
    }
    env.exec(
        "CREATE TRIGGER fail_bad BEFORE DELETE ON records WHEN old.key='bad' BEGIN SELECT RAISE(ABORT,'boom'); END",
    );
    env.server.sweep(false).await;
    assert_eq!(
        env.records_with("good body"),
        0,
        "失敗の後も、他の予約は処理される"
    );
    assert_eq!(env.records_with("bad body"), 1, "失敗した record は残る");
    assert_eq!(
        env.count("SELECT COUNT(*) FROM pending_deletions WHERE key='bad'"),
        1,
        "失敗した予約は残り、再試行される"
    );
    assert_eq!(
        env.count("SELECT COUNT(*) FROM pending_deletions WHERE key='good'"),
        0
    );
    env.exec("DROP TRIGGER fail_bad");
    env.server.sweep(false).await;
    assert_eq!(env.records_with("bad body"), 0, "次の回収で処理される");
    assert_eq!(env.count("SELECT COUNT(*) FROM pending_deletions"), 0);

    // ゴミ箱の最終処分: key "tbad" の削除だけが失敗する。
    for key in ["tbad", "tgood"] {
        env.upsert(key, "main", json!([doc("a.md", &format!("{key} body"))]))
            .await;
        env.mcp.tool("trash_index", json!({"key":key})).await;
    }
    env.exec("UPDATE keys SET trashed_at='2000-01-01T00:00:00Z' WHERE key IN ('tbad','tgood')");
    env.exec(
        "CREATE TRIGGER fail_tbad BEFORE DELETE ON keys WHEN old.key='tbad' BEGIN SELECT RAISE(ABORT,'boom'); END",
    );
    env.server.sweep(true).await;
    assert_eq!(
        env.count("SELECT COUNT(*) FROM keys WHERE key='tgood'"),
        0,
        "他の KEY は最終処分される"
    );
    assert_eq!(
        env.count("SELECT COUNT(*) FROM keys WHERE key='tbad'"),
        1,
        "失敗した KEY は残る"
    );
    assert_eq!(env.records_with("tbad body"), 1);
    env.exec("DROP TRIGGER fail_tbad");
    env.server.sweep(true).await;
    assert_eq!(
        env.count("SELECT COUNT(*) FROM keys WHERE key='tbad'"),
        0,
        "次の回収で最終処分される"
    );
    assert_eq!(env.records_with("tbad body"), 0);
    env.finish().await;
}
