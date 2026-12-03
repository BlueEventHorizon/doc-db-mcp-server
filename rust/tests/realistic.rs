//! 内容から決まる偽の Embedding（`fake_embed`）を使う、現実的な検索のテスト。
//!
//! 定数のベクトルのモックでは見えなかった次を、確かめる。
//! - 内容が違う文書は、違うベクトルを持ち、質問に近い方が先に返る。record を共有・再利用したとき、別の内容の
//!   ベクトルが付く不具合を検出できる（DIF-01 / DIF-02）。
//! - 同じ内容の再 upsert は、Embedding を呼ばず、検索結果も変わらない（DIF-02）。
//! - emb は、語を共有するチャンクを、すべて（類似度 > 0 のものを）候補にしうる。候補プールの大きさは、
//!   `top_n` と文書単位の上限で決まる（ALL-01）。

use super::fake_embed::fake_chunk;
use super::spec::{Env, assert_pool_order, doc, paths_of, run_search_fake};
use super::*;

const CARD: &str = "名刺をカメラでスキャンして連絡先へ登録する機能の仕様";
const MIGRATION: &str = "アプリの設定値を新しい版へ移行する仕組みと、失敗したときの扱い";
const SORT: &str = "連絡先一覧の並び替えの条件と、ラベルの色による並び替え";

/// 指定の series を、emb で検索した結果（先頭から、path と emb の点）。
async fn emb_hits(env: &mut Env, series: &str, query: &str) -> Vec<(String, f64)> {
    let result = env
        .mcp
        .tool(
            "query",
            json!({"key":"k","series":series,"query":query,"mode":"emb","top_n":5}),
        )
        .await;
    result["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|hit| {
            (
                hit["path"].as_str().unwrap().to_owned(),
                hit["score_breakdown"]["emb"].as_f64().unwrap(),
            )
        })
        .collect()
}

/// DIF-01 / DIF-02: 内容が違う文書は、違うベクトルを持ち、質問に近い文書が先に返る。
/// series ごとに内容が違う文書（同じ path で、内容が変わる）と、series をまたいで同じ内容の文書（record を共有）を、
/// 登録しても、各文書は、自分の内容のベクトルを持つ（別の record のベクトルが付かない）。
#[tokio::test]
async fn documents_with_different_content_keep_their_own_vectors_across_series() {
    let mut env = Env::with_fake_embedding().await;
    env.upsert("k", "main", json!([doc("a.md", CARD), doc("b.md", SORT)]))
        .await;
    // branch: a.md の内容が変わり（新しい record）、b.md は同じ内容（main と record を共有）。
    env.upsert(
        "k",
        "branch",
        json!([doc("a.md", MIGRATION), doc("b.md", SORT)]),
    )
    .await;

    let top = |hits: &[(String, f64)]| hits.first().map(|(path, _)| path.clone());
    let main_card = emb_hits(&mut env, "main", "名刺をスキャンして登録する").await;
    assert_eq!(top(&main_card).as_deref(), Some("a.md"), "{main_card:?}");
    let main_sort = emb_hits(&mut env, "main", "並び替えの条件").await;
    assert_eq!(top(&main_sort).as_deref(), Some("b.md"), "{main_sort:?}");
    let branch_migration = emb_hits(&mut env, "branch", "設定値の移行の仕組み").await;
    assert_eq!(
        top(&branch_migration).as_deref(),
        Some("a.md"),
        "{branch_migration:?}"
    );
    let branch_sort = emb_hits(&mut env, "branch", "並び替えの条件").await;
    assert_eq!(
        top(&branch_sort).as_deref(),
        Some("b.md"),
        "{branch_sort:?}"
    );

    // 同じ path の a.md は、series によって内容が違う。「設定値の移行」への近さは、branch（移行の内容）の方が、
    // main（名刺の内容）より、はっきり高い。
    let score_of = |hits: &[(String, f64)], path: &str| {
        hits.iter()
            .find(|(candidate, _)| candidate == path)
            .map_or(0.0, |(_, score)| *score)
    };
    let main_migration = emb_hits(&mut env, "main", "設定値の移行の仕組み").await;
    assert!(
        score_of(&branch_migration, "a.md") > score_of(&main_migration, "a.md") + 0.1,
        "branch {branch_migration:?} / main {main_migration:?}"
    );
    // 共有された record（b.md）は、series によらず、同じ点になる。
    let main_sort_score = score_of(&main_sort, "b.md");
    let branch_sort_score = score_of(&branch_sort, "b.md");
    assert!(
        (main_sort_score - branch_sort_score).abs() < 1e-9 && main_sort_score > 0.0,
        "main {main_sort_score} / branch {branch_sort_score}"
    );
    env.finish().await;
}

/// 質問に対する、all の結果の、path・見出し・点（series_keys を除く。series によって違うため）。
async fn all_summary(env: &mut Env, series: &str, query: &str) -> Vec<Value> {
    let result = env
        .mcp
        .tool(
            "query",
            json!({"key":"k","series":series,"query":query,"mode":"all","top_n":10}),
        )
        .await;
    result["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|hit| json!([hit["path"], hit["heading_path"], hit["score_breakdown"]]))
        .collect()
}

/// DIF-02: 同じ内容の再 upsert は、Embedding を呼ばず、検索結果も変わらない。
/// 別の series に、同じ内容を登録しても、Embedding を呼ばず、同じ検索結果になる（record と Embedding を共有する）。
#[tokio::test]
async fn re_upserting_identical_content_does_not_embed_again_and_search_is_unchanged() {
    let mut env = Env::with_fake_embedding().await;
    let documents = json!([doc("a.md", CARD), doc("b.md", SORT)]);
    env.upsert("k", "main", documents.clone()).await;
    assert!(env.embed_calls.load(Ordering::SeqCst) > 0);

    let before = all_summary(&mut env, "main", "名刺をスキャンする").await;
    assert!(!before.is_empty());
    // 質問の Embedding の呼び出しを、数えに入れない。
    let calls = env.embed_calls.load(Ordering::SeqCst);

    env.upsert("k", "main", documents.clone()).await;
    env.upsert("k", "branch", documents.clone()).await;
    assert_eq!(
        env.embed_calls.load(Ordering::SeqCst),
        calls,
        "同じ内容の再 upsert と、別の series への登録は、Embedding を呼ばない"
    );

    assert_eq!(
        all_summary(&mut env, "main", "名刺をスキャンする").await,
        before,
        "再 upsert の後も、検索結果が変わらない"
    );
    assert_eq!(
        all_summary(&mut env, "branch", "名刺をスキャンする").await,
        before,
        "別の series でも、同じ内容は、同じ検索結果になる"
    );
    env.finish().await;
}

/// ALL-01: 候補プールの大きさは、`top_n` と文書単位の上限で決まる。
/// すべてのチャンクが、質問と語を共有して（emb も lex も 0 より大きい）いても、全チャンクを返さない。
/// 返す候補は、少なくとも `top_n` 件で、上位の文書を複数含み、emb と lex の上限の和を超えない。
#[tokio::test]
async fn all_candidate_pool_is_bounded_even_when_every_chunk_matches() {
    // 12 文書 × 3 チャンク。どのチャンクも、質問の語 alpha を含む。
    let corpus = || -> Vec<_> {
        (0..12)
            .flat_map(|document| {
                (0..3).map(move |part| {
                    fake_chunk(
                        &format!("d{document}.md"),
                        &format!("alpha topic {document} part {part}"),
                    )
                })
            })
            .collect()
    };
    let result = run_search_fake(corpus(), "alpha", "all", 3, &[]).await;

    let stats = &result["stage_stats"];
    // 偽の Embedding は、語を共有するチャンクに、正の類似度を付ける（実際の Embedding と同じ）。
    assert_eq!(stats["emb_candidates"], 36, "{stats}");
    assert_eq!(stats["lex_candidates"], 36, "{stats}");

    let paths = paths_of(&result);
    // emb・lex それぞれ、チャンクの上位 top_n（3）件 + 文書の上位 min(top_n, 7)（3）文書の最良のチャンク以下。
    assert!(paths.len() >= 3 && paths.len() <= 2 * (3 + 3), "{result}");
    assert!(paths.len() < 36, "全チャンクは返さない: {result}");
    let documents: std::collections::HashSet<_> = paths.iter().collect();
    assert!(documents.len() >= 3, "上位の文書を、複数含む: {result}");
    for hit in result["results"].as_array().unwrap() {
        assert!(!hit["origin_signals"].as_array().unwrap().is_empty());
    }
    assert_pool_order(&result);

    // 検索方法が emb だけのとき（質問 "alphx" は、alpha と文字の並びを共有する＝emb の候補になるが、
    // 語としては一致しない＝lex は 0 件）、候補の上限を、直接確かめる。
    // チャンクの上位 3 件 + 文書の上位 3 文書の最良のチャンク（合わせて 6 件）を超えない。
    let result = run_search_fake(corpus(), "alphx", "all", 3, &[]).await;
    let stats = &result["stage_stats"];
    assert_eq!(stats["emb_candidates"], 36, "{stats}");
    assert_eq!(stats["lex_candidates"], 0, "{stats}");
    let count = paths_of(&result).len();
    assert!((3..=3 + 3).contains(&count), "{count} 件: {result}");
}
