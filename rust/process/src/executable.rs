use std::{
    env,
    ffi::{OsStr, OsString},
    io,
    path::{Path, PathBuf},
};

pub(crate) fn env_key_eq(key: &OsStr, name: &str) -> bool {
    if cfg!(windows) {
        key.to_str()
            .is_some_and(|key| key.eq_ignore_ascii_case(name))
    } else {
        key == name
    }
}

fn lookup<'a>(environment: &'a [(OsString, OsString)], name: &str) -> Option<&'a OsStr> {
    environment
        .iter()
        .rev()
        .find(|(key, _)| env_key_eq(key, name))
        .map(|(_, value)| value.as_os_str())
}

fn path_entries(environment: &[(OsString, OsString)]) -> impl Iterator<Item = PathBuf> + '_ {
    lookup(environment, "PATH")
        .into_iter()
        .flat_map(env::split_paths)
}

#[cfg(unix)]
pub(crate) fn resolve(
    root: &Path,
    name: &str,
    environment: &[(OsString, OsString)],
) -> io::Result<PathBuf> {
    use std::os::unix::fs::PermissionsExt;

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    require_spawn_with_cwd()?;

    let root = std::path::absolute(root)?;
    if name.contains('/') {
        return Ok(root.join(name));
    }
    path_entries(environment)
        .map(|dir| root.join(dir).join(name))
        .find(|path| {
            path.metadata().is_ok_and(|metadata| {
                metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
            })
        })
        .ok_or_else(|| io::ErrorKind::NotFound.into())
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn require_spawn_with_cwd() -> io::Result<()> {
    use std::{process::Command, sync::OnceLock};

    // Without the glibc chdir spawn action, std falls back to execvp even
    // for paths containing a slash. Check the host libc once without using PATH.
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    if !*SUPPORTED.get_or_init(|| {
        Command::new("/usr/bin/getconf")
            .arg("GNU_LIBC_VERSION")
            .env_clear()
            .output()
            .ok()
            .filter(|output| output.status.success())
            .and_then(|output| {
                let mut version = std::str::from_utf8(&output.stdout)
                    .ok()?
                    .trim()
                    .strip_prefix("glibc ")?
                    .split('.');
                Some((
                    version.next()?.parse::<u32>().ok()?,
                    version.next()?.parse::<u32>().ok()?,
                ))
            })
            .is_some_and(|version| version >= (2, 29))
    }) {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Structured argv on GNU/Linux requires glibc 2.29 or later and /usr/bin/getconf.",
        ));
    }
    Ok(())
}

#[cfg(windows)]
pub(crate) fn resolve(
    root: &Path,
    name: &str,
    environment: &[(OsString, OsString)],
) -> io::Result<PathBuf> {
    let root = std::path::absolute(root)?;
    let name = name.trim_end_matches(['.', ' ']);
    let path = Path::new(name);
    let file_name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
    let explicit = path.as_os_str() != file_name;
    let extensions = lookup(environment, "PATHEXT")
        .and_then(OsStr::to_str)
        .unwrap_or(".COM;.EXE;.BAT;.CMD");
    let directories = explicit
        .then(|| root.clone())
        .into_iter()
        .chain(path_entries(environment).filter(|_| !explicit));
    for dir in directories {
        let base = root.join(dir).join(path);
        if path.extension().is_none() {
            for extension in extensions
                .split(';')
                .filter_map(|extension| extension.trim().strip_prefix('.'))
            {
                if !extension.is_empty()
                    && extension.bytes().all(|byte| byte.is_ascii_alphanumeric())
                {
                    let candidate = base.with_extension(extension);
                    if candidate.is_file() {
                        return check_executable(&candidate);
                    }
                }
            }
        }
        if base.is_file() {
            return check_executable(&base);
        }
    }
    Err(io::ErrorKind::NotFound.into())
}

#[cfg(windows)]
fn check_executable(path: &Path) -> io::Result<PathBuf> {
    let resolved = path.canonicalize()?;
    // Check the final name as well as the chosen PATH entry. A link can
    // resolve to a batch file even when the command name has another suffix.
    for path in [path, resolved.as_path()] {
        let name = path
            .file_name()
            .and_then(OsStr::to_str)
            .ok_or(io::ErrorKind::InvalidInput)?;
        let normalized = Path::new(name.trim_end_matches(['.', ' ']));
        if normalized
            .extension()
            .and_then(OsStr::to_str)
            .is_some_and(|ext| ext.eq_ignore_ascii_case("bat") || ext.eq_ignore_ascii_case("cmd"))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Structured argv requires an executable. Invoke the interpreter explicitly for batch scripts.",
            ));
        }
    }
    Ok(resolved)
}
