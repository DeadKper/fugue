use axum::extract::State;
use axum::response::IntoResponse;
use serde_json::{json, Value};
use tracing::debug;

use crate::cache::db as cache_db;
use crate::error::FugueError;
use crate::proxy::fanout::fan_out;
use crate::state::AppState;
use crate::subsonic::canon;
use crate::subsonic::models::{merge_search_results, merge_search_results_ranked};
use crate::subsonic::params::SubsonicParams;
use crate::subsonic::relevance::tokenize;
use crate::subsonic::response::SubsonicResponse;
use crate::subsonic::session::FlexAuth;

pub async fn search2(
    auth: FlexAuth,
    State(state): State<AppState>,
    params: SubsonicParams,
) -> Result<impl IntoResponse, FugueError> {
    let query = params.raw.get("query").cloned().unwrap_or_default();
    let artist_count: usize = params
        .raw
        .get("artistCount")
        .and_then(|v| v.parse().ok())
        .unwrap_or(20);
    let album_count: usize = params
        .raw
        .get("albumCount")
        .and_then(|v| v.parse().ok())
        .unwrap_or(20);
    let song_count: usize = params
        .raw
        .get("songCount")
        .and_then(|v| v.parse().ok())
        .unwrap_or(20);

    debug!(
        "search2 query={} artistCount={} albumCount={} songCount={}",
        query, artist_count, album_count, song_count
    );

    // Try cache first
    if !query.is_empty() {
        if let Ok((artists, albums, songs)) =
            cache_db::search_cached(state.db(), &query, artist_count, album_count, song_count).await
        {
            if !artists.is_empty() || !albums.is_empty() || !songs.is_empty() {
                debug!("search2 serving from cache");
                let mut body = json!({
                    "searchResult2": {
                        "artist": artists,
                        "album": albums,
                        "song": songs,
                    }
                });
                canon::apply(&state, &mut body).await;
                return Ok(SubsonicResponse::ok(params.format, body));
            }
        }
    }

    let mut extra_params: Vec<(&str, &str)> = vec![("query", &query)];
    let ac = artist_count.to_string();
    let alc = album_count.to_string();
    let sc = song_count.to_string();
    extra_params.push(("artistCount", &ac));
    extra_params.push(("albumCount", &alc));
    extra_params.push(("songCount", &sc));

    let results = fan_out(
        state.backends(),
        "search2",
        &extra_params,
        &auth.auth_source(),
    )
    .await?;
    let mut merged = merge_search_results(results, artist_count, 0, album_count, 0, song_count);

    if let Some(sr3) = merged
        .as_object_mut()
        .and_then(|m| m.remove("searchResult3"))
    {
        merged
            .as_object_mut()
            .unwrap()
            .insert("searchResult2".into(), sr3);
    }

    canon::apply(&state, &mut merged).await;
    Ok(SubsonicResponse::ok(params.format, merged))
}

pub async fn search3(
    auth: FlexAuth,
    State(state): State<AppState>,
    params: SubsonicParams,
) -> Result<impl IntoResponse, FugueError> {
    let query = params.raw.get("query").cloned().unwrap_or_default();
    let artist_count: usize = params
        .raw
        .get("artistCount")
        .and_then(|v| v.parse().ok())
        .unwrap_or(20);
    let album_count: usize = params
        .raw
        .get("albumCount")
        .and_then(|v| v.parse().ok())
        .unwrap_or(20);
    let song_count: usize = params
        .raw
        .get("songCount")
        .and_then(|v| v.parse().ok())
        .unwrap_or(20);
    let artist_offset: usize = params
        .raw
        .get("artistOffset")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let album_offset: usize = params
        .raw
        .get("albumOffset")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let song_offset: usize = params
        .raw
        .get("songOffset")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);

    debug!(
        "search3 query={} artistCount={} albumCount={} songCount={} artistOffset={} albumOffset={} songOffset={}",
        query, artist_count, album_count, song_count, artist_offset, album_offset, song_offset
    );

    // Search terms ALWAYS go live to every backend — the cache is a stale
    // slice of the provider catalogs and would mask fresh results (live
    // regression: 'feel good inc' served 1 cached download instead of the
    // live fiesta fanout). Only the empty query, a catalog dump rather than
    // a search, is served from the cache: the fiestas' upstream shims answer
    // it with a single arbitrary row, so clients' library sync would
    // collapse without the seeded enumeration cache.
    let catalog_dump = query.is_empty();
    if catalog_dump && artist_offset == 0 && album_offset == 0 && song_offset == 0 {
        if let Ok((artists, albums, songs)) =
            cache_db::browse_cached(state.db(), artist_count, album_count, song_count).await
        {
            if !artists.is_empty() || !albums.is_empty() || !songs.is_empty() {
                debug!("search3 serving from cache");
                let mut body = json!({
                    "searchResult3": {
                        "artist": artists,
                        "album": albums,
                        "song": songs,
                    }
                });
                canon::apply(&state, &mut body).await;
                return Ok(SubsonicResponse::ok(params.format, body));
            }
        }
    }

    // Prefix-window contract: fetch [0, offset+count) from each backend with
    // offset=0 on the wire, then dedup by raw id and slice [offset, offset+count)
    // locally. Offset-ignoring backends stay included (include-and-dedup).
    const MAX_WINDOW: usize = 1000;
    let artist_window = artist_offset.saturating_add(artist_count).min(MAX_WINDOW);
    let album_window = album_offset.saturating_add(album_count).min(MAX_WINDOW);
    let song_window = song_offset.saturating_add(song_count).min(MAX_WINDOW);

    let mut extra_params: Vec<(&str, &str)> = vec![("query", &query)];
    let ac = artist_window.to_string();
    let ao = "0".to_string();
    let alc = album_window.to_string();
    let alo = "0".to_string();
    let sc = song_window.to_string();
    let so = "0".to_string();
    extra_params.push(("artistCount", &ac));
    extra_params.push(("artistOffset", &ao));
    extra_params.push(("albumCount", &alc));
    extra_params.push(("albumOffset", &alo));
    extra_params.push(("songCount", &sc));
    extra_params.push(("songOffset", &so));

    let backends = state.backends();
    let results = fan_out(backends, "search3", &extra_params, &auth.auth_source()).await?;

    // Ranked path: when any backend declares relevance-sorted search
    // results, fuse provider position (RRF) with text matching. Ranked
    // searches always bypass search_cached (drift between pages accepted).
    let scoring = state.config().scoring.resolve();
    let ranked = backends
        .iter()
        .any(|b| b.sort_expectation == crate::config::SortExpectation::Relevance);
    let mut merged = if ranked {
        let tagged: Vec<(usize, Value, crate::config::SortExpectation)> = results
            .into_iter()
            .map(|(idx, resp)| {
                let exp = backends
                    .iter()
                    .find(|b| b.index == idx)
                    .map(|b| b.sort_expectation)
                    .unwrap_or(crate::config::SortExpectation::None);
                (idx, resp, exp)
            })
            .collect();
        let weights: Vec<i32> = backends.iter().map(|b| b.weight).collect();
        let boosts: Vec<f64> = backends.iter().map(|b| b.search_boost).collect();
        let tokens = tokenize(&query);
        merge_search_results_ranked(
            tagged,
            album_offset,
            album_count,
            song_offset,
            song_count,
            &weights,
            &boosts,
            &tokens,
            &scoring,
        )
    } else {
        merge_search_results(
            results,
            artist_offset.saturating_add(artist_count).min(MAX_WINDOW),
            album_offset,
            album_count,
            song_offset,
            song_count,
        )
    };
    canon::apply(&state, &mut merged).await;

    Ok(SubsonicResponse::ok(params.format, merged))
}

#[cfg(test)]
mod search3_fanout_tests {
    use super::*;
    use crate::config::Config;
    use crate::proxy::backend::{AuthMode, AuthSource, BackendClient, ClientAuth};
    use crate::state::AppState;
    use crate::health::probe::HealthRegistry;
    use crate::subsonic::session::FlexAuth;
    use sqlx::SqlitePool;
    use std::sync::{Arc, Mutex};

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

    /// Mock dz backend: returns 3 skillet songs on search3; records hits.
    fn mock_backend() -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::<String>::new()));
        let req2 = requests.clone();
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            while let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 16384];
                let n = stream.read(&mut buf).unwrap_or(0);
                let text = String::from_utf8_lossy(&buf[..n]).to_string();
                req2.lock().unwrap().push(text.lines().next().unwrap_or("").to_string());
                let body = r#"{"subsonic-response":{"status":"ok","searchResult3":{"artist":[],"album":[],"song":[
                    {"id":"MTpleHQtZGVlemVyLXNvbmctMQ","name":"Falling Inside the Black","title":"Falling Inside the Black","artist":"Skillet"},
                    {"id":"MTpleHQtZGVlemVyLXNvbmctMg","name":"Whispers in the Dark","title":"Whispers in the Dark","artist":"Skillet"},
                    {"id":"MTpleHQtZGVlemVyLXNvbmctMw","name":"Rebirthing","title":"Rebirthing","artist":"Skillet"}]}}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        (format!("http://{addr}"), requests)
    }

    fn backend_client(index: usize, url: &str) -> BackendClient {
        BackendClient::new_with_navidrome(
            index,
            "dz".into(),
            url.into(),
            AuthMode::Passthrough,
            10,
            None,
            crate::config::SortExpectation::None,
            0.0,
            true,
            None,
        )
    }

    fn test_config() -> Config {
        Config {
            server: crate::config::ServerConfig {
                host: "127.0.0.1".into(),
                port: 0,
                log_level: "info".into(),
                report_version: "0.66.0".into(),
            },
            backends: vec![],
            auth: crate::config::AuthConfig { users: vec![], relay: None },
            cache: Default::default(),
            social: Default::default(),
            scoring: Default::default(),
        }
    }

    // Regression (live incident 2026-12-30): an artist-name query that
    // matches NOTHING in the cache must fan out to the backends. The old
    // short-circuit only required a non-empty cache answer; with the
    // title-only track matcher the answer was 1 artist / 0 songs and
    // clients got no songs at all. The cache/db.rs matcher fix makes the
    // artist query find songs too — this wire test pins the fanout path
    // end to end: a cache miss reaches the backend.
    #[tokio::test]
    async fn cache_miss_fans_out_to_backends() {
        let db = test_db().await;
        let (url, requests) = mock_backend();
        let state = AppState::new(
            test_config(),
            vec![backend_client(1, &url)],
            db,
            HealthRegistry::new(),
        );
        let auth = FlexAuth {
            username: "probe".into(),
            auth_source: AuthSource::Client(ClientAuth::Plain {
                username: "u".into(),
                password: "p".into(),
            }),
        };
        let params = SubsonicParams {
            username: "probe".into(),
            version: "1.16.1".into(),
            client: "probe".into(),
            format: crate::subsonic::params::ResponseFormat::Json,
            raw: [
                ("query".to_string(), "nonexistent-title-xyz".to_string()),
                ("songCount".to_string(), "5".to_string()),
            ]
            .into_iter()
            .collect(),
        };
        let resp = search3(auth, State(state), params).await.unwrap();
        let body = axum::body::to_bytes(
            resp.into_response().into_body(),
            usize::MAX,
        )
        .await
        .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let songs = json["subsonic-response"]["searchResult3"]["song"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        assert_eq!(songs.len(), 3, "cache miss must fan out; got {json}");
        assert!(
            requests.lock().unwrap().len() > 0,
            "backend must have been called"
        );
    }

    // Regression (live incident 2026-12-31): a term query with a CACHE
    // MATCH must still fan out live — the seeded enumeration cache made the
    // short-circuit fire on nearly every search, serving 1 stale downloaded
    // song instead of the live fiesta catalog for 'feel good inc'. Search
    // terms never come from the cache; only the empty query does.
    #[tokio::test]
    async fn cache_hit_still_fans_out_to_backends() {
        let db = test_db().await;
        let (url, requests) = mock_backend();
        // Seed a cached track that matches the query exactly.
        let namespaced = crate::id::encode_id(1, "cached-1");
        crate::cache::db::upsert_track(
            &db,
            &namespaced,
            1,
            "cached-1",
            "feel good inc",
            Some("Gorillaz"),
            Some("Demon Days"),
            None,
            Some(1),
            Some(200),
            Some(320),
            Some("audio/flac"),
            Some("flac"),
            "{}",
        )
        .await
        .unwrap();
        let state = AppState::new(
            test_config(),
            vec![backend_client(1, &url)],
            db,
            HealthRegistry::new(),
        );
        let auth = FlexAuth {
            username: "probe".into(),
            auth_source: AuthSource::Client(ClientAuth::Plain {
                username: "u".into(),
                password: "p".into(),
            }),
        };
        let params = SubsonicParams {
            username: "probe".into(),
            version: "1.16.1".into(),
            client: "probe".into(),
            format: crate::subsonic::params::ResponseFormat::Json,
            raw: [
                ("query".to_string(), "feel good inc".to_string()),
                ("songCount".to_string(), "10".to_string()),
            ]
            .into_iter()
            .collect(),
        };
        let resp = search3(auth, State(state), params).await.unwrap();
        let body = axum::body::to_bytes(resp.into_response().into_body(), usize::MAX).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let hits = requests.lock().unwrap().len();
        assert!(hits >= 1, "cache hit must NOT skip the fanout (backend hit {hits} times)");
        let songs = json["subsonic-response"]["searchResult3"]["song"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        assert_eq!(songs.len(), 3, "live backend answer must win, not the cached row; got {json}");
    }

    // Regression (live incident 2026-12-30, ink sync): an empty query is a
    // catalog dump, not a search. Fiestas' upstream shims return a single
    // arbitrary row for it, so the fanout answer collapsed ink's library
    // sync to 1 song. The cache (fed by backend refreshes) holds the full
    // enumerated catalog — an empty query must serve the cache.
    #[tokio::test]
    async fn empty_query_serves_catalog_from_cache() {
        let db = test_db().await;
        for (i, (title, artist)) in [
            ("Feel Good Inc", "Gorillaz"),
            ("Nights", "Frank Ocean"),
        ]
        .into_iter()
        .enumerate()
        {
            let namespaced = crate::id::encode_id(1, &format!("raw-{i}"));
            crate::cache::db::upsert_track(
                &db,
                &namespaced,
                1,
                &format!("raw-{i}"),
                title,
                Some(artist),
                Some("album-x"),
                None,
                Some(1),
                Some(200),
                Some(320),
                Some("audio/flac"),
                Some("flac"),
                "{}",
            )
            .await
            .unwrap();
        }
        let (url, requests) = mock_backend();
        let state = AppState::new(
            test_config(),
            vec![backend_client(1, &url)],
            db,
            HealthRegistry::new(),
        );
        let auth = FlexAuth {
            username: "probe".into(),
            auth_source: AuthSource::Client(ClientAuth::Plain {
                username: "u".into(),
                password: "p".into(),
            }),
        };
        let params = SubsonicParams {
            username: "probe".into(),
            version: "1.16.1".into(),
            client: "probe".into(),
            format: crate::subsonic::params::ResponseFormat::Json,
            raw: [
                ("query".to_string(), String::new()),
                ("songCount".to_string(), "500".to_string()),
                ("artistCount".to_string(), "0".to_string()),
                ("albumCount".to_string(), "0".to_string()),
            ]
            .into_iter()
            .collect(),
        };
        let resp = search3(auth, State(state), params).await.unwrap();
        let body = axum::body::to_bytes(resp.into_response().into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let songs = json["subsonic-response"]["searchResult3"]["song"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        assert_eq!(
            songs.len(),
            2,
            "empty query must serve the cached catalog (2 seeded), not the backend's 1-song relay; got {json}"
        );
        assert_eq!(
            requests.lock().unwrap().len(),
            0,
            "empty query must not hit backends (catalog lives in cache)"
        );
    }
}
