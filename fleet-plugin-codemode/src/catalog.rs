use crate::bindings::fleet::providers::{tool_access::AgentTool, types::ToolKey};
use serde_json::{Value, json};
use std::collections::BTreeSet;

/// A tool of the agent's role with the expression that calls it.
pub struct Entry {
    /// The tool.
    pub tool: AgentTool,
    /// The expression that calls the tool, such as `tools.kit.alias` or `tools["my-tool"]`.
    pub path: String,
}

impl Entry {
    pub fn new(tool: AgentTool) -> Self {
        let names = match &tool.key {
            ToolKey::Tool(alias) => vec![alias.as_str()],
            ToolKey::Toolkit((toolkit, alias)) => vec![toolkit.as_str(), alias.as_str()],
        };
        let mut path = String::from("tools");
        for name in names {
            if is_identifier(name) {
                path.push('.');
                path.push_str(name);
            } else {
                path.push('[');
                path.push_str(&Value::from(name).to_string());
                path.push(']');
            }
        }
        Self { tool, path }
    }

    /// Describes the tool as `search` returns it.
    pub fn describe(&self) -> Value {
        let schema = |schema: &str| serde_json::from_str(schema).unwrap_or(Value::Null);
        let definition = &self.tool.definition;
        json!({
            "path": self.path,
            "description": definition.description,
            "input_schema": schema(&definition.input_schema),
            "output_schema": definition.output_schema.as_deref().map(schema),
        })
    }
}

/// Returns up to `limit` entries matching the query's words, best first.
///
/// Entries are ranked by how many words their path or name contains, then by how many their
/// description contains, then by path. An empty query matches every entry.
pub fn search<'a>(entries: &'a [Entry], query: &str, limit: usize) -> Vec<&'a Entry> {
    let words = query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect::<BTreeSet<_>>();
    let mut matches = entries
        .iter()
        .map(|entry| {
            let name = format!("{} {}", entry.path, entry.tool.definition.name).to_lowercase();
            let description = entry
                .tool
                .definition
                .description
                .as_deref()
                .unwrap_or_default()
                .to_lowercase();
            let count = |text: &str| words.iter().filter(|word| text.contains(*word)).count();
            ((count(&name), count(&description)), entry)
        })
        .filter(|(score, _)| words.is_empty() || *score != (0, 0))
        .collect::<Vec<_>>();
    matches.sort_by(|(a, x), (b, y)| b.cmp(a).then_with(|| x.path.cmp(&y.path)));
    matches
        .into_iter()
        .take(limit)
        .map(|(_, entry)| entry)
        .collect()
}

fn is_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_' || c == '$')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bindings::fleet::providers::types::Tool;

    fn entry(key: ToolKey, name: &str, description: &str) -> Entry {
        Entry::new(AgentTool {
            key,
            definition: Tool {
                name: name.into(),
                description: Some(description.into()),
                is_async: false,
                input_schema: r#"{"type":"object"}"#.into(),
                output_schema: None,
                extensions: "{}".into(),
            },
            is_hidden: true,
        })
    }

    fn paths(entries: &[&Entry]) -> Vec<String> {
        entries.iter().map(|entry| entry.path.clone()).collect()
    }

    #[test]
    fn paths_use_dots_for_identifiers_and_brackets_otherwise() {
        let tool = |alias: &str| entry(ToolKey::Tool(alias.into()), "a:b", "").path;
        let kit = |toolkit: &str, alias: &str| {
            entry(ToolKey::Toolkit((toolkit.into(), alias.into())), "a:b", "").path
        };

        assert_eq!(tool("read_file"), "tools.read_file");
        assert_eq!(tool("$x1"), "tools.$x1");
        assert_eq!(tool("my-tool"), r#"tools["my-tool"]"#);
        assert_eq!(tool("1st"), r#"tools["1st"]"#);
        assert_eq!(tool(r#"say "hi""#), r#"tools["say \"hi\""]"#);
        assert_eq!(kit("linear", "create_issue"), "tools.linear.create_issue");
        assert_eq!(kit("git hub", "open"), r#"tools["git hub"].open"#);
    }

    #[test]
    fn searches_rank_names_before_descriptions_and_then_paths() {
        let entries = [
            entry(ToolKey::Tool("read".into()), "files:read", "Reads a file."),
            entry(
                ToolKey::Toolkit(("linear".into(), "create_issue".into())),
                "linear:create_issue",
                "Creates an issue.",
            ),
            entry(
                ToolKey::Tool("report".into()),
                "linear:report",
                "Lists each issue.",
            ),
            entry(ToolKey::Tool("echo".into()), "fixture:echo", "Echoes."),
        ];

        assert_eq!(
            paths(&search(&entries, "create issue", 10)),
            ["tools.linear.create_issue", "tools.report"]
        );
        assert_eq!(
            paths(&search(&entries, "LINEAR", 10)),
            ["tools.linear.create_issue", "tools.report"]
        );
        assert_eq!(paths(&search(&entries, "file", 10)), ["tools.read"]);
        assert_eq!(
            paths(&search(&entries, "", 3)),
            ["tools.echo", "tools.linear.create_issue", "tools.read"]
        );
        assert_eq!(search(&entries, "missing", 10).len(), 0);
    }

    #[test]
    fn descriptions_carry_the_schemas() {
        let entry = entry(ToolKey::Tool("echo".into()), "fixture:echo", "Echoes.");

        assert_eq!(
            entry.describe(),
            json!({
                "path": "tools.echo",
                "description": "Echoes.",
                "input_schema": { "type": "object" },
                "output_schema": null,
            })
        );
    }
}
