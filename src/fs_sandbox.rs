//! The filesystem sandbox: every `fs` access in a program goes
//! through [`open_under_root`], the one seam between the interpreter
//! and the host filesystem.
//!
//! Containment model (see `docs/SECURITY.md` guarantee 4): the path
//! is lexically normalized and must stay under the configured root.
//! On Linux the open itself is race-free — the path is walked
//! component by component anchored to already-open directory fds
//! (`/proc/self/fd/<fd>/<name>`) with `O_NOFOLLOW` on every
//! component, so a symlink swapped in at any depth fails the open
//! instead of redirecting access. Other platforms keep a
//! canonicalize-then-open check (documented residual risk).

use std::path::{Component, Path, PathBuf};

use crate::diag::E0703;
use crate::runtime::Trap;
use crate::span::Span;

/// Failure channel for `open_under_root`: policy escapes trap (E0703);
/// ordinary I/O failures map to the `Err` variant of the program-level
/// `Result`, preserving the historical `read_file`/`write_file` contract.
#[derive(Debug)]
pub enum FsOpenError {
    Escape(Trap),
    Io(std::io::Error),
}

#[cfg(target_os = "linux")]
const O_NOFOLLOW: i32 = 0o0400000;

/// Collapse `.`/`..` lexically (no disk access). Relative inputs are
/// anchored at the current directory so prefix checks against an
/// absolute root stay meaningful.
fn lexical_normalize(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

#[cfg(target_os = "linux")]
fn is_loop_error(error: &std::io::Error) -> bool {
    // ELOOP (40 on Linux): a path component was a symlink and
    // O_NOFOLLOW refused to follow it.
    error.raw_os_error() == Some(40)
}

fn escape_trap(root: &Path, raw: &str, span: Span) -> Trap {
    Trap::new(
        E0703,
        format!("path `{raw}` escapes the filesystem root"),
        span,
    )
    .help(format!(
        "All filesystem access is confined to {}.",
        root.display()
    ))
}

/// Open `raw` under the filesystem root without a resolve-then-open
/// race. On Linux the path is walked component by component anchored
/// to already-open directory fds (via `/proc/self/fd/<fd>/<name>`),
/// with `O_NOFOLLOW` on every component: a symlink swapped in at any
/// depth — including one created after any conceptual check — fails
/// the open (`ELOOP`) instead of redirecting access, and is denied
/// as E0703. On Linux, any symlink component is denied, even one pointing back
/// inside the root. Other platforms keep the canonicalize-then-open
/// path (documented residual risk in docs/SECURITY.md).
pub fn open_under_root(
    root: &Path,
    raw: &str,
    span: Span,
    write: bool,
) -> Result<std::fs::File, FsOpenError> {
    #[cfg(target_os = "linux")]
    {
        open_under_root_linux(root, raw, span, write)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let resolved = self
            .resolve_fs_path(raw, span)
            .map_err(FsOpenError::Escape)?;
        if write && let Some(parent) = resolved.parent() {
            // Preserve the historical create-parents semantics the
            // old callers had before this refactor.
            std::fs::create_dir_all(parent).map_err(FsOpenError::Io)?;
        }
        let mut opts = std::fs::OpenOptions::new();
        if write {
            opts.write(true).create(true).truncate(true);
        } else {
            opts.read(true);
        }
        opts.open(&resolved).map_err(FsOpenError::Io)
    }
}

#[cfg(target_os = "linux")]
fn open_under_root_linux(
    root: &Path,
    raw: &str,
    span: Span,
    write: bool,
) -> Result<std::fs::File, FsOpenError> {
    use std::ffi::OsString;
    use std::io;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;

    let escape = || escape_trap(root, raw, span);

    let root_lexical = lexical_normalize(root);
    let candidate = Path::new(raw);
    let joined = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        root_lexical.join(candidate)
    };
    let normalized = lexical_normalize(&joined);
    let relative = normalized
        .strip_prefix(&root_lexical)
        .map_err(|_| FsOpenError::Escape(escape()))?;
    let parts: Vec<OsString> = relative
        .components()
        .map(|c| c.as_os_str().to_os_string())
        .collect();
    if parts.is_empty() {
        // The root itself: opening it as a file fails as a directory,
        // matching the historical read_to_string/fs::write errors.
        return Err(FsOpenError::Io(io::Error::from_raw_os_error(21)));
    }

    let root_canonical = root.canonicalize().map_err(FsOpenError::Io)?;
    let mut dir = std::fs::File::open(&root_canonical).map_err(FsOpenError::Io)?;
    if !dir.metadata().map(|m| m.is_dir()).unwrap_or(false) {
        return Err(FsOpenError::Io(io::Error::from_raw_os_error(20)));
    }

    let anchored = |dir_fd: i32, part: &std::ffi::OsStr| {
        let mut p = PathBuf::from(format!("/proc/self/fd/{dir_fd}"));
        p.push(part);
        p
    };

    for (index, part) in parts.iter().enumerate() {
        let is_last = index + 1 == parts.len();
        let path = anchored(dir.as_raw_fd(), part);
        if is_last {
            let mut opts = std::fs::OpenOptions::new();
            if write {
                opts.write(true).create(true).truncate(true);
            } else {
                opts.read(true);
            }
            opts.custom_flags(O_NOFOLLOW);
            return opts.open(&path).map_err(|e| {
                if is_loop_error(&e) {
                    FsOpenError::Escape(escape())
                } else {
                    FsOpenError::Io(e)
                }
            });
        }
        // O_NOFOLLOW alone (not with O_DIRECTORY, which masks ELOOP
        // as ENOTDIR): a symlink component fails ELOOP here; a
        // regular file opens but is rejected by the is_dir check.
        let mut dir_opts = std::fs::OpenOptions::new();
        dir_opts.read(true).custom_flags(O_NOFOLLOW);
        match dir_opts.open(&path) {
            Ok(opened) => {
                if !opened.metadata().map(|m| m.is_dir()).unwrap_or(false) {
                    return Err(FsOpenError::Io(io::Error::from_raw_os_error(20)));
                }
                dir = opened;
            }
            Err(e) if is_loop_error(&e) => {
                return Err(FsOpenError::Escape(escape()));
            }
            Err(e) if write && e.kind() == io::ErrorKind::NotFound => {
                match std::fs::create_dir(&path) {
                    Ok(()) => match dir_opts.open(&path) {
                        Ok(opened) => dir = opened,
                        Err(e2) if is_loop_error(&e2) => {
                            return Err(FsOpenError::Escape(escape()));
                        }
                        Err(e2) => return Err(FsOpenError::Io(e2)),
                    },
                    Err(create_err) => match dir_opts.open(&path) {
                        Ok(opened) => {
                            if !opened.metadata().map(|m| m.is_dir()).unwrap_or(false) {
                                return Err(FsOpenError::Io(io::Error::from_raw_os_error(20)));
                            }
                            dir = opened;
                        }
                        Err(e2) if is_loop_error(&e2) => {
                            return Err(FsOpenError::Escape(escape()));
                        }
                        Err(_) => return Err(FsOpenError::Io(create_err)),
                    },
                }
            }
            Err(e) => return Err(FsOpenError::Io(e)),
        }
    }
    unreachable!("parts is non-empty, so the loop always returns")
}

#[cfg(not(target_os = "linux"))]
fn resolve_fs_path(root: &Path, raw: &str, span: Span) -> Result<PathBuf, Trap> {
    let candidate = Path::new(raw);
    let joined = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        root.join(candidate)
    };
    // Lexical normalization: collapse `.`/`..` without touching the disk,
    // then require the result to stay under the canonical root.
    let normalized = lexical_normalize(&joined);
    let root_canonical = root.canonicalize().unwrap_or_else(|_| root.clone());
    // Resolve symlinks in whatever prefix exists: the full path when it
    // exists (an in-root symlink pointing outside must not leak), else
    // the parent directory (for files about to be created).
    let (check_against, resolved) = if normalized.exists() {
        (
            normalized
                .canonicalize()
                .unwrap_or_else(|_| normalized.clone()),
            true,
        )
    } else {
        match normalized.parent() {
            Some(parent) if parent.exists() => (
                parent
                    .canonicalize()
                    .unwrap_or_else(|_| parent.to_path_buf()),
                true,
            ),
            _ => (normalized.clone(), false),
        }
    };
    // When a real path was resolved, symlinks have already been chased,
    // so the canonical check alone decides. Only purely lexical paths
    // (nothing on disk yet) fall back to the lexical prefix check.
    let under_root = if resolved {
        check_against.starts_with(&root_canonical)
    } else {
        check_against.starts_with(&root_canonical) || normalized.starts_with(root)
    };
    if !under_root {
        return Err(escape_trap(root, raw, span));
    }
    Ok(normalized)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn temp_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "magilingua-fs-sandbox-{}-{tag}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn lexical_normalize_collapses_dot_and_dotdot() {
        assert_eq!(
            lexical_normalize(Path::new("/a/b/../c/./d")),
            PathBuf::from("/a/c/d")
        );
        assert_eq!(
            lexical_normalize(Path::new("/a/../../b")),
            PathBuf::from("/b")
        );
    }

    #[test]
    fn lexical_escape_is_denied_as_e0703() {
        let root = temp_root("escape");
        let err = open_under_root(&root, "../outside.txt", Span::point(0), false)
            .expect_err("lexical escape must be denied");
        match err {
            FsOpenError::Escape(trap) => assert_eq!(trap.code, E0703),
            FsOpenError::Io(e) => panic!("expected Escape, got Io: {e}"),
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn missing_read_is_io_not_escape() {
        let root = temp_root("missing");
        let err = open_under_root(&root, "missing.txt", Span::point(0), false)
            .expect_err("missing file must fail");
        match err {
            FsOpenError::Io(e) => assert_eq!(e.kind(), std::io::ErrorKind::NotFound),
            FsOpenError::Escape(trap) => panic!("expected Io, got Escape: {trap:?}"),
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn nested_write_creates_parents_inside_root() {
        let root = temp_root("nested");
        let mut file = open_under_root(&root, "a/b/out.txt", Span::point(0), true)
            .expect("nested write must open");
        file.write_all(b"deep").unwrap();
        drop(file);
        assert_eq!(
            std::fs::read_to_string(root.join("a/b/out.txt")).unwrap(),
            "deep"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
