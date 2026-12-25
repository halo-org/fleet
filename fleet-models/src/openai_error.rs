use core::fmt;
use fleet_core::{BlobId, ModelUsage, ModelsErrorKind, Recovery};
use http::StatusCode;

/// An error from an [`OpenAiModels`](crate::OpenAiModels) provider.
#[derive(Debug)]
pub struct OpenAiError {
    kind: ModelsErrorKind,
    recovery: Recovery,
    detail: Detail,
}

#[derive(Debug)]
enum Detail {
    Message(&'static str),
    Source(&'static str, Box<dyn core::error::Error + Send + Sync>),
    Attachment {
        id: BlobId,
        source: Box<dyn core::error::Error + Send + Sync>,
    },
    Api {
        status: Option<StatusCode>,
        code: Option<Box<str>>,
        message: Option<Box<str>>,
        request_id: Option<Box<str>>,
        usage: Option<ModelUsage>,
    },
}

impl OpenAiError {
    pub(crate) const fn new(kind: ModelsErrorKind, message: &'static str) -> Self {
        Self {
            kind,
            recovery: Recovery::Unknown,
            detail: Detail::Message(message),
        }
    }

    pub(crate) fn source(
        message: &'static str,
        source: impl Into<Box<dyn core::error::Error + Send + Sync>>,
    ) -> Self {
        Self {
            kind: ModelsErrorKind::Other,
            recovery: Recovery::Unknown,
            detail: Detail::Source(message, source.into()),
        }
    }

    pub(crate) fn rejected(
        message: &'static str,
        source: impl core::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self {
            kind: ModelsErrorKind::Other,
            recovery: Recovery::Never,
            detail: Detail::Source(message, Box::new(source)),
        }
    }

    pub(crate) fn blob(
        kind: ModelsErrorKind,
        id: BlobId,
        source: impl core::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self {
            kind,
            recovery: Recovery::Unknown,
            detail: Detail::Attachment {
                id,
                source: Box::new(source),
            },
        }
    }

    pub(crate) fn api(
        status: Option<StatusCode>,
        code: Option<String>,
        message: Option<String>,
        request_id: Option<String>,
        usage: Option<ModelUsage>,
        kind: ModelsErrorKind,
        recovery: Recovery,
    ) -> Self {
        Self {
            kind,
            recovery,
            detail: Detail::Api {
                status,
                code: code.map(String::into_boxed_str),
                message: message.map(String::into_boxed_str),
                request_id: request_id.map(String::into_boxed_str),
                usage,
            },
        }
    }

    pub(crate) fn refusal(&self) -> Option<(&'static str, Option<ModelUsage>)> {
        match &self.detail {
            Detail::Api { code, usage, .. } if code.as_deref() == Some("cyber_policy") => Some((
                "OpenAI declined this request due to possible cybersecurity risk (cyber_policy).",
                *usage,
            )),
            _ => None,
        }
    }

    pub(crate) fn with_recovery(self, recovery: Recovery) -> Self {
        Self { recovery, ..self }
    }
}

impl fmt::Display for OpenAiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.detail {
            Detail::Attachment { id, source: _ } => write!(f, "could not load attachment {id}"),
            Detail::Message(message) | Detail::Source(message, _) => f.write_str(message),
            Detail::Api {
                status,
                code,
                message,
                request_id,
                ..
            } => {
                f.write_str("OpenAI request failed")?;
                if let Some(status) = status {
                    write!(f, " with HTTP {status}")?;
                }
                if let Some(code) = code {
                    write!(f, " ({code})")?;
                }
                if let Some(request_id) = request_id {
                    write!(f, " for request {request_id}")?;
                }
                if let Some(message) = message {
                    write!(f, ": {message}")?;
                }
                Ok(())
            }
        }
    }
}

impl core::error::Error for OpenAiError {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match &self.detail {
            Detail::Source(_, source) | Detail::Attachment { source, .. } => Some(source.as_ref()),
            Detail::Message(_) | Detail::Api { .. } => None,
        }
    }
}

impl fleet_core::Error<ModelsErrorKind> for OpenAiError {
    fn kind(&self) -> ModelsErrorKind {
        self.kind
    }

    fn recovery(&self) -> Recovery {
        self.recovery
    }
}
