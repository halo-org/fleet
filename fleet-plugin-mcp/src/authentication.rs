use crate::{
    Config, Mcp,
    bindings::{
        exports::fleet::providers::authentication::{
            AuthenticationKind, AuthenticationMethod, Connection, Guest, OauthClient, OauthConfig,
            OauthServer,
        },
        fleet::providers::credentials::{self, Credential},
    },
};
use core::fmt;
use fleet_models::Credentials;
use http::{HeaderMap, HeaderValue, header};

/// The connection holding the server's credentials.
pub const CONNECTION: &str = "server";

/// Credentials of the connection, from the host.
pub struct HostCredentials;

/// An error getting or reporting credentials.
#[derive(Debug)]
pub struct CredentialsError(String);

impl Guest for Mcp {
    #[expect(clippy::unused_async_trait_impl, reason = "matches the WIT export")]
    async fn connections(_host_id: String) -> Result<Vec<Connection>, String> {
        Ok(vec![connection(&Config::load()?)])
    }
}

fn connection(config: &Config) -> Connection {
    Connection {
        name: CONNECTION.into(),
        title: config.authority.to_string(),
        description: Some(format!("The MCP server at {}.", config.url)),
        manage_url: None,
        methods: vec![
            AuthenticationMethod {
                name: "oauth".into(),
                title: "Sign in".into(),
                kind: AuthenticationKind::Oauth(OauthConfig {
                    server: OauthServer::Resource(config.url.clone()),
                    client: OauthClient::Automatic,
                    scopes: Vec::new(),
                    parameters: Vec::new(),
                    required_scopes: Vec::new(),
                }),
            },
            AuthenticationMethod {
                name: "api-key".into(),
                title: "API key".into(),
                kind: AuthenticationKind::ApiKey,
            },
        ],
    }
}

impl Credentials for HostCredentials {
    type Error = CredentialsError;

    async fn get(&self) -> Result<HeaderMap, Self::Error> {
        let mut headers = HeaderMap::new();
        let Some(credential) = credentials::get(CONNECTION.into())
            .await
            .map_err(CredentialsError)?
        else {
            return Ok(headers);
        };
        let token = match credential {
            Credential::ApiKey(key) => key,
            Credential::Oauth(credential) => credential.access_token,
        };
        let mut value = HeaderValue::try_from(format!("Bearer {token}"))
            .map_err(|_| CredentialsError("the credential is not a valid header value".into()))?;
        value.set_sensitive(true);
        headers.insert(header::AUTHORIZATION, value);
        Ok(headers)
    }

    async fn refresh(
        &self,
        rejected: &HeaderMap,
        challenge: Option<&str>,
    ) -> Result<bool, Self::Error> {
        let token = rejected
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "))
            .map(str::to_owned);
        credentials::reject(CONNECTION.into(), token, challenge.map(str::to_owned))
            .await
            .map_err(CredentialsError)
    }
}

impl fmt::Display for CredentialsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl core::error::Error for CredentialsError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_connection_signs_in_to_the_server_as_a_resource() {
        let config = r#"{ "url": "https://mcp.example.com:8443/mcp" }"#;
        let config = Config::parse(config).unwrap();

        let connection = connection(&config);

        assert_eq!(connection.title, "mcp.example.com:8443");
        let [oauth, api_key] = connection.methods.as_slice() else {
            panic!("expected two methods")
        };
        let AuthenticationKind::Oauth(oauth_config) = &oauth.kind else {
            panic!("expected OAuth")
        };
        assert!(matches!(
            &oauth_config.server,
            OauthServer::Resource(url) if url == "https://mcp.example.com:8443/mcp"
        ));
        assert!(matches!(oauth_config.client, OauthClient::Automatic));
        assert!(oauth_config.scopes.is_empty() && oauth_config.required_scopes.is_empty());
        assert!(matches!(api_key.kind, AuthenticationKind::ApiKey));
    }
}
