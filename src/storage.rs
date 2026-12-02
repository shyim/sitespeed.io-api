use std::env;
use std::path::Path;
use std::time::SystemTime;

use anyhow::{Context, Result};
use aws_config::Region;
use aws_credential_types::Credentials;
use aws_sdk_s3::Client;
use aws_sdk_s3::primitives::ByteStream;
use bytes::Bytes;
use tokio::io::AsyncWriteExt;

#[derive(Debug, Clone)]
pub struct StorageConfig {
    pub service_url: String,
    pub access_key: String,
    pub secret_key: String,
    pub bucket_name: String,
    pub disable_payload_signing: bool,
}

impl StorageConfig {
    pub fn from_env() -> Self {
        let bucket_name = env::var("S3_BUCKET_NAME")
            .ok()
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "sitespeed-results".to_string());
        let disable_payload_signing = env::var("S3_DISABLE_PAYLOAD_SIGNING")
            .map(|v| v != "false")
            .unwrap_or(true);

        Self {
            service_url: env::var("S3_SERVICE_URL").unwrap_or_default(),
            access_key: env::var("S3_ACCESS_KEY").unwrap_or_default(),
            secret_key: env::var("S3_SECRET_KEY").unwrap_or_default(),
            bucket_name,
            disable_payload_signing,
        }
    }
}

pub struct StoredFile {
    pub data: Bytes,
    pub content_type: Option<String>,
    pub last_modified: Option<SystemTime>,
    pub etag: Option<String>,
}

#[derive(Clone)]
pub struct StorageService {
    client: Client,
    bucket_name: String,
    #[allow(dead_code)]
    disable_payload_signing: bool,
}

impl StorageService {
    pub async fn new() -> Result<Self> {
        Self::new_with_config(StorageConfig::from_env()).await
    }

    pub async fn new_with_config(cfg: StorageConfig) -> Result<Self> {
        let credentials = Credentials::new(
            cfg.access_key,
            cfg.secret_key,
            None,
            None,
            "sitespeed-static",
        );

        let shared = aws_config::defaults(aws_config::BehaviorVersion::latest())
            .region(Region::new("us-east-1"))
            .credentials_provider(credentials)
            .load()
            .await;

        let mut s3_builder = aws_sdk_s3::config::Builder::from(&shared)
            .force_path_style(true)
            .request_checksum_calculation(
                aws_sdk_s3::config::RequestChecksumCalculation::WhenRequired,
            )
            .response_checksum_validation(
                aws_sdk_s3::config::ResponseChecksumValidation::WhenRequired,
            );
        if !cfg.service_url.is_empty() {
            s3_builder = s3_builder.endpoint_url(cfg.service_url);
        }

        let client = Client::from_conf(s3_builder.build());

        Ok(Self {
            client,
            bucket_name: cfg.bucket_name,
            disable_payload_signing: cfg.disable_payload_signing,
        })
    }

    pub async fn upload_file(&self, key: &str, file_path: &Path) -> Result<()> {
        let data = tokio::fs::read(file_path)
            .await
            .with_context(|| format!("failed to read file {}", file_path.display()))?;

        self.upload_bytes(key, data).await
    }

    pub async fn upload_bytes(&self, key: &str, data: impl Into<Bytes>) -> Result<()> {
        let bytes: Bytes = data.into();
        let len = bytes.len() as i64;
        let body = ByteStream::from(bytes);

        self.client
            .put_object()
            .bucket(&self.bucket_name)
            .key(key)
            .content_length(len)
            .body(body)
            .send()
            .await
            .with_context(|| format!("upload {key}"))?;

        Ok(())
    }

    pub async fn download_file(&self, key: &str, destination_path: &Path) -> Result<()> {
        let resp = self
            .client
            .get_object()
            .bucket(&self.bucket_name)
            .key(key)
            .send()
            .await
            .with_context(|| format!("download {key}"))?;

        let mut stream = resp.body;
        let mut file = tokio::fs::File::create(destination_path)
            .await
            .with_context(|| format!("failed to create {}", destination_path.display()))?;

        while let Some(chunk) = stream
            .try_next()
            .await
            .with_context(|| format!("failed to read stream for {key}"))?
        {
            file.write_all(&chunk)
                .await
                .with_context(|| format!("failed to write {}", destination_path.display()))?;
        }

        file.flush().await?;
        Ok(())
    }

    pub async fn delete_file(&self, key: &str) -> Result<()> {
        self.client
            .delete_object()
            .bucket(&self.bucket_name)
            .key(key)
            .send()
            .await
            .with_context(|| format!("delete {key}"))?;

        Ok(())
    }

    pub async fn get_file(&self, key: &str) -> Result<StoredFile> {
        let resp = self
            .client
            .get_object()
            .bucket(&self.bucket_name)
            .key(key)
            .send()
            .await
            .with_context(|| format!("get {key}"))?;

        let content_type = resp.content_type().map(|s| s.to_string());
        let etag = resp.e_tag().map(|s| s.to_string());
        let last_modified = resp
            .last_modified()
            .and_then(|dt| SystemTime::try_from(*dt).ok());

        let collected = resp
            .body
            .collect()
            .await
            .with_context(|| format!("failed to read body for {key}"))?;

        Ok(StoredFile {
            data: collected.into_bytes(),
            content_type,
            last_modified,
            etag,
        })
    }
}
