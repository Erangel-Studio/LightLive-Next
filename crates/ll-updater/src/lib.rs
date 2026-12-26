//! Wave 1 Agent E crate: R2 Ed25519-verified, HTTPS-only in-app updater.
//!
//! Security invariants (docs/06-Detailed-Design.md § 3.2):
//! - Rejects empty/unconfigured update base URL with `LL_E_UPDATE_UNCONFIGURED`.
//! - Enforces `https://` strictly for manifest fetches, asset downloads, and all HTTP redirects.
//! - Verifies RFC 8785 canonical JSON Ed25519 signature via `ll_crypto::verify_update_manifest`.
//! - Streams downloads to a `.part` temp file with atomic cancellation (always deleting `.part` on
//!   cancel or verification error), enforcing exact `size_bytes` and `sha256` before atomic rename.

use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use futures_util::{Stream, StreamExt};
use ll_crypto::verify_update_manifest;
use ll_proto::{ErrorCode, LlError, UpdateAsset, UpdateChannel, UpdateManifest};
use reqwest::header::{CONTENT_RANGE, RANGE};
use reqwest::redirect::Policy;
use reqwest::{Client, StatusCode, Url};
use semver::Version;
use sha2::{Digest, Sha256};
use tokio::fs;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tracing::{info, warn};

pub mod crash_report;
mod installer;
pub mod resume;

pub use crash_report::{
    sanitize_crash_text, CrashConsentChoice, CrashReportStore, CrashSummaryRecord,
    CrashUploadDecision, CrashUploadPayload, MAX_CRASH_REPORTS, MAX_CRASH_STORE_BYTES,
    MAX_CRASH_SUMMARY_BYTES,
};
pub use ll_proto::UpdaterPort;
pub use resume::{
    channel_download_dir, check_disk_space_preflight, required_download_space_bytes,
    resolve_download_paths, DiskSpacePreflightResult, DiskSpaceProbe, MockDiskSpaceProbe,
    PartMetadata, RangeDownloadStream, SystemDiskSpaceProbe, DISK_HEADROOM_BYTES,
};

/// Real production Ed25519 verifying key embedded in the binary.
// SPKI PEM: MCowBQYDK2VwAyEA6Xd3b0cT9DMz/tn8x+hUdfeZTbvHvhJNWkaV28nP1LA=
pub const DEFAULT_UPDATE_PUBKEY: [u8; 32] = [
    0xe9, 0x77, 0x77, 0x6f, 0x47, 0x13, 0xf4, 0x33, 0x33, 0xfe, 0xd9, 0xfc, 0xc7, 0xe8, 0x54, 0x75,
    0xf7, 0x99, 0x4d, 0xbb, 0xc7, 0xbe, 0x12, 0x4d, 0x5a, 0x46, 0x95, 0xdb, 0xc9, 0xcf, 0xd4, 0xb0,
];

/// SPKI PEM encoding of [`DEFAULT_UPDATE_PUBKEY`].
pub const DEFAULT_UPDATE_PUBKEY_PEM: &str = "-----BEGIN PUBLIC KEY-----\nMCowBQYDK2VwAyEA6Xd3b0cT9DMz/tn8x+hUdfeZTbvHvhJNWkaV28nP1LA=\n-----END PUBLIC KEY-----";

/// Production Cloudflare R2 public base URL hosting `/<channel>/latest.json` and installers.
pub const DEFAULT_R2_PUBLIC_BASE_URL: &str = "https://pub-b3c2469a773a464f8973139d76cfa2cb.r2.dev";

// A manifest is signed metadata, not an installer or an unbounded document.
const MAX_MANIFEST_BYTES: usize = 256 * 1024;
const MANIFEST_TOTAL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

async fn collect_manifest(mut stream: ByteStream) -> Result<String, LlError> {
    let mut body = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        if chunk.len() > MAX_MANIFEST_BYTES - body.len() {
            return Err(verify_error("manifest exceeds size limit"));
        }
        body.extend_from_slice(&chunk);
    }
    String::from_utf8(body).map_err(|_| verify_error("manifest is not UTF-8"))
}

/// Progress event emitted during streaming installer download.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DownloadProgress {
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
    pub percent: u8,
    pub resumed_from_bytes: u64,
}

pub type ProgressCallback = Arc<dyn Fn(DownloadProgress) + Send + Sync>;

pub type ByteStream = Pin<Box<dyn Stream<Item = Result<Vec<u8>, LlError>> + Send>>;

/// Abstract HTTP transport so production uses `reqwest` (rustls + HTTPS-only redirect policy)
/// while unit tests can deterministically exercise redirects, stream cancellation, and tamper cases.
#[async_trait]
pub trait HttpTransport: Send + Sync {
    async fn fetch_text(&self, url: &Url) -> Result<String, LlError>;
    async fn download_stream(&self, url: &Url) -> Result<ByteStream, LlError>;

    /// Streams an update asset starting at `start_byte` via HTTP `Range: bytes={start_byte}-`.
    /// Default implementation falls back to full `download_stream` with `resumed_from = 0`.
    async fn download_range_stream(
        &self,
        url: &Url,
        start_byte: u64,
    ) -> Result<RangeDownloadStream, LlError> {
        let _ = start_byte;
        let stream = self.download_stream(url).await?;
        Ok(RangeDownloadStream {
            stream,
            resumed_from: 0,
            status_partial: false,
            total: None,
        })
    }
}

/// Validates that a URL string parses cleanly and strictly uses the `https` scheme with a host.
pub fn ensure_https_url(raw: &str) -> Result<Url, LlError> {
    let trimmed = raw.trim();
    let parsed = Url::parse(trimmed).map_err(|e| {
        LlError::with_detail(
            ErrorCode::UpdateVerifyFail,
            format!("invalid update URL: {e}"),
        )
    })?;
    if parsed.scheme() != "https" || parsed.host_str().is_none() {
        return Err(LlError::with_detail(
            ErrorCode::UpdateVerifyFail,
            format!("non-HTTPS update URL rejected: scheme={}", parsed.scheme()),
        ));
    }
    Ok(parsed)
}

/// Validates a redirect hop URL to strictly block HTTPS -> HTTP downgrades.
pub fn validate_redirect_target(target: &Url, hop_count: usize) -> Result<(), String> {
    if hop_count > 5 {
        return Err("too many update redirects".to_owned());
    }
    if target.scheme() != "https" || target.host_str().is_none() {
        return Err(format!(
            "HTTP downgrade redirect rejected: scheme={}",
            target.scheme()
        ));
    }
    Ok(())
}

/// Returns the canonical platform asset key used inside `latest.json`.
pub fn current_platform_key() -> &'static str {
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        "windows-x64"
    }
    #[cfg(all(target_os = "windows", target_arch = "aarch64"))]
    {
        "windows-aarch64"
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        "macos-aarch64"
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        "macos-x64"
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        "linux-x64"
    }
}

pub fn channel_segment(channel: UpdateChannel) -> &'static str {
    match channel {
        UpdateChannel::Stable => "stable",
        UpdateChannel::Beta => "beta",
    }
}

/// Production HTTPS-only `reqwest` transport with rustls and anti-downgrade redirect policy.
pub struct ReqwestHttpsTransport {
    client: Client,
}

impl ReqwestHttpsTransport {
    pub fn new() -> Result<Self, LlError> {
        let policy = Policy::custom(|attempt| {
            match validate_redirect_target(attempt.url(), attempt.previous().len()) {
                Ok(()) => attempt.follow(),
                Err(reason) => attempt.error(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    reason,
                )),
            }
        });
        let client = Client::builder()
            .https_only(true)
            .connect_timeout(std::time::Duration::from_secs(8))
            .read_timeout(std::time::Duration::from_secs(30))
            .redirect(policy)
            .user_agent("LightLive-Updater/1.0")
            .build()
            .map_err(|e| {
                LlError::with_detail(ErrorCode::Internal, format!("http client init: {e}"))
            })?;
        Ok(Self { client })
    }
}

#[async_trait]
impl HttpTransport for ReqwestHttpsTransport {
    async fn fetch_text(&self, url: &Url) -> Result<String, LlError> {
        ensure_https_url(url.as_str())?;
        let resp = self
            .client
            .get(url.clone())
            .timeout(MANIFEST_TOTAL_TIMEOUT)
            .send()
            .await
            .map_err(|e| {
                let msg = e.to_string();
                if msg.contains("downgrade") || msg.contains("https") || e.is_redirect() {
                    LlError::with_detail(ErrorCode::UpdateVerifyFail, msg)
                } else {
                    LlError::with_detail(
                        ErrorCode::Internal,
                        format!("manifest fetch failed: {msg}"),
                    )
                }
            })?;
        ensure_https_url(resp.url().as_str())?;
        if !resp.status().is_success() {
            return Err(LlError::with_detail(
                ErrorCode::Internal,
                format!("manifest HTTP {}", resp.status()),
            ));
        }
        if resp
            .content_length()
            .is_some_and(|len| len > MAX_MANIFEST_BYTES as u64)
        {
            return Err(verify_error("manifest exceeds size limit"));
        }
        let stream = resp.bytes_stream().map(|chunk| {
            chunk.map(|bytes| bytes.to_vec()).map_err(|e| {
                LlError::with_detail(ErrorCode::Internal, format!("manifest read failed: {e}"))
            })
        });
        collect_manifest(Box::pin(stream)).await
    }

    async fn download_stream(&self, url: &Url) -> Result<ByteStream, LlError> {
        let resp = self.download_range_stream(url, 0).await?;
        Ok(resp.stream)
    }

    async fn download_range_stream(
        &self,
        url: &Url,
        start_byte: u64,
    ) -> Result<RangeDownloadStream, LlError> {
        ensure_https_url(url.as_str())?;
        let mut req = self.client.get(url.clone());
        if start_byte > 0 {
            req = req.header(RANGE, format!("bytes={start_byte}-"));
        }
        let resp = req.send().await.map_err(|e| {
            let msg = e.to_string();
            if msg.contains("downgrade") || msg.contains("https") || e.is_redirect() {
                LlError::with_detail(ErrorCode::UpdateVerifyFail, msg)
            } else {
                LlError::with_detail(ErrorCode::Internal, format!("download failed: {msg}"))
            }
        })?;
        ensure_https_url(resp.url().as_str())?;

        let status = resp.status();
        let total = if status == StatusCode::PARTIAL_CONTENT {
            let raw = resp
                .headers()
                .get(CONTENT_RANGE)
                .and_then(|v| v.to_str().ok());
            let total = validate_content_range(raw, start_byte)?;
            if resp
                .content_length()
                .is_some_and(|len| len != total - start_byte)
            {
                return Err(verify_error("Content-Length conflicts with Content-Range"));
            }
            Some(total)
        } else if status == StatusCode::OK {
            None
        } else {
            return Err(LlError::with_detail(
                ErrorCode::Internal,
                format!("download HTTP {status}"),
            ));
        };

        let stream = resp.bytes_stream().map(|res| {
            res.map(|b| b.to_vec())
                .map_err(|e| LlError::with_detail(ErrorCode::Internal, format!("stream read: {e}")))
        });
        Ok(RangeDownloadStream {
            stream: Box::pin(stream),
            resumed_from: if total.is_some() { start_byte } else { 0 },
            status_partial: total.is_some(),
            total,
        })
    }
}

#[derive(Debug, Clone, Default)]
pub struct UpdatePolicyState {
    pub skipped_version: Option<String>,
    pub snooze_until_ms: u64,
}

/// Configuration for [`R2Updater`].
#[derive(Debug, Clone)]
pub struct R2UpdaterConfig {
    /// Base HTTPS URL hosting `/<channel>/latest.json`, e.g. `https://updates.example.com`.
    /// `None` or empty string returns `LL_E_UPDATE_UNCONFIGURED`.
    pub base_url: Option<String>,
    pub current_version: String,
    pub verifying_key: [u8; 32],
    pub download_dir: PathBuf,
    pub platform_key: String,
    pub skipped_version: Option<String>,
    pub snooze_until_ms: u64,
}

impl R2UpdaterConfig {
    pub fn new(
        base_url: Option<String>,
        current_version: impl Into<String>,
        download_dir: PathBuf,
    ) -> Self {
        Self {
            base_url,
            current_version: current_version.into(),
            verifying_key: DEFAULT_UPDATE_PUBKEY,
            download_dir,
            platform_key: current_platform_key().to_owned(),
            skipped_version: None,
            snooze_until_ms: 0,
        }
    }

    /// Creates a production updater config pointing at [`DEFAULT_R2_PUBLIC_BASE_URL`]
    /// and verifying manifests with [`DEFAULT_UPDATE_PUBKEY`].
    pub fn production_default(current_version: impl Into<String>, download_dir: PathBuf) -> Self {
        Self::new(
            Some(DEFAULT_R2_PUBLIC_BASE_URL.to_owned()),
            current_version,
            download_dir,
        )
    }
}

/// Cloudflare R2 in-app updater implementing [`UpdaterPort`].
pub struct R2Updater {
    config: R2UpdaterConfig,
    transport: Arc<dyn HttpTransport>,
    disk_probe: Arc<dyn DiskSpaceProbe>,
    policy: RwLock<UpdatePolicyState>,
    progress_cb: RwLock<Option<ProgressCallback>>,
    cancel_flag: Arc<AtomicBool>,
    active_partial: RwLock<Option<(PathBuf, PathBuf)>>,
    operation: tokio::sync::Mutex<()>,
    start_cancel: tokio::sync::Mutex<()>,
    cancelled: tokio::sync::watch::Sender<u64>,
    selection: RwLock<Option<UpdateManifest>>,
    verified: RwLock<Option<(PathBuf, UpdateManifest)>>,
}

impl R2Updater {
    pub fn new(config: R2UpdaterConfig) -> Result<Self, LlError> {
        let transport = Arc::new(ReqwestHttpsTransport::new()?);
        Ok(Self::with_transport(config, transport))
    }

    pub fn with_transport(config: R2UpdaterConfig, transport: Arc<dyn HttpTransport>) -> Self {
        Self::with_transport_and_disk_probe(config, transport, Arc::new(SystemDiskSpaceProbe))
    }

    pub fn with_transport_and_disk_probe(
        config: R2UpdaterConfig,
        transport: Arc<dyn HttpTransport>,
        disk_probe: Arc<dyn DiskSpaceProbe>,
    ) -> Self {
        let policy = UpdatePolicyState {
            skipped_version: config.skipped_version.clone(),
            snooze_until_ms: config.snooze_until_ms,
        };
        Self {
            config,
            transport,
            disk_probe,
            policy: RwLock::new(policy),
            progress_cb: RwLock::new(None),
            cancel_flag: Arc::new(AtomicBool::new(false)),
            active_partial: RwLock::new(None),
            operation: tokio::sync::Mutex::new(()),
            start_cancel: tokio::sync::Mutex::new(()),
            cancelled: tokio::sync::watch::channel(0).0,
            selection: RwLock::new(None),
            verified: RwLock::new(None),
        }
    }

    pub fn set_progress_callback(&self, cb: Option<ProgressCallback>) {
        if let Ok(mut guard) = self.progress_cb.write() {
            *guard = cb;
        }
    }

    pub fn update_policy(&self, skipped_version: Option<String>, snooze_until_ms: u64) {
        if let Ok(mut guard) = self.policy.write() {
            guard.skipped_version = skipped_version;
            guard.snooze_until_ms = snooze_until_ms;
        }
    }

    /// Returns a clone of the atomic cancellation flag (useful for tests or UI cancel hooks).
    pub fn cancel_handle(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancel_flag)
    }

    fn now_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }

    fn resolve_manifest_url(&self, channel: UpdateChannel) -> Result<Url, LlError> {
        let base = self
            .config
            .base_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| LlError::new(ErrorCode::UpdateUnconfigured))?;
        let trimmed = base.trim_end_matches('/');
        let full = format!("{trimmed}/{}/latest.json", channel_segment(channel));
        ensure_https_url(&full)
    }

    fn validate_manifest_and_asset<'a>(
        &self,
        manifest: &'a UpdateManifest,
        expected_channel: Option<UpdateChannel>,
    ) -> Result<&'a UpdateAsset, LlError> {
        if manifest.schema_version != 1 {
            return Err(LlError::with_detail(
                ErrorCode::UpdateVerifyFail,
                format!(
                    "unsupported manifest schema_version={}",
                    manifest.schema_version
                ),
            ));
        }
        if let Some(ch) = expected_channel {
            if manifest.channel != ch {
                return Err(LlError::with_detail(
                    ErrorCode::UpdateVerifyFail,
                    "manifest channel mismatch",
                ));
            }
        }
        verify_update_manifest(manifest, &self.config.verifying_key)?;

        let asset = manifest
            .assets
            .get(&self.config.platform_key)
            .ok_or_else(|| {
                LlError::with_detail(
                    ErrorCode::UpdateVerifyFail,
                    format!("missing asset for platform {}", self.config.platform_key),
                )
            })?;

        ensure_https_url(&asset.url)?;
        validate_safe_filename(&asset.file_name)?;
        if asset.size_bytes == 0 || !is_valid_sha256_hex(&asset.sha256) {
            return Err(LlError::with_detail(
                ErrorCode::UpdateVerifyFail,
                "invalid asset size or sha256 metadata",
            ));
        }

        Ok(asset)
    }

    /// Deterministic check helper allowing callers/tests to specify `now_ms` and whether
    /// `skippedVersion` / `snoozeUntilMs` filters should apply.
    pub async fn check_at(
        &self,
        channel: UpdateChannel,
        now_ms: u64,
        respect_skip_snooze: bool,
    ) -> Result<Option<UpdateManifest>, LlError> {
        let _op = self.operation.try_lock().map_err(|_| busy())?;
        *self.selection.write().map_err(|_| busy())? = None;
        *self.verified.write().map_err(|_| busy())? = None;
        let url = self.resolve_manifest_url(channel)?;

        if respect_skip_snooze {
            let snooze_until = self.policy.read().map(|p| p.snooze_until_ms).unwrap_or(0);
            if snooze_until > 0 && now_ms < snooze_until {
                return Ok(None);
            }
        }

        let body = tokio::time::timeout(MANIFEST_TOTAL_TIMEOUT, self.transport.fetch_text(&url))
            .await
            .map_err(|_| LlError::with_detail(ErrorCode::Internal, "manifest fetch timed out"))??;
        if body.len() > MAX_MANIFEST_BYTES {
            return Err(verify_error("manifest exceeds size limit"));
        }
        let manifest: UpdateManifest = serde_json::from_str(&body).map_err(|e| {
            LlError::with_detail(
                ErrorCode::UpdateVerifyFail,
                format!("invalid manifest JSON: {e}"),
            )
        })?;

        self.validate_manifest_and_asset(&manifest, Some(channel))?;

        let current_ver = Version::parse(self.config.current_version.trim()).map_err(|e| {
            LlError::with_detail(ErrorCode::Internal, format!("invalid local version: {e}"))
        })?;
        let remote_ver = Version::parse(manifest.version.trim()).map_err(|e| {
            LlError::with_detail(
                ErrorCode::UpdateVerifyFail,
                format!("invalid manifest semver: {e}"),
            )
        })?;

        if !remote_ver.cmp_precedence(&current_ver).is_gt() {
            return Ok(None);
        }

        if respect_skip_snooze {
            let skipped = self
                .policy
                .read()
                .ok()
                .and_then(|p| p.skipped_version.clone());
            if skipped.as_deref() == Some(manifest.version.as_str()) {
                return Ok(None);
            }
        }

        *self.selection.write().map_err(|_| busy())? = Some(manifest.clone());
        Ok(Some(manifest))
    }

    fn emit_progress(&self, downloaded: u64, total: u64, resumed_from: u64, verified: bool) {
        let pct = downloaded
            .saturating_mul(100)
            .checked_div(total)
            .unwrap_or(0)
            .min(if verified { 100 } else { 99 }) as u8;
        let callback = self.progress_cb.read().ok().and_then(|g| g.clone());
        if let Some(cb) = callback {
            cb(DownloadProgress {
                downloaded_bytes: downloaded,
                total_bytes: total,
                percent: pct,
                resumed_from_bytes: resumed_from,
            });
        }
    }

    /// Channel-isolated download wrapper that enforces `manifest.channel == expected_channel`
    /// before resuming or downloading.
    pub async fn download_for_channel(
        &self,
        expected_channel: UpdateChannel,
        manifest: &UpdateManifest,
    ) -> Result<String, LlError> {
        self.validate_manifest_and_asset(manifest, Some(expected_channel))?;
        self.download_resumable(manifest).await
    }

    /// Resumable installer download with disk-space preflight, HTTP `Range` support,
    /// channel-isolated paths, and SHA-256 + exact-size verification.
    pub async fn download_resumable(&self, manifest: &UpdateManifest) -> Result<String, LlError> {
        let (_op, mut cancelled) = {
            let _starting = self.start_cancel.try_lock().map_err(|_| busy())?;
            let active = self.operation.try_lock().map_err(|_| busy())?;
            self.cancel_flag.store(false, Ordering::SeqCst);
            (active, self.cancelled.subscribe())
        };
        if self.selection.read().map_err(|_| busy())?.as_ref() != Some(manifest) {
            return Err(verify_error(
                "download requires the currently checked update manifest",
            ));
        }
        *self.verified.write().map_err(|_| busy())? = None;
        // Cancel only waits on the network, never an in-flight filesystem
        // operation. Tokio's file writes can continue in a blocking worker
        // after their future is dropped; Windows denies deletion while our
        // protected handles remain open (FILE_SHARE_DELETE is disabled).
        let downloaded = self.download_selected(manifest, &mut cancelled).await;
        if let Ok(path) = &downloaded {
            *self.verified.write().map_err(|_| busy())? =
                Some((PathBuf::from(path), manifest.clone()));
        }
        downloaded
    }

    async fn download_selected(
        &self,
        manifest: &UpdateManifest,
        cancelled: &mut tokio::sync::watch::Receiver<u64>,
    ) -> Result<String, LlError> {
        // Recheck the signature immediately before touching disk or network.
        let asset = self.validate_manifest_and_asset(manifest, Some(manifest.channel))?;
        let asset_url = ensure_https_url(&asset.url)?;

        let channel_dir = channel_download_dir(&self.config.download_dir, manifest.channel);
        installer::prepare_channel(&self.config.download_dir, manifest.channel)?;

        // Pre-download disk space preflight (`asset.size_bytes * 2 + 16 MiB`).
        check_disk_space_preflight(self.disk_probe.as_ref(), &channel_dir, asset.size_bytes)?;

        let (final_path, part_path, meta_path) = resolve_download_paths(
            &self.config.download_dir,
            manifest.channel,
            &asset.file_name,
        );

        for path in [&part_path, &meta_path, &final_path] {
            installer::check_file_entry(path)?;
        }

        if let Ok(mut guard) = self.active_partial.write() {
            *guard = Some((part_path.clone(), meta_path.clone()));
        }

        // Determine if an existing `.part` + `.part.meta.json` pair is eligible for resumption.
        let expected_meta = PartMetadata::from_manifest_asset(manifest, asset);
        let resume_offset = self
            .inspect_resumable_part(&part_path, &meta_path, manifest, asset)
            .await;

        let range_result = if self.cancel_flag.load(Ordering::SeqCst) {
            Err(cancelled_download())
        } else {
            tokio::select! {
                biased;
                _ = cancelled.changed() => Err(cancelled_download()),
                result = self.transport.download_range_stream(&asset_url, resume_offset) => result,
            }
        };
        let range_resp = match range_result {
            Ok(response) => response,
            Err(error) => {
                if self.cancel_flag.load(Ordering::SeqCst)
                    || error.code == ErrorCode::UpdateVerifyFail
                {
                    self.cleanup_partial_files(&part_path, &meta_path)?;
                }
                return Err(error);
            }
        };
        if range_resp.status_partial
            && (resume_offset == 0
                || range_resp.resumed_from != resume_offset
                || range_resp.total != Some(asset.size_bytes))
        {
            self.cleanup_partial_files(&part_path, &meta_path)?;
            return Err(verify_error(
                "partial response does not match signed asset extent",
            ));
        }

        let (mut file, mut hasher, mut written, resumed_from) = if range_resp.status_partial {
            // Server honored `Range: bytes={resume_offset}-` with `206 Partial Content`.
            // Pre-hash existing `.part` bytes into SHA-256 and open in append mode.
            let mut f = installer::open_part(&part_path, true)?;
            let pre_hasher = hash_part(&mut f, resume_offset).await?;
            self.emit_progress(resume_offset, asset.size_bytes, resume_offset, false);
            (f, pre_hasher, resume_offset, resume_offset)
        } else {
            // Fresh download OR server ignored Range (200 OK): cleanly truncate and restart from 0.
            installer::remove_artifact(&self.config.download_dir, &part_path);
            installer::remove_artifact(&self.config.download_dir, &meta_path);
            let meta_json = expected_meta.to_json_string()?;
            let f = installer::open_part(&part_path, false)?;
            let meta_result = match installer::open_part(&meta_path, false) {
                Ok(mut meta) => {
                    let write_result = async {
                        meta.write_all(meta_json.as_bytes()).await?;
                        meta.flush().await
                    }
                    .await;
                    // Await completion even on failure before deleting either file.
                    drop(meta.into_std().await);
                    write_result.map_err(|e| {
                        LlError::with_detail(
                            ErrorCode::Internal,
                            format!("write part metadata: {e}"),
                        )
                    })
                }
                Err(error) => Err(error),
            };
            if let Err(error) = meta_result {
                drop(f.into_std().await);
                self.cleanup_partial_files(&part_path, &meta_path)?;
                return Err(error);
            }
            (f, Sha256::new(), 0_u64, 0_u64)
        };

        let mut stream = range_resp.stream;

        loop {
            let chunk_res = if self.cancel_flag.load(Ordering::SeqCst) {
                None
            } else {
                tokio::select! {
                    biased;
                    _ = cancelled.changed() => None,
                    result = stream.next() => result,
                }
            };
            if self.cancel_flag.load(Ordering::SeqCst) {
                // `write_all` may have queued a blocking write. `into_std`
                // waits for that write, allowing the protected Windows handle
                // to be closed before unlinking the partial file.
                drop(file.into_std().await);
                self.cleanup_partial_files(&part_path, &meta_path)?;
                return Err(cancelled_download());
            }
            let Some(chunk_res) = chunk_res else {
                break;
            };

            let chunk = match chunk_res {
                Ok(c) => c,
                Err(e) => {
                    // On verification errors, purge partial files; on transient network errors,
                    // flush & KEEP `.part` + `.part.meta.json` so the next attempt can resume.
                    let _ = file.flush().await;
                    drop(file.into_std().await);
                    if e.code == ErrorCode::UpdateVerifyFail {
                        self.cleanup_partial_files(&part_path, &meta_path)?;
                    }
                    return Err(e);
                }
            };

            written = written.saturating_add(chunk.len() as u64);
            if written > asset.size_bytes {
                drop(file.into_std().await);
                self.cleanup_partial_files(&part_path, &meta_path)?;
                return Err(LlError::with_detail(
                    ErrorCode::UpdateVerifyFail,
                    format!(
                        "downloaded size exceeded manifest sizeBytes ({written} > {})",
                        asset.size_bytes
                    ),
                ));
            }

            if let Err(e) = file.write_all(&chunk).await {
                drop(file.into_std().await);
                self.cleanup_partial_files(&part_path, &meta_path)?;
                return Err(LlError::with_detail(
                    ErrorCode::Internal,
                    format!("write temp file: {e}"),
                ));
            }
            hasher.update(&chunk);
            self.emit_progress(written, asset.size_bytes, resumed_from, false);
        }

        if self.cancel_flag.load(Ordering::SeqCst) {
            drop(file.into_std().await);
            self.cleanup_partial_files(&part_path, &meta_path)?;
            return Err(cancelled_download());
        }

        if let Err(e) = file.flush().await {
            drop(file.into_std().await);
            self.cleanup_partial_files(&part_path, &meta_path)?;
            return Err(LlError::with_detail(
                ErrorCode::Internal,
                format!("flush temp file: {e}"),
            ));
        }
        if let Err(e) = file.sync_all().await {
            drop(file.into_std().await);
            self.cleanup_partial_files(&part_path, &meta_path)?;
            return Err(LlError::with_detail(
                ErrorCode::Internal,
                format!("sync temp file: {e}"),
            ));
        }
        drop(file.into_std().await);

        if written != asset.size_bytes {
            self.cleanup_partial_files(&part_path, &meta_path)?;
            return Err(LlError::with_detail(
                ErrorCode::UpdateVerifyFail,
                format!(
                    "size mismatch: actual={written}, expected={}",
                    asset.size_bytes
                ),
            ));
        }

        let actual_sha256 = hex::encode(hasher.finalize());
        if actual_sha256 != asset.sha256.to_ascii_lowercase() {
            warn!(
                expected = %asset.sha256,
                actual = %actual_sha256,
                "update installer SHA-256 mismatch"
            );
            self.cleanup_partial_files(&part_path, &meta_path)?;
            return Err(LlError::with_detail(
                ErrorCode::UpdateVerifyFail,
                "SHA-256 verification failed",
            ));
        }

        if self.cancel_flag.load(Ordering::SeqCst) {
            self.cleanup_partial_files(&part_path, &meta_path)?;
            return Err(cancelled_download());
        }
        installer::checked_channel(&self.config.download_dir, manifest.channel)?;
        installer::check_file_entry(&part_path)?;
        installer::check_file_entry(&final_path)?;
        fs::rename(&part_path, &final_path).await.map_err(|e| {
            LlError::with_detail(ErrorCode::Internal, format!("rename installer: {e}"))
        })?;
        installer::remove_artifact(&self.config.download_dir, &meta_path);
        if let Ok(mut guard) = self.active_partial.write() {
            *guard = None;
        }

        self.emit_progress(written, asset.size_bytes, resumed_from, true);
        info!(
            path = %final_path.display(),
            version = %manifest.version,
            channel = channel_segment(manifest.channel),
            resumed_from,
            "verified update installer ready"
        );
        Ok(final_path.to_string_lossy().into_owned())
    }

    async fn inspect_resumable_part(
        &self,
        part_path: &Path,
        meta_path: &Path,
        manifest: &UpdateManifest,
        asset: &UpdateAsset,
    ) -> u64 {
        let part_meta_fs = match fs::metadata(part_path).await {
            Ok(m) => m,
            Err(_) => {
                installer::remove_artifact(&self.config.download_dir, meta_path);
                return 0;
            }
        };
        let existing_len = part_meta_fs.len();
        if existing_len == 0 || existing_len >= asset.size_bytes {
            installer::remove_artifact(&self.config.download_dir, part_path);
            installer::remove_artifact(&self.config.download_dir, meta_path);
            return 0;
        }

        let Some(raw_meta) = installer::read_metadata(meta_path) else {
            installer::remove_artifact(&self.config.download_dir, part_path);
            installer::remove_artifact(&self.config.download_dir, meta_path);
            return 0;
        };

        match PartMetadata::from_json_str(&raw_meta) {
            Some(meta) if meta.matches(manifest, asset) => existing_len,
            _ => {
                // Mismatched channel/version/sha256/sizeBytes -> purge cleanly so channels never cross-contaminate.
                installer::remove_artifact(&self.config.download_dir, part_path);
                installer::remove_artifact(&self.config.download_dir, meta_path);
                0
            }
        }
    }

    fn cleanup_partial_files(&self, part_path: &Path, meta_path: &Path) -> Result<(), LlError> {
        // Attempt both, retaining the registered paths for retry if either
        // cannot be deleted. A failed cleanup must not look like a success.
        let part = installer::remove_artifact_checked(&self.config.download_dir, part_path);
        let meta = installer::remove_artifact_checked(&self.config.download_dir, meta_path);
        part.and(meta)?;
        *self.active_partial.write().map_err(|_| busy())? = None;
        Ok(())
    }
}

async fn hash_part(file: &mut fs::File, expected_len: u64) -> Result<Sha256, LlError> {
    let mut hasher = Sha256::new();
    let mut buf = [0_u8; 64 * 1024];
    let mut total_read = 0_u64;
    loop {
        let n = file.read(&mut buf).await.map_err(|e| {
            LlError::with_detail(
                ErrorCode::Internal,
                format!("read existing part for hash: {e}"),
            )
        })?;
        if n == 0 {
            break;
        }
        total_read = total_read
            .checked_add(n as u64)
            .filter(|n| *n <= expected_len)
            .ok_or_else(|| verify_error("partial file grew during resume"))?;
        hasher.update(&buf[..n]);
    }
    if total_read != expected_len {
        return Err(LlError::with_detail(
            ErrorCode::InvalidState,
            format!("partial file length changed during resume: expected={expected_len}, actual={total_read}"),
        ));
    }
    Ok(hasher)
}

#[async_trait]
impl UpdaterPort for R2Updater {
    async fn check(&self, channel: UpdateChannel) -> Result<Option<UpdateManifest>, LlError> {
        self.check_at(channel, Self::now_ms(), true).await
    }

    async fn download(&self, manifest: &UpdateManifest) -> Result<String, LlError> {
        self.download_resumable(manifest).await
    }

    async fn cancel_download(&self) -> Result<(), LlError> {
        let _cancelling = self.start_cancel.lock().await;
        self.cancel_flag.store(true, Ordering::SeqCst);
        self.cancelled.send_modify(|n| *n = n.wrapping_add(1));
        // Wait for the stream and its handles to be dropped before deleting on Windows.
        let _op = self.operation.lock().await;
        *self.verified.write().map_err(|_| busy())? = None;
        let paths = self.active_partial.read().map_err(|_| busy())?.clone();
        if let Some((part_path, meta_path)) = paths {
            self.cleanup_partial_files(&part_path, &meta_path)?;
        }
        Ok(())
    }

    async fn install_and_restart(&self, installer_path: &str) -> Result<(), LlError> {
        let _op = self.operation.try_lock().map_err(|_| busy())?;
        let receipt = self
            .verified
            .read()
            .map_err(|_| busy())?
            .clone()
            .ok_or_else(|| verify_error("no verified installer is ready"))?;
        if Path::new(installer_path) != receipt.0.as_path() {
            return Err(verify_error("installer must match the verified download"));
        }
        let asset = self.validate_manifest_and_asset(&receipt.1, Some(receipt.1.channel))?;
        let root = self.config.download_dir.clone();
        let asset = asset.clone();
        tokio::task::spawn_blocking(move || {
            // Derive paths from trusted instance configuration + signed asset, not the IPC argument.
            let stage = installer::stage_verified(&root, receipt.1.channel, &receipt.0, &asset)?;
            launch_platform_installer(stage.path())?;
            stage.keep_for_installer();
            Ok::<(), LlError>(())
        })
        .await
        .map_err(|_| {
            LlError::with_detail(ErrorCode::Internal, "installer handoff interrupted")
        })??;
        *self.verified.write().map_err(|_| busy())? = None;
        Ok(())
    }
}

/// The updater always requests an open-ended range. Accept only the complete
/// remainder of a known-size resource, starting exactly where bytes on disk end.
fn validate_content_range(raw: Option<&str>, requested: u64) -> Result<u64, LlError> {
    let bad = || verify_error("invalid Content-Range for installer resume");
    let (interval, total) = raw
        .and_then(|h| h.strip_prefix("bytes "))
        .and_then(|h| h.split_once('/'))
        .ok_or_else(bad)?;
    let (start, end) = interval.split_once('-').ok_or_else(bad)?;
    let parse = |s: &str| {
        if s.bytes().all(|c| c.is_ascii_digit()) {
            s.parse::<u64>().ok()
        } else {
            None
        }
    };
    let (start, end, total) = (
        parse(start).ok_or_else(bad)?,
        parse(end).ok_or_else(bad)?,
        parse(total).ok_or_else(bad)?,
    );
    if requested == 0 || start != requested || end < start || end.checked_add(1) != Some(total) {
        return Err(bad());
    }
    Ok(total)
}

fn cancelled_download() -> LlError {
    LlError::with_detail(ErrorCode::InvalidState, "download cancelled by user")
}

fn busy() -> LlError {
    LlError::with_detail(
        ErrorCode::InvalidState,
        "another updater operation is in progress",
    )
}

fn verify_error(reason: &str) -> LlError {
    LlError::with_detail(ErrorCode::UpdateVerifyFail, reason)
}

fn validate_safe_filename(name: &str) -> Result<(), LlError> {
    if name.is_empty()
        || name.contains('/')
        || name.contains('\\')
        || name.contains("..")
        || name.starts_with('.')
        || name.ends_with([' ', '.'])
        || name
            .chars()
            .any(|c| c.is_control() || "<>:\"|?*".contains(c))
        || matches!(
            name.split('.')
                .next()
                .unwrap_or("")
                .trim_end()
                .to_ascii_uppercase()
                .as_str(),
            "CON" | "NUL" | "AUX" | "PRN" | "CONIN$" | "CONOUT$"
        )
        || ["COM", "LPT"].iter().any(|p| {
            let stem = name
                .split('.')
                .next()
                .unwrap_or("")
                .trim_end()
                .to_ascii_uppercase();
            stem.strip_prefix(p).is_some_and(|tail| {
                matches!(
                    tail,
                    "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )
            })
        })
    {
        return Err(LlError::with_detail(
            ErrorCode::UpdateVerifyFail,
            "unsafe installer filename",
        ));
    }
    Ok(())
}

fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Builds the OS-specific installer launch command without executing it (testable).
pub fn build_installer_command(installer_path: &Path) -> Result<(String, Vec<String>), LlError> {
    let path_str = installer_path
        .to_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| LlError::with_detail(ErrorCode::InvalidState, "invalid installer path"))?;

    #[cfg(target_os = "windows")]
    {
        if !path_str.to_ascii_lowercase().ends_with(".exe") {
            return Err(LlError::with_detail(
                ErrorCode::UpdateVerifyFail,
                "Windows installer must be an NSIS .exe",
            ));
        }
        Ok((path_str.to_owned(), Vec::new()))
    }

    #[cfg(target_os = "macos")]
    {
        if !path_str.to_ascii_lowercase().ends_with(".pkg") {
            return Err(LlError::with_detail(
                ErrorCode::UpdateVerifyFail,
                "macOS installer must be a .pkg package",
            ));
        }
        Ok(("/usr/bin/open".to_owned(), vec![path_str.to_owned()]))
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let _ = path_str;
        Err(LlError::with_detail(
            ErrorCode::InvalidState,
            "installer handoff unsupported on this platform",
        ))
    }
}

/// Launches the verified platform installer (Windows NSIS `.exe` / macOS `.pkg`).
fn launch_platform_installer(installer_path: &Path) -> Result<(), LlError> {
    if !installer_path.exists() {
        return Err(LlError::with_detail(
            ErrorCode::InvalidState,
            "verified installer file not found",
        ));
    }
    let (program, args) = build_installer_command(installer_path)?;
    std::process::Command::new(&program)
        .args(&args)
        .spawn()
        .map_err(|e| {
            LlError::with_detail(
                ErrorCode::Internal,
                format!("failed to launch installer `{program}`: {e}"),
            )
        })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn manifest_stream_rejects_oversize_and_invalid_utf8() {
        let exact = vec![b'a'; MAX_MANIFEST_BYTES];
        let chunks: ByteStream = Box::pin(futures_util::stream::iter([Ok(exact.clone())]));
        assert_eq!(
            collect_manifest(chunks).await.unwrap().len(),
            MAX_MANIFEST_BYTES
        );
        let chunks: ByteStream = Box::pin(futures_util::stream::iter([Ok(exact), Ok(vec![b'a'])]));
        assert!(collect_manifest(chunks).await.is_err());
        let chunks: ByteStream = Box::pin(futures_util::stream::iter([Ok(vec![0xff])]));
        assert!(collect_manifest(chunks).await.is_err());
    }

    use super::*;
    use ed25519_dalek::SigningKey;
    use ll_crypto::{sha256_hex, sign_update_manifest};
    use rand::rngs::OsRng;
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    struct MockTransport {
        manifest_body: Mutex<Option<String>>,
        asset_chunks: Mutex<Vec<Vec<u8>>>,
        redirect_to: Mutex<Option<String>>,
        cancel_after_chunk: Option<(usize, Arc<AtomicBool>)>,
    }

    impl MockTransport {
        fn new(manifest_body: String, asset_chunks: Vec<Vec<u8>>) -> Self {
            Self {
                manifest_body: Mutex::new(Some(manifest_body)),
                asset_chunks: Mutex::new(asset_chunks),
                redirect_to: Mutex::new(None),
                cancel_after_chunk: None,
            }
        }

        fn with_redirect(redirect_to: &str) -> Self {
            Self {
                manifest_body: Mutex::new(None),
                asset_chunks: Mutex::new(Vec::new()),
                redirect_to: Mutex::new(Some(redirect_to.to_owned())),
                cancel_after_chunk: None,
            }
        }
    }

    #[async_trait]
    impl HttpTransport for MockTransport {
        async fn fetch_text(&self, url: &Url) -> Result<String, LlError> {
            ensure_https_url(url.as_str())?;
            if let Some(redir) = self.redirect_to.lock().unwrap().clone() {
                let target = Url::parse(&redir).map_err(|e| {
                    LlError::with_detail(ErrorCode::UpdateVerifyFail, e.to_string())
                })?;
                validate_redirect_target(&target, 1)
                    .map_err(|e| LlError::with_detail(ErrorCode::UpdateVerifyFail, e))?;
            }
            self.manifest_body
                .lock()
                .unwrap()
                .clone()
                .ok_or_else(|| LlError::with_detail(ErrorCode::Internal, "no mock body"))
        }

        async fn download_stream(&self, url: &Url) -> Result<ByteStream, LlError> {
            ensure_https_url(url.as_str())?;
            let chunks = self.asset_chunks.lock().unwrap().clone();
            let trigger = self.cancel_after_chunk.clone();
            let stream = futures_util::stream::iter(chunks.into_iter().enumerate().map(
                move |(idx, bytes)| {
                    if let Some((at, ref flag)) = trigger {
                        if idx == at {
                            flag.store(true, Ordering::SeqCst);
                        }
                    }
                    Ok(bytes)
                },
            ));
            Ok(Box::pin(stream))
        }
    }

    fn temp_test_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("ll-updater-test-{tag}-{nanos}"))
    }

    fn make_signed_manifest(
        sk: &SigningKey,
        version: &str,
        asset_url: &str,
        payload: &[u8],
        sha_override: Option<String>,
    ) -> UpdateManifest {
        let mut assets = BTreeMap::new();
        assets.insert(
            current_platform_key().to_owned(),
            UpdateAsset {
                file_name: if cfg!(target_os = "windows") {
                    format!("LightLive-{version}-Windows-x64-setup.exe")
                } else {
                    format!("LightLive-{version}-macOS-arm64.pkg")
                },
                url: asset_url.to_owned(),
                size_bytes: payload.len() as u64,
                sha256: sha_override.unwrap_or_else(|| sha256_hex(payload)),
            },
        );
        let mut manifest = UpdateManifest {
            schema_version: 1,
            channel: UpdateChannel::Stable,
            version: version.to_owned(),
            published_at_ms: 1_766_640_000_000,
            notes_md: "### 新增功能\n- 测试版本".to_owned(),
            assets,
            signature_ed25519: None,
        };
        sign_update_manifest(&mut manifest, sk).expect("sign manifest");
        manifest
    }

    #[tokio::test]
    async fn unconfigured_base_url_returns_update_unconfigured() {
        let cfg = R2UpdaterConfig::new(None, "1.0.0", temp_test_dir("unconf"));
        let updater = R2Updater::new(cfg).unwrap();
        let err = updater.check(UpdateChannel::Stable).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::UpdateUnconfigured);

        let cfg_blank = R2UpdaterConfig::new(Some("   ".into()), "1.0.0", temp_test_dir("blank"));
        let updater_blank = R2Updater::new(cfg_blank).unwrap();
        let err2 = updater_blank
            .check(UpdateChannel::Stable)
            .await
            .unwrap_err();
        assert_eq!(err2.code, ErrorCode::UpdateUnconfigured);
    }

    #[tokio::test]
    async fn valid_ed25519_manifest_check_and_skip_snooze() {
        let sk = SigningKey::generate(&mut OsRng);
        let vk = sk.verifying_key().to_bytes();
        let payload = b"installer-payload-bytes";
        let manifest = make_signed_manifest(
            &sk,
            "1.2.0",
            "https://updates.example.com/stable/1.2.0/installer.pkg",
            payload,
            None,
        );
        let json = serde_json::to_string(&manifest).unwrap();
        let dir = temp_test_dir("valid-check");

        let mut cfg = R2UpdaterConfig::new(
            Some("https://updates.example.com".into()),
            "1.0.0",
            dir.clone(),
        );
        cfg.verifying_key = vk;

        let updater = R2Updater::with_transport(cfg, Arc::new(MockTransport::new(json, vec![])));

        // Newer version returned
        let found = updater
            .check_at(UpdateChannel::Stable, 1_000, true)
            .await
            .unwrap();
        assert_eq!(found.as_ref().map(|m| m.version.as_str()), Some("1.2.0"));

        // Respects snoozeUntilMs
        updater.update_policy(None, 5_000);
        assert!(updater
            .check_at(UpdateChannel::Stable, 2_000, true)
            .await
            .unwrap()
            .is_none());

        // After snooze expires, respects skippedVersion
        updater.update_policy(Some("1.2.0".into()), 5_000);
        assert!(updater
            .check_at(UpdateChannel::Stable, 6_000, true)
            .await
            .unwrap()
            .is_none());

        // Same or older version returns Ok(None)
        let mut cfg_same =
            R2UpdaterConfig::new(Some("https://updates.example.com".into()), "1.2.0", dir);
        cfg_same.verifying_key = vk;
        let updater_same = R2Updater::with_transport(
            cfg_same,
            Arc::new(MockTransport::new(
                serde_json::to_string(&manifest).unwrap(),
                vec![],
            )),
        );
        assert!(updater_same
            .check_at(UpdateChannel::Stable, 1_000, true)
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn tampered_signature_rejected() {
        let sk = SigningKey::generate(&mut OsRng);
        let vk = sk.verifying_key().to_bytes();
        let mut manifest = make_signed_manifest(
            &sk,
            "1.3.0",
            "https://updates.example.com/stable/1.3.0/installer.pkg",
            b"good",
            None,
        );
        // Tamper notes after signing
        manifest.notes_md = "tampered notes".into();
        let json = serde_json::to_string(&manifest).unwrap();

        let mut cfg = R2UpdaterConfig::new(
            Some("https://updates.example.com".into()),
            "1.0.0",
            temp_test_dir("tamper"),
        );
        cfg.verifying_key = vk;

        let updater = R2Updater::with_transport(cfg, Arc::new(MockTransport::new(json, vec![])));
        let err = updater.check(UpdateChannel::Stable).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::UpdateVerifyFail);
    }

    #[tokio::test]
    async fn http_downgrade_and_non_https_urls_rejected() {
        // 1. Direct http:// base URL rejected
        let cfg_http = R2UpdaterConfig::new(
            Some("http://updates.example.com".into()),
            "1.0.0",
            temp_test_dir("http-base"),
        );
        let updater_http = R2Updater::new(cfg_http).unwrap();
        assert_eq!(
            updater_http
                .check(UpdateChannel::Stable)
                .await
                .unwrap_err()
                .code,
            ErrorCode::UpdateVerifyFail
        );

        // 2. HTTPS -> HTTP redirect downgrade rejected
        let cfg_redir = R2UpdaterConfig::new(
            Some("https://updates.example.com".into()),
            "1.0.0",
            temp_test_dir("http-redir"),
        );
        let updater_redir = R2Updater::with_transport(
            cfg_redir,
            Arc::new(MockTransport::with_redirect(
                "http://evil.example.com/latest.json",
            )),
        );
        assert_eq!(
            updater_redir
                .check(UpdateChannel::Stable)
                .await
                .unwrap_err()
                .code,
            ErrorCode::UpdateVerifyFail
        );

        // 3. Even a validly signed manifest pointing to an http:// asset URL is rejected
        let sk = SigningKey::generate(&mut OsRng);
        let vk = sk.verifying_key().to_bytes();
        let manifest = make_signed_manifest(
            &sk,
            "1.4.0",
            "http://updates.example.com/stable/1.4.0/installer.pkg",
            b"payload",
            None,
        );
        let mut cfg_asset = R2UpdaterConfig::new(
            Some("https://updates.example.com".into()),
            "1.0.0",
            temp_test_dir("http-asset"),
        );
        cfg_asset.verifying_key = vk;
        let updater_asset = R2Updater::with_transport(
            cfg_asset,
            Arc::new(MockTransport::new(
                serde_json::to_string(&manifest).unwrap(),
                vec![b"payload".to_vec()],
            )),
        );
        assert_eq!(
            updater_asset.download(&manifest).await.unwrap_err().code,
            ErrorCode::UpdateVerifyFail
        );
    }

    #[tokio::test]
    async fn download_success_verifies_size_sha256_and_progress() {
        let sk = SigningKey::generate(&mut OsRng);
        let vk = sk.verifying_key().to_bytes();
        let chunks = vec![
            b"hello-".to_vec(),
            b"lightlive-".to_vec(),
            b"installer".to_vec(),
        ];
        let full_payload: Vec<u8> = chunks.concat();
        let manifest = make_signed_manifest(
            &sk,
            "1.5.0",
            "https://updates.example.com/stable/1.5.0/installer.pkg",
            &full_payload,
            None,
        );
        let dir = temp_test_dir("dl-ok");

        let mut cfg = R2UpdaterConfig::new(
            Some("https://updates.example.com".into()),
            "1.0.0",
            dir.clone(),
        );
        cfg.verifying_key = vk;

        let updater = R2Updater::with_transport(
            cfg,
            Arc::new(MockTransport::new(
                serde_json::to_string(&manifest).unwrap(),
                chunks,
            )),
        );

        let seen_pcts = Arc::new(Mutex::new(Vec::new()));
        let seen_clone = Arc::clone(&seen_pcts);
        updater.set_progress_callback(Some(Arc::new(move |p| {
            seen_clone.lock().unwrap().push(p.percent);
        })));

        assert_eq!(
            updater.check(manifest.channel).await.unwrap(),
            Some(manifest.clone())
        );
        let final_path = updater.download(&manifest).await.unwrap();
        let final_pb = PathBuf::from(&final_path);
        assert!(final_pb.exists());
        assert_eq!(std::fs::read(&final_pb).unwrap(), full_payload);
        assert_eq!(*seen_pcts.lock().unwrap().last().unwrap(), 100);

        let (_, part, meta) = resolve_download_paths(
            &dir,
            manifest.channel,
            &manifest.assets[current_platform_key()].file_name,
        );
        assert!(!part.exists() && !meta.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn download_cancel_deletes_temp_part_file() {
        let sk = SigningKey::generate(&mut OsRng);
        let vk = sk.verifying_key().to_bytes();
        let chunks = vec![vec![0xAA; 1024], vec![0xBB; 1024], vec![0xCC; 1024]];
        let full_payload: Vec<u8> = chunks.concat();
        let manifest = make_signed_manifest(
            &sk,
            "1.6.0",
            "https://updates.example.com/stable/1.6.0/installer.pkg",
            &full_payload,
            None,
        );
        let dir = temp_test_dir("dl-cancel");

        let mut cfg = R2UpdaterConfig::new(
            Some("https://updates.example.com".into()),
            "1.0.0",
            dir.clone(),
        );
        cfg.verifying_key = vk;

        let mut transport = MockTransport::new(serde_json::to_string(&manifest).unwrap(), chunks);
        let dummy_flag = Arc::new(AtomicBool::new(false));
        transport.cancel_after_chunk = Some((1, Arc::clone(&dummy_flag)));

        let updater = R2Updater::with_transport(cfg, Arc::new(transport));
        // Wire real cancel flag via progress callback after first chunk
        let handle = updater.cancel_handle();
        updater.set_progress_callback(Some(Arc::new(move |_| {
            handle.store(true, Ordering::SeqCst);
        })));

        assert_eq!(
            updater.check(manifest.channel).await.unwrap(),
            Some(manifest.clone())
        );
        let err = updater.download(&manifest).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidState);

        let asset = &manifest.assets[current_platform_key()];
        let (final_path, part, meta) =
            resolve_download_paths(&dir, manifest.channel, &asset.file_name);
        assert!(!final_path.exists() && !part.exists() && !meta.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn sha256_mismatch_rejected_and_cleans_temp_file() {
        let sk = SigningKey::generate(&mut OsRng);
        let vk = sk.verifying_key().to_bytes();
        let payload = b"corrupted-installer-bytes";
        let wrong_sha = sha256_hex(b"expected-different-bytes");
        let manifest = make_signed_manifest(
            &sk,
            "1.7.0",
            "https://updates.example.com/stable/1.7.0/installer.pkg",
            payload,
            Some(wrong_sha),
        );
        let dir = temp_test_dir("sha-mismatch");

        let mut cfg = R2UpdaterConfig::new(
            Some("https://updates.example.com".into()),
            "1.0.0",
            dir.clone(),
        );
        cfg.verifying_key = vk;

        let updater = R2Updater::with_transport(
            cfg,
            Arc::new(MockTransport::new(
                serde_json::to_string(&manifest).unwrap(),
                vec![payload.to_vec()],
            )),
        );

        let progress = Arc::new(Mutex::new(Vec::new()));
        let seen = progress.clone();
        updater.set_progress_callback(Some(Arc::new(move |p| {
            seen.lock().unwrap().push(p.percent)
        })));
        assert_eq!(
            updater.check(manifest.channel).await.unwrap(),
            Some(manifest.clone())
        );
        let err = updater.download(&manifest).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::UpdateVerifyFail);

        assert!(!progress.lock().unwrap().contains(&100));

        let asset = &manifest.assets[current_platform_key()];
        let (final_path, part, meta) =
            resolve_download_paths(&dir, manifest.channel, &asset.file_name);
        assert!(!final_path.exists() && !part.exists() && !meta.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_a_complete_matching_response_can_resume() {
        assert_eq!(validate_content_range(Some("bytes 4-9/10"), 4).unwrap(), 10);
        for value in [
            None,
            Some("bytes 3-9/10"),
            Some("bytes 4-7/10"),
            Some("bytes 4-9/*"),
            Some("bytes */10"),
            Some("bytes 4-11/10"),
            Some("bytes 30-9/10"),
            Some("bytes +4-9/10"),
        ] {
            assert!(validate_content_range(value, 4).is_err());
        }
        assert!(validate_content_range(Some("bytes 0-9/10"), 0).is_err());
    }

    #[test]
    fn installer_names_are_portable_single_file_components() {
        for name in [
            "C:release.exe",
            "C:\\release.exe",
            "release.exe:fork",
            "con.exe",
            "NUL",
            "AUX.pkg",
            "release.pkg.",
            "image.pkg ",
            ".hidden",
            "sub/file.pkg",
            "LPT1.exe",
        ] {
            assert!(validate_safe_filename(name).is_err(), "{name}");
        }
        assert!(validate_safe_filename("LightLive-1.3.0-beta.1.pkg").is_ok());
    }

    #[tokio::test]
    async fn download_requires_last_successful_check_and_install_revalidates_its_artifact() {
        let sk = SigningKey::generate(&mut OsRng);
        let payload = b"fixture-data";
        let mk =
            |v| make_signed_manifest(&sk, v, "https://updates.example.test/app", payload, None);
        let available = mk("2.0.0");
        let equal = mk("1.0.0+build2");
        let dir = temp_test_dir("receipt");
        let mut cfg = R2UpdaterConfig::new(
            Some("https://updates.example.test".into()),
            "1.0.0",
            dir.clone(),
        );
        cfg.verifying_key = sk.verifying_key().to_bytes();
        let transport = Arc::new(MockTransport::new(
            serde_json::to_string(&available).unwrap(),
            vec![payload.to_vec()],
        ));
        let updater = R2Updater::with_transport(cfg, transport.clone());
        assert_eq!(
            updater.download(&available).await.unwrap_err().code,
            ErrorCode::UpdateVerifyFail
        );
        assert!(updater
            .check(UpdateChannel::Stable)
            .await
            .unwrap()
            .is_some());
        // Even a legitimately signed but nonselected release is not consent to download it.
        assert_eq!(
            updater.download(&mk("3.0.0")).await.unwrap_err().code,
            ErrorCode::UpdateVerifyFail
        );
        let path = PathBuf::from(updater.download(&available).await.unwrap());
        let asset = &available.assets[current_platform_key()];
        let stage = installer::stage_verified(&dir, UpdateChannel::Stable, &path, asset).unwrap();
        assert_ne!(stage.path(), path);
        assert_eq!(std::fs::read(stage.path()).unwrap(), payload);
        let stage_dir = stage.path().parent().unwrap().to_owned();
        drop(stage);
        assert!(!stage_dir.exists());
        let other = dir.join("other.pkg");
        std::fs::write(&other, payload).unwrap();
        assert_eq!(
            updater
                .install_and_restart(other.to_str().unwrap())
                .await
                .unwrap_err()
                .code,
            ErrorCode::UpdateVerifyFail
        );
        // Same length, different contents; no operating-system handoff is possible.
        std::fs::write(&path, vec![0; payload.len()]).unwrap();
        assert_eq!(
            updater
                .install_and_restart(path.to_str().unwrap())
                .await
                .unwrap_err()
                .code,
            ErrorCode::UpdateVerifyFail
        );
        #[cfg(unix)]
        {
            std::fs::remove_file(&path).unwrap();
            std::os::unix::fs::symlink(&other, &path).unwrap();
            assert_eq!(
                updater
                    .install_and_restart(path.to_str().unwrap())
                    .await
                    .unwrap_err()
                    .code,
                ErrorCode::UpdateVerifyFail
            );
        }
        *transport.manifest_body.lock().unwrap() = Some(serde_json::to_string(&equal).unwrap());
        assert!(updater
            .check(UpdateChannel::Stable)
            .await
            .unwrap()
            .is_none());
        assert_eq!(
            updater.download(&equal).await.unwrap_err().code,
            ErrorCode::UpdateVerifyFail
        );
        assert_eq!(
            updater.download(&available).await.unwrap_err().code,
            ErrorCode::UpdateVerifyFail
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn stalled_download_can_be_cancelled_without_clobbering_a_second_operation() {
        struct WaitingTransport(String, tokio::sync::Notify);
        #[async_trait]
        impl HttpTransport for WaitingTransport {
            async fn fetch_text(&self, _: &Url) -> Result<String, LlError> {
                Ok(self.0.clone())
            }
            async fn download_stream(&self, _: &Url) -> Result<ByteStream, LlError> {
                self.1.notify_one();
                Ok(Box::pin(futures_util::stream::pending()))
            }
        }
        let sk = SigningKey::generate(&mut OsRng);
        let manifest = make_signed_manifest(
            &sk,
            "2.0.0",
            "https://updates.example.test/app",
            b"fixture",
            None,
        );
        let dir = temp_test_dir("stalled");
        let mut cfg = R2UpdaterConfig::new(
            Some("https://updates.example.test".into()),
            "1.0.0",
            dir.clone(),
        );
        cfg.verifying_key = sk.verifying_key().to_bytes();
        let transport = Arc::new(WaitingTransport(
            serde_json::to_string(&manifest).unwrap(),
            Default::default(),
        ));
        let updater = Arc::new(R2Updater::with_transport(cfg, transport.clone()));
        updater.check(UpdateChannel::Stable).await.unwrap();
        let task = tokio::spawn({
            let u = updater.clone();
            let m = manifest.clone();
            async move { u.download(&m).await }
        });
        tokio::time::timeout(std::time::Duration::from_secs(3), transport.1.notified())
            .await
            .unwrap();
        assert_eq!(
            updater.download(&manifest).await.unwrap_err().code,
            ErrorCode::InvalidState
        );
        tokio::time::timeout(std::time::Duration::from_secs(3), updater.cancel_download())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            task.await.unwrap().unwrap_err().code,
            ErrorCode::InvalidState
        );
        let (final_path, part, meta) = resolve_download_paths(
            &dir,
            manifest.channel,
            &manifest.assets[current_platform_key()].file_name,
        );
        assert!(!final_path.exists() && !part.exists() && !meta.exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn cancelling_after_a_written_chunk_closes_partial_handles_and_can_retry() {
        struct PausedAfterChunk {
            manifest: String,
            payload: Vec<u8>,
            attempts: std::sync::atomic::AtomicUsize,
        }
        #[async_trait]
        impl HttpTransport for PausedAfterChunk {
            async fn fetch_text(&self, _: &Url) -> Result<String, LlError> {
                Ok(self.manifest.clone())
            }
            async fn download_stream(&self, _: &Url) -> Result<ByteStream, LlError> {
                if self.attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                    Ok(Box::pin(
                        futures_util::stream::iter(vec![Ok(self.payload[..128 * 1024].to_vec())])
                            .chain(futures_util::stream::pending()),
                    ))
                } else {
                    Ok(Box::pin(futures_util::stream::iter(vec![Ok(self
                        .payload
                        .clone())])))
                }
            }
        }
        let sk = SigningKey::generate(&mut OsRng);
        let payload = vec![0x5C; 256 * 1024];
        let manifest = make_signed_manifest(
            &sk,
            "2.0.0",
            "https://updates.example.test/file",
            &payload,
            None,
        );
        let dir = temp_test_dir("cancel-after-chunk");
        let mut cfg = R2UpdaterConfig::new(
            Some("https://updates.example.test".into()),
            "1.0.0",
            dir.clone(),
        );
        cfg.verifying_key = sk.verifying_key().to_bytes();
        let transport = Arc::new(PausedAfterChunk {
            manifest: serde_json::to_string(&manifest).unwrap(),
            payload: payload.clone(),
            attempts: Default::default(),
        });
        let updater = Arc::new(R2Updater::with_transport_and_disk_probe(
            cfg,
            transport.clone(),
            Arc::new(MockDiskSpaceProbe::new(100 * 1024 * 1024)),
        ));
        updater.check(UpdateChannel::Stable).await.unwrap();
        let first_chunk = Arc::new(tokio::sync::Notify::new());
        let notify = first_chunk.clone();
        updater.set_progress_callback(Some(Arc::new(move |p| {
            if p.downloaded_bytes == 128 * 1024 {
                notify.notify_one();
            }
        })));
        let task = tokio::spawn({
            let u = updater.clone();
            let m = manifest.clone();
            async move { u.download(&m).await }
        });
        tokio::time::timeout(std::time::Duration::from_secs(8), first_chunk.notified())
            .await
            .unwrap();
        let (final_path, part, meta) = resolve_download_paths(
            &dir,
            manifest.channel,
            &manifest.assets[current_platform_key()].file_name,
        );
        assert!(part.exists() && meta.exists() && !final_path.exists());
        // The operation lock may only be released after all queued filesystem
        // operations and the underlying no-delete-share Windows handles close.
        tokio::time::timeout(std::time::Duration::from_secs(8), updater.cancel_download())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            task.await.unwrap().unwrap_err().code,
            ErrorCode::InvalidState
        );
        assert!(!part.exists() && !meta.exists() && !final_path.exists());
        assert!(updater.active_partial.read().unwrap().is_none());
        assert!(updater.verified.read().unwrap().is_none());
        let path = updater.download(&manifest).await.unwrap();
        assert_eq!(std::fs::read(path).unwrap(), payload);
        assert_eq!(transport.attempts.load(Ordering::SeqCst), 2);
        assert!(!part.exists() && !meta.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn platform_installer_command_validation() {
        #[cfg(target_os = "macos")]
        {
            let (prog, args) =
                build_installer_command(Path::new("/tmp/LightLive-1.0.0-macOS-arm64.pkg")).unwrap();
            assert_eq!(prog, "/usr/bin/open");
            assert_eq!(args, vec!["/tmp/LightLive-1.0.0-macOS-arm64.pkg"]);
            assert_eq!(
                build_installer_command(Path::new("/tmp/bad.sh"))
                    .unwrap_err()
                    .code,
                ErrorCode::UpdateVerifyFail
            );
        }
        #[cfg(target_os = "windows")]
        {
            let (prog, args) = build_installer_command(Path::new(
                "C:\\Temp\\LightLive-1.0.0-Windows-x64-setup.exe",
            ))
            .unwrap();
            assert_eq!(prog, "C:\\Temp\\LightLive-1.0.0-Windows-x64-setup.exe");
            assert!(args.is_empty());
        }
    }

    fn decode_base64_simple(input: &str) -> Vec<u8> {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut vals = Vec::new();
        for b in input.bytes() {
            if b.is_ascii_whitespace() || b == b'=' {
                continue;
            }
            let pos = TABLE
                .iter()
                .position(|&c| c == b)
                .expect("valid base64 char");
            vals.push(pos as u8);
        }
        let mut out = Vec::new();
        for chunk in vals.chunks(4) {
            if chunk.len() >= 2 {
                out.push((chunk[0] << 2) | (chunk[1] >> 4));
            }
            if chunk.len() >= 3 {
                out.push((chunk[1] << 4) | (chunk[2] >> 2));
            }
            if chunk.len() == 4 {
                out.push((chunk[2] << 6) | chunk[3]);
            }
        }
        out
    }

    #[test]
    fn production_ed25519_pubkey_is_valid_and_matches_spki_pem() {
        use ed25519_dalek::VerifyingKey;

        let vk = VerifyingKey::from_bytes(&DEFAULT_UPDATE_PUBKEY)
            .expect("DEFAULT_UPDATE_PUBKEY must be a valid Ed25519 verifying key");
        assert_eq!(vk.to_bytes(), DEFAULT_UPDATE_PUBKEY);

        let pem_body: String = DEFAULT_UPDATE_PUBKEY_PEM
            .lines()
            .filter(|line| !line.starts_with("-----"))
            .collect();
        let der = decode_base64_simple(&pem_body);
        // Ed25519 SPKI DER is 12-byte ASN.1 header + 32-byte raw public key = 44 bytes.
        assert_eq!(der.len(), 44);
        assert_eq!(&der[12..], &DEFAULT_UPDATE_PUBKEY);

        let prod_cfg = R2UpdaterConfig::production_default("3.0.0", temp_test_dir("prod-cfg"));
        assert_eq!(
            prod_cfg.base_url.as_deref(),
            Some(DEFAULT_R2_PUBLIC_BASE_URL)
        );
        assert_eq!(prod_cfg.verifying_key, DEFAULT_UPDATE_PUBKEY);
        assert!(ensure_https_url(DEFAULT_R2_PUBLIC_BASE_URL).is_ok());
    }

    struct RangeMockTransport {
        manifest: String,
        payload: Vec<u8>,
        chunk_size: usize,
        fail_first_attempt_after_chunks: Mutex<Option<usize>>,
        honor_range: bool,
        seen_start_bytes: Mutex<Vec<u64>>,
    }

    impl RangeMockTransport {
        fn new(
            manifest: &UpdateManifest,
            payload: Vec<u8>,
            chunk_size: usize,
            fail_first_attempt_after_chunks: Option<usize>,
            honor_range: bool,
        ) -> Self {
            Self {
                manifest: serde_json::to_string(manifest).unwrap(),
                payload,
                chunk_size,
                fail_first_attempt_after_chunks: Mutex::new(fail_first_attempt_after_chunks),
                honor_range,
                seen_start_bytes: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl HttpTransport for RangeMockTransport {
        async fn fetch_text(&self, _url: &Url) -> Result<String, LlError> {
            Ok(self.manifest.clone())
        }

        async fn download_stream(&self, url: &Url) -> Result<ByteStream, LlError> {
            Ok(self.download_range_stream(url, 0).await?.stream)
        }

        async fn download_range_stream(
            &self,
            url: &Url,
            start_byte: u64,
        ) -> Result<RangeDownloadStream, LlError> {
            ensure_https_url(url.as_str())?;
            self.seen_start_bytes.lock().unwrap().push(start_byte);

            let (effective_start, status_partial) = if start_byte > 0 && self.honor_range {
                (start_byte as usize, true)
            } else {
                (0usize, false)
            };

            let slice = &self.payload[effective_start..];
            let fail_after = self.fail_first_attempt_after_chunks.lock().unwrap().take();

            let mut items: Vec<Result<Vec<u8>, LlError>> = Vec::new();
            for (idx, chunk) in slice.chunks(self.chunk_size).enumerate() {
                if fail_after == Some(idx) {
                    items.push(Err(LlError::with_detail(
                        ErrorCode::Internal,
                        "simulated transient TCP reset",
                    )));
                    break;
                }
                items.push(Ok(chunk.to_vec()));
            }

            Ok(RangeDownloadStream {
                stream: Box::pin(futures_util::stream::iter(items)),
                resumed_from: if status_partial { start_byte } else { 0 },
                status_partial,
                total: status_partial.then_some(self.payload.len() as u64),
            })
        }
    }

    fn make_signed_manifest_for_channel(
        sk: &SigningKey,
        channel: UpdateChannel,
        version: &str,
        asset_url: &str,
        payload: &[u8],
    ) -> UpdateManifest {
        let mut manifest = make_signed_manifest(sk, version, asset_url, payload, None);
        manifest.channel = channel;
        manifest.signature_ed25519 = None;
        sign_update_manifest(&mut manifest, sk).expect("re-sign channel manifest");
        manifest
    }

    #[tokio::test]
    async fn download_resumable_recovers_after_transient_error_with_206() {
        let sk = SigningKey::generate(&mut OsRng);
        let vk = sk.verifying_key().to_bytes();
        let payload: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
        let manifest = make_signed_manifest_for_channel(
            &sk,
            UpdateChannel::Stable,
            "3.1.0",
            "https://updates.example.com/stable/3.1.0/installer.pkg",
            &payload,
        );
        let dir = temp_test_dir("resume-206");

        let mut cfg = R2UpdaterConfig::new(
            Some("https://updates.example.com".into()),
            "3.0.0",
            dir.clone(),
        );
        cfg.verifying_key = vk;

        let transport = Arc::new(RangeMockTransport::new(
            &manifest,
            payload.clone(),
            2_000,
            Some(2), // fail after 2 chunks (4_000 bytes written)
            true,
        ));
        let disk_probe = Arc::new(MockDiskSpaceProbe::new(100 * 1024 * 1024));
        let updater = R2Updater::with_transport_and_disk_probe(cfg, transport.clone(), disk_probe);

        // Attempt 1 fails with transient network error; `.part` + `.part.meta.json` MUST remain.
        assert_eq!(
            updater.check(manifest.channel).await.unwrap(),
            Some(manifest.clone())
        );
        let err = updater.download_resumable(&manifest).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::Internal);

        let asset = &manifest.assets[current_platform_key()];
        let (final_path, part_path, meta_path) =
            resolve_download_paths(&dir, UpdateChannel::Stable, &asset.file_name);
        assert!(part_path.exists());
        assert!(meta_path.exists());
        assert_eq!(std::fs::metadata(&part_path).unwrap().len(), 4_000);
        assert!(!final_path.exists());

        // Attempt 2 resumes from byte 4_000 via Range 206 and completes with valid SHA-256.
        let resumed_events = Arc::new(Mutex::new(Vec::new()));
        let resumed_clone = Arc::clone(&resumed_events);
        updater.set_progress_callback(Some(Arc::new(move |p| {
            resumed_clone.lock().unwrap().push(p);
        })));

        let saved_path = updater.download_resumable(&manifest).await.unwrap();
        assert_eq!(PathBuf::from(&saved_path), final_path);
        assert_eq!(std::fs::read(&final_path).unwrap(), payload);
        assert!(!part_path.exists());
        assert!(!meta_path.exists());
        assert_eq!(*transport.seen_start_bytes.lock().unwrap(), vec![0, 4_000]);

        let events = resumed_events.lock().unwrap();
        assert!(events.iter().all(|p| p.resumed_from_bytes == 4_000));
        assert_eq!(events.last().unwrap().percent, 100);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn malformed_or_truncated_resume_never_produces_a_verified_installer() {
        // Exercise the same signed manifest, range validator, partial-file and
        // receipt pipeline as production, using a local deterministic transport.
        struct BadResumeTransport {
            manifest: String,
            header: &'static str,
            body: Vec<u8>,
            requests: Mutex<Vec<u64>>,
        }
        #[async_trait]
        impl HttpTransport for BadResumeTransport {
            async fn fetch_text(&self, _: &Url) -> Result<String, LlError> {
                Ok(self.manifest.clone())
            }
            async fn download_stream(&self, url: &Url) -> Result<ByteStream, LlError> {
                Ok(self.download_range_stream(url, 0).await?.stream)
            }
            async fn download_range_stream(
                &self,
                _: &Url,
                start_byte: u64,
            ) -> Result<RangeDownloadStream, LlError> {
                self.requests.lock().unwrap().push(start_byte);
                let total = validate_content_range(Some(self.header), start_byte)?;
                Ok(RangeDownloadStream {
                    stream: Box::pin(futures_util::stream::iter(vec![Ok(self.body.clone())])),
                    resumed_from: start_byte,
                    status_partial: true,
                    total: Some(total),
                })
            }
        }
        let sk = SigningKey::generate(&mut OsRng);
        let payload = b"0123456789";
        let manifest = make_signed_manifest(
            &sk,
            "2.0.0",
            "https://updates.example.test/file",
            payload,
            None,
        );
        let asset = &manifest.assets[current_platform_key()];
        for (case, header, body) in [
            ("wrong-offset", "bytes 3-9/10", &payload[4..]),
            ("wrong-extent", "bytes 4-10/11", &payload[4..]),
            ("short-body", "bytes 4-9/10", &payload[4..9]),
            ("long-body", "bytes 4-9/10", &payload[3..]),
        ] {
            let dir = temp_test_dir(case);
            let mut cfg = R2UpdaterConfig::new(
                Some("https://updates.example.test".into()),
                "1.0.0",
                dir.clone(),
            );
            cfg.verifying_key = sk.verifying_key().to_bytes();
            let transport = Arc::new(BadResumeTransport {
                manifest: serde_json::to_string(&manifest).unwrap(),
                header,
                body: body.to_vec(),
                requests: Mutex::default(),
            });
            let updater = R2Updater::with_transport_and_disk_probe(
                cfg,
                transport.clone(),
                Arc::new(MockDiskSpaceProbe::new(100 * 1024 * 1024)),
            );
            assert_eq!(
                updater.check(UpdateChannel::Stable).await.unwrap(),
                Some(manifest.clone())
            );
            let (final_path, part, meta) =
                resolve_download_paths(&dir, manifest.channel, &asset.file_name);
            std::fs::create_dir_all(part.parent().unwrap()).unwrap();
            std::fs::write(&part, &payload[..4]).unwrap();
            std::fs::write(
                &meta,
                PartMetadata::from_manifest_asset(&manifest, asset)
                    .to_json_string()
                    .unwrap(),
            )
            .unwrap();
            let events = Arc::new(Mutex::new(Vec::new()));
            let captured = events.clone();
            updater
                .set_progress_callback(Some(Arc::new(move |p| captured.lock().unwrap().push(p))));
            assert_eq!(
                updater.download(&manifest).await.unwrap_err().code,
                ErrorCode::UpdateVerifyFail,
                "{case}"
            );
            assert_eq!(*transport.requests.lock().unwrap(), vec![4], "{case}");
            assert!(
                !final_path.exists() && !part.exists() && !meta.exists(),
                "{case}"
            );
            assert!(updater.verified.read().unwrap().is_none(), "{case}");
            assert!(
                events.lock().unwrap().iter().all(|p| p.percent < 100),
                "{case}"
            );
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[tokio::test]
    async fn switching_to_beta_invalidates_previously_verified_stable_selection() {
        let sk = SigningKey::generate(&mut OsRng);
        let payload = b"inert updater fixture";
        let mut stable = make_signed_manifest_for_channel(
            &sk,
            UpdateChannel::Stable,
            "2.0.0",
            "https://updates.example.test/stable/file",
            payload,
        );
        // The unsupported extension guarantees even a regression in the receipt
        // gate cannot run an installer on the host. Assert the exact gate error.
        stable
            .assets
            .get_mut(current_platform_key())
            .unwrap()
            .file_name = "stable.fixture".into();
        stable.signature_ed25519 = None;
        sign_update_manifest(&mut stable, &sk).unwrap();
        let beta = make_signed_manifest_for_channel(
            &sk,
            UpdateChannel::Beta,
            "2.1.0-beta.1",
            "https://updates.example.test/beta/file",
            payload,
        );
        let dir = temp_test_dir("switch-verified-channel");
        let mut cfg = R2UpdaterConfig::new(
            Some("https://updates.example.test".into()),
            "1.0.0",
            dir.clone(),
        );
        cfg.verifying_key = sk.verifying_key().to_bytes();
        let transport = Arc::new(MockTransport::new(
            serde_json::to_string(&stable).unwrap(),
            vec![payload.to_vec()],
        ));
        let updater = R2Updater::with_transport_and_disk_probe(
            cfg,
            transport.clone(),
            Arc::new(MockDiskSpaceProbe::new(100 * 1024 * 1024)),
        );
        assert_eq!(
            updater.check(UpdateChannel::Stable).await.unwrap(),
            Some(stable.clone())
        );
        let path = updater.download(&stable).await.unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), payload);
        assert!(updater.verified.read().unwrap().is_some());
        *transport.manifest_body.lock().unwrap() = Some(serde_json::to_string(&beta).unwrap());
        assert_eq!(
            updater.check(UpdateChannel::Beta).await.unwrap(),
            Some(beta.clone())
        );
        assert_eq!(
            updater.download(&stable).await.unwrap_err().code,
            ErrorCode::UpdateVerifyFail
        );
        let err = updater.install_and_restart(&path).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::UpdateVerifyFail);
        assert_eq!(
            err.detail.as_deref(),
            Some("no verified installer is ready")
        );
        assert_eq!(std::fs::read(&path).unwrap(), payload); // stale file still exists; authorization does not.
        assert!(updater.verified.read().unwrap().is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn download_resumable_restarts_cleanly_when_server_returns_200() {
        let sk = SigningKey::generate(&mut OsRng);
        let vk = sk.verifying_key().to_bytes();
        let payload: Vec<u8> = (0..6_000u32).map(|i| ((i * 7) % 256) as u8).collect();
        let manifest = make_signed_manifest_for_channel(
            &sk,
            UpdateChannel::Stable,
            "3.2.0",
            "https://updates.example.com/stable/3.2.0/installer.pkg",
            &payload,
        );
        let dir = temp_test_dir("resume-200");

        let mut cfg = R2UpdaterConfig::new(
            Some("https://updates.example.com".into()),
            "3.0.0",
            dir.clone(),
        );
        cfg.verifying_key = vk;

        let transport = Arc::new(RangeMockTransport::new(
            &manifest,
            payload.clone(),
            2_000,
            Some(1), // interrupt after 2_000 bytes
            false,   // server ignores Range and responds 200 OK
        ));
        let disk_probe = Arc::new(MockDiskSpaceProbe::new(100 * 1024 * 1024));
        let updater = R2Updater::with_transport_and_disk_probe(cfg, transport.clone(), disk_probe);

        assert_eq!(
            updater.check(manifest.channel).await.unwrap(),
            Some(manifest.clone())
        );
        assert!(updater.download_resumable(&manifest).await.is_err());
        let saved = updater.download_resumable(&manifest).await.unwrap();
        assert_eq!(std::fs::read(&saved).unwrap(), payload);
        assert_eq!(*transport.seen_start_bytes.lock().unwrap(), vec![0, 2_000]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn download_resumable_rejects_low_disk_space_before_network_io() {
        let sk = SigningKey::generate(&mut OsRng);
        let vk = sk.verifying_key().to_bytes();
        let payload = vec![0x42u8; 4096];
        let manifest = make_signed_manifest_for_channel(
            &sk,
            UpdateChannel::Stable,
            "3.3.0",
            "https://updates.example.com/stable/3.3.0/installer.pkg",
            &payload,
        );
        let dir = temp_test_dir("low-disk");

        let mut cfg = R2UpdaterConfig::new(
            Some("https://updates.example.com".into()),
            "3.0.0",
            dir.clone(),
        );
        cfg.verifying_key = vk;

        let transport = Arc::new(RangeMockTransport::new(
            &manifest, payload, 1024, None, true,
        ));
        // Only 1 MiB free (< 16 MiB headroom)
        let low_disk = Arc::new(MockDiskSpaceProbe::new(1024 * 1024));
        let updater = R2Updater::with_transport_and_disk_probe(cfg, transport.clone(), low_disk);

        assert_eq!(
            updater.check(manifest.channel).await.unwrap(),
            Some(manifest.clone())
        );
        let err = updater.download_resumable(&manifest).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidState);
        assert!(err
            .detail
            .as_deref()
            .unwrap_or_default()
            .contains("insufficient disk space"));
        // Must reject before making any network request.
        assert!(transport.seen_start_bytes.lock().unwrap().is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn multi_channel_isolation_and_stale_part_purge() {
        let sk = SigningKey::generate(&mut OsRng);
        let vk = sk.verifying_key().to_bytes();
        let stable_payload = b"stable-channel-installer-bytes".to_vec();
        let beta_payload = b"beta-channel-installer-bytes-v2".to_vec();

        let stable_manifest = make_signed_manifest_for_channel(
            &sk,
            UpdateChannel::Stable,
            "3.4.0",
            "https://updates.example.com/stable/3.4.0/installer.pkg",
            &stable_payload,
        );
        let beta_manifest = make_signed_manifest_for_channel(
            &sk,
            UpdateChannel::Beta,
            "3.4.0-beta.1",
            "https://updates.example.com/beta/3.4.0-beta.1/installer.pkg",
            &beta_payload,
        );
        let dir = temp_test_dir("channel-iso");

        let mut cfg = R2UpdaterConfig::new(
            Some("https://updates.example.com".into()),
            "3.0.0",
            dir.clone(),
        );
        cfg.verifying_key = vk;

        // 1. Checking Stable channel with a Beta manifest MUST be rejected.
        let beta_json = serde_json::to_string(&beta_manifest).unwrap();
        let updater_check = R2Updater::with_transport_and_disk_probe(
            cfg.clone(),
            Arc::new(MockTransport::new(beta_json, vec![])),
            Arc::new(MockDiskSpaceProbe::new(100 * 1024 * 1024)),
        );
        let err = updater_check
            .check_at(UpdateChannel::Stable, 1_000, false)
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::UpdateVerifyFail);

        // 2. download_for_channel(Beta, &stable_manifest) MUST reject cross-channel manifest.
        let transport_beta = Arc::new(RangeMockTransport::new(
            &beta_manifest,
            beta_payload.clone(),
            8,
            None,
            true,
        ));
        let updater_dl = R2Updater::with_transport_and_disk_probe(
            cfg,
            transport_beta.clone(),
            Arc::new(MockDiskSpaceProbe::new(100 * 1024 * 1024)),
        );
        let cross_err = updater_dl
            .download_for_channel(UpdateChannel::Beta, &stable_manifest)
            .await
            .unwrap_err();
        assert_eq!(cross_err.code, ErrorCode::UpdateVerifyFail);

        // 3. Seed a mismatched `.part` + `.part.meta.json` tagged as `stable` inside `beta/` dir;
        // downloading beta MUST purge it and start cleanly from byte 0!
        let beta_asset = &beta_manifest.assets[current_platform_key()];
        let (beta_final, beta_part, beta_meta) =
            resolve_download_paths(&dir, UpdateChannel::Beta, &beta_asset.file_name);
        std::fs::create_dir_all(beta_part.parent().unwrap()).unwrap();
        std::fs::write(&beta_part, b"contaminated-stable-bytes").unwrap();
        let wrong_meta = PartMetadata {
            version: beta_manifest.version.clone(),
            channel: UpdateChannel::Stable, // wrong channel!
            sha256: beta_asset.sha256.clone(),
            size_bytes: beta_asset.size_bytes,
        };
        std::fs::write(&beta_meta, wrong_meta.to_json_string().unwrap()).unwrap();

        assert_eq!(
            updater_dl.check(UpdateChannel::Beta).await.unwrap(),
            Some(beta_manifest.clone())
        );
        let saved_beta = updater_dl
            .download_for_channel(UpdateChannel::Beta, &beta_manifest)
            .await
            .unwrap();
        assert_eq!(PathBuf::from(&saved_beta), beta_final);
        assert!(saved_beta.contains("beta"));
        assert_eq!(std::fs::read(&beta_final).unwrap(), beta_payload);
        // Must have requested byte 0, NOT resumed from contaminated partial bytes.
        assert_eq!(*transport_beta.seen_start_bytes.lock().unwrap(), vec![0]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn cancel_download_after_interruption_cleans_part_and_meta() {
        let sk = SigningKey::generate(&mut OsRng);
        let vk = sk.verifying_key().to_bytes();
        let payload = vec![0x7Au8; 6_000];
        let manifest = make_signed_manifest_for_channel(
            &sk,
            UpdateChannel::Stable,
            "3.5.0",
            "https://updates.example.com/stable/3.5.0/installer.pkg",
            &payload,
        );
        let dir = temp_test_dir("cancel-paused");

        let mut cfg = R2UpdaterConfig::new(
            Some("https://updates.example.com".into()),
            "3.0.0",
            dir.clone(),
        );
        cfg.verifying_key = vk;

        let transport = Arc::new(RangeMockTransport::new(
            &manifest,
            payload,
            2_000,
            Some(1),
            true,
        ));
        let updater = R2Updater::with_transport_and_disk_probe(
            cfg,
            transport,
            Arc::new(MockDiskSpaceProbe::new(100 * 1024 * 1024)),
        );

        assert_eq!(
            updater.check(manifest.channel).await.unwrap(),
            Some(manifest.clone())
        );
        assert!(updater.download_resumable(&manifest).await.is_err());
        let asset = &manifest.assets[current_platform_key()];
        let (_, part_path, meta_path) =
            resolve_download_paths(&dir, UpdateChannel::Stable, &asset.file_name);
        assert!(part_path.exists());
        assert!(meta_path.exists());

        updater.cancel_download().await.unwrap();
        assert!(!part_path.exists());
        assert!(!meta_path.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
