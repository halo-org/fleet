//! Model providers for [`fleet_core`].
//!
//! Providers accept an HTTP client and credentials. The `reqwest` feature adds
//! a native HTTP client. No async runtime is required when using a custom client.
//! Use [`OpenAiModels::with_blobs`] for attachments and [`OpenAiModels::with_media`] to
//! inspect and sample recordings through [`fleet_kit::Media`].
//! Image bytes are resolved only while preparing requests, not while loading conversation history.
//! [`OpenAiModels`] sends up to 1,500 images and 40 MiB of image data before base64 encoding.
//! It keeps the newest images and replaces older ones with a note in the request.
//! Compaction stores blob references for the images it retains.
//!
//! ```no_run
//! # #[cfg(feature = "reqwest")]
//! # fn example(metadata: Vec<fleet_core::Model>, key: &str) -> Result<(), Box<dyn core::error::Error>> {
//! use fleet_models::{ApiKey, OpenAiConfig, OpenAiModels, ReqwestHttp};
//!
//! let models = OpenAiModels::new(
//!     ReqwestHttp::new()?,
//!     ApiKey::new(key)?,
//!     OpenAiConfig {
//!         models: metadata,
//!         ..OpenAiConfig::default()
//!     },
//! )?;
//! # Ok(())
//! # }
//! ```

mod credentials;
mod http;
mod openai;
mod openai_error;
mod retry_after;
mod tool_names;

#[cfg(feature = "reqwest")]
mod reqwest_http;

pub use self::{
    credentials::{ApiKey, Credentials},
    http::Http,
    openai::{OpenAiConfig, OpenAiModels},
    openai_error::OpenAiError,
    retry_after::retry_after,
    tool_names::{ToolNameCollision, ToolNameRules, ToolNames},
};

#[cfg(feature = "reqwest")]
pub use self::reqwest_http::ReqwestHttp;
