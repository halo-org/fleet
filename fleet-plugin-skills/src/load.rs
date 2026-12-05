use crate::{
    AgentId, BlobId, Config, ContentBlock, Error, SKILL_FILE, Tool, ToolContext, ToolOutput, blobs,
    skills, types, workspace_access,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest as _, Sha256};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SkillInput {
    name: String,
    path: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
#[expect(
    clippy::empty_structs_with_brackets,
    reason = "the input is an empty object"
)]
struct ListInput {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CopyInput {
    name: String,
}

#[derive(Serialize)]
struct ListedSkill {
    name: String,
    version: String,
    description: String,
}

pub fn metadata() -> [Tool; 3] {
    [
        crate::metadata(
            "skill",
            "Load skill",
            "Returns a skill's instructions and lists its other files. Pass path to read one of \
             its files: text is returned as text and images as images.",
            &json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "The skill name.",
                    },
                    "path": {
                        "type": "string",
                        "description": "A file of the skill, such as references/REFERENCE.md.",
                    },
                },
                "required": ["name"],
                "additionalProperties": false,
            }),
        ),
        crate::metadata(
            "list_skills",
            "List skills",
            "Lists the skills available to this tool with their versions and descriptions.",
            &json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false,
            }),
        ),
        crate::metadata(
            "copy_skill",
            "Copy skill",
            "Copies a skill's files into the workspace and returns the directory they are in, \
             so its scripts can run there. Copying again overwrites the files.",
            &json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "The skill name.",
                    },
                },
                "required": ["name"],
                "additionalProperties": false,
            }),
        ),
    ]
}

pub async fn skill(
    context: &ToolContext,
    config: &Config,
    input: &str,
) -> Result<ToolOutput, Error> {
    let input: SkillInput = serde_json::from_str(input)?;
    let skill = crate::available(config, &input.name).await?;
    let path = input.path.as_deref().unwrap_or(SKILL_FILE);
    let bytes = read(&skill.name, path).await?;
    if path == SKILL_FILE {
        let text = String::from_utf8_lossy(&bytes);
        let mut sections = vec![body(&text).to_owned()];
        let files: Vec<_> = skill
            .files
            .iter()
            .filter(|file| input.path.is_none() && file.path != SKILL_FILE)
            .map(|file| format!("- {}", file.path))
            .collect();
        if !files.is_empty() {
            sections.push(format!("Files:\n{}", files.join("\n")));
            sections.push("Call this tool again with a path to read one of these files.".into());
        }
        sections.retain(|section| !section.is_empty());
        return Ok(crate::success_output(sections.join("\n\n")));
    }
    if let Some(media_type) = image_type(&bytes) {
        let id = blob_id(context.agent_id, media_type, &bytes);
        let info = blobs::put(id, media_type.into(), bytes).await?;
        let description = info.image.map_or_else(
            || format!("{path}: {media_type} image."),
            |image| {
                format!(
                    "{path}: {media_type} image, {}x{} pixels.",
                    image.width, image.height
                )
            },
        );
        return Ok(ToolOutput {
            content: vec![ContentBlock::Text(description), ContentBlock::Image(id)],
            structured_content: None,
            is_error: false,
        });
    }
    String::from_utf8(bytes)
        .map(crate::success_output)
        .map_err(|_| {
            Error::Input(format!(
                "{path} is neither text nor an image. Use copy_skill to copy the skill into the \
                 workspace and use the file there."
            ))
        })
}

pub async fn list(config: &Config, input: &str) -> Result<ToolOutput, Error> {
    let ListInput {} = serde_json::from_str(input)?;
    let skills = skills::list()
        .await
        .map_err(|error| crate::service_error("failed to list skills", &error))?;
    let skills: Vec<_> = skills
        .into_iter()
        .filter(|skill| config.allows(&skill.name))
        .map(|skill| ListedSkill {
            name: skill.name,
            version: crate::version(skill.version).to_string(),
            description: skill.description,
        })
        .collect();
    Ok(crate::json_output(&skills))
}

pub async fn copy(config: &Config, input: &str) -> Result<ToolOutput, Error> {
    let input: CopyInput = serde_json::from_str(input)?;
    let skill = crate::available(config, &input.name).await?;
    let workspace = crate::workspace().await?;
    let directory = config.directory(&skill.name);
    for file in &skill.files {
        let content = skills::read(skill.name.clone(), file.path.clone())
            .await
            .map_err(|error| crate::service_error("failed to read skill file", &error))?
            .filter(|content| crate::version(content.version) == crate::version(skill.version));
        let Some(content) = content else {
            return Err(Error::Input(format!(
                "Skill {} changed while it was copied. Copy it again.",
                skill.name
            )));
        };
        workspace_access::write(
            workspace.clone(),
            types::WorkspaceWrite {
                path: crate::join(&directory, &file.path),
                content: content.content,
                expected: None,
                create_parents: true,
            },
        )
        .await?;
    }
    Ok(crate::success_output(format!(
        "Copied skill {} to {directory}.",
        skill.name
    )))
}

/// Reads a file of a skill, failing if the skill has no such file.
async fn read(name: &str, path: &str) -> Result<Vec<u8>, Error> {
    let file = skills::read(name.to_owned(), path.to_owned())
        .await
        .map_err(|error| crate::service_error("failed to read skill file", &error))?;
    file.map(|file| file.content)
        .ok_or_else(|| Error::Input(format!("Skill {name} has no file {path}.")))
}

/// Returns the instructions of a `SKILL.md` without its frontmatter and surrounding blank lines.
fn body(text: &str) -> &str {
    let mut body = after_frontmatter(text).unwrap_or(text);
    while let Some((line, next)) = body.split_once('\n')
        && line.trim().is_empty()
    {
        body = next;
    }
    body.trim_end()
}

/// Returns the text after the frontmatter, between a first line `---` and the next line `---`.
fn after_frontmatter(text: &str) -> Option<&str> {
    let mut remaining = text
        .strip_prefix("---\n")
        .or_else(|| text.strip_prefix("---\r\n"))?;
    loop {
        let (line, next) = match remaining.split_once('\n') {
            Some((line, next)) => (line, Some(next)),
            None => (remaining, None),
        };
        if line.strip_suffix('\r').unwrap_or(line) == "---" {
            return Some(next.unwrap_or_default());
        }
        remaining = next?;
    }
}

fn image_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        Some("image/webp")
    } else {
        None
    }
}

fn blob_id(agent_id: AgentId, media_type: &str, content: &[u8]) -> BlobId {
    let digest = Sha256::new()
        .chain_update(agent_id.high.to_be_bytes())
        .chain_update(agent_id.low.to_be_bytes())
        .chain_update(media_type)
        .chain_update([0])
        .chain_update(content)
        .finalize();
    let id = u128::from_be_bytes(*digest.first_chunk().expect("digest has 16 bytes"));
    BlobId {
        high: u64::try_from(id >> 64).expect("high bits fit in u64"),
        low: u64::try_from(id & u128::from(u64::MAX)).expect("low bits fit in u64"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instructions_leave_out_the_frontmatter() {
        let instructions = "---\r\nname: pdf\r\ndescription: Secret.\r\n---\r\n\r\n# PDF\r\n";

        assert_eq!(body(instructions), "# PDF");
        assert_eq!(body("---\nname: pdf\n---"), "");
        assert_eq!(body("---\n---\n\n    code\n\n"), "    code");
        assert_eq!(body("# PDF\n"), "# PDF");
    }
}
