//! Reading backup sources from files, using `--files-from-verbatim`
//! and `--files-from-raw`.
//!
//! The formats are compatible with restic source lists:
//!
//! - `--files-from-verbatim`: UTF-8 or BOM-marked UTF-16. Lines are taken literally
//!   (one trailing `\r` removed), and only empty lines are ignored.
//! - `--files-from-raw`: names separated by NUL bytes; the listing must end with a NUL and
//!   must not contain empty names.
//!
//! `-` as the list file name reads standard input using the same format.

use std::{
    fs, io,
    io::Read,
    path::{self, Component, Path, PathBuf},
};

use anyhow::{Result, anyhow, bail};
use ignore::WalkBuilder;
use itertools::Itertools;
use log::warn;
use rustic_core::{
    BackupOptions, ErrorKind, LocalSource, LocalSourceSaveOptions, PathList, ReadSource,
    ReadSourceEntry, RusticError, RusticResult,
};

/// Read a listing given by `--files-from*`; `-` is standard input.
fn read_bytes(file: &Path) -> Result<Vec<u8>> {
    if file == Path::new("-") {
        let mut buf = Vec::new();
        _ = io::stdin().read_to_end(&mut buf)?;
        Ok(buf)
    } else {
        fs::read(file).map_err(|err| anyhow!("{}: {err}", file.display()))
    }
}

fn decode_text(data: &[u8]) -> Result<String> {
    type DecodeUnit = fn([u8; 2]) -> u16;
    let (data, decode_unit): (_, DecodeUnit) = if let Some(data) = data.strip_prefix(&[0xFF, 0xFE])
    {
        (data, u16::from_le_bytes)
    } else if let Some(data) = data.strip_prefix(&[0xFE, 0xFF]) {
        (data, u16::from_be_bytes)
    } else {
        return Ok(
            str::from_utf8(data.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(data))?.to_owned(),
        );
    };

    let (pairs, remainder) = data.as_chunks::<2>();
    if !remainder.is_empty() {
        bail!("source list ends with an incomplete UTF-16 code unit");
    }
    let units: Vec<_> = pairs.iter().copied().map(decode_unit).collect();
    Ok(String::from_utf16(&units)?)
}

/// Lines of `--files-from-verbatim`: literal, only empty lines removed.
pub(crate) fn names_verbatim(text: &str) -> Vec<String> {
    text.split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
}

/// Names of `--files-from-raw`: NUL separated, must end with NUL, no empty names.
pub(crate) fn names_raw(data: &[u8]) -> Result<Vec<String>> {
    if data.is_empty() {
        return Ok(Vec::new());
    }
    let Some(body) = data.strip_suffix(&[0]) else {
        bail!("--files-from-raw: trailing zero byte missing");
    };
    body.split(|&b| b == 0)
        .map(|name| {
            if name.is_empty() {
                bail!("--files-from-raw: empty filename in listing");
            }
            String::from_utf8(name.to_vec())
                .map_err(|_| anyhow!("--files-from-raw: file name is not valid UTF-8"))
        })
        .collect()
}

/// Read the newline-delimited lists, followed by the NUL-delimited lists.
pub(crate) fn collect(
    verbatim: &[impl AsRef<Path>],
    raw: &[impl AsRef<Path>],
) -> Result<Vec<String>> {
    if verbatim
        .iter()
        .map(AsRef::as_ref)
        .chain(raw.iter().map(AsRef::as_ref))
        .filter(|file| *file == Path::new("-"))
        .take(2)
        .count()
        > 1
    {
        bail!("standard input can only be used for one source list");
    }

    let mut out = Vec::new();
    for file in verbatim {
        out.extend(names_verbatim(&decode_text(&read_bytes(file.as_ref())?)?));
    }
    for file in raw {
        out.extend(names_raw(&read_bytes(file.as_ref())?)?);
    }
    Ok(out)
}

/// Normalize list paths without resolving the final component of a symlink.
fn normalize(path: &Path, absolute: bool) -> io::Result<PathBuf> {
    let path: PathBuf = path
        .strip_prefix("./")
        .ok()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(path)
        .components()
        .collect();
    if path.components().any(|c| c == Component::ParentDir) {
        return match (path.parent(), path.file_name()) {
            (Some(parent), Some(name)) => Ok(fs::canonicalize(parent)?.join(name)),
            _ => fs::canonicalize(path),
        };
    }
    if absolute {
        return path::absolute(path);
    }
    Ok(path)
}

pub(crate) fn checked_paths(source: &PathList) -> (Vec<(PathBuf, bool)>, u64) {
    let paths = source.paths();
    let absolute = paths
        .iter()
        .any(|p| p.has_root() || p.components().any(|c| c == Component::ParentDir));
    let mut errors = 0;
    let mut checked: Vec<_> = paths
        .iter()
        .filter_map(|path| {
            match normalize(path, absolute)
                .and_then(|path| Ok((path.symlink_metadata()?.is_symlink(), path)))
            {
                Ok((symlink, path)) => Some((path, symlink)),
                Err(err) => {
                    warn!("could not read source {}: {err}", path.display());
                    errors += 1;
                    None
                }
            }
        })
        .collect();
    checked.sort_unstable();
    checked.dedup_by(|(path, _), (other, _)| path == other);
    (checked, errors)
}

pub(crate) struct ListedSources {
    roots: Vec<ListedRoot>,
    save_opts: LocalSourceSaveOptions,
}

enum ListedRoot {
    Local(Box<LocalSource>),
    Symlink(PathBuf),
}

impl ListedSources {
    pub(crate) fn new(paths: &[(PathBuf, bool)], opts: &BackupOptions) -> RusticResult<Self> {
        let mut roots = Vec::new();
        for (symlink, paths) in &paths.iter().chunk_by(|(_, symlink)| *symlink) {
            if symlink {
                roots.extend(paths.map(|(path, _)| ListedRoot::Symlink(path.clone())));
            } else {
                let paths: Vec<_> = paths
                    .map(|(path, _)| {
                        // The walker treats a bare dash as stdin.
                        if path == Path::new("-") {
                            Path::new("./-")
                        } else {
                            path.as_path()
                        }
                    })
                    .collect();
                roots.push(ListedRoot::Local(Box::new(LocalSource::new(
                    opts.ignore_save_opts,
                    &opts.excludes,
                    &opts.ignore_filter_opts,
                    &paths,
                )?)));
            }
        }
        Ok(Self {
            roots,
            save_opts: opts.ignore_save_opts,
        })
    }
}

type LocalOpen = <LocalSource as ReadSource>::Open;

impl ReadSource for ListedSources {
    type Open = LocalOpen;
    type Iter = Box<dyn Iterator<Item = RusticResult<ReadSourceEntry<Self::Open>>> + Send>;

    fn size(&self) -> RusticResult<Option<u64>> {
        let mut size = 0;
        for root in &self.roots {
            if let ListedRoot::Local(source) = root {
                size += source.size()?.unwrap_or_default();
            }
        }
        Ok(Some(size))
    }

    fn entries(&self) -> Self::Iter {
        #[expect(
            clippy::needless_collect,
            reason = "The returned iterator owns its child iterators without borrowing self"
        )]
        let roots: Vec<Self::Iter> = self
            .roots
            .iter()
            .map(|root| -> Self::Iter {
                match root {
                    ListedRoot::Local(source) => Box::new(source.entries().map(|entry| {
                        entry.map(|mut entry| {
                            // Archive relative siblings under the same root after walking "./-".
                            if let Ok(path) = entry.path.strip_prefix(".")
                                && !path.as_os_str().is_empty()
                            {
                                entry.path = path.to_path_buf();
                            }
                            entry
                        })
                    })),
                    ListedRoot::Symlink(path) => {
                        let path = path.clone();
                        let save_opts = self.save_opts;
                        Box::new(std::iter::once_with(move || read_symlink(&path, save_opts)))
                    }
                }
            })
            .collect();
        Box::new(roots.into_iter().flatten())
    }
}

#[expect(
    clippy::literal_string_with_formatting_args,
    reason = "RusticError substitutes the attached path"
)]
fn read_symlink(
    path: &Path,
    save_opts: LocalSourceSaveOptions,
) -> RusticResult<ReadSourceEntry<LocalOpen>> {
    let error = || {
        RusticError::new(
            ErrorKind::InputOutput,
            "Failed to read listed symlink `{path}`.",
        )
        .attach_context("path", path.display().to_string())
    };
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let name = path.file_name().ok_or_else(error)?.to_owned();

    // The local walker follows symlink roots but preserves links encountered within a directory.
    let mut walk = WalkBuilder::new(parent);
    _ = walk
        .standard_filters(false)
        .min_depth(Some(1))
        .max_depth(Some(1))
        .filter_entry(move |entry| entry.file_name() == name && entry.path_is_symlink());
    let entry = walk
        .build()
        .find_map(std::result::Result::ok)
        .ok_or_else(error)?;
    let mut entry = save_opts.map_entry(entry).map_err(|err| {
        RusticError::with_source(
            ErrorKind::InputOutput,
            "Failed to map listed symlink `{path}`.",
            err,
        )
        .attach_context("path", path.display().to_string())
    })?;
    entry.path = path.to_path_buf();
    Ok(entry)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verbatim_lines() {
        let text = " a\n#b\n\nc\r\nlast\r";
        assert_eq!(names_verbatim(text), [" a", "#b", "c", "last"]);
    }

    #[test]
    fn raw_listing() {
        assert_eq!(names_raw(b"a\0b c\0").unwrap(), ["a", "b c"]);
        assert!(names_raw(b"").unwrap().is_empty());
        assert_eq!(
            names_raw(b"a\0b").unwrap_err().to_string(),
            "--files-from-raw: trailing zero byte missing"
        );
        assert_eq!(
            names_raw(b"a\0\0b\0").unwrap_err().to_string(),
            "--files-from-raw: empty filename in listing"
        );
    }

    #[test]
    fn decoding() {
        assert_eq!(decode_text(b"\xef\xbb\xbfa\n").unwrap(), "a\n");
        assert_eq!(decode_text(b"\xff\xfea\0\n\0").unwrap(), "a\n");
        assert_eq!(decode_text(b"\xfe\xff\0a\0\n").unwrap(), "a\n");
        assert!(decode_text(b"\xff\xfea").is_err());
        assert!(decode_text(b"\xfe\xff\0").is_err());
        assert!(decode_text(b"\xff\xfe\0\xd8").is_err());
    }
}
