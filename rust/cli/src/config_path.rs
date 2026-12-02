use std::env;
use std::path::{Component, MAIN_SEPARATOR, Path, PathBuf};

fn nonempty_env(key: &str) -> Result<Option<String>, &'static str> {
    env::var_os(key)
        .filter(|value| !value.is_empty())
        .map(|value| value.into_string().map_err(|_| "config.non_unicode_path"))
        .transpose()
}

pub(super) fn user_directory() -> Result<String, &'static str> {
    if let Some(provider) = nonempty_env("VESICLE_PROVIDERS_FILE")? {
        return Ok(dirname(&provider).to_owned());
    }
    for key in ["VESICLE_CONFIG_DIR", "VESICLE_HOST_CONFIG_DIR"] {
        if let Some(directory) = nonempty_env(key)? {
            return Ok(directory);
        }
    }
    for key in ["APPDATA", "XDG_CONFIG_HOME"] {
        if let Some(base) = nonempty_env(key)? {
            return default_directory(&base, "prism-vesicle");
        }
    }
    let home = env::home_dir().ok_or("config.home_unavailable")?;
    let home = home.to_str().ok_or("config.non_unicode_path")?;
    default_directory(home, ".config/prism-vesicle")
}

// Only platform defaults are joined and normalized. Explicit directory
// overrides are returned as given and need not exist.
fn default_directory(base: &str, relative: &str) -> Result<String, &'static str> {
    let joined = format!("{base}{MAIN_SEPARATOR}{relative}");
    let mut path = PathBuf::new();
    for part in Path::new(&joined).components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir
                if matches!(path.components().next_back(), Some(Component::Normal(_))) =>
            {
                path.pop();
            }
            Component::ParentDir if path.has_root() => {}
            _ => path.push(part.as_os_str()),
        }
    }
    path.into_os_string()
        .into_string()
        .map_err(|_| "config.non_unicode_path")
}

fn dirname(path: &str) -> &str {
    let is_separator = |byte| byte == b'/' || cfg!(windows) && byte == b'\\';
    let bytes = path.as_bytes();
    let root = root_length(bytes, is_separator);
    let end = bytes[root..].iter().rposition(|&byte| !is_separator(byte));
    if let Some(index) = end.and_then(|end| {
        bytes[root..root + end]
            .iter()
            .rposition(|&byte| is_separator(byte))
            .map(|offset| root + offset)
    }) {
        // Preserve the POSIX double slash for a child directly below it.
        if !cfg!(windows) && index == 1 && bytes[0] == b'/' {
            return &path[..2];
        }
        return &path[..index];
    }
    if root == 0 { "." } else { &path[..root] }
}

#[cfg(not(windows))]
fn root_length(path: &[u8], is_separator: impl Fn(u8) -> bool) -> usize {
    usize::from(path.first().copied().is_some_and(is_separator))
}

#[cfg(windows)]
fn root_length(path: &[u8], is_separator: impl Fn(u8) -> bool) -> usize {
    let Some(&first) = path.first() else { return 0 };
    if is_separator(first) {
        // A complete UNC server and share form one root.
        if path.get(1).copied().is_some_and(&is_separator)
            && let Some(server_end) = path[2..].iter().position(|&byte| is_separator(byte))
            && server_end != 0
            && let Some(share_start) = path[2 + server_end..]
                .iter()
                .position(|&byte| !is_separator(byte))
        {
            let share_start = 2 + server_end + share_start;
            return path[share_start..]
                .iter()
                .position(|&byte| is_separator(byte))
                .map_or(path.len(), |share_end| share_start + share_end + 1);
        }
        return 1;
    }
    if first.is_ascii_alphabetic() && path.get(1) == Some(&b':') {
        return 2 + usize::from(path.get(2).copied().is_some_and(is_separator));
    }
    0
}
