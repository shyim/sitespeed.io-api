use std::fs::{self, File};
use std::io;
use std::path::Path;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use walkdir::WalkDir;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

/// Recursively zips the contents of `source` into the archive at `target`.
/// Directory entries end with `/` and regular files use Deflate compression.
pub fn zip_directory(source: &Path, target: &Path) -> Result<()> {
    let zip_file = File::create(target)
        .with_context(|| format!("failed to create zip file {}", target.display()))?;
    let mut archive = ZipWriter::new(zip_file);

    for entry in WalkDir::new(source) {
        let entry = entry.with_context(|| format!("failed to walk {}", source.display()))?;
        let path = entry.path();
        let rel = path
            .strip_prefix(source)
            .with_context(|| format!("failed to relativize {}", path.display()))?;

        // Skip the root directory itself.
        if rel.as_os_str().is_empty() {
            continue;
        }

        // Always use forward slashes per the ZIP specification.
        let mut name = rel
            .components()
            .map(|c| c.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");

        if name == "." || name == "./" || name.is_empty() {
            continue;
        }

        let mut options = SimpleFileOptions::default();
        if let Ok(meta) = entry.metadata()
            && let Ok(modified) = meta.modified()
        {
            let dt: DateTime<Utc> = modified.into();
            if let Ok(zip_dt) = zip::DateTime::try_from(dt.naive_utc()) {
                options = options.last_modified_time(zip_dt);
            }
        }

        if entry.file_type().is_dir() {
            if !name.ends_with('/') {
                name.push('/');
            }
            archive
                .add_directory(name, options)
                .context("failed to add directory to zip")?;
        } else if entry.file_type().is_file() {
            options = options.compression_method(CompressionMethod::Deflated);
            archive
                .start_file(name, options)
                .context("failed to start zip file entry")?;
            let mut file = fs::File::open(path)
                .with_context(|| format!("failed to open {}", path.display()))?;
            io::copy(&mut file, &mut archive)
                .with_context(|| format!("failed to copy {} into zip", path.display()))?;
        }
    }

    archive.finish().context("failed to finalize zip archive")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;
    use zip::ZipArchive;

    #[test]
    fn test_zip_directory() {
        let src_dir = TempDir::new().unwrap();
        fs::create_dir_all(src_dir.path().join("subdir")).unwrap();
        fs::write(src_dir.path().join("root.txt"), b"root file").unwrap();
        fs::write(
            src_dir.path().join("subdir").join("nested.txt"),
            b"nested file",
        )
        .unwrap();

        let out_dir = TempDir::new().unwrap();
        let zip_path = out_dir.path().join("output.zip");
        zip_directory(src_dir.path(), &zip_path).unwrap();

        let file = File::open(&zip_path).unwrap();
        let mut archive = ZipArchive::new(file).unwrap();
        let mut names: Vec<String> = (0..archive.len())
            .map(|i| archive.by_index(i).unwrap().name().unwrap().into_owned())
            .collect();
        names.sort();

        assert_eq!(names, vec!["root.txt", "subdir/", "subdir/nested.txt"]);
    }

    #[test]
    fn test_zip_directory_empty() {
        let src_dir = TempDir::new().unwrap();
        let out_dir = TempDir::new().unwrap();
        let zip_path = out_dir.path().join("empty.zip");

        zip_directory(src_dir.path(), &zip_path).unwrap();

        let file = File::open(&zip_path).unwrap();
        let archive = ZipArchive::new(file).unwrap();
        assert_eq!(archive.len(), 0);
    }
}
