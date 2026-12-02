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
