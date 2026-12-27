use std::io;
use std::path::{Path, PathBuf};

use thiserror::Error;

#[derive(Debug, Error)]
#[error("{action} {}", path.display())]
pub struct PathError {
    action: &'static str,
    path: PathBuf,
    source: io::Error,
}

pub fn at<P: AsRef<Path>>(action: &'static str, path: P) -> impl FnOnce(io::Error) -> PathError {
    move |source| PathError {
        action,
        path: path.as_ref().to_path_buf(),
        source,
    }
}
