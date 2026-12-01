use anyhow::{Result, ensure};
use regex::Regex;
use serde::Serialize;
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock},
};
use unicode_normalization::UnicodeNormalization;

use crate::{config, network::OpenAi, store::Chunk};

#[derive(Clone, Copy, PartialEq)]
pub enum Mode {
    Emb,
    Lex,
    Grep,
    Hybrid,
    All,
    Rerank,
}

impl Mode {
    pub fn parse(value: &str) -> Result<Self> {
        Ok(match value {
            "emb" => Self::Emb,
            "lex" => Self::Lex,
            "grep" => Self::Grep,
            "hybrid" => Self::Hybrid,
            "" | "all" => Self::All,
            "rerank" => Self::Rerank,
            _ => anyhow::bail!("検索モードが不正です"),
        })
    }

    pub fn needs_embedding(self) -> bool {
        matches!(self, Self::Emb | Self::Hybrid | Self::All | Self::Rerank)
    }
}

#[derive(Default, Serialize)]
pub struct Scores {
    emb: f64,
    lex: f64,
    grep: f64,
    rrf: f64,
    rerank: f64,
}

#[derive(Default, Serialize)]
pub struct Stats {
    emb_candidates: usize,
    lex_candidates: usize,
    grep_candidates: usize,
    fused_candidates: usize,
    merged_candidates: usize,
    rerank_candidates: usize,
}

#[derive(Serialize)]
pub struct Hit {
    path: String,
    heading_path: String,
    text: String,
    score: f64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    origin_signals: Vec<&'static str>,
    score_breakdown: Scores,
    series_keys: Option<Vec<String>>,
}

#[derive(Default, Serialize)]
pub struct SearchResult {
    results: Vec<Hit>,
    stage_stats: Stats,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

pub async fn run(
    chunks: Vec<Chunk>,
    query: String,
    mode: Mode,
    top: usize,
    literals: Vec<String>,
    cfg: &config::Bm25,
    api: &OpenAi,
) -> Result<SearchResult> {
    if chunks.is_empty() {
        return Ok(SearchResult::default());
    }

    // CPU で行う語彙検索と全文照合を Embedding API の待機中に実行する。
    let chunks = Arc::new(chunks);
    let lexical_chunks = chunks.clone();
    let lexical_query = query.clone();
    let (k1, b) = (cfg.k1, cfg.b);
    let lexical = tokio::task::spawn_blocking(move || {
        lexical_scores(&lexical_chunks, &lexical_query, mode, k1, b, &literals, top)
    });
    let embedding = async {
        if mode.needs_embedding() {
            let vectors = api.embed(&[&query]).await?;
            ensure!(vectors.len() == 1, "検索クエリの Embedding がありません");
            Ok::<_, anyhow::Error>(vectors.into_iter().next())
        } else {
            Ok(None)
        }
    };
    let (lexical, embedding) = tokio::join!(lexical, embedding);
    let (lex, grep) = lexical?;
    // QRY-DEG-01: all / rerank は、質問の Embedding に失敗しても、エラーにせず、
    // lex と grep だけで候補を返す（取りこぼしを避ける）。品質の低下は warnings で知らせる。
    // emb / hybrid は、従来どおりエラーにする。
    let mut warnings = Vec::new();
    let embedding = match embedding {
        Ok(vector) => vector,
        Err(error) if matches!(mode, Mode::All | Mode::Rerank) => {
            tracing::warn!(%error, "質問の Embedding に失敗したため、lex と grep だけで検索します");
            warnings.push(format!(
                "embedding failed, results are lex and grep only: {error}"
            ));
            None
        }
        Err(error) => return Err(error),
    };
    let embedding_chunks = chunks.clone();
    let emb = tokio::task::spawn_blocking(move || match embedding {
        Some(vector) => embedding_chunks
            .iter()
            .map(|chunk| cosine(&vector, &chunk.vector))
            .collect(),
        None => vec![0.0; embedding_chunks.len()],
    })
    .await?;

    let mut stats = Stats {
        emb_candidates: count_nonzero(&emb),
        lex_candidates: count_nonzero(&lex),
        grep_candidates: count_nonzero(&grep),
        ..Stats::default()
    };
    let emb_rank = if mode.needs_embedding() {
        rank(&emb, false)
    } else {
        Vec::new()
    };
    let lex_rank = rank(&lex, true);
    let grep_rank = rank(&grep, true);
    let mut origins = vec![Vec::new(); chunks.len()];
    let mut rrf = vec![0.0; chunks.len()];
    let mut order = match mode {
        Mode::Emb => {
            set_origins(&mut origins, &emb_rank, "emb");
            emb_rank
        }
        Mode::Lex => {
            set_origins(&mut origins, &lex_rank, "lex");
            lex_rank
        }
        Mode::Grep => {
            set_origins(&mut origins, &grep_rank, "grep");
            grep_rank
        }
        Mode::Hybrid => {
            let fallback = stats.emb_candidates > 0
                && stats.lex_candidates as f64 / (stats.emb_candidates as f64) < 0.05;
            let order = if fallback {
                warnings.push(format!(
                    "emb fallback triggered (lex_hits={} / emb_hits={} < 0.05)",
                    stats.lex_candidates, stats.emb_candidates
                ));
                rrf.clone_from(&emb);
                emb_rank.clone()
            } else {
                rrf = fuse(&emb_rank, &lex_rank, chunks.len());
                rank(&rrf, false)
            };
            for &index in &order {
                if emb[index] > 0.0 {
                    origins[index].push("emb");
                }
                if lex[index] > 0.0 {
                    origins[index].push("lex");
                }
            }
            stats.fused_candidates = order.len();
            order
        }
        Mode::All | Mode::Rerank => {
            // APP-001 ALL-01: emb と lex は各 top 件、grep は literals に一致した全件を合算する。
            // 合算後に top で切ると、上位を占める 1 文書が他の文書を押し出して取りこぼす。
            let emb_positive: Vec<usize> = emb_rank
                .iter()
                .copied()
                .take_while(|&index| emb[index] > 0.0)
                .collect();
            set_origins(&mut origins, &pool(&emb_positive, &chunks, top), "emb");
            set_origins(&mut origins, &pool(&lex_rank, &chunks, top), "lex");
            set_origins(&mut origins, &grep_rank, "grep");
            let mut order: Vec<_> = (0..chunks.len())
                .filter(|&i| !origins[i].is_empty())
                .collect();
            order.sort_unstable_by(|&a, &b| {
                origins[b]
                    .len()
                    .cmp(&origins[a].len())
                    .then_with(|| emb[b].total_cmp(&emb[a]))
                    .then_with(|| a.cmp(&b))
            });
            stats.merged_candidates = order.len();
            order
        }
    };
    let mut rerank = vec![0.0; chunks.len()];
    let mut reranked = vec![false; chunks.len()];
    if mode == Mode::Rerank && !order.is_empty() {
        // RR-03: 渡す候補は、merge 順の先頭 top_n × rerank.factor 件まで。それ以降は merge 順のまま後ろに続く。
        let count = order
            .len()
            .min(top.saturating_mul(api.rerank_factor()).max(1));
        match api.rerank(&query, &chunks, &order[..count]).await {
            Ok(outcome) => {
                for (&index, score) in order[..count].iter().zip(&outcome.scores) {
                    if let Some(score) = score {
                        rerank[index] = *score;
                        reranked[index] = true;
                    }
                }
                // 点を得た候補を、点の高い順（同点は emb の高い順、チャンクの順）に先に置く。
                // 点を得られなかった候補は、merge 順のまま、その後ろに置く（RR-04）。
                let mut scored: Vec<usize> = order[..count]
                    .iter()
                    .copied()
                    .filter(|&index| reranked[index])
                    .collect();
                let unscored: Vec<usize> = order[..count]
                    .iter()
                    .copied()
                    .filter(|&index| !reranked[index])
                    .collect();
                scored.sort_unstable_by(|&a, &b| {
                    rerank[b]
                        .total_cmp(&rerank[a])
                        .then_with(|| emb[b].total_cmp(&emb[a]))
                        .then_with(|| a.cmp(&b))
                });
                let reordered: Vec<usize> = scored.into_iter().chain(unscored).collect();
                order[..count].copy_from_slice(&reordered);
                stats.rerank_candidates = count;
                if !outcome.dropped.is_empty() {
                    // RR-04: 点を得られなかった候補や不正な行は、黙って捨てず、warnings に記録する。
                    warnings.push(format!(
                        "rerank dropped_ids=[{}] ({} of {} candidates had no valid score)",
                        outcome.dropped.join(","),
                        outcome
                            .scores
                            .iter()
                            .filter(|score| score.is_none())
                            .count(),
                        count
                    ));
                }
            }
            Err(error) => {
                tracing::warn!(%error, "Rerank に失敗したため合算した順序を保持します");
                warnings.push(format!("rerank failed, kept merged order: {error}"));
            }
        }
    }

    // all / rerank は合算した候補プール全体を返す（件数は top を超え得る）。単独 signal と hybrid は top 件。
    let limit = if matches!(mode, Mode::All | Mode::Rerank) {
        usize::MAX
    } else {
        top
    };
    let results = order
        .into_iter()
        .take(limit)
        .map(|index| {
            let chunk = &chunks[index];
            let scores = Scores {
                emb: emb[index],
                lex: lex[index],
                grep: grep[index],
                rrf: rrf[index],
                rerank: rerank[index],
            };
            let score = if reranked[index] {
                scores.rerank
            } else {
                match mode {
                    Mode::Emb => scores.emb,
                    Mode::Lex => scores.lex,
                    Mode::Grep => scores.grep,
                    Mode::All | Mode::Rerank => scores.emb.max(scores.lex).max(scores.grep),
                    Mode::Hybrid => scores.rrf,
                }
            };
            Hit {
                path: chunk.path.clone(),
                heading_path: chunk.heading_path.clone(),
                text: chunk.text.clone(),
                score,
                origin_signals: std::mem::take(&mut origins[index]),
                score_breakdown: scores,
                series_keys: chunk.series_keys.as_ref().map(|keys| keys.to_vec()),
            }
        })
        .collect();
    Ok(SearchResult {
        results,
        stage_stats: stats,
        warnings,
    })
}

/// 1 つの検索方法の順位から、候補にするチャンクを選ぶ（ALL-01）。
/// チャンクの上位 `top` 件に加えて、文書の順位が上位 `top` 件に入る文書は、
/// その文書の最も順位の高いチャンクを候補に含める。
/// チャンクの順位だけで切ると、チャンクを多数持つ文書が上位を占め、
/// 文書順位では上位の他の文書が押し出されて、取りこぼすため。
fn pool(order: &[usize], chunks: &[Chunk], top: usize) -> Vec<usize> {
    let mut documents = std::collections::HashSet::new();
    let mut selected = Vec::new();
    for (place, &index) in order.iter().enumerate() {
        let first_of_document = documents.insert(chunks[index].path.as_str());
        if place < top || (first_of_document && documents.len() <= top) {
            selected.push(index);
        } else if documents.len() > top {
            break;
        }
    }
    selected
}

fn set_origins(origins: &mut [Vec<&'static str>], order: &[usize], signal: &'static str) {
    for &index in order {
        origins[index].push(signal);
    }
}

fn rank(scores: &[f64], positive: bool) -> Vec<usize> {
    let mut order: Vec<_> = (0..scores.len())
        .filter(|&i| !positive || scores[i] > 0.0)
        .collect();
    order.sort_unstable_by(|&a, &b| scores[b].total_cmp(&scores[a]).then_with(|| a.cmp(&b)));
    order
}

fn count_nonzero(scores: &[f64]) -> usize {
    scores.iter().filter(|&&score| score > 0.0).count()
}

fn fuse(emb_rank: &[usize], lex_rank: &[usize], len: usize) -> Vec<f64> {
    let mut scores = vec![0.0; len];
    for order in [emb_rank, lex_rank] {
        for (place, &index) in order.iter().enumerate() {
            scores[index] += 1.0 / (61 + place) as f64;
        }
    }
    let count = emb_rank.len().min(5);
    let top_emb = &emb_rank[..count];
    let order = rank(&scores, false);
    let top_fused = &order[..count];
    if let Some(&first_intruder) = top_fused.iter().find(|index| !top_emb.contains(index)) {
        let threshold = scores[first_intruder];
        for (place, &index) in top_emb.iter().enumerate() {
            if !top_fused.contains(&index) {
                scores[index] = threshold + (count - place) as f64 * 1e-9;
            }
        }
    }
    scores
}

fn cosine(left: &[f32], right: &[f32]) -> f64 {
    if left.len() != right.len() {
        return 0.0;
    }
    let (mut dot, mut a_norm, mut b_norm) = (0.0, 0.0, 0.0);
    for (&a, &b) in left.iter().zip(right) {
        let (a, b) = (f64::from(a), f64::from(b));
        dot += a * b;
        a_norm += a * a;
        b_norm += b * b;
    }
    let value = dot / (a_norm.sqrt() * b_norm.sqrt());
    if value.is_finite() { value } else { 0.0 }
}

static TOKENS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[a-z]+-[0-9]+|[a-z0-9_]+|[^\x00-\x7F]+").expect("固定トークン式")
});
static ID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[a-z]+-[0-9]+").expect("固定 ID 式"));

/// BM25 に使う語を、正規化済みの質問から作る（LEX-01）。
/// ASCII の語（ID・英数字）はそのまま、日本語など非 ASCII の連続は、
/// 文字・数字だけの区間に分けて、隣り合う 2 文字（bi-gram）にする。
/// 日本語は語の区切りがなく、連続を 1 語にすると、文章の質問が本文に一致しないため。
/// 区間が 2 文字以下なら、その区間をそのまま 1 語にする。重複する語は 1 つにまとめる。
fn lex_terms(query: &str) -> Vec<String> {
    let mut terms: Vec<String> = Vec::new();
    for token in TOKENS.find_iter(query).map(|item| item.as_str()) {
        if token.is_ascii() {
            terms.push(token.to_owned());
            continue;
        }
        for run in token
            .split(|character: char| !character.is_alphanumeric())
            .filter(|run| !run.is_empty())
        {
            let characters: Vec<char> = run.chars().collect();
            if characters.len() <= 2 {
                terms.push(run.to_owned());
            } else {
                terms.extend(characters.windows(2).map(|pair| pair.iter().collect()));
            }
        }
    }
    let mut seen = std::collections::HashSet::new();
    terms.retain(|term| seen.insert(term.clone()));
    terms
}

/// 自動で検出した特殊な語を grep の対象にする、一致チャンク数の上限（`top_n` の何倍か、最小いくつか）。
const AUTO_GREP_CHUNKS_PER_TOP: usize = 3;
const AUTO_GREP_MIN_CHUNKS: usize = 30;

static WORD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[A-Za-z0-9][A-Za-z0-9_./-]*[A-Za-z0-9]").expect("固定語式"));
static HYPHEN_COMPOUND: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[A-Za-z]+-[A-Za-z0-9]+").expect("固定ハイフン複合語式"));
static SNAKE_CASE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[A-Za-z0-9]_[A-Za-z0-9]").expect("固定 snake_case 式"));
static CAMEL_CASE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[a-z0-9][A-Z]").expect("固定 CamelCase 式"));

/// 質問の文章から、特殊な語（SPC-01）を取り出す。一般語は取り出さない（SPC-02）。
/// 特殊な語は、語の形で見分ける: ID（`FNC-001`）、拡張子つきのファイル名・パス
/// （`design_token.md`、`rust/search.rs`）、snake_case、ハイフンでつないだ ASCII の複合語、CamelCase。
/// 大文字小文字の区別は、この検出の段階だけで使い、返す語は正規化済み。重複は 1 つにまとめる。
fn special_terms(query: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for word in WORD.find_iter(query).map(|item| item.as_str()) {
        let is_file = word.rsplit_once('.').is_some_and(|(base, extension)| {
            base.chars().count() >= 2
                && extension
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphabetic())
                && extension.len() <= 8
        });
        if is_file
            || HYPHEN_COMPOUND.is_match(word)
            || SNAKE_CASE.is_match(word)
            || CAMEL_CASE.is_match(word)
        {
            let word = normalize(word);
            if !found.contains(&word) {
                found.push(word);
            }
        }
    }
    found
}

fn normalize(value: &str) -> String {
    value
        .nfkc()
        .map(|character| character.to_lowercase().next().unwrap_or(character))
        .collect()
}

fn lexical_scores(
    chunks: &[Chunk],
    query: &str,
    mode: Mode,
    k1: f64,
    b: f64,
    literals: &[String],
    top: usize,
) -> (Vec<f64>, Vec<f64>) {
    let need_lex = matches!(mode, Mode::Lex | Mode::Hybrid | Mode::All | Mode::Rerank);
    let need_grep = matches!(mode, Mode::Grep | Mode::All | Mode::Rerank);
    let mut lex = vec![0.0; chunks.len()];
    let mut grep = vec![0.0; chunks.len()];
    if !need_lex && !need_grep {
        return (lex, grep);
    }
    let specials = special_terms(query);
    let query = normalize(query);
    let literal = query.trim();
    // 検索の対象（LEX-03）: BM25 は「見出し階層パス + 本文」。grep は、これに文書パス（ファイル名を含む）を加える。
    // パスを BM25 の対象にしないのは、ディレクトリ名や拡張子（`md`、`design` など）が
    // ほぼ全チャンクに一致して、BM25 に雑音が入るため。
    let bodies: Vec<_> = chunks
        .iter()
        .map(|chunk| normalize(&format!("{}\n{}", chunk.heading_path, chunk.text)))
        .collect();
    let paths: Vec<_> = chunks.iter().map(|chunk| normalize(&chunk.path)).collect();
    // mode=grep は質問文全体を探す（呼び出し側が grep を選んだ場合）。
    // all / rerank は、質問から検出した特殊な語（SPC-01）と、呼び出し側（AI）が literals に
    // 追加指定した語だけを探す。一般語を自動で grep すると、ほぼ全チャンクが一致して
    // 候補が膨らむだけだからである（SPC-02）。
    if need_grep {
        let targets: Vec<String> = if mode == Mode::Grep {
            vec![literal.to_owned()]
        } else {
            // 自動で検出した語は、一致するチャンクが多すぎれば、grep の対象から外す。
            // その語は、このコーパスでは一般語と同じで、grep するとほぼ全チャンクが
            // 候補になるだけである（SPC-02）。BM25 は、よく出る語に低い点を付けて扱う。
            // 呼び出し側が literals に指定した語は、この制限を受けず、必ず探す。
            let cap = (top * AUTO_GREP_CHUNKS_PER_TOP).max(AUTO_GREP_MIN_CHUNKS);
            let mut targets: Vec<String> = specials
                .into_iter()
                .filter(|word| {
                    bodies
                        .iter()
                        .zip(&paths)
                        .filter(|(body, path)| {
                            body.contains(word.as_str()) || path.contains(word.as_str())
                        })
                        .count()
                        <= cap
                })
                .collect();
            for item in literals {
                let item = normalize(item).trim().to_owned();
                if !targets.contains(&item) {
                    targets.push(item);
                }
            }
            targets
        };
        for target in targets.iter().filter(|target| !target.is_empty()) {
            for ((score, body), path) in grep.iter_mut().zip(&bodies).zip(&paths) {
                *score += (body.matches(target.as_str()).count()
                    + path.matches(target.as_str()).count()) as f64;
            }
        }
    }
    if need_lex {
        let terms = lex_terms(&query);
        let terms: Vec<_> = terms.iter().map(String::as_str).collect();
        if terms.is_empty() {
            return (lex, grep);
        }
        let ids: Vec<_> = ID.find_iter(&query).map(|item| item.as_str()).collect();
        let lengths: Vec<_> = bodies.iter().map(|body| body.chars().count()).collect();
        let count = chunks.len() as f64;
        let avg = (lengths.iter().sum::<usize>() as f64 / count).max(f64::MIN_POSITIVE);
        let mut idf = HashMap::new();
        for &term in &terms {
            idf.entry(term).or_insert_with(|| {
                let df = bodies.iter().filter(|body| body.contains(term)).count() as f64;
                ((count - df + 0.5) / (df + 0.5) + 1.0).ln()
            });
        }
        for ((score, body), length) in lex.iter_mut().zip(&bodies).zip(lengths) {
            for &term in &terms {
                let tf = body.matches(term).count() as f64;
                if tf > 0.0 {
                    let normalized_tf =
                        tf * (k1 + 1.0) / (tf + k1 * (1.0 - b + b * length as f64 / avg));
                    *score += idf[term] * normalized_tf;
                }
            }
            *score += ids.iter().filter(|&&id| body.contains(id)).count() as f64 * 10.0;
            if body.contains(&query) {
                *score += 2.0;
            }
        }
    }
    (lex, grep)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn terms(query: &str) -> Vec<String> {
        lex_terms(&normalize(query))
    }

    fn chunk(path: &str, text: &str) -> Chunk {
        Chunk {
            path: path.to_owned(),
            heading_path: String::new(),
            text: text.to_owned(),
            vector: Vec::new(),
            series_keys: None,
        }
    }

    // LEX-01: 日本語の文章は、隣り合う 2 文字の語に分かれる。
    #[test]
    fn japanese_sentence_is_split_into_bigrams() {
        let terms = terms("名刺の登録方法");
        for expected in ["名刺", "刺の", "の登", "登録", "録方", "方法"] {
            assert!(
                terms.contains(&expected.to_owned()),
                "{expected} がない: {terms:?}"
            );
        }
        assert!(!terms.contains(&"名刺の登録方法".to_owned()));
    }

    // LEX-01: ASCII の ID・英数字は、日本語が続いても独立した語になる。
    #[test]
    fn ascii_ids_stay_whole_next_to_japanese() {
        let terms = terms("APP-001の要件とdocdb_client.pyの使い方");
        for expected in ["app-001", "docdb_client", "py", "要件", "使い", "い方"] {
            assert!(
                terms.contains(&expected.to_owned()),
                "{expected} がない: {terms:?}"
            );
        }
    }

    // LEX-01: 2 文字以下の区間はそのまま 1 語。句読点は語の区切りになり、語に含まれない。
    #[test]
    fn short_runs_are_kept_and_punctuation_breaks_runs() {
        assert_eq!(terms("猫"), vec!["猫"]);
        assert_eq!(terms("名刺"), vec!["名刺"]);
        let terms = terms("名刺、登録。");
        assert_eq!(terms, vec!["名刺", "登録"]);
    }

    // LEX-01: 同じ語は 1 つにまとめる（質問の中の繰り返しで点数が膨らまない）。
    #[test]
    fn repeated_terms_are_counted_once() {
        assert_eq!(terms("登録登録登録"), vec!["登録", "録登"]);
    }

    // ALL-01: チャンクの上位 top 件に加えて、文書の順位が上位 top 件に入る文書は、最良のチャンクを含める。
    #[test]
    fn pool_keeps_best_chunk_of_each_top_document() {
        // 文書 a が上位を占め、文書 b・c は 4 番目以降。
        let chunks = vec![
            chunk("a", "1"),
            chunk("a", "2"),
            chunk("a", "3"),
            chunk("b", "4"),
            chunk("b", "5"),
            chunk("c", "6"),
            chunk("d", "7"),
        ];
        let order: Vec<usize> = (0..chunks.len()).collect();
        // top=2: チャンク順位の上位 2 件（0, 1）と、文書順位の上位 2 文書（a, b）の最良チャンク（0, 3）。
        assert_eq!(pool(&order, &chunks, 2), vec![0, 1, 3]);
        // top=3: チャンク上位 3 件（0, 1, 2）と、文書 a・b・c の最良チャンク（0, 3, 5）。
        assert_eq!(pool(&order, &chunks, 3), vec![0, 1, 2, 3, 5]);
    }

    // ALL-01: 文書が top 件に満たなければ、すべてのチャンクが対象。空の順位は空。
    #[test]
    fn pool_handles_short_and_empty_rankings() {
        let chunks = vec![chunk("a", "1"), chunk("a", "2")];
        assert_eq!(pool(&[0, 1], &chunks, 10), vec![0, 1]);
        assert!(pool(&[], &chunks, 10).is_empty());
    }

    // SPC-01 / SPC-02: 特殊な語（ID・ファイル名・snake_case・ハイフン複合語・CamelCase）だけを取り出す。
    #[test]
    fn special_terms_detect_special_words_but_not_general_ones() {
        let found = special_terms(
            "BL-017 の仕様と design_token.md と StreamManager と rust/search.rs と doc-db と max_chunk_size と iPhone を CSV コンテナ e.g. v0.5.0 について",
        );
        for expected in [
            "bl-017",
            "design_token.md",
            "streammanager",
            "rust/search.rs",
            "doc-db",
            "max_chunk_size",
            "iphone",
        ] {
            assert!(
                found.contains(&expected.to_owned()),
                "{expected} がない: {found:?}"
            );
        }
        for general in ["csv", "コンテナ", "e.g", "v0.5.0", "について"] {
            assert!(
                !found.contains(&general.to_owned()),
                "{general} は一般語: {found:?}"
            );
        }
        assert_eq!(
            special_terms("名刺の登録方法について教えて"),
            Vec::<String>::new()
        );
    }
}
