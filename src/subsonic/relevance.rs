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
            let mut best = (d[i - 1][j] + 1)
                .min(d[i][j - 1] + 1)
                .min(d[i - 1][j - 1] + cost);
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

/// Sum of per-field token scores: title × 1.0, artist × artist_mult,
/// album × album_mult. Each query token contributes its best word match per
/// field; only the top `pair_cap_per_field` contributions per field count.
/// Matches below `similarity_floor` don't count; sub-exact matches get the
/// `fuzzy_mult` discount.
pub fn text_score(
    title: &str,
    artist: &str,
    album: &str,
    query_tokens: &[String],
    scoring: &ResolvedScoring,
) -> f64 {
    if query_tokens.is_empty() {
        return 0.0;
    }
    let title_score = field_score(title, query_tokens, scoring.title_mult, scoring);
    let artist_score = field_score(artist, query_tokens, scoring.artist_mult, scoring);
    let album_score = field_score(album, query_tokens, scoring.album_mult, scoring);
    // Self-titled albums (album ≈ title, e.g. "Feel Good Inc" on album
    // "Feel Good Inc (slowed + reverb)") contribute no NEW evidence: zero
    // the album's contribution so a same-named album does not double-count
    // against the same song on a differently-named album ("Demon Days").
    // The album is self-titled when every title token matches positionally
    // inside the album's token list.
    let self_titled = {
        let title_tokens = tokenize(title);
        let album_tokens = tokenize(album);
        !title_tokens.is_empty()
            && !album_tokens.is_empty()
            && title_tokens.len() <= album_tokens.len()
            && title_tokens
                .iter()
                .zip(album_tokens.iter())
                .all(|(t, a)| token_similarity(t, a) >= scoring.similarity_floor)
    };
    let album_effective = if self_titled { 0.0 } else { album_score };
    title_score + artist_score + album_effective
}

fn field_score(field: &str, query_tokens: &[String], mult: f64, scoring: &ResolvedScoring) -> f64 {
    if field.is_empty() {
        return 0.0;
    }
    let words = tokenize(field);
    if words.is_empty() {
        return 0.0;
    }
    let mut contributions: Vec<f64> = Vec::with_capacity(query_tokens.len());
    for qt in query_tokens {
        let best = words
            .iter()
            .map(|w| token_similarity(qt, w))
            .fold(0.0f64, f64::max);
        if best >= scoring.similarity_floor {
            let raw = if best >= 1.0 {
                1.0
            } else {
                best * scoring.fuzzy_mult
            };
            contributions.push(raw);
        }
    }
    contributions.sort_by(|a, b| b.total_cmp(a));
    contributions
        .into_iter()
        .take(scoring.pair_cap_per_field)
        .sum::<f64>()
        * mult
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

    fn scoring() -> ResolvedScoring {
        crate::config::ScoringConfig::default().resolve()
    }

    #[test]
    fn three_token_exact_title_scores_3_0() {
        let s = scoring();
        let q = tokenize("feel good inc");
        let score = text_score("Feel Good Inc.", "", "", &q, &s);
        assert!((score - 3.0).abs() < 1e-9, "got {score}");
    }

    #[test]
    fn fuzzy_title_uses_fuzzy_mult() {
        let s = scoring();
        let q = tokenize("clint eastwod");
        // clint exact (1.0) + eastwod fuzzy (0.875 × 0.9) = 1.7875
        let score = text_score("Clint Eastwood", "", "", &q, &s);
        assert!((score - 1.7875).abs() < 1e-9, "got {score}");
    }

    #[test]
    fn artist_field_uses_artist_mult() {
        let s = scoring();
        let q = tokenize("feel good inc");
        let score = text_score("", "Feel Good Inc.", "", &q, &s);
        assert!((score - 3.0 * 0.8).abs() < 1e-9, "got {score}");
    }

    #[test]
    fn album_field_uses_album_mult() {
        let s = scoring();
        let q = tokenize("feel good inc");
        let score = text_score("", "", "Feel Good Inc.", &q, &s);
        assert!((score - 3.0 * 0.5).abs() < 1e-9, "got {score}");
    }

    #[test]
    fn similarity_floor_zeroes_weak_matches() {
        let s = scoring();
        let q = tokenize("clint");
        // "glint" is sim 0.8 — above floor, counts fuzzy. Use a word with sim < 0.5:
        // "clint" vs "zzzzz" dist 5/5 → 0.0. Versus "print" 0.6 (above floor).
        let score = text_score("print", "", "", &q, &s);
        assert!((score - 0.6 * 0.9).abs() < 1e-9, "got {score}");
        let score2 = text_score("zzzzz", "", "", &q, &s);
        assert_eq!(score2, 0.0);
    }

    #[test]
    fn pair_cap_limits_per_field() {
        let s = scoring();
        let q = tokenize("a b c d e f");
        // Title has 6 exact matches; cap 3 keeps only 3.
        let score = text_score("a b c d e f", "", "", &q, &s);
        assert!((score - 3.0).abs() < 1e-9, "got {score}");
    }

    #[test]
    fn empty_query_zero() {
        let s = scoring();
        let score = text_score("anything", "x", "y", &[], &s);
        assert_eq!(score, 0.0);
    }
}
