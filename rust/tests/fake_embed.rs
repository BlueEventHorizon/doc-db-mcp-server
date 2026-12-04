//! 内容から決まる、偽の Embedding（テスト用。決定的）。
//!
//! 定数のベクトル（常に `[1,0,0]` など）のモックは、(1) emb の順位が意味を持たない、(2) 質問と直交させると emb の
//! 候補が人工的に 0 件になる、(3) 「別内容なのに Embedding を共有する」不具合が見えない、という問題がある。
//! この偽の Embedding は、テキストの文字 bi-gram をハッシュで次元に振り分けて数え、L2 正規化する。
//! 同じ語を共有するテキストほど類似度が高く、共有しないテキストは、ほぼ 0（ハッシュの衝突で、わずかに非ゼロに
//! なりうる）。実際の Embedding と同じく、語を共有するチャンクは、正の類似度を持ち、emb の候補になる。
//! 文字・数字を含まないテキスト（記号だけなど）は、零ベクトルになり、類似度は 0 になる。

use crate::store::Chunk;

/// 偽の Embedding の次元数。`cfg.embedding.dim` に、この値を設定する。
pub(super) const DIM: usize = 128;

/// 決定的なハッシュ（FNV-1a。Rust の版が変わっても、値が変わらない）。
fn fnv1a(text: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// テキストから、`DIM` 次元の単位ベクトル（文字・数字がなければ零ベクトル）を作る。
pub(super) fn embed(text: &str) -> Vec<f32> {
    let mut counts = vec![0f32; DIM];
    let mut bump = |token: &str| counts[(fnv1a(token) % DIM as u64) as usize] += 1.0;
    let lowered = text.to_lowercase();
    // 文字・数字の連続（語）ごとに、隣り合う 2 文字を数える。1 文字の語は、その文字を数える。
    for word in lowered
        .split(|character: char| !character.is_alphanumeric())
        .filter(|word| !word.is_empty())
    {
        let characters: Vec<char> = word.chars().collect();
        if characters.len() == 1 {
            bump(&characters[0].to_string());
        } else {
            for pair in characters.windows(2) {
                bump(&pair.iter().collect::<String>());
            }
        }
    }
    let norm = counts.iter().map(|value| value * value).sum::<f32>().sqrt();
    if norm > 0.0 {
        for value in &mut counts {
            *value /= norm;
        }
    }
    counts
}

/// 本文から、偽の Embedding を付けたチャンク（`search::run` を直接呼ぶテスト用）。
pub(super) fn fake_chunk(path: &str, text: &str) -> Chunk {
    Chunk {
        file_id: path.to_owned(),
        heading_path: String::new(),
        text: text.to_owned(),
        vector: embed(text),
        series_keys: None,
        record_id: 0,
        local_path: None,
        index: 0,
        hash: None,
        chunk_size: None,
    }
}

/// コサイン類似度（テストで、期待する順位を確かめるために使う）。
pub(super) fn similarity(left: &[f32], right: &[f32]) -> f64 {
    let dot: f64 = left
        .iter()
        .zip(right)
        .map(|(a, b)| f64::from(*a) * f64::from(*b))
        .sum();
    let norm = |v: &[f32]| v.iter().map(|x| f64::from(*x).powi(2)).sum::<f64>().sqrt();
    let denominator = norm(left) * norm(right);
    if denominator == 0.0 {
        0.0
    } else {
        dot / denominator
    }
}

#[test]
fn fake_embedding_is_deterministic_and_normalized() {
    let first = embed("名刺をスキャンして連絡先に登録する");
    assert_eq!(first, embed("名刺をスキャンして連絡先に登録する"));
    assert_eq!(first.len(), DIM);
    let norm: f32 = first.iter().map(|value| value * value).sum::<f32>().sqrt();
    assert!((norm - 1.0).abs() < 1e-5, "{norm}");
    // 記号だけのテキストは、零ベクトル（類似度は 0）。
    assert!(embed("<<=>>").iter().all(|value| *value == 0.0));
    assert_eq!(similarity(&embed("<<=>>"), &first), 0.0);
}

#[test]
fn texts_sharing_words_are_closer_than_texts_sharing_nothing() {
    let query = embed("名刺をスキャンする");
    let related = embed("名刺をカメラで読み取るスキャンの仕様");
    let unrelated = embed("設定値を新しい版へ移行する");
    assert!(similarity(&query, &related) > 0.3);
    assert!(similarity(&query, &related) > similarity(&query, &unrelated) + 0.2);
    // 同じテキストは 1、語を共有する度合いが高いほど近い。
    assert!((similarity(&query, &query) - 1.0).abs() < 1e-6);
    let closer = embed("名刺をスキャンする機能");
    let farther =
        embed("名刺をスキャンする機能と、設定値を新しい版へ移行する仕組みと、並び替えの条件");
    assert!(similarity(&query, &closer) > similarity(&query, &farther));
}
