//! Stored skills, maintained with all feature sets.

use redb::TableDefinition;
use serde::{Deserialize, Serialize};

pub const SKILLS: TableDefinition<&str, &[u8]> = TableDefinition::new("skills");
pub const FILES: TableDefinition<(&str, &str), &[u8]> = TableDefinition::new("skill_files");

/// What a write requires of the skill it writes to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SkillPrecondition {
    /// The skill must not exist, so the write creates it.
    Missing,
    /// The skill's version must match.
    Version(u128),
    /// The skill may have any version, and writing `SKILL.md` creates a missing skill.
    Any,
}
