//! 実ファイル（オリジナル）からのチャンク本文の復元（SRC-01〜SRC-04）。
//!
//! `local_path` から登録した文書は、チャンクの本文を DB に持たない。検索のとき、実ファイルを読み、
//! 登録時と同じ正規化・同じ分割でチャンクを作り直し、`chunk_index` で本文を取り出す。
//! 作り直したチャンクの内容ハッシュが、登録時のものと一致しない文書は、本文を返さず、結果から外して警告する。

use std::{
    collections::{HashMap, HashSet},
    path::Path,
};

use crate::{chunker, network, store::Chunk};

/// 登録時と検索時で同じにする本文の正規化: 先頭の BOM を除き、改行を `\n` に揃える。
pub fn normalize(content: &str) -> String {
    content
        .strip_prefix('\u{feff}')
        .unwrap_or(content)
        .replace("\r\n", "\n")
        .replace('\r', "\n")
}

fn load(path: &str, max_chunk_size: usize) -> Result<Vec<String>, String> {
    let content = network::read_local(Path::new(path)).map_err(|error| format!("{error:#}"))?;
    chunker::split(&normalize(&content), max_chunk_size)
        .map(|chunks| chunks.into_iter().map(|chunk| chunk.text).collect())
        .map_err(|error| format!("{error:#}"))
}

/// 実ファイルから本文を復元する。DB に本文を持つチャンク（`local_path` が無い文書）は、そのまま通す。
/// 復元できない文書（ファイルが読めない・内容が登録時と違う）は除き、その理由を警告として返す（文書ごとに 1 件）。
pub fn hydrate(chunks: Vec<Chunk>, max_chunk_size: usize) -> (Vec<Chunk>, Vec<String>) {
    let mut loaded: HashMap<i64, Result<Vec<String>, String>> = HashMap::new();
    for chunk in &chunks {
        if let Some(path) = &chunk.local_path {
            // SRC-07: 登録時の分割条件で作り直す。旧版の record（大きさを持たない）は、現在の設定を使う。
            let size = chunk.chunk_size.unwrap_or(max_chunk_size);
            loaded
                .entry(chunk.record_id)
                .or_insert_with(|| load(path, size));
        }
    }
    let mut kept = Vec::with_capacity(chunks.len());
    let mut warnings = Vec::new();
    let mut warned = HashSet::new();
    for mut chunk in chunks {
        let Some(path) = chunk.local_path.clone() else {
            kept.push(chunk);
            continue;
        };
        let reason = match &loaded[&chunk.record_id] {
            Err(error) => Some(error.clone()),
            Ok(texts) => match texts.get(chunk.index) {
                Some(text)
                    if chunk
                        .hash
                        .as_deref()
                        .is_none_or(|hash| hash == chunker::sha256_hex(text)) =>
                {
                    chunk.text.clone_from(text);
                    None
                }
                _ => Some("実ファイルの内容が、登録時と一致しません".to_owned()),
            },
        };
        match reason {
            None => kept.push(chunk),
            Some(reason) => {
                if warned.insert(chunk.record_id) {
                    tracing::warn!(path = %path, %reason, "実ファイルから本文を復元できないため、検索結果から外します");
                    warnings.push(format!(
                        "original unavailable, skipped: {} ({path}): {reason}。再同期してください",
                        chunk.file_id
                    ));
                }
            }
        }
    }
    // SRC-04: 一部だけ一致した文書から、古い索引の断片を返さない。
    if !warned.is_empty() {
        kept.retain(|chunk| !warned.contains(&chunk.record_id));
    }
    (kept, warnings)
}
