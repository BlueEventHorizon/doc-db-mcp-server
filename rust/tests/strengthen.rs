//! 審査（的確さ）で「検出力が弱い」と指摘されたテストを、要件を破ると失敗する形で補うテスト。
//!
//! 各テストの doc コメントに、検証する要件 ID と、検出できる「要件の破り方」を書く。

use super::*;
use crate::network::select_api_key;

fn lookup(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
    move |name| {
        pairs
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| (*value).to_owned())
    }
}

/// PRE-01: API キーは `OPENAI_API_DOCDB_KEY` を優先し、未設定または空のときだけ `OPENAI_API_KEY` を使う。
/// 検出できる破り方: 優先順位を逆にする（両方が設定されたとき `OPENAI_API_KEY` を使う）／空を有効な値とみなす。
#[test]
fn api_key_prefers_the_docdb_variable_over_the_generic_one() {
    // 両方が設定されている: DOCDB の方
    assert_eq!(
        select_api_key(lookup(&[
            ("OPENAI_API_DOCDB_KEY", "docdb-key"),
            ("OPENAI_API_KEY", "generic-key"),
        ]))
        .unwrap(),
        "docdb-key"
    );
    // DOCDB だけ
    assert_eq!(
        select_api_key(lookup(&[("OPENAI_API_DOCDB_KEY", "docdb-key")])).unwrap(),
        "docdb-key"
    );
    // 汎用だけ（フォールバック）
    assert_eq!(
        select_api_key(lookup(&[("OPENAI_API_KEY", "generic-key")])).unwrap(),
        "generic-key"
    );
    // DOCDB が空: 汎用へ
    assert_eq!(
        select_api_key(lookup(&[
            ("OPENAI_API_DOCDB_KEY", ""),
            ("OPENAI_API_KEY", "generic-key"),
        ]))
        .unwrap(),
        "generic-key"
    );
    // どちらも無い・どちらも空: エラー（どの変数が必要かを示す）
    for empty in [
        &[][..],
        &[("OPENAI_API_DOCDB_KEY", ""), ("OPENAI_API_KEY", "")][..],
    ] {
        let error = select_api_key(lookup(empty)).expect_err("API キーが無いのに選べた");
        let message = format!("{error:#}");
        assert!(
            message.contains("OPENAI_API_DOCDB_KEY") && message.contains("OPENAI_API_KEY"),
            "{message}"
        );
    }
}

// ---- 保持期間の換算（TRS-06 / GC-02） ----

use super::spec::{Env, doc};
use time::{Duration as Span, OffsetDateTime, format_description::well_known::Rfc3339};

fn seconds_ago(seconds: i64) -> String {
    (OffsetDateTime::now_utc() - Span::seconds(seconds))
        .format(&Rfc3339)
        .unwrap()
}

/// TRS-06 / GC-02 / 設定 `trash.retention_days`: 保持期間は「日数 × 86,400 秒」で数える。
/// 保持期間の少し手前（60 秒前）にゴミ箱へ入れた KEY・削除予約は残り、少し後（60 秒後）のものは物理削除される。
/// 2000 年のような遠い日付だけでは、日→秒の換算の誤りは見えない。日数を変えて（1・3・7）確かめる。
/// 検出できる破り方: 換算を誤る（時間単位にする）／1 日ずれる（日数 ± 1）。
#[tokio::test]
async fn retention_period_is_counted_in_days_of_86400_seconds() {
    for days in [1_i64, 3, 7] {
        let mut env = Env::with(|cfg| cfg.trash.retention_days = days as u32).await;
        let period = days * 86_400;
        for key in ["trash-before", "trash-after", "resv-before", "resv-after"] {
            env.upsert(key, "main", json!([doc("a.md", &format!("{key} body"))]))
                .await;
        }
        // ゴミ箱の KEY: 保持期間の 60 秒手前／60 秒後に投入されたことにする。
        for key in ["trash-before", "trash-after"] {
            env.mcp.tool("trash_index", json!({"key":key})).await;
        }
        env.exec(&format!(
            "UPDATE keys SET trashed_at='{}' WHERE key='trash-before'",
            seconds_ago(period - 60)
        ));
        env.exec(&format!(
            "UPDATE keys SET trashed_at='{}' WHERE key='trash-after'",
            seconds_ago(period + 60)
        ));
        // 削除予約: 同じく、60 秒手前／60 秒後に予約されたことにする。
        for key in ["resv-before", "resv-after"] {
            env.mcp
                .tool("schedule_delete_series", json!({"key":key,"series":"main"}))
                .await;
        }
        env.exec(&format!(
            "UPDATE pending_deletions SET marked_at='{}' WHERE key='resv-before'",
            seconds_ago(period - 60)
        ));
        env.exec(&format!(
            "UPDATE pending_deletions SET marked_at='{}' WHERE key='resv-after'",
            seconds_ago(period + 60)
        ));

        env.server.sweep(true).await;

        let trashed = env.mcp.tool("list_trashed_indexes", json!({})).await;
        let keys: Vec<String> = trashed["indexes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["key"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(
            keys,
            ["trash-before"],
            "{days} 日: 保持期間の手前の KEY だけが残る（後のものは処分される）: {trashed}"
        );
        assert_eq!(
            env.records_with("trash-after body"),
            0,
            "{days} 日: 期限後のゴミ箱の KEY のデータは消える"
        );
        assert_eq!(
            env.records_with("trash-before body"),
            1,
            "{days} 日: 期限前のゴミ箱の KEY のデータは残る"
        );
        assert_eq!(
            env.records_with("resv-before body"),
            1,
            "{days} 日: 期限前の削除予約は回収されない"
        );
        assert_eq!(
            env.records_with("resv-after body"),
            0,
            "{days} 日: 期限後の削除予約は回収される"
        );
        env.finish().await;
    }
}

// ---- API キーを応答に出さない（NFR-04） ----

use axum::http::{HeaderMap, StatusCode};

/// NFR-04: API キーは、MCP の応答（エラー・警告・同期の結果）に出さない。
/// 認証に失敗したとき、キーを本文に載せて返す API がある。上流（OpenAI）のエラー応答の本文が、
/// 送ったキー（`Authorization` ヘッダ）をそのまま含んでいても、doc-db の応答に、キー・上流の本文・
/// `Bearer` の文字列が出ないこと。同期・登録・検索（`emb`・`all`・`rerank`、縮退）の応答を見る。
/// 検出できる破り方: 上流のエラー本文を、エラー・警告・同期結果に含める／キーを、エラー文に含める。
#[tokio::test]
async fn api_key_never_appears_in_responses_even_when_the_upstream_error_body_echoes_it() {
    let workspace = Workspace::new();
    let mut cfg =
        Config::parse(include_bytes!("../../doc-db.yaml.example"), Path::new("/")).unwrap();
    cfg.server.db_path = workspace
        .0
        .join("key.sqlite")
        .to_string_lossy()
        .into_owned();
    cfg.embedding.dim = 3;
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = calls.clone();
    let mock = Router::new().route(
        "/embeddings",
        post(move |headers: HeaderMap| {
            let counted = counted.clone();
            async move {
                counted.fetch_add(1, Ordering::SeqCst);
                let auth = headers
                    .get("authorization")
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or("(none)")
                    .to_owned();
                (
                    StatusCode::UNAUTHORIZED,
                    format!(
                        r#"{{"error":{{"message":"Incorrect API key provided: {auth}","type":"invalid_request_error"}}}}"#
                    ),
                )
            }
        }),
    );
    let (api_url, api_task) = bind(mock).await;
    let inference = Inference::mock(&cfg, api_url).unwrap();
    let server = Server::with_inference(cfg, inference).unwrap();
    let options = StreamableHttpServerConfig::default().enforce_origin_validation();
    let (url, task) = bind(router(server.clone(), options)).await;
    let mut mcp = connect(url.join("mcp").unwrap()).await;

    // 前提: 上流の呼び出しが、実際に 401 で失敗している（確認が空振りにならない）。
    let job = mcp
        .sync(json!([{"path":"a.md","content":"# A\nalpha body"}]))
        .await;
    assert_eq!(
        job["document_errors"][0]["code"], "EMBEDDING_FAILED",
        "{job}"
    );
    let query = json!({"key":"test","series":"branch","query":"alpha","mode":"emb"});
    let embedding_error = mcp.call("query", query).await;
    assert_eq!(
        embedding_error["error"]["data"]["code"], "EMBEDDING_FAILED",
        "{embedding_error}"
    );
    assert_eq!(embedding_error["error"]["data"]["http_status"], 401);
    assert!(
        calls.load(Ordering::SeqCst) > 0,
        "上流のモックが呼ばれていない"
    );

    // 検査する応答: 同期・登録・検索（各 mode・縮退）。
    let upsert = mcp
        .tool(
            "upsert_documents",
            json!({"key":"test","series":"b2","documents":[{"path":"b.md","content":"# B\nbeta body"}]}),
        )
        .await;
    let all = mcp
        .call(
            "query",
            json!({"key":"test","series":"branch","query":"alpha","mode":"all"}),
        )
        .await;
    let degraded = mcp
        .tool(
            "query",
            json!({"key":"test","series":"branch","query":"alpha","mode":"all","lexical_fallback":true}),
        )
        .await;
    let rerank = mcp
        .tool(
            "query",
            json!({"key":"test","series":"branch","query":"alpha","mode":"rerank","lexical_fallback":true}),
        )
        .await;
    assert!(
        degraded["warnings"].is_array(),
        "前提: 縮退の警告が出ている: {degraded}"
    );
    for (label, response) in [
        ("sync", &job),
        ("upsert", &upsert),
        ("query emb", &embedding_error),
        ("query all", &all),
        ("query all（縮退）", &degraded),
        ("query rerank（縮退）", &rerank),
    ] {
        let text = response.to_string();
        for forbidden in [
            "test-credential",
            "Incorrect API key",
            "Bearer",
            "invalid_request_error",
        ] {
            assert!(
                !text.contains(forbidden),
                "{label}: 応答に「{forbidden}」が含まれる: {text}"
            );
        }
    }
    server.stop_jobs().await;
    task.abort();
    api_task.abort();
}
