//! A WebAssembly plugin for [ChatGPT](https://developers.openai.com/siwc/token-sharing-open-source/),
//! Codex and the [OpenAI API](https://platform.openai.com).

mod authentication;
mod bindings;
mod config;
mod convert;
mod host_blobs;
mod host_media;
mod models;
mod wasi_http;

pub(crate) use self::{
    authentication::{CredentialsError, HostCredentials},
    bindings::exports::fleet::providers::models::{ModelsError, ModelsErrorKind, Recovery},
    config::Config,
    host_blobs::HostBlobs,
    wasi_http::WasiHttp,
};

use core::time::Duration;

struct OpenAi;

#[cfg(target_arch = "wasm32")]
bindings::export!(OpenAi with_types_in bindings);

impl From<fleet_models::OpenAiError> for ModelsError {
    fn from(error: fleet_models::OpenAiError) -> Self {
        use fleet_core::{Error as _, ModelsErrorKind as Kind, Recovery as CoreRecovery};

        let signed_out =
            core::iter::successors(core::error::Error::source(&error), |error| error.source())
                .any(|error| matches!(error.downcast_ref(), Some(CredentialsError::SignedOut)));

        Self {
            kind: match error.kind() {
                Kind::InvalidContinuation => ModelsErrorKind::InvalidContinuation,
                Kind::InvalidCompaction => ModelsErrorKind::InvalidCompaction,
                Kind::ContextTooLong => ModelsErrorKind::ContextTooLong,
                Kind::Other => ModelsErrorKind::Other,
            },
            recovery: match error.recovery() {
                _ if signed_out => Recovery::Never,
                CoreRecovery::Never => Recovery::Never,
                CoreRecovery::Unknown => Recovery::Unknown,
                CoreRecovery::At(until) => Recovery::At(until.into()),
            },
            message: error_chain(&error),
        }
    }
}

fn error(error: impl core::error::Error) -> ModelsError {
    ModelsError {
        kind: ModelsErrorKind::Other,
        recovery: Recovery::Unknown,
        message: error_chain(&error),
    }
}

/// Reads the host's wall clock.
fn now() -> fleet_core::Timestamp {
    let instant = bindings::wasi::clocks::system_clock::now();
    let since_epoch = u64::try_from(instant.seconds).map_or(Duration::ZERO, |seconds| {
        Duration::new(seconds, instant.nanoseconds)
    });
    u64::try_from(since_epoch.as_millis())
        .unwrap_or(u64::MAX)
        .into()
}

fn error_chain(error: &dyn core::error::Error) -> String {
    let mut message = error.to_string();
    let mut source = error.source();
    while let Some(error) = source {
        message.push_str(": ");
        message.push_str(&error.to_string());
        source = error.source();
    }
    message
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use fleet_core::{Configured, JsonObject, ModelContext, Models as _};
    use fleet_models::{Credentials, Http, OpenAiConfig, OpenAiModels};
    use futures_util::{FutureExt as _, stream};
    use http::{HeaderMap, Request, Response};

    struct NoHttp;

    impl Http for NoHttp {
        type Error = CredentialsError;
        type Body = stream::Empty<Result<Bytes, CredentialsError>>;

        fn send(
            &self,
            _: Request<Bytes>,
        ) -> impl Future<Output = Result<Response<Self::Body>, Self::Error>> + Send {
            core::future::ready(Err(CredentialsError::Host("unreachable".into())))
        }
    }

    struct Failing(fn() -> CredentialsError);

    impl Credentials for Failing {
        type Error = CredentialsError;

        fn get(&self) -> impl Future<Output = Result<HeaderMap, Self::Error>> + Send {
            core::future::ready(Err((self.0)()))
        }
    }

    #[test]
    fn signing_out_rejects_requests() {
        let context = ModelContext {
            model: Configured {
                name: "model".into(),
                config: JsonObject::new(),
            },
            agent_id: 1.into(),
            system_prompt: String::new(),
            tools: Vec::new(),
            role_extensions: JsonObject::new(),
        };
        let cases: [(fn() -> CredentialsError, _); 2] = [
            (|| CredentialsError::SignedOut, true),
            (|| CredentialsError::Host("unavailable".into()), false),
        ];

        for (error, never) in cases {
            let models =
                OpenAiModels::new(NoHttp, Failing(error), OpenAiConfig::default()).unwrap();

            let error = models
                .compact(&context, None, &[], None)
                .now_or_never()
                .unwrap()
                .unwrap_err();
            let error = ModelsError::from(error);
            assert_eq!(error.kind, ModelsErrorKind::Other);
            assert_eq!(matches!(error.recovery, Recovery::Never), never);
        }
    }
}
