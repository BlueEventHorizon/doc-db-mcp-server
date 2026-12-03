use anyhow::{Result, ensure};
use sha2::{Digest, Sha256};

/// 文字列の SHA-256 を、小文字の 16 進数で返す。文書の内容ハッシュ（DIF-02）と、チャンクの内容ハッシュ（SRC-03）に使う。
pub fn sha256_hex(text: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut hash = String::with_capacity(64);
    for byte in Sha256::digest(text.as_bytes()) {
        hash.push(char::from(HEX[usize::from(byte >> 4)]));
        hash.push(char::from(HEX[usize::from(byte & 15)]));
    }
    hash
}

pub struct Chunk {
    pub heading_path: String,
    pub text: String,
    pub embed_text: String,
}

pub fn split(content: &str, max_chars: usize) -> Result<Vec<Chunk>> {
    ensure!(max_chars > 0, "チャンクの最大文字数が不正です");
    let mut chunks = Vec::new();
    let mut lines = Vec::new();
    let mut headings = Vec::new();
    let mut previous_prose = String::new();
    // コードブロックの囲み（フェンス）の中の行は、`#` で始まっても、見出しにしない（CHK-01）。
    let mut fence: Option<(char, usize)> = None;
    for line in content.lines() {
        ensure!(line.len() < 64 * 1024, "文書に長すぎる行があります");
        if let Some(open) = fence {
            if closes_fence(line, open) {
                fence = None;
            }
        } else if let Some(open) = opens_fence(line) {
            fence = Some(open);
        } else if let Some((level, title)) = heading(line) {
            append_section(
                &mut chunks,
                &lines.join("\n"),
                &headings,
                max_chars,
                &mut previous_prose,
            );
            lines.clear();
            headings.retain(|(existing, _)| *existing < level);
            headings.push((level, title));
        }
        lines.push(line);
    }
    append_section(
        &mut chunks,
        &lines.join("\n"),
        &headings,
        max_chars,
        &mut previous_prose,
    );
    if chunks.is_empty() {
        chunks.push(Chunk {
            heading_path: String::new(),
            text: content.trim_end_matches('\n').to_owned(),
            embed_text: content.trim_end_matches('\n').to_owned(),
        });
    }
    Ok(chunks)
}

/// 行頭（先頭の空白は 3 つまで）の、同じ文字（` か ~）の並びを調べる。
/// 戻り値は、（文字, 並びの長さ, 並びの後ろの文字列）。3 個未満なら `None`。
fn fence_run(line: &str) -> Option<(char, usize, &str)> {
    let rest = line.trim_start_matches(' ');
    if line.len() - rest.len() > 3 {
        return None;
    }
    let marker = rest.chars().next().filter(|c| matches!(c, '`' | '~'))?;
    let length = rest.chars().take_while(|c| *c == marker).count();
    (length >= 3).then(|| (marker, length, &rest[length..]))
}

/// コードブロックの開き（CommonMark）。バッククォートの開きの後ろ（info string）に、バッククォートがあれば、開きではない。
fn opens_fence(line: &str) -> Option<(char, usize)> {
    let (marker, length, after) = fence_run(line)?;
    (marker != '`' || !after.contains('`')).then_some((marker, length))
}

/// コードブロックの閉じ（CommonMark）: 開きと同じ文字で、開き以上の長さの並びだけの行。
fn closes_fence(line: &str, (marker, length): (char, usize)) -> bool {
    fence_run(line).is_some_and(|(found, run, after)| {
        found == marker && run >= length && after.trim().is_empty()
    })
}

fn heading(line: &str) -> Option<(usize, &str)> {
    let rest = line.trim_start_matches('#');
    let level = line.len() - rest.len();
    if (1..=6).contains(&level) && (rest.is_empty() || rest.starts_with([' ', '\t'])) {
        Some((level, rest.trim()))
    } else {
        None
    }
}

fn append_section(
    chunks: &mut Vec<Chunk>,
    text: &str,
    headings: &[(usize, &str)],
    max_chars: usize,
    previous_prose: &mut String,
) {
    let text = text.trim_end_matches('\n');
    if text.is_empty() {
        return;
    }
    let heading_path = headings
        .iter()
        .map(|(_, title)| *title)
        .collect::<Vec<_>>()
        .join(" > ");
    let count = text.chars().count();
    let part_size = count.div_ceil(count.div_ceil(max_chars));
    let boundaries = text
        .char_indices()
        .step_by(part_size)
        .map(|(index, _)| index);
    let ends = boundaries
        .clone()
        .skip(1)
        .chain(std::iter::once(text.len()));
    for (start, end) in boundaries.zip(ends) {
        let part = &text[start..end];
        let prose = part
            .split('\n')
            .filter(|line| !line.starts_with('#'))
            .collect::<Vec<_>>()
            .join("\n");
        let mut prose = prose.trim();
        if prose.chars().count() >= 50 {
            previous_prose.clear();
            previous_prose.push_str(prose);
        } else if !previous_prose.is_empty() {
            prose = previous_prose;
        }
        let embed_text = match (heading_path.is_empty(), prose.is_empty()) {
            (false, false) => format!("{heading_path}\n\n{prose}"),
            (false, true) => heading_path.clone(),
            (true, false) => prose.to_owned(),
            (true, true) => part.to_owned(),
        };
        chunks.push(Chunk {
            heading_path: heading_path.clone(),
            text: part.to_owned(),
            embed_text,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // CHK-01 / CHK-03
    #[test]
    fn unicode_split_and_heading_context() {
        let chunks = split("# 見出し\n## 詳細\nあいうえお", 6).unwrap();
        assert_eq!(chunks[0].heading_path, "見出し");
        assert_eq!(chunks[1].heading_path, "見出し > 詳細");
        assert!(chunks.iter().all(|chunk| chunk.text.chars().count() <= 6));
        assert_eq!(
            chunks[1..]
                .iter()
                .map(|chunk| chunk.text.as_str())
                .collect::<String>(),
            "## 詳細\nあいうえお"
        );
    }

    /// CHK-02: 見出しを持たない文書は、文書全体を 1 チャンクとして扱う（見出し階層パスは空）。
    #[test]
    fn document_without_headings_is_one_chunk() {
        let content = "見出しのない文書\n2 行目\n\n3 行目\n";
        let chunks = split(content, 1500).unwrap();
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].heading_path, "");
        assert_eq!(chunks[0].text, "見出しのない文書\n2 行目\n\n3 行目");
        // `#` で始まっても、見出しでない行（`#タグ`、7 個以上の `#`）は、見出しにならない。
        let chunks = split("#タグ だけ\n####### 七つ\n本文", 1500).unwrap();
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].heading_path, "");
    }

    fn paths(chunks: &[Chunk]) -> Vec<&str> {
        chunks
            .iter()
            .map(|chunk| chunk.heading_path.as_str())
            .collect()
    }

    /// CHK-01: ``` で囲まれたコードブロックの中の、`#` で始まる行は、見出しにならない（本文のまま）。
    /// フェンスの前後の見出しは、従来どおり。
    #[test]
    fn hash_line_inside_backtick_fence_is_not_a_heading() {
        let content = "# 手順\n\n```sh\n# コメント\nls\n```\n\n## 次\n本文";
        let chunks = split(content, 1500).unwrap();
        assert_eq!(paths(&chunks), ["手順", "手順 > 次"]);
        assert!(chunks[0].text.contains("# コメント\nls"));
        assert!(chunks[1].text.starts_with("## 次"));
    }

    /// CHK-01: ~~~ で囲まれたコードブロックも、同じ。
    #[test]
    fn hash_line_inside_tilde_fence_is_not_a_heading() {
        let content = "# 手順\n~~~\n# コメント\n~~~\n## 次\n本文";
        let chunks = split(content, 1500).unwrap();
        assert_eq!(paths(&chunks), ["手順", "手順 > 次"]);
        assert!(chunks[0].text.contains("# コメント"));
    }

    /// CHK-01: 閉じは、同じ文字で、開き以上の長さの並びだけの行。4 個の開きの中の 3 個は、閉じではない。
    /// 別の文字（~~~）も、閉じではない。
    #[test]
    fn fence_closes_only_with_same_character_and_enough_length() {
        let nested = "````md\n```\n# x\n```\n# y\n````\n# 外\n本文";
        let chunks = split(nested, 1500).unwrap();
        // 先頭のチャンクは見出しの前（コードブロック全体）、2 つ目が「外」。
        assert_eq!(paths(&chunks), ["", "外"]);
        assert!(chunks[0].text.contains("# x") && chunks[0].text.contains("# y"));

        let mixed = "```\n# a\n~~~\n# b\n```\n# 本物\n本文";
        let chunks = split(mixed, 1500).unwrap();
        assert_eq!(paths(&chunks), ["", "本物"]);
        assert!(chunks[0].text.contains("# a") && chunks[0].text.contains("# b"));
    }

    /// CHK-01: 閉じの無いフェンスは、文書の終わりまでがコードブロック。
    #[test]
    fn unclosed_fence_runs_to_the_end_of_the_document() {
        let chunks = split("# A\n```\n# B\n## C\n本文", 1500).unwrap();
        assert_eq!(paths(&chunks), ["A"]);
        assert!(chunks[0].text.contains("# B\n## C"));
    }

    /// CHK-01: フェンスの中の行で、見出し階層パスが汚れない。
    #[test]
    fn heading_path_is_not_polluted_by_lines_inside_a_fence() {
        let content = "# 親\n## 子\n```\n# 偽見出し\n### 偽の子\n```\n本文\n## 弟\n末尾";
        let chunks = split(content, 1500).unwrap();
        // 「# 親」だけの行も、1 つのチャンク（見出し階層パス「親」）になる。
        assert_eq!(paths(&chunks), ["親", "親 > 子", "親 > 弟"]);
        assert!(chunks[1].text.contains("# 偽見出し\n### 偽の子"));
        assert!(
            chunks
                .iter()
                .all(|chunk| !chunk.heading_path.contains("偽"))
        );
    }

    /// CHK-01: 開きは、行頭（先頭の空白は 3 つまで）の 3 個以上の ` か ~。4 つ以上の空白は、コードブロックの開きではない
    /// （その行の `#` は、行頭でないので、元から見出しではない）。バッククォートの開きの後ろ（info string）に
    /// バッククォートがあれば、開きではない。
    #[test]
    fn fence_opening_follows_commonmark_rules() {
        let indented = "   ```\n# 中\n   ```\n# 外\n本文";
        assert_eq!(
            paths(&split(indented, 1500).unwrap()),
            ["", "外"],
            "空白 3 つまでの開きは、フェンス"
        );
        let too_indented = "    ```\n# 見出し\n本文";
        assert_eq!(
            paths(&split(too_indented, 1500).unwrap()),
            ["", "見出し"],
            "空白 4 つの行は、フェンスの開きではない"
        );
        let info_with_backtick = "``` a`b\n# 見出し\n本文";
        assert_eq!(
            paths(&split(info_with_backtick, 1500).unwrap()),
            ["", "見出し"],
            "info string にバッククォートがあれば、開きではない"
        );
    }
}
