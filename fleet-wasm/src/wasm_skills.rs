use crate::{WasmCapability, WasmState, bindings::skills};
use core::fmt;
use fleet_core::AgentId;
use futures_util::future::BoxFuture;
use std::{collections::BTreeMap, sync::Arc};
use wasmtime::component::{Accessor, HasSelf};

/// Skills available to WebAssembly tool calls.
///
/// Each tool call receives skill access from the agent factory.
#[derive(Clone)]
pub struct WasmSkills(Arc<dyn Fn(AgentId) -> WasmAgentSkills + Send + Sync>);

/// Skill access for a single agent's tool call.
#[derive(Clone)]
pub struct WasmAgentSkills {
    provider: Arc<dyn SkillsObject>,
    writable: bool,
}

/// Stored skills that [`WasmSkills`] exposes to tool calls.
///
/// A skill is a `SKILL.md` file and any other files at relative paths. Every change to a skill's
/// files gives it a new version, unique within the store, so a recreated skill has a new version.
///
/// # Idempotency
///
/// Mutations called repeatedly with the same idempotency key and arguments perform their side
/// effects once. After a mutation succeeds, matching retries return success even if the skill
/// has since changed. Reusing a key with different arguments returns an
/// [`IdempotencyConflict`](WasmSkillsErrorKind::IdempotencyConflict) error. Failed mutations do
/// not use up their key.
pub trait WasmSkillStore {
    /// The error type returned by this store.
    type Error: fleet_core::Error<WasmSkillsErrorKind> + 'static;

    /// Lists the stored skills by name.
    fn skills(&self) -> impl Future<Output = Result<Vec<WasmSkill>, Self::Error>> + Send;

    /// Returns a stored skill.
    fn skill(
        &self,
        name: &str,
    ) -> impl Future<Output = Result<Option<WasmSkill>, Self::Error>> + Send;

    /// Returns a file of a skill and the skill's version.
    fn read_file(
        &self,
        name: &str,
        path: &str,
    ) -> impl Future<Output = Result<Option<(Vec<u8>, u128)>, Self::Error>> + Send;

    /// Creates or replaces a file of a skill if the skill meets the precondition.
    ///
    /// A skill is created by writing its `SKILL.md`, and writing another file to a missing skill
    /// fails. Writing identical content keeps the version.
    fn write_file(
        &self,
        idempotency_key: &str,
        name: &str,
        path: &str,
        content: Vec<u8>,
        precondition: WasmSkillPrecondition,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Deletes a file other than `SKILL.md` if the skill's version matches, or any version for
    /// `None`.
    fn delete_file(
        &self,
        idempotency_key: &str,
        name: &str,
        path: &str,
        expected: Option<u128>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Deletes a skill and its files if its version matches.
    fn delete_skill(
        &self,
        idempotency_key: &str,
        name: &str,
        expected: u128,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;
}

/// A stored skill.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WasmSkill {
    /// The name that uniquely identifies the skill.
    pub name: String,
    /// The version of the skill.
    pub version: u128,
    /// The description in the frontmatter of `SKILL.md`.
    pub description: String,
    /// The size in bytes of each file by path, including `SKILL.md`.
    pub files: BTreeMap<String, u64>,
}

/// What a write requires of the skill it writes to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WasmSkillPrecondition {
    /// The skill must not exist, so the write creates it.
    Missing,
    /// The skill's version must match.
    Version(u128),
    /// The skill may have any version, and writing `SKILL.md` creates a missing skill.
    Any,
}

/// The kind of error returned by a [`WasmSkillStore`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WasmSkillsErrorKind {
    /// The skill's version does not match the expected version, or the skill or file is missing.
    PreconditionFailed,
    /// The idempotency key was used with different arguments.
    IdempotencyConflict,
    /// The store does not accept the name, path or file.
    InvalidSkill,
    /// An error not covered by any other kind.
    Other,
}

trait SkillsObject: Send + Sync {
    fn list(&self) -> BoxFuture<'_, Result<Vec<skills::Skill>, skills::SkillsError>>;
    fn get(
        &self,
        name: String,
    ) -> BoxFuture<'_, Result<Option<skills::Skill>, skills::SkillsError>>;
    fn read(
        &self,
        name: String,
        path: String,
    ) -> BoxFuture<'_, Result<Option<skills::FileContent>, skills::SkillsError>>;
    fn write(
        &self,
        idempotency_key: String,
        name: String,
        path: String,
        content: Vec<u8>,
        precondition: skills::SkillPrecondition,
    ) -> BoxFuture<'_, Result<(), skills::SkillsError>>;
    fn delete_file(
        &self,
        idempotency_key: String,
        name: String,
        path: String,
        expected: Option<skills::SkillVersion>,
    ) -> BoxFuture<'_, Result<(), skills::SkillsError>>;
    fn delete(
        &self,
        idempotency_key: String,
        name: String,
        expected: skills::SkillVersion,
    ) -> BoxFuture<'_, Result<(), skills::SkillsError>>;
}

impl WasmSkills {
    /// Supplies a factory for agent-scoped skill access.
    pub fn new<S: WasmSkillStore + Send + Sync + 'static>(
        factory: impl Fn(AgentId) -> S + Send + Sync + 'static,
    ) -> Self {
        Self(Arc::new(move |id| WasmAgentSkills {
            provider: Arc::new(factory(id)),
            writable: true,
        }))
    }

    /// Restricts the capability to reading skills.
    #[must_use]
    pub fn read_only(self) -> Self {
        Self(Arc::new(move |id| {
            let mut skills = (self.0)(id);
            skills.writable = false;
            skills
        }))
    }

    pub(crate) fn for_agent(&self, id: AgentId) -> WasmAgentSkills {
        (self.0)(id)
    }
}

impl fmt::Debug for WasmSkills {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WasmSkills").finish_non_exhaustive()
    }
}

impl<S: WasmSkillStore + Send + Sync> SkillsObject for S {
    fn list(&self) -> BoxFuture<'_, Result<Vec<skills::Skill>, skills::SkillsError>> {
        Box::pin(async move {
            Ok(WasmSkillStore::skills(self)
                .await
                .map_err(|source| error(&source))?
                .into_iter()
                .map(Into::into)
                .collect())
        })
    }

    fn get(
        &self,
        name: String,
    ) -> BoxFuture<'_, Result<Option<skills::Skill>, skills::SkillsError>> {
        Box::pin(async move {
            Ok(WasmSkillStore::skill(self, &name)
                .await
                .map_err(|source| error(&source))?
                .map(Into::into))
        })
    }

    fn read(
        &self,
        name: String,
        path: String,
    ) -> BoxFuture<'_, Result<Option<skills::FileContent>, skills::SkillsError>> {
        Box::pin(async move {
            Ok(WasmSkillStore::read_file(self, &name, &path)
                .await
                .map_err(|source| error(&source))?
                .map(|(content, version)| skills::FileContent {
                    content,
                    version: version.into(),
                }))
        })
    }

    fn write(
        &self,
        idempotency_key: String,
        name: String,
        path: String,
        content: Vec<u8>,
        precondition: skills::SkillPrecondition,
    ) -> BoxFuture<'_, Result<(), skills::SkillsError>> {
        Box::pin(async move {
            let precondition = precondition.into();
            WasmSkillStore::write_file(self, &idempotency_key, &name, &path, content, precondition)
                .await
                .map_err(|source| error(&source))
        })
    }

    fn delete_file(
        &self,
        idempotency_key: String,
        name: String,
        path: String,
        expected: Option<skills::SkillVersion>,
    ) -> BoxFuture<'_, Result<(), skills::SkillsError>> {
        Box::pin(async move {
            let expected = expected.map(Into::into);
            WasmSkillStore::delete_file(self, &idempotency_key, &name, &path, expected)
                .await
                .map_err(|source| error(&source))
        })
    }

    fn delete(
        &self,
        idempotency_key: String,
        name: String,
        expected: skills::SkillVersion,
    ) -> BoxFuture<'_, Result<(), skills::SkillsError>> {
        Box::pin(async move {
            WasmSkillStore::delete_skill(self, &idempotency_key, &name, expected.into())
                .await
                .map_err(|source| error(&source))
        })
    }
}

impl skills::Host for WasmState {}

impl skills::HostWithStore<WasmState> for HasSelf<WasmState> {
    async fn list(
        store: &Accessor<WasmState, Self>,
    ) -> Result<Vec<skills::Skill>, skills::SkillsError> {
        host(store)?.provider.list().await
    }

    async fn get(
        store: &Accessor<WasmState, Self>,
        name: String,
    ) -> Result<Option<skills::Skill>, skills::SkillsError> {
        host(store)?.provider.get(name).await
    }

    async fn read(
        store: &Accessor<WasmState, Self>,
        name: String,
        path: String,
    ) -> Result<Option<skills::FileContent>, skills::SkillsError> {
        host(store)?.provider.read(name, path).await
    }

    async fn write(
        store: &Accessor<WasmState, Self>,
        idempotency_key: String,
        name: String,
        path: String,
        content: Vec<u8>,
        precondition: skills::SkillPrecondition,
    ) -> Result<(), skills::SkillsError> {
        writable(store)?
            .provider
            .write(idempotency_key, name, path, content, precondition)
            .await
    }

    async fn delete_file(
        store: &Accessor<WasmState, Self>,
        idempotency_key: String,
        name: String,
        path: String,
        expected: Option<skills::SkillVersion>,
    ) -> Result<(), skills::SkillsError> {
        writable(store)?
            .provider
            .delete_file(idempotency_key, name, path, expected)
            .await
    }

    async fn delete(
        store: &Accessor<WasmState, Self>,
        idempotency_key: String,
        name: String,
        expected: skills::SkillVersion,
    ) -> Result<(), skills::SkillsError> {
        writable(store)?
            .provider
            .delete(idempotency_key, name, expected)
            .await
    }
}

fn host(
    store: &Accessor<WasmState, HasSelf<WasmState>>,
) -> Result<WasmAgentSkills, skills::SkillsError> {
    store.with(|mut access| {
        let state = access.get();
        state.skills().ok_or_else(|| skills::SkillsError {
            kind: skills::SkillsErrorKind::Other,
            message: state.unavailable(WasmCapability::Skills, "skills are not available"),
        })
    })
}

fn writable(
    store: &Accessor<WasmState, HasSelf<WasmState>>,
) -> Result<WasmAgentSkills, skills::SkillsError> {
    let host = host(store)?;
    if !host.writable {
        return Err(skills::SkillsError {
            kind: skills::SkillsErrorKind::Other,
            message: "skill writes are not allowed".into(),
        });
    }
    Ok(host)
}

impl From<WasmSkill> for skills::Skill {
    fn from(value: WasmSkill) -> Self {
        Self {
            name: value.name,
            version: value.version.into(),
            description: value.description,
            files: value
                .files
                .into_iter()
                .map(|(path, size)| skills::SkillFile { path, size })
                .collect(),
        }
    }
}

impl From<skills::SkillPrecondition> for WasmSkillPrecondition {
    fn from(precondition: skills::SkillPrecondition) -> Self {
        match precondition {
            skills::SkillPrecondition::Missing => Self::Missing,
            skills::SkillPrecondition::Version(version) => Self::Version(version.into()),
            skills::SkillPrecondition::Any => Self::Any,
        }
    }
}

impl From<u128> for skills::SkillVersion {
    fn from(version: u128) -> Self {
        Self {
            high: u64::try_from(version >> 64).expect("high bits fit in u64"),
            low: u64::try_from(version & u128::from(u64::MAX)).expect("low bits fit in u64"),
        }
    }
}

impl From<skills::SkillVersion> for u128 {
    fn from(version: skills::SkillVersion) -> Self {
        (Self::from(version.high) << 64) | Self::from(version.low)
    }
}

fn error(error: &impl fleet_core::Error<WasmSkillsErrorKind>) -> skills::SkillsError {
    let mut message = error.to_string();
    let mut source = error.source();
    while let Some(error) = source {
        message.push_str(": ");
        message.push_str(&error.to_string());
        source = error.source();
    }
    skills::SkillsError {
        kind: match error.kind() {
            WasmSkillsErrorKind::PreconditionFailed => skills::SkillsErrorKind::PreconditionFailed,
            WasmSkillsErrorKind::IdempotencyConflict => {
                skills::SkillsErrorKind::IdempotencyConflict
            }
            WasmSkillsErrorKind::InvalidSkill => skills::SkillsErrorKind::InvalidSkill,
            WasmSkillsErrorKind::Other => skills::SkillsErrorKind::Other,
        },
        message,
    }
}
