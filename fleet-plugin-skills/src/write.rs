use crate::{
    Config, Error, FILE_LIMIT, SKILL_FILE, SkillPrecondition, SkillsErrorKind, Tool, ToolContext,
    ToolOutput, skills, workspace_access,
};
use serde::Deserialize;
use serde_json::json;
use std::collections::BTreeSet;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SaveInput {
    name: String,
    directory: String,
    paths: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteInput {
    name: String,
    path: String,
    content: String,
    version: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditInput {
    name: String,
    path: String,
    edits: Vec<TextEdit>,
    version: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TextEdit {
    old: String,
    new: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeleteFileInput {
    name: String,
    path: String,
    version: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeleteInput {
    name: String,
    version: String,
}

#[expect(
    clippy::too_many_lines,
    reason = "describes the schemas of the write tools together"
)]
pub fn metadata() -> [Tool; 5] {
    let name = json!({
        "type": "string",
        "description": "The skill name.",
    });
    let path = json!({
        "type": "string",
        "description": "The file's path in the skill, such as SKILL.md or scripts/extract.py.",
    });
    let version = json!({
        "type": "string",
        "description": "The skill's version from list_skills, to fail if the skill changed \
                        since.",
    });
    [
        crate::metadata(
            "save_skill",
            "Save skill",
            "Saves files from a workspace directory to a skill. List each file by its path in \
             the directory. Listing SKILL.md creates the skill if it does not exist. Files that \
             are not listed are kept.",
            &json!({
                "type": "object",
                "properties": {
                    "name": name,
                    "directory": {
                        "type": "string",
                        "description": "The workspace directory with the skill's files.",
                    },
                    "paths": {
                        "type": "array",
                        "description": "The paths of the files to save, relative to the directory.",
                        "items": { "type": "string" },
                    },
                },
                "required": ["name", "directory", "paths"],
                "additionalProperties": false,
            }),
        ),
        crate::metadata(
            "write_skill_file",
            "Write skill file",
            "Creates or replaces a text file of a skill. Writing SKILL.md creates the skill if \
             it does not exist. SKILL.md starts with YAML frontmatter between --- lines with \
             the skill's name and a description of what it does and when to use it, followed \
             by its instructions.",
            &json!({
                "type": "object",
                "properties": {
                    "name": name,
                    "path": path,
                    "content": {
                        "type": "string",
                        "description": "The file's text.",
                    },
                    "version": version,
                },
                "required": ["name", "path", "content"],
                "additionalProperties": false,
            }),
        ),
        crate::metadata(
            "edit_skill_file",
            "Edit skill file",
            "Edits a text file of a skill with exact replacements. Each old text must match \
             exactly once.",
            &json!({
                "type": "object",
                "properties": {
                    "name": name,
                    "path": path,
                    "edits": {
                        "type": "array",
                        "minItems": 1,
                        "items": {
                            "type": "object",
                            "properties": {
                                "old": { "type": "string", "minLength": 1 },
                                "new": { "type": "string" },
                            },
                            "required": ["old", "new"],
                            "additionalProperties": false,
                        },
                    },
                    "version": version,
                },
                "required": ["name", "path", "edits"],
                "additionalProperties": false,
            }),
        ),
        crate::metadata(
            "delete_skill_file",
            "Delete skill file",
            "Deletes a file of a skill other than SKILL.md.",
            &json!({
                "type": "object",
                "properties": {
                    "name": name,
                    "path": path,
                    "version": version,
                },
                "required": ["name", "path"],
                "additionalProperties": false,
            }),
        ),
        crate::metadata(
            "delete_skill",
            "Delete skill",
            "Deletes a skill and all its files. Pass the version from list_skills, so a skill \
             changed since it was listed is not deleted.",
            &json!({
                "type": "object",
                "properties": {
                    "name": name,
                    "version": {
                        "type": "string",
                        "description": "The skill's version from list_skills.",
                    },
                },
                "required": ["name", "version"],
                "additionalProperties": false,
            }),
        ),
    ]
}

pub async fn save(
    context: &ToolContext,
    config: &Config,
    is_retry: bool,
    input: &str,
) -> Result<ToolOutput, Error> {
    let input: SaveInput = serde_json::from_str(input)?;
    let (name, mut paths) = (input.name, input.paths);
    if paths.is_empty() {
        return Err(Error::Input("List at least one file to save.".into()));
    }
    if paths.iter().collect::<BTreeSet<_>>().len() != paths.len() {
        return Err(Error::Input("List each file once.".into()));
    }
    if !config.allows(&name) {
        return Err(crate::unavailable(&name));
    }
    if !is_retry && paths.iter().all(|path| path != SKILL_FILE) {
        crate::available(config, &name).await?;
    }
    paths.sort_by_key(|path| path != SKILL_FILE);
    let workspace = crate::workspace().await?;
    let mut saved = Vec::new();
    for path in paths {
        let file = crate::join(&input.directory, &path);
        let bytes = workspace_access::read(workspace.clone(), file, FILE_LIMIT)
            .await
            .map_err(|error| partial(error.into(), &saved))?;
        let key = key(&context.call_id, &path);
        let written = skills::write(
            key,
            name.clone(),
            path.clone(),
            bytes,
            SkillPrecondition::Any,
        );
        if let Err(error) = written.await {
            let error = match error.kind {
                SkillsErrorKind::PreconditionFailed => crate::unavailable(&name),
                SkillsErrorKind::IdempotencyConflict => Error::Input(format!(
                    "An earlier attempt of this call saved other content to {path}. Save it again \
                     in a new call."
                )),
                SkillsErrorKind::InvalidSkill => {
                    Error::Input(format!("Could not save {path}: {}.", error.message))
                }
                SkillsErrorKind::Other => {
                    crate::service_error("failed to write skill file", &error)
                }
            };
            return Err(partial(error, &saved));
        }
        saved.push(path);
    }
    Ok(crate::success_output(format!(
        "Saved {} to skill {name}.",
        saved.join(", ")
    )))
}

pub async fn write(
    context: &ToolContext,
    config: &Config,
    input: &str,
) -> Result<ToolOutput, Error> {
    let input: WriteInput = serde_json::from_str(input)?;
    let (name, path) = (input.name, input.path);
    let precondition = match input.version.as_deref() {
        Some(version) => SkillPrecondition::Version(crate::parse_version(version)?),
        None => SkillPrecondition::Any,
    };
    if !config.allows(&name) {
        return Err(crate::unavailable(&name));
    }
    let key = key(&context.call_id, &path);
    let bytes = input.content.into_bytes();
    match skills::write(key, name.clone(), path.clone(), bytes, precondition).await {
        Ok(()) => Ok(crate::success_output(format!(
            "Wrote {path} of skill {name}."
        ))),
        Err(error) => Err(match error.kind {
            SkillsErrorKind::PreconditionFailed if input.version.is_some() => {
                let changed = format!(
                    "Skill {name} changed since that version. Read it again and reapply the \
                     changes."
                );
                or_unavailable(config, &name, changed).await
            }
            SkillsErrorKind::PreconditionFailed => crate::unavailable(&name),
            SkillsErrorKind::InvalidSkill => invalid(&error.message),
            SkillsErrorKind::IdempotencyConflict | SkillsErrorKind::Other => {
                crate::service_error("failed to write skill file", &error)
            }
        }),
    }
}

pub async fn edit(
    context: &ToolContext,
    config: &Config,
    is_retry: bool,
    input: &str,
) -> Result<ToolOutput, Error> {
    let input: EditInput = serde_json::from_str(input)?;
    let (name, path) = (input.name, input.path);
    let expected = input
        .version
        .as_deref()
        .map(crate::parse_version)
        .transpose()?;
    if !config.allows(&name) {
        return Err(crate::unavailable(&name));
    }
    let retry_note = if is_retry {
        " An earlier attempt of this call may already have edited it. Read it to check."
    } else {
        ""
    };
    let file = skills::read(name.clone(), path.clone())
        .await
        .map_err(|error| crate::service_error("failed to read skill file", &error))?;
    let Some(file) = file else {
        let missing = format!("Skill {name} has no file {path}.");
        return Err(or_unavailable(config, &name, missing).await);
    };
    if expected.is_some_and(|expected| crate::version(expected) != crate::version(file.version)) {
        return Err(Error::Input(format!(
            "Skill {name} changed since that version. Read it again and reapply the changes.\
             {retry_note}"
        )));
    }
    let text = String::from_utf8(file.content)
        .map_err(|_| Error::Input(format!("{path} is not text.")))?;
    let updated = apply_edits(&text, &input.edits)
        .map_err(|message| Error::Input(format!("{message}{retry_note}")))?;
    let key = key(&context.call_id, &path);
    let precondition = SkillPrecondition::Version(file.version);
    match skills::write(
        key,
        name.clone(),
        path.clone(),
        updated.into_bytes(),
        precondition,
    )
    .await
    {
        Ok(()) => Ok(crate::success_output(format!(
            "Edited {path} of skill {name}."
        ))),
        Err(error) => match error.kind {
            SkillsErrorKind::PreconditionFailed => {
                let changed = format!(
                    "Skill {name} changed during the edit. Read it again and reapply the changes."
                );
                Err(or_unavailable(config, &name, changed).await)
            }
            SkillsErrorKind::IdempotencyConflict => Ok(crate::success_output(format!(
                "An earlier attempt of this call already edited {path} of skill {name}. Read it \
                 to check it."
            ))),
            SkillsErrorKind::InvalidSkill => Err(invalid(&error.message)),
            SkillsErrorKind::Other => {
                Err(crate::service_error("failed to write skill file", &error))
            }
        },
    }
}

pub async fn delete_file(
    context: &ToolContext,
    config: &Config,
    input: &str,
) -> Result<ToolOutput, Error> {
    let input: DeleteFileInput = serde_json::from_str(input)?;
    let (name, path) = (input.name, input.path);
    let expected = input
        .version
        .as_deref()
        .map(crate::parse_version)
        .transpose()?;
    if !config.allows(&name) {
        return Err(crate::unavailable(&name));
    }
    let key = key(&context.call_id, &path);
    match skills::delete_file(key, name.clone(), path.clone(), expected).await {
        Ok(()) => Ok(crate::success_output(format!(
            "Deleted {path} from skill {name}."
        ))),
        Err(error) => Err(match error.kind {
            SkillsErrorKind::PreconditionFailed => match crate::available(config, &name).await {
                Ok(skill)
                    if expected.is_some() && skill.files.iter().any(|file| file.path == path) =>
                {
                    Error::Input(format!(
                        "Skill {name} changed since that version. Read it again."
                    ))
                }
                Ok(_) => Error::Input(format!("Skill {name} has no file {path}.")),
                Err(error) => error,
            },
            SkillsErrorKind::InvalidSkill => {
                Error::Input(format!("Could not delete {path}: {}.", error.message))
            }
            SkillsErrorKind::IdempotencyConflict | SkillsErrorKind::Other => {
                crate::service_error("failed to delete skill file", &error)
            }
        }),
    }
}

pub async fn delete(
    context: &ToolContext,
    config: &Config,
    input: &str,
) -> Result<ToolOutput, Error> {
    let input: DeleteInput = serde_json::from_str(input)?;
    let name = input.name;
    let expected = crate::parse_version(&input.version)?;
    if !config.allows(&name) {
        return Err(crate::unavailable(&name));
    }
    let key = json!([context.call_id]).to_string();
    match skills::delete(key, name.clone(), expected).await {
        Ok(()) => Ok(crate::success_output(format!("Skill {name} was deleted."))),
        Err(error) => Err(match error.kind {
            SkillsErrorKind::PreconditionFailed => {
                let changed = format!(
                    "Skill {name} changed since it was listed. List it again before deleting it."
                );
                or_unavailable(config, &name, changed).await
            }
            SkillsErrorKind::IdempotencyConflict
            | SkillsErrorKind::InvalidSkill
            | SkillsErrorKind::Other => crate::service_error("failed to delete skill", &error),
        }),
    }
}

/// Returns the idempotency key of a tool call's change to a file.
fn key(call_id: &str, path: &str) -> String {
    json!([call_id, path]).to_string()
}

/// Returns an error with `message` if the skill is available, or the error of a missing skill.
async fn or_unavailable(config: &Config, name: &str, message: String) -> Error {
    match crate::available(config, name).await {
        Ok(_) => Error::Input(message),
        Err(error) => error,
    }
}

/// Adds the files saved before an error to its message.
fn partial(error: Error, saved: &[String]) -> Error {
    match error {
        Error::Input(message) if !saved.is_empty() => {
            Error::Input(format!("{message} Already saved: {}.", saved.join(", ")))
        }
        error => error,
    }
}

fn invalid(message: &str) -> Error {
    Error::Input(format!("Invalid skill file: {message}."))
}

fn apply_edits(original: &str, edits: &[TextEdit]) -> Result<String, String> {
    if edits.is_empty() {
        return Err("At least one edit is required.".into());
    }
    let mut updated = original.to_owned();
    for (index, edit) in edits.iter().enumerate() {
        let number = index.checked_add(1).expect("edit number fits in usize");
        let Some(start) = updated.find(&edit.old).filter(|_| !edit.old.is_empty()) else {
            return Err(format!(
                "Edit {number} did not match. The file was not changed."
            ));
        };
        if updated.rfind(&edit.old) != Some(start) {
            return Err(format!(
                "Edit {number} matched more than once. The file was not changed."
            ));
        }
        let end = start
            .checked_add(edit.old.len())
            .expect("match is within the file");
        updated.replace_range(start..end, &edit.new);
    }
    Ok(updated)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edit(old: &str, new: &str) -> TextEdit {
        TextEdit {
            old: old.into(),
            new: new.into(),
        }
    }

    #[test]
    fn keys_tell_calls_and_paths_apart() {
        assert_ne!(key("call:notes", "a.md"), key("call", "notes:a.md"));
        assert_eq!(key("call", "a.md"), r#"["call","a.md"]"#);
    }

    #[test]
    fn edits_replace_exact_matches_in_order() {
        let edits = [edit("one", "two"), edit("two three", "done")];

        assert_eq!(apply_edits("one three", &edits).unwrap(), "done");
    }

    #[test]
    fn edits_match_exactly_once() {
        for (original, message) in [
            ("missing", "Edit 1 did not match. The file was not changed."),
            (
                "aa aa",
                "Edit 1 matched more than once. The file was not changed.",
            ),
            (
                "aaa",
                "Edit 1 matched more than once. The file was not changed.",
            ),
        ] {
            assert_eq!(
                apply_edits(original, &[edit("aa", "b")]).unwrap_err(),
                message
            );
        }
        assert_eq!(
            apply_edits("text", &[]).unwrap_err(),
            "At least one edit is required."
        );
    }
}
