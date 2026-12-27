//! Fail-closed path identity and containment helpers.
//!
//! Paths used for the vault, derived data, caches, and explicit exports may be relative, missing, or
//! spelled through symlink aliases. Canonicalizing only an existing prefix loses the unresolved suffix;
//! comparing only lexical paths misses aliases. These helpers do both without creating anything.

use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use thiserror::Error;

use crate::path_error::{PathError, at};

#[derive(Debug, Error)]
pub enum Error {
    #[error("resolving current directory")]
    CurrentDir(#[source] io::Error),
    #[error("path {} escapes the filesystem root", .0.display())]
    EscapesRoot(PathBuf),
    #[error("could not resolve {} to an absolute path", .0.display())]
    NotAbsolute(PathBuf),
    #[error("cannot find an existing ancestor for {}", .0.display())]
    NoExistingAncestor(PathBuf),
    #[error(transparent)]
    Path(#[from] PathError),
}

type Result<T> = std::result::Result<T, Error>;

/// Resolve `path` from the process current directory, canonicalizing its nearest existing ancestor
/// and retaining every unresolved suffix component.
pub fn resolve(path: &Path) -> Result<PathBuf> {
    let cwd = std::env::current_dir().map_err(Error::CurrentDir)?;
    resolve_from(path, &cwd)
}

/// Testable form of [`resolve`] with an explicit current directory for relative paths.
pub fn resolve_from(path: &Path, cwd: &Path) -> Result<PathBuf> {
    let absolute = absolute_from(path, cwd)?;
    resolve_existing_ancestor(&absolute)
}

/// Lexically normalize an absolute or cwd-relative path without requiring it to exist.
pub fn absolute_from(path: &Path, cwd: &Path) -> Result<PathBuf> {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    };
    let mut clean = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::Prefix(prefix) => clean.push(prefix.as_os_str()),
            Component::RootDir => clean.push(Path::new(std::path::MAIN_SEPARATOR_STR)),
            Component::CurDir => {}
            Component::ParentDir => {
                if !clean.pop() {
                    return Err(Error::EscapesRoot(path.to_path_buf()));
                }
            }
            Component::Normal(part) => clean.push(part),
        }
    }
    if !clean.is_absolute() {
        return Err(Error::NotAbsolute(path.to_path_buf()));
    }
    Ok(clean)
}

/// Whether either resolved path is equal to or nested below the other.
pub fn overlap(a: &Path, b: &Path) -> Result<bool> {
    let a = resolve(a)?;
    let b = resolve(b)?;
    Ok(a.starts_with(&b) || b.starts_with(&a))
}

/// Whether `child` resolves to `parent` or a descendant of it.
pub fn at_or_within(child: &Path, parent: &Path) -> Result<bool> {
    Ok(resolve(child)?.starts_with(resolve(parent)?))
}

fn resolve_existing_ancestor(path: &Path) -> Result<PathBuf> {
    let mut probe = path.to_path_buf();
    let mut suffix: Vec<OsString> = Vec::new();
    loop {
        match fs::symlink_metadata(&probe) {
            Ok(_) => break,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let name = probe
                    .file_name()
                    .ok_or_else(|| Error::NoExistingAncestor(path.to_path_buf()))?;
                suffix.push(name.to_os_string());
                if !probe.pop() {
                    return Err(Error::NoExistingAncestor(path.to_path_buf()));
                }
            }
            Err(e) => return Err(at("inspecting", &probe)(e).into()),
        }
    }
    let mut resolved = probe.canonicalize().map_err(at("resolving", &probe))?;
    for part in suffix.into_iter().rev() {
        resolved.push(part);
    }
    absolute_from(&resolved, Path::new(std::path::MAIN_SEPARATOR_STR))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::testdir::TempDir;

    #[test]
    fn missing_suffix_and_dotdot_survive_resolution() {
        let dir = TempDir::new("path-safety-missing");
        let p = resolve_from(Path::new("a/new/../../vault/export"), dir.path()).unwrap();
        assert_eq!(p, dir.path().canonicalize().unwrap().join("vault/export"));
    }

    #[cfg(unix)]
    #[test]
    fn symlink_aliases_compare_by_target() {
        use std::os::unix::fs::symlink;

        let dir = TempDir::new("path-safety-alias");
        let real = dir.path().join("real");
        fs::create_dir(&real).unwrap();
        let alias = dir.path().join("alias");
        symlink(&real, &alias).unwrap();
        assert!(at_or_within(&alias.join("missing"), &real).unwrap());
        assert!(overlap(&alias, &real.join("child")).unwrap());
    }
}
