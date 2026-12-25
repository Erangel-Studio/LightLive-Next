//! Constrain updates to regular files beneath the configured channel directory.
//! Only a newly-created private copy reverified against the selected signed asset
//! can reach the platform handoff; the caller's path is never executed directly.
use super::{channel_download_dir, verify_error};
use ll_proto::{LlError, UpdateAsset, UpdateChannel};
use rand::{rngs::OsRng, RngCore};
use sha2::{Digest, Sha256};
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};

fn io_error(e: std::io::Error) -> LlError {
    verify_error(&format!("cannot safely access updater file: {e}"))
}

fn linked(m: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // Also reject junctions, mount points and other reparse tags.
        m.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        m.file_type().is_symlink()
    }
}

fn private_dir_builder() -> fs::DirBuilder {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = fs::DirBuilder::new();
        builder.mode(0o700);
        builder
    }
    #[cfg(not(unix))]
    {
        fs::DirBuilder::new()
    }
}

pub(super) fn prepare_channel(root: &Path, ch: UpdateChannel) -> Result<(), LlError> {
    fs::create_dir_all(root).map_err(io_error)?;
    let m = fs::symlink_metadata(root).map_err(io_error)?;
    if linked(&m) || !m.is_dir() {
        return Err(verify_error("unsafe update root"));
    }
    let builder = private_dir_builder();
    match builder.create(
        root.canonicalize()
            .map_err(io_error)?
            .join(super::channel_segment(ch)),
    ) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
        Err(e) => return Err(io_error(e)),
    }
    checked_channel(root, ch).map(|_| ())
}

/// Only remove direct children of an actual configured channel. In particular,
/// cancelling an interrupted download must not follow a replaced parent directory.
pub(super) fn remove_artifact(root: &Path, path: &Path) {
    let _ = remove_artifact_checked(root, path);
}

pub(super) fn remove_artifact_checked(root: &Path, path: &Path) -> Result<(), LlError> {
    for ch in [UpdateChannel::Stable, UpdateChannel::Beta] {
        if path.parent() == Some(channel_download_dir(root, ch).as_path()) {
            let dir = checked_channel(root, ch)?;
            let name = path
                .file_name()
                .ok_or_else(|| verify_error("invalid update artifact path"))?;
            return match fs::remove_file(dir.join(name)) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
                Err(e) => Err(io_error(e)),
            };
        }
    }
    Err(verify_error("artifact outside trusted update directory"))
}

pub(super) fn read_metadata(path: &Path) -> Option<String> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    let mut f = protected_open(path, opts).ok()?.take(16_385);
    let mut buf = String::new();
    f.read_to_string(&mut buf).ok()?;
    (buf.len() <= 16_384).then_some(buf)
}

pub(super) fn checked_channel(root: &Path, ch: UpdateChannel) -> Result<PathBuf, LlError> {
    let dir = channel_download_dir(root, ch);
    for path in [root, &dir] {
        let m = fs::symlink_metadata(path).map_err(io_error)?;
        if linked(&m) || !m.is_dir() {
            return Err(verify_error("unsafe update directory"));
        }
    }
    let canonical = dir.canonicalize().map_err(io_error)?;
    let expected = root
        .canonicalize()
        .map_err(io_error)?
        .join(super::channel_segment(ch));
    if canonical != expected {
        return Err(verify_error("update directory outside trusted root"));
    }
    Ok(canonical)
}

fn regular(m: &Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        !linked(m) && m.is_file() && m.nlink() == 1
    }
    #[cfg(not(unix))]
    {
        !linked(m) && m.is_file()
    }
}

pub(super) fn check_file_entry(path: &Path) -> Result<(), LlError> {
    match fs::symlink_metadata(path) {
        Ok(m) if regular(&m) => Ok(()),
        Ok(_) => Err(verify_error(
            "update artifact must be a regular, nonlinked file",
        )),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(io_error(e)),
    }
}

fn protected_open(path: &Path, mut opts: OpenOptions) -> Result<File, LlError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // No write/delete sharing while validating or handing the file to the installer.
        opts.share_mode(1).custom_flags(0x0020_0000); // FILE_FLAG_OPEN_REPARSE_POINT
    }
    let file = opts.open(path).map_err(io_error)?;
    if !regular(&file.metadata().map_err(io_error)?) {
        return Err(verify_error("invalid update artifact"));
    }
    #[cfg(windows)]
    {
        use std::{mem::MaybeUninit, os::windows::io::AsRawHandle};
        use windows_sys::Win32::Storage::FileSystem::{
            GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
        };
        let mut info = MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
        // SAFETY: file owns a valid handle and the output is read only after successful initialization.
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) } == 0 {
            return Err(io_error(std::io::Error::last_os_error()));
        }
        // SAFETY: GetFileInformationByHandle succeeded above.
        if unsafe { info.assume_init() }.nNumberOfLinks != 1 {
            return Err(verify_error("multiply-linked installer"));
        }
    }
    Ok(file)
}

pub(super) fn open_part(path: &Path, resume: bool) -> Result<tokio::fs::File, LlError> {
    let mut opts = OpenOptions::new();
    if resume {
        opts.read(true).append(true);
    } else {
        opts.write(true).create_new(true);
    }
    Ok(tokio::fs::File::from_std(protected_open(path, opts)?))
}

pub(super) struct StagedInstaller {
    dir: PathBuf,
    path: PathBuf,
    reader: Option<File>,
    keep: bool,
}
impl StagedInstaller {
    pub(super) fn path(&self) -> &Path {
        &self.path
    }
    pub(super) fn keep_for_installer(mut self) {
        self.keep = true;
    }
}
impl Drop for StagedInstaller {
    fn drop(&mut self) {
        self.reader.take();
        if !self.keep {
            let _ = fs::remove_file(&self.path);
            let _ = fs::remove_dir(&self.dir);
        }
    }
}

pub(super) fn stage_verified(
    root: &Path,
    ch: UpdateChannel,
    receipt_path: &Path,
    asset: &UpdateAsset,
) -> Result<StagedInstaller, LlError> {
    super::validate_safe_filename(&asset.file_name)?;
    let dir = checked_channel(root, ch)?;
    let expected = channel_download_dir(root, ch).join(&asset.file_name);
    if receipt_path != expected {
        return Err(verify_error("installer does not match signed location"));
    }
    check_file_entry(&expected)?;
    let mut rd = OpenOptions::new();
    rd.read(true);
    let mut source = protected_open(&dir.join(&asset.file_name), rd)?;
    if source.metadata().map_err(io_error)?.len() != asset.size_bytes {
        return Err(verify_error("installer size changed"));
    }

    let mut nonce = [0; 16];
    OsRng
        .try_fill_bytes(&mut nonce)
        .map_err(|_| verify_error("cannot allocate private staging path"))?;
    let staging = dir.join(format!(".handoff-{}", hex::encode(nonce)));
    let builder = private_dir_builder();
    builder.create(&staging).map_err(io_error)?;
    let mut result = StagedInstaller {
        path: staging.join(&asset.file_name),
        dir: staging,
        reader: None,
        keep: false,
    };
    let mut wr = OpenOptions::new();
    wr.write(true).create_new(true);
    let mut target = protected_open(&result.path, wr)?;
    let mut total = 0u64;
    let mut digest = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = source.read(&mut buf).map_err(io_error)?;
        if n == 0 {
            break;
        }
        total = total
            .checked_add(n as u64)
            .filter(|n| *n <= asset.size_bytes)
            .ok_or_else(|| verify_error("installer too large"))?;
        target.write_all(&buf[..n]).map_err(io_error)?;
        digest.update(&buf[..n]);
    }
    if total != asset.size_bytes
        || !hex::encode(digest.finalize()).eq_ignore_ascii_case(&asset.sha256)
    {
        return Err(verify_error(
            "staged installer does not match the signed asset",
        ));
    }
    target.sync_all().map_err(io_error)?;
    drop(target);
    let mut reader = OpenOptions::new();
    reader.read(true);
    let mut reader = protected_open(&result.path, reader)?;
    let mut staged_digest = Sha256::new();
    let mut staged_size = 0u64;
    loop {
        let n = reader.read(&mut buf).map_err(io_error)?;
        if n == 0 {
            break;
        }
        staged_size = staged_size
            .checked_add(n as u64)
            .filter(|n| *n <= asset.size_bytes)
            .ok_or_else(|| verify_error("staging file grew"))?;
        staged_digest.update(&buf[..n]);
    }
    if staged_size != asset.size_bytes
        || !hex::encode(staged_digest.finalize()).eq_ignore_ascii_case(&asset.sha256)
    {
        return Err(verify_error("installer staging file changed"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let handle = reader.metadata().map_err(io_error)?;
        let named = fs::symlink_metadata(&result.path).map_err(io_error)?;
        if handle.dev() != named.dev() || handle.ino() != named.ino() || !regular(&named) {
            return Err(verify_error("staged installer was replaced"));
        }
    }
    result.reader = Some(reader);
    if result.path.canonicalize().map_err(io_error)? != result.path
        || checked_channel(root, ch)? != dir
    {
        return Err(verify_error("staged installer location changed"));
    }
    Ok(result)
}
