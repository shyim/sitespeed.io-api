pub mod docker;
pub mod kubernetes;

use std::env;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use async_trait::async_trait;

use crate::models::ApiAnalyzeRequest;

pub const LABEL_APP: &str = "sitespeed-api";
pub const LABEL_ID: &str = "sitespeed-api-id";
pub const CONTAINER_OUTPUT_DIR: &str = "/sitespeed.io";

#[async_trait]
pub trait Runner: Send + Sync {
    async fn run_analysis(&self, id: &str, req: ApiAnalyzeRequest) -> Result<PathBuf>;
    async fn cleanup_orphaned(&self) -> Result<()>;
    async fn cleanup_stale_result_dirs(&self, max_age_minutes: u64);
    async fn close(&self) -> Result<()>;
}

pub fn build_sitespeed_args(req: &ApiAnalyzeRequest) -> Vec<String> {
    let mut args = vec![
        "--outputFolder".to_string(),
        CONTAINER_OUTPUT_DIR.to_string(),
        "--plugins.add".to_string(),
        "analysisstorer".to_string(),
        "--visualMetrics".to_string(),
        "--video".to_string(),
        "--viewPort".to_string(),
        "1920x1080".to_string(),
        "--browsertime.chrome.cleanUserDataDir=true".to_string(),
        "--browsertime.iterations".to_string(),
        "1".to_string(),
    ];
    if let Some(headers) = &req.headers {
        for (key, value) in headers {
            args.push("--browsertime.requestheader".to_string());
            args.push(format!("{key}:{value}"));
        }
    }
    args.extend(req.urls.iter().cloned());
    args
}

pub fn parse_analysis_timeout() -> Duration {
    let raw = env::var("ANALYSIS_TIMEOUT")
        .ok()
        .filter(|v| !v.is_empty())
        .or_else(|| env::var("DOCKER_TIMEOUT").ok().filter(|v| !v.is_empty()));

    if let Some(v) = raw
        && let Ok(d) = humantime::parse_duration(&v)
    {
        return d;
    }
    Duration::from_secs(300)
}

pub fn parse_max_concurrent() -> usize {
    env::var("MAX_CONCURRENT_ANALYSES")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(5)
}

pub fn configured_image() -> String {
    env::var("SITESPEED_IMAGE")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "sitespeedio/sitespeed.io:latest".to_string())
}

pub fn configured_result_base_dir() -> PathBuf {
    env::var("RESULT_BASE_DIR")
        .ok()
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp/sitespeed-results"))
}

pub fn cleanup_stale_result_dirs_in(base_dir: &Path, max_age_minutes: u64) {
    let entries = match fs::read_dir(base_dir) {
        Ok(e) => e,
        Err(err) => {
            tracing::error!("Failed to read result base dir: {err}");
            return;
        }
    };

    let max_age = Duration::from_secs(max_age_minutes * 60);
    let now = SystemTime::now();

    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let Ok(modified) = meta.modified() else {
            continue;
        };
        let Ok(age) = now.duration_since(modified) else {
            continue;
        };
        if age > max_age {
            let full_path = entry.path();
            if let Err(err) = fs::remove_dir_all(&full_path) {
                tracing::error!(
                    "Failed to clean up stale result dir {}: {err}",
                    full_path.display()
                );
            } else {
                tracing::info!(
                    "Cleaned up stale result dir ({}min old): {}",
                    age.as_secs() / 60,
                    full_path.display()
                );
            }
        }
    }
}

/// Safely extracts a tar stream into `dest_dir`, optionally stripping the first
/// path component (used for Docker's `CopyFromContainer`, which prefixes entries
/// with the copied directory name).
pub fn extract_tar_bytes<R: io::Read>(
    reader: R,
    dest_dir: &Path,
    strip_first_component: bool,
) -> Result<()> {
    let mut archive = tar::Archive::new(reader);
    let entries = archive.entries().context("failed to read tar entries")?;

    for entry in entries {
        let mut entry = entry.context("tar read error")?;
        let raw_path = entry.path().context("invalid tar entry path")?.into_owned();
        let raw_str = raw_path.to_string_lossy();

        let rel_str = if strip_first_component {
            match raw_str.find('/') {
                Some(i) => &raw_str[i + 1..],
                None => continue,
            }
        } else {
            raw_str.as_ref()
        };

        if rel_str.is_empty() || rel_str == "." {
            continue;
        }

        // Normalize and prevent path traversal.
        let mut clean_rel = PathBuf::new();
        let mut invalid = false;
        for comp in Path::new(rel_str).components() {
            match comp {
                Component::Normal(part) => clean_rel.push(part),
                Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    invalid = true;
                    break;
                }
            }
        }
        if invalid || clean_rel.as_os_str().is_empty() {
            continue;
        }

        let target = dest_dir.join(&clean_rel);
        let entry_type = entry.header().entry_type();

        if entry_type.is_dir() {
            fs::create_dir_all(&target)
                .with_context(|| format!("mkdir failed: {}", target.display()))?;
        } else if entry_type.is_file() {
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)
                    .with_context(|| format!("mkdir failed: {}", parent.display()))?;
            }
            let mut out = fs::File::create(&target)
                .with_context(|| format!("create file failed: {}", target.display()))?;
            io::copy(&mut entry, &mut out)
                .with_context(|| format!("write file failed: {}", target.display()))?;
        }
    }

    Ok(())
}
