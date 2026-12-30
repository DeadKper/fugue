use std::collections::HashSet;
use std::time::Duration;

use serde_json::Value;
use sqlx::SqlitePool;
use tracing::{debug, error, info, warn};

use crate::cache::db;
use crate::id::encode_id;
use crate::proxy::backend::{AuthMode, BackendClient};
use crate::subsonic::models::NamespaceIds;

/// Spawn the background cache refresh task.
pub fn spawn_refresh_task(db: SqlitePool, backends: Vec<BackendClient>, interval_secs: u64) {
    tokio::spawn(async move {
        // Initial sync after a short delay to let the server start
        tokio::time::sleep(Duration::from_secs(5)).await;
        info!("cache refresh: initial sync starting");
        refresh_all(&db, &backends, true).await;

        let mut interval = tokio::time::interval(Duration::from_secs(interval_secs));
        interval.tick().await; // skip the first immediate tick
        loop {
            interval.tick().await;
            debug!("cache refresh: periodic sync starting");
            refresh_all(&db, &backends, true).await;
        }
    });
}

/// Run a one-shot sync (for `fugue sync` CLI command / admin endpoint).
pub async fn run_sync(db: &SqlitePool, backends: &[BackendClient]) {
    refresh_all(db, backends, false).await;
}

async fn refresh_all(db: &SqlitePool, backends: &[BackendClient], incremental: bool) {
    // Register backends so foreign keys are satisfied
    for backend in backends {
        if let Err(e) = sqlx::query(
            "INSERT INTO backends (idx, name, url) VALUES (?, ?, ?)
             ON CONFLICT(idx) DO UPDATE SET name = excluded.name, url = excluded.url",
        )
        .bind(backend.index as i64)
        .bind(&backend.name)
        .bind(&backend.base_url)
        .execute(db)
        .await
        {
            error!("failed to register backend {}: {}", backend.name, e);
        }
    }

    let mut any_changed = false;
    for backend in backends {
        match refresh_backend(db, backend, incremental).await {
            Ok(changed) => {
                if changed {
                    any_changed = true;
                }
            }
            Err(e) => {
                error!("cache refresh failed for backend {}: {}", backend.name, e);
            }
        }
    }

    match db::cache_stats(db).await {
        Ok((artists, albums, tracks)) => {
            info!(
                "cache refresh complete: {} artists, {} albums, {} tracks",
                artists, albums, tracks
            );
        }
        Err(e) => warn!("cache stats query failed: {}", e),
    }

    // Only run dedup if something changed
    if any_changed {
        if let Err(e) = crate::dedup::run_dedup(db).await {
            error!("dedup failed: {}", e);
        }
        let weights: Vec<(usize, i32)> = backends.iter().map(|b| (b.index, b.weight)).collect();
        if let Err(e) = crate::dedup::resolver::update_scores(db, &weights).await {
            error!("dedup score update failed: {}", e);
        }
    } else {
        debug!("cache refresh: no changes detected, skipping dedup");
    }
}

/// Refresh a single backend. Returns true if anything changed.
pub async fn refresh_backend(
    db: &SqlitePool,
    backend: &BackendClient,
    incremental: bool,
) -> Result<bool, Box<dyn std::error::Error>> {
    // Enumeration-less passthrough shims (the fiestas) only report downloaded
    // items via getAlbumList2/getIndexes; their provider catalog only comes
    // out through search. First boot (no sweep marker yet): seed the cache
    // with the broad-term sweep so clients' library enumeration sees a real
    // catalog. Later refreshes skip the sweep; live searches keep merging
    // through the normal refresh paths.
    if matches!(backend.auth_mode, AuthMode::Passthrough) {
        let marker = format!("backend_{}_seeded", backend.index);
        if db::get_cache_meta(db, &marker).await.ok().flatten().is_none() {
            let stored = seed_sweep(db, backend, 26, 500).await?;
            let _ = db::set_cache_meta(db, &marker, "done").await;
            info!(
                "cache refresh: backend {} seeded {} songs from provider search",
                backend.name, stored
            );
        }
    }

    // Bandcamp's getIndexes has no lastModified, so the check below would
    // full-sync on every refresh. Compare a small fingerprint instead.
    if incremental && backend.quirks.uses_fingerprint() {
        match collection_fingerprint(backend).await {
            Ok(fingerprint) => {
                let key = format!("backend_{}_fingerprint", backend.index);
                let stored = db::get_cache_meta(db, &key).await.ok().flatten();
                if stored.as_deref() == Some(fingerprint.as_str()) {
                    info!(
                        "cache refresh: backend {} unchanged (fingerprint), skipping",
                        backend.name
                    );
                    return Ok(false);
                }
                info!(
                    "cache refresh: backend {} fingerprint changed, full sync",
                    backend.name
                );
                let changed = full_sync(db, backend).await?;
                if let Err(e) = db::set_cache_meta(db, &key, &fingerprint).await {
                    warn!("cache refresh: failed to store fingerprint: {}", e);
                }
                return Ok(changed);
            }
            Err(e) => {
                warn!(
                    "cache refresh: fingerprint for {} failed ({}), falling back to full sync",
                    backend.name, e
                );
            }
        }
    }

    // 1. Quick change detection via getIndexes?ifModifiedSince.
    // Subfin's JSON getIndexes has no lastModified at all (the XML attribute
    // is not copied into the JSON object), so a missing timestamp used to
    // recrawl every album on every tick.
    if incremental {
        let last_modified = get_last_modified(db, backend.index).await;
        let ms_str = last_modified.map(|ms| ms.to_string());
        let params: Vec<(&str, &str)> = match &ms_str {
            Some(ms) => vec![("ifModifiedSince", ms.as_str())],
            None => Vec::new(),
        };
        match backend
            .request_json("getIndexes", &params, &backend.refresh_auth())
            .await
        {
            Ok(resp) => {
                if let Some(new_lm) = last_modified_millis(&resp) {
                    if let Some(last_mod_ms) = last_modified {
                        if new_lm <= last_mod_ms {
                            let has_new_albums = check_new_albums(db, backend).await?;
                            if !has_new_albums {
                                info!(
                                    "cache refresh: backend {} unchanged (lastModified={}), skipping",
                                    backend.name, last_mod_ms
                                );
                                return Ok(false);
                            }
                            info!(
                                "cache refresh: backend {} has new albums, doing incremental sync",
                                backend.name
                            );
                            return incremental_sync(db, backend).await;
                        }
                        info!(
                            "cache refresh: backend {} index changed, doing incremental sync",
                            backend.name
                        );
                        return incremental_sync(db, backend).await;
                    }
                } else {
                    return refresh_by_index_fingerprint(db, backend, &resp).await;
                }
            }
            Err(e) => {
                warn!(
                    "cache refresh: getIndexes for {} failed ({}), falling back to full sync",
                    backend.name, e
                );
            }
        }
    }

    // Full sync (first run or forced)
    let changed = full_sync(db, backend).await?;
    if backend.quirks.uses_fingerprint() {
        match collection_fingerprint(backend).await {
            Ok(fingerprint) => {
                let key = format!("backend_{}_fingerprint", backend.index);
                if let Err(e) = db::set_cache_meta(db, &key, &fingerprint).await {
                    warn!("cache refresh: failed to store fingerprint: {}", e);
                }
            }
            Err(e) => warn!(
                "cache refresh: fingerprint for {} failed after sync: {}",
                backend.name, e
            ),
        }
    }
    Ok(changed)
}

/// Check if there are new albums by comparing newest album timestamps.
async fn check_new_albums(
    db: &SqlitePool,
    backend: &BackendClient,
) -> Result<bool, Box<dyn std::error::Error>> {
    // Get the newest album's created timestamp from our cache for this backend
    let cached_newest: Option<(Option<String>,)> =
        sqlx::query_as("SELECT MAX(updated_at) FROM albums WHERE backend_idx = ?")
            .bind(backend.index as i64)
            .fetch_optional(db)
            .await?;

    // Fetch the single newest album from the backend
    let resp = backend
        .request_json(
            "getAlbumList2",
            &[("type", "newest"), ("size", "1")],
            &backend.refresh_auth(),
        )
        .await?;

    let newest_created = resp
        .get("albumList2")
        .and_then(|al| al.get("album"))
        .and_then(|a| a.as_array())
        .and_then(|arr| arr.first())
        .and_then(|a| a.get("created"))
        .and_then(|c| c.as_str());

    if let (Some((Some(cached_ts),)), Some(backend_ts)) = (cached_newest, newest_created) {
        if backend_ts > cached_ts.as_str() {
            debug!(
                "cache refresh: backend {} has newer albums (backend={} > cache={})",
                backend.name, backend_ts, cached_ts
            );
            return Ok(true);
        }
        return Ok(false);
    }

    // If we can't compare, assume changed
    Ok(true)
}

/// Incremental sync: only fetch new/changed albums and their tracks.
async fn incremental_sync(
    db: &SqlitePool,
    backend: &BackendClient,
) -> Result<bool, Box<dyn std::error::Error>> {
    info!(
        "cache refresh: incremental sync for backend {}",
        backend.name
    );

    // 1. Refresh artist index (lightweight — just metadata)
    let (_artist_count, _artist_ids) = sync_artists(db, backend).await?;

    // 2. Fetch newest albums and check which ones are new to our cache
    let mut new_album_count = 0;
    let mut new_track_count = 0;
    let mut offset = 0;
    let batch_size: usize = 50;

    loop {
        let offset_str = offset.to_string();
        let size_str = batch_size.to_string();
        let resp = backend
            .request_json(
                "getAlbumList2",
                &[
                    ("type", "newest"),
                    ("size", &size_str),
                    ("offset", &offset_str),
                ],
                &backend.refresh_auth(),
            )
            .await?;

        let albums = resp
            .get("albumList2")
            .and_then(|al| al.get("album"))
            .and_then(|a| a.as_array())
            .cloned()
            .unwrap_or_default();

        if albums.is_empty() {
            break;
        }

        let mut found_existing = false;
        for album in &albums {
            let original_id = album.get("id").and_then(|v| v.as_str()).unwrap_or_default();
            let namespaced_id = encode_id(backend.index, original_id);

            // Check if this album already exists in our cache
            let exists: Option<(i64,)> = sqlx::query_as("SELECT 1 FROM albums WHERE id = ?")
                .bind(&namespaced_id)
                .fetch_optional(db)
                .await?;

            if exists.is_some() {
                found_existing = true;
                continue;
            }

            // New album — cache it and fetch its tracks
            cache_album(db, backend, album).await;
            new_album_count += 1;

            // Fetch tracks for this new album
            match backend
                .request_json("getAlbum", &[("id", original_id)], &backend.refresh_auth())
                .await
            {
                Ok(resp) => {
                    if let Some(album) = album_with_year(resp.get("album")) {
                        cache_album(db, backend, &album).await;
                        if let Some(songs) = album.get("song").and_then(|s| s.as_array()) {
                            for song in songs {
                                cache_track(db, backend, song, &namespaced_id).await;
                                new_track_count += 1;
                            }
                        }
                    }
                }
                Err(e) => warn!(
                    "incremental sync: failed to get album {}: {}",
                    original_id, e
                ),
            }
        }

        // If we hit an album that already exists, we've caught up
        if found_existing || albums.len() < batch_size {
            break;
        }
        offset += batch_size;
    }

    // Update sync timestamp
    let key = format!("backend_{}_last_sync", backend.index);
    db::set_cache_meta(db, &key, &epoch_now_str())
        .await
        .map_err(|e| format!("set meta: {e}"))?;

    // Store lastModified from getIndexes for next change detection
    if let Ok(resp) = backend
        .request_json("getIndexes", &[], &backend.refresh_auth())
        .await
    {
        store_last_modified(db, backend, &resp).await?;
    }

    if new_album_count > 0 || new_track_count > 0 {
        info!(
            "cache refresh: backend {} incremental sync - {} new albums, {} new tracks",
            backend.name, new_album_count, new_track_count
        );
        Ok(true)
    } else {
        info!(
            "cache refresh: backend {} incremental sync - no new content",
            backend.name
        );
        Ok(false)
    }
}

/// Full sync: crawl everything from scratch.
async fn full_sync(
    db: &SqlitePool,
    backend: &BackendClient,
) -> Result<bool, Box<dyn std::error::Error>> {
    info!(
        "cache refresh: full sync for backend {} ({})",
        backend.name, backend.base_url
    );

    // 1. Sync artists
    let (artist_count, fresh_artist_ids) = sync_artists(db, backend).await?;

    // 2. Crawl albums via getAlbumList2 in batches
    let mut album_offset = 0;
    let batch_size: usize = 500;
    let mut total_albums = 0;
    let mut fresh_album_ids = HashSet::new();

    loop {
        let offset_str = album_offset.to_string();
        let size_str = batch_size.to_string();
        let resp = backend
            .request_json(
                "getAlbumList2",
                &[
                    ("type", "alphabeticalByName"),
                    ("size", &size_str),
                    ("offset", &offset_str),
                ],
                &backend.refresh_auth(),
            )
            .await?;

        let albums = resp
            .get("albumList2")
            .and_then(|al| al.get("album"))
            .and_then(|a| a.as_array())
            .cloned()
            .unwrap_or_default();

        if albums.is_empty() {
            break;
        }

        let batch_count = albums.len();
        for album in &albums {
            let original_id = album.get("id").and_then(|v| v.as_str()).unwrap_or_default();
            fresh_album_ids.insert(encode_id(backend.index, original_id));
            cache_album(db, backend, album).await;
            total_albums += 1;
        }

        debug!(
            "cache refresh: backend {} - albums batch offset={} count={}",
            backend.name, album_offset, batch_count
        );

        if batch_count < batch_size {
            break;
        }
        album_offset += batch_size;
    }

    // 2b. Remove stale albums (and their tracks) no longer on the backend
    match db::delete_stale_albums(db, backend.index, &fresh_album_ids).await {
        Ok(0) => {}
        Ok(n) => info!(
            "cache refresh: backend {} - removed {} stale albums",
            backend.name, n
        ),
        Err(e) => warn!("cache refresh: failed to clean stale albums: {}", e),
    }

    // 2c. Remove stale artists no longer on the backend
    match db::delete_stale_artists(db, backend.index, &fresh_artist_ids).await {
        Ok(0) => {}
        Ok(n) => info!(
            "cache refresh: backend {} - removed {} stale artists",
            backend.name, n
        ),
        Err(e) => warn!("cache refresh: failed to clean stale artists: {}", e),
    }

    // 3. Crawl tracks per album (only fresh albums)
    let mut total_tracks = 0;
    let album_ids: Vec<(String, String)> =
        sqlx::query_as("SELECT id, original_id FROM albums WHERE backend_idx = ?")
            .bind(backend.index as i64)
            .fetch_all(db)
            .await?;

    for (namespaced_album_id, original_album_id) in &album_ids {
        match backend
            .request_json(
                "getAlbum",
                &[("id", original_album_id)],
                &backend.refresh_auth(),
            )
            .await
        {
            Ok(resp) => {
                if let Some(album) = album_with_year(resp.get("album")) {
                    cache_album(db, backend, &album).await;
                    if let Some(songs) = album.get("song").and_then(|s| s.as_array()) {
                        for song in songs {
                            cache_track(db, backend, song, namespaced_album_id).await;
                            total_tracks += 1;
                        }
                    }
                }
            }
            Err(e) => {
                warn!(
                    "cache refresh: failed to get album {} from {}: {}, removing from cache",
                    original_album_id, backend.name, e
                );
                if let Err(del_err) = db::delete_album(db, namespaced_album_id).await {
                    warn!("cache refresh: failed to delete stale album: {}", del_err);
                }
            }
        }
    }

    // Store sync timestamp
    let key = format!("backend_{}_last_sync", backend.index);
    db::set_cache_meta(db, &key, &epoch_now_str())
        .await
        .map_err(|e| format!("set meta: {e}"))?;

    // Store lastModified for future change detection
    if let Ok(resp) = backend
        .request_json("getIndexes", &[], &backend.refresh_auth())
        .await
    {
        store_last_modified(db, backend, &resp).await?;
    }

    info!(
        "cache refresh: backend {} full sync done - {} artists, {} albums, {} tracks",
        backend.name, artist_count, total_albums, total_tracks
    );

    Ok(true)
}

/// Sync the artist index for a backend. Returns (count, set of namespaced IDs).
async fn sync_artists(
    db: &SqlitePool,
    backend: &BackendClient,
) -> Result<(usize, HashSet<String>), Box<dyn std::error::Error>> {
    let artists_resp = backend
        .request_json("getArtists", &[], &backend.refresh_auth())
        .await?;
    let mut count = 0;
    let mut seen_ids = HashSet::new();

    if let Some(indexes) = artists_resp
        .get("artists")
        .and_then(|a| a.get("index"))
        .and_then(|i| i.as_array())
    {
        for index in indexes {
            if let Some(artists) = index.get("artist").and_then(|a| a.as_array()) {
                for artist in artists {
                    let original_id = artist
                        .get("id")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default();
                    let name = artist
                        .get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default();
                    let album_count = artist
                        .get("albumCount")
                        .and_then(|v| v.as_i64())
                        .unwrap_or(0);

                    let namespaced_id = encode_id(backend.index, original_id);
                    let mut data = artist.clone();
                    data.namespace_ids(backend.index);

                    db::upsert_artist(
                        db,
                        &namespaced_id,
                        backend.index,
                        original_id,
                        name,
                        album_count,
                        &serde_json::to_string(&data)?,
                    )
                    .await
                    .map_err(|e| format!("upsert artist: {e}"))?;

                    seen_ids.insert(namespaced_id);
                    count += 1;
                }
            }
        }
    }

    debug!(
        "cache refresh: backend {} - {} artists synced",
        backend.name, count
    );
    Ok((count, seen_ids))
}

/// `lastModified` is a JSON number on Navidrome and a numeric string when it
/// came from an XML attribute. `0` is Subfin's unused default, not a clock.
fn last_modified_millis(resp: &Value) -> Option<i64> {
    let raw = resp.get("indexes")?.get("lastModified")?;
    let millis = raw
        .as_i64()
        .or_else(|| raw.as_str().and_then(|text| text.parse().ok()))?;
    (millis > 0).then_some(millis)
}

async fn store_last_modified(
    db: &SqlitePool,
    backend: &BackendClient,
    resp: &Value,
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(last_mod) = last_modified_millis(resp) else {
        return Ok(());
    };
    let key = format!("backend_{}_last_modified", backend.index);
    db::set_cache_meta(db, &key, &last_mod.to_string())
        .await
        .map_err(|e| format!("set lastModified: {e}"))?;
    Ok(())
}

/// Subfin omits `lastModified`. Compare artist and album totals from the
/// index we already fetched, plus the newest album, and skip the crawl when
/// that fingerprint is unchanged.
async fn refresh_by_index_fingerprint(
    db: &SqlitePool,
    backend: &BackendClient,
    indexes: &Value,
) -> Result<bool, Box<dyn std::error::Error>> {
    let Some((artist_count, album_count)) = artist_totals(indexes) else {
        warn!(
            "cache refresh: backend {} index had no artist list, full sync",
            backend.name
        );
        return full_sync(db, backend).await;
    };
    let newest = backend
        .request_json(
            "getAlbumList2",
            &[("type", "newest"), ("size", "1")],
            &backend.refresh_auth(),
        )
        .await?;
    let created = newest
        .get("albumList2")
        .and_then(|list| list.get("album"))
        .and_then(|albums| albums.as_array())
        .and_then(|albums| albums.first())
        .and_then(|album| album.get("created"))
        .and_then(|created| created.as_str())
        .unwrap_or("");
    let fingerprint = format!("a={artist_count};al={album_count};c={created}");
    let key = format!("backend_{}_fingerprint", backend.index);
    let stored = db::get_cache_meta(db, &key).await.ok().flatten();
    if stored.as_deref() == Some(fingerprint.as_str()) {
        info!(
            "cache refresh: backend {} unchanged (fingerprint), skipping",
            backend.name
        );
        return Ok(false);
    }
    info!(
        "cache refresh: backend {} fingerprint changed, full sync",
        backend.name
    );
    let changed = full_sync(db, backend).await?;
    if let Err(e) = db::set_cache_meta(db, &key, &fingerprint).await {
        warn!("cache refresh: failed to store fingerprint: {}", e);
    }
    Ok(changed)
}

/// Get the stored lastModified timestamp for a backend's index.
async fn get_last_modified(db: &SqlitePool, backend_idx: usize) -> Option<i64> {
    let key = format!("backend_{}_last_modified", backend_idx);
    db::get_cache_meta(db, &key)
        .await
        .ok()
        .flatten()
        .and_then(|v| v.parse().ok())
}

async fn cache_album(db: &SqlitePool, backend: &BackendClient, album: &Value) {
    let original_id = album.get("id").and_then(|v| v.as_str()).unwrap_or_default();
    let name = album
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let artist = album.get("artist").and_then(|v| v.as_str());
    let original_artist_id = album.get("artistId").and_then(|v| v.as_str());
    let year = album.get("year").and_then(|v| v.as_i64());
    let genre = album.get("genre").and_then(|v| v.as_str());
    let song_count = album.get("songCount").and_then(|v| v.as_i64()).unwrap_or(0);
    let duration = album.get("duration").and_then(|v| v.as_i64()).unwrap_or(0);

    let namespaced_id = encode_id(backend.index, original_id);
    let namespaced_artist_id = original_artist_id.map(|aid| encode_id(backend.index, aid));

    let mut data = album.clone();
    data.namespace_ids(backend.index);

    let json_str = match serde_json::to_string(&data) {
        Ok(s) => s,
        Err(_) => return,
    };

    let _ = db::upsert_album(
        db,
        &namespaced_id,
        backend.index,
        original_id,
        name,
        artist,
        namespaced_artist_id.as_deref(),
        year,
        genre,
        song_count,
        duration,
        &json_str,
    )
    .await;
}

async fn cache_track(
    db: &SqlitePool,
    backend: &BackendClient,
    song: &Value,
    namespaced_album_id: &str,
) {
    let original_id = song.get("id").and_then(|v| v.as_str()).unwrap_or_default();
    let title = song
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let artist = song.get("artist").and_then(|v| v.as_str());
    let album = song.get("album").and_then(|v| v.as_str());
    let track_number = song.get("track").and_then(|v| v.as_i64());
    let duration = song.get("duration").and_then(|v| v.as_i64());
    let bitrate = song.get("bitRate").and_then(|v| v.as_i64());
    let content_type = song.get("contentType").and_then(|v| v.as_str());
    let suffix = song.get("suffix").and_then(|v| v.as_str());

    let namespaced_id = encode_id(backend.index, original_id);

    let mut data = song.clone();
    data.namespace_ids(backend.index);

    let json_str = match serde_json::to_string(&data) {
        Ok(s) => s,
        Err(_) => return,
    };

    let _ = db::upsert_track(
        db,
        &namespaced_id,
        backend.index,
        original_id,
        title,
        artist,
        album,
        Some(namespaced_album_id),
        track_number,
        duration,
        bitrate,
        content_type,
        suffix,
        &json_str,
    )
    .await;
}

fn epoch_now_str() -> String {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .to_string()
}

/// Artist count, summed album counts, and the newest album's created time.
/// Bandcamp has no `indexes.lastModified`, and this is small enough to poll.
async fn collection_fingerprint(backend: &BackendClient) -> Result<String, String> {
    let artists = backend
        .request_json("getArtists", &[], &backend.refresh_auth())
        .await
        .map_err(|e| e.to_string())?;
    let (artist_count, album_count) = artist_totals(&artists).unwrap_or((0, 0));
    let newest = backend
        .request_json(
            "getAlbumList2",
            &[("type", "newest"), ("size", "1")],
            &backend.refresh_auth(),
        )
        .await
        .map_err(|e| e.to_string())?;
    let created = newest
        .get("albumList2")
        .and_then(|list| list.get("album"))
        .and_then(|albums| albums.as_array())
        .and_then(|albums| albums.first())
        .and_then(|album| album.get("created"))
        .and_then(|created| created.as_str())
        .unwrap_or("");
    Ok(format!("a={artist_count};al={album_count};c={created}"))
}

fn artist_totals(resp: &Value) -> Option<(i64, i64)> {
    let mut artists = 0i64;
    let mut albums = 0i64;
    let indexes = resp
        .get("artists")
        .or_else(|| resp.get("indexes"))?
        .get("index")?
        .as_array()?;
    for index in indexes {
        let Some(list) = index.get("artist").and_then(|artist| artist.as_array()) else {
            continue;
        };
        for artist in list {
            artists += 1;
            albums += artist
                .get("albumCount")
                .and_then(|count| count.as_i64())
                .unwrap_or(0);
        }
    }
    Some((artists, albums))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn last_modified_accepts_numbers_and_numeric_strings() {
        let number = json!({"indexes": {"lastModified": 1700000000000i64}});
        assert_eq!(last_modified_millis(&number), Some(1700000000000));
        let text = json!({"indexes": {"lastModified": "1700000000000"}});
        assert_eq!(last_modified_millis(&text), Some(1700000000000));
        let missing = json!({"indexes": {"ignoredArticles": "The"}});
        assert_eq!(last_modified_millis(&missing), None);
        let zero = json!({"indexes": {"lastModified": 0}});
        assert_eq!(last_modified_millis(&zero), None);
    }

    #[test]
    fn artist_totals_read_indexes_or_artists() {
        let indexes = json!({
            "indexes": {
                "index": [
                    {"name": "A", "artist": [{"name": "Autechre", "albumCount": 3}]}
                ]
            }
        });
        assert_eq!(artist_totals(&indexes), Some((1, 3)));
        assert_eq!(artist_totals(&json!({})), None);
    }
}

/// Album-list rows from Bandcamp omit `year` and `artistId`. `getAlbum` has
/// `artistId`, and the nested songs have `year`.
fn album_with_year(album: Option<&Value>) -> Option<Value> {
    let mut album = album?.clone();
    if album.get("year").is_none() {
        let year = album
            .get("song")
            .and_then(|songs| songs.as_array())
            .and_then(|songs| songs.iter().find_map(|song| song.get("year").cloned()));
        if let Some(year) = year {
            if let Some(obj) = album.as_object_mut() {
                obj.insert("year".into(), year);
            }
        }
    }
    Some(album)
}

#[cfg(test)]
mod refresh_auth_tests {
    use super::*;
    use std::sync::atomic::Ordering;
    use std::sync::{Arc, Mutex as StdMutex};

    /// Mock fiesta-compatible backend: records every request line, serves a
    /// minimal but complete navidrome-style catalog so a full sync caches it.
    fn mock_catalog_backend() -> (std::net::SocketAddr, Arc<StdMutex<Vec<String>>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(StdMutex::new(Vec::new()));
        let requests_server = requests.clone();
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            while let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 16384];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                if let Some(line) = req.lines().next() {
                    requests_server.lock().unwrap().push(line.to_string());
                }
                // Answers keyed on the endpoint in the request line.
                let body = if req.contains("/rest/getIndexes") {
                    r#"{"subsonic-response":{"status":"ok","indexes":{"lastModified":1700000000000,"index":[{"name":"A","artist":[{"id":"a1","name":"Artist","albumCount":1}]}]}}}"#
                } else if req.contains("/rest/getArtists") {
                    r#"{"subsonic-response":{"status":"ok","artists":{"index":[{"name":"A","artist":[{"id":"a1","name":"Artist","albumCount":1}]}]}}}"#
                } else if req.contains("/rest/getAlbumList2") {
                    r#"{"subsonic-response":{"status":"ok","albumList2":{"album":[{"id":"al1","name":"Album","artist":"Artist","artistId":"a1","songCount":1,"duration":180,"created":"2026-01-01T00:00:00Z"}]}}}"#
                } else if req.contains("/rest/getAlbum") {
                    r#"{"subsonic-response":{"status":"ok","album":{"id":"al1","name":"Album","artist":"Artist","artistId":"a1","song":[{"id":"s1","title":"Song","album":"Album","artist":"Artist","track":1,"duration":180,"bitRate":320,"suffix":"mp3","contentType":"audio/mpeg"}]}}}"#
                } else {
                    r#"{"subsonic-response":{"status":"ok"}}"#
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        (addr, requests)
    }

    /// Passthrough downloader with dedicated admin creds (the fix-round-4
    /// wiring).
    fn fiesta_client(url: &str) -> BackendClient {
        BackendClient::new_with_navidrome(
            1,
            "fiesta-dz".into(),
            url.into(),
            crate::proxy::backend::AuthMode::Passthrough,
            10,
            None,
            crate::config::SortExpectation::None,
            0.0,
            true,
            Some(("refresh-admin".into(), "refresh-pw".into())),
        )
    }

    async fn test_db() -> SqlitePool {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        sqlx::query("INSERT INTO backends (idx, name, url) VALUES (1, 'fiesta-dz', 'http://fiesta')")
            .execute(&pool)
            .await
            .unwrap();
        pool
    }

    // RED (written before implementation, fix round 4): the live probe showed
    // refresh 401s on passthrough by design (AuthSource::None resolves to
    // Creds::Empty), so fiesta catalogs were NEVER cached — `tracks`/
    // `dedup_members` held only backend-0 rows and find_nav_twin could never
    // form a cross-backend group. A passthrough refresh must sign with the
    // dedicated admin creds and actually cache the catalog.
    #[tokio::test]
    async fn passthrough_refresh_signs_with_admin_creds_and_caches_catalog() {
        let (addr, requests) = mock_catalog_backend();
        let db = test_db().await;
        let fiesta = fiesta_client(&format!("http://{addr}"));

        refresh_backend(&db, &fiesta, true).await.expect("passthrough refresh must succeed with admin creds");

        let seen = requests.lock().unwrap().clone();
        let get_indexes = seen
            .iter()
            .find(|line| line.contains("/rest/getIndexes"))
            .expect("getIndexes must reach the backend (no 401)");
        assert!(
            get_indexes.contains("u=refresh-admin"),
            "passthrough refresh must sign with the admin user, got: {get_indexes}"
        );
        assert!(
            !get_indexes.contains("u=&"),
            "empty creds must never go out, got: {get_indexes}"
        );

        // The real point: the fiesta catalog is now in the cache.
        let track_count: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM tracks WHERE backend_idx = 1")
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(track_count.0, 1, "fiesta track must be cached, not skipped");
    }
}

/// Broad-term seed sweep for enumeration-less passthrough backends (the
/// fiestas' shims only report downloaded items). Walks search3 pages over
/// single-character terms (a, b, c, ...) so the cache holds a real provider
/// catalog slice. `terms` = how many characters of the alphabet to sweep,
/// `page_size` = songCount per page; each term pages until an empty page or
/// `MAX_PAGES_PER_TERM`. Returns the number of songs stored.
pub async fn seed_sweep(
    db: &sqlx::SqlitePool,
    backend: &BackendClient,
    terms: usize,
    page_size: usize,
) -> Result<usize, Box<dyn std::error::Error>> {
    const MAX_PAGES_PER_TERM: usize = 12;
    let mut stored_total = 0usize;
    for ch in ('a'..='z').take(terms) {
        let query = ch.to_string();
        for page in 0..MAX_PAGES_PER_TERM {
            let offset = (page * page_size).to_string();
            let size = page_size.to_string();
            let params: Vec<(&str, &str)> = vec![
                ("query", &query),
                ("songCount", &size),
                ("songOffset", &offset),
                ("artistCount", "0"),
                ("albumCount", "0"),
            ];
            let resp = match backend.request_json("search3", &params, &backend.refresh_auth()).await {
                Ok(r) => r,
                Err(e) => {
                    warn!("seed sweep: {} term {ch} page {page} failed: {e}", backend.name);
                    break;
                }
            };
            let songs = resp
                .pointer("/searchResult3/song")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            if songs.is_empty() {
                break;
            }
            let mut count = 0usize;
            for song in &songs {
                if store_search_song(db, backend, song).await.is_ok() {
                    count += 1;
                }
            }
            stored_total += count;
            if (songs.len() as usize) < page_size {
                break;
            }
        }
    }
    info!("seed sweep: backend {} stored {} songs", backend.name, stored_total);
    Ok(stored_total)
}

/// Upsert one search3 song row into the cache (track + its album + artist),
/// reusing the same schema/ids the refresh walk stores.
async fn store_search_song(
    db: &sqlx::SqlitePool,
    backend: &BackendClient,
    song: &serde_json::Value,
) -> Result<(), Box<dyn std::error::Error>> {
    let original_id = song.get("id").and_then(|v| v.as_str()).unwrap_or_default().to_string();
    if original_id.is_empty() {
        return Err("song without id".into());
    }
    let title = song.get("title").and_then(|v| v.as_str()).unwrap_or_default().to_string();
    let artist = song.get("artist").and_then(|v| v.as_str()).map(|s| s.to_string());
    let album = song.get("album").and_then(|v| v.as_str()).map(|s| s.to_string());
    let artist_id = song.get("artistId").and_then(|v| v.as_str()).map(|s| s.to_string());
    let album_id = song.get("albumId").and_then(|v| v.as_str()).map(|s| s.to_string());
    let track = song.get("track").and_then(|v| v.as_i64());
    let duration = song.get("duration").and_then(|v| v.as_i64());
    let suffix = song.get("suffix").and_then(|v| v.as_str()).map(|s| s.to_string());
    let content_type = song.get("contentType").and_then(|v| v.as_str()).map(|s| s.to_string());
    let mut data = song.clone();
    data.namespace_ids(backend.index);
    let namespaced = encode_id(backend.index, &original_id);
    if let Some(artist_name) = &artist {
        let artist_original = artist_id.clone().unwrap_or_else(|| artist_name.clone());
        let mut adata = data.clone();
        adata.namespace_ids(backend.index);
        db::upsert_artist(
            db,
            &encode_id(backend.index, &artist_original),
            backend.index,
            &artist_original,
            artist_name,
            1,
            &serde_json::to_string(&adata)?,
        )
        .await?;
    }
    if let Some(album) = &album {
        if let Some(album_id) = &album_id {
            db::upsert_album(
                db,
                &encode_id(backend.index, album_id),
                backend.index,
                album_id,
                album,
                artist.as_deref(),
                artist_id.as_deref(),
                song.get("year").and_then(|v| v.as_i64()),
                song.get("genre").and_then(|v| v.as_str()),
                1,
                0,
                &serde_json::to_string(&data)?,
            )
            .await?;
        }
    }
    db::upsert_track(
        db,
        &namespaced,
        backend.index,
        &original_id,
        &title,
        artist.as_deref(),
        album.as_deref(),
        album_id.as_deref(),
        track,
        duration,
        song.get("bitRate").and_then(|v| v.as_i64()),
        content_type.as_deref(),
        suffix.as_deref(),
        &serde_json::to_string(&data)?,
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod seed_sweep_tests {
    use super::*;
    use serde_json::json;
    use crate::proxy::backend::BackendClient;
    use crate::proxy::backend::AuthMode;
    use std::sync::Arc;
    use std::sync::Mutex;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn test_db() -> sqlx::SqlitePool {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        sqlx::query("INSERT INTO backends (idx, name, url) VALUES (1, 'dz', 'http://dz')")
            .execute(&pool)
            .await
            .unwrap();
        pool
    }

    // Mock fiesta: search3 with query=a → page 0: two songs; page 1: zero.
    async fn mock_fiesta(mut requests: Arc<Mutex<Vec<String>>>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                let requests = requests.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    if sock.read(&mut buf).await.is_err() { return; }
                    let req = String::from_utf8_lossy(&buf).to_string();
                    let page1 = &req.contains("songOffset=1");
                    let term_a = &req.contains("query=a&");
                    requests.lock().unwrap().push(req.clone());
                    let songs = if !*term_a || *page1 { json!([]) } else {
                        json!([
                            {"id": "dz-1", "title": "Seed Song One", "artist": "Seed Artist", "album": "Seed Album", "albumId": "alb-1", "duration": 100, "track": 1, "suffix": "flac", "contentType": "audio/flac"},
                            {"id": "dz-2", "title": "Seed Song Two", "artist": "Seed Artist", "album": "Seed Album", "albumId": "alb-1", "duration": 110, "track": 2, "suffix": "flac", "contentType": "audio/flac"}
                        ])
                    };
                    let body = json!({"subsonic-response": {"status": "ok", "searchResult3": {"song": songs}}}).to_string();
                    let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body);
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        format!("http://{addr}")
    }

    // RED (written before implementation): a passthrough backend with an
    // enumeration-less shim must still populate the cache — the sweep walks
    // broad search terms page by page. Live incident: fiestas only reported
    // their downloaded items, so ink's sync enumeration saw ~11 songs.
    #[tokio::test]
    async fn seed_sweep_populates_cache_from_search_pages() {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let url = mock_fiesta(requests.clone()).await;
        let backend = BackendClient::new(
            1, "dz".into(), url, AuthMode::Passthrough, 10, None,
            crate::config::SortExpectation::None, 0.0,
        );
        let db = test_db().await;
        let stored = seed_sweep(&db, &backend, 2, 50).await.unwrap();
        assert_eq!(stored, 2, "page 0 seeds 2 songs");
        let (artists, albums, tracks) = crate::cache::db::cache_stats(&db).await.unwrap();
        assert!(artists >= 1 && albums >= 1 && tracks == 2, "cache populated: {artists}/{albums}/{tracks}");
    }
}
