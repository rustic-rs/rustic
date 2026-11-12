//! Reading backup sources from files, using `--files-from-verbatim`
//! and `--files-from-raw`.
//!
//! The rules follow restic 0.19.1 (`cmd/restic/cmd_backup.go`, `internal/textfile`):
//!
//! - `--files-from-verbatim`: same decoding; lines are taken literally (one trailing `\r`
//!   removed), only empty lines are ignored.
//! - `--files-from-raw`: names separated by NUL bytes; the listing must end with a NUL and
//!   must not contain empty names.
//!
//! `-` as file name reads standard input, without text decoding.

use std::{
    fs,
    io::Read,
    path::Path,
};

use anyhow::{Result, anyhow, bail};

/// Read a listing given by `--files-from*`; `-` is standard input.
fn read_bytes(file: &Path) -> Result<(Vec<u8>, bool)> {
    if file == Path::new("-") {
        let mut buf = Vec::new();
        _ = std::io::stdin().read_to_end(&mut buf)?;
        Ok((buf, true))
    } else {
        Ok((
            fs::read(file).map_err(|err| anyhow!("{}: {err}", file.display()))?,
            false,
        ))
    }
}

/// Decode a text listing like restic's `textfile.Decode`: strip a UTF-8 BOM, decode UTF-16
/// with BOM. Standard input is not decoded.
fn decode_text(data: Vec<u8>, from_stdin: bool) -> Result<String> {
    if !from_stdin {
        if let Some(rest) = data.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
            return Ok(String::from_utf8(rest.to_vec())?);
        }
        let utf16 = |be: bool| -> Result<String> {
            let units: Vec<u16> = data[2..]
                .chunks(2)
                .map(|c| {
                    let pair = [c[0], *c.get(1).unwrap_or(&0)];
                    if be {
                        u16::from_be_bytes(pair)
                    } else {
                        u16::from_le_bytes(pair)
                    }
                })
                .collect();
            Ok(String::from_utf16(&units)?)
        };
        if data.starts_with(&[0xFF, 0xFE]) {
            return utf16(false);
        }
        if data.starts_with(&[0xFE, 0xFF]) {
            return utf16(true);
        }
    }
    Ok(String::from_utf8(data)?)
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
pub(crate) fn collect(verbatim: &[impl AsRef<Path>], raw: &[impl AsRef<Path>]) -> Result<Vec<String>> {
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
        let (data, stdin) = read_bytes(file.as_ref())?;
        out.extend(names_verbatim(&decode_text(data, stdin)?));
    }
    for file in raw {
        let (data, _) = read_bytes(file.as_ref())?;
        out.extend(names_raw(&data)?);
    }
    Ok(out)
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
        let mut bom = vec![0xEF, 0xBB, 0xBF];
        bom.extend(b"a\n");
        assert_eq!(decode_text(bom.clone(), false).unwrap(), "a\n");
        // stdin is not decoded
        assert!(decode_text(bom, true).unwrap().starts_with('\u{feff}'));
        let mut le = vec![0xFF, 0xFE];
        for u in "b\r\n".encode_utf16() {
            le.extend(u.to_le_bytes());
        }
        assert_eq!(decode_text(le, false).unwrap(), "b\r\n");
    }

}
