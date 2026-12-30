use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::Response;
use sqlx;
use tracing::{debug, warn};

use crate::cache::db as cache_db;
use crate::dedup::resolver;
use crate::error::FugueError;
use crate::id::is_dedup_id;
use crate::proxy::backend::{AuthSource, BackendClient};
use crate::proxy::navidrome;
use crate::proxy::router::route_to_backend;
use crate::proxy::stream::proxy_stream;
use crate::social::bandwidth;
use crate::social::collab_playlist;
use crate::state::AppState;
use crate::subsonic::params::SubsonicParams;
use crate::subsonic::session::FlexAuth;

/// Build the params vec for a stream/download/coverArt request.
fn build_stream_params<'a>(
    original_id: &'a str,
    extra: &'a [(String, String)],
) -> Vec<(&'a str, &'a str)> {
    let mut params = vec![("id", original_id)];
    for (k, v) in extra {
        params.push((k.as_str(), v.as_str()));
    }
    params
}

/// Stream with fallback: for dedup IDs, try sources in health-adjusted score order.
/// If the best source fails to stream, try the next one.
fn range_header(headers: &HeaderMap) -> Option<String> {
    headers
        .get(axum::http::header::RANGE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
}

async fn stream_with_fallback(
    state: &AppState,
    id: &str,
    endpoint: &str,
    extra: &[(String, String)],
    range: Option<&str>,
    auth: &AuthSource,
) -> Result<Response, FugueError> {
    // Check if this is a remote track (from a friend's collaborative playlist)
    if let Some((owner_node, remote_track_id)) = collab_playlist::decode_remote_track_id(id) {
        let my_node = state.node_id().unwrap_or_default();
        if owner_node == my_node {
            // Track is ours — stream directly from our backend
            debug!("stream collab track (ours) track={}", remote_track_id);
            let (backend, original_id) = route_to_backend(state, &remote_track_id)?;
            let params = build_stream_params(&original_id, extra);
            return proxy_stream(backend, endpoint, &params, range, auth).await;
        }
        debug!(
            "stream remote {} from node={} track={}",
            endpoint, owner_node, remote_track_id
        );
        return stream_from_friend(state, &owner_node, &remote_track_id, endpoint).await;
    }

    if is_dedup_id(id) {
        debug!("stream resolving dedup id={}", id);

        let mut sources = resolver::resolve_best_sources(state.db(), id).await?;
        if sources.is_empty() {
            return Err(FugueError::NotFound("No sources for dedup track".into()));
        }

        // Sort by health-adjusted score: unavailable backends last, then by score - latency penalty
        sources.sort_by(|a, b| {
            let a_health = state.health().get(a.backend_idx);
            let b_health = state.health().get(b.backend_idx);

            match (a_health.available, b_health.available) {
                (true, false) => return std::cmp::Ordering::Less,
                (false, true) => return std::cmp::Ordering::Greater,
                _ => {}
            }

            let a_adjusted = a.score - (a_health.latency_ms as f64 * 0.1);
            let b_adjusted = b.score - (b_health.latency_ms as f64 * 0.1);
            b_adjusted
                .partial_cmp(&a_adjusted)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        // Try each source, fall back on stream failure
        let mut last_err = None;
        for source in &sources {
            let Ok((backend, original_id)) = route_to_backend(state, &source.namespaced_id) else {
                continue;
            };

            let health = state.health().get(backend.index);
            debug!(
                "stream dedup trying backend={} score={:.0} latency={}ms available={}",
                backend.name, source.score, health.latency_ms, health.available
            );

            let suffix = cache_db::track_suffix(state.db(), &source.namespaced_id).await;
            match proxy_stream_prefer_file(
                state,
                backend,
                endpoint,
                &original_id,
                extra,
                range,
                suffix.as_deref(),
                auth,
            )
            .await
            {
                Ok(resp) => return Ok(resp),
                Err(e) => {
                    warn!(
                        "stream dedup backend={} failed, trying next: {}",
                        backend.name, e
                    );
                    last_err = Some(e);
                }
            }
        }

        Err(last_err.unwrap_or_else(|| FugueError::NotFound("All dedup sources failed".into())))
    } else {
        // Regular ID — try direct route first. For a downloader backend
        // (the knob marks downloaders), an existing navidrome twin is
        // preferred: navidrome is the playback overlay (D4), the downloader
        // is bytes-of-last-resort.
        let (backend, original_id) = route_to_backend(state, id)?;
        if backend.navidrome_instance {
            match navidrome_overlay_source(state, id).await {
                Ok(Some((nav_backend, nav_original_id))) => {
                    debug!(
                        "stream overlay id={} -> navidrome twin on {}",
                        id, nav_backend.name
                    );
                    // Decode to the twin's RAW id for the wire: backends
                    // receive plain Subsonic ids, namespacing is fugue-internal
                    // scoping only (same as the dedup/sibling paths). Twin
                    // unroutable (bad index/name mapping) → fall through to the
                    // regular path below rather than failing the request.
                    let nav_raw_id = route_to_backend(state, &nav_original_id)
                        .map(|(_, raw)| raw)
                        .ok();
                    if let Some(nav_raw_id) = nav_raw_id {
                        let nav_suffix =
                            cache_db::track_suffix(state.db(), &nav_original_id).await;
                        match proxy_stream_prefer_file(
                            state,
                            nav_backend,
                            endpoint,
                            &nav_raw_id,
                            extra,
                            range,
                            nav_suffix.as_deref(),
                            auth,
                        )
                        .await
                        {
                            Ok(resp) => return Ok(resp),
                            Err(e) => {
                                warn!(
                                    "stream overlay backend={} failed, falling back: {}",
                                    nav_backend.name, e
                                );
                            }
                        }
                    }
                }
                Ok(None) => {}
                Err(e) => debug!("stream overlay lookup failed, falling back: {}", e),
            }
        }
        debug!("stream id={} -> backend={}", id, backend.name);
        let suffix = cache_db::track_suffix(state.db(), id).await;
        match proxy_stream_prefer_file(
            state,
            backend,
            endpoint,
            &original_id,
            extra,
            range,
            suffix.as_deref(),
            auth,
        )
        .await
        {
            Ok(resp) => Ok(resp),
            Err(e) => {
                // Primary backend failed — check if this track has dedup siblings
                warn!(
                    "stream backend={} failed: {}, checking dedup fallback",
                    backend.name, e
                );

                if let Ok(Some(dedup_members)) = find_dedup_siblings(state, id).await {
                    for sibling_id in &dedup_members {
                        if sibling_id == id {
                            continue;
                        }
                        let Ok((sib_backend, sib_original_id)) =
                            route_to_backend(state, sibling_id)
                        else {
                            continue;
                        };
                        if !state.health().is_available(sib_backend.index) {
                            debug!(
                                "stream dedup fallback skipping unavailable backend={}",
                                sib_backend.name
                            );
                            continue;
                        }
                        debug!("stream dedup fallback trying backend={}", sib_backend.name);
                        let suffix = cache_db::track_suffix(state.db(), sibling_id).await;
                        match proxy_stream_prefer_file(
                            state,
                            sib_backend,
                            endpoint,
                            &sib_original_id,
                            extra,
                            range,
                            suffix.as_deref(),
                            auth,
                        )
                        .await
                        {
                            Ok(resp) => return Ok(resp),
                            Err(e2) => {
                                warn!(
                                    "stream dedup fallback backend={} also failed: {}",
                                    sib_backend.name, e2
                                );
                            }
                        }
                    }
                }

                Err(e)
            }
        }
    }
}

/// How one `stream` call is sent to Subfin.
///
/// Subfin byte-seeks only the original file (`PhysicalFile`). A `format`,
/// `maxBitRate`, or `timeOffset` turns the request into a Jellyfin transcode,
/// and Jellyfin ignores `Range` on that transcode (200 from the start, or
/// 416). OpenSubsonic seeking of a transcode is `timeOffset`.
struct StreamPlan {
    extra: Vec<(String, String)>,
    range: Option<String>,
    /// Transcode returned 200 for a `Range`. Try the file and use it when
    /// that answer is a real partial response.
    retry_file_when_range_ignored: bool,
    file_extra: Vec<(String, String)>,
    /// The transcode request failed. Try the file. A positioned `timeOffset`
    /// seek never takes this path: replaying the start of the file is what
    /// made seeking look broken.
    fallback_to_file: bool,
    file_range: Option<String>,
}

fn plan_stream(
    extra: &[(String, String)],
    range: Option<&str>,
    suffix: Option<&str>,
) -> StreamPlan {
    let file_extra = strip_transcode(extra);
    let range_owned = range.map(str::to_string);
    let offset = positive_time_offset(extra);

    // The client asked for a codec this file already is, and did not ask to
    // shrink it. Subfin would transcode anyway, which disables byte seeking.
    // Serve the file. A `timeOffset` without a `Range` is still forwarded:
    // that is a real seek, and Subfin starts the transcode at that time.
    if codec_matches(suffix, param(extra, "format").as_deref()) && !positive_max_bit_rate(extra) {
        let mut direct = file_extra.clone();
        if range.is_none() {
            if let Some(value) = param(extra, "timeOffset") {
                direct.push(("timeOffset".into(), value));
            }
        }
        return StreamPlan {
            extra: direct,
            range: range_owned,
            retry_file_when_range_ignored: false,
            file_extra,
            fallback_to_file: false,
            file_range: None,
        };
    }

    if offset > 0 {
        return StreamPlan {
            extra: extra.to_vec(),
            range: None,
            retry_file_when_range_ignored: false,
            file_extra,
            fallback_to_file: false,
            file_range: None,
        };
    }

    let transcode = asks_for_transcode(extra);
    StreamPlan {
        extra: extra.to_vec(),
        range: range_owned.clone(),
        retry_file_when_range_ignored: transcode && range.is_some(),
        file_extra,
        fallback_to_file: transcode,
        file_range: range_owned,
    }
}

/// Subfin turns `format` / `maxBitRate` into a Jellyfin transcode and forwards
/// that call's HTTP status. A 404 there is often the transcode, not the file.
#[allow(clippy::too_many_arguments)]
async fn proxy_stream_prefer_file(
    state: &AppState,
    backend: &BackendClient,
    endpoint: &str,
    original_id: &str,
    extra: &[(String, String)],
    range: Option<&str>,
    file_suffix: Option<&str>,
    auth: &AuthSource,
) -> Result<Response, FugueError> {
    if endpoint != "stream" && endpoint != "download" {
        let params = build_stream_params(original_id, extra);
        return proxy_stream(backend, endpoint, &params, range, auth).await;
    }

    let plan = if endpoint == "stream" {
        plan_stream(extra, range, file_suffix)
    } else {
        // download: byte-range of the raw file, no transcode logic.
        StreamPlan {
            extra: extra.to_vec(),
            range: range.map(str::to_string),
            retry_file_when_range_ignored: false,
            file_extra: Vec::new(),
            fallback_to_file: false,
            file_range: None,
        }
    };

    // Completion signal for the navidrome scan trigger: a successful
    // non-ranged (whole-file) response. A ranged request is a client seek on
    // an already-downloaded file; a download just completed is always the
    // full file. The scheduler is debounced, so this stays cheap.
    let full_completion = range.is_none();

    let params = build_stream_params(original_id, &plan.extra);
    debug!(
        "stream plan backend={} id={} range={} time_seek={} file_suffix={:?}",
        backend.name,
        original_id,
        plan.range.is_some(),
        param(&plan.extra, "timeOffset").is_some(),
        file_suffix
    );
    match proxy_stream(backend, endpoint, &params, plan.range.as_deref(), auth).await {
        Ok(resp) if plan.retry_file_when_range_ignored && range_ignored(&resp) => {
            warn!(
                "stream backend={} id={} ignored Range on a transcode; trying the original file",
                backend.name, original_id
            );
            let file_params = build_stream_params(original_id, &plan.file_extra);
            match proxy_stream(
                backend,
                endpoint,
                &file_params,
                plan.file_range.as_deref(),
                auth,
            )
            .await
            {
                Ok(file_resp) if !range_ignored(&file_resp) => Ok(file_resp),
                Ok(_) => Ok(resp),
                Err(err) => {
                    debug!(
                        "stream backend={} original-file range retry failed: {}",
                        backend.name, err
                    );
                    Ok(resp)
                }
            }
        }
        Ok(resp) => {
            if full_completion {
                schedule_navidrome_scan(state, backend);
            }
            Ok(resp)
        }
        Err(err) if plan.fallback_to_file => {
            warn!(
                "stream backend={} id={} failed ({}); retrying the original file",
                backend.name, original_id, err
            );
            let file_params = build_stream_params(original_id, &plan.file_extra);
            proxy_stream(
                backend,
                endpoint,
                &file_params,
                plan.file_range.as_deref(),
                auth,
            )
            .await
        }
        Err(err) => Err(err),
    }
}

/// A full file just streamed/downloaded through a downloader backend (the
/// knob `navidrome_instance = true` marks downloaders): the bytes now exist
/// in the directory navidrome mounts, so schedule the debounced scan+refresh
/// against the scan targets (the navidrome instances). No-op when no target
/// exists, and never blocking the response.
fn schedule_navidrome_scan(state: &AppState, backend: &BackendClient) {
    if !backend.navidrome_instance {
        return;
    }
    if !state.backends().iter().any(|b| b.is_scan_target()) {
        return;
    }
    state.scan_scheduler().schedule(
        state.db().clone(),
        state.backends().to_vec(),
    );
}

fn range_ignored(resp: &Response) -> bool {
    resp.status() == axum::http::StatusCode::OK
        && !resp
            .headers()
            .contains_key(axum::http::header::CONTENT_RANGE)
}

fn strip_transcode(extra: &[(String, String)]) -> Vec<(String, String)> {
    extra
        .iter()
        .filter(|(key, _)| !matches!(key.as_str(), "format" | "maxBitRate" | "timeOffset"))
        .cloned()
        .collect()
}

fn param(extra: &[(String, String)], key: &str) -> Option<String> {
    extra
        .iter()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.clone())
}

fn positive_time_offset(extra: &[(String, String)]) -> u64 {
    param(extra, "timeOffset")
        .and_then(|value| value.parse().ok())
        .unwrap_or(0)
}

fn positive_max_bit_rate(extra: &[(String, String)]) -> bool {
    param(extra, "maxBitRate")
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0)
        > 0
}

/// Empty or `raw` format means "the file". Otherwise the suffix has to be the
/// codec the client asked for (`m4a` counts as `aac`).
fn codec_matches(suffix: Option<&str>, format: Option<&str>) -> bool {
    let Some(format) = format.filter(|value| !value.is_empty() && *value != "raw") else {
        return true;
    };
    let Some(suffix) = suffix else {
        return false;
    };
    let suffix = suffix.trim().trim_start_matches('.').to_ascii_lowercase();
    let format = format.to_ascii_lowercase();
    suffix == format
        || matches!(
            (suffix.as_str(), format.as_str()),
            ("m4a", "aac") | ("mp4", "aac") | ("oga", "ogg")
        )
}

fn asks_for_transcode(extra: &[(String, String)]) -> bool {
    extra.iter().any(|(key, value)| {
        matches!(key.as_str(), "format" | "maxBitRate" | "timeOffset")
            && !value.is_empty()
            && value != "raw"
            && value != "0"
    })
}

/// The playback overlay: resolve the ext- id's navidrome twin, if any, when
/// the track has already been cataloged by the navidrome instance (the scan
/// target).
/// Conservative by design: a single healthy twin whose duration is within
/// 5 s of the ext- id's is the only match — anything else falls through to
/// the downloader (covers and rerecorded versions must not cross-match).
/// Navidrome never affects search positioning; this touches playback only.
async fn navidrome_overlay_source<'a>(
    state: &'a AppState,
    id: &str,
) -> Result<Option<(&'a BackendClient, String)>, FugueError> {
    // Twin lives on the navidrome instance(s): the scan targets, not the
    // knob-marked downloaders.
    let nav_indices: Vec<usize> = state
        .backends()
        .iter()
        .filter(|b| b.is_scan_target())
        .map(|b| b.index)
        .collect();
    let Some(twin) = navidrome::find_nav_twin(state.db(), id, &nav_indices).await? else {
        return Ok(None);
    };
    let Some(nav_backend) = state.backend(twin.backend_idx) else {
        return Ok(None);
    };
    // Duration gate: compare the twin's cached duration against the ext-
    // id's. A cover or alternate version with the same title/artist usually
    // differs here (the fingerprint matcher is title+artist+album+track
    // based; the duration is the second opinion).
    if !durations_agree(state.db(), id, twin.duration).await {
        debug!(
            "stream overlay twin duration differs >{}s from ext- id; falling through",
            DURATION_TOLERANCE_SECS
        );
        return Ok(None);
    }
    if !state.health().is_available(twin.backend_idx) {
        debug!(
            "stream overlay backend {} unavailable; falling through",
            nav_backend.name
        );
        return Ok(None);
    }
    Ok(Some((nav_backend, twin.namespaced_id)))
}

const DURATION_TOLERANCE_SECS: i64 = 5;

async fn durations_agree(
    db: &sqlx::SqlitePool,
    ext_id: &str,
    twin_duration: Option<i64>,
) -> bool {
    let (Some(twin), Some(ext)) = (twin_duration, cache_db::track_duration(db, ext_id).await)
    else {
        // Either side unknown: no second opinion. Conservative = fall through.
        return false;
    };
    (twin - ext).abs() <= DURATION_TOLERANCE_SECS
}

/// Find all sibling namespaced IDs for a track that belongs to a dedup group.
async fn find_dedup_siblings(
    state: &AppState,
    namespaced_id: &str,
) -> Result<Option<Vec<String>>, FugueError> {
    let rows: Vec<(String,)> = sqlx::query_as(
        "SELECT dm2.namespaced_id FROM dedup_members dm1
         JOIN dedup_members dm2 ON dm2.fingerprint = dm1.fingerprint
         WHERE dm1.namespaced_id = ?
         ORDER BY dm2.score DESC",
    )
    .bind(namespaced_id)
    .fetch_all(state.db())
    .await?;

    if rows.len() <= 1 {
        return Ok(None);
    }

    Ok(Some(rows.into_iter().map(|(id,)| id).collect()))
}

pub async fn stream(
    auth: FlexAuth,
    State(state): State<AppState>,
    headers: HeaderMap,
    params: SubsonicParams,
) -> Result<Response, FugueError> {
    let id = params.raw.get("id").ok_or_else(|| FugueError::Subsonic {
        code: 10,
        message: "Missing required parameter: id".into(),
    })?;

    let mut extra = Vec::new();
    if let Some(v) = params.raw.get("maxBitRate") {
        extra.push(("maxBitRate".into(), v.clone()));
    }
    if let Some(v) = params.raw.get("format") {
        extra.push(("format".into(), v.clone()));
    }
    if let Some(v) = params.raw.get("timeOffset") {
        extra.push(("timeOffset".into(), v.clone()));
    }
    if let Some(v) = params.raw.get("estimatedContentLength") {
        extra.push(("estimatedContentLength".into(), v.clone()));
    }

    let range = range_header(&headers);
    stream_with_fallback(
        &state,
        id,
        "stream",
        &extra,
        range.as_deref(),
        &auth.auth_source(),
    )
    .await
}

pub async fn download(
    auth: FlexAuth,
    State(state): State<AppState>,
    headers: HeaderMap,
    params: SubsonicParams,
) -> Result<Response, FugueError> {
    let id = params.raw.get("id").ok_or_else(|| FugueError::Subsonic {
        code: 10,
        message: "Missing required parameter: id".into(),
    })?;

    let range = range_header(&headers);
    stream_with_fallback(
        &state,
        id,
        "download",
        &[],
        range.as_deref(),
        &auth.auth_source(),
    )
    .await
}

pub async fn get_cover_art(
    auth: FlexAuth,
    State(state): State<AppState>,
    headers: HeaderMap,
    params: SubsonicParams,
) -> Result<Response, FugueError> {
    let id = params.raw.get("id").ok_or_else(|| FugueError::Subsonic {
        code: 10,
        message: "Missing required parameter: id".into(),
    })?;

    let mut extra = Vec::new();
    if let Some(v) = params.raw.get("size") {
        extra.push(("size".into(), v.clone()));
    }

    let range = range_header(&headers);
    stream_with_fallback(
        &state,
        id,
        "getCoverArt",
        &extra,
        range.as_deref(),
        &auth.auth_source(),
    )
    .await
}

/// Stream a track from a friend's Fugue node via Iroh QUIC.
async fn stream_from_friend(
    state: &AppState,
    owner_node: &str,
    track_id: &str,
    endpoint_type: &str,
) -> Result<Response, FugueError> {
    let endpoint = state.iroh().ok_or_else(|| {
        FugueError::Internal("Social not enabled — cannot stream from friend".into())
    })?;

    debug!(
        "stream_from_friend connecting to {} for track {}",
        owner_node, track_id
    );

    // Look up the friend's ticket to get their full address (relay + direct IPs)
    let friend = crate::social::friends::list_friends(state.db())
        .await?
        .into_iter()
        .find(|f| f.public_key == owner_node);

    let addr = if let Some(f) = friend {
        match crate::social::node::parse_ticket(&f.ticket) {
            Ok(addr) => {
                // Register address so endpoint knows how to reach them
                let memory_lookup = iroh::address_lookup::MemoryLookup::default();
                memory_lookup.add_endpoint_info(addr.clone());
                endpoint.address_lookup().add(memory_lookup);
                debug!(
                    "stream_from_friend registered friend address with {} addrs",
                    addr.addrs.len()
                );
                addr
            }
            Err(_) => {
                let node_id: iroh::PublicKey = owner_node.parse().map_err(|_| {
                    FugueError::Internal(format!("Invalid friend node ID: {owner_node}"))
                })?;
                iroh_base::EndpointAddr {
                    id: node_id,
                    addrs: Default::default(),
                }
            }
        }
    } else {
        let node_id: iroh::PublicKey = owner_node
            .parse()
            .map_err(|_| FugueError::Internal(format!("Invalid friend node ID: {owner_node}")))?;
        iroh_base::EndpointAddr {
            id: node_id,
            addrs: Default::default(),
        }
    };

    debug!("stream_from_friend attempting QUIC connect...");

    let conn = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        endpoint.connect(addr, crate::social::node::FUGUE_ALPN),
    )
    .await
    .map_err(|_| FugueError::Backend("Connect to friend timed out after 10s".into()))?
    .map_err(|e| FugueError::Backend(format!("Cannot connect to friend: {e}")))?;

    debug!("stream_from_friend connected, opening stream...");

    let (mut send, recv) = conn
        .open_bi()
        .await
        .map_err(|e| FugueError::Backend(format!("Cannot open stream to friend: {e}")))?;

    let request = if endpoint_type == "getCoverArt" {
        debug!("stream_from_friend sending StreamCoverArt request...");
        crate::social::protocol::RequestMessage::StreamCoverArt {
            track_id: track_id.to_string(),
        }
    } else {
        // Select quality based on measured bandwidth + config
        let measured_kbps = state.bandwidth().effective_kbps(owner_node);
        let streaming_config = &state.config().social.streaming;
        let (max_bitrate, format) = bandwidth::select_quality(
            measured_kbps,
            0, // sender cap is applied on sender side
            "raw",
            streaming_config.preferred_bitrate,
            &streaming_config.preferred_format,
        );

        let br = max_bitrate.unwrap_or(0);
        let fmt = format.unwrap_or_default();
        debug!(
            "stream_from_friend quality: measured={}kbps -> maxBitRate={} format={}",
            measured_kbps, br, fmt
        );

        crate::social::protocol::RequestMessage::StreamTrack {
            track_id: track_id.to_string(),
            max_bitrate: br,
            format: fmt,
        }
    };
    let request_bytes = serde_json::to_vec(&request)
        .map_err(|e| FugueError::Internal(format!("serialize request: {e}")))?;
    send.write_all(&request_bytes)
        .await
        .map_err(|e| FugueError::Backend(format!("write to friend: {e}")))?;
    send.finish()
        .map_err(|e| FugueError::Backend(format!("finish send: {e}")))?;

    debug!("stream_from_friend streaming audio from friend...");

    // Stream the QUIC recv directly to the client as a chunked response.
    // Track bytes and time for passive bandwidth measurement.
    let bw_tracker = state.bandwidth().clone();
    let peer_id = owner_node.to_string();
    let start_time = std::time::Instant::now();
    let bytes_counter = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let bytes_counter_clone = bytes_counter.clone();

    let stream = futures::stream::unfold(
        (recv, bw_tracker, peer_id, start_time, bytes_counter_clone),
        |(mut recv, tracker, peer_id, start, counter)| async move {
            let mut buf = vec![0u8; 64 * 1024];
            match recv.read(&mut buf).await {
                Ok(Some(n)) => {
                    buf.truncate(n);
                    counter.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
                    Some((
                        Ok::<_, std::io::Error>(bytes::Bytes::from(buf)),
                        (recv, tracker, peer_id, start, counter),
                    ))
                }
                Ok(None) => {
                    // Stream complete — update bandwidth measurement
                    let total = counter.load(std::sync::atomic::Ordering::Relaxed);
                    let elapsed = start.elapsed();
                    if total > 0 && elapsed.as_millis() > 0 {
                        tracker.update_from_stream(&peer_id, total, elapsed);
                    }
                    None
                }
                Err(_) => {
                    // Also measure on error
                    let total = counter.load(std::sync::atomic::Ordering::Relaxed);
                    let elapsed = start.elapsed();
                    if total > 0 && elapsed.as_millis() > 0 {
                        tracker.update_from_stream(&peer_id, total, elapsed);
                    }
                    None
                }
            }
        },
    );

    let body = axum::body::Body::from_stream(stream);

    let content_type = if endpoint_type == "getCoverArt" {
        "image/jpeg"
    } else {
        "audio/mpeg"
    };

    Ok(axum::response::Response::builder()
        .header("content-type", content_type)
        .body(body)
        .map_err(|e| FugueError::Internal(format!("build response: {e}")))?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pairs(items: &[(&str, &str)]) -> Vec<(String, String)> {
        items
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect()
    }

    #[test]
    fn time_offset_seek_is_not_rewound_to_the_start_of_the_file() {
        let extra = pairs(&[("format", "mp3"), ("timeOffset", "90")]);
        let plan = plan_stream(&extra, Some("bytes=0-"), Some("flac"));
        assert!(plan.range.is_none());
        assert!(!plan.fallback_to_file);
        assert_eq!(param(&plan.extra, "timeOffset").as_deref(), Some("90"));
        assert_eq!(param(&plan.extra, "format").as_deref(), Some("mp3"));
    }

    #[test]
    fn same_codec_range_seeks_the_file_instead_of_a_transcode() {
        let extra = pairs(&[("format", "mp3"), ("timeOffset", "90")]);
        let plan = plan_stream(&extra, Some("bytes=1000-"), Some("mp3"));
        assert_eq!(plan.range.as_deref(), Some("bytes=1000-"));
        assert!(param(&plan.extra, "format").is_none());
        assert!(param(&plan.extra, "timeOffset").is_none());
        assert!(!plan.fallback_to_file);
    }

    #[test]
    fn same_codec_without_a_range_keeps_a_time_seek() {
        let extra = pairs(&[("format", "mp3"), ("timeOffset", "40")]);
        let plan = plan_stream(&extra, None, Some(".mp3"));
        assert!(plan.range.is_none());
        assert!(param(&plan.extra, "format").is_none());
        assert_eq!(param(&plan.extra, "timeOffset").as_deref(), Some("40"));
    }

    #[test]
    fn a_smaller_bitrate_stays_a_transcode() {
        let extra = pairs(&[("format", "mp3"), ("maxBitRate", "128")]);
        let plan = plan_stream(&extra, None, Some("mp3"));
        assert_eq!(param(&plan.extra, "format").as_deref(), Some("mp3"));
        assert_eq!(param(&plan.extra, "maxBitRate").as_deref(), Some("128"));
        assert!(plan.fallback_to_file);
    }

    #[test]
    fn ignored_transcode_range_retries_the_file() {
        let extra = pairs(&[("format", "mp3")]);
        let plan = plan_stream(&extra, Some("bytes=500-"), Some("flac"));
        assert!(plan.retry_file_when_range_ignored);
        assert!(param(&plan.file_extra, "format").is_none());
        assert_eq!(plan.file_range.as_deref(), Some("bytes=500-"));
    }

    // --- Playback overlay (nav-first) ---

    mod overlay {
        use super::*;
        use crate::dedup::matcher;
        use crate::id::encode_id;
        use sqlx::SqlitePool;

        async fn test_db() -> SqlitePool {
            let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
            sqlx::migrate!("./migrations").run(&pool).await.unwrap();
            // tracks.backend_idx has an FK to backends(idx); register the rows
            // the tests reference (0, 1, 2) so track seeds satisfy it.
            for (idx, name) in [(0, "nav"), (1, "dz"), (2, "dz2")] {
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

        async fn seed_track(
            db: &SqlitePool,
            backend_idx: usize,
            raw_id: &str,
            title: &str,
            artist: &str,
            album: &str,
            track: Option<i64>,
            duration: Option<i64>,
        ) -> String {
            let namespaced = encode_id(backend_idx, raw_id);
            crate::cache::db::upsert_track(
                db,
                &namespaced,
                backend_idx,
                raw_id,
                title,
                Some(artist),
                Some(album),
                None,
                track,
                duration,
                Some(320),
                Some("audio/flac"),
                Some("flac"),
                "{}",
            )
            .await
            .unwrap();
            namespaced
        }

        // RED (written before implementation): with a navidrome twin in the
        // dedup group, resolve returns the nav member first when nav is
        // healthy; falls through when nav is unavailable.
        #[tokio::test]
        async fn single_nav_twin_is_resolved() {
            let db = test_db().await;
            let ext = seed_track(
                &db, 1, "dz-track-1", "Rockin' Around The Christmas Tree",
                "Brenda Lee", "Merry Christmas From Brenda Lee", Some(1), Some(165),
            )
            .await;
            let nav = seed_track(
                &db, 0, "nav-track-1", "Rockin' Around The Christmas Tree",
                "Brenda Lee", "Merry Christmas From Brenda Lee", Some(1), Some(166),
            )
            .await;
            let fingerprint = matcher::track_fingerprint(
                "Brenda Lee",
                "Merry Christmas From Brenda Lee",
                "Rockin' Around The Christmas Tree",
                Some(1),
            );
            matcher::upsert_dedup_group(&db, &fingerprint, "track").await.unwrap();
            matcher::upsert_dedup_member(&db, &fingerprint, &ext, 1, Some(320), Some("flac"))
                .await
                .unwrap();
            matcher::upsert_dedup_member(&db, &fingerprint, &nav, 0, Some(256), Some("m4a"))
                .await
                .unwrap();

            let twin = navidrome::find_nav_twin(&db, &ext, &[0]).await.unwrap().unwrap();
            assert_eq!(twin.namespaced_id, nav);
            assert_eq!(twin.backend_idx, 0);
        }

        // RED: two distinct songs (same artist+title, different album/track
        // number — the two Brenda Lee entries) must not cross-match. Their
        // fingerprints differ, so each resolves to its own twin or none.
        #[tokio::test]
        async fn same_title_different_album_do_not_cross_match() {
            let db = test_db().await;
            let fp_a = matcher::track_fingerprint(
                "Brenda Lee",
                "Merry Christmas From Brenda Lee",
                "Rockin' Around The Christmas Tree",
                Some(5),
            );
            let fp_b = matcher::track_fingerprint(
                "Brenda Lee",
                "Rockin' Around The Christmas Tree (single)",
                "Rockin' Around The Christmas Tree",
                Some(1),
            );
            assert_ne!(fp_a, fp_b, "distinct albums/track numbers must not share a fingerprint");

            // And the twin lookup itself never reaches across fingerprints:
            // a member of group A is not returned as the twin of a group-B id.
            let a = seed_track(
                &db, 1, "dz-a", "Rockin' Around The Christmas Tree",
                "Brenda Lee", "Merry Christmas From Brenda Lee", Some(5), Some(165),
            )
            .await;
            let b = seed_track(
                &db, 0, "nav-b", "Rockin' Around The Christmas Tree",
                "Brenda Lee", "Rockin' Around The Christmas Tree (single)", Some(1), Some(128),
            )
            .await;
            matcher::upsert_dedup_group(&db, &fp_a, "track").await.unwrap();
            matcher::upsert_dedup_member(&db, &fp_a, &a, 1, None, None).await.unwrap();
            matcher::upsert_dedup_group(&db, &fp_b, "track").await.unwrap();
            matcher::upsert_dedup_member(&db, &fp_b, &b, 0, None, None).await.unwrap();

            let twin = navidrome::find_nav_twin(&db, &a, &[0]).await.unwrap();
            assert!(
                twin.is_none(),
                "group-A id must not resolve to the group-B nav twin"
            );
        }

        // RED: conservative fallbacks — more than one nav candidate, or a nav
        // duration differing >5 s from the ext- id's, resolves to no twin
        // (the caller then serves fiesta bytes).
        #[tokio::test]
        async fn multiple_nav_candidates_refuse_to_pick() {
            let db = test_db().await;
            let ext = seed_track(
                &db, 1, "dz-x", "Same Song", "Same Artist", "Same Album", Some(1), Some(200),
            )
            .await;
            let nav1 = seed_track(
                &db, 0, "nav-1", "Same Song", "Same Artist", "Same Album", Some(1), Some(200),
            )
            .await;
            let nav2 = seed_track(
                &db, 2, "nav-2", "Same Song", "Same Artist", "Same Album", Some(1), Some(200),
            )
            .await;
            let fingerprint =
                matcher::track_fingerprint("Same Artist", "Same Album", "Same Song", Some(1));
            matcher::upsert_dedup_group(&db, &fingerprint, "track").await.unwrap();
            matcher::upsert_dedup_member(&db, &fingerprint, &ext, 1, None, None).await.unwrap();
            matcher::upsert_dedup_member(&db, &fingerprint, &nav1, 0, None, None).await.unwrap();
            matcher::upsert_dedup_member(&db, &fingerprint, &nav2, 2, None, None).await.unwrap();

            let twin = navidrome::find_nav_twin(&db, &ext, &[0, 2]).await.unwrap();
            assert!(twin.is_none(), "ambiguous twin set must fall through");
        }

        #[tokio::test]
        async fn duration_beyond_tolerance_refuses_the_twin() {
            let db = test_db().await;
            let ext = seed_track(
                &db, 1, "dz-d", "Live Version", "Artist", "Album", Some(1), Some(180),
            )
            .await;
            let nav = seed_track(
                &db, 0, "nav-d", "Live Version", "Artist", "Album", Some(1), Some(300),
            )
            .await;
            let fingerprint =
                matcher::track_fingerprint("Artist", "Album", "Live Version", Some(1));
            matcher::upsert_dedup_group(&db, &fingerprint, "track").await.unwrap();
            matcher::upsert_dedup_member(&db, &fingerprint, &ext, 1, None, None).await.unwrap();
            matcher::upsert_dedup_member(&db, &fingerprint, &nav, 0, None, None).await.unwrap();

            let twin = navidrome::find_nav_twin(&db, &ext, &[0]).await.unwrap().unwrap();
            assert!(!durations_agree(&db, &ext, twin.duration).await,
                "120 s duration gap must refuse the twin");
        }

        #[tokio::test]
        async fn duration_within_tolerance_accepts_the_twin() {
            let db = test_db().await;
            let ext = seed_track(
                &db, 1, "dz-e", "Song", "Artist", "Album", Some(1), Some(180),
            )
            .await;
            let nav = seed_track(
                &db, 0, "nav-e", "Song", "Artist", "Album", Some(1), Some(183),
            )
            .await;
            let fingerprint = matcher::track_fingerprint("Artist", "Album", "Song", Some(1));
            matcher::upsert_dedup_group(&db, &fingerprint, "track").await.unwrap();
            matcher::upsert_dedup_member(&db, &fingerprint, &ext, 1, None, None).await.unwrap();
            matcher::upsert_dedup_member(&db, &fingerprint, &nav, 0, None, None).await.unwrap();

            let twin = navidrome::find_nav_twin(&db, &ext, &[0]).await.unwrap().unwrap();
            assert!(durations_agree(&db, &ext, twin.duration).await);
        }

        #[tokio::test]
        async fn missing_duration_on_either_side_refuses() {
            let db = test_db().await;
            // Twin known, ext- duration unknown -> no second opinion, refuse.
            assert!(!durations_agree(&db, "absent-id", Some(180)).await);
            // Ext- known, twin unknown -> refuse.
            let ext = seed_track(
                &db, 1, "dz-f", "Song", "Artist", "Album", Some(1), Some(180),
            )
            .await;
            assert!(!durations_agree(&db, &ext, None).await);
        }

        // --- Schedule gate: the knob marks DOWNLOADERS, and a full file
        // through a knob backend must schedule the scan ---

        // RED (written before implementation): schedule_navidrome_scan used
        // to early-return on knob backends (inverted condition), so the
        // trigger never fired end-to-end. A knob (fiesta) routed backend must
        // schedule; a non-knob backend must not.
        #[tokio::test]
        async fn knob_backend_completion_schedules_scan() {
            let db = test_db().await;
            let config = Config {
                server: ServerConfig {
                    host: "127.0.0.1".into(),
                    port: 0,
                    log_level: "info".into(),
                    report_version: "0.66.0".into(),
                },
                backends: vec![],
                auth: AuthConfig {
                    users: vec![],
                    relay: None,
                    internal: None,
                },
                cache: Default::default(),
                social: Default::default(),
                scoring: Default::default(),
            };
            // fiesta-dz: downloader (knob=true, passthrough); nav: the scan
            // target (non-knob, internal).
            let fiesta = fiesta_wire_client(1, "fiesta-dz", "http://fiesta-unused", true);
            let nav = fiesta_wire_client(0, "nav", "http://nav-unused", false);
            let state = AppState::new(config, vec![nav, fiesta], db, HealthRegistry::new());

            // No scan scheduled before the trigger.
            let before = state.scan_scheduler().scheduled_count();
            schedule_navidrome_scan(&state, state.backend(1).unwrap());
            let after = state.scan_scheduler().scheduled_count();
            assert_eq!(
                after, before + 1,
                "a full file through a knob downloader must schedule the scan"
            );

            // A non-knob routed backend (the navidrome instance itself) must
            // not schedule anything more.
            schedule_navidrome_scan(&state, state.backend(0).unwrap());
            assert_eq!(
                state.scan_scheduler().scheduled_count(),
                after,
                "nav-instance completions must not schedule"
            );
        }

        fn fiesta_wire_client(index: usize, name: &str, url: &str, downloader: bool) -> BackendClient {
            BackendClient::new_with_navidrome(
                index,
                name.into(),
                url.into(),
                if downloader {
                    AuthMode::Passthrough
                } else {
                    AuthMode::Internal {
                        username: "fugue-internal".into(),
                        password: "pw".into(),
                    }
                },
                10,
                None,
                crate::config::SortExpectation::None,
                0.0,
                downloader,
                None,
            )
        }

        // --- Wire-level: the twin request must carry the RAW id ---

        use crate::config::{AuthConfig, BackendConfig, Config, ServerConfig};
        use crate::health::probe::HealthRegistry;
        use crate::proxy::backend::AuthMode;
        use std::sync::{Arc, Mutex as StdMutex};

        /// Mock navidrome: records every request line it receives, answers
        /// stream with audio bytes. The test asserts the outgoing id param.
        fn mock_navidrome_wire(requests: Arc<StdMutex<Vec<String>>>) -> String {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            std::thread::spawn(move || {
                use std::io::{Read, Write};
                while let Ok((mut stream, _)) = listener.accept() {
                    let mut buf = [0u8; 8192];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    if let Some(line) = req.lines().next() {
                        requests.lock().unwrap().push(line.to_string());
                    }
                    let body = "AUDIOBYTES";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: audio/mpeg\r\ncontent-length: {}\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes());
                }
            });
            format!("http://{addr}")
        }

        fn nav_client_for(url: &str) -> BackendClient {
            BackendClient::new_with_navidrome(
                0,
                "nav".into(),
                url.into(),
                AuthMode::Internal {
                    username: "fugue-internal".into(),
                    password: "pw".into(),
                },
                15,
                None,
                crate::config::SortExpectation::None,
                0.0,
                false,
                None,
            )
        }

        fn dz_client() -> BackendClient {
            BackendClient::new(
                1,
                "dz".into(),
                "http://dz-unused".into(),
                AuthMode::Passthrough,
                10,
                None,
                crate::config::SortExpectation::None,
                0.0,
            )
        }

        // RED (written before implementation): the overlay's outgoing stream
        // request to navidrome must carry the twin's RAW id ("nav-track-1"),
        // never the namespaced id (base64 "MDpvbmF2..." would 404 upstream).
        #[tokio::test]
        async fn overlay_sends_raw_twin_id_on_the_wire() {
            let requests = Arc::new(StdMutex::new(Vec::new()));
            let nav_url = mock_navidrome_wire(requests.clone());
            let db = test_db().await;
            let ext = seed_track(
                &db, 1, "dz-track-1", "Wire Song", "Wire Artist", "Wire Album", Some(1),
                Some(180),
            )
            .await;
            let nav = seed_track(
                &db, 0, "nav-track-1", "Wire Song", "Wire Artist", "Wire Album", Some(1),
                Some(181),
            )
            .await;
            let fingerprint =
                matcher::track_fingerprint("Wire Artist", "Wire Album", "Wire Song", Some(1));
            matcher::upsert_dedup_group(&db, &fingerprint, "track").await.unwrap();
            matcher::upsert_dedup_member(&db, &fingerprint, &ext, 1, None, None)
                .await
                .unwrap();
            matcher::upsert_dedup_member(&db, &fingerprint, &nav, 0, None, None)
                .await
                .unwrap();

            let config = Config {
                server: ServerConfig {
                    host: "127.0.0.1".into(),
                    port: 0,
                    log_level: "info".into(),
                    report_version: "0.66.0".into(),
                },
                backends: vec![BackendConfig {
                    name: "nav".into(),
                    url: nav_url.clone(),
                    username: None,
                    password: None,
                    auth_mode: Some("internal".into()),
                    weight: 15,
                    quirks: None,
                    search_sorted_by: None,
                    search_boost: None,
                    // The navidrome instance is the scan target, NOT a
                    // downloader: the knob stays off here.
                    navidrome_instance: Some(false),
                }],
                auth: AuthConfig {
                    users: vec![],
                    relay: None,
                    internal: None,
                },
                cache: Default::default(),
                social: Default::default(),
                scoring: Default::default(),
            };
            let backends = vec![nav_client_for(&nav_url), dz_client()];
            let state = AppState::new(config, backends, db, HealthRegistry::new());

            let resp = stream_with_fallback(
                &state,
                &ext,
                "stream",
                &[],
                None,
                &crate::proxy::backend::AuthSource::None,
            )
            .await
            .expect("overlay stream must succeed through the twin");
            assert_eq!(resp.status(), axum::http::StatusCode::OK);

            let seen = requests.lock().unwrap().clone();
            let stream_req = seen
                .iter()
                .find(|line| line.contains("/rest/stream"))
                .expect("a stream request must reach the nav mock");
            assert!(
                stream_req.contains("id=nav-track-1"),
                "outgoing id must be the twin's RAW id, got: {stream_req}"
            );
            assert!(
                !stream_req.contains("id=MQ"),
                "namespaced twin id must never hit the wire: {stream_req}"
            );
        }
    }
}
