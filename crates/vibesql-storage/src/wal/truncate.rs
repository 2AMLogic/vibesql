// ============================================================================
// WAL Truncation
// ============================================================================
//
// Provides functionality to truncate the WAL after a successful checkpoint.
// This reclaims disk space by removing entries that are no longer needed
// for recovery (they've been persisted in a checkpoint).
//
// ## Strategy
//
// After a checkpoint at LSN N, we can safely remove all WAL entries with
// LSN <= N, since the checkpoint contains all state up to that point.
//
// However, we keep a small buffer of entries after the checkpoint LSN for
// safety, in case of any race conditions during checkpoint creation.
//
// ## Implementation
//
// WAL truncation works by:
// 1. Reading the WAL to find entries after the truncation point
// 2. Writing those entries to a new WAL file
// 3. Atomically replacing the old WAL with the new one

use std::{
    fs::{self, File, Metadata},
    io::{self, BufReader, BufWriter, Read, Write},
    path::{Path, PathBuf},
};

use crate::{
    wal::{
        durable_fs,
        entry::{Lsn, WalEntry},
        format::{WalHeader, BASE_WAL_VERSION, VERSION_OFFSET, WAL_HEADER_SIZE, WAL_VERSION},
        reader::{find_recovery_point, ReadResult, WalReader},
        writer::WalWriter,
    },
    StorageError,
};

/// Default number of entries to keep after checkpoint LSN (safety buffer)
pub const DEFAULT_SAFETY_BUFFER: u64 = 100;

/// Result of a WAL truncation operation
#[derive(Debug, Clone)]
pub struct TruncateResult {
    /// Number of entries removed
    pub entries_removed: u64,
    /// Number of entries kept
    pub entries_kept: u64,
    /// Bytes saved (approximate)
    pub bytes_saved: u64,
    /// LSN of the oldest entry in the new WAL
    pub oldest_lsn: Option<Lsn>,
    /// LSN of the newest entry in the new WAL
    pub newest_lsn: Option<Lsn>,
}

/// Truncate a WAL file, removing entries up to and including the checkpoint LSN
///
/// # Arguments
/// * `wal_path` - Path to the WAL file
/// * `checkpoint_lsn` - LSN of the checkpoint; entries with LSN <= this will be removed
/// * `safety_buffer` - Number of extra entries to keep after checkpoint_lsn (default: 100)
///
/// # Returns
/// Information about what was truncated
///
/// # Atomicity and durability
/// The replacement WAL is published with temp-file write → flush → fsync →
/// rename → parent-directory fsync (#6774), so after a successful return the
/// truncated WAL is durable at `wal_path`. A failure before the rename leaves
/// the original WAL untouched. A failure *after* the rename (directory fsync)
/// is reported as an error even though `wal_path` already names the new file.
///
/// # Live writers
/// This replaces the file at `wal_path` with a new inode. A process that still
/// holds the old WAL open for appending (e.g. a running
/// [`PersistenceEngine`](crate::wal::PersistenceEngine)) would keep writing to
/// the unlinked inode and lose those entries on crash (#6801). Truncate a WAL
/// owned by a live engine through
/// [`PersistenceEngine::truncate_wal`](crate::wal::PersistenceEngine::truncate_wal)
/// instead, which performs this on the writer thread and redirects the writer.
pub fn truncate_wal(
    wal_path: &Path,
    checkpoint_lsn: Lsn,
    safety_buffer: Option<u64>,
) -> Result<TruncateResult, StorageError> {
    truncate_wal_tracked(wal_path, checkpoint_lsn, safety_buffer, false)
        .map(|(result, _)| result)
        .map_err(|e| e.error)
}

/// How [`truncate_wal_tracked`] changed the file at the WAL pathname.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WalReplacement {
    /// Nothing was removed; the file is untouched.
    Unchanged,
    /// Every entry was removed and the file was cut back to its header in
    /// place (same inode). Not fsynced here — see [`truncate_wal_tracked`].
    TruncatedInPlace,
    /// A new file was renamed over the pathname (new inode).
    Renamed,
}

/// Error from [`truncate_wal_tracked`], recording whether `wal_path` was
/// already replaced by the new file when the failure happened.
#[derive(Debug)]
pub(crate) struct TruncateError {
    pub error: StorageError,
    /// `true` when the rename succeeded, i.e. `wal_path` now names the
    /// replacement WAL (a live writer must be redirected to it).
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub replaced: bool,
}

impl From<StorageError> for TruncateError {
    fn from(error: StorageError) -> Self {
        Self { error, replaced: false }
    }
}

/// [`truncate_wal`], additionally reporting how the WAL pathname was changed
/// (and, on error, whether it was already replaced). Used by the persistence
/// engine to decide whether its live writer must be redirected to a new inode.
///
/// With `allow_in_place`, a truncation that removes *every* entry cuts the
/// existing file back to its header (`set_len`) instead of publishing a new
/// file. This is only valid for the live engine, which (a) appends through an
/// `O_APPEND` handle that keeps writing at the new end of the same inode and
/// (b) covers the size change with its next durability barrier. The in-place
/// cut is deliberately not fsynced here: the removed entries are all covered by
/// the already-durable checkpoint, so if the cut is lost in a crash recovery
/// simply skips them again. This avoids two fsyncs (temp file + directory) on
/// the CLI's per-statement checkpoint path.
pub(crate) fn truncate_wal_tracked(
    wal_path: &Path,
    checkpoint_lsn: Lsn,
    safety_buffer: Option<u64>,
    allow_in_place: bool,
) -> Result<(TruncateResult, WalReplacement), TruncateError> {
    let safety_buffer = safety_buffer.unwrap_or(DEFAULT_SAFETY_BUFFER);

    // Calculate the cutoff LSN (keep entries after this)
    let cutoff_lsn = checkpoint_lsn.saturating_sub(safety_buffer);

    // Open the WAL and retain the source metadata for its replacement.
    let file = File::open(wal_path)
        .map_err(|e| StorageError::IoError(format!("Failed to open WAL: {}", e)))?;
    let metadata =
        file.metadata().map_err(|e| StorageError::IoError(format!("Failed to stat WAL: {}", e)))?;
    let original_size = metadata.len();
    let reader = BufReader::new(file);
    let mut wal_reader = WalReader::open(reader)?;

    // Collect entries to keep
    let mut entries_to_keep = Vec::new();
    let mut entries_removed = 0u64;

    loop {
        match wal_reader.read_entry()? {
            ReadResult::Entry(entry) => {
                if entry.lsn > cutoff_lsn {
                    entries_to_keep.push(entry);
                } else {
                    entries_removed += 1;
                }
            }
            ReadResult::Eof => break,
            ReadResult::Corruption { position } => {
                log::warn!("WAL corruption detected at position {} during truncation", position);
                break;
            }
        }
    }

    // If nothing to remove, no need to rewrite
    if entries_removed == 0 {
        return Ok((
            TruncateResult {
                entries_removed: 0,
                entries_kept: entries_to_keep.len() as u64,
                bytes_saved: 0,
                oldest_lsn: entries_to_keep.first().map(|e| e.lsn),
                newest_lsn: entries_to_keep.last().map(|e| e.lsn),
            },
            WalReplacement::Unchanged,
        ));
    }

    // Everything is covered by the checkpoint: cut the live file back to its
    // header in place (see the function docs for why this is crash-safe).
    if allow_in_place
        && entries_to_keep.is_empty()
        && wal_reader.header().version == BASE_WAL_VERSION
    {
        fs::OpenOptions::new()
            .write(true)
            .open(wal_path)
            .and_then(|f| f.set_len(WAL_HEADER_SIZE as u64))
            .map_err(|e| StorageError::IoError(format!("Failed to truncate WAL: {}", e)))?;
        log::info!("WAL truncated in place: removed {} entries", entries_removed);
        return Ok((
            TruncateResult {
                entries_removed,
                entries_kept: 0,
                bytes_saved: original_size.saturating_sub(WAL_HEADER_SIZE as u64),
                oldest_lsn: None,
                newest_lsn: None,
            },
            WalReplacement::TruncatedInPlace,
        ));
    }

    // Write new WAL with remaining entries, then fsync it before publishing.
    let (temp_path, new_size) = write_synced_wal(wal_path, &metadata, &entries_to_keep)?;

    // Atomically (and durably) replace old WAL with new one.
    durable_fs::publish_renamed(&temp_path, wal_path)
        .map_err(|e| TruncateError { error: e.error, replaced: e.replaced })?;

    let bytes_saved = original_size.saturating_sub(new_size);

    log::info!(
        "WAL truncated: removed {} entries, kept {}, saved {} bytes",
        entries_removed,
        entries_to_keep.len(),
        bytes_saved
    );

    Ok((
        TruncateResult {
            entries_removed,
            entries_kept: entries_to_keep.len() as u64,
            bytes_saved,
            oldest_lsn: entries_to_keep.first().map(|e| e.lsn),
            newest_lsn: entries_to_keep.last().map(|e| e.lsn),
        },
        WalReplacement::Renamed,
    ))
}

/// Create a private, exclusive sibling for a WAL replacement. If a crash
/// left a temp file behind (or a symlink occupies the name), choose a fresh
/// pathname; never open or remove someone else's file.
fn create_wal_replacement(wal_path: &Path) -> Result<(PathBuf, File), StorageError> {
    let base = wal_path.with_extension("wal.tmp");
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    (0u32..)
        .map(|n| {
            if n == 0 {
                base.clone()
            } else {
                let mut name = base.as_os_str().to_owned();
                name.push(format!(".{n}"));
                PathBuf::from(name)
            }
        })
        .find_map(|path| match options.open(&path) {
            Ok(file) => Some(Ok((path, file))),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => None,
            Err(e) => Some(Err(StorageError::IoError(format!(
                "Failed to create replacement WAL {}: {e}",
                path.display()
            )))),
        })
        .expect("unbounded name search always yields")
}

/// Preserve the original WAL's ownership and permissions before publication.
/// The replacement is private while data is being copied.
fn preserve_wal_permissions(file: &File, source: &Metadata) -> Result<(), StorageError> {
    let result = (|| -> io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::{fchown, MetadataExt};
            let replacement = file.metadata()?;
            if replacement.uid() != source.uid() || replacement.gid() != source.gid() {
                fchown(file, Some(source.uid()), Some(source.gid()))?;
            }
        }
        file.set_permissions(source.permissions())
    })();
    result.map_err(|e| StorageError::IoError(format!("Failed to preserve WAL permissions: {e}")))
}

/// Write and sync a fresh replacement WAL containing the given entries.
/// The returned temp file is ready for atomic publication. On failure only
/// the replacement created by this call is removed.
fn write_synced_wal(
    wal_path: &Path,
    metadata: &Metadata,
    entries: &[WalEntry],
) -> Result<(PathBuf, u64), StorageError> {
    let (temp_path, temp_file) = create_wal_replacement(wal_path)?;
    let result = (|| {
        let version = if entries.iter().any(|entry| entry.op.requires_v9()) {
            WAL_VERSION
        } else {
            BASE_WAL_VERSION
        };
        let mut wal_writer = WalWriter::create_with_version(BufWriter::new(temp_file), version)?;
        for entry in entries {
            wal_writer.append(entry)?;
        }
        wal_writer.flush()?;
        let file = wal_writer
            .into_inner()
            .into_inner()
            .map_err(|e| StorageError::IoError(format!("Failed to flush temp WAL: {}", e)))?;
        preserve_wal_permissions(&file, metadata)?;
        durable_fs::sync_temp_file(&file, &temp_path)?;
        file.metadata()
            .map(|m| m.len())
            .map_err(|e| StorageError::IoError(format!("Failed to stat temp WAL: {}", e)))
    })();
    match result {
        Ok(size) => Ok((temp_path, size)),
        Err(err) => {
            let _ = fs::remove_file(&temp_path);
            Err(err)
        }
    }
}

/// Promote the live v8 log before the first batch requiring v9. Only the
/// version tag changes: stream the existing frames verbatim so memory is
/// bounded and no acknowledged entry can be discarded as a torn tail.
pub(super) fn promote_wal_to_v9(path: &Path) -> Result<bool, StorageError> {
    let io_error =
        |e: io::Error| StorageError::IoError(format!("Promoting {}: {e}", path.display()));
    let mut source = File::open(path).map_err(io_error)?;
    let mut header = [0; WAL_HEADER_SIZE];
    source.read_exact(&mut header).map_err(io_error)?;
    match WalHeader::read(&mut &header[..])?.version {
        WAL_VERSION => return Ok(false),
        BASE_WAL_VERSION => {}
        version => {
            return Err(StorageError::IoError(format!("Expected a v8 WAL, found v{version}")))
        }
    }
    header[VERSION_OFFSET..VERSION_OFFSET + std::mem::size_of::<u32>()]
        .copy_from_slice(&WAL_VERSION.to_le_bytes());
    let metadata = source.metadata().map_err(io_error)?;
    let (temp_path, mut file) = create_wal_replacement(path)?;
    let result = (|| {
        file.write_all(&header).map_err(io_error)?;
        io::copy(&mut source, &mut file).map_err(io_error)?;
        preserve_wal_permissions(&file, &metadata)?;
        durable_fs::sync_temp_file(&file, &temp_path)
    })();
    drop(file);
    if let Err(err) = result {
        let _ = fs::remove_file(&temp_path);
        return Err(err);
    }
    durable_fs::publish_renamed(&temp_path, path).map_err(|e| e.error)?;
    Ok(true)
}

/// Upgrade pre-v8 layouts for append. A v8 file already carries all
/// required trailers. Schema-dependent or full-text operations promote it to v9.
///
/// Entries are decoded under the file's own (older) header version and
/// re-serialized in the current layout, so nothing already logged is lost.
/// Pre-v8 WALs require a layout upgrade before appending: the
/// reader decodes every entry with the file header's version, so a current-
/// layout entry appended under an old header would be decoded with the old
/// layout — e.g. a v6 `CreateIndex` would silently lose its index-definition
/// trailer and fall back to log-only replay (issue #6741).
///
/// Returns `Ok(true)` when the file was rewritten, `Ok(false)` when it was
/// already current (or missing / header-less). A torn/corrupt tail is dropped,
/// exactly as recovery would stop at it. The replacement is atomic and durable
/// (temp file + fsync + rename + directory fsync, #6774): an error before the
/// rename leaves the original WAL untouched; a directory-fsync error after the
/// rename is still reported.
pub fn upgrade_wal_to_current_version(wal_path: &Path) -> Result<bool, StorageError> {
    if fs::metadata(wal_path).map(|m| m.len() < WAL_HEADER_SIZE as u64).unwrap_or(true) {
        return Ok(false);
    }

    let file = File::open(wal_path)
        .map_err(|e| StorageError::IoError(format!("Failed to open WAL: {}", e)))?;
    let metadata =
        file.metadata().map_err(|e| StorageError::IoError(format!("Failed to stat WAL: {}", e)))?;
    let mut wal_reader = WalReader::open(BufReader::new(file))?;
    let old_version = wal_reader.header().version;
    if old_version >= BASE_WAL_VERSION {
        return Ok(false);
    }

    let mut entries = Vec::new();
    loop {
        match wal_reader.read_entry()? {
            ReadResult::Entry(entry) => entries.push(entry),
            ReadResult::Eof => break,
            ReadResult::Corruption { position } => {
                log::warn!(
                    "WAL corruption detected at position {} during format upgrade; \
                     dropping the torn tail",
                    position
                );
                break;
            }
        }
    }

    let (temp_path, _) = write_synced_wal(wal_path, &metadata, &entries)?;
    durable_fs::publish_renamed(&temp_path, wal_path).map_err(|e| e.error)?;

    log::info!(
        "WAL format upgraded from v{} to v{} ({} entries rewritten)",
        old_version,
        BASE_WAL_VERSION,
        entries.len()
    );
    Ok(true)
}

/// Truncate WAL in-place by seeking and truncating (more efficient for large files)
///
/// This is an alternative implementation that truncates the file in-place
/// rather than copying entries. It's more efficient but slightly more complex.
///
/// Note: This requires finding the file position of the first entry to keep,
/// which means we still need to read through the entries, but we don't need
/// to copy them.
pub fn truncate_wal_inplace(
    wal_path: &Path,
    checkpoint_lsn: Lsn,
    safety_buffer: Option<u64>,
) -> Result<TruncateResult, StorageError> {
    // For now, use the copy-based approach which is simpler and atomic
    // In the future, we could implement a more efficient in-place truncation
    // by copying entries to the beginning of the file and truncating
    truncate_wal(wal_path, checkpoint_lsn, safety_buffer)
}

/// What [`repair_wal_tail`] found (and did) at the end of an existing WAL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalTailRepair {
    /// LSN of the last valid entry, `None` when the WAL has no valid entries.
    pub last_lsn: Option<Lsn>,
    /// File length after the repair: the end of the last valid entry (the
    /// header size for a header-only WAL, 0 for an empty or torn-header WAL).
    pub valid_len: u64,
    /// Number of bytes removed from the end of the file (0 when the WAL was
    /// already clean).
    pub discarded_bytes: u64,
    /// A v8 header labels valid frames that require schema-aware replay.
    pub needs_header_promotion: bool,
    /// Where the discarded bytes were preserved for forensics, if any were
    /// discarded.
    pub forensic_path: Option<PathBuf>,
}

impl WalTailRepair {
    /// `true` when the WAL ended in invalid bytes that were cut off.
    pub fn repaired(&self) -> bool {
        self.discarded_bytes > 0
    }
}

/// Cut an existing WAL back to the end of its last valid entry, so that new
/// entries are appended where recovery can reach them (#6896).
///
/// A crash in the middle of an append leaves a torn tail: a partial entry
/// header, a partial payload, or a payload whose checksum does not match.
/// Recovery stops at the first such entry. If a writer then appended after the
/// garbage, every later entry — including commits acknowledged as durable —
/// would sit behind an entry recovery never gets past.
///
/// The end of the valid prefix is found with [`find_recovery_point`], i.e. the
/// exact [`WalReader`] framing and checksum rules recovery uses, so the two can
/// never disagree about where the log ends.
///
/// **Policy for corruption followed by valid-looking entries.** Recovery's
/// policy is stop-at-first-bad: nothing after the first invalid entry is ever
/// replayed, whether it is a torn tail or a corrupt entry in the middle of the
/// file. This function applies the same cut, so it discards only bytes that
/// recovery already ignores; it never changes what a recovery would return.
/// Those bytes are not destroyed silently: before the cut they are copied to
/// `<wal>.torn-<last valid lsn>` (with a numeric suffix if that name exists),
/// the copy is fsynced and its directory entry made durable. If the copy
/// cannot be made durable the WAL is left untouched and the error is returned.
///
/// After the cut the WAL is fsynced (`sync_all`, since its size changed)
/// before this returns, so no append can land behind a cut that a crash might
/// undo.
///
/// Handled shapes:
/// * missing or empty file: nothing to do;
/// * shorter than a header (crash while writing the header): no entry can exist, so the partial
///   header is preserved and the file is cut to 0 bytes; the caller writes a fresh header;
/// * header-only, or ending exactly at an entry boundary: nothing to do.
///
/// A full-size header that is not a valid WAL header (bad magic, newer format
/// version) is an error, not a torn tail: the file is not ours to cut.
pub fn repair_wal_tail(wal_path: &Path) -> Result<WalTailRepair, StorageError> {
    let len = match fs::metadata(wal_path) {
        Ok(m) => m.len(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
        Err(e) => return Err(StorageError::IoError(format!("Failed to stat WAL: {}", e))),
    };
    let clean = |valid_len, last_lsn, needs_header_promotion| WalTailRepair {
        needs_header_promotion,
        last_lsn,
        valid_len,
        discarded_bytes: 0,
        forensic_path: None,
    };
    if len == 0 {
        return Ok(clean(0, None, false));
    }

    let (valid_len, last_lsn, needs_header_promotion) = if len < WAL_HEADER_SIZE as u64 {
        (0, None, false)
    } else {
        let file = File::open(wal_path)
            .map_err(|e| StorageError::IoError(format!("Failed to open WAL: {}", e)))?;
        let info = find_recovery_point(BufReader::new(file))?;
        (info.last_valid_position, info.last_lsn, info.needs_header_promotion)
    };
    if valid_len >= len {
        return Ok(clean(len, last_lsn, needs_header_promotion));
    }

    let forensic_path = preserve_wal_tail(wal_path, valid_len, last_lsn.unwrap_or(0))?;

    durable_fs::fail_point(durable_fs::FailPoint::TailTruncate, wal_path)
        .and_then(|()| {
            let file = fs::OpenOptions::new().write(true).open(wal_path)?;
            file.set_len(valid_len)?;
            file.sync_all()
        })
        .map_err(|e| {
            StorageError::IoError(format!(
                "Failed to truncate torn WAL tail of {} at byte {}: {}",
                wal_path.display(),
                valid_len,
                e
            ))
        })?;

    log::warn!(
        "WAL {} ended in {} invalid byte(s) after byte {} (last valid LSN {:?}); \
         truncated before appending, discarded bytes preserved in {}",
        wal_path.display(),
        len - valid_len,
        valid_len,
        last_lsn,
        forensic_path.display()
    );

    Ok(WalTailRepair {
        needs_header_promotion,
        last_lsn,
        valid_len,
        discarded_bytes: len - valid_len,
        forensic_path: Some(forensic_path),
    })
}

/// Copy `wal_path[from..]` to a fresh `<wal>.torn-<lsn>[.N]` file, fsync it,
/// and fsync its directory. Returns the forensic file's path.
fn preserve_wal_tail(wal_path: &Path, from: u64, lsn: Lsn) -> Result<PathBuf, StorageError> {
    use std::io::{Read, Seek, SeekFrom, Write};

    let io_err = |what: &str, e: std::io::Error| {
        StorageError::IoError(format!(
            "Failed to preserve torn WAL tail of {} ({}): {}",
            wal_path.display(),
            what,
            e
        ))
    };

    let mut tail = Vec::new();
    let mut src = File::open(wal_path).map_err(|e| io_err("open", e))?;
    src.seek(SeekFrom::Start(from)).map_err(|e| io_err("seek", e))?;
    src.read_to_end(&mut tail).map_err(|e| io_err("read", e))?;

    let mut base = wal_path.as_os_str().to_owned();
    base.push(format!(".torn-{}", lsn));
    let (path, mut file) = (0u32..)
        .map(|n| {
            let mut name = base.clone();
            if n > 0 {
                name.push(format!(".{}", n));
            }
            PathBuf::from(name)
        })
        .find_map(|path| match fs::OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => Some(Ok((path, file))),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => None,
            Err(e) => Some(Err(io_err("create", e))),
        })
        .expect("unbounded name search always yields")?;

    let written = file.write_all(&tail).map_err(|e| io_err("write", e)).and_then(|()| {
        durable_fs::sync_temp_file(&file, &path)?;
        durable_fs::sync_dir(&durable_fs::parent_dir(&path))
    });
    if let Err(e) = written {
        drop(file);
        let _ = fs::remove_file(&path);
        return Err(e);
    }
    Ok(path)
}

/// A torn-tail forensic file (`<wal>.torn-<lsn>[.N]`) left by
/// [`repair_wal_tail`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TornTailFile {
    pub path: PathBuf,
    /// Last valid LSN of the WAL when the tail was cut.
    pub lsn: Lsn,
    /// Collision suffix `N` (0 when absent).
    pub seq: u32,
    /// File size in bytes.
    pub size: u64,
}

/// List the torn-tail forensic files next to `wal_path`, oldest first (by
/// LSN, then collision suffix). A missing directory yields an empty list.
///
/// Nothing else creates or reads these files, so they would otherwise pile up
/// unseen on a long-lived database (#6901). The CLI reports them at open and
/// prunes them with [`prune_torn_wal_tails`] alongside checkpoint retention.
pub fn list_torn_wal_tails(wal_path: &Path) -> Result<Vec<TornTailFile>, StorageError> {
    let Some(wal_name) = wal_path.file_name().and_then(|n| n.to_str()) else {
        return Ok(Vec::new());
    };
    let prefix = format!("{wal_name}.torn-");
    let dir = durable_fs::parent_dir(wal_path);
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => {
            return Err(StorageError::IoError(format!(
                "Failed to list {} for torn WAL tails: {}",
                dir.display(),
                e
            )))
        }
    };

    let mut found = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(rest) = name.to_str().and_then(|n| n.strip_prefix(&prefix)) else { continue };
        let (lsn, seq) = match rest.split_once('.') {
            Some((lsn, seq)) => (lsn.parse::<Lsn>(), seq.parse::<u32>()),
            None => (rest.parse::<Lsn>(), Ok(0)),
        };
        let (Ok(lsn), Ok(seq)) = (lsn, seq) else { continue };
        let Ok(meta) = entry.metadata() else { continue };
        if meta.is_file() {
            found.push(TornTailFile { path: entry.path(), lsn, seq, size: meta.len() });
        }
    }
    found.sort_by_key(|f| (f.lsn, f.seq));
    Ok(found)
}

/// Delete all but the `keep` newest torn-tail forensic files next to
/// `wal_path` (see [`list_torn_wal_tails`] for the order). Returns how many
/// were removed. The bytes they hold were never replayable (recovery stops
/// before them), so pruning never changes what a recovery returns.
pub fn prune_torn_wal_tails(wal_path: &Path, keep: usize) -> Result<usize, StorageError> {
    let files = list_torn_wal_tails(wal_path)?;
    let excess = files.len().saturating_sub(keep);
    let mut failed = Vec::new();
    for file in &files[..excess] {
        if let Err(e) = fs::remove_file(&file.path) {
            if e.kind() != std::io::ErrorKind::NotFound {
                failed.push(format!("{}: {}", file.path.display(), e));
            }
        }
    }
    if !failed.is_empty() {
        return Err(StorageError::IoError(format!(
            "failed to remove {} torn WAL tail file(s): {}",
            failed.len(),
            failed.join(", ")
        )));
    }
    Ok(excess)
}

/// Get information about what would be truncated without actually truncating
pub fn preview_truncation(
    wal_path: &Path,
    checkpoint_lsn: Lsn,
    safety_buffer: Option<u64>,
) -> Result<TruncateResult, StorageError> {
    let safety_buffer = safety_buffer.unwrap_or(DEFAULT_SAFETY_BUFFER);
    let cutoff_lsn = checkpoint_lsn.saturating_sub(safety_buffer);

    let file = File::open(wal_path)
        .map_err(|e| StorageError::IoError(format!("Failed to open WAL: {}", e)))?;
    let reader = BufReader::new(file);
    let mut wal_reader = WalReader::open(reader)?;

    let mut entries_to_remove = 0u64;
    let mut entries_to_keep = 0u64;
    let mut oldest_kept_lsn: Option<Lsn> = None;
    let mut newest_kept_lsn: Option<Lsn> = None;
    let mut bytes_to_remove = 0u64;

    loop {
        let position_before = wal_reader.position();
        match wal_reader.read_entry()? {
            ReadResult::Entry(entry) => {
                let entry_size = wal_reader.position() - position_before;
                if entry.lsn > cutoff_lsn {
                    entries_to_keep += 1;
                    if oldest_kept_lsn.is_none() {
                        oldest_kept_lsn = Some(entry.lsn);
                    }
                    newest_kept_lsn = Some(entry.lsn);
                } else {
                    entries_to_remove += 1;
                    bytes_to_remove += entry_size;
                }
            }
            ReadResult::Eof => break,
            ReadResult::Corruption { .. } => break,
        }
    }

    Ok(TruncateResult {
        entries_removed: entries_to_remove,
        entries_kept: entries_to_keep,
        bytes_saved: bytes_to_remove,
        oldest_lsn: oldest_kept_lsn,
        newest_lsn: newest_kept_lsn,
    })
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use tempfile::TempDir;
    use vibesql_types::SqlValue;

    use super::*;
    use crate::wal::entry::WalOp;

    fn create_test_wal(dir: &Path, num_entries: u64) -> PathBuf {
        let wal_path = dir.join("test.wal");
        let file = File::create(&wal_path).unwrap();
        let writer = BufWriter::new(file);
        let mut wal_writer = WalWriter::create(writer).unwrap();

        for i in 1..=num_entries {
            let entry = WalEntry::new(
                i,
                1234567890 + i,
                WalOp::Insert {
                    table_id: 1,
                    table_name: "main.t".to_string(),
                    row_id: i,
                    values: vec![SqlValue::Integer(i as i64)],
                    rowid: None,
                },
            );
            wal_writer.append(&entry).unwrap();
        }
        wal_writer.flush().unwrap();

        wal_path
    }

    #[test]
    fn test_truncate_wal_basic() {
        let temp_dir = TempDir::new().unwrap();
        let wal_path = create_test_wal(temp_dir.path(), 100);

        // Truncate at LSN 50 with safety buffer of 10
        let result = truncate_wal(&wal_path, 50, Some(10)).unwrap();

        // Should have removed entries 1-40, kept 41-100
        assert_eq!(result.entries_removed, 40);
        assert_eq!(result.entries_kept, 60);
        assert_eq!(result.oldest_lsn, Some(41));
        assert_eq!(result.newest_lsn, Some(100));

        // Verify the WAL is still readable
        let file = File::open(&wal_path).unwrap();
        let mut reader = WalReader::open(BufReader::new(file)).unwrap();
        let entries = reader.read_all().unwrap();
        assert_eq!(entries.len(), 60);
        assert_eq!(entries[0].lsn, 41);
    }

    #[test]
    fn test_truncate_empty_wal_is_noop() {
        // Regression for #5785: checkpoint auto-save calls `truncate_wal` on the
        // active WAL. When the WAL was just created and its header is still
        // buffered (0 bytes on disk), truncation must succeed as a no-op instead
        // of failing the header read with "failed to fill whole buffer".
        let temp_dir = TempDir::new().unwrap();
        let wal_path = temp_dir.path().join("empty.wal");
        File::create(&wal_path).unwrap(); // 0-byte file

        assert_eq!(fs::metadata(&wal_path).unwrap().len(), 0);

        let result = truncate_wal(&wal_path, 5, Some(0)).unwrap();
        assert_eq!(result.entries_removed, 0);
        assert_eq!(result.entries_kept, 0);
        assert_eq!(result.oldest_lsn, None);
        assert_eq!(result.newest_lsn, None);
    }

    #[test]
    fn test_truncate_wal_no_removal() {
        let temp_dir = TempDir::new().unwrap();
        let wal_path = create_test_wal(temp_dir.path(), 100);

        // Truncate at LSN 0 - nothing should be removed
        let result = truncate_wal(&wal_path, 0, Some(0)).unwrap();

        assert_eq!(result.entries_removed, 0);
        assert_eq!(result.entries_kept, 100);
    }

    #[test]
    fn test_truncate_wal_remove_all() {
        let temp_dir = TempDir::new().unwrap();
        let wal_path = create_test_wal(temp_dir.path(), 100);

        // Truncate at LSN 100 with no safety buffer - remove everything
        let result = truncate_wal(&wal_path, 100, Some(0)).unwrap();

        assert_eq!(result.entries_removed, 100);
        assert_eq!(result.entries_kept, 0);

        // Verify the WAL is empty (just header)
        let file = File::open(&wal_path).unwrap();
        let mut reader = WalReader::open(BufReader::new(file)).unwrap();
        let entries = reader.read_all().unwrap();
        assert_eq!(entries.len(), 0);
    }

    #[test]
    fn test_preview_truncation() {
        let temp_dir = TempDir::new().unwrap();
        let wal_path = create_test_wal(temp_dir.path(), 100);

        let original_size = fs::metadata(&wal_path).unwrap().len();

        // Preview truncation
        let preview = preview_truncation(&wal_path, 50, Some(10)).unwrap();

        assert_eq!(preview.entries_removed, 40);
        assert_eq!(preview.entries_kept, 60);

        // File should be unchanged
        let new_size = fs::metadata(&wal_path).unwrap().len();
        assert_eq!(original_size, new_size);

        // Verify all entries still present
        let file = File::open(&wal_path).unwrap();
        let mut reader = WalReader::open(BufReader::new(file)).unwrap();
        let entries = reader.read_all().unwrap();
        assert_eq!(entries.len(), 100);
    }

    #[test]
    fn test_truncate_with_default_safety_buffer() {
        let temp_dir = TempDir::new().unwrap();
        let wal_path = create_test_wal(temp_dir.path(), 200);

        // Use default safety buffer (100)
        let result = truncate_wal(&wal_path, 150, None).unwrap();

        // Cutoff should be 150 - 100 = 50
        // Should keep entries 51-200
        assert_eq!(result.entries_removed, 50);
        assert_eq!(result.entries_kept, 150);
    }

    // ------------------------------------------------------------------
    // Durable publication (#6774): fsync temp → rename → fsync directory
    // ------------------------------------------------------------------

    use crate::wal::durable_fs::{arm_fail_point, FailPoint};

    #[test]
    fn promotion_preserves_the_acknowledged_prefix_across_failed_publish() {
        let dir = TempDir::new().unwrap();
        let path = create_test_wal(dir.path(), 3);
        let before = fs::read(&path).unwrap();
        arm_fail_point(FailPoint::Rename, &path);
        assert!(promote_wal_to_v9(&path).is_err());
        assert_eq!(fs::read(&path).unwrap(), before);

        assert!(promote_wal_to_v9(&path).unwrap());
        let after = fs::read(&path).unwrap();
        assert_eq!(&after[WAL_HEADER_SIZE..], &before[WAL_HEADER_SIZE..]);
        let mut reader = WalReader::open(File::open(&path).unwrap()).unwrap();
        assert_eq!(reader.header().version, 9);
        assert_eq!(reader.read_all().unwrap().len(), 3);
        assert!(!promote_wal_to_v9(&path).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn wal_replacements_preserve_permissions_and_do_not_follow_existing_temp_symlinks() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let dir = TempDir::new().unwrap();
        let path = create_test_wal(dir.path(), 3);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let other = dir.path().join("other");
        fs::write(&other, b"keep me").unwrap();
        symlink(&other, path.with_extension("wal.tmp")).unwrap();

        let (temp, file) = create_wal_replacement(&path).unwrap();
        assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        assert_ne!(temp, path.with_extension("wal.tmp"));
        drop(file);
        fs::remove_file(&temp).unwrap();

        assert!(promote_wal_to_v9(&path).unwrap());
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(fs::read(&other).unwrap(), b"keep me");

        // Compaction keeps an intentionally group-readable mode as well.
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        truncate_wal(&path, 1, Some(0)).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o640);
        assert_eq!(fs::read(&other).unwrap(), b"keep me");
        assert!(fs::symlink_metadata(path.with_extension("wal.tmp")).unwrap().is_symlink());

        let entries = WalReader::open(File::open(&path).unwrap()).unwrap().read_all().unwrap();
        assert_eq!(entries.iter().map(|entry| entry.lsn).collect::<Vec<_>>(), [2, 3]);
    }

    #[test]
    fn test_truncate_temp_sync_failure_leaves_wal_intact() {
        let temp_dir = TempDir::new().unwrap();
        let wal_path = create_test_wal(temp_dir.path(), 10);
        let before = fs::read(&wal_path).unwrap();
        arm_fail_point(FailPoint::TempSync, &wal_path.with_extension("wal.tmp"));
        assert!(truncate_wal(&wal_path, 5, Some(0)).is_err());
        assert_eq!(fs::read(&wal_path).unwrap(), before, "original WAL untouched");
        assert!(!wal_path.with_extension("wal.tmp").exists(), "temp file cleaned up");
    }

    #[test]
    fn test_truncate_rename_failure_leaves_wal_intact() {
        let temp_dir = TempDir::new().unwrap();
        let wal_path = create_test_wal(temp_dir.path(), 10);
        let before = fs::read(&wal_path).unwrap();
        arm_fail_point(FailPoint::Rename, &wal_path);
        assert!(truncate_wal(&wal_path, 5, Some(0)).is_err());
        assert_eq!(fs::read(&wal_path).unwrap(), before, "original WAL untouched");
    }

    #[test]
    fn test_truncate_dir_sync_failure_is_reported_after_replacement() {
        let temp_dir = TempDir::new().unwrap();
        let wal_path = create_test_wal(temp_dir.path(), 10);
        arm_fail_point(FailPoint::DirSync, temp_dir.path());
        let err = truncate_wal_tracked(&wal_path, 5, Some(0), false).unwrap_err();
        assert!(err.replaced, "the failure happened after the rename");
        // The pathname already names the (complete, synced) replacement.
        let file = File::open(&wal_path).unwrap();
        let entries = WalReader::open(BufReader::new(file)).unwrap().read_all().unwrap();
        assert_eq!(entries.first().map(|e| e.lsn), Some(6));
        assert_eq!(entries.len(), 5);
    }

    #[test]
    fn test_in_place_truncation_keeps_inode_and_header() {
        let temp_dir = TempDir::new().unwrap();
        let wal_path = create_test_wal(temp_dir.path(), 10);
        let (result, how) = truncate_wal_tracked(&wal_path, 10, Some(0), true).unwrap();
        assert_eq!(how, WalReplacement::TruncatedInPlace);
        assert_eq!(result.entries_removed, 10);
        assert_eq!(fs::metadata(&wal_path).unwrap().len(), WAL_HEADER_SIZE as u64);
        let file = File::open(&wal_path).unwrap();
        assert!(WalReader::open(BufReader::new(file)).unwrap().read_all().unwrap().is_empty());

        // Offline truncation never cuts in place; it publishes a new file.
        let wal_path = create_test_wal(temp_dir.path(), 10);
        let (_, how) = truncate_wal_tracked(&wal_path, 10, Some(0), false).unwrap();
        assert_eq!(how, WalReplacement::Renamed);
    }

    /// #6901: forensic files from repeated torn-tail repairs are listed oldest
    /// first and pruned down to the newest `keep`, leaving the WAL and
    /// unrelated files alone.
    #[test]
    fn test_list_and_prune_torn_wal_tails() {
        let temp_dir = TempDir::new().unwrap();
        let wal_path = create_test_wal(temp_dir.path(), 3);
        assert!(list_torn_wal_tails(&wal_path).unwrap().is_empty());

        // Three repairs at the same LSN (suffixes "", .1, .2) via the real path.
        let mut made = Vec::new();
        for garbage in [&b"xx"[..], b"yyy", b"zzzz"] {
            let mut f = fs::OpenOptions::new().append(true).open(&wal_path).unwrap();
            std::io::Write::write_all(&mut f, garbage).unwrap();
            drop(f);
            made.push(repair_wal_tail(&wal_path).unwrap().forensic_path.unwrap());
        }
        // A newer-LSN file and non-matching names that must be ignored.
        fs::write(temp_dir.path().join("test.wal.torn-9"), b"n").unwrap();
        fs::write(temp_dir.path().join("test.wal.torn-x"), b"?").unwrap();
        fs::write(temp_dir.path().join("other.wal.torn-1"), b"?").unwrap();

        let listed = list_torn_wal_tails(&wal_path).unwrap();
        let keys: Vec<_> = listed.iter().map(|f| (f.lsn, f.seq, f.size)).collect();
        assert_eq!(keys, vec![(3, 0, 2), (3, 1, 3), (3, 2, 4), (9, 0, 1)]);
        assert_eq!(listed[0].path, made[0]);

        assert_eq!(prune_torn_wal_tails(&wal_path, 2).unwrap(), 2);
        let left: Vec<_> =
            list_torn_wal_tails(&wal_path).unwrap().into_iter().map(|f| (f.lsn, f.seq)).collect();
        assert_eq!(left, vec![(3, 2), (9, 0)]);
        assert_eq!(prune_torn_wal_tails(&wal_path, 2).unwrap(), 0, "already within the cap");
        assert!(temp_dir.path().join("test.wal.torn-x").exists());
        assert!(temp_dir.path().join("other.wal.torn-1").exists());
        let file = File::open(&wal_path).unwrap();
        assert_eq!(WalReader::open(BufReader::new(file)).unwrap().read_all().unwrap().len(), 3);
    }
}
