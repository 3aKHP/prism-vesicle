use std::env;
use std::path::MAIN_SEPARATOR;

const SEPARATORS: &[char] = if cfg!(windows) { &['/', '\\'] } else { &['/'] };

fn is_separator(byte: u8) -> bool {
    SEPARATORS.contains(&char::from(byte))
}

fn nonempty_env(key: &str) -> Result<Option<String>, &'static str> {
    env::var_os(key)
        .filter(|value| !value.is_empty())
        .map(|value| value.into_string().map_err(|_| "config.non_unicode_path"))
        .transpose()
}

pub fn user_directory() -> Result<String, &'static str> {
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
            return Ok(default_directory(&base, "prism-vesicle"));
        }
    }
    let home = env::home_dir().ok_or("config.home_unavailable")?;
    let home = home.to_str().ok_or("config.non_unicode_path")?;
    Ok(default_directory(home, ".config/prism-vesicle"))
}

pub fn provider_file() -> Result<String, &'static str> {
    match nonempty_env("VESICLE_PROVIDERS_FILE")? {
        Some(path) => Ok(path),
        None => Ok(default_directory(&user_directory()?, "providers.yaml")),
    }
}

pub(super) fn environment_file() -> Result<String, &'static str> {
    Ok(provider_sibling(&provider_file()?, ".env"))
}

fn provider_sibling(provider: &str, name: &str) -> String {
    default_directory(dirname(provider), name)
}

pub(super) fn user_file(name: &str, override_key: Option<&str>) -> Result<String, &'static str> {
    if let Some(key) = override_key
        && let Some(path) = nonempty_env(key)?
    {
        return Ok(path);
    }
    Ok(default_directory(&user_directory()?, name))
}

pub(super) fn mcp_file() -> Result<String, &'static str> {
    match nonempty_env("VESICLE_MCP_FILE")? {
        Some(path) => Ok(path),
        None => Ok(provider_sibling(&provider_file()?, "mcp.yaml")),
    }
}

// Only platform defaults are joined and normalized. Explicit directory
// overrides are returned as given and need not exist.
fn default_directory(base: &str, relative: &str) -> String {
    let joined = format!("{base}{MAIN_SEPARATOR}{relative}");
    let (root, tail) = joined.split_at(root_length(joined.as_bytes()));
    let rooted = root.bytes().any(is_separator);
    let mut parts = Vec::new();
    for part in tail.split(SEPARATORS) {
        match part {
            "" | "." => {}
            ".." if parts.last().is_some_and(|&part| part != "..") => {
                parts.pop();
            }
            ".." if rooted => {}
            _ => parts.push(part),
        }
    }
    let separator = MAIN_SEPARATOR.to_string();
    let mut output = if cfg!(windows) && root.len() > 2 && is_separator(root.as_bytes()[0]) {
        // Canonicalize both separators and repeated delimiters inside a UNC root.
        let share = root
            .split(SEPARATORS)
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>();
        format!("\\\\{}{separator}", share.join(&separator))
    } else {
        root.replace(SEPARATORS, &separator)
    };
    output.push_str(&parts.join(&separator));
    output
}

fn dirname(path: &str) -> &str {
    let bytes = path.as_bytes();
    let root = root_length(bytes);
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
fn root_length(path: &[u8]) -> usize {
    usize::from(path.first().copied().is_some_and(is_separator))
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn dotenv_follows_provider_path_for_drive_relative_override() {
        let provider = default_directory(r"X:config\..", "providers.yaml");
        assert_eq!(provider, r"X:providers.yaml");
        assert_eq!(provider_sibling(&provider, ".env"), r"X:\.env");
    }
}

#[cfg(windows)]
fn root_length(path: &[u8]) -> usize {
    let Some(&first) = path.first() else { return 0 };
    if is_separator(first) {
        // A complete UNC server and share form one root.
        if path.get(1).copied().is_some_and(is_separator)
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
