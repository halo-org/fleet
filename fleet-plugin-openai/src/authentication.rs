use crate::{
    Config, OpenAi,
    bindings::{
        exports::fleet::providers::authentication::{
            AuthenticationKind, AuthenticationMethod, Connection, Guest, OauthClient, OauthConfig,
            OauthEndpoints, OauthRegisteredClient, OauthRegistration, OauthServer,
        },
        fleet::providers::credentials::{self, Credential},
    },
    config::Service,
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use core::fmt;
use fleet_models::Credentials;
use http::{HeaderMap, HeaderValue, header};
use serde::Deserialize;

pub struct HostCredentials(pub Service);

/// An error getting credentials from the host.
#[derive(Debug)]
pub enum CredentialsError {
    /// The user has not signed in.
    SignedOut,
    /// The host could not provide or refresh credentials.
    Host(String),
    /// The saved credential is incompatible with the service.
    Incompatible,
    /// The Codex ID token does not have a readable payload.
    InvalidIdentity,
    /// A credential cannot be used in a header.
    InvalidToken(header::InvalidHeaderValue),
}

#[derive(Deserialize)]
struct Identity {
    #[serde(rename = "https://api.openai.com/auth")]
    auth: Option<Account>,
}

#[derive(Deserialize)]
struct Account {
    chatgpt_account_id: Option<String>,
}

impl Guest for OpenAi {
    #[expect(clippy::unused_async_trait_impl, reason = "matches the WIT export")]
    async fn connections(host_id: String) -> Result<Vec<Connection>, String> {
        let config = Config::load().map_err(|error| crate::error_chain(&error))?;
        Ok(vec![config.service().connection(host_id)])
    }
}

impl Service {
    const fn name(self) -> &'static str {
        match self {
            Self::ChatGpt => "chatgpt-plan",
            Self::Codex => "codex",
            Self::Api => "api",
        }
    }

    fn connection(self, host_id: String) -> Connection {
        match self {
            Self::ChatGpt => Connection {
                name: self.name().into(),
                title: "ChatGPT".into(),
                description: Some(
                    "Eligible requests use your ChatGPT plan. Manage usage and limits in ChatGPT settings."
                        .into(),
                ),
                manage_url: Some("https://chatgpt.com/settings/usage".into()),
                methods: vec![chatgpt_login(host_id)],
            },
            Self::Codex => Connection {
                name: self.name().into(),
                title: "Codex".into(),
                description: Some("Use your ChatGPT plan's Codex allowance.".into()),
                manage_url: Some("https://chatgpt.com/settings/usage".into()),
                methods: vec![codex_login()],
            },
            Self::Api => Connection {
                name: self.name().into(),
                title: "OpenAI API".into(),
                description: None,
                manage_url: None,
                methods: vec![AuthenticationMethod {
                    name: "api-key".into(),
                    title: "API key".into(),
                    kind: AuthenticationKind::ApiKey,
                }],
            },
        }
    }

    fn headers(self, credential: Credential) -> Result<HeaderMap, CredentialsError> {
        let mut headers = HeaderMap::new();
        let token = match (self, credential) {
            (Self::ChatGpt, Credential::Oauth(token)) => token.access_token,
            (Self::Codex, Credential::Oauth(token)) => {
                if let Some(identity) = token.id_token
                    && let Some(id) = account_id(&identity)?
                {
                    headers.insert("chatgpt-account-id", sensitive(&id)?);
                }
                token.access_token
            }
            (Self::Api, Credential::ApiKey(key)) => key,
            _ => return Err(CredentialsError::Incompatible),
        };
        headers.insert(
            header::AUTHORIZATION,
            sensitive(&format!("Bearer {token}"))?,
        );
        Ok(headers)
    }
}

fn server(resource: Option<String>) -> OauthServer {
    OauthServer::Endpoints(OauthEndpoints {
        authorization_url: "https://auth.openai.com/api/accounts/authorize".into(),
        token_url: "https://auth.openai.com/api/accounts/oauth/token".into(),
        resource,
        issuer: Some("https://auth.openai.com".into()),
    })
}

fn chatgpt_login(host_id: String) -> AuthenticationMethod {
    AuthenticationMethod {
        name: "chatgpt".into(),
        title: "Continue with ChatGPT".into(),
        kind: AuthenticationKind::Oauth(OauthConfig {
            server: server(Some("https://api.openai.com/v1".into())),
            client: OauthClient::Registered(OauthRegisteredClient {
                client_id: "dynamic_agent_client".into(),
                redirect_uri: "http://127.0.0.1:0/auth/callback".into(),
                registration: Some(OauthRegistration {
                    client_id_parameter: "client_id".into(),
                    parameters: vec![("agent_name_hint".into(), "Fleet".into())],
                }),
            }),
            scopes: [
                "openid",
                "profile",
                "email",
                "offline_access",
                "resource.invoke",
                "chatgpt.tokens.use.direct",
            ]
            .map(str::to_owned)
            .to_vec(),
            parameters: vec![("ext_agent_host_id".into(), host_id)],
            required_scopes: vec!["chatgpt.tokens.use.direct".into()],
        }),
    }
}

fn codex_login() -> AuthenticationMethod {
    AuthenticationMethod {
        name: "chatgpt".into(),
        title: "Sign in with ChatGPT".into(),
        kind: AuthenticationKind::Oauth(OauthConfig {
            server: server(None),
            client: OauthClient::Registered(OauthRegisteredClient {
                client_id: "app_EMoamEEZ73f0CkXaXp7hrann".into(),
                redirect_uri: "http://127.0.0.1:1455/auth/callback".into(),
                registration: None,
            }),
            scopes: ["openid", "profile", "email", "offline_access"]
                .map(str::to_owned)
                .to_vec(),
            parameters: vec![
                ("id_token_add_organizations".into(), "true".into()),
                ("codex_cli_simplified_flow".into(), "true".into()),
                ("originator".into(), "fleet".into()),
            ],
            required_scopes: vec![],
        }),
    }
}

/// Reads the workspace from the ID token verified by the host.
fn account_id(token: &str) -> Result<Option<String>, CredentialsError> {
    let payload = token
        .split('.')
        .nth(1)
        .ok_or(CredentialsError::InvalidIdentity)?;
    let bytes = URL_SAFE_NO_PAD
        .decode(payload)
        .map_err(|_| CredentialsError::InvalidIdentity)?;
    let identity: Identity =
        serde_json::from_slice(&bytes).map_err(|_| CredentialsError::InvalidIdentity)?;
    Ok(identity.auth.and_then(|auth| auth.chatgpt_account_id))
}

fn sensitive(text: &str) -> Result<HeaderValue, CredentialsError> {
    let mut value = HeaderValue::from_str(text).map_err(CredentialsError::InvalidToken)?;
    value.set_sensitive(true);
    Ok(value)
}

impl Credentials for HostCredentials {
    type Error = CredentialsError;

    async fn get(&self) -> Result<HeaderMap, Self::Error> {
        let credential = credentials::get(self.0.name().into())
            .await
            .map_err(CredentialsError::Host)?
            .ok_or(CredentialsError::SignedOut)?;
        self.0.headers(credential)
    }

    async fn refresh(
        &self,
        rejected: &HeaderMap,
        challenge: Option<&str>,
    ) -> Result<bool, Self::Error> {
        let Some(token) = rejected
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "))
        else {
            return Ok(false);
        };
        credentials::reject(
            self.0.name().into(),
            Some(token.into()),
            challenge.map(Into::into),
        )
        .await
        .map_err(CredentialsError::Host)
    }
}

impl fmt::Display for CredentialsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SignedOut => f.write_str("Set model credentials in Fleet connections"),
            Self::Incompatible => f.write_str("the credential does not match the OpenAI service"),
            Self::InvalidIdentity => f.write_str("invalid Codex identity token"),
            Self::Host(message) => f.write_str(message),
            Self::InvalidToken(_) => f.write_str("invalid OpenAI credential header"),
        }
    }
}

impl core::error::Error for CredentialsError {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::InvalidToken(error) => Some(error),
            Self::SignedOut | Self::Host(_) | Self::InvalidIdentity | Self::Incompatible => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::assert_matches;
    use serde_json::json;

    #[test]
    fn services_use_distinct_connections() {
        let codex = Service::Codex.connection("host".into());
        let api = Service::Api.connection("host".into());
        assert_eq!(codex.name, "codex");
        assert_eq!(api.name, "api");
        assert_matches!(api.methods[0].kind, AuthenticationKind::ApiKey);
        let AuthenticationKind::Oauth(login) = &codex.methods[0].kind else {
            panic!()
        };
        let OauthClient::Registered(client) = &login.client else {
            panic!()
        };
        assert_eq!(client.redirect_uri, "http://127.0.0.1:1455/auth/callback");
        assert!(client.registration.is_none());
    }

    #[test]
    fn chatgpt_registers_a_public_client_and_requires_plan_access() {
        let connection = Service::ChatGpt.connection("host".into());
        assert_eq!(connection.name, "chatgpt-plan");
        assert_eq!(
            connection.manage_url.as_deref(),
            Some("https://chatgpt.com/settings/usage")
        );
        let [method] = connection.methods.as_slice() else {
            panic!()
        };
        assert_eq!(method.title, "Continue with ChatGPT");
        let AuthenticationKind::Oauth(login) = &method.kind else {
            panic!()
        };
        let OauthServer::Endpoints(server) = &login.server else {
            panic!()
        };
        assert_eq!(
            server.authorization_url,
            "https://auth.openai.com/api/accounts/authorize"
        );
        assert_eq!(
            server.token_url,
            "https://auth.openai.com/api/accounts/oauth/token"
        );
        assert_eq!(server.issuer.as_deref(), Some("https://auth.openai.com"));
        assert_eq!(
            server.resource.as_deref(),
            Some("https://api.openai.com/v1")
        );
        let OauthClient::Registered(client) = &login.client else {
            panic!()
        };
        assert_eq!(client.client_id, "dynamic_agent_client");
        assert_eq!(client.redirect_uri, "http://127.0.0.1:0/auth/callback");
        let registration = client.registration.as_ref().unwrap();
        assert_eq!(registration.client_id_parameter, "client_id");
        assert_eq!(
            registration.parameters,
            [("agent_name_hint".into(), "Fleet".into())]
        );
        assert_eq!(
            login.parameters,
            [("ext_agent_host_id".into(), "host".into())]
        );
        assert_eq!(
            login.scopes,
            [
                "openid",
                "profile",
                "email",
                "offline_access",
                "resource.invoke",
                "chatgpt.tokens.use.direct"
            ]
        );
        assert_eq!(login.required_scopes, ["chatgpt.tokens.use.direct"]);
    }

    #[test]
    fn only_codex_sends_the_workspace() {
        let claims = json!({
            "https://api.openai.com/auth": {
                "chatgpt_account_id": "workspace",
                "chatgpt_user_id": "user",
            },
        });
        let payload = URL_SAFE_NO_PAD.encode(claims.to_string());
        let oauth = Credential::Oauth(credentials::OauthCredential {
            access_token: "access".into(),
            id_token: Some(format!("header.{payload}.signature")),
        });
        let key = Credential::ApiKey("key".into());
        let chatgpt = Service::ChatGpt.headers(oauth.clone()).unwrap();
        let codex = Service::Codex.headers(oauth.clone()).unwrap();
        let api = Service::Api.headers(key.clone()).unwrap();

        assert_eq!(chatgpt.len(), 1);
        assert_eq!(chatgpt[header::AUTHORIZATION], "Bearer access");
        assert!(chatgpt[header::AUTHORIZATION].is_sensitive());
        assert_eq!(codex[header::AUTHORIZATION], "Bearer access");
        assert_eq!(codex["chatgpt-account-id"], "workspace");
        assert_eq!(api[header::AUTHORIZATION], "Bearer key");
        assert!(!api.contains_key("chatgpt-account-id"));
        let error = Service::ChatGpt.headers(key.clone()).unwrap_err();
        assert_matches!(error, CredentialsError::Incompatible);
        let error = Service::Codex.headers(key).unwrap_err();
        assert_matches!(error, CredentialsError::Incompatible);
        let error = Service::Api.headers(oauth).unwrap_err();
        assert_matches!(error, CredentialsError::Incompatible);
    }

    #[test]
    fn codex_rejects_an_unreadable_identity() {
        let oauth = Credential::Oauth(credentials::OauthCredential {
            access_token: "access".into(),
            id_token: Some("malformed".into()),
        });
        let error = Service::Codex.headers(oauth).unwrap_err();
        assert_matches!(error, CredentialsError::InvalidIdentity);
    }
}
