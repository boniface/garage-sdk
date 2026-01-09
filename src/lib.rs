//! # Garage SDK
//!
//! A production-ready SDK for uploading files to Garage S3-compatible storage.
//!
//! ## Features
//!
//! - Upload files from local paths, URLs, or raw bytes
//! - Automatic content-type detection
//! - Configurable key prefixes and file naming
//! - Proper error handling with detailed error types
//! - Builder pattern for flexible configuration
//!
//! ## Example
//!
//! ```rust,no_run
//! use garage_sdk::{GarageUploader, UploaderConfig};
//!
//! #[tokio::main]
//! async fn main() -> Result<(), garage_sdk::Error> {
//!     let config = UploaderConfig::builder()
//!         .endpoint("https://s3.example.com")
//!         .bucket("my-bucket")
//!         .public_base_url("https://cdn.example.com")
//!         .credentials("access_key", "secret_key")
//!         .build()?;
//!
//!     let uploader = GarageUploader::new(config)?;
//!
//!     let result = uploader.upload_from_path("./image.png").await?;
//!     println!("Uploaded to: {}", result.public_url);
//!
//!     Ok(())
//! }
//! ```

use aws_config::BehaviorVersion;
use aws_credential_types::Credentials;
use aws_sdk_s3::{primitives::ByteStream, Client};
use aws_types::region::Region;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::time::Duration;
use thiserror::Error;
use tracing::{debug, instrument, warn};
use url::Url;
use uuid::Uuid;

// ============================================================================
// Error Types
// ============================================================================

/// All possible errors that can occur when using the Garage SDK.
#[derive(Error, Debug)]
pub enum Error {
    /// Configuration is invalid or incomplete.
    #[error("Configuration error: {message}")]
    Config { message: String },

    /// Failed to parse or validate a URL.
    #[error("Invalid URL '{url}': {reason}")]
    InvalidUrl { url: String, reason: String },

    /// Failed to read a local file.
    #[error("Failed to read file '{path}': {source}")]
    FileRead {
        path: String,
        #[source]
        source: std::io::Error,
    },

    /// Failed to download content from a URL.
    #[error("Failed to download from '{url}': {reason}")]
    Download { url: String, reason: String },

    /// HTTP request failed.
    #[error("HTTP error: {0}")]
    Http(#[from] reqwest::Error),

    /// S3 operation failed.
    #[error("S3 operation failed: {operation} - {reason}")]
    S3Operation { operation: String, reason: String },

    /// Content type could not be determined.
    #[error("Could not determine content type for '{filename}'")]
    UnknownContentType { filename: String },

    /// Invalid file path provided.
    #[error("Invalid file path: {reason}")]
    InvalidPath { reason: String },
}

/// Result type alias for Garage SDK operations.
pub type Result<T> = std::result::Result<T, Error>;

// ============================================================================
// Configuration
// ============================================================================

/// Configuration for the Garage uploader.
///
/// Use [`UploaderConfigBuilder`] to construct this.
#[derive(Clone, Debug)]
pub struct UploaderConfig {
    /// S3-compatible endpoint URL (e.g., "https://s3.example.com")
    pub endpoint: String,

    /// S3 region (e.g., "garage" or "us-east-1")
    pub region: String,

    /// Target bucket name
    pub bucket: String,

    /// Public CDN base URL for constructing public URLs
    pub public_base_url: String,

    /// Optional prefix for all uploaded keys (e.g., "uploads/")
    pub key_prefix: Option<String>,

    /// AWS/Garage access key ID
    pub access_key_id: String,

    /// AWS/Garage secret access key
    pub secret_access_key: String,

    /// HTTP client timeout for downloads
    pub download_timeout: Duration,

    /// Maximum file size in bytes (default: 100MB)
    pub max_file_size: u64,
}

impl UploaderConfig {
    /// Create a new configuration builder.
    pub fn builder() -> UploaderConfigBuilder {
        UploaderConfigBuilder::default()
    }

    /// Validate the configuration.
    fn validate(&self) -> Result<()> {
        if self.endpoint.is_empty() {
            return Err(Error::Config {
                message: "endpoint is required".into(),
            });
        }

        Url::parse(&self.endpoint).map_err(|e| Error::Config {
            message: format!("invalid endpoint URL: {}", e),
        })?;

        if self.bucket.is_empty() {
            return Err(Error::Config {
                message: "bucket is required".into(),
            });
        }

        if self.public_base_url.is_empty() {
            return Err(Error::Config {
                message: "public_base_url is required".into(),
            });
        }

        Url::parse(&self.public_base_url).map_err(|e| Error::Config {
            message: format!("invalid public_base_url: {}", e),
        })?;

        if self.access_key_id.is_empty() {
            return Err(Error::Config {
                message: "access_key_id is required".into(),
            });
        }

        if self.secret_access_key.is_empty() {
            return Err(Error::Config {
                message: "secret_access_key is required".into(),
            });
        }

        Ok(())
    }

    /// Create a configuration from environment variables.
    ///
    /// Reads the following environment variables:
    /// - `GARAGE_ENDPOINT` or `S3_ENDPOINT`
    /// - `GARAGE_REGION` or `S3_REGION` (optional, defaults to "garage")
    /// - `GARAGE_BUCKET` or `S3_BUCKET`
    /// - `GARAGE_PUBLIC_URL` or `S3_PUBLIC_URL`
    /// - `GARAGE_KEY_PREFIX` or `S3_KEY_PREFIX` (optional)
    /// - `AWS_ACCESS_KEY_ID`
    /// - `AWS_SECRET_ACCESS_KEY`
    pub fn from_env() -> Result<Self> {
        fn get_env(primary: &str, fallback: &str) -> Option<String> {
            std::env::var(primary)
                .ok()
                .or_else(|| std::env::var(fallback).ok())
        }

        fn require_env(primary: &str, fallback: &str) -> Result<String> {
            get_env(primary, fallback).ok_or_else(|| Error::Config {
                message: format!("missing environment variable {} or {}", primary, fallback),
            })
        }

        let config = UploaderConfig {
            endpoint: require_env("GARAGE_ENDPOINT", "S3_ENDPOINT")?,
            region: get_env("GARAGE_REGION", "S3_REGION").unwrap_or_else(|| "garage".to_string()),
            bucket: require_env("GARAGE_BUCKET", "S3_BUCKET")?,
            public_base_url: require_env("GARAGE_PUBLIC_URL", "S3_PUBLIC_URL")?,
            key_prefix: get_env("GARAGE_KEY_PREFIX", "S3_KEY_PREFIX"),
            access_key_id: std::env::var("AWS_ACCESS_KEY_ID").map_err(|_| Error::Config {
                message: "missing environment variable AWS_ACCESS_KEY_ID".into(),
            })?,
            secret_access_key: std::env::var("AWS_SECRET_ACCESS_KEY").map_err(|_| Error::Config {
                message: "missing environment variable AWS_SECRET_ACCESS_KEY".into(),
            })?,
            download_timeout: Duration::from_secs(30),
            max_file_size: 100 * 1024 * 1024,
        };

        config.validate()?;
        Ok(config)
    }
}

/// Builder for [`UploaderConfig`].
#[derive(Default)]
pub struct UploaderConfigBuilder {
    endpoint: Option<String>,
    region: Option<String>,
    bucket: Option<String>,
    public_base_url: Option<String>,
    key_prefix: Option<String>,
    access_key_id: Option<String>,
    secret_access_key: Option<String>,
    download_timeout: Option<Duration>,
    max_file_size: Option<u64>,
}

impl UploaderConfigBuilder {
    /// Set the S3-compatible endpoint URL.
    pub fn endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.endpoint = Some(endpoint.into());
        self
    }

    /// Set the S3 region. Defaults to "garage".
    pub fn region(mut self, region: impl Into<String>) -> Self {
        self.region = Some(region.into());
        self
    }

    /// Set the target bucket name.
    pub fn bucket(mut self, bucket: impl Into<String>) -> Self {
        self.bucket = Some(bucket.into());
        self
    }

    /// Set the public CDN base URL for constructing public URLs.
    pub fn public_base_url(mut self, url: impl Into<String>) -> Self {
        self.public_base_url = Some(url.into());
        self
    }

    /// Set an optional key prefix for all uploaded files.
    pub fn key_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.key_prefix = Some(prefix.into());
        self
    }

    /// Set the AWS/Garage credentials.
    pub fn credentials(
        mut self,
        access_key_id: impl Into<String>,
        secret_access_key: impl Into<String>,
    ) -> Self {
        self.access_key_id = Some(access_key_id.into());
        self.secret_access_key = Some(secret_access_key.into());
        self
    }

    /// Set the download timeout. Defaults to 30 seconds.
    pub fn download_timeout(mut self, timeout: Duration) -> Self {
        self.download_timeout = Some(timeout);
        self
    }

    /// Set the maximum file size in bytes. Defaults to 100MB.
    pub fn max_file_size(mut self, size: u64) -> Self {
        self.max_file_size = Some(size);
        self
    }

    /// Build the configuration.
    pub fn build(self) -> Result<UploaderConfig> {
        let config = UploaderConfig {
            endpoint: self.endpoint.ok_or_else(|| Error::Config {
                message: "endpoint is required".into(),
            })?,
            region: self.region.unwrap_or_else(|| "garage".to_string()),
            bucket: self.bucket.ok_or_else(|| Error::Config {
                message: "bucket is required".into(),
            })?,
            public_base_url: self.public_base_url.ok_or_else(|| Error::Config {
                message: "public_base_url is required".into(),
            })?,
            key_prefix: self.key_prefix,
            access_key_id: self.access_key_id.ok_or_else(|| Error::Config {
                message: "credentials are required".into(),
            })?,
            secret_access_key: self.secret_access_key.ok_or_else(|| Error::Config {
                message: "credentials are required".into(),
            })?,
            download_timeout: self.download_timeout.unwrap_or(Duration::from_secs(30)),
            max_file_size: self.max_file_size.unwrap_or(100 * 1024 * 1024), // 100MB
        };

        config.validate()?;
        Ok(config)
    }
}

// ============================================================================
// Upload Result
// ============================================================================

/// Result of a successful upload operation.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UploadResult {
    /// The bucket where the file was uploaded.
    pub bucket: String,

    /// The object key in the bucket.
    pub key: String,

    /// The public URL to access the file.
    pub public_url: String,

    /// The ETag returned by S3 (usually the MD5 hash).
    pub etag: Option<String>,

    /// The content type of the uploaded file.
    pub content_type: String,

    /// The size of the uploaded file in bytes.
    pub size: u64,
}

// ============================================================================
// Uploader
// ============================================================================

/// The main uploader client for Garage S3-compatible storage.
///
/// This is the primary interface for uploading files. It is cheap to clone
/// and can be shared across tasks.
#[derive(Clone)]
pub struct GarageUploader {
    config: UploaderConfig,
    s3: Client,
    http: reqwest::Client,
}

impl GarageUploader {
    /// Create a new uploader with the given configuration.
    ///
    /// # Errors
    ///
    /// Returns an error if the configuration is invalid or the S3 client
    /// cannot be initialized.
    pub fn new(config: UploaderConfig) -> Result<Self> {
        config.validate()?;

        let credentials = Credentials::new(
            &config.access_key_id,
            &config.secret_access_key,
            None,
            None,
            "garage-sdk",
        );

        let s3_config = aws_sdk_s3::config::Builder::new()
            .endpoint_url(&config.endpoint)
            .force_path_style(true)
            .region(Region::new(config.region.clone()))
            .credentials_provider(credentials)
            .behavior_version(BehaviorVersion::latest())
            .build();

        let http = reqwest::Client::builder()
            .timeout(config.download_timeout)
            .user_agent("garage-sdk/0.1.0")
            .build()
            .map_err(|e| Error::Config {
                message: format!("failed to create HTTP client: {}", e),
            })?;

        Ok(Self {
            config,
            s3: Client::from_conf(s3_config),
            http,
        })
    }

    /// Upload a file from a local path.
    ///
    /// # Arguments
    ///
    /// * `path` - Path to the local file to upload.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The file cannot be read
    /// - The file exceeds the maximum size limit
    /// - The S3 upload fails
    #[instrument(skip(self), fields(path = %path.as_ref().display()))]
    pub async fn upload_from_path(&self, path: impl AsRef<Path>) -> Result<UploadResult> {
        let path = path.as_ref();

        // Validate path exists and is a file
        let metadata = tokio::fs::metadata(path).await.map_err(|e| Error::FileRead {
            path: path.display().to_string(),
            source: e,
        })?;

        if !metadata.is_file() {
            return Err(Error::InvalidPath {
                reason: "path is not a file".into(),
            });
        }

        let size = metadata.len();
        if size > self.config.max_file_size {
            return Err(Error::Config {
                message: format!(
                    "file size {} exceeds maximum {}",
                    size, self.config.max_file_size
                ),
            });
        }

        // Extract filename and extension
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| Error::InvalidPath {
                reason: "could not extract filename".into(),
            })?;

        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("bin");

        let content_type = mime_guess::from_path(path)
            .first_or_octet_stream()
            .to_string();

        debug!(
            file_name = %file_name,
            content_type = %content_type,
            size = size,
            "uploading file from path"
        );

        let body = ByteStream::from_path(path).await.map_err(|e| Error::FileRead {
            path: path.display().to_string(),
            source: std::io::Error::new(std::io::ErrorKind::Other, e.to_string()),
        })?;

        let key = self.generate_key(ext);
        self.upload_to_s3(&key, body, &content_type, size).await
    }

    /// Upload content from a URL by downloading it first.
    ///
    /// The content is downloaded to memory before uploading to S3.
    /// For large files, consider downloading to disk first and using
    /// [`upload_from_path`](Self::upload_from_path).
    ///
    /// # Arguments
    ///
    /// * `url` - The URL to download and upload.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The URL is invalid
    /// - The download fails
    /// - The content exceeds the maximum size limit
    /// - The S3 upload fails
    #[instrument(skip(self), fields(url = %url))]
    pub async fn upload_from_url(&self, url: &str) -> Result<UploadResult> {
        let parsed_url = Url::parse(url).map_err(|e| Error::InvalidUrl {
            url: url.to_string(),
            reason: e.to_string(),
        })?;

        // Validate scheme
        match parsed_url.scheme() {
            "http" | "https" => {}
            scheme => {
                return Err(Error::InvalidUrl {
                    url: url.to_string(),
                    reason: format!("unsupported scheme '{}', expected http or https", scheme),
                });
            }
        }

        debug!(url = %url, "downloading content from URL");

        let response = self
            .http
            .get(parsed_url.clone())
            .send()
            .await
            .map_err(|e| Error::Download {
                url: url.to_string(),
                reason: e.to_string(),
            })?;

        if !response.status().is_success() {
            return Err(Error::Download {
                url: url.to_string(),
                reason: format!("HTTP {}", response.status()),
            });
        }

        // Check content-length if available
        if let Some(content_length) = response.content_length() {
            if content_length > self.config.max_file_size {
                return Err(Error::Config {
                    message: format!(
                        "content size {} exceeds maximum {}",
                        content_length, self.config.max_file_size
                    ),
                });
            }
        }

        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.split(';').next().unwrap_or(s).trim().to_string())
            .unwrap_or_else(|| "application/octet-stream".to_string());

        // Try to derive extension from URL path or content-type
        let ext = parsed_url
            .path_segments()
            .and_then(|mut segments| segments.next_back())
            .and_then(|name| Path::new(name).extension().and_then(|e| e.to_str()))
            .or_else(|| {
                mime_guess::get_mime_extensions_str(&content_type)
                    .and_then(|arr| arr.first().copied())
            })
            .unwrap_or("bin");

        let bytes = response.bytes().await.map_err(|e| Error::Download {
            url: url.to_string(),
            reason: format!("failed to read response body: {}", e),
        })?;

        let size = bytes.len() as u64;

        if size > self.config.max_file_size {
            return Err(Error::Config {
                message: format!(
                    "downloaded content size {} exceeds maximum {}",
                    size, self.config.max_file_size
                ),
            });
        }

        debug!(
            content_type = %content_type,
            size = size,
            ext = %ext,
            "downloaded content, uploading to S3"
        );

        let body = ByteStream::from(bytes);
        let key = self.generate_key(ext);
        self.upload_to_s3(&key, body, &content_type, size).await
    }

    /// Upload raw bytes directly.
    ///
    /// # Arguments
    ///
    /// * `bytes` - The raw bytes to upload.
    /// * `content_type` - The MIME type of the content.
    /// * `extension` - Optional file extension for the generated key.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The content exceeds the maximum size limit
    /// - The S3 upload fails
    #[instrument(skip(self, bytes), fields(content_type = %content_type))]
    pub async fn upload_bytes(
        &self,
        bytes: impl Into<Vec<u8>>,
        content_type: &str,
        extension: Option<&str>,
    ) -> Result<UploadResult> {
        let bytes = bytes.into();
        let size = bytes.len() as u64;

        if size > self.config.max_file_size {
            return Err(Error::Config {
                message: format!(
                    "content size {} exceeds maximum {}",
                    size, self.config.max_file_size
                ),
            });
        }

        let ext = extension
            .or_else(|| {
                mime_guess::get_mime_extensions_str(content_type)
                    .and_then(|arr| arr.first().copied())
            })
            .unwrap_or("bin");

        debug!(size = size, content_type = %content_type, ext = %ext, "uploading bytes");

        let body = ByteStream::from(bytes);
        let key = self.generate_key(ext);
        self.upload_to_s3(&key, body, content_type, size).await
    }

    /// Generate a unique key for the uploaded file.
    fn generate_key(&self, extension: &str) -> String {
        let ext = extension.trim_start_matches('.');
        let id = Uuid::new_v4();

        match &self.config.key_prefix {
            Some(prefix) => {
                let prefix = prefix.trim().trim_matches('/');
                if prefix.is_empty() {
                    format!("{}.{}", id, ext)
                } else {
                    format!("{}/{}.{}", prefix, id, ext)
                }
            }
            None => format!("{}.{}", id, ext),
        }
    }

    /// Upload content to S3.
    async fn upload_to_s3(
        &self,
        key: &str,
        body: ByteStream,
        content_type: &str,
        size: u64,
    ) -> Result<UploadResult> {
        let result = self
            .s3
            .put_object()
            .bucket(&self.config.bucket)
            .key(key)
            .content_type(content_type)
            .body(body)
            .send()
            .await
            .map_err(|e| {
                warn!(error = %e, key = %key, "S3 put_object failed");
                Error::S3Operation {
                    operation: "put_object".into(),
                    reason: e.to_string(),
                }
            })?;

        let public_url = format!(
            "{}/{}",
            self.config.public_base_url.trim_end_matches('/'),
            key
        );

        debug!(key = %key, public_url = %public_url, "upload complete");

        Ok(UploadResult {
            bucket: self.config.bucket.clone(),
            key: key.to_string(),
            public_url,
            etag: result.e_tag().map(|s| s.trim_matches('"').to_string()),
            content_type: content_type.to_string(),
            size,
        })
    }

    /// Get a reference to the configuration.
    pub fn config(&self) -> &UploaderConfig {
        &self.config
    }
}

// ============================================================================
// Re-exports for convenience
// ============================================================================

pub use aws_sdk_s3;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_config_builder_validates_required_fields() {
        let result = UploaderConfigBuilder::default().build();
        assert!(result.is_err());

        let result = UploaderConfigBuilder::default()
            .endpoint("https://s3.example.com")
            .build();
        assert!(result.is_err());
    }

    #[test]
    fn test_config_builder_creates_valid_config() {
        let config = UploaderConfigBuilder::default()
            .endpoint("https://s3.example.com")
            .bucket("test-bucket")
            .public_base_url("https://cdn.example.com")
            .credentials("access_key", "secret_key")
            .key_prefix("uploads")
            .build()
            .unwrap();

        assert_eq!(config.endpoint, "https://s3.example.com");
        assert_eq!(config.bucket, "test-bucket");
        assert_eq!(config.region, "garage");
        assert_eq!(config.key_prefix, Some("uploads".to_string()));
    }

    #[test]
    fn test_config_validates_urls() {
        let result = UploaderConfigBuilder::default()
            .endpoint("not-a-url")
            .bucket("test")
            .public_base_url("https://cdn.example.com")
            .credentials("key", "secret")
            .build();

        assert!(result.is_err());
    }

    #[test]
    fn test_generate_key_with_prefix() {
        let config = UploaderConfigBuilder::default()
            .endpoint("https://s3.example.com")
            .bucket("test-bucket")
            .public_base_url("https://cdn.example.com")
            .credentials("access_key", "secret_key")
            .key_prefix("uploads")
            .build()
            .unwrap();

        let uploader = GarageUploader::new(config).unwrap();
        let key = uploader.generate_key("png");
        assert!(key.starts_with("uploads/"));
        assert!(key.ends_with(".png"));
    }

    #[test]
    fn test_generate_key_without_prefix() {
        let config = UploaderConfigBuilder::default()
            .endpoint("https://s3.example.com")
            .bucket("test-bucket")
            .public_base_url("https://cdn.example.com")
            .credentials("access_key", "secret_key")
            .build()
            .unwrap();

        let uploader = GarageUploader::new(config).unwrap();
        let key = uploader.generate_key("jpg");
        assert!(!key.contains('/'));
        assert!(key.ends_with(".jpg"));
    }
}

