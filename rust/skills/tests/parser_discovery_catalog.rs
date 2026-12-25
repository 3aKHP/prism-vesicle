use std::{
    fs,
    path::{Path, PathBuf},
};

use vesicle_skills::{
    BuildCatalogOptions, DiscoverSkillsOptions, LoadSkillOptions, MAX_DESCRIPTION_CHARS,
    MAX_NAME_LENGTH, MAX_SKILL_FILE_BYTES, MAX_SKILL_LINES, ParseSkillResult,
    ResolveFilesystemSkillsOptions, SkillBundleFile, SkillDiagnosticKind, SkillScope,
    assert_safe_relative_path, build_catalog, compute_bundle_hash, discover_skills, load_skill,
    project_disabled_path, resolve_skill_catalog, set_disabled, user_disabled_path,
};

fn ok_skill(name: &str, body: &str) -> String {
    format!(
        "---\nname: {name}\ndescription: A skill that does something useful when a matching task appears.\n---\n{body}"
    )
}

fn write_skill(parent: &Path, name: &str, description: &str, body: &str) -> PathBuf {
    let root = parent.join(name);
    fs::create_dir_all(&root).unwrap();
    fs::write(
        root.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: \"{description}\"\n---\n{body}\n"),
    )
    .unwrap();
    root
}

#[test]
fn parser_accepts_portable_core_metadata_and_diagnostics() {
    let content = r#"---
name: gloss-review
description: "Reviews prose: cuts filler, keeps voice."
license: MIT
compatibility: ">=1.0"
allowed-tools: read_file grep_files
version: "1.2.3"
author: tester
metadata:
  tier: '2'
  note: 'It''s fine'
---
instructions
"#;
    let ParseSkillResult::Ok(parsed) = parse_skill_markdown(content, Some("gloss-review")) else {
        panic!("expected valid skill");
    };
    assert_eq!(parsed.metadata.name, "gloss-review");
    assert_eq!(
        parsed.metadata.description,
        "Reviews prose: cuts filler, keeps voice."
    );
    assert_eq!(parsed.metadata.license.as_deref(), Some("MIT"));
    assert_eq!(parsed.metadata.compatibility.as_deref(), Some(">=1.0"));
    assert_eq!(
        parsed.metadata.allowed_tools.as_deref(),
        Some(&["read_file".to_owned(), "grep_files".to_owned()][..])
    );
    assert_eq!(parsed.metadata.unknown_fields, vec!["author", "version"]);
    let meta = parsed.metadata.metadata.as_ref().unwrap();
    assert_eq!(meta.get("tier").map(String::as_str), Some("2"));
    assert_eq!(meta.get("note").map(String::as_str), Some("It's fine"));
    assert_eq!(parsed.body, "instructions\n");
    assert_eq!(parsed.body_sha256.len(), 64);

    let kinds: Vec<SkillDiagnosticKind> = parsed.diagnostics.iter().map(|d| d.kind).collect();
    assert!(kinds.contains(&SkillDiagnosticKind::AllowedToolsIgnored));
    assert!(kinds.contains(&SkillDiagnosticKind::UnsupportedField));
}

#[test]
fn parser_rejects_malformed_ambiguous_and_overlimit_inputs() {
    use vesicle_skills::parse_skill_markdown;

    // Missing frontmatter & closing fence.
    assert!(matches!(
        parse_skill_markdown("name: x\ndescription: y\n", Some("x")),
        ParseSkillResult::Err { ref diagnostics } if diagnostics.iter().any(|d| d.kind == SkillDiagnosticKind::MissingFrontmatter)
    ));
    assert!(matches!(
        parse_skill_markdown("---\nname: x\ndescription: y\n", Some("x")),
        ParseSkillResult::Err { ref diagnostics } if diagnostics.iter().any(|d| d.kind == SkillDiagnosticKind::MissingClosingFence)
    ));

    // Invalid names & directory mismatch.
    for bad in [
        "BadName",
        "-leading",
        "trailing-",
        "double--hyphen",
        "with_underscore",
        "has space",
        &"a".repeat(MAX_NAME_LENGTH + 1),
    ] {
        let md = format!("---\nname: {bad}\ndescription: x\n---\nbody");
        assert!(
            matches!(
                parse_skill_markdown(&md, Some(bad)),
                ParseSkillResult::Err { .. }
            ),
            "expected {bad} to fail"
        );
    }
    assert!(matches!(
        parse_skill_markdown(&ok_skill("real-name", "body"), Some("other-name")),
        ParseSkillResult::Err { ref diagnostics } if diagnostics.iter().any(|d| d.kind == SkillDiagnosticKind::NameDirectoryMismatch)
    ));

    // Missing / empty / oversized description.
    assert!(matches!(
        parse_skill_markdown("---\nname: nd\n---\nbody", Some("nd")),
        ParseSkillResult::Err { ref diagnostics } if diagnostics.iter().any(|d| d.kind == SkillDiagnosticKind::DescriptionMissing)
    ));
    assert!(matches!(
        parse_skill_markdown("---\nname: ed\ndescription: \"   \"\n---\nbody", Some("ed")),
        ParseSkillResult::Err { ref diagnostics } if diagnostics.iter().any(|d| d.kind == SkillDiagnosticKind::DescriptionEmpty)
    ));
    let long_desc = format!(
        "---\nname: od\ndescription: {}\n---\nbody",
        "x".repeat(MAX_DESCRIPTION_CHARS + 1)
    );
    assert!(matches!(
        parse_skill_markdown(&long_desc, Some("od")),
        ParseSkillResult::Err { ref diagnostics } if diagnostics.iter().any(|d| d.kind == SkillDiagnosticKind::DescriptionOversized)
    ));

    // Size & line caps.
    let huge = format!(
        "---\nname: big\ndescription: x\n---\n{}",
        "z".repeat(MAX_SKILL_FILE_BYTES)
    );
    assert!(matches!(
        parse_skill_markdown(&huge, Some("big")),
        ParseSkillResult::Err { ref diagnostics } if diagnostics.iter().any(|d| d.kind == SkillDiagnosticKind::OversizedSkill)
    ));
    let many_lines = format!(
        "---\nname: many\ndescription: x\n---\n{}",
        "line\n".repeat(MAX_SKILL_LINES)
    );
    assert!(matches!(
        parse_skill_markdown(&many_lines, Some("many")),
        ParseSkillResult::Err { ref diagnostics } if diagnostics.iter().any(|d| d.kind == SkillDiagnosticKind::OversizedSkill)
    ));

    // Ambiguous plain scalar, duplicate keys, tab indentation.
    assert!(matches!(
        parse_skill_markdown("---\nname: amb\ndescription: plain: colon\n---\nbody", Some("amb")),
        ParseSkillResult::Err { ref diagnostics } if diagnostics.iter().any(|d| d.kind == SkillDiagnosticKind::ParseError)
    ));
    assert!(matches!(
        parse_skill_markdown("---\nname: dup\nname: dup2\ndescription: x\n---\nbody", Some("dup")),
        ParseSkillResult::Err { ref diagnostics } if diagnostics.iter().any(|d| d.kind == SkillDiagnosticKind::ParseError)
    ));
    assert!(matches!(
        parse_skill_markdown("---\nname: tab\ndescription: x\nmetadata:\n\ta: b\n---\nbody", Some("tab")),
        ParseSkillResult::Err { ref diagnostics } if diagnostics.iter().any(|d| d.kind == SkillDiagnosticKind::ParseError)
    ));

    // Path safety hardening.
    for unsafe_path in [
        "",
        "/etc/passwd",
        "C:/Windows/win.ini",
        "../escape.md",
        "references/../escape.md",
        "references\\backslash.md",
        "references//double.md",
        "references/./dot.md",
        "references/nul\0byte.md",
    ] {
        assert!(
            assert_safe_relative_path(unsafe_path).is_err(),
            "expected unsafe path {unsafe_path:?} to be rejected"
        );
    }
}

#[test]
fn discovery_precedence_shadowing_disable_and_symlink_rejection() {
    let tmp = tempfile::tempdir().unwrap();
    let host_root = write_skill(&tmp.path().join("host"), "quad", "host desc", "host body");
    let harness_root = write_skill(
        &tmp.path().join("harness"),
        "quad",
        "harness desc",
        "harness body",
    );
    let user_root = write_skill(&tmp.path().join("user"), "quad", "user desc", "user body");
    let project_root = write_skill(
        &tmp.path().join("project"),
        "quad",
        "project desc",
        "project body",
    );

    // Bad sibling must not hide valid sibling.
    let bad_sibling = tmp.path().join("user").join("broken-skill");
    fs::create_dir_all(&bad_sibling).unwrap();
    fs::write(bad_sibling.join("SKILL.md"), "not frontmatter").unwrap();

    let result = discover_skills(&DiscoverSkillsOptions {
        host_roots: vec![host_root],
        harness_roots: vec![harness_root],
        user_roots: vec![user_root, bad_sibling],
        project_roots: vec![project_root],
    });
    assert_eq!(result.skills.len(), 1);
    assert_eq!(result.skills[0].name, "quad");
    assert_eq!(result.skills[0].scope, SkillScope::Project);
    assert_eq!(result.invalid.len(), 1);
    assert_eq!(result.invalid[0].name, "broken-skill");
    assert_eq!(
        result
            .diagnostics
            .iter()
            .filter(|d| d.kind == SkillDiagnosticKind::Shadowed)
            .count(),
        3
    );

    // Symlink root & symlink SKILL.md are rejected.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let real = write_skill(&tmp.path().join("sym"), "real", "real", "body");
        let link_root = tmp.path().join("sym").join("linked");
        symlink(&real, &link_root).unwrap();
        let loaded = load_skill(&link_root, SkillScope::User, LoadSkillOptions::default());
        assert!(!loaded.parsed.is_ok());
        assert!(
            loaded
                .parsed
                .diagnostics()
                .iter()
                .any(|d| d.kind == SkillDiagnosticKind::LinkedRoot)
        );

        let linked_entry_dir = tmp.path().join("sym").join("linked-entry");
        fs::create_dir_all(&linked_entry_dir).unwrap();
        let target_md = tmp.path().join("sym").join("target.md");
        fs::write(&target_md, ok_skill("linked-entry", "body")).unwrap();
        symlink(&target_md, linked_entry_dir.join("SKILL.md")).unwrap();
        let loaded_entry = load_skill(
            &linked_entry_dir,
            SkillScope::User,
            LoadSkillOptions::default(),
        );
        assert!(!loaded_entry.parsed.is_ok());
        assert!(
            loaded_entry
                .parsed
                .diagnostics()
                .iter()
                .any(|d| d.kind == SkillDiagnosticKind::NotARegularFile)
        );
    }

    // Disable files exclude user/host/project skills from session catalog.
    let project = tmp.path().join("proj");
    let config = tmp.path().join("cfg");
    let host_assets = tmp.path().join("host-assets");
    write_skill(&project.join(".agents/skills"), "proj-skill", "p", "p-body");
    write_skill(&config.join("skills"), "user-skill", "u", "u-body");
    write_skill(&host_assets.join("skills"), "host-skill", "h", "h-body");

    set_disabled(&project_disabled_path(&project), "proj-skill", true).unwrap();
    set_disabled(&user_disabled_path(&config), "host-skill", true).unwrap();

    let resolved = resolve_skill_catalog(
        &project,
        &config,
        "etl",
        None,
        &ResolveFilesystemSkillsOptions {
            host_assets_directory: Some(&host_assets),
            asset_stack: None,
            harness_roots_override: Some(Vec::new()),
        },
    );
    let names: Vec<&str> = resolved
        .catalog
        .entries
        .iter()
        .map(|e| e.name.as_str())
        .collect();
    assert_eq!(names, vec!["user-skill"]);

    // Re-enabling removes the file when empty and restores visibility.
    set_disabled(&project_disabled_path(&project), "proj-skill", false).unwrap();
    assert!(!project_disabled_path(&project).exists());
}

#[test]
fn catalog_budget_shortening_omission_and_hash_invariance() {
    let tmp = tempfile::tempdir().unwrap();
    let long_desc = "x".repeat(300);
    let h1 = load_skill(
        &write_skill(&tmp.path().join("h"), "a-host", &long_desc, "same-body"),
        SkillScope::Host,
        LoadSkillOptions::default(),
    );
    let p1 = load_skill(
        &write_skill(&tmp.path().join("p"), "b-project", &long_desc, "same-body"),
        SkillScope::Project,
        LoadSkillOptions::default(),
    );

    // Budget forces description shortening without omitting either skill.
    let shortened = build_catalog(
        &[h1.clone(), p1.clone()],
        BuildCatalogOptions {
            context_window: None,
            budget_bytes: Some(360),
        },
    )
    .unwrap();
    assert_eq!(shortened.entries.len(), 2);
    assert!(shortened.omitted.is_empty());
    assert!(
        shortened
            .entries
            .iter()
            .all(|e| e.description.len() < long_desc.len())
    );

    // Hash is over identity (name\0scope\0bodySha256), invariant to description shortening.
    let full = build_catalog(&[h1.clone(), p1.clone()], BuildCatalogOptions::default()).unwrap();
    assert_eq!(shortened.hash, full.hash);

    // Tight budget omits host before project.
    let tight = build_catalog(
        &[h1, p1],
        BuildCatalogOptions {
            context_window: None,
            budget_bytes: Some(60),
        },
    )
    .unwrap();
    assert_eq!(tight.entries.len(), 1);
    assert_eq!(tight.entries[0].name, "b-project");
    assert_eq!(tight.omitted.len(), 1);
    assert_eq!(tight.omitted[0].name, "a-host");
    assert_eq!(tight.omitted[0].scope, SkillScope::Host);

    // Verify bundle hash collation matches JS localeCompare (`assets/...` < `references/...` < `SKILL.md`),
    // NOT ASCII byte order (`SKILL.md` < `assets/...`).
    let inv_a = vec![
        SkillBundleFile {
            path: "SKILL.md".into(),
            sha256: "11".into(),
            bytes: 1,
        },
        SkillBundleFile {
            path: "assets/x.png".into(),
            sha256: "22".into(),
            bytes: 2,
        },
        SkillBundleFile {
            path: "references/a.md".into(),
            sha256: "33".into(),
            bytes: 3,
        },
    ];
    let inv_b: Vec<_> = inv_a.iter().rev().cloned().collect();
    let hash = compute_bundle_hash(&inv_a);
    assert_eq!(hash, compute_bundle_hash(&inv_b));
    let expected_locale: String = <sha2::Sha256 as sha2::Digest>::digest(
        b"assets/x.png\x0022\nreferences/a.md\x0033\nSKILL.md\x0011",
    )
    .iter()
    .map(|b| format!("{b:02x}"))
    .collect();
    let wrong_ascii: String = <sha2::Sha256 as sha2::Digest>::digest(
        b"SKILL.md\x0011\nassets/x.png\x0022\nreferences/a.md\x0033",
    )
    .iter()
    .map(|b| format!("{b:02x}"))
    .collect();
    assert_eq!(hash, expected_locale);
    assert_ne!(hash, wrong_ascii);
}

use vesicle_skills::parse_skill_markdown;
