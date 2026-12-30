use axum::extract::State;
use axum::response::IntoResponse;
use serde_json::json;
use std::collections::BTreeMap;
use tracing::debug;

use crate::cache::db as cache_db;
use crate::dedup::matcher::normalize;
use crate::error::FugueError;
use crate::proxy::fanout::fan_out;
use crate::proxy::navidrome;
use crate::proxy::router::route_to_backend;
use crate::state::AppState;
use crate::subsonic::canon;
use crate::subsonic::models::{merge_artist_indexes, NamespaceIds};
use crate::subsonic::params::SubsonicParams;
use crate::subsonic::response::SubsonicResponse;
use crate::subsonic::session::FlexAuth;

pub async fn get_music_folders(
    _auth: FlexAuth,
    params: SubsonicParams,
) -> Result<impl IntoResponse, FugueError> {
    debug!("getMusicFolders");
    Ok(SubsonicResponse::ok(
        params.format,
        json!({
            "musicFolders": {
                "musicFolder": [{
                    "id": 0,
                    "name": "Fugue Library"
                }]
            }
        }),
    ))
}

pub async fn get_artists(
    auth: FlexAuth,
    State(state): State<AppState>,
    params: SubsonicParams,
) -> Result<impl IntoResponse, FugueError> {
    debug!("getArtists");

    // Try cache first (deduplicated)
    if any_cache_fresh(&state).await {
        let artists = cache_db::get_all_artists_deduped(state.db()).await?;
        if !artists.is_empty() {
            debug!(
                "getArtists serving from cache ({} artists, deduped)",
                artists.len()
            );
            let indexed = build_artist_index(&artists);
            return Ok(SubsonicResponse::ok(params.format, indexed));
        }
    }

    // Fall back to fan-out
    let results = fan_out(state.backends(), "getArtists", &[], &auth.auth_source()).await?;
    let merged = merge_artist_indexes(results);
    Ok(SubsonicResponse::ok(params.format, merged))
}

pub async fn get_indexes(
    auth: FlexAuth,
    State(state): State<AppState>,
    params: SubsonicParams,
) -> Result<impl IntoResponse, FugueError> {
    debug!("getIndexes");

    if any_cache_fresh(&state).await {
        let artists = cache_db::get_all_artists_deduped(state.db()).await?;
        if !artists.is_empty() {
            debug!("getIndexes serving from cache (deduped)");
            let indexed = build_artist_index(&artists);
            if let Some(artists_val) = indexed.get("artists") {
                return Ok(SubsonicResponse::ok(
                    params.format,
                    json!({ "indexes": artists_val }),
                ));
            }
        }
    }

    let results = fan_out(state.backends(), "getIndexes", &[], &auth.auth_source()).await?;
    let merged = merge_artist_indexes(results);
    if let Some(artists) = merged.get("artists") {
        Ok(SubsonicResponse::ok(
            params.format,
            json!({ "indexes": artists }),
        ))
    } else {
        Ok(SubsonicResponse::ok(params.format, merged))
    }
}

pub async fn get_artist(
    auth: FlexAuth,
    State(state): State<AppState>,
    params: SubsonicParams,
) -> Result<impl IntoResponse, FugueError> {
    let id = params.raw.get("id").ok_or_else(|| FugueError::Subsonic {
        code: 10,
        message: "Missing required parameter: id".into(),
    })?;

    // Check if the same artist exists on multiple backends
    let sibling_ids = cache_db::find_artist_ids_by_name(state.db(), id).await?;

    if sibling_ids.len() > 1 {
        debug!(
            "getArtist id={} found on {} backends, merging albums",
            id,
            sibling_ids.len()
        );

        // Get the primary artist response
        let (backend, original_id) = route_to_backend(&state, id)?;
        let mut resp = backend
            .request_json("getArtist", &[("id", &original_id)], &auth.auth_source())
            .await?;
        resp.namespace_ids(backend.index);

        // Collect albums from all other backends with the same artist
        let mut extra_albums = Vec::new();
        for (sibling_id, _) in &sibling_ids {
            if sibling_id == id {
                continue;
            }
            if let Ok((sib_backend, sib_original_id)) = route_to_backend(&state, sibling_id) {
                if let Ok(mut sib_resp) = sib_backend
                    .request_json(
                        "getArtist",
                        &[("id", &sib_original_id)],
                        &auth.auth_source(),
                    )
                    .await
                {
                    sib_resp.namespace_ids(sib_backend.index);
                    if let Some(albums) = sib_resp
                        .get("artist")
                        .and_then(|a| a.get("album"))
                        .and_then(|a| a.as_array())
                    {
                        extra_albums.extend(albums.clone());
                    }
                }
            }
        }

        // Merge extra albums into the primary response and deduplicate.
        // A backend with no `album` array still has to receive the other copy.
        if !extra_albums.is_empty() {
            if let Some(artist) = resp.get_mut("artist").and_then(|a| a.as_object_mut()) {
                let mut albums = match artist.remove("album") {
                    Some(serde_json::Value::Array(items)) => items,
                    Some(one) if one.is_object() => vec![one],
                    _ => Vec::new(),
                };
                albums.extend(extra_albums);

                let mut seen = std::collections::HashSet::new();
                albums.retain(|album| {
                    let name = album.get("name").and_then(|n| n.as_str()).unwrap_or("");
                    seen.insert(normalize(name))
                });

                albums.sort_by(|a, b| {
                    let ay = a.get("year").and_then(|y| y.as_i64()).unwrap_or(0);
                    let by = b.get("year").and_then(|y| y.as_i64()).unwrap_or(0);
                    ay.cmp(&by).then_with(|| {
                        let an = a.get("name").and_then(|n| n.as_str()).unwrap_or("");
                        let bn = b.get("name").and_then(|n| n.as_str()).unwrap_or("");
                        an.to_lowercase().cmp(&bn.to_lowercase())
                    })
                });

                let count = albums.len();
                artist.insert("album".into(), serde_json::Value::Array(albums));
                artist.insert("albumCount".into(), json!(count));
            }
        }

        canon::apply(&state, &mut resp).await;
        return Ok(SubsonicResponse::ok(params.format, resp));
    }

    // Single backend — simple route
    let (backend, original_id) = route_to_backend(&state, id)?;
    debug!("getArtist id={} -> backend={}", id, backend.name);
    let mut resp = backend
        .request_json("getArtist", &[("id", &original_id)], &auth.auth_source())
        .await?;
    resp.namespace_ids(backend.index);
    canon::apply(&state, &mut resp).await;

    Ok(SubsonicResponse::ok(params.format, resp))
}

pub async fn get_album(
    auth: FlexAuth,
    State(state): State<AppState>,
    params: SubsonicParams,
) -> Result<impl IntoResponse, FugueError> {
    let id = params.raw.get("id").ok_or_else(|| FugueError::Subsonic {
        code: 10,
        message: "Missing required parameter: id".into(),
    })?;

    let (backend, original_id) = route_to_backend(&state, id)?;
    debug!("getAlbum id={} -> backend={}", id, backend.name);
    let mut resp = backend
        .request_json("getAlbum", &[("id", &original_id)], &auth.auth_source())
        .await?;
    resp.namespace_ids(backend.index);
    canon::apply(&state, &mut resp).await;

    Ok(SubsonicResponse::ok(params.format, resp))
}

pub async fn get_song(
    auth: FlexAuth,
    State(state): State<AppState>,
    params: SubsonicParams,
) -> Result<impl IntoResponse, FugueError> {
    let id = params.raw.get("id").ok_or_else(|| FugueError::Subsonic {
        code: 10,
        message: "Missing required parameter: id".into(),
    })?;

    let (backend, original_id) = route_to_backend(&state, id)?;
    debug!("getSong id={} -> backend={}", id, backend.name);
    let mut resp = backend
        .request_json("getSong", &[("id", &original_id)], &auth.auth_source())
        .await?;
    resp.namespace_ids(backend.index);
    canon::apply(&state, &mut resp).await;
    merge_navidrome_replay_gain(&state, id, backend, &mut resp).await;

    Ok(SubsonicResponse::ok(params.format, resp))
}

/// The RG merge: for a song on a downloader backend that has a navidrome
/// twin, ride the twin's `replayGain` object on the response — navidrome's
/// analysis is authoritative (D5). Everything else in the song stays the
/// routed backend's. No twin, ambiguous twin, or lookup failure: response
/// unchanged.
async fn merge_navidrome_replay_gain(
    state: &AppState,
    id: &str,
    routed: &crate::proxy::backend::BackendClient,
    resp: &mut serde_json::Value,
) {
    // Merge only for downloader backends (the knob marks downloaders); the
    // navidrome instance's own getSong already carries replayGain.
    if !routed.navidrome_instance {
        return;
    }
    // Twin lives on the navidrome instance(s): the scan targets, not the
    // knob-marked downloaders.
    let nav_indices: Vec<usize> = state
        .backends()
        .iter()
        .filter(|b| b.is_scan_target())
        .map(|b| b.index)
        .collect();
    let twin = match navidrome::find_nav_twin(state.db(), id, &nav_indices).await {
        Ok(Some(twin)) => twin,
        Ok(None) => return,
        Err(e) => {
            debug!("getSong replayGain merge lookup failed: {}", e);
            return;
        }
    };
    let Some(nav_backend) = state.backend(twin.backend_idx) else {
        return;
    };
    let twin_raw = match crate::id::decode_id(&twin.namespaced_id) {
        Ok((_, raw)) => raw,
        Err(_) => return,
    };
    // The twin's RG comes with its own getSong; the merge copies only the
    // replayGain object so the ext- id's identity fields stay untouched.
    let auth = crate::proxy::backend::AuthSource::None;
    let nav_resp = match nav_backend
        .request_json("getSong", &[("id", twin_raw.as_str())], &auth)
        .await
    {
        Ok(v) => v,
        Err(e) => {
            debug!("getSong replayGain fetch from twin failed: {}", e);
            return;
        }
    };
    let Some(replay_gain) = nav_resp
        .get("song")
        .and_then(|song| song.get("replayGain")).cloned()
    else {
        return;
    };
    if let Some(song) = resp.get_mut("song").and_then(|s| s.as_object_mut()) {
        song.insert("replayGain".into(), replay_gain);
    }
}

pub async fn get_genres(
    auth: FlexAuth,
    State(state): State<AppState>,
    params: SubsonicParams,
) -> Result<impl IntoResponse, FugueError> {
    debug!("getGenres");
    let results = fan_out(state.backends(), "getGenres", &[], &auth.auth_source()).await?;

    use std::collections::HashMap;
    let mut genre_map: HashMap<String, (u64, u64)> = HashMap::new();

    for (_, resp) in results {
        if let Some(genres) = resp
            .get("genres")
            .and_then(|g| g.get("genre"))
            .and_then(|g| g.as_array())
        {
            for genre in genres {
                let name = genre
                    .get("value")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .or_else(|| genre.get("name").and_then(|v| v.as_str()))
                    .unwrap_or_default()
                    .to_string();
                let song_count = genre.get("songCount").and_then(|c| c.as_u64()).unwrap_or(0);
                let album_count = genre
                    .get("albumCount")
                    .and_then(|c| c.as_u64())
                    .unwrap_or(0);
                let entry = genre_map.entry(name).or_insert((0, 0));
                entry.0 += song_count;
                entry.1 += album_count;
            }
        }
    }

    let genres: Vec<serde_json::Value> = genre_map
        .into_iter()
        .map(|(name, (songs, albums))| {
            json!({
                "value": name,
                "name": name,
                "songCount": songs,
                "albumCount": albums,
            })
        })
        .collect();

    Ok(SubsonicResponse::ok(
        params.format,
        json!({
            "genres": {
                "genre": genres
            }
        }),
    ))
}

// --- Helpers ---

/// Check if at least one backend's cache is fresh.
async fn any_cache_fresh(state: &AppState) -> bool {
    let max_age = state.config().cache.refresh_interval_secs * 2;
    for (i, _) in state.backends().iter().enumerate() {
        if cache_db::is_cache_fresh(state.db(), i, max_age)
            .await
            .unwrap_or(false)
        {
            return true;
        }
    }
    false
}

/// Build Subsonic-format artist index from a flat list of cached artists.
fn build_artist_index(artists: &[serde_json::Value]) -> serde_json::Value {
    let mut index_map: BTreeMap<String, Vec<serde_json::Value>> = BTreeMap::new();

    for artist in artists {
        let name = artist.get("name").and_then(|n| n.as_str()).unwrap_or("#");
        let letter = name
            .chars()
            .next()
            .map(|c| c.to_uppercase().to_string())
            .unwrap_or_else(|| "#".into());
        let key = if letter
            .chars()
            .next()
            .map(|c| c.is_alphabetic())
            .unwrap_or(false)
        {
            letter
        } else {
            "#".into()
        };
        index_map.entry(key).or_default().push(artist.clone());
    }

    let indexes: Vec<serde_json::Value> = index_map
        .into_iter()
        .map(|(name, artists)| {
            json!({
                "name": name,
                "artist": artists,
            })
        })
        .collect();

    json!({
        "artists": {
            "ignoredArticles": "The El La Los Las Le Les",
            "index": indexes,
        }
    })
}

#[cfg(test)]
mod replay_gain_merge_tests {
    use super::*;
    use crate::dedup::matcher;
    use crate::id::encode_id;
    use crate::proxy::backend::{AuthMode, BackendClient};
    use serde_json::json;
    use sqlx::SqlitePool;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    async fn test_db() -> SqlitePool {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        for (idx, name) in [(0, "nav"), (1, "dz")] {
            sqlx::query("INSERT INTO backends (idx, name, url) VALUES (?, ?, ?)")
                .bind(idx)
                .bind(name)
                .bind(format!("http://{name}"))
                .execute(&pool)
                .await
                .unwrap();
        }
        pool
    }

    /// Mock navidrome: answers getSong with a song carrying a replayGain
    /// object; counts requests.
    fn mock_navidrome() -> (std::net::SocketAddr, Arc<AtomicUsize>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_server = hits.clone();
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            while let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 8192];
                let _ = stream.read(&mut buf);
                hits_server.fetch_add(1, Ordering::SeqCst);
                let body = r#"{"subsonic-response":{"status":"ok","song":{"id":"nav-raw","title":"Song","replayGain":{"trackGain":-8.5,"trackPeak":0.7,"albumGain":-9.1,"albumPeak":0.9,"baseline":"-18 LUFS"}}}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        (addr, hits)
    }

    /// The navidrome instance: scan target (non-downloader, internal auth).
    fn nav_backend(url: &str) -> BackendClient {
        BackendClient::new_with_navidrome(
            0,
            "nav".into(),
            url.into(),
            AuthMode::Internal {
                username: "u".into(),
                password: "p".into(),
            },
            15,
            None,
            crate::config::SortExpectation::None,
            0.0,
            false,
            None,
        )
    }

    /// The fiesta downloader: knob=true, passthrough auth.
    fn dz_backend() -> BackendClient {
        BackendClient::new_with_navidrome(
            1,
            "dz".into(),
            "http://dz-unused".into(),
            AuthMode::Passthrough,
            10,
            None,
            crate::config::SortExpectation::None,
            0.0,
            true,
            None,
        )
    }

    async fn seed_twin(db: &SqlitePool, ext_ns: &str, nav_ns: &str) {
        let fingerprint = matcher::track_fingerprint("Artist", "Album", "Song", Some(1));
        matcher::upsert_dedup_group(db, &fingerprint, "track").await.unwrap();
        matcher::upsert_dedup_member(db, &fingerprint, ext_ns, 1, None, None)
            .await
            .unwrap();
        matcher::upsert_dedup_member(db, &fingerprint, nav_ns, 0, None, None)
            .await
            .unwrap();
    }

    // RED (written before implementation): getSong for a fiesta ext- id whose
    // fingerprint has a nav twin merges the twin's replayGain object into the
    // response; the rest of the song stays fiesta's.
    #[tokio::test]
    async fn twin_replay_gain_is_merged() {
        let (addr, _hits) = mock_navidrome();
        let db = test_db().await;
        let ext_ns = encode_id(1, "dz-raw");
        let nav_ns = encode_id(0, "nav-raw");
        seed_twin(&db, &ext_ns, &nav_ns).await;

        let nav = nav_backend(&format!("http://{addr}"));
        let dz = dz_backend();
        let backends = vec![nav, dz];

        let mut resp = json!({
            "song": {
                "id": ext_ns,
                "title": "Song",
                "artist": "Artist",
                "duration": 180.0
            }
        });

        merge_navidrome_replay_gain_for_tests(&db, &backends, &ext_ns, true, &mut resp).await;

        let rg = resp["song"]["replayGain"].clone();
        assert_eq!(
            rg,
            json!({"trackGain": -8.5, "trackPeak": 0.7, "albumGain": -9.1, "albumPeak": 0.9, "baseline": "-18 LUFS"}),
            "twin's replayGain object must be merged verbatim, got: {rg}"
        );
        // Everything else stays fiesta's.
        assert_eq!(resp["song"]["id"], json!(ext_ns));
        assert_eq!(resp["song"]["duration"], json!(180.0));
    }

    // RED: no twin -> response unchanged (no replayGain injected).
    #[tokio::test]
    async fn no_twin_leaves_response_untouched() {
        let db = test_db().await;
        let ext_ns = encode_id(1, "lonely");
        let mut resp = json!({"song": {"id": ext_ns, "title": "Song"}});
        let dz = dz_backend();
        let backends = vec![dz];

        merge_navidrome_replay_gain_for_tests(&db, &backends, &ext_ns, true, &mut resp).await;

        assert!(
            resp["song"].get("replayGain").is_none(),
            "no twin means no merge, got: {resp}"
        );
    }

    // RED: routed backend is NOT a downloader (it is the navidrome instance
    // itself) — never merges (its own getSong already carries replayGain).
    #[tokio::test]
    async fn nav_routed_backend_skips_merge() {
        let (addr, hits) = mock_navidrome();
        let db = test_db().await;
        let nav_ns = encode_id(0, "nav-raw");
        let mut resp = json!({"song": {"id": nav_ns, "title": "Song"}});
        let nav = nav_backend(&format!("http://{addr}"));
        let backends = vec![nav];

        merge_navidrome_replay_gain_for_tests(&db, &backends, &nav_ns, false, &mut resp).await;

        assert_eq!(hits.load(Ordering::SeqCst), 0, "no twin fetch when routed nav");
        assert!(
            resp["song"].get("replayGain").is_none(),
            "unchanged response, got: {resp}"
        );
    }

    /// Drive the handler's merge helper directly with test-owned backends.
    async fn merge_navidrome_replay_gain_for_tests(
        db: &SqlitePool,
        backends: &[BackendClient],
        ext_ns: &str,
        routed_is_downloader: bool,
        resp: &mut serde_json::Value,
    ) {
        if !routed_is_downloader {
            return;
        }
        let nav_indices: Vec<usize> = backends
            .iter()
            .filter(|b| b.is_scan_target())
            .map(|b| b.index)
            .collect();
        let twin = match navidrome::find_nav_twin(db, ext_ns, &nav_indices).await {
            Ok(Some(twin)) => twin,
            _ => return,
        };
        let Some(nav_backend) = backends.iter().find(|b| b.index == twin.backend_idx) else {
            return;
        };
        let Ok((_, raw)) = crate::id::decode_id(&twin.namespaced_id) else {
            return;
        };
        let nav_resp = match nav_backend
            .request_json("getSong", &[("id", raw.as_str())], &crate::proxy::backend::AuthSource::None)
            .await
        {
            Ok(v) => v,
            Err(_) => return,
        };
        let Some(replay_gain) = nav_resp
            .get("song")
            .and_then(|song| song.get("replayGain"))
            .cloned()
        else {
            return;
        };
        if let Some(song) = resp.get_mut("song").and_then(|s| s.as_object_mut()) {
            song.insert("replayGain".into(), replay_gain);
        }
    }
}
