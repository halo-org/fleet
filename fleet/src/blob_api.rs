use crate::{
    Fleet,
    api::{self, ApiError, ResponseBody},
};
use core::{convert::Infallible, error::Error};
use fleet_kit::Blobs as _;
use fleet_store::{MAX_UPLOAD_CHUNK_BYTES, StoreError, Upload};
use http_body_util::{BodyExt as _, Full};
use hyper::{
    Method, Response, StatusCode,
    body::{Body, Bytes},
    header,
    http::request::Parts,
};
use serde::{Deserialize, Serialize};

#[cfg(test)]
mod tests;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateUpload {
    id: String,
    media_type: String,
    size: u64,
}

#[derive(Serialize)]
struct ApiUpload {
    id: String,
    media_type: String,
    size: u64,
    offset: u64,
    expires_at: u64,
    blob_id: Option<String>,
}

#[derive(Serialize)]
struct CompleteUploadResponse {
    blob_id: String,
}

pub async fn route<B>(
    fleet: &Fleet,
    parts: &Parts,
    segments: &[&str],
    body: B,
) -> Result<Response<ResponseBody>, ApiError>
where
    B: Body<Data = Bytes>,
    B::Error: Into<Box<dyn Error + Send + Sync>>,
{
    let response = match (&parts.method, segments) {
        (&Method::POST, ["", "uploads"]) => {
            let input: CreateUpload = api::read_json(&parts.headers, body).await?;
            let id = api::parse_id(&input.id)?;
            let upload = fleet
                .mutate(async move |fleet| {
                    fleet
                        .blob_store()
                        .create_upload(id, &input.media_type, input.size)
                        .await
                })
                .await
                .map_err(ApiError::Fleet)?;
            let response = api::json_response(StatusCode::CREATED, &ApiUpload::from(&upload));
            upload_response(&upload, response)
        }
        (&Method::HEAD, ["", "uploads", id]) => {
            let upload = fleet
                .blob_store()
                .upload(api::parse_id(id)?)
                .await
                .map_err(ApiError::Blob)?;
            upload_response(&upload, api::empty_response(StatusCode::OK))
        }
        (&Method::PATCH, ["", "uploads", id]) => {
            let id = api::parse_id(id)?;
            let (offset, content) = read_chunk(&parts.headers, body).await?;
            let upload = fleet
                .mutate(async move |fleet| {
                    fleet.blob_store().append_upload(id, offset, &content).await
                })
                .await
                .map_err(ApiError::Fleet)?;
            upload_response(&upload, api::empty_response(StatusCode::NO_CONTENT))
        }
        (&Method::POST, ["", "uploads", id, "complete"]) => {
            let _: serde_json::Map<String, serde_json::Value> =
                api::read_json(&parts.headers, body).await?;
            let id = api::parse_id(id)?;
            let blob = fleet
                .mutate(async move |fleet| fleet.blob_store().complete_upload(id).await)
                .await
                .map_err(ApiError::Fleet)?;
            api::json_response(
                StatusCode::OK,
                &CompleteUploadResponse {
                    blob_id: blob.to_string(),
                },
            )
        }
        (&Method::DELETE, ["", "uploads", id]) => {
            let id = api::parse_id(id)?;
            fleet
                .mutate(async move |fleet| fleet.blob_store().delete_upload(id).await)
                .await
                .map_err(ApiError::Fleet)?;
            api::empty_response(StatusCode::NO_CONTENT)
        }
        (&Method::GET | &Method::HEAD, ["", "blobs", id]) => {
            read_blob(fleet, api::parse_id(id)?, parts).await?
        }
        (_, ["", "uploads"] | ["", "uploads", _, "complete"]) => {
            return Err(ApiError::MethodNotAllowed("POST"));
        }
        (_, ["", "uploads", _]) => return Err(ApiError::MethodNotAllowed("HEAD, PATCH, DELETE")),
        (_, ["", "blobs", _]) => return Err(ApiError::MethodNotAllowed("GET, HEAD")),
        _ => return Err(ApiError::NotFound),
    };
    Ok(secure_response(response))
}

async fn read_chunk<B>(headers: &hyper::HeaderMap, body: B) -> Result<(u64, Bytes), ApiError>
where
    B: Body<Data = Bytes>,
    B::Error: Into<Box<dyn Error + Send + Sync>>,
{
    if headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        != Some("application/offset+octet-stream")
        || headers.contains_key(header::CONTENT_ENCODING)
    {
        return Err(ApiError::BadRequest(
            "Expected unencoded application/offset+octet-stream".into(),
        ));
    }
    let mut offsets = headers.get_all("upload-offset").iter();
    let offset = offsets
        .next()
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .ok_or_else(|| ApiError::BadRequest("Upload-Offset is required".into()))?;
    if offsets.next().is_some() {
        return Err(ApiError::BadRequest("Upload-Offset must occur once".into()));
    }
    let content = api::read_body(body, MAX_UPLOAD_CHUNK_BYTES).await?;
    Ok((offset, content))
}

/// Adds headers that keep browsers from caching, sniffing or embedding a response elsewhere.
pub fn secure_response(mut response: Response<ResponseBody>) -> Response<ResponseBody> {
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    response.headers_mut().insert(
        "x-content-type-options",
        header::HeaderValue::from_static("nosniff"),
    );
    response.headers_mut().insert(
        "cross-origin-resource-policy",
        header::HeaderValue::from_static("same-origin"),
    );
    response
}

async fn read_blob(
    fleet: &Fleet,
    id: fleet_core::BlobId,
    parts: &Parts,
) -> Result<Response<ResponseBody>, ApiError> {
    let info = fleet
        .blob_store()
        .get(id)
        .await
        .map_err(ApiError::Blob)?
        .ok_or(ApiError::Blob(StoreError::BlobNotFound))?;
    let mut range = 0..info.size;
    let mut response = api::empty_response(StatusCode::OK);
    let headers = &parts.headers;
    response.headers_mut().insert(
        header::ACCEPT_RANGES,
        header::HeaderValue::from_static("bytes"),
    );
    if parts.method == Method::GET {
        if !headers.contains_key(header::IF_RANGE)
            && headers.get_all(header::RANGE).iter().count() == 1
            && let Some(value) = headers
                .get(header::RANGE)
                .and_then(|value| value.to_str().ok())
            && let Some((unit, spec)) = value.split_once('=')
            && unit.eq_ignore_ascii_case("bytes")
            && let Some(selected) = byte_range(spec, info.size)
        {
            if selected.is_empty() {
                *response.status_mut() = StatusCode::RANGE_NOT_SATISFIABLE;
                response.headers_mut().insert(
                    header::CONTENT_RANGE,
                    content_range(&format!("*/{}", info.size))?,
                );
                return Ok(response);
            }
            range = selected;
            *response.status_mut() = StatusCode::PARTIAL_CONTENT;
            let last = range.end.saturating_sub(1);
            response.headers_mut().insert(
                header::CONTENT_RANGE,
                content_range(&format!("{}-{last}/{}", range.start, info.size))?,
            );
        }
        let content = fleet
            .blob_store()
            .read_blob_range(id, range.clone())
            .await
            .map_err(ApiError::Blob)?;
        *response.body_mut() = Full::new(Bytes::from(content))
            .map_err(|never: Infallible| match never {})
            .boxed_unsync();
    }
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        info.media_type
            .parse()
            .map_err(|_| ApiError::Blob(StoreError::InvalidBlob))?,
    );
    response.headers_mut().insert(
        header::CONTENT_LENGTH,
        range.end.saturating_sub(range.start).into(),
    );
    response.headers_mut().insert(
        header::CONTENT_DISPOSITION,
        header::HeaderValue::from_static(
            if info.image.is_some() || fleet_kit::is_audio_video(&info.media_type) {
                "inline"
            } else {
                "attachment"
            },
        ),
    );
    response.headers_mut().insert(
        "content-security-policy",
        header::HeaderValue::from_static("default-src 'none'; sandbox"),
    );
    Ok(response)
}

fn content_range(range: &str) -> Result<header::HeaderValue, ApiError> {
    format!("bytes {range}")
        .parse()
        .map_err(|_| ApiError::Blob(StoreError::InvalidBlob))
}

fn byte_range(spec: &str, size: u64) -> Option<core::ops::Range<u64>> {
    let number = |s: &str| {
        (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
            .then(|| s.parse::<u64>().unwrap_or(u64::MAX))
    };
    let (first, last) = spec.split_once('-')?;
    if first.is_empty() {
        return Some(size.saturating_sub(number(last)?)..size);
    }
    let start = number(first)?;
    if last.is_empty() {
        return Some(start..size);
    }
    let last = number(last)?;
    (start <= last).then(|| start..last.saturating_add(1).min(size))
}

fn upload_response(
    upload: &Upload,
    mut response: Response<ResponseBody>,
) -> Response<ResponseBody> {
    response
        .headers_mut()
        .insert("upload-offset", upload.offset.into());
    response
        .headers_mut()
        .insert("upload-length", upload.size.into());
    response.headers_mut().insert(
        header::LOCATION,
        format!("/uploads/{}", upload.id)
            .parse()
            .expect("upload ID is a header"),
    );
    response
}

impl From<&Upload> for ApiUpload {
    fn from(upload: &Upload) -> Self {
        Self {
            id: upload.id.to_string(),
            media_type: upload.media_type.clone(),
            size: upload.size,
            offset: upload.offset,
            expires_at: upload.expires_at,
            blob_id: upload.blob.map(|id| id.to_string()),
        }
    }
}

pub const fn error_details(error: &StoreError) -> (StatusCode, &'static str, &'static str) {
    match error {
        StoreError::BlobNotFound | StoreError::UploadNotFound => (
            StatusCode::NOT_FOUND,
            "not_found",
            "Blob or upload not found",
        ),
        StoreError::BlobDenied => (StatusCode::FORBIDDEN, "denied", "Blob access denied"),
        StoreError::BlobTooLarge => (
            StatusCode::PAYLOAD_TOO_LARGE,
            "limit_exceeded",
            "Attachment or upload capacity limit exceeded",
        ),
        StoreError::InvalidBlob => (
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_attachment",
            "Invalid, unsupported, or oversized attachment",
        ),
        StoreError::UploadConflict => (
            StatusCode::CONFLICT,
            "conflict",
            "Upload offset or content conflicts with stored state",
        ),
        _ => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "storage_error",
            "Blob storage failed",
        ),
    }
}
