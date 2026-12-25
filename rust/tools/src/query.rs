use std::io::Read;

use regress::{Flags, Regex};
use serde::Deserialize;
use serde_json::{Value, json};
use vesicle_harness::AssetStack;

use crate::{
    Result, ToolExecutionResult,
    listing::{Bounds, WalkDirectory},
    path_policy::{Directory, Kind, ProjectPath, ReadPath},
    read::{asset_error, asset_stat, lines, positive_integer, require_skill_mount},
    skill_mount::SkillMount,
};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GrepArgs {
    path: String,
    pattern: String,
    #[serde(default)]
    regex: bool,
    #[serde(default)]
    case_sensitive: bool,
    recursive: Option<bool>,
    max_matches: Option<f64>,
    context_lines: Option<f64>,
    output_mode: Option<String>,
}

pub(crate) fn grep(
    root: &Directory,
    assets: &AssetStack<'_>,
    skill_mount: Option<&dyn SkillMount>,
    args: GrepArgs,
) -> Result<ToolExecutionResult> {
    let target = ReadPath::resolve(root, &args.path)?;
    if let ReadPath::Skill(path) = &target {
        let mount = require_skill_mount(skill_mount)?;
        let grep_files = mount.grep_files(path, args.recursive.unwrap_or(true))?;
        let mut scan = Scan::new(&args)?;
        for file in grep_files.files {
            let content = mount.grep_read_text(&file)?;
            if scan.file(&file, &content) {
                break;
            }
        }
        return Ok(scan.result(path, grep_files.notes));
    }
    let (path, kind) = match &target {
        ReadPath::Project(target) => (&target.logical, target.metadata()?.kind),
        ReadPath::Asset(path) => (
            path,
            asset_stat(assets, path)?
                .ok_or_else(|| asset_error(path, "harness.asset_missing"))?
                .kind,
        ),
        ReadPath::Skill(_) => unreachable!("handled above"),
    };
    let (files, walk_truncated) = if kind == Kind::File {
        (vec![path.clone()], false)
    } else if kind == Kind::Directory {
        let directory = WalkDirectory::open(&target, assets)?;
        let mut observed = directory.observe(
            path,
            Bounds {
                recursive: args.recursive.unwrap_or(true),
                files_only: true,
                entries: 10_000,
                directories: 10_000,
                depth: 32,
                project_state: false,
            },
        )?;
        // Asset grep visits merged children depth-first. Project grep sorts
        // the resulting files by full logical path.
        if matches!(directory, WalkDirectory::Project(_)) {
            observed.sort_paths();
        }
        (
            observed
                .entries
                .into_iter()
                .map(|entry| entry.path)
                .collect(),
            observed.truncated,
        )
    } else {
        (Vec::new(), false)
    };
    let mut scan = Scan::new(&args)?;
    for file in files {
        let bytes = match target {
            ReadPath::Project(_) => {
                let path = ProjectPath::checked(root, file.clone(), &file)?;
                let mut bytes = Vec::new();
                path.open_file()?.read_to_end(&mut bytes)?;
                std::borrow::Cow::Owned(bytes)
            }
            ReadPath::Asset(_) => {
                assets
                    .read(&file)
                    .map_err(|code| asset_error(&file, code))?
                    .content
            }
            ReadPath::Skill(_) => unreachable!("handled above"),
        };
        if scan.file(&file, &String::from_utf8_lossy(&bytes)) {
            break;
        }
    }
    scan.truncated |= walk_truncated;
    Ok(scan.result(path, Vec::new()))
}

enum Matcher {
    Sensitive(String),
    Insensitive(String),
    Regex(Regex),
}

impl Matcher {
    fn new(args: &GrepArgs) -> Result<Self> {
        if !args.regex {
            return Ok(if args.case_sensitive {
                Self::Sensitive(args.pattern.clone())
            } else {
                Self::Insensitive(args.pattern.to_lowercase())
            });
        }
        if args.pattern.len() > 4_096 {
            return Err("Regular expression exceeds the 4096-byte pattern limit.".into());
        }
        let flags = Flags {
            icase: !args.case_sensitive,
            ..Flags::default()
        };
        let expression = Regex::from_unicode(args.pattern.encode_utf16().map(u32::from), flags)
            .map_err(|error| format!("Invalid regular expression: {error}"))?;
        Ok(Self::Regex(expression))
    }

    fn matches(&self, line: &str) -> bool {
        match self {
            Self::Sensitive(pattern) => line.contains(pattern),
            Self::Insensitive(pattern) => line.to_lowercase().contains(pattern),
            Self::Regex(pattern) => {
                let units: Vec<_> = line.encode_utf16().collect();
                pattern.find_from_ucs2(&units, 0).next().is_some()
            }
        }
    }
}

#[derive(Clone, Copy)]
enum Mode {
    Content,
    Files,
    Count,
}

struct Scan {
    matcher: Matcher,
    mode: Mode,
    limit: usize,
    context: usize,
    entries: Vec<Value>,
    total_matches: usize,
    output_units: usize,
    truncated: bool,
}

impl Scan {
    fn new(args: &GrepArgs) -> Result<Self> {
        if args.pattern.is_empty() {
            return Err("pattern must not be empty.".into());
        }
        let limit = positive_integer(args.max_matches.unwrap_or(50.0), "maxMatches", 200)? as usize;
        let matcher = Matcher::new(args)?;
        let context = args.context_lines.unwrap_or(0.0);
        if context < 0.0 || context.fract() != 0.0 {
            return Err("contextLines must be a non-negative integer.".into());
        }
        let mode = match args.output_mode.as_deref().unwrap_or("content") {
            "content" => Mode::Content,
            "files_with_matches" => Mode::Files,
            "count" => Mode::Count,
            _ => {
                return Err(
                    "outputMode must be one of: content, files_with_matches, count.".into(),
                );
            }
        };
        Ok(Self {
            matcher,
            mode,
            limit,
            context: (context as usize).min(10),
            entries: Vec::new(),
            total_matches: 0,
            output_units: 0,
            truncated: false,
        })
    }

    fn file(&mut self, path: &str, content: &str) -> bool {
        let mut lines: Vec<_> = lines(content).collect();
        if lines.len() > 1 && lines.last() == Some(&"") {
            lines.pop();
        }
        match self.mode {
            Mode::Files => {
                if lines.iter().any(|line| self.matcher.matches(line)) {
                    self.entries.push(json!(path));
                }
            }
            Mode::Count => {
                let count = lines
                    .iter()
                    .filter(|line| self.matcher.matches(line))
                    .count();
                if count > 0 {
                    self.total_matches += count;
                    self.entries.push(json!({"path": path, "matches": count}));
                }
            }
            Mode::Content => {
                for (index, line) in lines.iter().enumerate() {
                    if self.matcher.matches(line) && self.push_match(path, &lines, index) {
                        self.truncated = true;
                        return true;
                    }
                }
            }
        }
        self.truncated = self.entries.len() == self.limit;
        self.truncated
    }

    fn push_match(&mut self, path: &str, lines: &[&str], index: usize) -> bool {
        const OUTPUT_LIMIT: usize = 32 * 1024;
        let text = excerpt(lines[index]);
        let mut length = text.encode_utf16().count();
        let mut entry = json!({"path": path, "line": index + 1, "text": text});
        if self.context > 0 {
            for (key, range) in [
                ("before", index.saturating_sub(self.context)..index),
                (
                    "after",
                    index + 1..(index + 1 + self.context).min(lines.len()),
                ),
            ] {
                entry[key] = json!(
                    range
                        .map(|line| {
                            let text = excerpt(lines[line]);
                            length += text.encode_utf16().count();
                            json!({"line": line + 1, "text": text})
                        })
                        .collect::<Vec<_>>()
                );
            }
        }
        self.output_units += length;
        self.entries.push(entry);
        self.entries.len() == self.limit || self.output_units >= OUTPUT_LIMIT
    }

    fn result(self, path: &str, notes: Vec<String>) -> ToolExecutionResult {
        let truncated = self.truncated;
        let count = self.entries.len();
        let mut event = json!({"path": path, "truncated": truncated});
        let mut result = match self.mode {
            Mode::Content => {
                event["matches"] = json!(count);
                json!({"outputMode": "content", "matches": self.entries, "truncated": truncated})
            }
            Mode::Files => {
                event["fileCount"] = json!(count);
                json!({"outputMode": "files_with_matches", "files": self.entries, "truncated": truncated})
            }
            Mode::Count => {
                event["matches"] = json!(self.total_matches);
                event["fileCount"] = json!(count);
                json!({"outputMode": "count", "counts": self.entries, "totalMatches": self.total_matches, "truncated": truncated})
            }
        };
        if !notes.is_empty() {
            result["notes"] = json!(notes);
        }
        event["outputMode"] = result["outputMode"].clone();
        ToolExecutionResult::success(result.to_string(), "grep", false, event)
    }
}

fn excerpt(line: &str) -> String {
    const LIMIT: usize = 500;
    let length = line.encode_utf16().count();
    if length <= LIMIT {
        return line.to_owned();
    }
    let excerpt = String::from_utf16_lossy(&line.encode_utf16().take(LIMIT).collect::<Vec<_>>());
    format!("{excerpt} … [truncated, {length} chars]")
}
