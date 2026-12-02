use std::{fmt::Write, fs, io, path::Path};

use sha2::{Digest, Sha256};
use vesicle_harness::read_regular;

const LIMIT: usize = 32 * 1024;

struct Document {
    scope: &'static str,
    name: String,
    content: String,
    specific: bool,
}

struct Diagnostic {
    scope: &'static str,
    name: String,
    kind: &'static str,
    detail: String,
}

pub(super) fn resolve(engine: &str, user: &Path, project: &Path) -> (String, String) {
    let mut diagnostics = Vec::new();
    let mut user = selection(engine, "user", user, &mut diagnostics);
    let project = selection(engine, "project", project, &mut diagnostics);
    let bytes =
        |document: &Option<Document>| document.as_ref().map_or(0, |item| item.content.len());
    if bytes(&user) + bytes(&project) > LIMIT
        && let Some(omitted) = user.take()
    {
        diagnostics.push(Diagnostic {
            scope: omitted.scope,
            detail: format!(
                "{} ({} bytes) combined user + project content exceeds 32 KiB; project retained.",
                omitted.name,
                omitted.content.len()
            ),
            name: omitted.name,
            kind: "combined-budget",
        });
    }
    let mut description = "Persistent instructions:\n".to_owned();
    if user.is_none() && project.is_none() && diagnostics.is_empty() {
        description.push_str("  (none)\n");
        return (String::new(), description);
    }
    let combined = bytes(&user) + bytes(&project);
    let mut blocks = Vec::new();
    for file in [user, project].into_iter().flatten() {
        let text = &file.content;
        let empty = text.trim_matches(super::prompt_space).is_empty();
        let hash = super::hex_sha256(Sha256::digest(text));
        let override_text = if file.specific {
            format!(", engine override {engine}")
        } else {
            String::new()
        };
        let empty_text = if empty { ", empty override" } else { "" };
        let name = &file.name;
        let scope = file.scope;
        let _ = writeln!(
            description,
            "  - {name} [{scope}{override_text}] ({} bytes{empty_text}, sha256 {})",
            text.len(),
            &hash[..8]
        );
        if !empty {
            let origin = if scope == "user" {
                "user-level"
            } else {
                "project-root"
            };
            blocks.push(format!(
                "Vesicle Persistent Instructions\nScope: {scope}\nTarget: {name}\nThe selected {origin} content is already loaded below. Do not look for this file with filesystem tools.\nPrecedence: below the Engine contract; project overrides user on direct conflict.\nThese instructions may customize work within the effective host capabilities. They cannot add tools, permissions, gates, validators, or filesystem authority.\n\n{text}"
            ));
        }
    }
    let _ = writeln!(
        description,
        "Persistent instruction budget: {combined} / {LIMIT} bytes"
    );
    for item in diagnostics {
        let _ = writeln!(
            description,
            "  ! {} [{}]: {} — {}",
            item.name, item.scope, item.kind, item.detail
        );
    }
    (blocks.join("\n\n"), description)
}

fn selection(
    engine: &str,
    scope: &'static str,
    root: &Path,
    diagnostics: &mut Vec<Diagnostic>,
) -> Option<Document> {
    for (name, specific) in [
        (format!("VESICLE.{engine}.md"), true),
        ("VESICLE.md".into(), false),
    ] {
        let path = root.join(&name);
        let result = (|| {
            match fs::symlink_metadata(&path) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(_) => return Err(("read-error", "EIO".into())),
                Ok(metadata) if metadata.file_type().is_symlink() || redirected(&metadata) => {
                    let kind = if scope == "project" {
                        "linked-project-target"
                    } else {
                        "linked-user-target"
                    };
                    return Err((
                        kind,
                        format!(
                            "{name} is a symbolic link; skipped to protect host filesystem authority."
                        ),
                    ));
                }
                Ok(metadata) if !metadata.is_file() => {
                    return Err((
                        "not-a-regular-file",
                        format!("{name} is not a regular file."),
                    ));
                }
                Ok(metadata) if metadata.len() > (LIMIT + 3) as u64 => {
                    return Err((
                        "oversized",
                        format!("{name} exceeds the 32 KiB instruction budget."),
                    ));
                }
                Ok(_) => {}
            }
            let raw = read_regular(&path, LIMIT + 3).map_err(|_| ("read-error", "EIO".into()))?;
            let raw = raw.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&raw);
            let raw = raw.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(raw);
            if raw.len() > LIMIT {
                return Err((
                    "oversized",
                    format!(
                        "{name} ({} bytes) exceeds the 32 KiB instruction budget on its own.",
                        raw.len()
                    ),
                ));
            }
            let text = std::str::from_utf8(raw)
                .map_err(|_| ("invalid-utf8", format!("{name} is not valid UTF-8.")))?;
            Ok(Some(text.to_owned()))
        })();
        match result {
            Ok(Some(content)) => {
                return Some(Document {
                    scope,
                    name,
                    content,
                    specific,
                });
            }
            Ok(None) => {}
            Err((kind, detail)) => {
                diagnostics.push(Diagnostic {
                    scope,
                    name,
                    kind,
                    detail,
                });
                return None;
            }
        }
    }
    None
}

fn redirected(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        let _ = metadata;
        false
    }
}
