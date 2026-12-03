//! Strings written through the API.
//!
//! Each type is created only by checking its rule and converts into the types of core and kit.
//! Stored values are not checked when read, so records written before a rule existed still load.

use core::{error::Error, fmt, str::FromStr};
use fleet_core::{
    ModelName, RoleName, RoleParameterName, ToolAlias, ToolName, ToolkitAlias, ToolkitName,
};
use fleet_kit::WorkspaceName;
use serde::{Deserialize, Deserializer};

const NAME_LENGTH: usize = 64;
const ITEM_LENGTH: usize = 256;
const TITLE_LENGTH: usize = 100;
const DESCRIPTION_LENGTH: usize = 2000;

/// A name of 1 to 64 ASCII letters, digits, `-` or `_`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Name(String);

/// A name without `__`.
///
/// Model providers join a toolkit's alias and a tool's alias with `__`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Alias(String);

/// A namespace and an item separated by the first `:`.
///
/// The namespace is a name. The item has 1 to 256 characters without whitespace or control
/// characters.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct QualifiedName(String);

/// One line of 1 to 100 characters without control characters or surrounding whitespace.
///
/// Line and paragraph separators are not allowed.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Title(String);

/// At most 2000 characters without control characters other than newlines.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Description(String);

/// A string that breaks the rule of its type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConventionError(String);

impl TryFrom<String> for Name {
    type Error = ConventionError;

    fn try_from(value: String) -> Result<Self, ConventionError> {
        if is_name(&value) {
            Ok(Self(value))
        } else {
            Err(ConventionError(format!(
                "name {value:?} must have 1 to {NAME_LENGTH} ASCII letters, digits, - or _"
            )))
        }
    }
}

impl TryFrom<String> for Alias {
    type Error = ConventionError;

    fn try_from(value: String) -> Result<Self, ConventionError> {
        if is_name(&value) && !value.contains("__") {
            Ok(Self(value))
        } else {
            Err(ConventionError(format!(
                "alias {value:?} must have 1 to {NAME_LENGTH} ASCII letters, digits, - or _ \
                 and no __"
            )))
        }
    }
}

impl TryFrom<String> for QualifiedName {
    type Error = ConventionError;

    fn try_from(value: String) -> Result<Self, ConventionError> {
        let valid = value.split_once(':').is_some_and(|(namespace, item)| {
            is_name(namespace)
                && (1..=ITEM_LENGTH).contains(&item.chars().count())
                && !item
                    .chars()
                    .any(|char| char.is_whitespace() || char.is_control())
        });
        if valid {
            Ok(Self(value))
        } else {
            Err(ConventionError(format!(
                "qualified name {value:?} must be a namespace of 1 to {NAME_LENGTH} ASCII \
                 letters, digits, - or _, then : and 1 to {ITEM_LENGTH} characters without \
                 whitespace or control characters"
            )))
        }
    }
}

impl TryFrom<String> for Title {
    type Error = ConventionError;

    fn try_from(value: String) -> Result<Self, ConventionError> {
        if (1..=TITLE_LENGTH).contains(&value.chars().count())
            && !value
                .chars()
                .any(|char| char.is_control() || matches!(char, '\u{2028}' | '\u{2029}'))
            && value.trim() == value
        {
            Ok(Self(value))
        } else {
            Err(ConventionError(format!(
                "title must be one line of 1 to {TITLE_LENGTH} characters without control \
                 characters or surrounding whitespace"
            )))
        }
    }
}

impl TryFrom<String> for Description {
    type Error = ConventionError;

    fn try_from(value: String) -> Result<Self, ConventionError> {
        if value.chars().count() <= DESCRIPTION_LENGTH
            && !value.chars().any(|char| char.is_control() && char != '\n')
        {
            Ok(Self(value))
        } else {
            Err(ConventionError(format!(
                "description must have at most {DESCRIPTION_LENGTH} characters and no control \
                 characters other than newlines"
            )))
        }
    }
}

impl From<Name> for RoleName {
    fn from(name: Name) -> Self {
        name.0.into()
    }
}

impl From<Name> for RoleParameterName {
    fn from(name: Name) -> Self {
        name.0.into()
    }
}

impl From<Alias> for ToolAlias {
    fn from(alias: Alias) -> Self {
        alias.0.into()
    }
}

impl From<Alias> for ToolkitAlias {
    fn from(alias: Alias) -> Self {
        alias.0.into()
    }
}

impl From<QualifiedName> for ModelName {
    fn from(name: QualifiedName) -> Self {
        name.0.into()
    }
}

impl From<QualifiedName> for ToolName {
    fn from(name: QualifiedName) -> Self {
        name.0.into()
    }
}

impl From<QualifiedName> for ToolkitName {
    fn from(name: QualifiedName) -> Self {
        name.0.into()
    }
}

impl From<QualifiedName> for WorkspaceName {
    fn from(name: QualifiedName) -> Self {
        name.0.into()
    }
}

impl fmt::Display for ConventionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Error for ConventionError {}

fn is_name(value: &str) -> bool {
    (1..=NAME_LENGTH).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

// === Macros ===

macro_rules! impl_convention {
    ($type:ty) => {
        impl FromStr for $type {
            type Err = ConventionError;

            fn from_str(value: &str) -> Result<Self, ConventionError> {
                value.to_owned().try_into()
            }
        }

        impl<'de> Deserialize<'de> for $type {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                String::deserialize(deserializer)?
                    .try_into()
                    .map_err(serde::de::Error::custom)
            }
        }

        impl AsRef<str> for $type {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }

        impl From<$type> for String {
            fn from(value: $type) -> Self {
                value.0
            }
        }

        impl fmt::Display for $type {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

// === Impls ===

impl_convention!(Name);
impl_convention!(Alias);
impl_convention!(QualifiedName);
impl_convention!(Title);
impl_convention!(Description);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_short_ascii_identifiers() {
        for name in ["a", "code-review_2", &"a".repeat(64)] {
            name.parse::<Name>().unwrap();
        }
        for name in ["", "a b", "a:b", "a.b", "../a", "é", &"a".repeat(65)] {
            name.parse::<Name>().unwrap_err();
        }
    }

    #[test]
    fn aliases_are_names_without_the_toolkit_separator() {
        "create_issue".parse::<Alias>().unwrap();
        let error = "linear__create".parse::<Alias>().unwrap_err();
        assert_eq!(
            error.to_string(),
            "alias \"linear__create\" must have 1 to 64 ASCII letters, digits, - or _ and no __",
        );
        "a b".parse::<Alias>().unwrap_err();
    }

    #[test]
    fn qualified_names_split_at_the_first_colon() {
        for name in [
            "openai:gpt-5.1",
            "openrouter:anthropic/claude-sonnet-4",
            "bedrock:anthropic.claude-v2:1",
            "mcp:get_issue",
            "host:default",
            &format!("work:{}", "a".repeat(256)),
        ] {
            name.parse::<QualifiedName>().unwrap();
        }
        for name in [
            "model",
            ":model",
            "work:",
            "a b:model",
            "work:a b",
            "work:a\tb",
            &format!("work:{}", "a".repeat(257)),
        ] {
            name.parse::<QualifiedName>().unwrap_err();
        }
    }

    #[test]
    fn titles_are_one_trimmed_line() {
        for title in ["Reviewer", "Review 🚀", &"é".repeat(100)] {
            title.parse::<Title>().unwrap();
        }
        for title in [
            "",
            " ",
            " Reviewer",
            "Reviewer ",
            "Two\nlines",
            "Two\u{2028}lines",
            "Two\u{2029}lines",
            "a\tb",
        ] {
            title.parse::<Title>().unwrap_err();
        }
        "a".repeat(101).parse::<Title>().unwrap_err();
    }

    #[test]
    fn descriptions_may_have_newlines() {
        for description in ["", "Review changes.\n\nBe brief.", &"a".repeat(2000)] {
            description.parse::<Description>().unwrap();
        }
        for description in ["a\tb", "a\r\nb", &"a".repeat(2001)] {
            description.parse::<Description>().unwrap_err();
        }
    }

    #[test]
    fn deserializing_checks_the_rule() {
        let error = serde_json::from_str::<Title>("\"Two\\nlines\"").unwrap_err();
        assert_eq!(
            error.to_string(),
            "title must be one line of 1 to 100 characters without control characters or \
             surrounding whitespace",
        );
    }
}
