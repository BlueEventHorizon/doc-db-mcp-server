use anyhow::Result;
use regex::Regex;
use serde::Serialize;
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock},
};
use unicode_normalization::UnicodeNormalization;

use crate::{config, network::Inference, store::Chunk};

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
    /// 文書の識別子（FID-01）。`path` は、同じ値を返す、互換のための別名。
    file_id: String,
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
    /// 使った provider（PRV-07。`openai` / `local`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<&'static str>,
}

/// 検索の条件（質問・モード・件数・呼び出し側が追加した語・縮退の指定）。
pub struct Query {
    pub text: String,
    pub mode: Mode,
    pub top: usize,
    pub literals: Vec<String>,
    pub lexical_fallback: bool,
}

pub async fn run(
    chunks: Vec<Chunk>,
    request: Query,
    cfg: &config::Bm25,
    api: &Inference,
) -> Result<SearchResult> {
    let Query {
        text: query,
        mode,
        top,
        literals,
        lexical_fallback,
    } = request;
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
            Ok::<_, anyhow::Error>(Some(api.embed_query(&query).await?))
        } else {
            Ok(None)
        }
    };
    let (lexical, embedding) = tokio::join!(lexical, embedding);
    let (lex, grep) = lexical?;
    // QRY-DEG-01: 呼び出し側が lexical_fallback を指定したときだけ、all / rerank は、質問の Embedding に
    // 失敗しても、エラーにせず、lex と grep だけで候補を返す（取りこぼしを避ける）。品質の低下は warnings で知らせる。
    // 既定は従来どおりエラー（EMBEDDING_FAILED）。doc-link のように、このエラーで別の検索へ切り替える
    // 呼び出し側が、OpenAI の失敗を見落とさないため。emb / hybrid は、指定によらずエラーにする。
    let mut warnings = Vec::new();
    let embedding = match embedding {
        Ok(vector) => vector,
        Err(error) if lexical_fallback && matches!(mode, Mode::All | Mode::Rerank) => {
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
        // 有効な類似度（0 や負も含む）と、未取得の Embedding を区別する。
        let mut ranked = rank(&emb, false);
        ranked.retain(|&i| !chunks[i].vector.is_empty());
        ranked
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
                rank(&rrf, true)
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
                warnings.extend(outcome.warnings.iter().cloned());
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
                        "rerank dropped_ids=[{}] ({} dropped; {} of {} candidates had no valid score)",
                        outcome.dropped.join(","),
                        outcome.dropped.len(),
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
                // 原因の連鎖ごと出す（予備の Rerank も失敗したとき、予備の原因を落とさない。RR-402）。
                // 応答本文の要点（伏せ字済みの JSON `error.*`）があれば添える。原因を呼び出し側へ届ける（DES-001 §10.2）。
                let cause = crate::network::api_cause(&error).map(str::to_owned);
                let error = format!("{error:#}");
                tracing::warn!(%error, "Rerank に失敗したため合算した順序を保持します");
                warnings.push(match cause {
                    Some(cause) => {
                        format!("rerank failed, kept merged order: {error}（{cause}）")
                    }
                    None => format!("rerank failed, kept merged order: {error}"),
                });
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
                file_id: chunk.file_id.clone(),
                path: chunk.file_id.clone(),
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
        provider: None,
    })
}

/// 文書単位で拾う文書数の上限（`top_n` がこれより大きくても、この数まで）。
/// 評価セットの測定で、上位 5 件では取りこぼしが残り、7 件で十分な再現率になった。
/// `top_n` が大きい（SKILL の既定は 20）ときに、返す候補が膨らむのを防ぐ。
const POOL_DOCUMENTS_MAX: usize = 7;

/// 1 つの検索方法の順位から、候補にするチャンクを選ぶ（ALL-01）。
/// チャンクの上位 `top` 件に加えて、文書の順位が上位 `top` 件に入る文書は、
/// その文書の最も順位の高いチャンクを候補に含める。
/// チャンクの順位だけで切ると、チャンクを多数持つ文書が上位を占め、
/// 文書順位では上位の他の文書が押し出されて、取りこぼすため。
fn pool(order: &[usize], chunks: &[Chunk], top: usize) -> Vec<usize> {
    let document_limit = top.min(POOL_DOCUMENTS_MAX);
    let mut documents = std::collections::HashSet::new();
    let mut selected = Vec::new();
    for (place, &index) in order.iter().enumerate() {
        let first_of_document = documents.insert(chunks[index].file_id.as_str());
        if place < top || (first_of_document && documents.len() <= document_limit) {
            selected.push(index);
        } else if documents.len() > document_limit {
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

/// カタカナの語とする最小の文字数、漢字の語とする最小の文字数。
const MIN_KATAKANA_CHARS: usize = 3;
const MIN_KANJI_CHARS: usize = 2;

#[derive(Clone, Copy, PartialEq)]
enum Script {
    Katakana,
    Kanji,
    Other,
}

fn script(character: char) -> Script {
    match character {
        '\u{30A1}'..='\u{30FA}' | '\u{30FC}' => Script::Katakana,
        '\u{4E00}'..='\u{9FFF}' | '\u{3005}' => Script::Kanji,
        _ => Script::Other,
    }
}

/// BM25 に使う語を、正規化済みの質問から作る（LEX-01 / LEX-02）。
/// - ASCII の語（ID・英数字）は、そのまま 1 語にする。
/// - 日本語は、字種の切れ目（辞書なしに決められる語の境目）で、カタカナの連続（3 文字以上）と
///   漢字の連続（2 文字以上）を 1 語にする。ひらがな・記号・空白は、語の切れ目で、語にしない。
///   3 文字以上の連続は、加えて隣り合う 2 文字（bi-gram）も語にする（複合語の一部で当たるようにするため）。
/// - 同じ語は 1 つにまとめる。
fn lex_terms(query: &str) -> Vec<String> {
    let mut terms: Vec<String> = Vec::new();
    for token in TOKENS.find_iter(query).map(|item| item.as_str()) {
        if token.is_ascii() {
            terms.push(token.to_owned());
            continue;
        }
        let characters: Vec<char> = token.chars().collect();
        let mut start = 0;
        while start < characters.len() {
            let kind = script(characters[start]);
            let mut end = start;
            while end < characters.len() && script(characters[end]) == kind {
                end += 1;
            }
            let run = &characters[start..end];
            let minimum = match kind {
                Script::Katakana => MIN_KATAKANA_CHARS,
                Script::Kanji => MIN_KANJI_CHARS,
                Script::Other => usize::MAX,
            };
            if run.len() >= minimum {
                terms.push(run.iter().collect());
                if run.len() > 2 {
                    terms.extend(run.windows(2).map(|pair| pair.iter().collect::<String>()));
                }
            }
            start = end;
        }
    }
    let mut seen = std::collections::HashSet::new();
    terms.retain(|term| seen.insert(term.clone()));
    terms
}

static QUOTED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        "「([^」\\n]{2,100})」|『([^』\\n]{2,100})』|\"([^\"\\n]{2,100})\"|",
        "“([^”\\n]{2,100})”|`([^`\\n]{2,100})`"
    ))
    .expect("固定引用符式")
});

/// 質問の中で、引用符（`「」` `『』` `""` `“”` バッククォート）で囲まれた語句を取り出す。
/// 囲まれた語句は、「その語句そのものを探している」という、質問を書いた側の指定である。
/// 返す語句は正規化済み。重複は 1 つにまとめる。
fn quoted_phrases(query: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for captures in QUOTED.captures_iter(query) {
        if let Some(phrase) = captures.iter().skip(1).flatten().next() {
            let phrase = normalize(phrase.as_str())
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            if phrase.chars().count() >= 2 && !found.contains(&phrase) {
                found.push(phrase);
            }
        }
    }
    found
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
/// （`design_token.md`、`rust/search.rs`）、snake_case、ハイフンでつないだ ASCII の複合語、CamelCase、
/// 英字と数字が混在する語（`BM25`・`SHA256`・`utf8`・`v0.5.0`）。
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
        // 英字と数字の混在語（BM25・SHA256・utf8・v2・v0.5.0）。数字だけの語と、数字を含まない英単語は、含まない。
        let mixes_letters_and_digits = word.chars().any(|c| c.is_ascii_alphabetic())
            && word.chars().any(|c| c.is_ascii_digit());
        if is_file
            || mixes_letters_and_digits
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
    let quoted = quoted_phrases(query);
    let query = normalize(query);
    let literal = query.trim();
    // 検索の対象（LEX-03）: BM25 は「見出し階層パス + 本文」。grep は、これに文書パス（ファイル名を含む）を加える。
    // パスを BM25 の対象にしないのは、ディレクトリ名や拡張子（`md`、`design` など）が
    // ほぼ全チャンクに一致して、BM25 に雑音が入るため。
    let bodies: Vec<_> = chunks
        .iter()
        .map(|chunk| normalize(&format!("{}\n{}", chunk.heading_path, chunk.text)))
        .collect();
    // 文書パスは、実ファイルの場所（`local_path`）があればそれ。`file_id` は呼び出し側が付ける識別子で、
    // ファイル名とは限らない（DLID などもありうる）。実ファイルが無い文書（`content`・`url`）は `file_id` を使う。
    let paths: Vec<_> = chunks
        .iter()
        .map(|chunk| normalize(chunk.local_path.as_deref().unwrap_or(&chunk.file_id)))
        .collect();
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
            // 引用符で囲まれた語句と literals は、呼び出し側が「そのものを探す」と明示した語。制限を受けない。
            for item in quoted.into_iter().chain(
                literals
                    .iter()
                    .map(|item| normalize(item).trim().to_owned()),
            ) {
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

    fn chunk(file_id: &str, text: &str) -> Chunk {
        Chunk {
            file_id: file_id.to_owned(),
            heading_path: String::new(),
            text: text.to_owned(),
            vector: Vec::new(),
            series_keys: None,
            record_id: 0,
            local_path: None,
            index: 0,
            hash: None,
            chunk_size: None,
        }
    }

    // LEX-02: 日本語の文章は、字種の切れ目（漢字・カタカナの連続）で語になる。
    // ひらがな（助詞など）は語にならない。3 文字以上の連続は、2 文字の語にも分かれる。
    #[test]
    fn japanese_sentence_is_split_at_script_boundaries() {
        let found = terms("名刺の登録方法について教えて");
        for expected in ["名刺", "登録方法", "登録", "録方", "方法", "教"] {
            if expected == "教" {
                assert!(
                    !found.contains(&expected.to_owned()),
                    "1 文字は語にしない: {found:?}"
                );
            } else {
                assert!(
                    found.contains(&expected.to_owned()),
                    "{expected} がない: {found:?}"
                );
            }
        }
        for noise in ["の登", "刺の", "につ", "いて"] {
            assert!(
                !found.contains(&noise.to_owned()),
                "{noise} は語にしない: {found:?}"
            );
        }
        assert!(!found.contains(&"名刺の登録方法について教えて".to_owned()));
    }

    // LEX-02: カタカナは 3 文字以上の連続が語。複合語（漢字とカタカナ）は字種で切る。
    #[test]
    fn katakana_runs_need_three_characters() {
        let found = terms("ダイヤルパッドのキー表示");
        for expected in [
            "ダイヤルパッド",
            "ダイ",
            "イヤ",
            "ヤル",
            "ルパ",
            "パッ",
            "ッド",
            "表示",
        ] {
            assert!(
                found.contains(&expected.to_owned()),
                "{expected} がない: {found:?}"
            );
        }
        assert!(
            !found.contains(&"キー".to_owned()),
            "カタカナ 2 文字は語にしない: {found:?}"
        );
    }

    // LEX-01: ASCII の ID・英数字は、日本語が続いても独立した語になる。
    #[test]
    fn ascii_ids_stay_whole_next_to_japanese() {
        let found = terms("APP-001の要件とdocdb_client.pyの使い方");
        for expected in ["app-001", "docdb_client", "py", "要件"] {
            assert!(
                found.contains(&expected.to_owned()),
                "{expected} がない: {found:?}"
            );
        }
    }

    // LEX-02: 漢字は 2 文字以上の連続が語。ひらがな・句読点は語の切れ目で、語に含まれない。
    #[test]
    fn short_runs_are_dropped_and_punctuation_breaks_runs() {
        assert_eq!(terms("名刺"), vec!["名刺"]);
        assert_eq!(terms("猫"), Vec::<String>::new());
        assert_eq!(terms("ひらがな"), Vec::<String>::new());
        assert_eq!(terms("名刺、登録。"), vec!["名刺", "登録"]);
    }

    // LEX-02: 同じ語は 1 つにまとめる（質問の中の繰り返しで点数が膨らまない）。
    #[test]
    fn repeated_terms_are_counted_once() {
        assert_eq!(terms("登録登録登録"), vec!["登録登録登録", "登録", "録登"]);
        assert_eq!(terms("登録と登録"), vec!["登録"]);
    }

    // SPC-01: 引用符（「」『』""“”`）で囲まれた語句は、質問を書いた側が「そのものを探す」と指定した語句。
    #[test]
    fn quoted_phrases_are_extracted_from_all_quote_styles() {
        let found = quoted_phrases(
            "「書き写しの誤り」と『強制スイッチ』と \"max size\" と “遅延相互作用” と `config.json` と「あ」を探す",
        );
        for expected in [
            "書き写しの誤り",
            "強制スイッチ",
            "max size",
            "遅延相互作用",
            "config.json",
        ] {
            assert!(
                found.contains(&expected.to_owned()),
                "{expected} がない: {found:?}"
            );
        }
        assert!(
            !found.contains(&"あ".to_owned()),
            "1 文字の語句は対象にしない: {found:?}"
        );
        assert!(quoted_phrases("引用符のない文章").is_empty());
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

    // ALL-01: 文書単位で拾う文書数は、top が大きくても 7 件まで。
    #[test]
    fn pool_caps_documents_at_seven_even_for_large_top() {
        // 文書 a が上位 10 チャンクを占め、その後ろに、文書 b〜m（12 文書）が 1 チャンクずつ続く。
        let mut chunks: Vec<Chunk> = (0..10).map(|_| chunk("a", "x")).collect();
        chunks.extend(('b'..='m').map(|name| chunk(&name.to_string(), "x")));
        let order: Vec<usize> = (0..chunks.len()).collect();
        let selected = pool(&order, &chunks, 10);
        let documents: std::collections::HashSet<_> = selected
            .iter()
            .map(|&index| chunks[index].file_id.as_str())
            .collect();
        // チャンクの上位 10 件（すべて a）+ 文書の順位が 7 位までの b〜g（6 文書）の最良のチャンク。
        assert_eq!(documents.len(), 7, "{documents:?}");
        assert_eq!(selected.len(), 16);
        // top が 3 のときは、文書の上限も 3（a + b + c）。
        assert_eq!(pool(&order, &chunks, 3).len(), 3 + 2);
    }

    // ALL-01: 文書が top 件に満たなければ、すべてのチャンクが対象。空の順位は空。
    #[test]
    fn pool_handles_short_and_empty_rankings() {
        let chunks = vec![chunk("a", "1"), chunk("a", "2")];
        assert_eq!(pool(&[0, 1], &chunks, 10), vec![0, 1]);
        assert!(pool(&[], &chunks, 10).is_empty());
    }

    // SPC-01 / SPC-02: 特殊な語（ID・ファイル名・snake_case・ハイフン複合語・CamelCase・英字と数字の混在語）だけを取り出す。
    #[test]
    fn special_terms_detect_special_words_but_not_general_ones() {
        let found = special_terms(
            "BL-017 の仕様と design_token.md と StreamManager と rust/search.rs と doc-db と max_chunk_size と iPhone を CSV コンテナ e.g. 2026 config について",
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
        // 数字だけの語と、数字を含まない普通の英単語は、一般語。
        for general in ["csv", "コンテナ", "e.g", "2026", "config", "について"] {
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

    // SPC-01: 英字と数字が混在する語（BM25・SHA256・utf8・v2・v0.5.0・OAuth2）は、特殊な語。
    // 数字だけの語（2026・10）と、数字を含まない英単語（CSV・config）は、一般語。
    #[test]
    fn special_terms_include_words_mixing_letters_and_digits() {
        let found = special_terms(
            "BM25 と SHA256 と utf8 と v2 と v0.5.0 と OAuth2 の話。2026 年の 10 件、CSV と config",
        );
        for expected in ["bm25", "sha256", "utf8", "v2", "v0.5.0", "oauth2"] {
            assert!(
                found.contains(&expected.to_owned()),
                "{expected} がない: {found:?}"
            );
        }
        for general in ["2026", "10", "csv", "config"] {
            assert!(
                !found.contains(&general.to_owned()),
                "{general} は一般語: {found:?}"
            );
        }
        // 英字だけ・数字だけの語は、混在語ではない。
        assert!(special_terms("hello world 12345").is_empty());
    }
}
