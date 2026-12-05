use super::*;
use fleet_store::Store;
use hyper::Request;
use serde_json::{Value, json};

const INSTRUCTIONS: &str =
    "---\nname: pdf\ndescription: Extracts text from PDFs.\n---\n\nRun it.\n";

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

async fn send(
    fleet: &Fleet,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> Response<ResponseBody> {
    let mut request = Request::builder().method(method).uri(path);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let request = request
        .body(Full::new(Bytes::from(body.to_owned())))
        .unwrap();
    crate::api::handle(fleet.clone(), request).await.unwrap()
}

async fn body(response: Response<ResponseBody>) -> Value {
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

#[test]
fn skills_are_edited_file_by_file_with_versions() {
    let fleet = Fleet::new(Store::memory().unwrap(), None);
    let create = [("idempotency-key", "create"), ("if-none-match", "*")];

    runtime().block_on(async {
        let response = send(&fleet, "PUT", "/skills/pdf/SKILL.md", &[], INSTRUCTIONS).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        for _ in 0..2 {
            let response = send(&fleet, "PUT", "/skills/pdf/SKILL.md", &create, INSTRUCTIONS).await;
            assert_eq!(response.status(), StatusCode::CREATED);
            assert_eq!(response.headers()[header::LOCATION], "/skills/pdf/SKILL.md");
        }
        let response = send(&fleet, "PUT", "/skills/pdf/SKILL.md", &create, "").await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(
            body(response).await["error"]["code"],
            "idempotency_conflict"
        );
        let again = [("idempotency-key", "again"), ("if-none-match", "*")];
        let response = send(&fleet, "PUT", "/skills/pdf/SKILL.md", &again, INSTRUCTIONS).await;
        assert_eq!(response.status(), StatusCode::PRECONDITION_FAILED);

        let skill = body(send(&fleet, "GET", "/skills/pdf", &[], "").await).await;
        let created = format!("\"{}\"", skill["version"].as_str().unwrap());
        let edit = [("idempotency-key", "edit"), ("if-match", created.as_str())];
        let path = "/skills/pdf/assets/caf%C3%A9%201.txt";
        let response = send(&fleet, "PUT", path, &edit, "caf\u{e9}").await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let stale = [("idempotency-key", "stale"), ("if-match", created.as_str())];
        let response = send(&fleet, "PUT", path, &stale, "tea").await;
        assert_eq!(response.status(), StatusCode::PRECONDITION_FAILED);

        let response = send(&fleet, "GET", "/skills", &[], "").await;
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        let skills = body(response).await;
        let version = skills[0]["version"].as_str().unwrap().to_owned();
        assert_eq!(
            skills,
            json!([
                {
                    "name": "pdf",
                    "version": version,
                    "description": "Extracts text from PDFs.",
                },
            ]),
        );
        let skill = body(send(&fleet, "GET", "/skills/pdf", &[], "").await).await;
        assert_eq!(
            skill,
            json!({
                "name": "pdf",
                "version": version,
                "description": "Extracts text from PDFs.",
                "files": [
                    { "path": "SKILL.md", "size": INSTRUCTIONS.len() },
                    { "path": "assets/caf\u{e9} 1.txt", "size": 5 },
                ],
            }),
        );
        let response = send(&fleet, "GET", path, &[], "").await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "application/octet-stream"
        );
        assert_eq!(response.headers()[header::ETAG], format!("\"{version}\""));
        let content = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(content, "caf\u{e9}".as_bytes());

        let current = format!("\"{version}\"");
        let delete = [
            ("idempotency-key", "delete"),
            ("if-match", current.as_str()),
        ];
        let response = send(&fleet, "DELETE", "/skills/pdf/SKILL.md", &delete, "").await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let response = send(&fleet, "DELETE", path, &delete, "").await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let response = send(&fleet, "GET", path, &[], "").await;
        assert_eq!(
            body(response).await["error"]["code"],
            "skill_file_not_found"
        );
        let outdated = [
            ("idempotency-key", "outdated"),
            ("if-match", current.as_str()),
        ];
        let response = send(&fleet, "DELETE", "/skills/pdf", &outdated, "").await;
        assert_eq!(response.status(), StatusCode::PRECONDITION_FAILED);
        let skill = body(send(&fleet, "GET", "/skills/pdf", &[], "").await).await;
        let current = format!("\"{}\"", skill["version"].as_str().unwrap());
        let delete = [
            ("idempotency-key", "remove"),
            ("if-match", current.as_str()),
        ];
        let response = send(&fleet, "DELETE", "/skills/pdf", &delete, "").await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let response = send(&fleet, "GET", "/skills/pdf", &[], "").await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(body(response).await["error"]["code"], "skill_not_found");
    });
}

#[test]
fn skills_are_checked_when_written() {
    let fleet = Fleet::new(Store::memory().unwrap(), None);
    let create = [("idempotency-key", "create"), ("if-none-match", "*")];

    runtime().block_on(async {
        let response = send(&fleet, "PUT", "/skills/csv/SKILL.md", &create, INSTRUCTIONS).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            body(response).await["error"],
            json!({
                "code": "invalid_request",
                "message": "the name in the SKILL.md frontmatter must be csv",
            }),
        );
        let response = send(&fleet, "PUT", "/skills/pdf/notes.md", &create, "Notes.").await;
        assert_eq!(
            body(response).await["error"]["message"],
            "a skill is created by writing SKILL.md"
        );
        let response = send(&fleet, "PUT", "/skills/a%20b/SKILL.md", &create, "").await;
        assert_eq!(
            body(response).await["error"]["message"],
            "Invalid skill name: name \"a%20b\" must have 1 to 64 ASCII letters, digits, - or _"
        );
        let response = send(&fleet, "PUT", "/skills/pdf/a/../b", &create, "").await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let response = send(&fleet, "POST", "/skills/pdf/SKILL.md", &create, "").await;
        assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(response.headers()[header::ALLOW], "GET, PUT, DELETE");
    });
}
