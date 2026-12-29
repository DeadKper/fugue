use axum::extract::State;
use axum::response::IntoResponse;
use serde_json::json;
use std::collections::HashMap;
use tracing::debug;

use crate::cache::db as cache_db;
use crate::error::FugueError;
use crate::proxy::fanout::fan_out;
use crate::proxy::router::route_to_backend;
use crate::state::AppState;
use crate::subsonic::canon;
use crate::subsonic::favorites_db;
use crate::subsonic::models::{merge_album_lists, merge_random_songs, NamespaceIds};
use crate::subsonic::params::SubsonicParams;
use crate::subsonic::response::SubsonicResponse;
use crate::subsonic::session::FlexAuth;

pub async fn get_album_list(
    auth: FlexAuth,
    State(state): State<AppState>,
    params: SubsonicParams,
) -> Result<impl IntoResponse, FugueError> {
    let list_type = params
        .raw
        .get("type")
        .cloned()
        .unwrap_or_else(|| "newest".into());
    let size: usize = params
        .raw
        .get("size")
        .and_then(|v| v.parse().ok())
        .unwrap_or(10);
    let offset: usize = params
        .raw
        .get("offset")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);

    debug!(
        "getAlbumList type={} size={} offset={}",
        list_type, size, offset
    );

    if list_type == "starred" || list_type == "starred2" {
        let albums = resolve_starred_albums(&state, &auth, size, offset).await?;
        let mut body = json!({ "albumList": { "album": albums } });
        canon::apply(&state, &mut body).await;
        return Ok(SubsonicResponse::ok(params.format, body));
    }

    let extra = filter_params(&params.raw, "type", &list_type);
    let extra_refs: Vec<(&str, &str)> = extra
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let results = fan_out(
        state.backends(),
        "getAlbumList",
        &extra_refs,
        &auth.auth_source(),
    )
    .await?;
    let mut merged = merge_album_lists(results, &list_type, size, offset);

    // Rename albumList2 to albumList for this endpoint
    if let Some(al2) = merged.as_object_mut().and_then(|m| m.remove("albumList2")) {
        merged
            .as_object_mut()
            .unwrap()
            .insert("albumList".into(), al2);
    }

    canon::apply(&state, &mut merged).await;
    Ok(SubsonicResponse::ok(params.format, merged))
}

pub async fn get_album_list2(
    auth: FlexAuth,
    State(state): State<AppState>,
    params: SubsonicParams,
) -> Result<impl IntoResponse, FugueError> {
    let list_type = params
        .raw
        .get("type")
        .cloned()
        .unwrap_or_else(|| "newest".into());
    let size: usize = params
        .raw
        .get("size")
        .and_then(|v| v.parse().ok())
        .unwrap_or(10);
    let offset: usize = params
        .raw
        .get("offset")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);

    debug!(
        "getAlbumList2 type={} size={} offset={}",
        list_type, size, offset
    );

    if list_type == "starred" || list_type == "starred2" {
        let albums = resolve_starred_albums(&state, &auth, size, offset).await?;
        let mut body = json!({ "albumList2": { "album": albums } });
        canon::apply(&state, &mut body).await;
        return Ok(SubsonicResponse::ok(params.format, body));
    }

    // Serve from cache for sortable types
    let cacheable = matches!(
        list_type.as_str(),
        "newest" | "alphabeticalByName" | "alphabeticalByArtist"
    );
    if cacheable && any_cache_fresh(&state).await {
        let albums = cache_db::get_all_albums_deduped(state.db(), &list_type, size, offset).await?;
        if !albums.is_empty() {
            debug!(
                "getAlbumList2 serving from cache ({} albums, deduped)",
                albums.len()
            );
            let mut body = json!({ "albumList2": { "album": albums } });
            canon::apply(&state, &mut body).await;
            return Ok(SubsonicResponse::ok(params.format, body));
        }
    }

    let extra = filter_params(&params.raw, "type", &list_type);
    let extra_refs: Vec<(&str, &str)> = extra
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let results = fan_out(
        state.backends(),
        "getAlbumList2",
        &extra_refs,
        &auth.auth_source(),
    )
    .await?;
    let mut merged = merge_album_lists(results, &list_type, size, offset);
    canon::apply(&state, &mut merged).await;

    Ok(SubsonicResponse::ok(params.format, merged))
}

/// Filter raw client params down to the type key plus filter params (genre,
/// fromYear, toYear, ...), dropping auth/standard keys and pagination keys
/// (size/offset/musicFolderId stay merge-local so merge_album_lists' slicing
/// remains the single pagination authority).
fn filter_params(
    raw: &HashMap<String, String>,
    type_key: &str,
    type_value: &str,
) -> Vec<(String, String)> {
    const SKIP: &[&str] = &[
        "u",
        "t",
        "s",
        "p",
        "v",
        "c",
        "f",
        "format",
        "apiKey",
        "size",
        "offset",
        "musicFolderId",
    ];
    let mut out: Vec<(String, String)> = vec![(type_key.to_string(), type_value.to_string())];
    for (k, v) in raw {
        if SKIP.contains(&k.as_str()) {
            continue;
        }
        out.push((k.clone(), v.clone()));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn by_genre_forwards_genre_and_drops_standard_and_pagination_keys() {
        let mut raw = HashMap::new();
        raw.insert("type".into(), "byGenre".into());
        raw.insert("genre".into(), "Rock".into());
        raw.insert("size".into(), "20".into());
        raw.insert("offset".into(), "40".into());
        raw.insert("musicFolderId".into(), "1".into());
        raw.insert("u".into(), "missael".into());
        raw.insert("t".into(), "abc".into());
        raw.insert("s".into(), "salt".into());
        raw.insert("v".into(), "1.16.1".into());
        raw.insert("c".into(), "feishin".into());
        raw.insert("f".into(), "json".into());
        raw.insert("apiKey".into(), "key".into());

        let extra = filter_params(&raw, "type", "byGenre");
        let keys: Vec<&str> = extra.iter().map(|(k, _)| k.as_str()).collect();

        assert!(
            keys.contains(&"genre"),
            "genre must be forwarded: {:?}",
            keys
        );
        for banned in [
            "size",
            "offset",
            "musicFolderId",
            "u",
            "t",
            "s",
            "p",
            "v",
            "c",
            "f",
            "format",
            "apiKey",
        ] {
            assert!(
                !keys.contains(&banned),
                "{} must NOT be forwarded: {:?}",
                banned,
                keys
            );
        }
    }

    #[test]
    fn by_year_forwards_year_window() {
        let mut raw = HashMap::new();
        raw.insert("type".into(), "byYear".into());
        raw.insert("fromYear".into(), "2024".into());
        raw.insert("toYear".into(), "2026".into());
        raw.insert("size".into(), "20".into());
        raw.insert("offset".into(), "0".into());

        let extra = filter_params(&raw, "type", "byYear");
        let keys: Vec<&str> = extra.iter().map(|(k, _)| k.as_str()).collect();
        assert!(
            keys.contains(&"fromYear") && keys.contains(&"toYear"),
            "{:?}",
            keys
        );
        assert!(
            !keys.contains(&"size") && !keys.contains(&"offset"),
            "{:?}",
            keys
        );
    }
}

/// Resolve starred albums from local favorites DB by fetching metadata from backends.
async fn resolve_starred_albums(
    state: &AppState,
    auth: &FlexAuth,
    size: usize,
    offset: usize,
) -> Result<Vec<serde_json::Value>, FugueError> {
    let username = &auth.username;
    let starred = favorites_db::get_starred_ids(state.db(), username, "album").await?;
    debug!(
        "resolve_starred_albums user={} total={} offset={} size={}",
        username,
        starred.len(),
        offset,
        size
    );

    let mut albums = Vec::new();
    for (namespaced_id, starred_at) in starred.iter().skip(offset).take(size) {
        let Ok((backend, original_id)) = route_to_backend(state, namespaced_id) else {
            continue;
        };
        match backend
            .request_json("getAlbum", &[("id", &original_id)], &auth.auth_source())
            .await
        {
            Ok(mut resp) => {
                resp.namespace_ids(backend.index);
                if let Some(mut album) = resp.get("album").cloned() {
                    if let Some(obj) = album.as_object_mut() {
                        obj.insert("starred".into(), json!(starred_at));
                    }
                    albums.push(album);
                }
            }
            Err(_) => continue,
        }
    }

    Ok(albums)
}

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

pub async fn get_random_songs(
    auth: FlexAuth,
    State(state): State<AppState>,
    params: SubsonicParams,
) -> Result<impl IntoResponse, FugueError> {
    let size: usize = params
        .raw
        .get("size")
        .and_then(|v| v.parse().ok())
        .unwrap_or(10);

    debug!("getRandomSongs size={}", size);

    // Cached songs are already namespaced. Live results still go through
    // merge_random_songs, which namespaces them once.
    let mut songs = Vec::new();
    let mut live: Vec<_> = Vec::new();
    for backend in state.backends() {
        if backend.quirks.is_bandcamp() {
            match cache_db::random_tracks(state.db(), backend.index, size.max(50)).await {
                Ok(cached) if !cached.is_empty() => {
                    debug!(
                        "getRandomSongs serving {} cached tracks from {}",
                        cached.len(),
                        backend.name
                    );
                    songs.extend(cached);
                    continue;
                }
                Ok(_) => debug!("getRandomSongs cache empty for {}", backend.name),
                Err(e) => debug!(
                    "getRandomSongs cache read failed for {}: {}",
                    backend.name, e
                ),
            }
        }
        live.push(backend.clone());
    }

    if !live.is_empty() {
        match fan_out(
            &live,
            "getRandomSongs",
            &[("size", "50")],
            &auth.auth_source(),
        )
        .await
        {
            Ok(results) => {
                let merged = merge_random_songs(results, size.max(50));
                if let Some(live_songs) = merged
                    .get("randomSongs")
                    .and_then(|random| random.get("song"))
                    .and_then(|song| song.as_array())
                {
                    songs.extend(live_songs.clone());
                }
            }
            Err(e) if songs.is_empty() => return Err(e),
            Err(e) => debug!("getRandomSongs live backends failed: {}", e),
        }
    }

    {
        use rand::seq::SliceRandom;
        let mut rng = rand::rng();
        songs.shuffle(&mut rng);
    }
    songs.truncate(size);

    let mut body = json!({ "randomSongs": { "song": songs } });
    canon::apply(&state, &mut body).await;
    Ok(SubsonicResponse::ok(params.format, body))
}
