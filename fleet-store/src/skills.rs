use crate::{
    Store, StoreError,
    records::{self, Records, Request},
    skill_records::{FILES, SKILLS, SkillPrecondition},
};
use redb::{ReadableDatabase as _, ReadableTable, Table, WriteTransaction};
use saphyr_parser::{Event, Parser};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::collections::BTreeMap;

/// The largest file a skill can have, in bytes.
pub const MAX_SKILL_FILE_BYTES: u64 = 10 * 1024 * 1024;

const SKILL_FILE: &str = "SKILL.md";
const MAX_SKILL_FILES: usize = 256;
const MAX_SKILL_BYTES: u64 = 40 * 1024 * 1024;
const VERSION_SEQUENCE: u8 = 27;
const MAX_PATH_BYTES: usize = 1024;
const MAX_SEGMENT_BYTES: usize = 255;
const MAX_DESCRIPTION_LENGTH: usize = 1024;

/// A stored skill.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    /// The name that uniquely identifies the skill.
    pub name: String,
    /// The version, which changes whenever a file of the skill changes.
    pub version: u128,
    /// The description in the frontmatter of `SKILL.md`.
    pub description: String,
    /// The size in bytes of each file by path, including `SKILL.md`.
    pub files: BTreeMap<String, u64>,
}

#[derive(Default, Serialize, Deserialize)]
struct SkillRecord {
    version: u128,
    description: String,
    files: BTreeMap<String, u64>,
}

#[derive(Default)]
struct Frontmatter {
    name: Option<String>,
    description: Option<String>,
}

type RecordsTable<'a> = Records<Table<'a, &'static [u8], &'static [u8]>>;

impl Store {
    /// Lists the stored skills by name.
    ///
    /// # Errors
    ///
    /// Returns an error if the skills cannot be read.
    pub async fn skills(&self) -> Result<Vec<Skill>, StoreError> {
        self.worker()
            .call(|worker| {
                let transaction = worker.database.begin_read()?;
                let skills = transaction.open_table(SKILLS)?;
                skills
                    .iter()?
                    .map(|entry| {
                        let (name, value) = entry?;
                        let record = serde_json::from_slice::<SkillRecord>(value.value())?;
                        Ok(record.into_skill(name.value()))
                    })
                    .collect()
            })
            .await
    }

    /// Returns a stored skill.
    ///
    /// # Errors
    ///
    /// Returns an error if the skill cannot be read.
    pub async fn skill(&self, name: &str) -> Result<Option<Skill>, StoreError> {
        let name = name.to_owned();
        self.worker()
            .call(move |worker| {
                let transaction = worker.database.begin_read()?;
                let skills = transaction.open_table(SKILLS)?;
                Ok(get(&skills, &name)?.map(|record| record.into_skill(&name)))
            })
            .await
    }

    /// Returns a file of a skill and the skill's version.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be read.
    pub async fn skill_file(
        &self,
        name: &str,
        path: &str,
    ) -> Result<Option<(Vec<u8>, u128)>, StoreError> {
        let (name, path) = (name.to_owned(), path.to_owned());
        self.worker()
            .call(move |worker| {
                let transaction = worker.database.begin_read()?;
                let Some(record) = get(&transaction.open_table(SKILLS)?, &name)? else {
                    return Ok(None);
                };
                let files = transaction.open_table(FILES)?;
                let content = files.get((name.as_str(), path.as_str()))?;
                Ok(content.map(|content| (content.value().to_vec(), record.version)))
            })
            .await
    }

    /// Creates or replaces a file of a skill if the skill meets the precondition.
    ///
    /// A skill is created by writing its `SKILL.md`. Storing identical content keeps the version.
    /// The caller checks the names of new skills.
    ///
    /// # Errors
    ///
    /// Fails with [`PreconditionFailed`](StoreError::PreconditionFailed) when the skill does not
    /// meet the precondition, as for a file other than `SKILL.md` of a missing skill with
    /// [`Any`](SkillPrecondition::Any). Fails with [`InvalidSkill`](StoreError::InvalidSkill)
    /// when the path, the frontmatter of `SKILL.md` or the skill's size breaks a rule, or when
    /// [`Missing`](SkillPrecondition::Missing) creates a skill with another file.
    pub async fn put_skill_file(
        &self,
        idempotency_key: &str,
        name: &str,
        path: &str,
        content: Vec<u8>,
        precondition: SkillPrecondition,
    ) -> Result<(), StoreError> {
        let request = Request::PutSkillFile {
            name: name.to_owned(),
            path: path.to_owned(),
            precondition,
            digest: Sha256::digest(&content).into(),
        };
        let (name, path) = (name.to_owned(), path.to_owned());
        self.skill_request(idempotency_key, request, move |transaction, records| {
            put(transaction, records, &name, &path, &content, precondition)
        })
        .await
    }

    /// Deletes a file of a skill if the skill's version matches, or any version for `None`.
    ///
    /// `SKILL.md` is deleted only with its skill.
    ///
    /// # Errors
    ///
    /// Fails with [`PreconditionFailed`](StoreError::PreconditionFailed) when the skill or file
    /// is missing or the skill's version does not match `expected`.
    pub async fn delete_skill_file(
        &self,
        idempotency_key: &str,
        name: &str,
        path: &str,
        expected: Option<u128>,
    ) -> Result<(), StoreError> {
        let request = Request::DeleteSkillFile {
            name: name.to_owned(),
            path: path.to_owned(),
            expected,
        };
        let (name, path) = (name.to_owned(), path.to_owned());
        self.skill_request(idempotency_key, request, move |transaction, records| {
            delete_file(transaction, records, &name, &path, expected)
        })
        .await
    }

    /// Deletes a skill and its files if its version matches.
    ///
    /// # Errors
    ///
    /// Fails with [`PreconditionFailed`](StoreError::PreconditionFailed) when the skill is missing
    /// or its version does not match `expected`.
    pub async fn delete_skill(
        &self,
        idempotency_key: &str,
        name: &str,
        expected: u128,
    ) -> Result<(), StoreError> {
        let request = Request::DeleteSkill {
            name: name.to_owned(),
            expected,
        };
        let name = name.to_owned();
        self.skill_request(idempotency_key, request, move |transaction, _| {
            delete(transaction, &name, expected)
        })
        .await
    }

    async fn skill_request(
        &self,
        idempotency_key: &str,
        request: Request,
        apply: impl FnOnce(&WriteTransaction, &mut RecordsTable<'_>) -> Result<(), StoreError>
        + Send
        + 'static,
    ) -> Result<(), StoreError> {
        let idempotency_key = idempotency_key.to_owned();
        self.worker()
            .call(move |worker| {
                let transaction = worker.database.begin_write()?;
                {
                    let mut records = Records(transaction.open_table(records::RECORDS)?);
                    if records.applied(&idempotency_key, &request)? {
                        return Ok(());
                    }
                    apply(&transaction, &mut records)?;
                    records.put_request(&idempotency_key, &request)?;
                }
                transaction.commit()?;
                Ok(())
            })
            .await
    }
}

impl SkillRecord {
    fn into_skill(self, name: &str) -> Skill {
        Skill {
            name: name.to_owned(),
            version: self.version,
            description: self.description,
            files: self.files,
        }
    }
}

fn get(
    skills: &impl ReadableTable<&'static str, &'static [u8]>,
    name: &str,
) -> Result<Option<SkillRecord>, StoreError> {
    skills
        .get(name)?
        .map(|value| serde_json::from_slice(value.value()).map_err(Into::into))
        .transpose()
}

fn put(
    transaction: &WriteTransaction,
    records: &mut RecordsTable<'_>,
    name: &str,
    path: &str,
    content: &[u8],
    precondition: SkillPrecondition,
) -> Result<(), StoreError> {
    let mut skills = transaction.open_table(SKILLS)?;
    let mut files = transaction.open_table(FILES)?;
    let current = get(&skills, name)?;
    let met = match precondition {
        SkillPrecondition::Missing => current.is_none(),
        SkillPrecondition::Version(expected) => current
            .as_ref()
            .is_some_and(|record| record.version == expected),
        SkillPrecondition::Any => current.is_some() || path == SKILL_FILE,
    };
    if !met {
        return Err(StoreError::PreconditionFailed);
    }
    check_path(path)?;
    let size = u64::try_from(content.len()).unwrap_or(u64::MAX);
    if size > MAX_SKILL_FILE_BYTES {
        return Err(invalid("a skill file has at most 10 MiB"));
    }
    let description = (path == SKILL_FILE)
        .then(|| description(name, content))
        .transpose()?;
    let mut record = match current {
        Some(record) => record,
        None if description.is_some() => SkillRecord::default(),
        None => return Err(invalid("a skill is created by writing SKILL.md")),
    };
    if files
        .get((name, path))?
        .is_some_and(|stored| stored.value() == content)
    {
        return Ok(());
    }
    check_tree(&record.files, path)?;
    if let Some(description) = description {
        record.description = description;
    }
    record.files.insert(path.to_owned(), size);
    if record.files.len() > MAX_SKILL_FILES {
        return Err(invalid("a skill has at most 256 files"));
    }
    let total = record
        .files
        .values()
        .try_fold(0_u64, |total, size| total.checked_add(*size));
    if total.is_none_or(|total| total > MAX_SKILL_BYTES) {
        return Err(invalid("the files of a skill have at most 40 MiB together"));
    }
    record.version = next_version(records)?;
    skills.insert(name, serde_json::to_vec(&record)?.as_slice())?;
    files.insert((name, path), content)?;
    Ok(())
}

fn delete_file(
    transaction: &WriteTransaction,
    records: &mut RecordsTable<'_>,
    name: &str,
    path: &str,
    expected: Option<u128>,
) -> Result<(), StoreError> {
    let mut skills = transaction.open_table(SKILLS)?;
    let mut record = get(&skills, name)?
        .filter(|record| {
            expected.is_none_or(|expected| record.version == expected)
                && record.files.contains_key(path)
        })
        .ok_or(StoreError::PreconditionFailed)?;
    if path == SKILL_FILE {
        return Err(invalid("SKILL.md is deleted only with its skill"));
    }
    record.files.remove(path);
    record.version = next_version(records)?;
    skills.insert(name, serde_json::to_vec(&record)?.as_slice())?;
    transaction.open_table(FILES)?.remove((name, path))?;
    Ok(())
}

fn delete(transaction: &WriteTransaction, name: &str, expected: u128) -> Result<(), StoreError> {
    let mut skills = transaction.open_table(SKILLS)?;
    let record = get(&skills, name)?
        .filter(|record| record.version == expected)
        .ok_or(StoreError::PreconditionFailed)?;
    let mut files = transaction.open_table(FILES)?;
    for path in record.files.keys() {
        files.remove((name, path.as_str()))?;
    }
    skills.remove(name)?;
    Ok(())
}

fn next_version(records: &mut RecordsTable<'_>) -> Result<u128, StoreError> {
    let version = records
        .get::<u128>(&[VERSION_SEQUENCE])?
        .unwrap_or(0)
        .checked_add(1)
        .expect("skill versions do not overflow");
    records.put(&[VERSION_SEQUENCE], &version)?;
    Ok(version)
}

/// Checks that a path is relative and has at most 1024 bytes, with `/` between segments of
/// 1 to 255 bytes other than `.` and `..`, without `\` or control characters.
fn check_path(path: &str) -> Result<(), StoreError> {
    let valid = path.len() <= MAX_PATH_BYTES
        && path.split('/').all(|segment| {
            (1..=MAX_SEGMENT_BYTES).contains(&segment.len()) && segment != "." && segment != ".."
        })
        && !path.chars().any(|char| char == '\\' || char.is_control());
    if valid {
        Ok(())
    } else {
        Err(invalid(format!(
            "path {path:?} must be relative and have at most {MAX_PATH_BYTES} bytes, with / \
             between segments of 1 to {MAX_SEGMENT_BYTES} bytes other than . and .., without \\ \
             or control characters"
        )))
    }
}

/// Checks that a new path does not name a file's directory or have a file as its directory.
fn check_tree(files: &BTreeMap<String, u64>, path: &str) -> Result<(), StoreError> {
    let directory = format!("{path}/");
    let parent = path.match_indices('/').any(|(index, _)| {
        path.get(..index)
            .is_some_and(|parent| files.contains_key(parent))
    });
    let child = files
        .range(directory.clone()..)
        .next()
        .is_some_and(|(other, _)| other.starts_with(&directory));
    if parent || child {
        Err(invalid(format!(
            "path {path:?} cannot name both a file and a directory"
        )))
    } else {
        Ok(())
    }
}

/// Returns the description of a skill from the frontmatter of its `SKILL.md`.
fn description(name: &str, content: &[u8]) -> Result<String, StoreError> {
    let text = core::str::from_utf8(content).map_err(|_| invalid("SKILL.md must be UTF-8"))?;
    let yaml = frontmatter(text)
        .ok_or_else(|| invalid("SKILL.md must start with YAML frontmatter between --- lines"))?;
    let frontmatter = Frontmatter::parse(yaml).map_err(invalid)?;
    if frontmatter.name.as_deref() != Some(name) {
        return Err(invalid(format!(
            "the name in the SKILL.md frontmatter must be {name}"
        )));
    }
    frontmatter
        .description
        .as_deref()
        .map(str::trim)
        .filter(|description| (1..=MAX_DESCRIPTION_LENGTH).contains(&description.chars().count()))
        .map(str::to_owned)
        .ok_or_else(|| {
            invalid(format!(
                "the description in the SKILL.md frontmatter must have 1 to \
                 {MAX_DESCRIPTION_LENGTH} characters"
            ))
        })
}

/// Returns the frontmatter of a `SKILL.md`, between a first line `---` and the next line `---`.
fn frontmatter(text: &str) -> Option<&str> {
    let rest = text.strip_prefix("---")?;
    let rest = rest
        .strip_prefix('\n')
        .or_else(|| rest.strip_prefix("\r\n"))?;
    let mut remaining = rest;
    loop {
        let (line, next) = match remaining.split_once('\n') {
            Some((line, next)) => (line, Some(next)),
            None => (remaining, None),
        };
        if line.strip_suffix('\r').unwrap_or(line) == "---" {
            return rest.strip_suffix(remaining);
        }
        remaining = next?;
    }
}

impl Frontmatter {
    /// Reads the text of the scalars that are the `name` and `description` of a YAML mapping.
    fn parse(yaml: &str) -> Result<Self, String> {
        let mut frontmatter = Self::default();
        let mut depth = 0_usize;
        let mut key = None;
        let mut is_key = true;
        let mut has_root = false;
        for event in Parser::new_from_str(yaml) {
            let (event, _) = event
                .map_err(|error| format!("the SKILL.md frontmatter is not valid YAML: {error}"))?;
            let is_node = matches!(
                event,
                Event::MappingStart(..)
                    | Event::SequenceStart(..)
                    | Event::Scalar(..)
                    | Event::Alias(_)
            );
            if depth == 0 && is_node {
                if has_root || !matches!(event, Event::MappingStart(..)) {
                    return Err("the SKILL.md frontmatter must be a YAML mapping".into());
                }
                has_root = true;
            } else if depth == 1 && is_node {
                let text = match &event {
                    Event::Scalar(value, ..) => Some(value.to_string()),
                    _ => None,
                };
                if !is_key {
                    frontmatter.set(key.as_deref(), text)?;
                } else if matches!(event, Event::Alias(_)) {
                    return Err("the SKILL.md frontmatter cannot use an alias as a key".into());
                } else {
                    key = text;
                }
            }
            match event {
                Event::MappingStart(..) | Event::SequenceStart(..) => {
                    depth = depth.saturating_add(1);
                }
                Event::MappingEnd | Event::SequenceEnd => {
                    depth = depth.saturating_sub(1);
                    if depth == 1 {
                        is_key = !is_key;
                    }
                }
                Event::Scalar(..) | Event::Alias(_) if depth == 1 => is_key = !is_key,
                _ => {}
            }
        }
        Ok(frontmatter)
    }

    /// Sets a field from the text of a top-level scalar, or `None` for another value.
    fn set(&mut self, key: Option<&str>, value: Option<String>) -> Result<(), String> {
        let field = match key {
            Some("name") => &mut self.name,
            Some("description") => &mut self.description,
            _ => return Ok(()),
        };
        let key = key.unwrap_or_default();
        if field.is_some() {
            return Err(format!("the SKILL.md frontmatter has more than one {key}"));
        }
        *field =
            Some(value.ok_or_else(|| {
                format!("the {key} in the SKILL.md frontmatter must be a string")
            })?);
        Ok(())
    }
}

fn invalid(message: impl Into<String>) -> StoreError {
    StoreError::InvalidSkill(message.into())
}
