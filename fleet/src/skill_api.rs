use crate::{
    Fleet,
    api::{self, ApiError, ResponseBody},
    conventions::Name,
};
use core::{convert::Infallible, error::Error};
use fleet_store::{MAX_SKILL_FILE_BYTES, Skill, SkillPrecondition};
use http_body_util::{BodyExt as _, Full};
use hyper::{
    Method, Response, StatusCode,
    body::{Body, Bytes},
    header::{self, HeaderValue},
    http::request::Parts,
};
use serde::Serialize;

#[derive(Serialize)]
struct ApiSkill {
    name: String,
    version: String,
    description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    files: Option<Vec<ApiSkillFile>>,
}

#[derive(Serialize)]
struct ApiSkillFile {
    path: String,
    size: u64,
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
    let headers = &parts.headers;
    match (&parts.method, segments) {
        (&Method::GET, ["", "skills"]) => skills(fleet).await,
        (&Method::GET, ["", "skills", name]) => skill(fleet, name).await,
        (&Method::DELETE, ["", "skills", name]) => {
            let key = api::idempotency_key(headers)?;
            let expected = api::expected_version(headers, "skill")?;
            fleet
                .delete_skill(key, (*name).into(), expected)
                .await
                .map_err(ApiError::Fleet)?;
            Ok(api::empty_response(StatusCode::NO_CONTENT))
        }
        (_, ["", "skills"]) => Err(ApiError::MethodNotAllowed("GET")),
        (_, ["", "skills", _]) => Err(ApiError::MethodNotAllowed("GET, DELETE")),
        (&Method::GET, ["", "skills", name, path @ ..]) => {
            file(fleet, name, &parse_path(path)?).await
        }
        (&Method::PUT, ["", "skills", name, path @ ..]) => {
            let name = api::parse_name(name, "skill")?;
            put_file(fleet, name, parse_path(path)?, parts, body).await
        }
        (&Method::DELETE, ["", "skills", name, path @ ..]) => {
            let key = api::idempotency_key(headers)?;
            let expected = api::expected_version(headers, "skill")?;
            fleet
                .delete_skill_file(key, (*name).into(), parse_path(path)?, Some(expected))
                .await
                .map_err(ApiError::Fleet)?;
            Ok(api::empty_response(StatusCode::NO_CONTENT))
        }
        (_, ["", "skills", _, ..]) => Err(ApiError::MethodNotAllowed("GET, PUT, DELETE")),
        _ => Err(ApiError::NotFound),
    }
}

async fn skills(fleet: &Fleet) -> Result<Response<ResponseBody>, ApiError> {
    let skills = fleet
        .skills()
        .await
        .map_err(ApiError::Fleet)?
        .into_iter()
        .map(|skill| ApiSkill {
            files: None,
            ..ApiSkill::from(skill)
        })
        .collect::<Vec<_>>();
    Ok(no_store(api::json_response(StatusCode::OK, &skills)))
}

async fn skill(fleet: &Fleet, name: &str) -> Result<Response<ResponseBody>, ApiError> {
    let skill = fleet
        .skill(name)
        .await
        .map_err(ApiError::Fleet)?
        .ok_or(ApiError::SkillNotFound)?;
    Ok(no_store(api::json_response(
        StatusCode::OK,
        &ApiSkill::from(skill),
    )))
}

async fn file(fleet: &Fleet, name: &str, path: &str) -> Result<Response<ResponseBody>, ApiError> {
    let (content, version) = fleet
        .skill_file(name, path)
        .await
        .map_err(ApiError::Fleet)?
        .ok_or(ApiError::SkillFileNotFound)?;
    let mut response = Response::new(
        Full::new(Bytes::from(content))
            .map_err(|never: Infallible| match never {})
            .boxed_unsync(),
    );
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    response.headers_mut().insert(
        header::ETAG,
        format!("\"{version}\"")
            .parse()
            .expect("a version is a valid header"),
    );
    Ok(crate::blob_api::secure_response(response))
}

async fn put_file<B>(
    fleet: &Fleet,
    name: Name,
    path: String,
    parts: &Parts,
    body: B,
) -> Result<Response<ResponseBody>, ApiError>
where
    B: Body<Data = Bytes>,
    B::Error: Into<Box<dyn Error + Send + Sync>>,
{
    let key = api::idempotency_key(&parts.headers)?;
    let expected = api::expected_version_or_none(&parts.headers, "skill")?;
    if parts.headers.contains_key(header::CONTENT_ENCODING) {
        return Err(ApiError::BadRequest(
            "Skill files must be sent without Content-Encoding".into(),
        ));
    }
    let limit = usize::try_from(MAX_SKILL_FILE_BYTES).expect("the file limit fits usize");
    let content = api::read_body(body, limit).await?;
    let precondition = expected.map_or(SkillPrecondition::Missing, SkillPrecondition::Version);
    fleet
        .put_skill_file(key, name.into(), path, content.into(), precondition)
        .await
        .map_err(ApiError::Fleet)?;
    Ok(match expected {
        Some(_) => api::empty_response(StatusCode::NO_CONTENT),
        None => api::created_response(parts.uri.path()),
    })
}

/// Joins and decodes the path segments of a skill file.
fn parse_path(segments: &[&str]) -> Result<String, ApiError> {
    percent_encoding::percent_decode_str(&segments.join("/"))
        .decode_utf8()
        .map(Into::into)
        .map_err(|_| ApiError::BadRequest("Skill file paths must be UTF-8".into()))
}

fn no_store(mut response: Response<ResponseBody>) -> Response<ResponseBody> {
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

impl From<Skill> for ApiSkill {
    fn from(skill: Skill) -> Self {
        Self {
            name: skill.name,
            version: skill.version.to_string(),
            description: skill.description,
            files: Some(
                skill
                    .files
                    .into_iter()
                    .map(|(path, size)| ApiSkillFile { path, size })
                    .collect(),
            ),
        }
    }
}

#[cfg(test)]
mod tests;
