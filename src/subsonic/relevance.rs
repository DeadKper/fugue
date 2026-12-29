//! Search3 relevance ranking: Damerau-Levenshtein similarity, per-field text
//! scoring, reciprocal-rank fusion. Constants and semantics come from
//! `config::ResolvedScoring` (see docs/specs/2026-12-29-fugue-search-ranking.md
//! in the stacks repo for the design contract).

use crate::config::{ResolvedScoring, ScoringConfig};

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
/// Initialism rule: a short query token whose folded letters appear in
/// order inside the word matches at 0.9 (fuzzy_mult scale) — `fbk` ⊑
/// `fubuki`. Gated by a minimum length so 1-char tokens never initialism-
/// match (they'd subsequence-match almost anything).
pub fn token_similarity(query_token: &str, word: &str) -> f64 {
    token_pair_score(query_token, word, 1.0)
}

/// Final pair similarity at a given fuzzy discount: exact → 1.0, initialism
/// (letters-in-order subsequence, min-chars gated) → fuzzy_mult × 1.0
/// exactly once — no further discount downstream; everything else →
/// Damerau ratio × fuzzy_mult.
pub fn token_pair_score(query_token: &str, word: &str, fuzzy_mult: f64) -> f64 {
    let (q, w) = (fold(query_token), fold(word));
    if q == w {
        return 1.0;
    }
    let q_letters: Vec<char> = q.chars().filter(|c| c.is_alphanumeric()).collect();
    if q_letters.len() >= INITIALISM_MIN_CHARS && q_letters.len() < w.chars().count() {
        let mut wi = w.chars().peekable();
        let mut matched = 0usize;
        for &qc in &q_letters {
            while let Some(&wc) = wi.peek() {
                wi.next();
                if wc == qc {
                    matched += 1;
                    break;
                }
            }
        }
        if matched == q_letters.len() {
            return fuzzy_mult;
        }
    }
    damerau_ratio(&q, &w) * fuzzy_mult
}

const INITIALISM_MIN_CHARS: usize = 2;
const INITIALISM_SCORE: f64 = 0.9;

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
    let artist_score = field_score_with_floor(
        artist,
        query_tokens,
        scoring.artist_mult,
        scoring,
        scoring.artist_floor,
    );
    let album_score = field_score(album, query_tokens, scoring.album_mult, scoring);
    // Self-titled albums (album ≈ title, either direction) contribute no
    // NEW evidence: zero the album's contribution so a same-named album
    // does not double-count against the same song on a differently-named
    // album ("Demon Days"). Symmetric: fires when the shorter token list
    // prefix-matches the longer one from the start — title ⊆ album (song
    // on album "feel good inc (slowed + reverb)") AND title ⊇ album (song
    // "Feel Good Inc (feat. Ether) (Remix)" on album "Feel Good Inc (feat.
    // Ether)") both escape the double-count.
    let self_titled = {
        let title_tokens = tokenize(title);
        let album_tokens = tokenize(album);
        let (short, long) = if title_tokens.len() <= album_tokens.len() {
            (&title_tokens[..], &album_tokens[..])
        } else {
            (&album_tokens[..], &title_tokens[..])
        };
        !short.is_empty()
            && !long.is_empty()
            && short
                .iter()
                .zip(long.iter())
                .all(|(t, a)| token_similarity(t, a) >= scoring.similarity_floor)
    };
    let album_effective = if self_titled { 0.0 } else { album_score };
    title_score + artist_score + album_effective
}

fn field_score(field: &str, query_tokens: &[String], mult: f64, scoring: &ResolvedScoring) -> f64 {
    field_score_with_floor(field, query_tokens, mult, scoring, scoring.similarity_floor)
}

/// Pair-based field scoring: every (query-token, field-word) candidate pair
/// with `sim >= floor` scores `sim × position_penalty^|i − j|` — matched
/// pairs are consumed greedily (each token and each word used at most
/// once), sorted by score desc, and the top `pair_cap_per_field` sum × mult.
/// `floor` gates the RAW pair similarity before fuzzy_mult: an initialism
/// or fuzzy pair whose raw similarity passed the floor enters the sum
/// discounted by `fuzzy_mult` exactly once.
fn field_score_with_floor(
    field: &str,
    query_tokens: &[String],
    mult: f64,
    scoring: &ResolvedScoring,
    floor: f64,
) -> f64 {
    if field.is_empty() {
        return 0.0;
    }
    let words = tokenize(field);
    if words.is_empty() || query_tokens.is_empty() {
        return 0.0;
    }
    let mut pairs: Vec<f64> = Vec::new();
    for (i, qt) in query_tokens.iter().enumerate() {
        for (j, w) in words.iter().enumerate() {
            let raw = token_similarity(qt, w);
            if raw >= floor {
                let discounted = if raw >= 1.0 {
                    1.0
                } else {
                    raw * scoring.fuzzy_mult
                };
                let positional =
                    discounted * scoring.position_penalty.powi((i as i32 - j as i32).abs());
                pairs.push(positional);
            }
        }
    }
    if pairs.is_empty() {
        return 0.0;
    }
    pairs.sort_by(|a, b| b.total_cmp(a));
    // Greedy consuming: walk the sorted pair list; a pair is usable only if
    // neither its query token nor its field word is already consumed.
    let mut used_tokens = vec![false; query_tokens.len()];
    let mut used_words = vec![false; words.len()];
    let mut sum = 0.0f64;
    let mut taken = 0usize;
    // Re-walk WITH indices to enforce consumption (pairs carry their i/j).
    let mut candidates: Vec<(f64, usize, usize)> = Vec::new();
    for (i, qt) in query_tokens.iter().enumerate() {
        for (j, w) in words.iter().enumerate() {
            let raw = token_pair_score(qt, w, scoring.fuzzy_mult);
            // Floor gates the RAW similarity (before fuzzy discount):
            // recompute the undiscounted value for the gate.
            let raw_undiscounted = token_similarity(qt, w);
            if raw_undiscounted >= floor {
                let positional = raw * scoring.position_penalty.powi((i as i32 - j as i32).abs());
                candidates.push((positional, i, j));
            }
        }
    }
    candidates.sort_by(|a, b| b.0.total_cmp(&a.0));
    for (score, i, j) in candidates {
        if taken >= scoring.pair_cap_per_field {
            break;
        }
        if used_tokens[i] || used_words[j] {
            continue;
        }
        used_tokens[i] = true;
        used_words[j] = true;
        sum += score;
        taken += 1;
    }
    sum * mult
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- pair-based matching (plan 2026-12-30 Step 2) ----

    fn default_scoring() -> ResolvedScoring {
        ScoringConfig::default().resolve()
    }

    #[test]
    fn initialism_matches_in_order_at_fuzzy_scale() {
        let s = default_scoring();
        assert_eq!(
            token_pair_score("fbk", "fubuki", s.fuzzy_mult),
            0.9,
            "fbk ⊑ fubuki letters-in-order → fuzzy_mult, applied once"
        );
        assert_eq!(
            token_pair_score("fb", "fubuki", s.fuzzy_mult),
            0.9,
            "2-char initialism ok"
        );
        assert_eq!(
            token_pair_score("f", "fubuki", s.fuzzy_mult),
            damerau_ratio("f", "fubuki") * s.fuzzy_mult,
            "1-char token does not initialism-match; distance ratio discounted"
        );
    }

    #[test]
    fn consuming_marks_words_once() {
        let s = default_scoring();
        // "feel feel" vs "feel good inc": only ONE feel word exists —
        // the second query token must NOT reuse it (pairs go 1 each).
        let one_feel = field_score("feel good inc", &["feel".into(), "feel".into()], 1.0, &s);
        assert_eq!(one_feel, 1.0, "single word consumed once: one pair at 1.0");
    }

    #[test]
    fn positional_order_decays_pair_score() {
        let s = default_scoring();
        // "inc good feel" vs "feel good inc": 3 consuming pairs, but only
        // good↔good is positional (|i-j|=0); the other two are |i-j|=2.
        let reversed = field_score(
            "feel good inc",
            &["inc".into(), "good".into(), "feel".into()],
            1.0,
            &s,
        );
        let expected = 1.0 + 2.0 * 0.85f64.powi(2);
        assert!(
            (reversed - expected).abs() < 1e-9,
            "1·0.85⁰ + 2·0.85² = {expected}, got {reversed}"
        );
        // penalty 1.0 disables the positional decay: all three pairs at 1.0.
        let s1 = ResolvedScoring {
            position_penalty: 1.0,
            ..s
        };
        let flat = field_score(
            "feel good inc",
            &["inc".into(), "good".into(), "feel".into()],
            1.0,
            &s1,
        );
        assert_eq!(flat, 3.0, "penalty 1.0 → exact triple scores 3.0");
        // forward order stays exactly 3.0.
        let forward = field_score(
            "feel good inc",
            &["feel".into(), "good".into(), "inc".into()],
            1.0,
            &s,
        );
        assert_eq!(forward, 3.0);
    }

    #[test]
    fn distant_token_match_loses_to_positional() {
        let s = default_scoring();
        // "feel good inc" vs "free to feel": feel matches at |i-j|=2 only.
        let far = field_score(
            "free to feel",
            &["feel".into(), "good".into(), "inc".into()],
            1.0,
            &s,
        );
        assert!(
            far < 3.0,
            "non-positional partial match must score below an exact triple: {far}"
        );
    }

    #[test]
    fn exact_triple_regression() {
        let s = default_scoring();
        let exact = field_score(
            "feel good inc",
            &["feel".into(), "good".into(), "inc".into()],
            1.0,
            &s,
        );
        assert_eq!(exact, 3.0, "positional exact triples still score 3.0");
    }

    #[test]
    fn artist_floor_rejects_dist_one_coincidences() {
        let s = default_scoring();
        let q = tokenize("good code");
        // "Y.C Tha Code" vs query token `good`: OSA 0.75 — dist-1 coincidence
        // that passes the 0.5 base floor but must NOT count as an artist
        // match under the 0.85 artist floor. `code` exact still does.
        let score = text_score("", "Y.C Tha Code", "", &q, &s);
        // Exact pair: token i=1 ↔ word j=3 → position decay 0.85² × mult 0.8.
        // The KEY assertion: good↔code (0.75 OSA) is rejected by the artist
        // floor — without it the score would be ≥ 0.578 + 0.5·0.9·0.8.
        assert!((score - 0.578).abs() < 1e-3, "got {score}");
    }

    #[test]
    fn title_superset_album_zeroes_album_bonus() {
        // RED for Step 3a: the phantom direction — title carries extra paren
        // tokens while the album is the clean name ("Feel Good Inc (feat.
        // Ether) (Remix)" on album "Feel Good Inc (feat. Ether)"). The
        // album repeating the title is no NEW evidence either way.
        let s = default_scoring();
        let q = tokenize("feel good inc");
        let score = text_score(
            "Feel Good Inc (feat. Ether) (Remix)",
            "",
            "Feel Good Inc (feat. Ether)",
            &q,
            &s,
        );
        // title contributes 3.0; album must contribute 0 (clean-named album
        // "Demon Days" scores the same as the self-named one).
        let clean = text_score(
            "Feel Good Inc (feat. Ether) (Remix)",
            "",
            "Demon Days",
            &q,
            &s,
        );
        assert_eq!(
            score, clean,
            "self-named album must not beat a differently-named album: {score} vs {clean}"
        );
    }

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
        // clint exact (1.0) + eastwod: its letters appear in order inside
        // "eastwood" → initialism rule fires at 0.9 (subsequence beats the
        // 0.875 Damerau; fuzzy_mult applied once) = 1.9
        let score = text_score("Clint Eastwood", "", "", &q, &s);
        assert!((score - 1.9).abs() < 1e-9, "got {score}");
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
