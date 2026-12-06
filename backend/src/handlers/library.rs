//! Media library endpoints: list, annotate, and delete persisted sources/outputs.

use axum::body::Body;
use axum::extract::{Path as AxPath, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, Request, StatusCode};
use axum::response::Response;
use axum::Json;
use serde::de::{Deserializer, Visitor};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use tower::ServiceExt;
use tower_http::services::ServeFile;

use crate::analysis::thumbnail::{
    infer_thumbnail_kind, ThumbnailKind, ThumbnailSource, FILMSTRIP_CELL_COUNT,
    FILMSTRIP_CELL_HEIGHT, FILMSTRIP_CELL_WIDTH,
};
use crate::db::{
    normalize_library_tags, normalize_library_title, valid_composition_source_id, LibraryMetadata,
    LibraryMetadataChanges, MAX_LIBRARY_TAGS, MAX_LIBRARY_TAG_CHARS, MAX_LIBRARY_TITLE_CHARS,
};
use crate::error::{AppError, AppResult};
use crate::library::MediaEntry;
use crate::state::AppState;

const IMMUTABLE_THUMBNAIL_CACHE: &str = "public, max-age=31536000, immutable";
const MAX_THUMBNAIL_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const MAX_FILMSTRIP_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

pub async fn output_file_handler(
    State(state): State<AppState>,
    AxPath(filename): AxPath<String>,
    request: Request<Body>,
) -> AppResult<Response> {
    let path = std::path::Path::new(&filename);
    if path.components().count() != 1
        || !matches!(path.components().next(), Some(std::path::Component::Normal(_)))
    {
        return Err(AppError::not_found("Медиафайл не найден"));
    }
    let id = path.file_stem().and_then(|v| v.to_str())
        .ok_or_else(|| AppError::not_found("Медиафайл не найден"))?;
    let protected = authorize_output_access(&state, id, request.headers()).await?;
    let mut response = ServeFile::new(state.storage.join("outputs").join(filename))
        .oneshot(request).await
        .map(|response| response.map(Body::new))
        .map_err(|error| AppError::internal("serve output file", error))?;
    if protected {
        response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
    }
    Ok(response)
}

pub async fn source_file_handler(
    State(state): State<AppState>,
    AxPath(filename): AxPath<String>,
    request: Request<Body>,
) -> AppResult<Response> {
    let path = std::path::Path::new(&filename);
    if filename.is_empty()
        || path.components().count() != 1
        || !matches!(
            path.components().next(),
            Some(std::path::Component::Normal(_))
        )
    {
        return Err(AppError::not_found("Медиафайл не найден"));
    }
    // Only fall back to the case-insensitive scan when the exact lookup
    // missed; evaluating both eagerly doubled the per-request library scan on
    // the hot /files/sources path.
    let entry = match state.library.get_by_filename(&filename).await {
        Some(entry) => Some(entry),
        None => {
            state
                .library
                .get_by_filename_case_insensitive(&filename)
                .await
        }
    };
    let source_path = if let Some(entry) = entry {
        authorize_source_access(&state, &entry.id, request.headers()).await?;
        let current = state.library.get(&entry.id).await.unwrap_or(entry);
        state
            .library
            .resolve_media_path(&current)
            .await
            .map_err(|_| AppError::not_found("Медиафайл не найден"))?
    } else {
        state.sources_dir().join(&filename)
    };
    ServeFile::new(source_path)
        .oneshot(request)
        .await
        .map(|response| response.map(Body::new))
        .map_err(|error| AppError::internal("serve source file", error))
}

pub(super) async fn authorize_source_access(
    state: &AppState,
    source_id: &str,
    headers: &HeaderMap,
) -> AppResult<()> {
    let Some(space_id) = state
        .db
        .source_space_id(source_id)
        .await
        .map_err(|error| AppError::internal("resolve source space", error))?
    else {
        return Ok(());
    };
    let token = source_session_token(headers)
        .ok_or_else(|| AppError::unauthorized("Требуется сессия для Space media"))?;
    let user = state
        .db
        .resolve_auth_session(token)
        .await
        .map_err(|error| AppError::internal("authenticate source request", error))?
        .ok_or_else(|| AppError::unauthorized("Сессия недействительна или истекла"))?;
    if state
        .db
        .is_space_member(&space_id, &user.username)
        .await
        .map_err(|error| AppError::internal("authorize source request", error))?
    {
        state
            .library
            .relocate_source_to_space(source_id, &space_id)
            .await
            .map_err(|error| AppError::internal("isolate Space source", error))?;
        Ok(())
    } else {
        Err(AppError::forbidden("Нет доступа к Space media"))
    }
}

fn source_session_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .or_else(|| {
            headers
                .get(header::COOKIE)
                .and_then(|value| value.to_str().ok())
                .and_then(|cookies| {
                    cookies
                        .split(';')
                        .map(str::trim)
                        .find_map(|cookie| cookie.strip_prefix("video_kadr_session="))
                })
        })
}

async fn authorize_output_access(state: &AppState, id: &str, headers: &HeaderMap) -> AppResult<bool> {
    let protected: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM output_access WHERE output_id=?)")
        .bind(id).fetch_one(state.db.pool()).await
        .map_err(|error| AppError::internal("resolve output access", error))?;
    if !protected {
        return Ok(false);
    }
    let token = source_session_token(headers)
        .ok_or_else(|| AppError::unauthorized("Требуется сессия для доступа к экспорту"))?;
    let user = state.db.resolve_auth_session(token).await
        .map_err(|error| AppError::internal("authenticate output access", error))?
        .ok_or_else(|| AppError::unauthorized("Сессия недействительна или истекла"))?;
    if !state.db.can_access_output(id, &user.username).await
        .map_err(|error| AppError::internal("authorize output access", error))?
    {
        return Err(AppError::forbidden("Нет доступа к результату экспорта"));
    }
    Ok(true)
}

pub(super) struct LibraryVisibility {
    all_scoped_sources: HashSet<String>,
    visible_scoped_sources: HashSet<String>,
    selected_space: bool,
    protected_outputs: HashMap<String, bool>,
}

impl LibraryVisibility {
    pub(super) fn allows(&self, id: &str, kind: &str) -> bool {
        if kind != "source" {
            return !self.selected_space && self.protected_outputs.get(id).copied().unwrap_or(true);
        }
        if self.selected_space {
            self.visible_scoped_sources.contains(id)
        } else {
            !self.all_scoped_sources.contains(id) || self.visible_scoped_sources.contains(id)
        }
    }
}

pub(super) async fn library_visibility(state: &AppState, headers: &HeaderMap) -> AppResult<LibraryVisibility> {
    let selected_space = headers
        .get("x-space-id")
        .map(|value| {
            value
                .to_str()
                .map(str::trim)
                .map_err(|_| AppError::bad_request("Некорректный X-Space-Id"))
        })
        .transpose()?
        .filter(|value| !value.is_empty());
    let token = source_session_token(headers);
    let actor = if let Some(token) = token {
        Some(
            state
                .db
                .resolve_auth_session(token)
                .await
                .map_err(|error| AppError::internal("authenticate library request", error))?
                .ok_or_else(|| AppError::unauthorized("Сессия недействительна или истекла"))?
                .username,
        )
    } else {
        None
    };

    let all_scoped_sources = state
        .db
        .all_space_source_ids()
        .await
        .map_err(|error| AppError::internal("list scoped library sources", error))?;
    let visible_scoped_sources = if let Some(space_id) = selected_space {
        let actor = actor
            .as_deref()
            .ok_or_else(|| AppError::unauthorized("Требуется сессия для Space media"))?;
        if !state
            .db
            .is_space_member(space_id, actor)
            .await
            .map_err(|error| AppError::internal("authorize library space", error))?
        {
            return Err(AppError::forbidden("Нет доступа к Space media"));
        }
        state
            .db
            .space_source_ids(space_id)
            .await
            .map_err(|error| AppError::internal("list space library sources", error))?
    } else if let Some(actor) = actor.as_deref() {
        state
            .db
            .accessible_space_source_ids(actor)
            .await
            .map_err(|error| AppError::internal("list accessible library sources", error))?
    } else {
        HashSet::new()
    };
    let protected_outputs = if selected_space.is_none() {
        let rows: Vec<(String, bool)> = sqlx::query_as(
            "SELECT output_id, MAX(CASE WHEN actor=? THEN 1 ELSE 0 END) FROM output_access GROUP BY output_id",
        ).bind(actor.as_deref()).fetch_all(state.db.pool()).await
            .map_err(|error| AppError::internal("list protected export outputs", error))?;
        rows.into_iter().collect()
    } else {
        HashMap::new()
    };
    Ok(LibraryVisibility {
        all_scoped_sources,
        visible_scoped_sources,
        selected_space: selected_space.is_some(),
        protected_outputs,
    })
}

/// Internal background jobs already hold a validated owner identity, not a token.
pub(super) async fn library_visibility_for_owner(state:&AppState,owner:&str)->AppResult<LibraryVisibility>{
    Ok(LibraryVisibility{all_scoped_sources:state.db.all_space_source_ids().await.map_err(|e|AppError::internal("list scoped sources",e))?,visible_scoped_sources:state.db.accessible_space_source_ids(owner).await.map_err(|e|AppError::internal("list accessible sources",e))?,selected_space:false,protected_outputs:HashMap::new()})
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LibraryEntryResponse {
    #[serde(flatten)]
    entry: MediaEntry,
    favorite: bool,
    tags: Vec<String>,
}

impl LibraryEntryResponse {
    fn new(mut entry: MediaEntry, metadata: Option<LibraryMetadata>) -> Self {
        let (favorite, tags) = if let Some(metadata) = metadata {
            if metadata.title.is_some() {
                entry.title = metadata.title;
            }
            (metadata.favorite, metadata.tags)
        } else {
            (false, Vec::new())
        };
        Self {
            entry,
            favorite,
            tags,
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct LibraryListQuery {
    #[serde(default = "default_limit")]
    limit: u32,
    #[serde(default)]
    offset: u32,
}

fn default_limit() -> u32 {
    50
}

/// `GET /api/library` — list persisted sources and outputs with pagination (newest first).
pub async fn library_list_handler(
    State(state): State<AppState>,
    query: Option<Query<LibraryListQuery>>,
    headers: HeaderMap,
) -> AppResult<Json<Vec<LibraryEntryResponse>>> {
    let visibility = library_visibility(&state, &headers).await?;
    let limit = query
        .as_ref()
        .map(|q| q.limit)
        .unwrap_or_default()
        .min(200)
        .max(1) as usize;
    let offset = query.as_ref().map(|q| q.offset).unwrap_or_default() as usize;

    let entries = state.library.list().await;
    let mut metadata = state
        .db
        .list_library_metadata()
        .await
        .map_err(|error| AppError::internal("list library metadata", error))?;

    // Filter first, then paginate using Iterator
    let filtered: Vec<_> = entries
        .into_iter()
        .filter(|entry| visibility.allows(&entry.id, &entry.kind))
        .collect();

    // Skip offset entries, take limit
    let paginated = filtered.into_iter().skip(offset).take(limit);

    Ok(Json(
        paginated
            .map(|entry| {
                let item_metadata = metadata.remove(&entry.id);
                LibraryEntryResponse::new(entry, item_metadata)
            })
            .collect(),
    ))
}

#[derive(Debug, Deserialize)]
pub struct LibrarySearchQuery {
    q: String,
    #[serde(default = "default_search_limit")]
    limit: u32,
}

pub async fn library_search_handler(
    State(state): State<AppState>,
    Query(query): Query<LibrarySearchQuery>,
    headers: HeaderMap,
) -> AppResult<Json<Vec<crate::ports::SearchHit>>> {
    let visibility = library_visibility(&state, &headers).await?;
    if query.limit == 0 {
        return Ok(Json(Vec::new()));
    }
    let requested_limit = query.limit.min(100) as usize;
    let mut hits = state
        .media_search
        .search(&query.q, 100)
        .await
        .map_err(|error| AppError::internal("search media library", error))?;
    hits.retain(|hit| visibility.allows(&hit.id, &hit.kind));
    hits.truncate(requested_limit);
    Ok(Json(hits))
}

/// `POST /api/library/:id/cropdetect` — suggest a crop that removes letterbox bars.
pub async fn library_cropdetect_handler(
    State(state): State<AppState>,
    AxPath(id): AxPath<String>,
    headers: HeaderMap,
) -> AppResult<Json<crate::model::Crop>> {
    if !state.tools.ffmpeg {
        return Err(AppError::service_unavailable(
            "cropdetect требует локальный ffmpeg",
        ));
    }
    authorize_source_access(&state, &id, &headers).await?;
    let entry = state
        .library
        .get(&id)
        .await
        .filter(|entry| entry.kind == "source")
        .ok_or_else(|| AppError::not_found("Источник не найден"))?;
    let path = state
        .library
        .resolve_media_path(&entry)
        .await
        .map_err(|_| AppError::not_found("Медиафайл не найден"))?;
    let probe = crate::tools::probe_video(&state.process_runtime, &path)
        .await
        .map_err(|error| AppError::bad_request(error.to_string()))?;
    let crop = crate::analysis::cropdetect::detect_letterbox_crop(
        &state.process_runtime,
        &path,
        probe.duration,
        probe.width,
        probe.height,
    )
    .await
    .map_err(|error| AppError::bad_request(error.to_string()))?;
    Ok(Json(crop))
}

/// Resolve the current media identity to a fingerprinted thumbnail URL. The
/// stable URL itself is never cached as immutable, so source replacement
/// cannot leave a stale preview pinned in the browser.
pub async fn library_thumbnail_handler(
    State(state): State<AppState>,
    AxPath(id): AxPath<String>,
    headers: HeaderMap,
) -> AppResult<Response> {
    authorize_source_access(&state, &id, &headers).await?;
    let (source, _) = thumbnail_source(&state, &id, &headers).await?;
    ensure_thumbnail_support(&state, source.kind)?;
    let key = state
        .thumbnail_service
        .current_key(&source)
        .await
        .map_err(|error| {
            tracing::warn!(media.id = %id, %error, "resolve thumbnail identity");
            AppError::thumbnail_unavailable("Не удалось подготовить предпросмотр")
        })?;
    Response::builder()
        .status(StatusCode::TEMPORARY_REDIRECT)
        .header(
            header::LOCATION,
            format!("/api/library/{id}/thumbnail/{key}"),
        )
        .header(header::CACHE_CONTROL, "private, no-cache")
        .body(Body::empty())
        .map_err(|error| AppError::internal("build thumbnail redirect", error))
}

/// Generate or serve a bounded current PNG. A stale fingerprint deliberately
/// returns 404 rather than redirecting, preserving immutable URL semantics.
pub async fn library_thumbnail_version_handler(
    State(state): State<AppState>,
    AxPath((id, key)): AxPath<(String, String)>,
    headers: HeaderMap,
) -> AppResult<Response> {
    authorize_source_access(&state, &id, &headers).await?;
    if !is_sha256(&key) {
        return Err(AppError::bad_request("Некорректный ключ предпросмотра"));
    }
    let (source, protected) = thumbnail_source(&state, &id, &headers).await?;
    ensure_thumbnail_support(&state, source.kind)?;
    let current_key = state
        .thumbnail_service
        .current_key(&source)
        .await
        .map_err(|error| {
            tracing::warn!(media.id = %id, %error, "resolve thumbnail identity");
            AppError::thumbnail_unavailable("Не удалось подготовить предпросмотр")
        })?;
    if current_key != key {
        return Err(AppError::not_found("Версия предпросмотра устарела"));
    }
    let cache_control = if protected { "private, no-store" } else { IMMUTABLE_THUMBNAIL_CACHE };
    let etag = format!("\"{key}\"");
    if etag_matches(headers.get(header::IF_NONE_MATCH), &etag) {
        return Response::builder()
            .status(StatusCode::NOT_MODIFIED)
            .header(header::CACHE_CONTROL, cache_control)
            .header(header::ETAG, etag)
            .body(Body::empty())
            .map_err(|error| AppError::internal("build thumbnail response", error));
    }

    let cancellation = RequestCancellation::new();
    let artifact = state
        .thumbnail_service
        .get_or_create(&source, cancellation.token())
        .await
        .map_err(|error| {
            tracing::warn!(media.id = %id, %error, "generate thumbnail");
            AppError::thumbnail_unavailable("Не удалось создать предпросмотр")
        })?;
    if artifact.key != key || artifact.size_bytes as usize > MAX_THUMBNAIL_RESPONSE_BYTES {
        return Err(AppError::thumbnail_unavailable(
            "Некорректный кэш предпросмотра",
        ));
    }
    let bytes = tokio::fs::read(&artifact.path)
        .await
        .map_err(|error| AppError::internal("read generated thumbnail", error))?;
    if bytes.len() != artifact.size_bytes as usize {
        return Err(AppError::thumbnail_unavailable(
            "Предпросмотр изменился во время чтения",
        ));
    }
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "image/png")
        .header(header::CONTENT_LENGTH, bytes.len())
        .header(header::CACHE_CONTROL, cache_control)
        .header(header::ETAG, etag)
        .body(Body::from(bytes))
        .map_err(|error| AppError::internal("build thumbnail response", error))
}

/// Resolve a video to an immutable, content-addressed eight-cell filmstrip.
pub async fn library_filmstrip_handler(
    State(state): State<AppState>,
    AxPath(id): AxPath<String>,
    headers: HeaderMap,
) -> AppResult<Response> {
    authorize_source_access(&state, &id, &headers).await?;
    let (source, _) = filmstrip_source(&state, &id, &headers).await?;
    ensure_filmstrip_support(&state)?;
    let key = state
        .thumbnail_service
        .current_filmstrip_key(&source)
        .await
        .map_err(|error| {
            tracing::warn!(media.id = %id, %error, "resolve filmstrip identity");
            AppError::filmstrip_unavailable("Не удалось подготовить раскадровку")
        })?;
    Response::builder()
        .status(StatusCode::TEMPORARY_REDIRECT)
        .header(
            header::LOCATION,
            format!("/api/library/{id}/filmstrip/{key}"),
        )
        .header(header::CACHE_CONTROL, "private, no-cache")
        .body(Body::empty())
        .map_err(|error| AppError::internal("build filmstrip redirect", error))
}

pub async fn library_filmstrip_version_handler(
    State(state): State<AppState>,
    AxPath((id, key)): AxPath<(String, String)>,
    headers: HeaderMap,
) -> AppResult<Response> {
    authorize_source_access(&state, &id, &headers).await?;
    if !is_sha256(&key) {
        return Err(AppError::bad_request("Некорректный ключ раскадровки"));
    }
    let (source, protected) = filmstrip_source(&state, &id, &headers).await?;
    ensure_filmstrip_support(&state)?;
    let current_key = state
        .thumbnail_service
        .current_filmstrip_key(&source)
        .await
        .map_err(|error| {
            tracing::warn!(media.id = %id, %error, "resolve filmstrip identity");
            AppError::filmstrip_unavailable("Не удалось подготовить раскадровку")
        })?;
    if current_key != key {
        return Err(AppError::not_found("Версия раскадровки устарела"));
    }
    let cache_control = if protected { "private, no-store" } else { IMMUTABLE_THUMBNAIL_CACHE };
    let etag = format!("\"{key}\"");
    if etag_matches(headers.get(header::IF_NONE_MATCH), &etag) {
        return Response::builder()
            .status(StatusCode::NOT_MODIFIED)
            .header(header::CACHE_CONTROL, cache_control)
            .header(header::ETAG, etag)
            .body(Body::empty())
            .map_err(|error| AppError::internal("build filmstrip response", error));
    }

    let cancellation = RequestCancellation::new();
    let artifact = state
        .thumbnail_service
        .get_or_create_filmstrip(&source, cancellation.token())
        .await
        .map_err(|error| {
            tracing::warn!(media.id = %id, %error, "generate filmstrip");
            AppError::filmstrip_unavailable("Не удалось создать раскадровку")
        })?;
    if artifact.key != key || artifact.size_bytes as usize > MAX_FILMSTRIP_RESPONSE_BYTES {
        return Err(AppError::filmstrip_unavailable(
            "Некорректный кэш раскадровки",
        ));
    }
    let bytes = tokio::fs::read(&artifact.path)
        .await
        .map_err(|error| AppError::internal("read generated filmstrip", error))?;
    if bytes.len() != artifact.size_bytes as usize {
        return Err(AppError::filmstrip_unavailable(
            "Раскадровка изменилась во время чтения",
        ));
    }
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "image/png")
        .header(header::CONTENT_LENGTH, bytes.len())
        .header(header::CACHE_CONTROL, cache_control)
        .header(header::ETAG, etag)
        .header("x-filmstrip-cells", FILMSTRIP_CELL_COUNT)
        .header("x-filmstrip-cell-width", FILMSTRIP_CELL_WIDTH)
        .header("x-filmstrip-cell-height", FILMSTRIP_CELL_HEIGHT)
        .body(Body::from(bytes))
        .map_err(|error| AppError::internal("build filmstrip response", error))
}

async fn thumbnail_source(state: &AppState, id: &str, headers: &HeaderMap) -> AppResult<(ThumbnailSource, bool)> {
    if !valid_composition_source_id(id) {
        return Err(AppError::bad_request("Некорректный ID медиафайла"));
    }
    let entry = state
        .library
        .get(id)
        .await
        .ok_or_else(|| AppError::not_found("Медиафайл не найден"))?;
    let protected = entry.kind == "output" && authorize_output_access(state, id, headers).await?;
    let kind = infer_thumbnail_kind(&entry).ok_or_else(|| {
        AppError::unsupported_media_type("Для этого формата предпросмотр не поддерживается")
    })?;
    let path = state
        .library
        .resolve_media_path(&entry)
        .await
        .map_err(|error| {
            tracing::warn!(media.id = %id, %error, "resolve thumbnail source");
            AppError::not_found("Медиафайл не найден")
        })?;
    Ok((ThumbnailSource {
        id: entry.id,
        path,
        kind,
        duration_seconds: entry.duration,
    }, protected))
}

async fn filmstrip_source(state: &AppState, id: &str, headers: &HeaderMap) -> AppResult<(ThumbnailSource, bool)> {
    let (source, protected) = thumbnail_source(state, id, headers).await?;
    if source.kind != ThumbnailKind::Video {
        return Err(AppError::unsupported_media_type(
            "Раскадровка доступна только для видео",
        ));
    }
    if !source
        .duration_seconds
        .is_some_and(|value| value.is_finite() && value > 0.0 && value <= 24.0 * 60.0 * 60.0)
    {
        return Err(AppError::filmstrip_unavailable(
            "Для раскадровки нужна длительность видео",
        ));
    }
    Ok((source, protected))
}

fn ensure_thumbnail_support(state: &AppState, kind: ThumbnailKind) -> AppResult<()> {
    let tools = &state.tools;
    let base = tools.ffmpeg
        && tools.ffmpeg_encoders.iter().any(|value| value == "png")
        && tools.ffmpeg_muxers.iter().any(|value| value == "image2");
    let required_filters: &[&str] = match kind {
        ThumbnailKind::Video | ThumbnailKind::Image => &["scale", "pad", "setsar"],
        ThumbnailKind::Audio => &["aformat", "showwavespic"],
    };
    if !base
        || required_filters.iter().any(|required| {
            !tools
                .ffmpeg_filters
                .iter()
                .any(|available| available == required)
        })
    {
        let message = if kind == ThumbnailKind::Audio {
            "Waveform предпросмотр недоступен в установленной сборке FFmpeg"
        } else {
            "Предпросмотр недоступен в установленной сборке FFmpeg"
        };
        return Err(AppError::thumbnail_unavailable(message));
    }
    Ok(())
}

fn ensure_filmstrip_support(state: &AppState) -> AppResult<()> {
    let tools = &state.tools;
    let required_filters = ["scale", "pad", "setsar", "hstack"];
    if !tools.ffmpeg
        || !tools.ffmpeg_encoders.iter().any(|value| value == "png")
        || !tools.ffmpeg_muxers.iter().any(|value| value == "image2")
        || required_filters.iter().any(|required| {
            !tools
                .ffmpeg_filters
                .iter()
                .any(|available| available == required)
        })
    {
        return Err(AppError::filmstrip_unavailable(
            "Раскадровка недоступна в установленной сборке FFmpeg",
        ));
    }
    Ok(())
}

fn is_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn etag_matches(value: Option<&HeaderValue>, etag: &str) -> bool {
    value
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value
                .split(',')
                .map(str::trim)
                .any(|candidate| candidate == "*" || candidate == etag)
        })
}

struct RequestCancellation(tokio_util::sync::CancellationToken);

impl RequestCancellation {
    fn new() -> Self {
        Self(tokio_util::sync::CancellationToken::new())
    }

    fn token(&self) -> &tokio_util::sync::CancellationToken {
        &self.0
    }
}

impl Drop for RequestCancellation {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LibraryMetadataPut {
    #[serde(default)]
    title: Option<String>,
    favorite: bool,
    tags: Vec<String>,
}

#[derive(Debug, Default)]
enum TitlePatch {
    #[default]
    Missing,
    Null,
    Value(String),
}

impl<'de> Deserialize<'de> for TitlePatch {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct TitlePatchVisitor;

        impl<'de> Visitor<'de> for TitlePatchVisitor {
            type Value = TitlePatch;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a string or null")
            }

            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(TitlePatch::Null)
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(TitlePatch::Null)
            }

            fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
            where
                D: Deserializer<'de>,
            {
                String::deserialize(deserializer).map(TitlePatch::Value)
            }
        }

        deserializer.deserialize_option(TitlePatchVisitor)
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LibraryMetadataPatch {
    #[serde(default)]
    title: TitlePatch,
    #[serde(default)]
    favorite: Option<bool>,
    #[serde(default)]
    tags: Option<Vec<String>>,
}

pub async fn library_metadata_put_handler(
    State(state): State<AppState>,
    AxPath(id): AxPath<String>,
    headers: HeaderMap,
    crate::error::ApiJson(payload): crate::error::ApiJson<LibraryMetadataPut>,
) -> AppResult<Json<LibraryEntryResponse>> {
    authorize_source_access(&state, &id, &headers).await?;
    let entry = state
        .library
        .get(&id)
        .await
        .ok_or_else(|| AppError::not_found("Медиафайл не найден"))?;
    if entry.kind == "output" {
        authorize_output_access(&state, &id, &headers).await?;
    }
    let title = validate_title(payload.title)?;
    let tags = validate_tags(payload.tags)?;
    let metadata = state
        .db
        .replace_library_metadata(&id, title, payload.favorite, tags)
        .await
        .map_err(|error| AppError::internal("replace library metadata", error))?;
    Ok(Json(LibraryEntryResponse::new(entry, Some(metadata))))
}

pub async fn library_metadata_patch_handler(
    State(state): State<AppState>,
    AxPath(id): AxPath<String>,
    headers: HeaderMap,
    crate::error::ApiJson(payload): crate::error::ApiJson<LibraryMetadataPatch>,
) -> AppResult<Json<LibraryEntryResponse>> {
    authorize_source_access(&state, &id, &headers).await?;
    let entry = state
        .library
        .get(&id)
        .await
        .ok_or_else(|| AppError::not_found("Медиафайл не найден"))?;
    if entry.kind == "output" {
        authorize_output_access(&state, &id, &headers).await?;
    }
    let title = match payload.title {
        TitlePatch::Missing => None,
        TitlePatch::Null => Some(None),
        TitlePatch::Value(title) => Some(validate_title(Some(title))?),
    };
    let tags = payload.tags.map(validate_tags).transpose()?;
    if title.is_none() && payload.favorite.is_none() && tags.is_none() {
        return Err(AppError::bad_request(
            "PATCH не содержит изменений metadata",
        ));
    }
    let metadata = state
        .db
        .update_library_metadata(
            &id,
            LibraryMetadataChanges {
                title,
                favorite: payload.favorite,
                tags,
            },
        )
        .await
        .map_err(|error| AppError::internal("patch library metadata", error))?;
    Ok(Json(LibraryEntryResponse::new(entry, Some(metadata))))
}

fn validate_title(title: Option<String>) -> AppResult<Option<String>> {
    normalize_library_title(title).map_err(|_| {
        AppError::bad_request(format!(
            "Название должно быть не длиннее {MAX_LIBRARY_TITLE_CHARS} символов и не содержать управляющих знаков",
        ))
    })
}

fn validate_tags(tags: Vec<String>) -> AppResult<Vec<String>> {
    normalize_library_tags(tags).map_err(|_| {
        AppError::bad_request(format!(
            "Разрешено до {MAX_LIBRARY_TAGS} уникальных тегов длиной до {MAX_LIBRARY_TAG_CHARS} символов",
        ))
    })
}

/// `DELETE /api/library/:id` — remove a library entry and delete its file.
pub async fn library_delete_handler(
    State(state): State<AppState>,
    AxPath(id): AxPath<String>,
    headers: HeaderMap,
) -> AppResult<StatusCode> {
    authorize_source_access(&state, &id, &headers).await?;
    let entry = state.library.get(&id).await;
    if entry.as_ref().is_some_and(|entry| entry.kind == "output") {
        authorize_output_access(&state, &id, &headers).await?;
    }
    if entry.as_ref().is_some_and(|entry| entry.kind == "source") {
        let references = state
            .db
            .composition_source_reference_count(&id)
            .await
            .map_err(|error| AppError::internal("check composition source references", error))?;
        if references > 0 {
            return Err(AppError::conflict(
                "Источник используется сохранённой композицией",
            ));
        }
        super::proxy::cleanup_source_proxies(&state, &id).await?;
    }
    if state.library.remove(&id).await {
        if entry.as_ref().is_some_and(|entry| entry.kind == "source") {
            state
                .db
                .release_space_source_claim(&id)
                .await
                .map_err(|error| AppError::internal("release source space claim", error))?;
        }
        if let Err(error) = state.thumbnail_service.remove_source(&id).await {
            tracing::warn!(media.id = %id, %error, "remove thumbnail cache");
        }
        state
            .db
            .delete_library_metadata(&id)
            .await
            .map_err(|error| AppError::internal("delete library metadata", error))?;
        if let Err(error) = state.media_index.remove(&id).await {
            tracing::warn!(media.id = %id, %error, "remove media from search index");
        }
        if let Some(entry) = entry.filter(|e| e.kind == "output") {
            let _ = state.db.cache_delete_filename(&entry.filename).await;
            state
                .db
                .revoke_output_access(&entry.id)
                .await
                .map_err(|error| AppError::internal("revoke output access", error))?;
        }
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(AppError::not_found("Медиафайл не найден"))
    }
}

fn default_search_limit() -> u32 {
    20
}


/// Fresh stream metadata for an authorized registered source, without paths or arbitrary tags.
pub async fn library_audio_streams_handler(
 State(state):State<AppState>,AxPath(id):AxPath<String>,headers:HeaderMap,
)->AppResult<Response>{
 authorize_source_access(&state,&id,&headers).await?;
 let entry=state.library.get(&id).await.filter(|entry|entry.kind=="source").ok_or_else(||AppError::not_found("Источник не найден"))?;
 if !state.tools.ffmpeg{return Err(AppError::service_unavailable("Требуется локальный ffprobe"))}
 let path=state.library.resolve_media_path(&entry).await.map_err(|_|AppError::not_found("Медиафайл не найден"))?;
 let probe=crate::tools::probe_video(&state.process_runtime,&path).await.map_err(|_|AppError::bad_request("Не удалось прочитать потоки источника"))?;
 let streams:Vec<_>=probe.streams.iter().filter(|stream|stream.kind==crate::domain::media_probe::StreamKind::Audio).map(|stream|serde_json::json!({
  "index":stream.index,"codec":stream.codec_name,"channels":stream.channels,"sampleRate":stream.sample_rate,
  "channelLayout":stream.channel_layout,"language":stream.tags.get("language"),"title":stream.tags.get("title"),
  "default":stream.dispositions.contains("default")
 })).collect();
 use axum::response::IntoResponse;
 Ok(([(header::CACHE_CONTROL,"private, no-store")],Json(serde_json::json!({"sourceId":id,"streams":streams}))).into_response())
}
