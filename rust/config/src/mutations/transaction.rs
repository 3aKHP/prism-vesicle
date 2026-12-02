use std::{
    fs,
    path::{Path, PathBuf},
};

use crate::{
    ConfigError, Dotenv,
    files::{lock_directory, parent, publish_staged, read_for_edit, remove_text, stage_text},
};

pub(super) struct EditTarget {
    pub path: String,
    target: PathBuf,
    original: Option<String>,
    directory: PathBuf,
}

impl EditTarget {
    pub fn source(&self) -> Option<&str> {
        self.original.as_deref()
    }

    pub fn remove(&self) -> Result<(), ConfigError> {
        remove_text(&self.target, self.source().ok_or("config.changed")?)
    }

    fn stage(&self, candidate: &str, secret: bool) -> Result<tempfile::NamedTempFile, ConfigError> {
        stage_text(&self.target, &self.directory, candidate, secret)
    }

    fn publish(&self, staged: tempfile::NamedTempFile) -> Result<(), ConfigError> {
        publish_staged(&self.target, self.source(), staged)
    }
}

pub(super) struct EditTransaction {
    pub config: EditTarget,
    pub environment: EditTarget,
    _locks: Vec<fs::File>,
}

impl EditTransaction {
    pub fn open(path: String, env_path: String) -> Result<Self, ConfigError> {
        let config_parent = parent(Path::new(&path))?;
        let env_parent = parent(Path::new(&env_path))?;
        let config_directory = resolve_parent(config_parent)?;
        let env_directory = if config_parent == env_parent {
            config_directory.clone()
        } else {
            resolve_parent(env_parent)?
        };
        let mut config = target(path, config_directory)?;
        let mut environment = target(env_path, env_directory)?;
        if config.directory == environment.directory
            && same_file_name(&config.target, &environment.target)
        {
            return Err("config.overlapping_paths".into());
        }
        let mut directories = vec![config.directory.clone(), environment.directory.clone()];
        directories.sort();
        directories.dedup();
        let locks = directories
            .iter()
            .map(|directory| lock_directory(directory))
            .collect::<Result<_, _>>()?;
        config.original = read_for_edit(&config.target)?;
        environment.original = read_for_edit(&environment.target)?;
        Ok(Self {
            config,
            environment,
            _locks: locks,
        })
    }

    pub fn environment(&self) -> Result<Dotenv, ConfigError> {
        Dotenv::parse(self.environment.source().unwrap_or_default())
    }

    pub fn with_slots(&self, keys: &[&str]) -> String {
        let mut candidate = self.environment.source().unwrap_or_default().to_owned();
        let ending = if candidate
            .find('\n')
            .is_some_and(|index| candidate[..index].ends_with('\r'))
        {
            "\r\n"
        } else {
            "\n"
        };
        if !keys.is_empty()
            && !matches!(candidate.as_str(), "" | "\u{feff}")
            && !candidate.ends_with('\n')
        {
            candidate.push_str(ending);
        }
        for key in keys {
            candidate.push_str(key);
            candidate.push_str("=\"\"");
            candidate.push_str(ending);
        }
        candidate
    }

    pub fn publish(&self, config: &str, environment: Option<&str>) -> Result<(), ConfigError> {
        let config = self.config.stage(config, false)?;
        let Some(environment) = environment else {
            return self.config.publish(config);
        };
        let env_stage = self.environment.stage(environment, true)?;
        let rollback = self
            .environment
            .source()
            .map(|source| self.environment.stage(source, true))
            .transpose()?;
        if read_for_edit(&self.config.target)?.as_deref() != self.config.source() {
            return Err("config.changed".into());
        }
        self.environment.publish(env_stage)?;
        if let Err(error) = self.config.publish(config) {
            let target = &self.environment.target;
            let restored = match rollback {
                Some(staged) => publish_staged(target, Some(environment), staged),
                None => remove_text(target, environment),
            };
            return Err(if restored.is_ok() {
                error
            } else {
                "config.env_rollback_failed".into()
            });
        }
        Ok(())
    }
}

fn target(path: String, directory: PathBuf) -> Result<EditTarget, ConfigError> {
    let requested = Path::new(&path);
    let target = directory.join(requested.file_name().ok_or("config.invalid_path")?);
    Ok(EditTarget {
        path,
        target,
        original: None,
        directory,
    })
}

fn resolve_parent(directory: &Path) -> Result<PathBuf, ConfigError> {
    fs::create_dir_all(directory).map_err(|_| "config.create_directory_failed")?;
    directory
        .canonicalize()
        .map_err(|_| "config.read_failed".into())
}

fn same_file_name(a: &Path, b: &Path) -> bool {
    let (Some(a), Some(b)) = (a.file_name(), b.file_name()) else {
        return false;
    };
    if cfg!(windows) {
        a.to_string_lossy()
            .eq_ignore_ascii_case(&b.to_string_lossy())
    } else {
        a == b
    }
}
