//! Search3 relevance ranking: Damerau-Levenshtein similarity, per-field text
//! scoring, reciprocal-rank fusion. Constants and semantics come from
//! `config::ResolvedScoring` (see docs/specs/2026-12-29-fugue-search-ranking.md
//! in the stacks repo for the design contract).

use crate::config::ResolvedScoring;

/// Optimal string alignment distance (Damerau-Levenshtein restricted):
/// insertions, deletions, substitutions and transpositions all cost 1.
fn damerau_distance(a: &[u8], b: &[u8]) -> usize {
    let (la, lb) = (a.len(), b.len());
    if la == 0 {
        return lb;
    }
    if lb == 0 {
        return la;
    }
    let mut d = vec![vec![0usize; lb + 1]; la + 1];
    for (i, row) in d.iter_mut().enumerate() {
        row[0] = i;
    }
    for j in 0..=lb {
        d[0][j] = j;
    }
    for i in 1..=la {
        for j in 1..=lb {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut best = (d[i - 1][j] + 1).min(d[i][j - 1] + 1).min(d[i - 1][j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                best = best.min(d[i - 2][j - 2] + 1);
            }
            d[i][j] = best;
        }
    }
    d[la][lb]
}

/// Similarity in 0..1: `1 - dist/max_len`. Both inputs should already be
/// folded by [`tokenize`]/[`token_similarity`].
pub fn damerau_ratio(a: &str, b: &str) -> f64 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let (ba, bb) = (a.as_bytes(), b.as_bytes());
    let dist = damerau_distance(ba, bb);
    1.0 - dist as f64 / ba.len().max(bb.len()) as f64
}

/// Fold a string the same way dedup does (case, accents, `&`→and, leading
/// "the"), so a token matches across spellings backends disagree on.
pub fn fold(s: &str) -> String {
    crate::dedup::matcher::artist_key(s)
}

/// 1.0 when the folded tokens are equal, else the Damerau ratio.
pub fn token_similarity(query_token: &str, word: &str) -> f64 {
    let (q, w) = (fold(query_token), fold(word));
    if q == w {
        return 1.0;
    }
    damerau_ratio(&q, &w)
}

/// Split on whitespace and common separators, then fold each token.
pub fn tokenize(s: &str) -> Vec<String> {
    s.split(|c: char| c.is_whitespace() || matches!(c, '-' | '/' | '.' | ','))
        .filter(|t| !t.is_empty())
        .map(fold)
        .filter(|t| !t.is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eastwod_eastwood_is_0_875() {
        let r = damerau_ratio("eastwod", "eastwood");
        assert!((r - 0.875).abs() < 0.01, "got {r}");
    }

    #[test]
    fn light_ligth_is_0_8() {
        // Damerau: transposition = dist 1 (plain Levenshtein would give 0.6).
        let r = damerau_ratio("light", "ligth");
        assert!((r - 0.8).abs() < 0.01, "got {r}");
    }

    #[test]
    fn identical_words_ratio_1() {
        assert_eq!(damerau_ratio("clint", "clint"), 1.0);
    }

    #[test]
    fn empty_vs_word_0() {
        assert_eq!(damerau_ratio("", "word"), 0.0);
        assert_eq!(damerau_ratio("word", ""), 0.0);
    }

    #[test]
    fn token_similarity_folds_case_and_accents() {
        assert_eq!(token_similarity("Cafe", "café"), 1.0);
        assert_eq!(token_similarity("THE", "the"), 1.0);
    }

    #[test]
    fn tokenize_splits_on_separators_and_folds() {
        let toks = tokenize("Feel Good Inc.");
        assert_eq!(toks, vec!["feel", "good", "inc"]);
        assert_eq!(tokenize("AC/DC"), vec!["ac", "dc"]);
    }
}
