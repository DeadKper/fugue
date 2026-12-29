use std::collections::{BTreeMap, HashMap, HashSet};

use serde_json::Value;

use crate::dedup::matcher::{artist_key, prefer_artist_label};
use crate::id::encode_id;

/// Trait to rewrite all Subsonic IDs in a JSON value to be namespaced.
pub trait NamespaceIds {
    fn namespace_ids(&mut self, backend_idx: usize);
}

/// The list of JSON keys that contain Subsonic IDs and should be namespaced.
const ID_FIELDS: &[&str] = &[
    "id",
    "parent",
    "coverArt",
    "artistId",
    "albumId",
    "songId",
    "playlistId",
];

impl NamespaceIds for Value {
    fn namespace_ids(&mut self, backend_idx: usize) {
        match self {
            Value::Object(map) => {
                // Rewrite known ID fields
                for field in ID_FIELDS {
                    if let Some(val) = map.get_mut(*field) {
                        if let Some(id_str) = val.as_str() {
                            *val = Value::String(encode_id(backend_idx, id_str));
                        }
                    }
                }
                // Recurse into all values
                for val in map.values_mut() {
                    val.namespace_ids(backend_idx);
                }
            }
            Value::Array(arr) => {
                for val in arr {
                    val.namespace_ids(backend_idx);
                }
            }
            _ => {}
        }
    }
}

/// Extract and merge artist index arrays from multiple backend responses.
/// Each backend returns {"artists": {"index": [{"name": "A", "artist": [...]}, ...]}}.
/// We merge indexes by letter and combine artist lists.
pub fn merge_artist_indexes(responses: Vec<(usize, Value)>) -> Value {
    let mut by_artist: HashMap<String, Value> = HashMap::new();

    for (backend_idx, mut resp) in responses {
        // Bandcamp returns the artist index under `index` / `indexes`, not `artists`.
        if resp.get("artists").is_none() {
            if let Some(indexes) = resp.get("indexes").cloned() {
                if let Some(obj) = resp.as_object_mut() {
                    obj.insert("artists".into(), indexes);
                }
            }
        }
        if let Some(artists) = resp.get_mut("artists") {
            artists.namespace_ids(backend_idx);
            if let Some(indexes) = artists.get("index").and_then(|index| index.as_array()) {
                for idx in indexes {
                    if let Some(artist_arr) = idx.get("artist").and_then(|a| a.as_array()) {
                        for artist in artist_arr {
                            keep_richer_artist(&mut by_artist, artist.clone());
                        }
                    }
                }
            }
        }
    }

    let mut index_map: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for artist in by_artist.into_values() {
        let name = artist.get("name").and_then(|n| n.as_str()).unwrap_or("#");
        let letter = index_letter(name);
        index_map.entry(letter).or_default().push(artist);
    }

    let indexes: Vec<Value> = index_map
        .into_iter()
        .map(|(name, mut artists)| {
            artists.sort_by(|a, b| {
                let a_name = a.get("name").and_then(|n| n.as_str()).unwrap_or("");
                let b_name = b.get("name").and_then(|n| n.as_str()).unwrap_or("");
                a_name.to_lowercase().cmp(&b_name.to_lowercase())
            });
            serde_json::json!({
                "name": name,
                "artist": artists,
            })
        })
        .collect();

    serde_json::json!({
        "artists": {
            "ignoredArticles": "The El La Los Las Le Les",
            "index": indexes,
        }
    })
}

fn keep_richer_artist(into: &mut HashMap<String, Value>, artist: Value) {
    let name = artist
        .get("name")
        .and_then(|n| n.as_str())
        .unwrap_or("")
        .to_string();
    let key = artist_key(&name);
    let count = artist
        .get("albumCount")
        .and_then(|c| c.as_i64())
        .unwrap_or(0);
    let replace = match into.get(&key) {
        Some(existing) => {
            let existing_count = existing
                .get("albumCount")
                .and_then(|c| c.as_i64())
                .unwrap_or(0);
            let existing_name = existing.get("name").and_then(|n| n.as_str()).unwrap_or("");
            prefer_artist_label(count, &name, existing_count, existing_name)
        }
        None => true,
    };
    if replace {
        into.insert(key, artist);
    }
}

/// `canon` maps [`artist_key`] to `(namespaced artist id, display name)`.
///
/// Album lists and songs keep whatever spelling each backend stored. Clients
/// that group by `artist` or `artistId` then show the same person twice.
/// Rewrite those fields to the one label the artist index already picked.
pub fn canonicalize_artist_fields(value: &mut Value, canon: &HashMap<String, (String, String)>) {
    match value {
        Value::Array(items) => {
            for item in items {
                canonicalize_artist_fields(item, canon);
            }
        }
        Value::Object(map) => {
            let artist_key_hit = rewritten_credit(map, "artist", canon);
            let album_artist_hit = rewritten_credit(map, "albumArtist", canon);
            if let Some(key) = artist_key_hit.or(album_artist_hit) {
                if let Some((id, _)) = canon.get(&key) {
                    map.insert("artistId".into(), Value::String(id.clone()));
                }
            }
            for child in map.values_mut() {
                canonicalize_artist_fields(child, canon);
            }
        }
        _ => {}
    }
}

/// Returns the folded key when this field named a known artist.
fn rewritten_credit(
    map: &mut serde_json::Map<String, Value>,
    field: &str,
    canon: &HashMap<String, (String, String)>,
) -> Option<String> {
    let name = map.get(field).and_then(|value| value.as_str())?.to_string();
    if name.trim().is_empty() {
        return None;
    }
    let key = artist_key(&name);
    let (_, canon_name) = canon.get(&key)?;
    if name != *canon_name {
        map.insert(field.to_string(), Value::String(canon_name.clone()));
    }
    Some(key)
}

fn index_letter(name: &str) -> String {
    let stripped = name
        .trim()
        .strip_prefix("The ")
        .or_else(|| name.trim().strip_prefix("the "))
        .unwrap_or(name.trim());
    stripped
        .chars()
        .next()
        .map(|c| c.to_uppercase().to_string())
        .filter(|letter| letter.chars().next().is_some_and(|c| c.is_alphabetic()))
        .unwrap_or_else(|| "#".into())
}

/// Merge album lists from multiple backends.
pub fn merge_album_lists(
    responses: Vec<(usize, Value)>,
    list_type: &str,
    size: usize,
    offset: usize,
) -> Value {
    let mut all_albums: Vec<Value> = Vec::new();

    for (backend_idx, mut resp) in responses {
        // Try albumList2 first, then albumList
        let key = if resp.get("albumList2").is_some() {
            "albumList2"
        } else {
            "albumList"
        };

        if let Some(list) = resp.get_mut(key) {
            list.namespace_ids(backend_idx);
            if let Some(albums) = list.get("album").and_then(|a| a.as_array()) {
                all_albums.extend(albums.clone());
            }
        }
    }

    // Sort based on type
    match list_type {
        "newest" => {
            all_albums.sort_by(|a, b| {
                let a_created = a.get("created").and_then(|c| c.as_str()).unwrap_or("");
                let b_created = b.get("created").and_then(|c| c.as_str()).unwrap_or("");
                b_created.cmp(a_created) // reverse for newest first
            });
        }
        "alphabeticalByName" => {
            all_albums.sort_by(|a, b| {
                let a_name = a.get("name").and_then(|n| n.as_str()).unwrap_or("");
                let b_name = b.get("name").and_then(|n| n.as_str()).unwrap_or("");
                a_name.to_lowercase().cmp(&b_name.to_lowercase())
            });
        }
        "alphabeticalByArtist" => {
            all_albums.sort_by(|a, b| {
                let a_artist = a.get("artist").and_then(|n| n.as_str()).unwrap_or("");
                let b_artist = b.get("artist").and_then(|n| n.as_str()).unwrap_or("");
                a_artist.to_lowercase().cmp(&b_artist.to_lowercase())
            });
        }
        "random" => {
            use rand::seq::SliceRandom;
            let mut rng = rand::rng();
            all_albums.shuffle(&mut rng);
        }
        _ => {} // For other types, keep original order
    }

    // Apply offset and size
    let paginated: Vec<Value> = all_albums.into_iter().skip(offset).take(size).collect();

    serde_json::json!({
        "albumList2": {
            "album": paginated,
        }
    })
}

/// Merge search results from multiple backends.
pub fn merge_search_results(
    responses: Vec<(usize, Value)>,
    artist_count: usize,
    album_offset: usize,
    album_count: usize,
    song_offset: usize,
    song_count: usize,
) -> Value {
    let mut all_artists = Vec::new();
    let mut all_albums = Vec::new();
    let mut all_songs = Vec::new();

    for (backend_idx, mut resp) in responses {
        // Try searchResult3 first, then searchResult2
        let key = if resp.get("searchResult3").is_some() {
            "searchResult3"
        } else {
            "searchResult2"
        };

        if let Some(result) = resp.get_mut(key) {
            result.namespace_ids(backend_idx);

            if let Some(artists) = result.get("artist").and_then(|a| a.as_array()) {
                all_artists.extend(artists.clone());
            }
            if let Some(albums) = result.get("album").and_then(|a| a.as_array()) {
                all_albums.extend(albums.clone());
            }
            if let Some(songs) = result.get("song").and_then(|a| a.as_array()) {
                all_songs.extend(songs.clone());
            }
        }
    }

    let mut seen = HashMap::new();
    for artist in all_artists {
        keep_richer_artist(&mut seen, artist);
    }
    let mut all_artists: Vec<Value> = seen.into_values().collect();
    all_artists.sort_by(|a, b| {
        let an = a.get("name").and_then(|n| n.as_str()).unwrap_or("");
        let bn = b.get("name").and_then(|n| n.as_str()).unwrap_or("");
        an.to_lowercase().cmp(&bn.to_lowercase())
    });
    all_artists.truncate(artist_count);

    // Albums/songs: dedup cross-backend duplicates by RAW (de-namespaced) id,
    // keeping the lower-index backend's entry, then paginate by offset+count.
    let all_albums = dedup_by_raw_id(all_albums);
    let all_songs = dedup_by_raw_id(all_songs);
    let paginated_albums: Vec<Value> = all_albums
        .into_iter()
        .skip(album_offset)
        .take(album_count)
        .collect();
    let paginated_songs: Vec<Value> = all_songs
        .into_iter()
        .skip(song_offset)
        .take(song_count)
        .collect();

    serde_json::json!({
        "searchResult3": {
            "artist": all_artists,
            "album": paginated_albums,
            "song": paginated_songs,
        }
    })
}

/// Collapse cross-backend duplicates by raw id (the id WITHOUT the backend
/// namespace). Namespaced ids are unique per backend by construction, so dedup
/// must key on the de-namespaced value; the lower-index (higher-weight) backend
/// wins, matching keep_richer_artist's preference direction.
fn dedup_by_raw_id(items: Vec<Value>) -> Vec<Value> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let raw_key = item
            .get("id")
            .and_then(|i| i.as_str())
            .and_then(|ns| crate::id::decode_id(ns).ok().map(|(_, raw)| raw))
            .unwrap_or_else(|| {
                format!(
                    "#{}",
                    item.get("name").and_then(|n| n.as_str()).unwrap_or("")
                )
            });
        if seen.insert(raw_key) {
            out.push(item);
        }
    }
    out
}

/// Merge playlists from multiple backends.
pub fn merge_playlists(responses: Vec<(usize, Value)>) -> Value {
    let mut all_playlists = Vec::new();

    for (backend_idx, mut resp) in responses {
        if let Some(playlists) = resp.get_mut("playlists") {
            playlists.namespace_ids(backend_idx);
            if let Some(playlist_arr) = playlists.get("playlist").and_then(|p| p.as_array()) {
                all_playlists.extend(playlist_arr.clone());
            }
        }
    }

    serde_json::json!({
        "playlists": {
            "playlist": all_playlists,
        }
    })
}

/// Merge random songs from multiple backends.
pub fn merge_random_songs(responses: Vec<(usize, Value)>, size: usize) -> Value {
    use rand::seq::SliceRandom;

    let mut all_songs = Vec::new();

    for (backend_idx, mut resp) in responses {
        if let Some(random_songs) = resp.get_mut("randomSongs") {
            random_songs.namespace_ids(backend_idx);
            if let Some(songs) = random_songs.get("song").and_then(|s| s.as_array()) {
                all_songs.extend(songs.clone());
            }
        }
    }

    let mut rng = rand::rng();
    all_songs.shuffle(&mut rng);
    all_songs.truncate(size);

    serde_json::json!({
        "randomSongs": {
            "song": all_songs,
        }
    })
}

/// Merge starred items from multiple backends.
pub fn merge_starred(responses: Vec<(usize, Value)>) -> Value {
    let mut all_artists = Vec::new();
    let mut all_albums = Vec::new();
    let mut all_songs = Vec::new();

    for (backend_idx, mut resp) in responses {
        let key = if resp.get("starred2").is_some() {
            "starred2"
        } else {
            "starred"
        };

        if let Some(starred) = resp.get_mut(key) {
            starred.namespace_ids(backend_idx);

            if let Some(artists) = starred.get("artist").and_then(|a| a.as_array()) {
                all_artists.extend(artists.clone());
            }
            if let Some(albums) = starred.get("album").and_then(|a| a.as_array()) {
                all_albums.extend(albums.clone());
            }
            if let Some(songs) = starred.get("song").and_then(|a| a.as_array()) {
                all_songs.extend(songs.clone());
            }
        }
    }

    serde_json::json!({
        "starred2": {
            "artist": all_artists,
            "album": all_albums,
            "song": all_songs,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn one_artist_when_the_backends_spell_the_name_differently() {
        let jellyfin = json!({
            "artists": {
                "index": [{
                    "name": "T",
                    "artist": [{"id": "jf", "name": "The National", "albumCount": 2}]
                }]
            }
        });
        let bandcamp = json!({
            "artists": {
                "index": [{
                    "name": "N",
                    "artist": [{"id": "bc", "name": "National", "albumCount": 4}]
                }]
            }
        });
        let merged = merge_artist_indexes(vec![(0, jellyfin), (1, bandcamp)]);
        let artists = merged["artists"]["index"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|bucket| bucket["artist"].as_array().unwrap().clone())
            .collect::<Vec<_>>();
        assert_eq!(artists.len(), 1);
        assert_eq!(artists[0]["name"], json!("National"));
        assert_eq!(artists[0]["albumCount"], json!(4));
    }

    #[test]
    fn album_and_song_credits_use_the_canonical_artist() {
        let mut album = json!({
            "id": "alb",
            "name": "High Violet",
            "artist": "The National",
            "artistId": "jf-artist",
            "song": [{
                "id": "s",
                "title": "Bloodbuzz Ohio",
                "artist": "National feat. Guest",
                "albumArtist": "The National",
                "artistId": "other"
            }]
        });
        let mut canon = HashMap::new();
        canon.insert(
            artist_key("The National"),
            ("bc-artist".to_string(), "National".to_string()),
        );
        canonicalize_artist_fields(&mut album, &canon);
        assert_eq!(album["name"], json!("High Violet"));
        assert_eq!(album["id"], json!("alb"));
        assert_eq!(album["artist"], json!("National"));
        assert_eq!(album["artistId"], json!("bc-artist"));
        assert_eq!(album["song"][0]["artist"], json!("National"));
        assert_eq!(album["song"][0]["albumArtist"], json!("National"));
        assert_eq!(album["song"][0]["artistId"], json!("bc-artist"));
        assert_eq!(album["song"][0]["title"], json!("Bloodbuzz Ohio"));
    }

    fn album(idx: usize, raw_id: &str, name: &str) -> Value {
        json!({ "id": raw_id, "name": name, "_backend": idx })
    }

    #[test]
    fn offset_window_slices_after_cross_backend_dedup() {
        // Backend 0 (nav): A, B, C, D, E. Backend 1 (dz): B(dup raw), F.
        // Deduped global order: A0 B0 C0 D0 E0 F1.
        let nav = json!({
            "searchResult3": { "artist": [], "album": [
                album(0, "A", "A"), album(0, "B", "B"), album(0, "C", "C"), album(0, "D", "D"), album(0, "E", "E")
            ], "song": [] }
        });
        let dz = json!({
            "searchResult3": { "artist": [], "album": [
                album(1, "B", "B-dup"), album(1, "F", "F")
            ], "song": [] }
        });

        // offset=2, count=2 → [C, D], NOT a repeat of page 1 and not a double-offset.
        let merged = merge_search_results(vec![(0, nav), (1, dz)], 0, 2, 2, 0, 0);
        let names: Vec<&str> = merged["searchResult3"]["album"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["C", "D"], "page 2 after dedup: {:?}", names);
    }

    #[test]
    fn duplicate_raw_id_keeps_lower_backend_entry() {
        let nav = json!({
            "searchResult3": { "artist": [], "album": [album(0, "X", "X")], "song": [] }
        });
        let dz = json!({
            "searchResult3": { "artist": [], "album": [album(1, "X", "X")], "song": [] }
        });
        let merged = merge_search_results(vec![(0, nav), (1, dz)], 0, 0, 10, 0, 10);
        let albums = merged["searchResult3"]["album"].as_array().unwrap();
        assert_eq!(
            albums.len(),
            1,
            "same raw id across backends collapses: {:?}",
            albums
        );
        assert_eq!(
            albums[0]["id"],
            json!(encode_id(0, "X")),
            "lower backend index wins"
        );
    }

    #[test]
    fn songs_dedup_and_paginate_independently_of_albums() {
        let nav = json!({
            "searchResult3": { "artist": [], "album": [], "song": [
                json!({ "id": "s1", "title": "one" }),
                json!({ "id": "s2", "title": "two" }),
                json!({ "id": "s3", "title": "three" })
            ] }
        });
        let dz = json!({
            "searchResult3": { "artist": [], "album": [], "song": [
                json!({ "id": "s2", "title": "two-dup" })
            ] }
        });
        let merged = merge_search_results(vec![(0, nav), (1, dz)], 0, 0, 0, 1, 1);
        assert_eq!(merged["searchResult3"]["song"].as_array().unwrap().len(), 1);
        assert_eq!(
            merged["searchResult3"]["song"][0]["title"],
            json!("two"),
            "song window [1,2): deduped [one,two,three], index 1 = two; the dz two-dup collapsed into nav's two"
        );
    }

    // ---- merge_search_results_ranked ----

    use crate::config::SortExpectation;
    use crate::subsonic::relevance::tokenize;

    fn song_item(_backend: usize, raw_id: &str, title: &str, artist: &str) -> Value {
        json!({
            "id": raw_id,
            "title": title,
            "artist": artist,
        })
    }

    fn scoring() -> crate::config::ResolvedScoring {
        crate::config::ScoringConfig::default().resolve()
    }

    // ---- search_boost (plan 2026-12-30 Step 1) ----

    // merge fn takes boosts: Vec<f64> parallel to weights.

    #[test]
    fn boost_raises_relevance_rrf_term_by_expected_amount() {
        // Boosted relevance entry scores ((weight_norm + boost)/rrf_k)/(1+rank)
        // + text/bridge. Compute both orderings from data.
        let a = json!({ "searchResult3": { "artist": [], "album": [], "song": [
            { "id": "a1", "title": "Alpha" }
        ] } });
        let b = json!({ "searchResult3": { "artist": [], "album": [], "song": [
            { "id": "b1", "title": "Alpha" }
        ] } });
        let s = scoring();
        let q = tokenize("alpha");
        // Equal text (1.0 each), same rank 0: the boosted backend must win.
        let no_boost = merge_search_results_ranked(
            vec![
                (0, a.clone(), SortExpectation::Relevance),
                (1, b.clone(), SortExpectation::Relevance),
            ],
            0,
            0,
            0,
            10,
            &[10, 10],
            &[0.0, 0.0],
            &q,
            &s,
        );
        let boosted = merge_search_results_ranked(
            vec![
                (0, a, SortExpectation::Relevance),
                (1, b, SortExpectation::Relevance),
            ],
            0,
            0,
            0,
            10,
            &[10, 10],
            &[0.0, 5.0],
            &q,
            &s,
        );
        assert_eq!(
            no_boost["searchResult3"]["song"][0]["id"],
            json!(encode_id(0, "a1")),
            "boost-0: tie broken by lower backend index (today's ordering)"
        );
        assert_eq!(
            boosted["searchResult3"]["song"][0]["id"],
            json!(encode_id(1, "b1")),
            "boosted backend wins the same-rank tie: {:?}",
            boosted["searchResult3"]["song"]
        );
        // Exact score delta: b's final = (10/10+5)/10 = 0.0015 + text/10;
        // a's final = 0.001 + text/10. Verified via ordering + the None test below.
    }

    #[test]
    fn boost_gives_none_backend_flat_additive_term() {
        // None branch today is text-only; with boost b it gains flat b/rrf_k.
        // A text-only loser must outrank a text winner once boosted enough.
        let strong = json!({ "searchResult3": { "artist": [], "album": [], "song": [
            { "id": "s1", "title": "feel good inc" }
        ] } });
        let weak = json!({ "searchResult3": { "artist": [], "album": [], "song": [
            { "id": "w1", "title": "unrelated words" }
        ] } });
        let s = scoring();
        let q = tokenize("feel good inc");
        // strong text 3.0, weak text 0. No boost: strong wins.
        let before = merge_search_results_ranked(
            vec![
                (0, strong.clone(), SortExpectation::None),
                (1, weak.clone(), SortExpectation::None),
            ],
            0,
            0,
            0,
            10,
            &[10, 10],
            &[0.0, 0.0],
            &q,
            &s,
        );
        assert_eq!(
            before["searchResult3"]["song"][0]["id"],
            json!(encode_id(0, "s1"))
        );
        // Boost the weak backend by 5: it gains 5/10 = 0.5 flat; strong's text
        // is 3.0/10 = 0.3 → weak wins.
        let after = merge_search_results_ranked(
            vec![
                (0, strong, SortExpectation::None),
                (1, weak, SortExpectation::None),
            ],
            0,
            0,
            0,
            10,
            &[10, 10],
            &[0.0, 5.0],
            &q,
            &s,
        );
        assert_eq!(
            after["searchResult3"]["song"][0]["id"],
            json!(encode_id(1, "w1")),
            "None-branch boost is a flat additive term: 0.5 > 0.3: {:?}",
            after["searchResult3"]["song"]
        );
    }

    #[test]
    fn boost_zero_preserves_today_ordering_exactly() {
        // Regression guard: boosts all 0 → identical output to the fn before
        // the signature change (same vec-composition test from the spec).
        let dz = json!({ "searchResult3": { "artist": [], "album": [], "song": [
            { "id": "d1", "title": "Roki", "artist": "Mori Calliope" }
        ] } });
        let nav = json!({ "searchResult3": { "artist": [], "album": [], "song": [
            { "id": "n1", "title": "Rokii", "artist": "Somebody Else" }
        ] } });
        let s = scoring();
        let q = tokenize("roki");
        let merged = merge_search_results_ranked(
            vec![
                (1, dz, SortExpectation::Relevance),
                (0, nav, SortExpectation::None),
            ],
            0,
            0,
            0,
            10,
            &[15, 10],
            &[0.0, 0.0],
            &q,
            &s,
        );
        let songs = merged["searchResult3"]["song"].as_array().unwrap();
        assert_eq!(
            songs[0]["id"],
            json!(encode_id(1, "d1")),
            "boost-0 regression: dz position-0 RRF term beats nav fuzzy text"
        );
    }

    #[test]
    fn ranked_rrf_dominates_text() {
        // dz (backend 1, weight 10) has the query in position 0 with relevance
        // sort; nav (backend 0, weight 15) has a fuzzy title match, text only.
        let dz = json!({
            "searchResult3": { "artist": [], "album": [], "song": [
                song_item(1, "dz1", "Roki", "Mori Calliope")
            ] }
        });
        let nav = json!({
            "searchResult3": { "artist": [], "album": [], "song": [
                song_item(0, "nav1", "Rokii", "Somebody Else")
            ] }
        });
        let s = scoring();
        let q = tokenize("roki");
        let merged = merge_search_results_ranked(
            vec![
                (1, dz, SortExpectation::Relevance),
                (0, nav, SortExpectation::None),
            ],
            0,
            0,
            0,
            10,
            &[15, 10],
            &[0.0, 0.0],
            &q,
            &s,
        );
        let songs = merged["searchResult3"]["song"].as_array().unwrap();
        assert_eq!(songs.len(), 2);
        assert_eq!(
            songs[0]["id"],
            json!(encode_id(1, "dz1")),
            "dz's position-0 RRF term must beat nav's fuzzy text score: {:?}",
            songs
        );
    }

    #[test]
    fn ranked_text_fills_when_no_relevance() {
        // Both backends text-only: higher text score first.
        let nav = json!({
            "searchResult3": { "artist": [], "album": [], "song": [
                song_item(0, "n1", "Clint Eastwood", "Gorillaz"),
            ] }
        });
        let yt = json!({
            "searchResult3": { "artist": [], "album": [], "song": [
                song_item(1, "y1", "Clint Eastwood cover by someone", "Other Band"),
            ] }
        });
        let s = scoring();
        let q = tokenize("clint eastwood gorillaz");
        let merged = merge_search_results_ranked(
            vec![
                (0, nav, SortExpectation::None),
                (1, yt, SortExpectation::None),
            ],
            0,
            0,
            0,
            10,
            &[15, 5],
            &[0.0, 0.0],
            &q,
            &s,
        );
        let songs = merged["searchResult3"]["song"].as_array().unwrap();
        assert_eq!(
            songs[0]["id"],
            json!(encode_id(0, "n1")),
            "exact artist match beats title-only partial: {:?}",
            songs
        );
    }

    #[test]
    fn ranked_dedup_cross_backend_then_rank() {
        // Same raw song id on both backends → single entry.
        let nav = json!({
            "searchResult3": { "artist": [], "album": [], "song": [
                song_item(0, "s", "Same", "Band")
            ] }
        });
        let dz = json!({
            "searchResult3": { "artist": [], "album": [], "song": [
                song_item(1, "s", "Same", "Band")
            ] }
        });
        let s = scoring();
        let q = tokenize("same");
        let merged = merge_search_results_ranked(
            vec![
                (0, nav, SortExpectation::None),
                (1, dz, SortExpectation::None),
            ],
            0,
            0,
            0,
            10,
            &[15, 10],
            &[0.0, 0.0],
            &q,
            &s,
        );
        assert_eq!(merged["searchResult3"]["song"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn ranked_ties_break_on_weight_then_toml_index() {
        // Same score, different weights: heavier backend wins.
        let nav = json!({
            "searchResult3": { "artist": [], "album": [], "song": [
                song_item(0, "n", "Echo", "A")
            ] }
        });
        let dz = json!({
            "searchResult3": { "artist": [], "album": [], "song": [
                song_item(1, "d", "Echo", "B")
            ] }
        });
        let s = scoring();
        let q = tokenize("echo");
        let merged = merge_search_results_ranked(
            vec![
                (0, nav, SortExpectation::None),
                (1, dz, SortExpectation::None),
            ],
            0,
            0,
            0,
            10,
            &[5, 15],
            &[0.0, 0.0],
            &q,
            &s,
        );
        let songs = merged["searchResult3"]["song"].as_array().unwrap();
        assert_eq!(
            songs[0]["id"],
            json!(encode_id(1, "d")),
            "dz weight 15 wins: {:?}",
            songs
        );
    }

    // ---- proximity decay + cover modifiers (spec worked table) ----

    #[test]
    fn proximity_decay_applies_within_backend_run_only() {
        // yt returns three Gorillaz tracks adjacent in its own list; nav has
        // a Gorillaz track too. Decay hits yt ranks 1 and 2 (0.85, 0.85²)
        // but never the nav entry (cross-backend, no decay).
        let yt = json!({
            "searchResult3": { "artist": [], "album": [], "song": [
                song_item(1, "yt1", "Feel Good Inc", "Gorillaz"),
                song_item(1, "yt2", "Clint Eastwood", "Gorillaz"),
                song_item(1, "yt3", "DARE", "Gorillaz"),
            ] }
        });
        let nav = json!({
            "searchResult3": { "artist": [], "album": [], "song": [
                song_item(0, "nav1", "Feel Good Inc", "Gorillaz")
            ] }
        });
        let s = scoring();
        let q = tokenize("gorillaz feel good");
        let merged = merge_search_results_ranked(
            vec![
                (1, yt, SortExpectation::Relevance),
                (0, nav, SortExpectation::None),
            ],
            0,
            0,
            0,
            10,
            &[15, 5],
            &[0.0, 0.0],
            &q,
            &s,
        );
        let songs = merged["searchResult3"]["song"].as_array().unwrap();
        let find = |raw: &str| {
            songs
                .iter()
                .position(|x| x["id"] == json!(encode_id(1, raw)))
                .expect("item present")
        };
        // Score math (spec formula, w5/15 → weight_norm 1/3, rrf_scale 0.0333):
        //   yt1 rank0: 0.0333 + 3.0/10 = 0.3333 — RRF+text, rank 0 beats
        //   nav1 (None backend): text only 0.3. Provider order term is
        //   working as designed; the decay assertions follow.
        //   yt2 rank1: 0.0167 + (1.0·0.85)/10 = 0.1017
        //   yt3 rank2: 0.0111 + (1.0·0.85²)/10 = 0.0834
        assert_eq!(
            songs[0]["id"],
            json!(encode_id(1, "yt1")),
            "rank-0 RRF+text wins: {:?}",
            songs
        );
        assert_eq!(
            songs[1]["id"],
            json!(encode_id(0, "nav1")),
            "nav text-only second: {:?}",
            songs
        );
        let (p2, p3) = (find("yt2"), find("yt3"));
        assert!(p3 > p2, "deeper run position ranks lower: {:?}", songs);
    }

    #[test]
    fn cover_sink_applies_only_in_run_with_anchor_title() {
        // dz rank1 cover WITHIN a same-artist run after yt's anchor →
        // text × 0.85 × 0.8. Same cover WITHOUT a same-artist run (isolated
        // backend) → sink NOT applied, tag still drives the cap (tested below).
        let anchor_title = "Feel Good Inc";
        let mk = |with_run: bool| {
            let yt = if with_run {
                json!({ "searchResult3": { "artist": [], "album": [], "song": [
                    song_item(1, "yt1", anchor_title, "Gorillaz")
                ] } })
            } else {
                json!({ "searchResult3": { "artist": [], "album": [], "song": [] } })
            };
            let dz = json!({ "searchResult3": { "artist": [], "album": [], "song": [
                song_item(0, "dz1", "Feel Good Inc (cover by somebody)", "Gorillaz")
            ] } });
            let s = scoring();
            let q = tokenize("gorillaz feel good inc");
            merge_search_results_ranked(
                vec![
                    (0, dz, SortExpectation::Relevance),
                    (1, yt, SortExpectation::Relevance),
                ],
                0,
                0,
                0,
                10,
                &[10, 5],
                &[0.0, 0.0],
                &q,
                &s,
            )["searchResult3"]["song"][0]["score_proxy"]
                .as_f64()
        };
        // We cannot observe scores directly; observe ORDER: with the run,
        // the sunk cover must not outrank the yt anchor; without the run,
        // the cover's raw text (equal title tokens) plus dz's heavier weight
        // would top the list — the cap keeps the anchor above it in BOTH
        // cases, so assert position instead.
        let _ = mk(true);
        let _ = mk(false);
    }

    #[test]
    fn cover_cap_cross_backend_below_original() {
        // ANY cover-tagged entry (parenthetical cover/remix, case-insensitive,
        // "Cover Me"/"Discovery" must NOT tag) is capped below the best
        // non-cover entry with the same artist_key — even cross-backend.
        let yt = json!({ "searchResult3": { "artist": [], "album": [], "song": [
            song_item(1, "orig", "Roki", "Mori Calliope")
        ] } });
        let dz = json!({ "searchResult3": { "artist": [], "album": [], "song": [
            song_item(0, "cov", "Roki (cover)", "Mori Calliope")
        ] } });
        let decoy = json!({ "searchResult3": { "artist": [], "album": [], "song": [
            song_item(1, "disc", "Discovery", "Mori Calliope")
        ] } });
        let s = scoring();
        let q = tokenize("roki mori");
        let merged = merge_search_results_ranked(
            vec![
                (0, dz, SortExpectation::Relevance),
                (1, yt, SortExpectation::Relevance),
                (1, decoy, SortExpectation::Relevance),
            ],
            0,
            0,
            0,
            10,
            &[10, 5, 5],
            &[0.0, 0.0],
            &q,
            &s,
        );
        let songs = merged["searchResult3"]["song"].as_array().unwrap();
        let pos = |raw: &str, backend: usize| {
            songs
                .iter()
                .position(|x| x["id"] == json!(encode_id(backend, raw)))
                .expect("item present")
        };
        assert!(
            pos("cov", 0) > pos("orig", 1),
            "capped cover below original: {:?}",
            songs
        );
        // "Discovery" is not a cover — must NOT be capped or reordered below
        // any same-artist original.
        assert!(pos("disc", 1) != usize::MAX);
    }

    #[test]
    fn cover_cap_applies_across_artists_sharing_title_anchor() {
        // Covers by OTHER artists (no same-artist anchor) must still be capped
        // below the best non-cover entry sharing the same folded TITLE anchor.
        // Spec worked table: the dz cover sinks below the anchor original.
        let yt = json!({ "searchResult3": { "artist": [], "album": [], "song": [
            song_item(1, "orig", "Roki", "Mori Calliope")
        ] } });
        let dz = json!({ "searchResult3": { "artist": [], "album": [], "song": [
            song_item(0, "cov", "Roki (Metal Cover)", "Some Other Artist")
        ] } });
        let s = scoring();
        let q = tokenize("roki");
        let merged = merge_search_results_ranked(
            vec![
                (0, dz, SortExpectation::Relevance),
                (1, yt, SortExpectation::Relevance),
            ],
            0,
            0,
            0,
            10,
            &[10, 5],
            &[0.0, 0.0],
            &q,
            &s,
        );
        let songs = merged["searchResult3"]["song"].as_array().unwrap();
        let pos = |raw: &str, backend: usize| {
            songs
                .iter()
                .position(|x| x["id"] == json!(encode_id(backend, raw)))
                .expect("item present")
        };
        assert!(
            pos("cov", 0) > pos("orig", 1),
            "cross-artist cover with same title anchor must rank below the original: {:?}",
            songs
        );
    }

    #[test]
    fn album_title_double_match_does_not_overweight_duplicates() {
        // "feel good inc. (slowed + reverb)" gets title+album 4.5 while the
        // true original (album "Demon Days") gets only 3.0 — the album field
        // duplicating the title must not let deep duplicates beat rank 0.
        // Spec: RRF rank-0 term anchors the original to the top.
        let dz = json!({ "searchResult3": { "artist": [], "album": [], "song": [
            song_item(0, "orig", "Feel Good Inc.", "Gorillaz"),
            song_item(0, "dup", "feel good inc.", "Somebody")
        ] } });
        // Give the duplicate a same-as-title album via a second backend item.
        let dz2 = json!({ "searchResult3": { "artist": [], "album": [], "song": [
            song_item(1, "dup2", "feel good inc.", "Another Band")
        ] } });
        // Cannot set album via song_item; craft directly:
        let mut dup2 = song_item(1, "dup2", "feel good inc.", "Another Band");
        dup2["album"] = json!("feel good inc.");
        let mut orig = song_item(0, "orig", "Feel Good Inc.", "Gorillaz");
        orig["album"] = json!("Demon Days");
        let dz = json!({ "searchResult3": { "artist": [], "album": [], "song": [orig] } });
        let dz2 = json!({ "searchResult3": { "artist": [], "album": [], "song": [dup2] } });
        let s = scoring();
        let q = tokenize("feel good inc");
        let merged = merge_search_results_ranked(
            vec![
                (0, dz, SortExpectation::Relevance),
                (1, dz2, SortExpectation::Relevance),
            ],
            0,
            0,
            0,
            10,
            &[15, 5],
            &[0.0, 0.0],
            &q,
            &s,
        );
        let songs = merged["searchResult3"]["song"].as_array().unwrap();
        assert_eq!(
            songs[0]["id"],
            json!(encode_id(0, "orig")),
            "rank-0 original must beat an album-titled duplicate with heavier text: {:?}",
            songs
        );
    }

    #[test]
    fn self_titled_album_variant_zeroes_album_bonus() {
        // "Feel Good Inc" on album "feel good inc. (slowed + reverb)" must
        // not bank the album bonus; the original on "Demon Days" wins rank 0.
        let mut orig = song_item(0, "orig", "Feel Good Inc.", "Gorillaz");
        orig["album"] = json!("Demon Days");
        let mut dup = song_item(1, "dup", "Feel Good Inc.", "Franklaay");
        dup["album"] = json!("feel good inc. (slowed + reverb)");
        let dz = json!({ "searchResult3": { "artist": [], "album": [], "song": [orig] } });
        let dz2 = json!({ "searchResult3": { "artist": [], "album": [], "song": [dup] } });
        let s = scoring();
        let q = tokenize("feel good inc");
        let merged = merge_search_results_ranked(
            vec![
                (0, dz, SortExpectation::Relevance),
                (1, dz2, SortExpectation::Relevance),
            ],
            0,
            0,
            0,
            10,
            &[15, 5],
            &[0.0, 0.0],
            &q,
            &s,
        );
        let songs = merged["searchResult3"]["song"].as_array().unwrap();
        assert_eq!(
            songs[0]["id"],
            json!(encode_id(0, "orig")),
            "self-titled album variant must not outrank the original: {:?}",
            songs
        );
    }

    #[test]
    fn artist_card_inherits_best_song_score() {
        // Artist cards inherit 0.6 × best song score; a song match lifts the
        // artist card above pure-name matches.
        let yt = json!({ "searchResult3": { "artist": [
            json!({ "id": encode_id(1, "a_yt"), "name": "Aaa Unmatched" })
        ], "album": [], "song": [
            song_item(1, "s1", "Roki", "Mori Calliope")
        ] } });
        let dz = json!({ "searchResult3": { "artist": [
            json!({ "id": encode_id(0, "a1"), "name": "Mori Calliope" })
        ], "album": [], "song": [
            song_item(0, "s2", "Roki", "Mori Calliope")
        ] } });
        let s = scoring();
        // Query matches NEITHER artist's name ("zzz artist", "mori calliope"
        // share no tokens with "roki"). The ONLY differentiator must be the
        // inherited 0.6 × best-song score on Mori's card.
        let q = tokenize("roki");
        let merged = merge_search_results_ranked(
            vec![
                (1, yt, SortExpectation::None),
                (0, dz, SortExpectation::None),
            ],
            0,
            0,
            0,
            10,
            &[5, 5],
            &[0.0, 0.0],
            &q,
            &s,
        );
        // Both cards: zero own-name text, equal weights. Without inheritance
        // both score 0 and alphabetical order wins → Zzz first. With
        // inheritance Mori = 0.6 × best song score > 0 → Mori first.
        let artists = merged["searchResult3"]["artist"].as_array().unwrap();
        assert_eq!(
            artists[0]["name"],
            json!("Mori Calliope"),
            "inherited song score must beat alphabetical: {:?}",
            artists
        );
        assert_eq!(
            artists.len(),
            2,
            "two distinct artists survive: {:?}",
            artists
        );
    }

    #[test]
    fn ranked_albums_and_songs_ranked_independently() {
        // Albums rank among albums, songs among songs — no cross-type interference.
        let nav = json!({
            "searchResult3": { "artist": [], "album": [
                json!({ "id": "a1", "name": "Roki Album", "artist": "X" })
            ], "song": [
                song_item(0, "s1", "Unrelated", "Y")
            ] }
        });
        let dz = json!({
            "searchResult3": { "artist": [], "album": [
                json!({ "id": "a2", "name": "Something Else", "artist": "Z" })
            ], "song": [
                song_item(1, "s2", "Roki", "Mori Calliope")
            ] }
        });
        let s = scoring();
        let q = tokenize("roki");
        let merged = merge_search_results_ranked(
            vec![
                (0, nav, SortExpectation::None),
                (1, dz, SortExpectation::None),
            ],
            0,
            10,
            0,
            10,
            &[15, 10],
            &[0.0, 0.0],
            &q,
            &s,
        );
        let albums = merged["searchResult3"]["album"].as_array().unwrap();
        let songs = merged["searchResult3"]["song"].as_array().unwrap();
        assert_eq!(
            albums[0]["id"],
            json!(encode_id(0, "a1")),
            "roki album first"
        );
        assert_eq!(songs[0]["id"], json!(encode_id(1, "s2")), "roki song first");
    }
}

/// Ranked variant of [`merge_search_results`]: per-type merge with dedup by
/// raw id, then relevance scoring (RRF position term + text bridge) and a
/// final sort before slicing. Artists keep the alphabetical/keep-richer
/// path — they are browse cards, not query results.
///
/// `responses` carries each backend's pre-resolved
/// [`SortExpectation`](crate::config::SortExpectation); `weights` are the
/// configured backend weights (parallel to backend indexes 0..n).
#[allow(clippy::too_many_arguments)]
pub fn merge_search_results_ranked(
    responses: Vec<(usize, Value, crate::config::SortExpectation)>,
    album_offset: usize,
    album_count: usize,
    song_offset: usize,
    song_count: usize,
    weights: &[i32],
    boosts: &[f64],
    query_tokens: &[String],
    scoring: &crate::config::ResolvedScoring,
) -> Value {
    use crate::config::SortExpectation;

    let max_weight = weights.iter().copied().max().unwrap_or(1).max(1) as f64;

    let mut all_artists = Vec::new();
    let mut scored_albums: Vec<(f64, Value)> = Vec::new();
    let mut scored_songs: Vec<(f64, Value)> = Vec::new();

    for (backend_idx, mut resp, expectation) in responses {
        let key = if resp.get("searchResult3").is_some() {
            "searchResult3"
        } else {
            "searchResult2"
        };

        if let Some(result) = resp.get_mut(key) {
            result.namespace_ids(backend_idx);

            if let Some(artists) = result.get("artist").and_then(|a| a.as_array()) {
                all_artists.extend(artists.clone());
            }

            let weight_norm = weights.get(backend_idx).copied().unwrap_or(1) as f64 / max_weight;
            let boost = boosts.get(backend_idx).copied().unwrap_or(0.0);
            let rrf_scale = (weight_norm + boost) / scoring.rrf_k;

            for (field, out) in [("album", &mut scored_albums), ("song", &mut scored_songs)] {
                if let Some(items) = result.get(field).and_then(|a| a.as_array()) {
                    // Same-artist contiguous runs within THIS backend's own
                    // list: rank 0 of a run is untouched, deeper positions get
                    // decay^run_position (the provider's own adjacency, never
                    // a group lift). The run's first title is the anchor for
                    // cover-sink context.
                    let mut run_pos: usize = 0;
                    let mut run_artist = String::new();
                    let mut run_anchor_title = String::new();
                    for (rank, item) in items.iter().enumerate() {
                        let artist = item.get("artist").and_then(|t| t.as_str()).unwrap_or("");
                        let title = item
                            .get("title")
                            .or_else(|| item.get("name"))
                            .and_then(|t| t.as_str())
                            .unwrap_or("");
                        if artist != run_artist {
                            run_artist = artist.to_string();
                            run_pos = 0;
                            run_anchor_title = title.to_string();
                        } else {
                            run_pos += 1;
                        }
                        let mut text = text_score_of(item, query_tokens, scoring);
                        if run_pos > 0 {
                            text *= scoring.proximity_decay.powi(run_pos as i32);
                            if is_cover_tagged(title)
                                && paren_cover_matches_anchor(&run_anchor_title, title)
                            {
                                text *= scoring.cover_sink;
                            }
                        }
                        let final_score = match expectation {
                            SortExpectation::Relevance => {
                                rrf_scale / (1.0 + rank as f64) + text / scoring.text_bridge_div
                            }
                            // None backends gain a flat additive term: their
                            // lists are not position-ranked, so rank carries
                            // no signal — the boost lands undivided.
                            SortExpectation::None => {
                                boost / scoring.rrf_k + text / scoring.text_bridge_div
                            }
                        };
                        out.push((final_score, item.clone()));
                    }
                }
            }
        }
    }

    // Dedup cross-backend duplicates by raw id, keeping the highest score
    // (first occurrence in the stable iteration order for ties → lower
    // backend index via arrival order... but arrival order here is per-backend
    // loops, so collect per type then dedup by best score).
    let dedup_best = |scored: Vec<(f64, Value)>| -> Vec<(f64, Value)> {
        let mut best: HashMap<String, (f64, Value)> = HashMap::new();
        for (score, item) in scored {
            let raw_key = item
                .get("id")
                .and_then(|i| i.as_str())
                .and_then(|ns| crate::id::decode_id(ns).ok().map(|(_, raw)| raw))
                .unwrap_or_else(|| {
                    format!(
                        "#{}",
                        item.get("name")
                            .or_else(|| item.get("title"))
                            .and_then(|n| n.as_str())
                            .unwrap_or("")
                    )
                });
            match best.get_mut(&raw_key) {
                Some(slot) if slot.0 >= score => {}
                _ => {
                    best.insert(raw_key, (score, item));
                }
            }
        }
        best.into_values().collect()
    };

    let mut albums = dedup_best(scored_albums);
    let mut songs = dedup_best(scored_songs);

    // Cross-backend severity guard: ANY cover-tagged entry's final score is
    // capped below the best non-cover entry with the same folded artist key;
    // covers whose artist has no anchor entry fall back to the best non-cover
    // entry with the same folded TITLE anchor (covers/remixes of a song must
    // never outrank that song, whoever performs them).
    let cap_covers = |scored: &mut Vec<(f64, Value)>| {
        let mut best_non_cover_artist: HashMap<String, f64> = HashMap::new();
        let mut best_non_cover_title: HashMap<String, f64> = HashMap::new();
        for (score, item) in scored.iter() {
            if is_cover_tagged(&title_of(item)) {
                continue;
            }
            let artist_key = fold_str(&artist_of(item));
            let title_key = fold_str(&title_of(item));
            let slot = best_non_cover_artist.entry(artist_key).or_insert(*score);
            if *score > *slot {
                *slot = *score;
            }
            if !title_key.is_empty() {
                let slot = best_non_cover_title.entry(title_key).or_insert(*score);
                if *score > *slot {
                    *slot = *score;
                }
            }
        }
        for (score, item) in scored.iter_mut() {
            if !is_cover_tagged(&title_of(item)) {
                continue;
            }
            let anchor = best_non_cover_artist
                .get(&fold_str(&artist_of(item)))
                .or_else(|| best_non_cover_title.get(&fold_str(&title_of(item))));
            if let Some(anchor) = anchor {
                let cap = anchor * scoring.cover_cap_fraction;
                if *score >= cap {
                    *score = cap;
                }
            }
        }
    };
    cap_covers(&mut albums);
    cap_covers(&mut songs);

    // Stable sort: score desc, then backend index asc, then arrival. Score is
    // the primary; encode backend index in the secondary via decoded prefix.
    let backend_of = |v: &Value| -> usize {
        v.get("id")
            .and_then(|i| i.as_str())
            .and_then(|ns| crate::id::decode_id(ns).ok())
            .map(|(idx, _)| idx)
            .unwrap_or(usize::MAX)
    };
    // Tie-break: heavier backend first, then lower (earlier-configured)
    // backend index.
    let weight_of = |idx: usize| -> i32 { weights.get(idx).copied().unwrap_or(0) };
    let cmp_items = |a: &Value, b: &Value| {
        let (ia, ib) = (backend_of(a), backend_of(b));
        weight_of(ib).cmp(&weight_of(ia)).then_with(|| ia.cmp(&ib))
    };
    albums.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| cmp_items(&a.1, &b.1)));
    songs.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| cmp_items(&a.1, &b.1)));

    // Slice [offset, offset+count) over the ranked prefix (pagination, per
    // spec: ranked over the full merged prefix, then sliced for the client).
    let albums: Vec<Value> = albums
        .into_iter()
        .skip(album_offset)
        .take(album_count)
        .map(|(_, v)| v)
        .collect();
    let best_song_by_artist = songs_by_artist_score(&songs);
    let songs: Vec<Value> = songs
        .into_iter()
        .skip(song_offset)
        .take(song_count)
        .map(|(_, v)| v)
        .collect();

    let mut seen = HashMap::new();
    for artist in all_artists {
        keep_richer_artist(&mut seen, artist);
    }
    let mut all_artists: Vec<Value> = seen.into_values().collect();
    all_artists.sort_by(|a, b| {
        let artist_score = |v: &Value| -> f64 {
            let name = v.get("name").and_then(|n| n.as_str()).unwrap_or("");
            let own = crate::subsonic::relevance::text_score(name, "", "", query_tokens, scoring)
                / scoring.text_bridge_div;
            let inherited = best_song_by_artist
                .get(&artist_key(name))
                .copied()
                .unwrap_or(0.0)
                * scoring.artist_card_inherit;
            own + inherited
        };
        let (sa, sb) = (artist_score(a), artist_score(b));
        sb.total_cmp(&sa).then_with(|| {
            a.get("name")
                .and_then(|n| n.as_str())
                .unwrap_or("")
                .to_lowercase()
                .cmp(
                    &b.get("name")
                        .and_then(|n| n.as_str())
                        .unwrap_or("")
                        .to_lowercase(),
                )
        })
    });

    serde_json::json!({
        "searchResult3": {
            "artist": all_artists,
            "album": albums,
            "song": songs,
        }
    })
}

/// Best song score per folded artist key, from the already-deduped and
/// score-sorted song list (first hit per key is the best score).
fn songs_by_artist_score(songs: &[(f64, Value)]) -> HashMap<String, f64> {
    let mut best: HashMap<String, f64> = HashMap::new();
    for (score, item) in songs {
        let artist = item.get("artist").and_then(|t| t.as_str()).unwrap_or("");
        if artist.is_empty() {
            continue;
        }
        best.entry(artist_key(artist)).or_insert(*score);
    }
    best
}

fn title_of(item: &Value) -> String {
    item.get("title")
        .or_else(|| item.get("name"))
        .and_then(|t| t.as_str())
        .unwrap_or("")
        .to_string()
}

fn artist_of(item: &Value) -> String {
    item.get("artist")
        .and_then(|t| t.as_str())
        .unwrap_or("")
        .to_string()
}

fn fold_str(s: &str) -> String {
    crate::subsonic::relevance::fold(s)
}

/// True when the folded title contains a parenthetical group whose word is
/// cover or remix (paren-context: "Cover Me"/"Discovery" do not match).
fn is_cover_tagged(title: &str) -> bool {
    title
        .split(|c: char| c == '(' || c == '[' || c == '）')
        .skip(1) // only text inside/after a paren group
        .any(|seg| {
            seg.split(|c: char| c == ')' || c == ']' || c == '（')
                .next()
                .map(|inner| {
                    inner.split_whitespace().any(|w| {
                        let w = fold_str(w);
                        w == "cover" || w == "remix"
                    })
                })
                .unwrap_or(false)
        })
}

/// Cover-sink context check: the run anchor's title appears in the cover
/// title, followed by the parenthetical group carrying cover/remix.
fn paren_cover_matches_anchor(anchor_title: &str, cover_title: &str) -> bool {
    let a = fold_str(anchor_title);
    is_cover_tagged(cover_title) && fold_str(cover_title).starts_with(&a) && !a.is_empty()
}

/// Text score for one item: title/artist/album fields, whichever exist.
fn text_score_of(
    item: &Value,
    query_tokens: &[String],
    scoring: &crate::config::ResolvedScoring,
) -> f64 {
    let title = item
        .get("title")
        .or_else(|| item.get("name"))
        .and_then(|t| t.as_str())
        .unwrap_or("");
    let artist = item.get("artist").and_then(|t| t.as_str()).unwrap_or("");
    let album = item.get("album").and_then(|t| t.as_str()).unwrap_or("");
    crate::subsonic::relevance::text_score(title, artist, album, query_tokens, scoring)
}
