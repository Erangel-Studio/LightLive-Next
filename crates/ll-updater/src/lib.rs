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
use reqwest::redirect::Policy;
use reqwest::{Client, Url};
use semver::Version;
use sha2::{Digest, Sha256};
use tokio::fs;
use tokio::io::AsyncWriteExt;
use tracing::{info, warn};

pub use ll_proto::UpdaterPort;

/// Placeholder production Ed25519 verifying key embedded in the binary.
/// Release builds override this at compile time via `LL_UPDATE_PUBKEY_HEX` or runtime config.
pub const DEFAULT_UPDATE_PUBKEY: [u8; 32] = [
    0x71, 0x4b, 0x92, 0xe8, 0x10, 0x33, 0x5c, 0xa4, 0x2f, 0x89, 0xd1, 0x67, 0x45, 0xbc, 0xef, 0x01,
    0x19, 0x82, 0x34, 0x76, 0xab, 0xcd, 0xef, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd,
];

/// Progress event emitted during streaming installer download.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DownloadProgress {
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
    pub percent: u8,
}

pub type ProgressCallback = Arc<dyn Fn(DownloadProgress) + Send + Sync>;

pub type ByteStream = Pin<Box<dyn Stream<Item = Result<Vec<u8>, LlError>> + Send>>;

/// Abstract HTTP transport so production uses `reqwest` (rustls + HTTPS-only redirect policy)
/// while unit tests can deterministically exercise redirects, stream cancellation, and tamper cases.
#[async_trait]
pub trait HttpTransport: Send + Sync {
    async fn fetch_text(&self, url: &Url) -> Result<String, LlError>;
    async fn download_stream(&self, url: &Url) -> Result<ByteStream, LlError>;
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
        let resp = self.client.get(url.clone()).send().await.map_err(|e| {
            let msg = e.to_string();
            if msg.contains("downgrade") || msg.contains("https") || e.is_redirect() {
                LlError::with_detail(ErrorCode::UpdateVerifyFail, msg)
            } else {
                LlError::with_detail(ErrorCode::Internal, format!("manifest fetch failed: {msg}"))
            }
        })?;
        ensure_https_url(resp.url().as_str())?;
        if !resp.status().is_success() {
            return Err(LlError::with_detail(
                ErrorCode::Internal,
                format!("manifest HTTP {}", resp.status()),
            ));
        }
        resp.text().await.map_err(|e| {
            LlError::with_detail(ErrorCode::Internal, format!("manifest read failed: {e}"))
        })
    }

    async fn download_stream(&self, url: &Url) -> Result<ByteStream, LlError> {
        ensure_https_url(url.as_str())?;
        let resp = self.client.get(url.clone()).send().await.map_err(|e| {
            let msg = e.to_string();
            if msg.contains("downgrade") || msg.contains("https") || e.is_redirect() {
                LlError::with_detail(ErrorCode::UpdateVerifyFail, msg)
            } else {
                LlError::with_detail(ErrorCode::Internal, format!("download failed: {msg}"))
            }
        })?;
        ensure_https_url(resp.url().as_str())?;
        if !resp.status().is_success() {
            return Err(LlError::with_detail(
                ErrorCode::Internal,
                format!("download HTTP {}", resp.status()),
            ));
        }
        let stream = resp.bytes_stream().map(|res| {
            res.map(|b| b.to_vec())
                .map_err(|e| LlError::with_detail(ErrorCode::Internal, format!("stream read: {e}")))
        });
        Ok(Box::pin(stream))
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
    pub fn new(base_url: Option<String>, current_version: impl Into<String>, download_dir: PathBuf) -> Self {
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
}

/// Cloudflare R2 in-app updater implementing [`UpdaterPort`].
pub struct R2Updater {
    config: R2UpdaterConfig,
    transport: Arc<dyn HttpTransport>,
    policy: RwLock<UpdatePolicyState>,
    progress_cb: RwLock<Option<ProgressCallback>>,
    cancel_flag: Arc<AtomicBool>,
}

impl R2Updater {
    pub fn new(config: R2UpdaterConfig) -> Result<Self, LlError> {
        let transport = Arc::new(ReqwestHttpsTransport::new()?);
        Ok(Self::with_transport(config, transport))
    }

    pub fn with_transport(config: R2UpdaterConfig, transport: Arc<dyn HttpTransport>) -> Self {
        let policy = UpdatePolicyState {
            skipped_version: config.skipped_version.clone(),
            snooze_until_ms: config.snooze_until_ms,
        };
        Self {
            config,
            transport,
            policy: RwLock::new(policy),
            progress_cb: RwLock::new(None),
            cancel_flag: Arc::new(AtomicBool::new(false)),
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
                format!("unsupported manifest schema_version={}", manifest.schema_version),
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
        let url = self.resolve_manifest_url(channel)?;

        if respect_skip_snooze {
            let snooze_until = self
                .policy
                .read()
                .map(|p| p.snooze_until_ms)
                .unwrap_or(0);
            if snooze_until > 0 && now_ms < snooze_until {
                return Ok(None);
            }
        }

        let body = self.transport.fetch_text(&url).await?;
        let manifest: UpdateManifest = serde_json::from_str(&body).map_err(|e| {
            LlError::with_detail(
                ErrorCode::UpdateVerifyFail,
                format!("invalid manifest JSON: {e}"),
            )
        })?;

        self.validate_manifest_and_asset(&manifest, Some(channel))?;

        let current_ver = Version::parse(self.config.current_version.trim()).map_err(|e| {
            LlError::with_detail(
                ErrorCode::Internal,
                format!("invalid local version: {e}"),
            )
        })?;
        let remote_ver = Version::parse(manifest.version.trim()).map_err(|e| {
            LlError::with_detail(
                ErrorCode::UpdateVerifyFail,
                format!("invalid manifest semver: {e}"),
            )
        })?;

        if remote_ver <= current_ver {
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

        Ok(Some(manifest))
    }

    fn emit_progress(&self, downloaded: u64, total: u64) {
        let pct = downloaded
            .saturating_mul(100)
            .checked_div(total)
            .unwrap_or(0)
            .min(100) as u8;
        if let Ok(guard) = self.progress_cb.read() {
            if let Some(cb) = guard.as_ref() {
                cb(DownloadProgress {
                    downloaded_bytes: downloaded,
                    total_bytes: total,
                    percent: pct,
                });
            }
        }
    }
}

#[async_trait]
impl UpdaterPort for R2Updater {
    async fn check(&self, channel: UpdateChannel) -> Result<Option<UpdateManifest>, LlError> {
        self.check_at(channel, Self::now_ms(), true).await
    }

    async fn download(&self, manifest: &UpdateManifest) -> Result<String, LlError> {
        // Re-verify manifest signature and asset URL before touching disk or network.
        let asset = self.validate_manifest_and_asset(manifest, None)?;
        let asset_url = ensure_https_url(&asset.url)?;

        self.cancel_flag.store(false, Ordering::SeqCst);

        fs::create_dir_all(&self.config.download_dir)
            .await
            .map_err(|e| {
                LlError::with_detail(ErrorCode::Internal, format!("create download dir: {e}"))
            })?;

        let final_path = self.config.download_dir.join(&asset.file_name);
        let part_path = self
            .config
            .download_dir
            .join(format!("{}.part", asset.file_name));

        // Clean any leftover partial file before starting fresh.
        let _ = fs::remove_file(&part_path).await;

        let mut stream = self.transport.download_stream(&asset_url).await?;
        let mut file = fs::File::create(&part_path).await.map_err(|e| {
            LlError::with_detail(ErrorCode::Internal, format!("create temp file: {e}"))
        })?;

        let mut hasher = Sha256::new();
        let mut written: u64 = 0;

        while let Some(chunk_res) = stream.next().await {
            if self.cancel_flag.load(Ordering::SeqCst) {
                drop(file);
                let _ = fs::remove_file(&part_path).await;
                return Err(LlError::with_detail(
                    ErrorCode::InvalidState,
                    "download cancelled by user",
                ));
            }

            let chunk = match chunk_res {
                Ok(c) => c,
                Err(e) => {
                    drop(file);
                    let _ = fs::remove_file(&part_path).await;
                    return Err(e);
                }
            };

            written = written.saturating_add(chunk.len() as u64);
            if written > asset.size_bytes {
                drop(file);
                let _ = fs::remove_file(&part_path).await;
                return Err(LlError::with_detail(
                    ErrorCode::UpdateVerifyFail,
                    format!(
                        "downloaded size exceeded manifest sizeBytes ({written} > {})",
                        asset.size_bytes
                    ),
                ));
            }

            if let Err(e) = file.write_all(&chunk).await {
                drop(file);
                let _ = fs::remove_file(&part_path).await;
                return Err(LlError::with_detail(
                    ErrorCode::Internal,
                    format!("write temp file: {e}"),
                ));
            }
            hasher.update(&chunk);
            self.emit_progress(written, asset.size_bytes);
        }

        if self.cancel_flag.load(Ordering::SeqCst) {
            drop(file);
            let _ = fs::remove_file(&part_path).await;
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                "download cancelled by user",
            ));
        }

        if let Err(e) = file.flush().await {
            drop(file);
            let _ = fs::remove_file(&part_path).await;
            return Err(LlError::with_detail(
                ErrorCode::Internal,
                format!("flush temp file: {e}"),
            ));
        }
        if let Err(e) = file.sync_all().await {
            drop(file);
            let _ = fs::remove_file(&part_path).await;
            return Err(LlError::with_detail(
                ErrorCode::Internal,
                format!("sync temp file: {e}"),
            ));
        }
        drop(file);

        if written != asset.size_bytes {
            let _ = fs::remove_file(&part_path).await;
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
            let _ = fs::remove_file(&part_path).await;
            return Err(LlError::with_detail(
                ErrorCode::UpdateVerifyFail,
                "SHA-256 verification failed",
            ));
        }

        fs::rename(&part_path, &final_path).await.map_err(|e| {
            LlError::with_detail(ErrorCode::Internal, format!("rename installer: {e}"))
        })?;

        info!(path = %final_path.display(), version = %manifest.version, "verified update installer ready");
        Ok(final_path.to_string_lossy().into_owned())
    }

    async fn cancel_download(&self) -> Result<(), LlError> {
        self.cancel_flag.store(true, Ordering::SeqCst);
        Ok(())
    }

    async fn install_and_restart(&self, installer_path: &str) -> Result<(), LlError> {
        launch_platform_installer(Path::new(installer_path))
    }
}

fn validate_safe_filename(name: &str) -> Result<(), LlError> {
    if name.is_empty()
        || name.contains('/')
        || name.contains('\\')
        || name.contains("..")
        || name.contains('\0')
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
        Ok(("open".to_owned(), vec![path_str.to_owned()]))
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
pub fn launch_platform_installer(installer_path: &Path) -> Result<(), LlError> {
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

        let updater =
            R2Updater::with_transport(cfg, Arc::new(MockTransport::new(json, vec![])));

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
        let mut cfg_same = R2UpdaterConfig::new(
            Some("https://updates.example.com".into()),
            "1.2.0",
            dir,
        );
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

        let updater =
            R2Updater::with_transport(cfg, Arc::new(MockTransport::new(json, vec![])));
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
        let chunks = vec![b"hello-".to_vec(), b"lightlive-".to_vec(), b"installer".to_vec()];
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

        let final_path = updater.download(&manifest).await.unwrap();
        let final_pb = PathBuf::from(&final_path);
        assert!(final_pb.exists());
        assert_eq!(std::fs::read(&final_pb).unwrap(), full_payload);
        assert_eq!(*seen_pcts.lock().unwrap().last().unwrap(), 100);

        // No leftover .part file
        let part_pb = dir.join(format!(
            "{}.part",
            manifest.assets[current_platform_key()].file_name
        ));
        assert!(!part_pb.exists());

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

        let err = updater.download(&manifest).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidState);

        let asset = &manifest.assets[current_platform_key()];
        assert!(!dir.join(format!("{}.part", asset.file_name)).exists());
        assert!(!dir.join(&asset.file_name).exists());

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

        let err = updater.download(&manifest).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::UpdateVerifyFail);

        let asset = &manifest.assets[current_platform_key()];
        assert!(!dir.join(format!("{}.part", asset.file_name)).exists());
        assert!(!dir.join(&asset.file_name).exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn platform_installer_command_validation() {
        #[cfg(target_os = "macos")]
        {
            let (prog, args) =
                build_installer_command(Path::new("/tmp/LightLive-1.0.0-macOS-arm64.pkg")).unwrap();
            assert_eq!(prog, "open");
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
            let (prog, args) =
                build_installer_command(Path::new("C:\\Temp\\LightLive-1.0.0-Windows-x64-setup.exe"))
                    .unwrap();
            assert_eq!(prog, "C:\\Temp\\LightLive-1.0.0-Windows-x64-setup.exe");
            assert!(args.is_empty());
        }
    }
}
