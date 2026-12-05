use crate::conventions::{ConventionError, Name};
use crate::{Fleet, FleetError};
use core::{error::Error, fmt};
use fleet_core::AgentId;
use fleet_store::{Skill, SkillPrecondition, StoreError};
use fleet_wasm::{WasmSkill, WasmSkillPrecondition, WasmSkillStore, WasmSkillsErrorKind};

/// Skills available to a plugin provider's tool calls for an agent.
///
/// Written skills must have valid names. Idempotency keys are scoped to the provider and agent.
pub struct PluginSkills {
    fleet: Fleet,
    scope: String,
}

/// An error returned by [`PluginSkills`].
#[derive(Debug)]
pub enum PluginSkillsError {
    /// The skill name is invalid.
    InvalidName(ConventionError),
    /// The file breaks a rule of skills.
    Invalid(String),
    /// A fleet operation failed.
    Fleet(FleetError),
}

impl PluginSkills {
    /// Creates skill access for a provider's tool calls on behalf of an agent.
    pub fn new(fleet: Fleet, provider: &str, agent: AgentId) -> Self {
        Self {
            fleet,
            scope: format!("plugin:{provider}:{agent}"),
        }
    }

    fn key(&self, idempotency_key: &str) -> String {
        format!("{}:{idempotency_key}", self.scope)
    }
}

impl WasmSkillStore for PluginSkills {
    type Error = PluginSkillsError;

    async fn skills(&self) -> Result<Vec<WasmSkill>, PluginSkillsError> {
        let skills = self
            .fleet
            .skills()
            .await
            .map_err(PluginSkillsError::Fleet)?;
        Ok(skills.into_iter().map(skill).collect())
    }

    async fn skill(&self, name: &str) -> Result<Option<WasmSkill>, PluginSkillsError> {
        let skill = self
            .fleet
            .skill(name)
            .await
            .map_err(PluginSkillsError::Fleet)?;
        Ok(skill.map(self::skill))
    }

    async fn read_file(
        &self,
        name: &str,
        path: &str,
    ) -> Result<Option<(Vec<u8>, u128)>, PluginSkillsError> {
        self.fleet
            .skill_file(name, path)
            .await
            .map_err(PluginSkillsError::Fleet)
    }

    async fn write_file(
        &self,
        idempotency_key: &str,
        name: &str,
        path: &str,
        content: Vec<u8>,
        precondition: WasmSkillPrecondition,
    ) -> Result<(), PluginSkillsError> {
        name.parse::<Name>()
            .map_err(PluginSkillsError::InvalidName)?;
        let precondition = match precondition {
            WasmSkillPrecondition::Missing => SkillPrecondition::Missing,
            WasmSkillPrecondition::Version(version) => SkillPrecondition::Version(version),
            WasmSkillPrecondition::Any => SkillPrecondition::Any,
        };
        self.fleet
            .put_skill_file(
                self.key(idempotency_key),
                name.into(),
                path.into(),
                content,
                precondition,
            )
            .await
            .map_err(PluginSkillsError::from)
    }

    async fn delete_file(
        &self,
        idempotency_key: &str,
        name: &str,
        path: &str,
        expected: Option<u128>,
    ) -> Result<(), PluginSkillsError> {
        self.fleet
            .delete_skill_file(
                self.key(idempotency_key),
                name.into(),
                path.into(),
                expected,
            )
            .await
            .map_err(PluginSkillsError::from)
    }

    async fn delete_skill(
        &self,
        idempotency_key: &str,
        name: &str,
        expected: u128,
    ) -> Result<(), PluginSkillsError> {
        self.fleet
            .delete_skill(self.key(idempotency_key), name.into(), expected)
            .await
            .map_err(PluginSkillsError::from)
    }
}

fn skill(skill: Skill) -> WasmSkill {
    WasmSkill {
        name: skill.name,
        version: skill.version,
        description: skill.description,
        files: skill.files,
    }
}

impl From<FleetError> for PluginSkillsError {
    fn from(error: FleetError) -> Self {
        match error {
            FleetError::Store(StoreError::InvalidSkill(message)) => Self::Invalid(message),
            error => Self::Fleet(error),
        }
    }
}

impl fmt::Display for PluginSkillsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidName(error) => write!(f, "{error}"),
            Self::Invalid(message) => f.write_str(message),
            Self::Fleet(_) => f.write_str("skill operation failed"),
        }
    }
}

impl Error for PluginSkillsError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::InvalidName(_) | Self::Invalid(_) => None,
            Self::Fleet(source) => Some(source),
        }
    }
}

impl fleet_core::Error<WasmSkillsErrorKind> for PluginSkillsError {
    fn kind(&self) -> WasmSkillsErrorKind {
        match self {
            Self::InvalidName(_) | Self::Invalid(_) => WasmSkillsErrorKind::InvalidSkill,
            Self::Fleet(FleetError::Store(StoreError::PreconditionFailed)) => {
                WasmSkillsErrorKind::PreconditionFailed
            }
            Self::Fleet(FleetError::Store(StoreError::IdempotencyConflict)) => {
                WasmSkillsErrorKind::IdempotencyConflict
            }
            Self::Fleet(_) => WasmSkillsErrorKind::Other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::assert_matches;
    use fleet_store::Store;

    const INSTRUCTIONS: &[u8] = b"---\nname: pdf\ndescription: Extracts text.\n---\n";

    #[test]
    fn writes_are_validated_and_scoped() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let fleet = Fleet::new(Store::memory().unwrap(), None);
        let first = PluginSkills::new(fleet.clone(), "skills", 1.into());
        let second = PluginSkills::new(fleet, "skills", 2.into());

        runtime.block_on(async {
            let error = first
                .write_file(
                    "key",
                    "bad name",
                    "SKILL.md",
                    INSTRUCTIONS.into(),
                    WasmSkillPrecondition::Missing,
                )
                .await
                .unwrap_err();
            assert_matches!(error, PluginSkillsError::InvalidName(_));
            first
                .write_file(
                    "key",
                    "pdf",
                    "SKILL.md",
                    INSTRUCTIONS.into(),
                    WasmSkillPrecondition::Missing,
                )
                .await
                .unwrap();
            let version = first.skill("pdf").await.unwrap().unwrap().version;
            second
                .write_file(
                    "key",
                    "pdf",
                    "notes.md",
                    b"Notes.".into(),
                    WasmSkillPrecondition::Version(version),
                )
                .await
                .unwrap();
            let error = first
                .write_file(
                    "key",
                    "pdf",
                    "notes.md",
                    b"Notes.".into(),
                    WasmSkillPrecondition::Version(version),
                )
                .await
                .unwrap_err();
            assert_eq!(
                fleet_core::Error::<WasmSkillsErrorKind>::kind(&error),
                WasmSkillsErrorKind::IdempotencyConflict
            );
            let version = first.skill("pdf").await.unwrap().unwrap().version;
            let error = first
                .write_file(
                    "path",
                    "pdf",
                    "../notes.md",
                    b"Notes.".into(),
                    WasmSkillPrecondition::Version(version),
                )
                .await
                .unwrap_err();
            assert_eq!(
                fleet_core::Error::<WasmSkillsErrorKind>::kind(&error),
                WasmSkillsErrorKind::InvalidSkill
            );
            assert!(
                error
                    .to_string()
                    .starts_with("path \"../notes.md\" must be relative")
            );

            let skills = second.skills().await.unwrap();
            assert_eq!(skills[0].files.len(), 2);
        });
    }
}
