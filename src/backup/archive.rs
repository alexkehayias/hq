//! Minimal tar.gz writer for snapshots.
//!
//! We only need to write regular files, directories, and symlinks into a
//! standard ustar archive, then compress it with gzip. Keeping this local
//! avoids adding an archive crate to the dependency tree.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use anyhow::{Context, Result, bail};
use flate2::Compression;
use flate2::write::GzEncoder;
use sha2::{Digest, Sha256};

/// Build a `.tar.gz` at `archive_path` containing `db/vector.db` (read from
/// `snapshot_db_path`) plus the `workspace/` and `skills/` directories under
/// `storage_root` when they exist.
///
/// Returns the compressed size in bytes and the lowercase hex SHA-256 digest
/// of the archive bytes.
pub fn write_snapshot_archive(
    archive_path: &Path,
    storage_root: &Path,
    snapshot_db_path: &Path,
) -> Result<(u64, String)> {
    let file = File::create(archive_path)
        .with_context(|| format!("Failed to create archive {}", archive_path.display()))?;
    let hashing = HashingWriter::new(file);
    let gz = GzEncoder::new(hashing, Compression::default());
    let mut tar = TarWriter::new(gz);

    let db_meta = fs::metadata(snapshot_db_path)
        .with_context(|| format!("Failed to stat {}", snapshot_db_path.display()))?;
    tar.add_file(Path::new("db/vector.db"), snapshot_db_path, &db_meta)?;

    for dir_name in ["workspace", "skills"] {
        let dir_path = storage_root.join(dir_name);
        if dir_path.exists() {
            tar.add_dir_recursive(&dir_path, Path::new(dir_name))?;
        }
    }

    let gz = tar.finish()?;
    let hashing = gz.finish().context("Failed to finish gzip stream")?;
    let (file, size, digest) = hashing.finish();
    file.sync_all()
        .context("Failed to flush snapshot archive")?;
    Ok((size, hex(&digest)))
}

struct HashingWriter<W: Write> {
    inner: W,
    hasher: Sha256,
    bytes_written: u64,
}

impl<W: Write> HashingWriter<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
            bytes_written: 0,
        }
    }

    fn finish(self) -> (W, u64, [u8; 32]) {
        let digest: [u8; 32] = self.hasher.finalize().into();
        (self.inner, self.bytes_written, digest)
    }
}

impl<W: Write> Write for HashingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let written = self.inner.write(buf)?;
        self.hasher.update(&buf[..written]);
        self.bytes_written += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

struct TarWriter<W: Write> {
    inner: W,
}

impl<W: Write> TarWriter<W> {
    fn new(inner: W) -> Self {
        Self { inner }
    }

    fn finish(mut self) -> Result<W> {
        // Two zero blocks mark the end of a tar archive.
        self.inner
            .write_all(&[0u8; 1024])
            .context("Failed to write tar end-of-archive marker")?;
        self.inner.flush().context("Failed to flush tar stream")?;
        Ok(self.inner)
    }

    fn add_file(&mut self, archive_path: &Path, fs_path: &Path, meta: &fs::Metadata) -> Result<()> {
        let size = meta.len();
        self.write_header(
            archive_path,
            size,
            file_mode(meta),
            mtime_secs(meta),
            b'0',
            b"",
        )?;

        let file =
            File::open(fs_path).with_context(|| format!("Failed to open {}", fs_path.display()))?;
        let mut limited = file.take(size);
        let written = io::copy(&mut limited, &mut self.inner)
            .with_context(|| format!("Failed to archive {}", fs_path.display()))?;
        if written != size {
            bail!(
                "File changed size while archiving: {} (expected {size}, read {written})",
                fs_path.display()
            );
        }
        self.write_padding(written)
    }

    fn add_symlink(&mut self, archive_path: &Path, target: &Path, mtime: u64) -> Result<()> {
        let target = target
            .to_str()
            .context("Symlink target is not valid UTF-8")?;
        if target.len() > 100 {
            bail!(
                "Symlink target is too long for tar ({} bytes): {target}",
                target.len()
            );
        }
        self.write_header(archive_path, 0, 0o777, mtime, b'2', target.as_bytes())
    }

    fn add_dir_recursive(&mut self, fs_dir: &Path, archive_dir: &Path) -> Result<()> {
        let meta = fs::symlink_metadata(fs_dir)
            .with_context(|| format!("Failed to stat {}", fs_dir.display()))?;
        let dir_name = archive_dir
            .to_str()
            .context("Archive path is not valid UTF-8")?;
        let dir_archive = if dir_name.ends_with('/') {
            archive_dir.to_path_buf()
        } else {
            PathBuf::from(format!("{dir_name}/"))
        };
        self.write_header(
            &dir_archive,
            0,
            dir_mode(&meta),
            mtime_secs(&meta),
            b'5',
            b"",
        )?;

        let mut entries: Vec<fs::DirEntry> = fs::read_dir(fs_dir)
            .with_context(|| format!("Failed to read directory {}", fs_dir.display()))?
            .collect::<io::Result<_>>()?;
        entries.sort_by_key(|entry| entry.file_name());

        for entry in entries {
            let fs_path = entry.path();
            let child_archive = archive_dir.join(entry.file_name());
            let meta = fs::symlink_metadata(&fs_path)
                .with_context(|| format!("Failed to stat {}", fs_path.display()))?;
            let file_type = meta.file_type();
            if file_type.is_dir() {
                self.add_dir_recursive(&fs_path, &child_archive)?;
            } else if file_type.is_file() {
                self.add_file(&child_archive, &fs_path, &meta)?;
            } else if file_type.is_symlink() {
                let target = fs::read_link(&fs_path)
                    .with_context(|| format!("Failed to read symlink {}", fs_path.display()))?;
                self.add_symlink(&child_archive, &target, mtime_secs(&meta))?;
            } else {
                tracing::warn!("Skipping unsupported file type: {}", fs_path.display());
            }
        }
        Ok(())
    }

    fn write_header(
        &mut self,
        archive_path: &Path,
        size: u64,
        mode: u32,
        mtime: u64,
        typeflag: u8,
        linkname: &[u8],
    ) -> Result<()> {
        let path = archive_path
            .to_str()
            .context("Archive path is not valid UTF-8")?;
        let (name, prefix) = split_tar_path(path)?;

        let mut header = [0u8; 512];
        header[..name.len()].copy_from_slice(name.as_bytes());
        write_octal(&mut header[100..108], u64::from(mode), 7)?;
        write_octal(&mut header[108..116], 0, 7)?;
        write_octal(&mut header[116..124], 0, 7)?;
        write_octal(&mut header[124..136], size, 11)?;
        write_octal(&mut header[136..148], mtime, 11)?;
        header[148..156].fill(b' ');
        header[156] = typeflag;
        header[157..157 + linkname.len()].copy_from_slice(linkname);
        header[257..263].copy_from_slice(b"ustar\0");
        header[263..265].copy_from_slice(b"00");
        header[345..345 + prefix.len()].copy_from_slice(prefix.as_bytes());

        let checksum: u32 = header.iter().map(|&byte| u32::from(byte)).sum();
        let checksum_field = format!("{checksum:06o}\0 ");
        header[148..156].copy_from_slice(checksum_field.as_bytes());

        self.inner
            .write_all(&header)
            .context("Failed to write tar header")?;
        Ok(())
    }

    fn write_padding(&mut self, size: u64) -> Result<()> {
        let remainder = (size % 512) as usize;
        if remainder != 0 {
            let padding = [0u8; 512];
            self.inner
                .write_all(&padding[..512 - remainder])
                .context("Failed to write tar padding")?;
        }
        Ok(())
    }
}

/// Split a path into ustar `name` and `prefix` fields.
fn split_tar_path(path: &str) -> Result<(&str, &str)> {
    if path.len() <= 100 {
        return Ok((path, ""));
    }

    for (index, byte) in path.bytes().enumerate().rev() {
        if byte == b'/' {
            let prefix = &path[..index];
            let name = &path[index + 1..];
            if !name.is_empty() && name.len() <= 100 && prefix.len() <= 155 {
                return Ok((name, prefix));
            }
        }
    }

    bail!(
        "Archive path is too long for tar ({} bytes): {path}",
        path.len()
    );
}

fn write_octal(field: &mut [u8], value: u64, digits: usize) -> Result<()> {
    let max = (1u64 << (digits * 3)) - 1;
    if value > max {
        bail!("Value {value} does not fit in {digits} octal digits");
    }
    let encoded = format!("{value:0digits$o}");
    field[..digits].copy_from_slice(encoded.as_bytes());
    field[digits] = 0;
    Ok(())
}

fn mtime_secs(meta: &fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

#[cfg(unix)]
fn file_mode(meta: &fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o7777
}

#[cfg(not(unix))]
fn file_mode(_meta: &fs::Metadata) -> u32 {
    0o644
}

#[cfg(unix)]
fn dir_mode(meta: &fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o7777
}

#[cfg(not(unix))]
fn dir_mode(_meta: &fs::Metadata) -> u32 {
    0o755
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::read::GzDecoder;

    fn read_tar_gz(bytes: &[u8]) -> Vec<(String, u8, Vec<u8>)> {
        let mut decoder = GzDecoder::new(bytes);
        let mut tar = Vec::new();
        decoder.read_to_end(&mut tar).unwrap();

        let mut entries = Vec::new();
        let mut offset = 0;
        while offset + 512 <= tar.len() {
            let header = &tar[offset..offset + 512];
            if header.iter().all(|&byte| byte == 0) {
                break;
            }
            let name = field_str(&header[0..100]);
            let prefix = field_str(&header[345..500]);
            let full_name = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            let size = parse_octal(&header[124..136]);
            let typeflag = header[156];
            offset += 512;
            let data = if typeflag == b'0' {
                tar[offset..offset + size as usize].to_vec()
            } else {
                Vec::new()
            };
            offset += (size as usize).div_ceil(512) * 512;
            entries.push((full_name, typeflag, data));
        }
        entries
    }

    fn field_str(field: &[u8]) -> String {
        let end = field
            .iter()
            .position(|&byte| byte == 0)
            .unwrap_or(field.len());
        String::from_utf8_lossy(&field[..end]).into_owned()
    }

    fn parse_octal(field: &[u8]) -> u64 {
        let text = field_str(field);
        u64::from_str_radix(text.trim(), 8).unwrap()
    }

    #[test]
    fn writes_standard_tar_gz_with_db_workspace_and_skills() {
        let dir = tempfile::tempdir().unwrap();
        let storage = dir.path();
        let snapshot_db = storage.join("vector.db");
        fs::write(&snapshot_db, b"sqlite-bytes").unwrap();

        fs::create_dir_all(storage.join("workspace/session-1/nested")).unwrap();
        fs::write(storage.join("workspace/session-1/hello.txt"), b"hello").unwrap();
        fs::write(
            storage.join("workspace/session-1/nested/file.bin"),
            [1u8, 2, 3],
        )
        .unwrap();
        fs::create_dir_all(storage.join("skills/my-skill")).unwrap();
        fs::write(storage.join("skills/my-skill/SKILL.md"), b"skill docs").unwrap();

        let archive_path = storage.join("snapshot.tar.gz");
        let (size, digest) = write_snapshot_archive(&archive_path, storage, &snapshot_db).unwrap();

        let archive_bytes = fs::read(&archive_path).unwrap();
        assert_eq!(size, archive_bytes.len() as u64);
        assert_eq!(digest, hex(&Sha256::digest(&archive_bytes)));

        let entries = read_tar_gz(&archive_bytes);
        let names: Vec<&str> = entries.iter().map(|(name, _, _)| name.as_str()).collect();
        assert!(names.contains(&"db/vector.db"));
        assert!(names.contains(&"workspace/"));
        assert!(names.contains(&"workspace/session-1/"));
        assert!(names.contains(&"workspace/session-1/hello.txt"));
        assert!(names.contains(&"workspace/session-1/nested/file.bin"));
        assert!(names.contains(&"skills/"));
        assert!(names.contains(&"skills/my-skill/SKILL.md"));

        let db_entry = entries
            .iter()
            .find(|(name, _, _)| name == "db/vector.db")
            .unwrap();
        assert_eq!(db_entry.2, b"sqlite-bytes");
        let hello_entry = entries
            .iter()
            .find(|(name, _, _)| name == "workspace/session-1/hello.txt")
            .unwrap();
        assert_eq!(hello_entry.2, b"hello");
    }

    #[test]
    fn splits_long_paths_into_ustar_prefix() {
        let long = format!("workspace/{}/file.txt", "a".repeat(90));
        let (name, prefix) = split_tar_path(&long).unwrap();
        assert!(name.len() <= 100);
        assert!(prefix.len() <= 155);
        assert_eq!(format!("{prefix}/{name}"), long);
    }
}
