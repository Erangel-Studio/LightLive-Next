//! Resumable HTTP `Range` download support, disk space preflight, and multi-channel isolation.
//!
//! Design guarantees (V3-06):
//! - Pre-download disk space check requires `asset.size_bytes * 2 + 16 MiB` headroom before
//!   writing temporary installer bytes.
//! - Partial downloads store a companion `<file>.part.meta.json` recording
//!   `{ version, channel, sha256, sizeBytes }`.
//! - Channel isolation: downloads live under `<download_dir>/<channel>/` and any `.part` whose
//!   metadata mismatches `(version, channel, sha256, sizeBytes)` is purged so `stable` and `beta`
//!   never cross-contaminate.
//! - On transient network errors during download, `.part` and `.part.meta.json` are preserved so
//!   the next attempt resumes via HTTP `Range: bytes=<offset>-`.
//! - On explicit cancellation or verification failure (size/SHA-256 mismatch), `.part` and
//!   `.part.meta.json` are cleanly deleted.

use std::path::{Path, PathBuf};

use ll_proto::{ErrorCode, LlError, UpdateAsset, UpdateChannel, UpdateManifest};
use serde_json::{json, Value};

use crate::{channel_segment, ByteStream};

/// Extra disk headroom required on top of `2 * asset.size_bytes` (for `.part` + installer unpack).
pub const DISK_HEADROOM_BYTES: u64 = 16 * 1024 * 1024;

/// Response returned by [`crate::HttpTransport::download_range_stream`].
pub struct RangeDownloadStream {
    pub stream: ByteStream,
    /// Byte offset from which `stream` begins (0 when server ignored `Range` with `200 OK`).
    pub resumed_from: u64,
    /// `true` when the server responded with `206 Partial Content`.
    pub status_partial: bool,
    /// Full resource length from a validated HTTP Content-Range, absent for 200.
    pub total: Option<u64>,
}

/// Result of checking available free disk space prior to downloading an update asset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiskSpacePreflightResult {
    pub available_bytes: u64,
    pub required_bytes: u64,
    pub sufficient: bool,
}

/// Platform-safe disk space probe trait (mockable for deterministic unit tests).
pub trait DiskSpaceProbe: Send + Sync {
    fn available_bytes(&self, dir: &Path) -> Result<u64, LlError>;
}

/// Production disk space probe using POSIX `df -Pk` on Unix (zero `unsafe` code).
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemDiskSpaceProbe;

impl DiskSpaceProbe for SystemDiskSpaceProbe {
    fn available_bytes(&self, dir: &Path) -> Result<u64, LlError> {
        #[cfg(unix)]
        {
            unix_available_disk_bytes(dir)
        }
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
            let target = dir.ancestors().find(|p| p.is_dir()).ok_or_else(|| {
                LlError::with_detail(ErrorCode::Internal, "no existing download directory")
            })?;
            let mut wide: Vec<u16> = target.as_os_str().encode_wide().collect();
            if wide.contains(&0) {
                return Err(LlError::with_detail(
                    ErrorCode::Internal,
                    "invalid disk path",
                ));
            }
            wide.push(0);
            let mut available = 0;
            // SAFETY: NUL-terminated UTF-16 and writable u64 out-parameter live for the call;
            // both unused outputs are optional under the Win32 contract.
            let ok = unsafe {
                GetDiskFreeSpaceExW(
                    wide.as_ptr(),
                    &mut available,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                Err(LlError::with_detail(
                    ErrorCode::Internal,
                    format!("disk probe: {}", std::io::Error::last_os_error()),
                ))
            } else {
                Ok(available)
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = dir;
            Err(LlError::with_detail(
                ErrorCode::Internal,
                "unsupported disk space probe",
            ))
        }
    }
}

/// Deterministic mock probe for unit tests verifying low-disk rejection and sufficient-disk paths.
#[derive(Debug, Clone, Copy)]
pub struct MockDiskSpaceProbe {
    pub available_bytes: u64,
}

impl MockDiskSpaceProbe {
    pub const fn new(available_bytes: u64) -> Self {
        Self { available_bytes }
    }
}

impl DiskSpaceProbe for MockDiskSpaceProbe {
    fn available_bytes(&self, _dir: &Path) -> Result<u64, LlError> {
        Ok(self.available_bytes)
    }
}

/// Computes the minimum free bytes required before starting a download:
/// `asset_size_bytes * 2 + 16 MiB`.
pub const fn required_download_space_bytes(asset_size_bytes: u64) -> u64 {
    asset_size_bytes
        .saturating_mul(2)
        .saturating_add(DISK_HEADROOM_BYTES)
}

/// Checks whether `dir` has at least `asset_size_bytes * 2 + 16 MiB` free space.
/// Returns `Err(ErrorCode::InvalidState)` with detailed byte counts when space is insufficient.
pub fn check_disk_space_preflight(
    probe: &dyn DiskSpaceProbe,
    dir: &Path,
    asset_size_bytes: u64,
) -> Result<DiskSpacePreflightResult, LlError> {
    let required_bytes = required_download_space_bytes(asset_size_bytes);
    let available_bytes = probe.available_bytes(dir)?;
    let sufficient = available_bytes >= required_bytes;
    if !sufficient {
        return Err(LlError::with_detail(
            ErrorCode::InvalidState,
            format!(
                "insufficient disk space for update download: available={available_bytes} bytes, required={required_bytes} bytes"
            ),
        ));
    }
    Ok(DiskSpacePreflightResult {
        available_bytes,
        required_bytes,
        sufficient,
    })
}

#[cfg(unix)]
fn unix_available_disk_bytes(dir: &Path) -> Result<u64, LlError> {
    // Walk up to the nearest existing ancestor if `dir` has not been created yet.
    let mut target = dir.to_path_buf();
    while !target.exists() {
        match target.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => target = parent.to_path_buf(),
            _ => {
                target = PathBuf::from("/");
                break;
            }
        }
    }

    let output = std::process::Command::new("df")
        .arg("-Pk")
        .arg(&target)
        .output()
        .map_err(|e| {
            LlError::with_detail(ErrorCode::Internal, format!("disk space probe failed: {e}"))
        })?;

    if !output.status.success() {
        return Err(LlError::with_detail(
            ErrorCode::Internal,
            format!("df -Pk exited with status {}", output.status),
        ));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_df_pk_available_bytes(&stdout).ok_or_else(|| {
        LlError::with_detail(
            ErrorCode::Internal,
            "failed to parse available disk space from df -Pk output",
        )
    })
}

/// Parses available bytes from POSIX `df -Pk` output.
/// Format: `Filesystem 1024-blocks Used Available Capacity Mounted on`
#[cfg(any(unix, test))]
pub(crate) fn parse_df_pk_available_bytes(stdout: &str) -> Option<u64> {
    let data_line = stdout.lines().rev().find(|line| !line.trim().is_empty())?;
    let tokens: Vec<&str> = data_line.split_whitespace().collect();
    // Locate the Capacity% column (e.g. "63%"); the token immediately before it is Available (1K blocks).
    let cap_idx = tokens.iter().position(|t| t.ends_with('%'))?;
    if cap_idx == 0 {
        return None;
    }
    let avail_kib: u64 = tokens[cap_idx - 1].parse().ok()?;
    Some(avail_kib.saturating_mul(1024))
}

/// Metadata stored alongside `<installer>.part` as `<installer>.part.meta.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartMetadata {
    pub version: String,
    pub channel: UpdateChannel,
    pub sha256: String,
    pub size_bytes: u64,
}

impl PartMetadata {
    pub fn from_manifest_asset(manifest: &UpdateManifest, asset: &UpdateAsset) -> Self {
        Self {
            version: manifest.version.clone(),
            channel: manifest.channel,
            sha256: asset.sha256.to_ascii_lowercase(),
            size_bytes: asset.size_bytes,
        }
    }

    /// Strict match on `(version, channel, sha256, sizeBytes)` so channels/versions never cross-contaminate.
    pub fn matches(&self, manifest: &UpdateManifest, asset: &UpdateAsset) -> bool {
        self.version == manifest.version
            && self.channel == manifest.channel
            && self.sha256.eq_ignore_ascii_case(&asset.sha256)
            && self.size_bytes == asset.size_bytes
    }

    pub fn to_json_string(&self) -> Result<String, LlError> {
        let value = json!({
            "version": self.version,
            "channel": channel_segment(self.channel),
            "sha256": self.sha256.to_ascii_lowercase(),
            "sizeBytes": self.size_bytes,
        });
        serde_json::to_string_pretty(&value).map_err(|e| {
            LlError::with_detail(ErrorCode::Internal, format!("serialize part metadata: {e}"))
        })
    }

    pub fn from_json_str(raw: &str) -> Option<Self> {
        let val: Value = serde_json::from_str(raw).ok()?;
        let obj = val.as_object()?;
        let version = obj.get("version")?.as_str()?.to_owned();
        let channel = match obj.get("channel")?.as_str()? {
            "stable" => UpdateChannel::Stable,
            "beta" => UpdateChannel::Beta,
            _ => return None,
        };
        let sha256 = obj.get("sha256")?.as_str()?.to_ascii_lowercase();
        let size_bytes = obj.get("sizeBytes")?.as_u64()?;
        if version.is_empty() || sha256.len() != 64 || size_bytes == 0 {
            return None;
        }
        Some(Self {
            version,
            channel,
            sha256,
            size_bytes,
        })
    }
}

/// Returns the channel-isolated download directory (`<download_dir>/<channel>`).
pub fn channel_download_dir(download_dir: &Path, channel: UpdateChannel) -> PathBuf {
    download_dir.join(channel_segment(channel))
}

/// Returns `(final_path, part_path, meta_path)` inside `<download_dir>/<channel>/`.
pub fn resolve_download_paths(
    download_dir: &Path,
    channel: UpdateChannel,
    file_name: &str,
) -> (PathBuf, PathBuf, PathBuf) {
    let dir = channel_download_dir(download_dir, channel);
    let final_path = dir.join(file_name);
    let part_path = dir.join(format!("{file_name}.part"));
    let meta_path = dir.join(format!("{file_name}.part.meta.json"));
    (final_path, part_path, meta_path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_space_preflight_formula_and_mock_probe() {
        let asset_size = 50 * 1024 * 1024; // 50 MiB
        let required = required_download_space_bytes(asset_size);
        assert_eq!(required, 100 * 1024 * 1024 + 16 * 1024 * 1024);

        let low_probe = MockDiskSpaceProbe::new(required - 1);
        let err = check_disk_space_preflight(&low_probe, Path::new("/tmp"), asset_size)
            .expect_err("must reject insufficient disk space");
        assert_eq!(err.code, ErrorCode::InvalidState);
        assert!(err
            .detail
            .as_deref()
            .unwrap_or_default()
            .contains("insufficient disk space"));

        let ok_probe = MockDiskSpaceProbe::new(required);
        let res = check_disk_space_preflight(&ok_probe, Path::new("/tmp"), asset_size).unwrap();
        assert!(res.sufficient);
        assert_eq!(res.available_bytes, required);
        assert_eq!(res.required_bytes, required);
    }

    #[test]
    fn parse_df_pk_handles_spaces_in_mount_point() {
        let sample = "\
Filesystem     1024-blocks      Used Available Capacity Mounted on
/dev/disk3s5     482797652 292114952 178548344      63% /Users/test/Application Support/LightLive
";
        assert_eq!(
            parse_df_pk_available_bytes(sample),
            Some(178_548_344_u64 * 1024)
        );
    }

    #[test]
    fn part_metadata_json_roundtrip_and_channel_mismatch() {
        let meta = PartMetadata {
            version: "2.1.0".to_owned(),
            channel: UpdateChannel::Stable,
            sha256: "a".repeat(64),
            size_bytes: 12345,
        };
        let encoded = meta.to_json_string().unwrap();
        let decoded = PartMetadata::from_json_str(&encoded).unwrap();
        assert_eq!(decoded, meta);

        let asset = UpdateAsset {
            file_name: "LightLive-2.1.0.pkg".to_owned(),
            url: "https://example.com/a.pkg".to_owned(),
            size_bytes: 12345,
            sha256: "A".repeat(64),
        };
        let mut manifest = UpdateManifest {
            schema_version: 1,
            channel: UpdateChannel::Stable,
            version: "2.1.0".to_owned(),
            published_at_ms: 1,
            notes_md: String::new(),
            assets: Default::default(),
            signature_ed25519: None,
        };
        assert!(decoded.matches(&manifest, &asset));

        // Switching channel MUST NOT match
        manifest.channel = UpdateChannel::Beta;
        assert!(!decoded.matches(&manifest, &asset));
    }
}
