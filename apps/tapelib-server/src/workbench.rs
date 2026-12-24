//! Editorial workbench API routes: auto-derived scene chapters, durable Selects reels,
//! one-click OTIO / FCP7 XML timeline export, direct select-to-render submission, and
//! timecode-pinned clip markers/notes.

use axum::Json;
use axum::extract::{Extension, Path as UrlPath, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use tapelib_api::ApiError;
use tapelib_edit::export::{
    TimelineClipSpec, TimelineMarker, TimelineSpec, build_fcp7_xml, build_otio,
};
use tapelib_media::Probe;
use tapelib_store::selects::{
    ClipMarker, SceneChapter, SelectItem, SelectReel, add_marker, create_reel, delete_marker,
    delete_reel, derive_chapters, get_reel, list_markers, list_reels, update_reel,
};

use crate::{
    ApiFailure, ApiResult, AppState, Peer, api_err, content_id, with_archive, with_reader,
};

/// `GET /v1/contents/{cid}/chapters`: auto-derived scene chapters from `clip-quality` analysis.
#[utoipa::path(get, path = "/v1/contents/{cid}/chapters", tag = "contents", params(("cid" = String, Path, description = "Content ID")), responses((status = 200, body = Vec<SceneChapter>), (status = "default", body = ApiError)))]
pub async fn content_chapters(
    State(st): State<AppState>,
    UrlPath(cid): UrlPath<String>,
) -> ApiResult<Vec<SceneChapter>> {
    let cid = content_id(&cid)?;
    let analysis_rt = st.analysis.clone();
    let chapters = with_reader(&st, move |cat| {
        let store = analysis_rt.store.lock().map_err(|_| {
            api_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "lock",
                "analysis store poisoned",
            )
        })?;
        let repo = tapelib_store::analysis::legacy::QualityRepository::new(&store, cat);
        match repo
            .get_analysis(cid)
            .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, "analysis", e))?
        {
            Some(a) => Ok(derive_chapters(&a)),
            None => Ok(Vec::new()),
        }
    })
    .await?;
    Ok(Json(chapters))
}

#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
pub struct CreateSelectReelReq {
    pub name: String,
    #[serde(default)]
    pub fps: Option<f64>,
    #[serde(default)]
    pub items: Vec<SelectItem>,
}

#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
pub struct UpdateSelectReelReq {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub fps: Option<f64>,
    #[serde(default)]
    pub items: Option<Vec<SelectItem>>,
}

/// `GET /v1/selects`: lists all saved Select reels (newest updated first).
#[utoipa::path(get, path = "/v1/selects", tag = "edit", responses((status = 200, body = Vec<SelectReel>), (status = "default", body = ApiError)))]
pub async fn list_selects(State(st): State<AppState>) -> ApiResult<Vec<SelectReel>> {
    let root = st.cfg.root.clone();
    let reels = tokio::task::spawn_blocking(move || list_reels(&root).map_err(ApiFailure::from))
        .await
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e))??;
    Ok(Json(reels))
}

/// `POST /v1/selects`: creates a new Select reel.
#[utoipa::path(post, path = "/v1/selects", tag = "edit", request_body = CreateSelectReelReq, responses((status = 200, body = SelectReel), (status = "default", body = ApiError)))]
pub async fn create_select(
    State(st): State<AppState>,
    Json(req): Json<CreateSelectReelReq>,
) -> ApiResult<SelectReel> {
    let root = st.cfg.root.clone();
    let reel = tokio::task::spawn_blocking(move || {
        create_reel(&root, req.name, req.fps, req.items).map_err(ApiFailure::from)
    })
    .await
    .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e))??;
    Ok(Json(reel))
}

/// `PUT /v1/selects/{id}`: updates a Select reel's name, fps, or ordered subclips.
#[utoipa::path(put, path = "/v1/selects/{id}", tag = "edit", params(("id" = String, Path, description = "Select reel ID")), request_body = UpdateSelectReelReq, responses((status = 200, body = SelectReel), (status = 404, body = ApiError), (status = "default", body = ApiError)))]
pub async fn update_select(
    State(st): State<AppState>,
    UrlPath(id): UrlPath<String>,
    Json(req): Json<UpdateSelectReelReq>,
) -> ApiResult<SelectReel> {
    let root = st.cfg.root.clone();
    let updated = tokio::task::spawn_blocking(move || {
        update_reel(&root, &id, req.name, req.fps.map(Some), req.items).map_err(ApiFailure::from)
    })
    .await
    .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e))??;
    updated
        .map(Json)
        .ok_or_else(|| api_err(StatusCode::NOT_FOUND, "not-found", "select reel not found"))
}

/// `DELETE /v1/selects/{id}`: removes a Select reel.
#[utoipa::path(delete, path = "/v1/selects/{id}", tag = "edit", params(("id" = String, Path, description = "Select reel ID")), responses((status = 200, body = serde_json::Value), (status = 404, body = ApiError), (status = "default", body = ApiError)))]
pub async fn delete_select(
    State(st): State<AppState>,
    UrlPath(id): UrlPath<String>,
) -> ApiResult<serde_json::Value> {
    let root = st.cfg.root.clone();
    let removed =
        tokio::task::spawn_blocking(move || delete_reel(&root, &id).map_err(ApiFailure::from))
            .await
            .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e))??;
    if removed {
        Ok(Json(serde_json::json!({ "deleted": true })))
    } else {
        Err(api_err(
            StatusCode::NOT_FOUND,
            "not-found",
            "select reel not found",
        ))
    }
}

fn build_reel_timeline_spec(
    root: &std::path::Path,
    cat: &tapelib_catalog::Catalog,
    reel: &SelectReel,
    apply_lut: bool,
    browsing_project: Option<&str>,
) -> Result<TimelineSpec, ApiFailure> {
    if reel.items.is_empty() {
        return Err(api_err(
            StatusCode::BAD_REQUEST,
            "empty-reel",
            "select reel contains no subclips",
        ));
    }
    let probes = cat.probes().map_err(tapelib_store::Error::from)?;
    let lut_cat = if apply_lut {
        tapelib_store::luts::load_catalog(root).ok()
    } else {
        None
    };
    let all_tags = if apply_lut {
        cat.tags_by_content().unwrap_or_default()
    } else {
        std::collections::BTreeMap::new()
    };
    let mut clips = Vec::with_capacity(reel.items.len());
    let mut default_fps = reel.fps.unwrap_or(0.0);

    for item in &reel.items {
        let holder = cat
            .holder(item.content_id)
            .map_err(tapelib_store::Error::from)?;
        let original_path = holder.map_or_else(
            || format!("{}.mp4", item.content_id),
            |h| String::from_utf8_lossy(&h.path).into_owned(),
        );
        let probe = probes
            .get(&item.content_id)
            .and_then(|(_, v)| serde_json::from_value::<Probe>(v.clone()).ok());
        let clip_fps = probe
            .as_ref()
            .and_then(|p| p.num("fps"))
            .filter(|&f| f.is_finite() && f > 1.0 && f <= 240.0)
            .unwrap_or(if default_fps > 1.0 { default_fps } else { 25.0 });
        if default_fps <= 1.0 {
            default_fps = clip_fps;
        }
        let dur_s = probe
            .as_ref()
            .and_then(|p| p.num("duration_s"))
            .filter(|&d| d.is_finite() && d > 0.0)
            .unwrap_or(item.end_s);

        let markers = list_markers(root, item.content_id)
            .unwrap_or_default()
            .into_iter()
            .map(|m| TimelineMarker {
                start_s: m.start_s,
                duration_s: m.duration_s,
                name: m.label,
                comment: m.note,
                color: m.color,
            })
            .collect();

        let lut_id = lut_cat.as_ref().and_then(|lc| {
            let cam =
                tapelib_organize::camera::infer_file(&original_path, probe.as_ref(), None, None);
            let profile = probe
                .as_ref()
                .and_then(|p| tapelib_media::color_profile::from_fields(&p.fields));
            let tags = all_tags
                .get(&item.content_id)
                .map_or(&[][..], Vec::as_slice);
            tapelib_store::luts::resolve_lut(
                lc,
                cam.as_ref().map(|c| c.name.as_str()),
                profile.as_ref(),
                tags,
                browsing_project,
            )
            .map(|r| r.lut.id)
        });

        clips.push(TimelineClipSpec {
            content: item.content_id,
            original_path,
            label: item.label.clone(),
            start_s: item.start_s,
            end_s: item.end_s,
            fps: clip_fps,
            duration_s: dur_s,
            proxy_ext: Some("mov".into()),
            markers,
            lut_id,
        });
    }

    Ok(TimelineSpec {
        name: reel.name.clone(),
        fps: if default_fps > 1.0 { default_fps } else { 25.0 },
        clips,
        markers: Vec::new(),
    })
}

#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ExportQuery {
    /// Timeline format: `otio` (default) or `fcp7` (`xml`).
    #[serde(default)]
    pub format: Option<String>,
}

fn sanitize_filename(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = s.trim_matches('-');
    if trimmed.is_empty() {
        "selects".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// `GET /v1/selects/{id}/export`: exports a Select reel as `.otio` or FCP7 `.xml` (with Tapelib
/// `__vl-<tag>` media references and embedded clip markers).
#[utoipa::path(get, path = "/v1/selects/{id}/export", tag = "edit", params(("id" = String, Path, description = "Select reel ID"), ExportQuery), responses((status = 200, description = "Exported OTIO or FCP7 XML timeline", body = String), (status = 404, body = ApiError), (status = "default", body = ApiError)))]
pub async fn export_select(
    State(st): State<AppState>,
    UrlPath(id): UrlPath<String>,
    Query(q): Query<ExportQuery>,
) -> Result<Response, ApiFailure> {
    let root = st.cfg.root.clone();
    let fmt = q
        .format
        .as_deref()
        .unwrap_or("otio")
        .trim()
        .to_ascii_lowercase();
    let (reel, spec) = with_reader(&st, move |cat| {
        let Some(reel) = get_reel(&root, &id).map_err(ApiFailure::from)? else {
            return Err(api_err(
                StatusCode::NOT_FOUND,
                "not-found",
                "select reel not found",
            ));
        };
        let spec = build_reel_timeline_spec(&root, cat, &reel, false, None)?;
        Ok((reel, spec))
    })
    .await?;

    let base = sanitize_filename(&reel.name);
    match fmt.as_str() {
        "fcp7" | "xml" => {
            let xml = build_fcp7_xml(&spec);
            Ok((
                StatusCode::OK,
                [
                    (
                        header::CONTENT_TYPE,
                        "application/xml; charset=utf-8".to_owned(),
                    ),
                    (
                        header::CONTENT_DISPOSITION,
                        format!("attachment; filename=\"{base}.xml\""),
                    ),
                ],
                xml,
            )
                .into_response())
        }
        _ => {
            let otio = build_otio(&spec);
            let body = serde_json::to_string_pretty(&otio)
                .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, "json", e))?;
            Ok((
                StatusCode::OK,
                [
                    (
                        header::CONTENT_TYPE,
                        "application/json; charset=utf-8".to_owned(),
                    ),
                    (
                        header::CONTENT_DISPOSITION,
                        format!("attachment; filename=\"{base}.otio\""),
                    ),
                ],
                body,
            )
                .into_response())
        }
    }
}

#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct RenderSelectQuery {
    /// When `true`, resolves each clip's camera/profile/project `.cube` 3D LUT and bakes it during render.
    #[serde(default)]
    pub apply_lut: bool,
    /// Optional browsing project tag used to break project-scoped LUT precedence ties.
    #[serde(default)]
    pub project: Option<String>,
}

/// `POST /v1/selects/{id}/render`: builds an OTIO timeline from a Select reel and submits it
/// directly as a Tapelib render project so render workers conform and render full-res originals.
#[utoipa::path(post, path = "/v1/selects/{id}/render", tag = "edit", params(("id" = String, Path, description = "Select reel ID"), RenderSelectQuery), responses((status = 200, body = tapelib_core::event::ProjectSent), (status = 404, body = ApiError), (status = "default", body = ApiError)))]
pub async fn render_select(
    State(st): State<AppState>,
    Extension(peer): Extension<Peer>,
    UrlPath(id): UrlPath<String>,
    Query(q): Query<RenderSelectQuery>,
) -> ApiResult<tapelib_core::event::ProjectSent> {
    let root = st.cfg.root.clone();
    let sent = with_archive(&st, move |a| {
        let Some(reel) = get_reel(&root, &id).map_err(ApiFailure::from)? else {
            return Err(api_err(
                StatusCode::NOT_FOUND,
                "not-found",
                "select reel not found",
            ));
        };
        let spec =
            build_reel_timeline_spec(&root, a.catalog(), &reel, q.apply_lut, q.project.as_deref())?;
        let otio_bytes = serde_json::to_vec_pretty(&build_otio(&spec))
            .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, "json", e))?;
        Ok(a.add_project("otio", &reel.name, &otio_bytes, &peer.name)?)
    })
    .await?;
    st.render_failures.clear(sent.project);
    Ok(Json(sent))
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct CreateMarkerReq {
    pub start_s: f64,
    #[serde(default)]
    pub duration_s: f64,
    pub label: String,
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub color: String,
}

/// `GET /v1/contents/{cid}/markers`: lists timecode-pinned markers and notes on one clip.
#[utoipa::path(get, path = "/v1/contents/{cid}/markers", tag = "contents", params(("cid" = String, Path, description = "Content ID")), responses((status = 200, body = Vec<ClipMarker>), (status = "default", body = ApiError)))]
pub async fn get_markers(
    State(st): State<AppState>,
    UrlPath(cid): UrlPath<String>,
) -> ApiResult<Vec<ClipMarker>> {
    let cid = content_id(&cid)?;
    let root = st.cfg.root.clone();
    let list =
        tokio::task::spawn_blocking(move || list_markers(&root, cid).map_err(ApiFailure::from))
            .await
            .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e))??;
    Ok(Json(list))
}

/// `POST /v1/contents/{cid}/markers`: pins a new timecode marker / review note on one clip.
#[utoipa::path(post, path = "/v1/contents/{cid}/markers", tag = "contents", params(("cid" = String, Path, description = "Content ID")), request_body = CreateMarkerReq, responses((status = 200, body = ClipMarker), (status = "default", body = ApiError)))]
pub async fn create_marker(
    State(st): State<AppState>,
    Extension(peer): Extension<Peer>,
    UrlPath(cid): UrlPath<String>,
    Json(req): Json<CreateMarkerReq>,
) -> ApiResult<ClipMarker> {
    let cid = content_id(&cid)?;
    let root = st.cfg.root.clone();
    let author = format!(
        "{}:{}",
        serde_json::to_value(peer.role)
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_default(),
        peer.name
    );
    let marker = tokio::task::spawn_blocking(move || {
        add_marker(
            &root,
            cid,
            req.start_s,
            req.duration_s,
            req.label,
            req.note,
            req.color,
            author,
        )
        .map_err(ApiFailure::from)
    })
    .await
    .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e))??;
    Ok(Json(marker))
}

/// `DELETE /v1/contents/{cid}/markers/{marker_id}`: deletes a marker from a clip.
#[utoipa::path(delete, path = "/v1/contents/{cid}/markers/{marker_id}", tag = "contents", params(("cid" = String, Path, description = "Content ID"), ("marker_id" = String, Path, description = "Marker ID")), responses((status = 200, body = serde_json::Value), (status = 404, body = ApiError), (status = "default", body = ApiError)))]
pub async fn remove_marker(
    State(st): State<AppState>,
    UrlPath((cid, marker_id)): UrlPath<(String, String)>,
) -> ApiResult<serde_json::Value> {
    let cid = content_id(&cid)?;
    let root = st.cfg.root.clone();
    let removed = tokio::task::spawn_blocking(move || {
        delete_marker(&root, cid, &marker_id).map_err(ApiFailure::from)
    })
    .await
    .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e))??;
    if removed {
        Ok(Json(serde_json::json!({ "deleted": true })))
    } else {
        Err(api_err(
            StatusCode::NOT_FOUND,
            "not-found",
            "marker not found",
        ))
    }
}
