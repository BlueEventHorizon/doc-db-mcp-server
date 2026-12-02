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
