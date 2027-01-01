use crate::{
    Mcp,
    bindings::{
        exports::fleet::providers::setup::{
            self, ProcessAccess, RegistryAccess, RequiredAccess, RoleAccess, SkillAccess,
        },
        fleet::providers::configuration,
    },
    client::Client,
    wasi_http::{WasiHttp, WasiTimer},
};
use core::time::Duration;
use http::{Uri, uri::Authority};
use serde::Deserialize;
use serde_json::{Value, json};

const DEFAULT_MAX_AGE_SECONDS: u64 = 900;
const DEFAULT_TIMEOUT_SECONDS: u64 = 300;
const MAX_SECONDS: u64 = 86_400;

/// The provider config.
#[derive(Debug)]
pub struct Config {
    /// The MCP endpoint as configured.
    pub url: String,
    /// The parsed endpoint.
    pub endpoint: Uri,
    /// The host and any port of the endpoint.
    pub authority: Authority,
    /// Whether tool annotations are trusted to allow retries.
    pub trust_annotations: bool,
    /// How long a tool list is reused when the server gives no positive lifetime.
    pub tool_list_max_age_seconds: u64,
    /// The time limit of one request.
    pub timeout: Duration,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Fields {
    url: String,
    trust_annotations: Option<bool>,
    tool_list_max_age_seconds: Option<u64>,
    timeout_seconds: Option<u64>,
}

impl Config {
    pub fn load() -> Result<Self, String> {
        Self::parse(&configuration::get())
    }

    pub fn parse(config: &str) -> Result<Self, String> {
        let fields: Fields =
            serde_json::from_str(config).map_err(|error| format!("invalid config: {error}"))?;
        let endpoint = fields.url.parse::<Uri>().ok();
        let authority = endpoint
            .as_ref()
            .filter(|endpoint| matches!(endpoint.scheme_str(), Some("http" | "https")))
            .and_then(Uri::authority)
            .filter(|authority| is_origin(authority) && !fields.url.contains('#'))
            .cloned()
            .ok_or_else(|| {
                "invalid config: url must be an HTTP or HTTPS URL with a host and an optional port, without credentials, a wildcard or a fragment".to_owned()
            })?;
        let endpoint = endpoint.unwrap_or_default();
        let tool_list_max_age_seconds = fields
            .tool_list_max_age_seconds
            .unwrap_or(DEFAULT_MAX_AGE_SECONDS);
        if tool_list_max_age_seconds > MAX_SECONDS {
            return Err(format!(
                "invalid config: tool_list_max_age_seconds may be at most {MAX_SECONDS}"
            ));
        }
        let timeout_seconds = fields.timeout_seconds.unwrap_or(DEFAULT_TIMEOUT_SECONDS);
        if !(1..=MAX_SECONDS).contains(&timeout_seconds) {
            return Err(format!(
                "invalid config: timeout_seconds must be from 1 to {MAX_SECONDS}"
            ));
        }
        Ok(Self {
            url: fields.url,
            endpoint,
            authority,
            trust_annotations: fields.trust_annotations.unwrap_or_default(),
            tool_list_max_age_seconds,
            timeout: Duration::from_secs(timeout_seconds),
        })
    }

    /// Returns a client of the server.
    pub fn client(&self) -> Client<WasiHttp, crate::HostCredentials, WasiTimer> {
        Client::new(
            WasiHttp,
            crate::HostCredentials,
            WasiTimer,
            self.endpoint.clone(),
            self.timeout,
            crate::wasi_http::first_request_id(),
        )
    }

    fn origin(&self) -> String {
        format!(
            "{}://{}",
            self.endpoint.scheme_str().unwrap_or_default(),
            self.authority,
        )
    }
}

/// Returns whether an authority is a host and an optional port, without credentials.
fn is_origin(authority: &Authority) -> bool {
    let host = authority.host();
    let port = authority
        .as_str()
        .strip_prefix(host)
        .map(|rest| rest.strip_prefix(':'));
    !host.is_empty()
        && !host.contains('*')
        && match port {
            Some(None) => authority.as_str() == host,
            Some(Some(port)) => !port.starts_with('0') && port.parse::<u16>().is_ok(),
            None => false,
        }
}

impl setup::Guest for Mcp {
    #[expect(clippy::unused_async_trait_impl, reason = "matches the WIT export")]
    async fn schema() -> String {
        schema().to_string()
    }

    #[expect(clippy::unused_async_trait_impl, reason = "matches the WIT export")]
    async fn requirements() -> Result<RequiredAccess, String> {
        requirements(&configuration::get())
    }
}

fn schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "url": {
                "type": "string",
                "title": "URL",
                "description": "The MCP endpoint, such as https://mcp.example.com/mcp. It uses http or https without credentials or a fragment, and receives the connection's bearer credentials.",
            },
            "trust_annotations": {
                "type": ["boolean", "null"],
                "title": "Trust annotations",
                "description": "Whether to trust the server's tool annotations. Calls that may have run already are retried only for trusted tools marked read-only or idempotent.",
                "default": false,
            },
            "tool_list_max_age_seconds": {
                "type": ["integer", "null"],
                "minimum": 0,
                "maximum": MAX_SECONDS,
                "title": "Tool list lifetime",
                "description": "How long a tool list is reused, in seconds, when the server gives no positive lifetime.",
                "default": DEFAULT_MAX_AGE_SECONDS,
            },
            "timeout_seconds": {
                "type": ["integer", "null"],
                "minimum": 1,
                "maximum": MAX_SECONDS,
                "title": "Timeout",
                "description": "How long one request may take, in seconds, including reading a streamed response.",
                "default": DEFAULT_TIMEOUT_SECONDS,
            },
        },
        "required": ["url"],
        "additionalProperties": false,
    })
}

fn requirements(config: &str) -> Result<RequiredAccess, String> {
    let config = Config::parse(config)?;
    Ok(RequiredAccess {
        blobs: true,
        databases: false,
        http: vec![config.origin()],
        websockets: Vec::new(),
        filesystem: Vec::new(),
        process: ProcessAccess::None,
        workers: false,
        credentials: true,
        workspace: false,
        workspaces: false,
        roles: RoleAccess::None,
        skills: SkillAccess::None,
        agents: false,
        agent_tasks: false,
        inspection: false,
        tool_calls: false,
        tool_access: false,
        registry: RegistryAccess::None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_has_defaults() {
        let config = Config::parse(r#"{ "url": "https://mcp.example.com/mcp?tenant=1" }"#).unwrap();

        assert_eq!(config.url, "https://mcp.example.com/mcp?tenant=1");
        let at = Config::parse(r#"{ "url": "https://example.com/@team/mcp?email=a@b" }"#).unwrap();
        assert_eq!(at.authority, "example.com");
        assert_eq!(config.authority, "mcp.example.com");
        assert!(!config.trust_annotations);
        assert_eq!(config.tool_list_max_age_seconds, 900);
        assert_eq!(config.timeout, Duration::from_secs(300));

        let config = Config::parse(
            &json!({
                "url": "http://127.0.0.1:8080/mcp",
                "trust_annotations": true,
                "tool_list_max_age_seconds": 0,
                "timeout_seconds": null,
            })
            .to_string(),
        )
        .unwrap();
        assert!(config.trust_annotations);
        assert_eq!(config.tool_list_max_age_seconds, 0);
        assert_eq!(config.timeout, Duration::from_secs(300));
    }

    #[test]
    fn invalid_configs_are_rejected() {
        let url = "invalid config: url must be an HTTP or HTTPS URL with a host and an optional port, without credentials, a wildcard or a fragment";
        let cases = [
            (json!({ "url": "ftp://example.com/mcp" }), url),
            (json!({ "url": "https://user:secret@example.com/mcp" }), url),
            (json!({ "url": "https://example.com:invalid/mcp" }), url),
            (json!({ "url": "https://example.com:0/mcp" }), url),
            (json!({ "url": "https://example.com/mcp#tools" }), url),
            (json!({ "url": "https://*.example.com/mcp" }), url),
            (json!({ "url": "/mcp" }), url),
            (
                json!({ "url": "https://example.com", "tool_list_max_age_seconds": 86_401 }),
                "invalid config: tool_list_max_age_seconds may be at most 86400",
            ),
            (
                json!({ "url": "https://example.com", "timeout_seconds": 0 }),
                "invalid config: timeout_seconds must be from 1 to 86400",
            ),
            (
                json!({ "url": "https://example.com", "headers": {} }),
                "invalid config: unknown field `headers`",
            ),
            (json!({}), "invalid config: missing field `url`"),
        ];

        for (config, message) in cases {
            let error = Config::parse(&config.to_string()).unwrap_err();
            assert!(error.starts_with(message), "{error}");
            assert!(!error.contains("secret"), "{error}");
        }
    }

    #[test]
    fn schema_describes_the_provider_config() {
        let schema = schema();

        let properties = schema["properties"]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>();
        assert_eq!(
            properties,
            [
                "timeout_seconds",
                "tool_list_max_age_seconds",
                "trust_annotations",
                "url"
            ],
        );
        assert_eq!(schema["required"], json!(["url"]));
        assert_eq!(schema["additionalProperties"], false);
    }

    #[test]
    fn requirements_name_the_url_origin_credentials_and_blobs() {
        for (url, origin) in [
            ("https://mcp.example.com/v1/mcp", "https://mcp.example.com"),
            ("http://127.0.0.1:8080/mcp", "http://127.0.0.1:8080"),
        ] {
            let access = requirements(&json!({ "url": url }).to_string()).unwrap();
            assert_eq!(access.http, [origin]);
            assert!(access.credentials && access.blobs);
            assert!(!access.workers && !access.workspaces && !access.agents && !access.tool_calls);
        }
    }
}
