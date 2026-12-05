//! Tests for stored skills.

#![cfg(feature = "skills")]

#[cfg(test)]
mod tests {
    use core::assert_matches;
    use fleet_store::{MAX_SKILL_FILE_BYTES, SkillPrecondition, Store, StoreError};

    fn instructions(name: &str, description: &str) -> Vec<u8> {
        format!("---\nname: {name}\ndescription: {description}\n---\n\nExtract text.\n")
            .into_bytes()
    }

    #[test]
    fn writes_require_their_precondition() {
        let store = Store::memory().unwrap();

        futures_executor::block_on(async {
            let error = store
                .put_skill_file(
                    "script",
                    "pdf",
                    "extract.py",
                    b"print()".to_vec(),
                    SkillPrecondition::Missing,
                )
                .await
                .unwrap_err();
            assert_matches!(error, StoreError::InvalidSkill(_));
            let error = store
                .put_skill_file(
                    "script",
                    "pdf",
                    "extract.py",
                    b"print()".to_vec(),
                    SkillPrecondition::Any,
                )
                .await
                .unwrap_err();
            assert_matches!(error, StoreError::PreconditionFailed);
            store
                .put_skill_file(
                    "create",
                    "pdf",
                    "SKILL.md",
                    instructions("pdf", "PDFs."),
                    SkillPrecondition::Missing,
                )
                .await
                .unwrap();
            let error = store
                .put_skill_file(
                    "again",
                    "pdf",
                    "SKILL.md",
                    instructions("pdf", "PDFs."),
                    SkillPrecondition::Missing,
                )
                .await
                .unwrap_err();
            assert_matches!(error, StoreError::PreconditionFailed);
            let created = store.skill("pdf").await.unwrap().unwrap();
            assert_eq!(created.description, "PDFs.");

            let path = "scripts/extract.py";
            let content = b"print()".to_vec();
            store
                .put_skill_file(
                    "add",
                    "pdf",
                    path,
                    b"pass".to_vec(),
                    SkillPrecondition::Version(created.version),
                )
                .await
                .unwrap();
            let error = store
                .put_skill_file(
                    "stale",
                    "pdf",
                    path,
                    content.clone(),
                    SkillPrecondition::Version(created.version),
                )
                .await
                .unwrap_err();
            assert_matches!(error, StoreError::PreconditionFailed);
            store
                .put_skill_file(
                    "replace",
                    "pdf",
                    path,
                    content.clone(),
                    SkillPrecondition::Any,
                )
                .await
                .unwrap();
            let (stored, version) = store.skill_file("pdf", path).await.unwrap().unwrap();
            assert_eq!(stored, content);
            assert!(version > created.version);
            store
                .put_skill_file("same", "pdf", path, content, SkillPrecondition::Any)
                .await
                .unwrap();
            let skill = store.skill("pdf").await.unwrap().unwrap();
            assert_eq!(skill.version, version);
            assert_eq!(
                skill.files.into_iter().collect::<Vec<_>>(),
                [
                    (
                        "SKILL.md".into(),
                        u64::try_from(instructions("pdf", "PDFs.").len()).unwrap()
                    ),
                    (path.into(), 7),
                ],
            );
        });
    }

    #[test]
    fn deletes_require_the_current_version() {
        let store = Store::memory().unwrap();
        let path = "scripts/extract.py";

        futures_executor::block_on(async {
            store
                .put_skill_file(
                    "create",
                    "pdf",
                    "SKILL.md",
                    instructions("pdf", "PDFs."),
                    SkillPrecondition::Missing,
                )
                .await
                .unwrap();
            let created = store.skill("pdf").await.unwrap().unwrap().version;
            for path in [path, "notes.md"] {
                store
                    .put_skill_file(
                        path,
                        "pdf",
                        path,
                        b"print()".to_vec(),
                        SkillPrecondition::Any,
                    )
                    .await
                    .unwrap();
            }
            let version = store.skill("pdf").await.unwrap().unwrap().version;

            let error = store
                .delete_skill_file("instructions", "pdf", "SKILL.md", Some(version))
                .await
                .unwrap_err();
            assert_matches!(error, StoreError::InvalidSkill(_));
            let error = store
                .delete_skill_file("missing", "pdf", "missing.py", None)
                .await
                .unwrap_err();
            assert_matches!(error, StoreError::PreconditionFailed);
            let error = store
                .delete_skill_file("stale", "pdf", path, Some(created))
                .await
                .unwrap_err();
            assert_matches!(error, StoreError::PreconditionFailed);
            store
                .delete_skill_file("remove", "pdf", path, Some(version))
                .await
                .unwrap();
            store
                .delete_skill_file("notes", "pdf", "notes.md", None)
                .await
                .unwrap();
            assert_eq!(store.skill_file("pdf", path).await.unwrap(), None);
            let error = store
                .delete_skill("delete", "pdf", version)
                .await
                .unwrap_err();
            assert_matches!(error, StoreError::PreconditionFailed);
            let version = store.skill("pdf").await.unwrap().unwrap().version;
            store.delete_skill("delete", "pdf", version).await.unwrap();
            assert_eq!(store.skill("pdf").await.unwrap(), None);
            assert_eq!(store.skill_file("pdf", "SKILL.md").await.unwrap(), None);

            store
                .put_skill_file(
                    "recreate",
                    "pdf",
                    "SKILL.md",
                    instructions("pdf", "PDFs."),
                    SkillPrecondition::Any,
                )
                .await
                .unwrap();
            let recreated = store.skill("pdf").await.unwrap().unwrap();
            assert!(recreated.version > version);
            assert_eq!(recreated.files.len(), 1);
        });
    }

    #[test]
    fn retries_reuse_the_receipt() {
        let store = Store::memory().unwrap();

        futures_executor::block_on(async {
            for _ in 0..2 {
                store
                    .put_skill_file(
                        "create",
                        "pdf",
                        "SKILL.md",
                        instructions("pdf", "PDFs."),
                        SkillPrecondition::Missing,
                    )
                    .await
                    .unwrap();
            }
            let error = store
                .put_skill_file(
                    "create",
                    "pdf",
                    "SKILL.md",
                    instructions("pdf", "Other."),
                    SkillPrecondition::Missing,
                )
                .await
                .unwrap_err();
            assert_matches!(error, StoreError::IdempotencyConflict);
            let notes = async |key: &str, content: &[u8]| {
                store
                    .put_skill_file(
                        key,
                        "pdf",
                        "notes.md",
                        content.into(),
                        SkillPrecondition::Any,
                    )
                    .await
            };
            notes("notes", b"One.").await.unwrap();
            notes("edit", b"Two.").await.unwrap();
            notes("notes", b"One.").await.unwrap();
            let (stored, _) = store.skill_file("pdf", "notes.md").await.unwrap().unwrap();
            assert_eq!(stored, b"Two.");

            let version = store.skill("pdf").await.unwrap().unwrap().version;
            for _ in 0..2 {
                store.delete_skill("delete", "pdf", version).await.unwrap();
            }
            store
                .put_skill_file(
                    "csv",
                    "csv",
                    "SKILL.md",
                    instructions("csv", "CSVs."),
                    SkillPrecondition::Missing,
                )
                .await
                .unwrap();

            let skills = store.skills().await.unwrap();
            assert_eq!(
                skills
                    .iter()
                    .map(|skill| (skill.name.as_str(), skill.description.as_str()))
                    .collect::<Vec<_>>(),
                [("csv", "CSVs.")],
            );
        });
    }

    #[test]
    fn instructions_name_and_describe_their_skill() {
        let store = Store::memory().unwrap();
        let long = "a".repeat(1025);
        let cases = [
            (
                b"# PDF\n".to_vec(),
                "SKILL.md must start with YAML frontmatter between --- lines",
            ),
            (
                b"---\nname: pdf\n".to_vec(),
                "SKILL.md must start with YAML frontmatter between --- lines",
            ),
            (
                instructions("csv", "PDFs."),
                "the name in the SKILL.md frontmatter must be pdf",
            ),
            (
                instructions("pdf", "\" \""),
                "the description in the SKILL.md frontmatter must have 1 to 1024 characters",
            ),
            (
                instructions("pdf", &long),
                "the description in the SKILL.md frontmatter must have 1 to 1024 characters",
            ),
            (
                b"---\nname: pdf\nname: pdf\ndescription: PDFs.\n---\n".to_vec(),
                "the SKILL.md frontmatter has more than one name",
            ),
            (
                b"---\nname: pdf\ndescription: PDFs.\ndescription: PDFs.\n---\n".to_vec(),
                "the SKILL.md frontmatter has more than one description",
            ),
            (
                b"---\nname: pdf\ndescription: [PDFs]\n---\n".to_vec(),
                "the description in the SKILL.md frontmatter must be a string",
            ),
            (
                b"---\nname: pdf\ndescription: { text: PDFs. }\n---\n".to_vec(),
                "the description in the SKILL.md frontmatter must be a string",
            ),
            (
                b"---\nlicense: &name pdf\nname: *name\ndescription: PDFs.\n---\n".to_vec(),
                "the name in the SKILL.md frontmatter must be a string",
            ),
            (
                b"---\nname: pdf\nother: &key description\ndescription: PDFs.\n*key : CSVs.\n---\n"
                    .to_vec(),
                "the SKILL.md frontmatter cannot use an alias as a key",
            ),
            (
                b"---\n- pdf\n---\n".to_vec(),
                "the SKILL.md frontmatter must be a YAML mapping",
            ),
        ];

        futures_executor::block_on(async {
            for (content, message) in cases {
                let error = store
                    .put_skill_file(
                        "create",
                        "pdf",
                        "SKILL.md",
                        content,
                        SkillPrecondition::Missing,
                    )
                    .await
                    .unwrap_err();
                let StoreError::InvalidSkill(error) = error else {
                    panic!("{error:?}");
                };
                assert_eq!(error, message);
            }
            let error = store
                .put_skill_file(
                    "create",
                    "pdf",
                    "SKILL.md",
                    b"---\nname: \"pdf\n---\n".to_vec(),
                    SkillPrecondition::Missing,
                )
                .await
                .unwrap_err();
            let StoreError::InvalidSkill(error) = error else {
                panic!("{error:?}");
            };
            assert!(
                error.starts_with("the SKILL.md frontmatter is not valid YAML: "),
                "{error}"
            );
        });
    }

    #[test]
    fn instructions_keep_their_frontmatter() {
        let store = Store::memory().unwrap();

        futures_executor::block_on(async {
            let content = "---\r\n\
                           name: \"pdf\"\r\n\
                           description: >\r\n  Extracts text.\r\n  Use for PDFs.\r\n\
                           allowed-tools: Bash(python:*)\r\n\
                           metadata:\r\n  description: nested\r\n\
                           ---\r\n";
            store
                .put_skill_file(
                    "create",
                    "pdf",
                    "SKILL.md",
                    content.into(),
                    SkillPrecondition::Missing,
                )
                .await
                .unwrap();
            let skill = store.skill("pdf").await.unwrap().unwrap();
            assert_eq!(skill.description, "Extracts text. Use for PDFs.");
            for (name, content) in [
                ("123", "---\nname: 123\ndescription: true\n---\n"),
                ("null", "---\nname: null\ndescription: !!int 12\n---\n"),
            ] {
                store
                    .put_skill_file(
                        name,
                        name,
                        "SKILL.md",
                        content.into(),
                        SkillPrecondition::Missing,
                    )
                    .await
                    .unwrap();
            }
            let skills = store.skills().await.unwrap();
            assert_eq!(skills[0].description, "true");
            assert_eq!(skills[1].description, "12");
            let (stored, _) = store.skill_file("pdf", "SKILL.md").await.unwrap().unwrap();
            assert_eq!(stored, content.as_bytes());

            let error = store
                .put_skill_file(
                    "rename",
                    "pdf",
                    "SKILL.md",
                    instructions("csv", "CSVs."),
                    SkillPrecondition::Version(skill.version),
                )
                .await
                .unwrap_err();
            assert_matches!(error, StoreError::InvalidSkill(_));
        });
    }

    #[test]
    fn paths_and_sizes_are_limited() {
        let store = Store::memory().unwrap();
        let invalid = [
            "",
            "/etc/passwd",
            "scripts/",
            "scripts//extract.py",
            "./extract.py",
            "scripts/../extract.py",
            "..",
            "scripts\\extract.py",
            "notes\n.md",
            &"a".repeat(256),
            &["a"; 513].join("/"),
        ];

        futures_executor::block_on(async {
            store
                .put_skill_file(
                    "create",
                    "pdf",
                    "SKILL.md",
                    instructions("pdf", "PDFs."),
                    SkillPrecondition::Missing,
                )
                .await
                .unwrap();
            let current = async || store.skill("pdf").await.unwrap().unwrap().version;
            let put = async |path: &str, size: u64| {
                let content = vec![b'a'; usize::try_from(size).unwrap()];
                store
                    .put_skill_file(
                        path,
                        "pdf",
                        path,
                        content,
                        SkillPrecondition::Version(current().await),
                    )
                    .await
            };
            for path in invalid {
                let error = put(path, 1).await.unwrap_err();
                assert_matches!(error, StoreError::InvalidSkill(_), "{path:?}");
            }
            put("scripts/extract.py", 1).await.unwrap();
            for path in ["scripts", "scripts/extract.py/main.py"] {
                let error = put(path, 1).await.unwrap_err();
                assert_matches!(error, StoreError::InvalidSkill(_), "{path:?}");
            }
            put("assets/caf\u{e9} 1.png", 1).await.unwrap();

            let error = put("large", MAX_SKILL_FILE_BYTES + 1).await.unwrap_err();
            assert_matches!(error, StoreError::InvalidSkill(_));
            for index in 0..3 {
                put(&format!("large-{index}"), MAX_SKILL_FILE_BYTES)
                    .await
                    .unwrap();
            }
            let error = put("large-3", MAX_SKILL_FILE_BYTES).await.unwrap_err();
            let StoreError::InvalidSkill(error) = error else {
                panic!("{error:?}");
            };
            assert_eq!(error, "the files of a skill have at most 40 MiB together");

            for index in 0..250 {
                put(&format!("references/{index}.md"), 1).await.unwrap();
            }
            let error = put("references/250.md", 1).await.unwrap_err();
            let StoreError::InvalidSkill(error) = error else {
                panic!("{error:?}");
            };
            assert_eq!(error, "a skill has at most 256 files");
        });
    }
}
