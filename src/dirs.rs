//! Explicit XDG/macOS path resolution. Missing or relative roots are errors;
//! uhm never falls back to the current working directory.

use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    pub config_file: PathBuf,
    pub data_dir: PathBuf,
    pub cache_dir: PathBuf,
}

fn absolute_env(name: &str) -> Result<Option<PathBuf>, String> {
    let Some(value) = std::env::var_os(name) else {
        return Ok(None);
    };
    if value.is_empty() {
        return Ok(None);
    }
    let path = PathBuf::from(value);
    if !path.is_absolute() {
        return Err(format!("${} must be an absolute path", name));
    }
    Ok(Some(path))
}

fn home() -> Result<PathBuf, String> {
    absolute_env("HOME")?.ok_or_else(|| {
        "cannot resolve uhm directories: set HOME or the XDG_*_HOME variables".into()
    })
}

pub fn resolve() -> Result<Paths, String> {
    let home = home();
    let config_root = match absolute_env("XDG_CONFIG_HOME")? {
        Some(p) => p,
        None if cfg!(target_os = "macos") => home
            .as_ref()
            .map(|p| p.join("Library/Application Support"))
            .map_err(Clone::clone)?,
        None => home
            .as_ref()
            .map(|p| p.join(".config"))
            .map_err(Clone::clone)?,
    };
    let data_root = match absolute_env("XDG_DATA_HOME")? {
        Some(p) => p,
        None if cfg!(target_os = "macos") => home
            .as_ref()
            .map(|p| p.join("Library/Application Support"))
            .map_err(Clone::clone)?,
        None => home
            .as_ref()
            .map(|p| p.join(".local/share"))
            .map_err(Clone::clone)?,
    };
    let cache_root = match absolute_env("XDG_CACHE_HOME")? {
        Some(p) => p,
        None if cfg!(target_os = "macos") => home
            .as_ref()
            .map(|p| p.join("Library/Caches"))
            .map_err(Clone::clone)?,
        None => home
            .as_ref()
            .map(|p| p.join(".cache"))
            .map_err(Clone::clone)?,
    };
    Ok(Paths {
        config_file: config_root.join("uhm/config.yaml"),
        data_dir: data_root.join("uhm"),
        cache_dir: cache_root.join("uhm"),
    })
}

enum Occupant {
    Absent,
    Directory,
    Other,
}

/// Identify the object at a path with one metadata call. A concurrent
/// process can create the directory between two calls. Two calls can then
/// cause a false "not a directory" error. An error from the metadata call
/// counts as absent: the creation call that follows reports the true cause.
fn occupant(path: &Path) -> Occupant {
    match std::fs::metadata(path) {
        Ok(found) if found.is_dir() => Occupant::Directory,
        Ok(_) => Occupant::Other,
        Err(_) => Occupant::Absent,
    }
}

pub fn ensure_private_dir(path: &Path) -> Result<(), String> {
    // Record which ancestors are missing before creation so every directory
    // this call creates is durably linked into its parent. Creation by an
    // earlier call in the same process (first-run notice, history) is
    // therefore already linked when recovery capture runs.
    let mut created = Vec::new();
    let mut current = Some(path);
    while let Some(directory) = current {
        match occupant(directory) {
            Occupant::Directory => break,
            Occupant::Other => {
                return Err(format!(
                    "private directory path {} exists and is not a directory",
                    directory.display()
                ))
            }
            Occupant::Absent => {}
        }
        created.push(directory.to_path_buf());
        current = directory.parent();
    }
    std::fs::create_dir_all(path)
        .map_err(|e| format!("create private directory {}: {}", path.display(), e))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("set private permissions on {}: {}", path.display(), e))?;
    }
    sync_created_ancestry(&created)
}

/// Sync the parent of every directory a creation call just created, deepest
/// first, so a power failure cannot unlink a freshly created owned root
/// after a write above it was acknowledged.
fn sync_created_ancestry(created: &[PathBuf]) -> Result<(), String> {
    for directory in created.iter().rev() {
        let Some(parent) = directory.parent() else {
            continue;
        };
        std::fs::File::open(parent)
            .and_then(|file| file.sync_all())
            .map_err(|e| format!("sync directory {}: {}", parent.display(), e))?;
    }
    Ok(())
}

/// Create a directory and its missing ancestors privately. Unlike
/// `ensure_private_dir`, a directory that already exists — including one
/// reached through a symlink — keeps its permissions: privacy applies only
/// to what this call creates. Publication into a user-selected directory
/// uses this so an export never closes a directory the user shares.
pub fn create_private_new(path: &Path) -> Result<(), String> {
    match occupant(path) {
        Occupant::Directory => return Ok(()),
        Occupant::Other => {
            return Err(format!(
                "private directory path {} exists and is not a directory",
                path.display()
            ))
        }
        Occupant::Absent => {}
    }
    let mut missing = Vec::new();
    let mut current = path.to_path_buf();
    while !current.is_dir() {
        missing.push(current.clone());
        current = current
            .parent()
            .ok_or_else(|| format!("private directory {} has no parent", path.display()))?
            .to_path_buf();
    }
    for dir in missing.iter().rev() {
        match std::fs::create_dir(dir) {
            Ok(()) => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).map_err(
                        |e| format!("set private permissions on {}: {}", dir.display(), e),
                    )?;
                }
            }
            // Another caller created this level first, so this level keeps its permissions.
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists && dir.is_dir() => {}
            Err(error) => {
                return Err(format!(
                    "create private directory {}: {}",
                    dir.display(),
                    error
                ))
            }
        }
    }
    sync_created_ancestry(&missing)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::{Arc, Barrier};

    #[test]
    fn private_directories_are_mode_700() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("private");
        ensure_private_dir(&path).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
    }

    #[test]
    fn relative_roots_are_rejected() {
        let key = "XDG_CONFIG_HOME";
        let old = std::env::var_os(key);
        std::env::set_var(key, "relative");
        assert!(resolve().unwrap_err().contains("absolute"));
        match old {
            Some(v) => std::env::set_var(key, v),
            None => std::env::remove_var(key),
        }
    }

    #[test]
    fn a_file_at_the_target_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("occupied");
        std::fs::write(&path, "not a directory").unwrap();
        let expected = format!(
            "private directory path {} exists and is not a directory",
            path.display()
        );
        assert_eq!(ensure_private_dir(&path).unwrap_err(), expected);
        assert_eq!(create_private_new(&path).unwrap_err(), expected);
    }

    // Run one call from many threads that all start together. Return what
    // each caller reports.
    fn call_together(
        callers: usize,
        call: impl Fn() -> Result<(), String> + Send + Sync + 'static,
    ) -> Vec<Result<(), String>> {
        let call = Arc::new(call);
        let start = Arc::new(Barrier::new(callers));
        let workers: Vec<_> = (0..callers)
            .map(|_| {
                let call = call.clone();
                let start = start.clone();
                std::thread::spawn(move || {
                    start.wait();
                    call()
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|worker| worker.join().expect("a concurrent caller panicked"))
            .collect()
    }

    fn errors_from(results: Vec<Result<(), String>>) -> Vec<String> {
        results
            .into_iter()
            .filter_map(|result| result.err())
            .collect()
    }

    #[test]
    fn concurrent_callers_all_create_a_private_directory() {
        let root = tempfile::tempdir().unwrap();
        for round in 0..100 {
            let path = root.path().join(format!("private-{round}"));
            let errors = errors_from(call_together(16, move || ensure_private_dir(&path)));
            assert!(errors.is_empty(), "round {round}: {}", errors.join("; "));
        }
    }

    #[test]
    fn concurrent_callers_all_publish_into_one_new_directory() {
        let root = tempfile::tempdir().unwrap();
        for round in 0..100 {
            let path = root.path().join(format!("published-{round}"));
            let errors = errors_from(call_together(16, move || create_private_new(&path)));
            assert!(errors.is_empty(), "round {round}: {}", errors.join("; "));
        }
    }
}
