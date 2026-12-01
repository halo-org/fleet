use core::fmt::{self, Write as _};
use fleet_core::ToolKey;
use std::collections::{BTreeMap, btree_map::Entry};

const SEPARATOR: &str = "__";
const HASH_CHARS: usize = 8;

/// The rules a model API places on the names of tools.
#[derive(Debug, Clone, Copy)]
pub struct ToolNameRules {
    /// Whether a name may contain a character.
    ///
    /// The rules must allow `_`, ASCII digits and lowercase ASCII letters.
    pub allowed: fn(char) -> bool,
    /// The maximum number of characters in a name.
    ///
    /// This must be at least 9.
    pub max_chars: usize,
}

/// The names of the tools presented to a model in one request.
///
/// A tool of the role is presented as its alias. A tool of a toolkit is presented as the toolkit's
/// alias, `__` and the tool's alias. Each character the rules do not allow becomes `_`. A name that
/// is then too long is shortened to fit, ending with `_` and a hash of the key. An empty name
/// becomes `_` and the hash. A name that follows the rules is presented unchanged.
///
/// Names returned by the model are mapped back through the tools offered in the request, never
/// parsed.
#[derive(Debug, Clone)]
pub struct ToolNames {
    rules: ToolNameRules,
    keys: BTreeMap<String, ToolKey>,
}

/// An error returned when two tools offered in one request are presented with the same name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolNameCollision {
    name: String,
    keys: [ToolKey; 2],
}

impl ToolNames {
    /// Presents the tools offered in a request.
    ///
    /// # Errors
    ///
    /// Returns an error when two different tools are presented with the same name.
    pub fn new<'a>(
        rules: ToolNameRules,
        keys: impl IntoIterator<Item = &'a ToolKey>,
    ) -> Result<Self, ToolNameCollision> {
        let mut names = Self {
            rules,
            keys: BTreeMap::new(),
        };

        for key in keys {
            match names.keys.entry(names.name(key)) {
                Entry::Vacant(entry) => {
                    entry.insert(key.clone());
                }
                Entry::Occupied(entry) if entry.get() != key => {
                    return Err(ToolNameCollision {
                        name: entry.key().clone(),
                        keys: [entry.get().clone(), key.clone()],
                    });
                }
                Entry::Occupied(_) => {}
            }
        }

        Ok(names)
    }

    /// Returns the name a tool is presented with, whether or not it is offered.
    #[must_use]
    pub fn name(&self, key: &ToolKey) -> String {
        let name = match key {
            ToolKey::Tool(alias) => alias.to_string(),
            ToolKey::Toolkit(toolkit, alias) => format!("{toolkit}{SEPARATOR}{alias}"),
        }
        .chars()
        .map(|char| {
            if (self.rules.allowed)(char) {
                char
            } else {
                '_'
            }
        })
        .collect::<String>();

        if !name.is_empty() && name.chars().count() <= self.rules.max_chars {
            return name;
        }

        let mut name = name
            .chars()
            .take(
                self.rules
                    .max_chars
                    .saturating_sub(HASH_CHARS.saturating_add(1)),
            )
            .collect::<String>();
        write!(name, "_{:0HASH_CHARS$x}", hash(key)).expect("writing to a string succeeds");
        name
    }

    /// Returns the key of the tool the model calls by a name.
    ///
    /// A name that no offered tool is presented with is taken as the alias of a tool of the role.
    #[must_use]
    pub fn key(&self, name: &str) -> ToolKey {
        self.keys
            .get(name)
            .cloned()
            .unwrap_or_else(|| ToolKey::Tool(name.into()))
    }
}

impl fmt::Display for ToolNameCollision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [first, second] = &self.keys;
        write!(
            f,
            r#"{} and {} are both presented as "{}""#,
            Described(first),
            Described(second),
            self.name,
        )
    }
}

impl core::error::Error for ToolNameCollision {}

struct Described<'a>(&'a ToolKey);

impl fmt::Display for Described<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            ToolKey::Tool(alias) => write!(f, r#"tool "{alias}""#),
            ToolKey::Toolkit(toolkit, alias) => {
                write!(f, r#"tool "{alias}" of toolkit "{toolkit}""#)
            }
        }
    }
}

/// Returns a 32-bit FNV-1a hash of a tool key.
fn hash(key: &ToolKey) -> u32 {
    let (toolkit, alias) = match key {
        ToolKey::Tool(alias) => (None, alias),
        ToolKey::Toolkit(toolkit, alias) => (Some(toolkit), alias),
    };
    let bytes = toolkit
        .into_iter()
        .flat_map(|toolkit| toolkit.as_ref().bytes().chain(core::iter::once(0xff)))
        .chain(alias.as_ref().bytes());

    bytes.fold(0x811c_9dc5, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const RULES: ToolNameRules = ToolNameRules {
        allowed: |char| char.is_ascii_alphanumeric() || matches!(char, '_' | '-'),
        max_chars: 24,
    };

    fn tool(alias: &str) -> ToolKey {
        ToolKey::Tool(alias.into())
    }

    fn toolkit(toolkit: &str, alias: &str) -> ToolKey {
        ToolKey::Toolkit(toolkit.into(), alias.into())
    }

    fn names(keys: &[ToolKey]) -> ToolNames {
        ToolNames::new(RULES, keys).unwrap()
    }

    #[test]
    fn names_follow_the_rules() {
        let names = names(&[]);
        let long = |alias| names.name(&toolkit("linear", alias));

        assert_eq!(names.name(&tool("read-file_2")), "read-file_2");
        assert_eq!(
            names.name(&toolkit("linear", "create_issue")),
            "linear__create_issue"
        );
        assert_eq!(
            names.name(&toolkit("files", "read.file v2")),
            "files__read_file_v2"
        );
        assert_eq!(long("create_issue_comment"), "linear__create__873b7ec3");
        assert_eq!(long("create_issue_label"), "linear__create__a035d744");
        assert_eq!(long("create_issue_label"), long("create_issue_label"));
        assert_eq!(names.name(&tool("abcdefghijklmnopqrstuvwx")).len(), 24);
        assert_eq!(names.name(&tool("")), "_811c9dc5");
    }

    #[test]
    fn names_map_back_to_offered_tools() {
        let offered = [tool("search"), toolkit("linear", "create_issue")];
        let names = names(&offered);

        assert_eq!(names.key("search"), offered[0]);
        assert_eq!(names.key("linear__create_issue"), offered[1]);
        assert_eq!(names.key("linear"), tool("linear"));
        assert_eq!(names.key("missing__tool"), tool("missing__tool"));
    }

    #[test]
    fn tools_no_longer_offered_keep_their_names() {
        let earlier = toolkit("github", "open pr");
        let names = names(&[tool("search")]);

        assert_eq!(names.name(&earlier), "github__open_pr");
        assert_eq!(names.key("github__open_pr"), tool("github__open_pr"));
    }

    #[test]
    fn colliding_names_are_errors() {
        let keys = [
            tool("search"),
            tool("linear__create_issue"),
            toolkit("linear", "create_issue"),
        ];

        let error = ToolNames::new(RULES, &keys).unwrap_err();

        assert_eq!(
            error.to_string(),
            r#"tool "linear__create_issue" and tool "create_issue" of toolkit "linear" are both presented as "linear__create_issue""#,
        );
        ToolNames::new(RULES, &[toolkit("a_", "b"), toolkit("a", "_b")]).unwrap_err();
        ToolNames::new(RULES, &[keys[0].clone(), keys[0].clone()]).unwrap();
    }
}
