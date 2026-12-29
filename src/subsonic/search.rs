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

    // Cache path has no offset params: skip it whenever any offset > 0.
    if !query.is_empty() && artist_offset == 0 && album_offset == 0 && song_offset == 0 {
        if let Ok((artists, albums, songs)) =
            cache_db::search_cached(state.db(), &query, artist_count, album_count, song_count).await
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
