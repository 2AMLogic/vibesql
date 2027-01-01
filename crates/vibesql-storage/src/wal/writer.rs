// ============================================================================
// WAL Writer
// ============================================================================
//
// Append-only writer for WAL entries with CRC32 checksums.

use std::io::{self, Read, Seek, SeekFrom, Write};

#[cfg(test)]
use super::format::WAL_HEADER_SIZE;
use super::{
    entry::{Lsn, WalEntry},
    format::{WalHeader, WAL_BASE_WRITE_VERSION, WAL_MAGIC, WAL_VERSION},
};
use crate::{
    persistence::binary::io::{write_u32, write_u64},
    StorageError,
};

/// CRC-32 implementation using the IEEE polynomial
/// This is a simple, portable implementation that works on both native and WASM
pub(crate) fn crc32(data: &[u8]) -> u32 {
    const CRC32_TABLE: [u32; 256] = {
        let mut table = [0u32; 256];
        let mut i = 0;
        while i < 256 {
            let mut crc = i as u32;
            let mut j = 0;
            while j < 8 {
                if crc & 1 != 0 {
                    crc = (crc >> 1) ^ 0xEDB88320;
                } else {
                    crc >>= 1;
                }
                j += 1;
            }
            table[i] = crc;
            i += 1;
        }
        table
    };

    let mut crc = 0xFFFFFFFF;
    for &byte in data {
        let index = ((crc ^ byte as u32) & 0xFF) as usize;
        crc = (crc >> 8) ^ CRC32_TABLE[index];
    }
    crc ^ 0xFFFFFFFF
}

// ============================================================================
// Durable-sync capability (#6774)
// ============================================================================

/// A WAL byte sink that can make previously written bytes durable.
///
/// `Write::flush` only moves application-buffered bytes into the OS; it does
/// not survive a power loss or kernel crash. A WAL sink therefore has to
/// expose a real synchronization barrier, and this trait is that capability
/// contract (issue #6774):
///
/// * [`WalSink::sync_durable`] flushes every application buffer layered over the sink and then asks
///   the storage layer to persist the bytes (`File::sync_data` for a native file).
/// * [`WalSink::provides_durable_sync`] reports whether that barrier actually reaches stable
///   storage. In-memory sinks implement the trait so tests and WASM builds keep working, but they
///   report `false` so they never advertise power-loss durability they cannot provide.
///
/// There is intentionally **no blanket/default no-op implementation**: a new
/// sink type must opt in explicitly, so a production file writer can never
/// silently bypass the barrier.
pub trait WalSink: Write + Seek {
    /// Flush all application buffers, then make the written bytes durable on
    /// stable storage (where the sink supports it).
    fn sync_durable(&mut self) -> io::Result<()>;

    /// `true` when [`WalSink::sync_durable`] persists bytes to stable storage
    /// (i.e. survives power loss), `false` for volatile/in-memory sinks.
    fn provides_durable_sync(&self) -> bool;
}

impl WalSink for std::fs::File {
    fn sync_durable(&mut self) -> io::Result<()> {
        self.flush()?;
        self.sync_data()
    }

    fn provides_durable_sync(&self) -> bool {
        true
    }
}

impl<W: WalSink> WalSink for io::BufWriter<W> {
    fn sync_durable(&mut self) -> io::Result<()> {
        // Drain the BufWriter into the inner sink first, then sync the inner
        // sink: the barrier must cover every byte appended so far.
        self.flush()?;
        self.get_mut().sync_durable()
    }

    fn provides_durable_sync(&self) -> bool {
        self.get_ref().provides_durable_sync()
    }
}

/// In-memory sink (tests, benchmarks, WASM). The barrier is a flush; the
/// bytes live in process memory, so this sink never claims durability.
impl WalSink for io::Cursor<Vec<u8>> {
    fn sync_durable(&mut self) -> io::Result<()> {
        self.flush()
    }

    fn provides_durable_sync(&self) -> bool {
        false
    }
}

impl<W: WalSink + ?Sized> WalSink for Box<W> {
    fn sync_durable(&mut self) -> io::Result<()> {
        (**self).sync_durable()
    }

    fn provides_durable_sync(&self) -> bool {
        (**self).provides_durable_sync()
    }
}

/// WAL writer for appending entries to a WAL file
pub struct WalWriter<W: Write + Seek> {
    writer: W,
    version: u32,
    /// Current log sequence number (next to be assigned)
    next_lsn: Lsn,
    /// Number of entries written
    entry_count: u64,
}

/// Largest serialized entry the WAL can frame: the length prefix is a `u32`.
pub const MAX_WAL_ENTRY_SIZE: usize = u32::MAX as usize;

/// The `u32` length prefix for an entry of `len` bytes, or an error when it
/// exceeds `max`. A plain `as u32` cast silently wrapped past 4 GiB, framing a
/// corrupt entry that replay would misread.
pub(crate) fn checked_entry_len(len: usize, max: usize) -> Result<u32, StorageError> {
    if len > max.min(MAX_WAL_ENTRY_SIZE) {
        return Err(StorageError::IoError(format!(
            "WAL entry of {} bytes exceeds the maximum entry size of {} bytes",
            len,
            max.min(MAX_WAL_ENTRY_SIZE)
        )));
    }
    Ok(len as u32)
}

/// Counts bytes written, discarding them (sizes an entry without buffering).
#[derive(Default)]
pub(crate) struct ByteCounter(pub usize);

impl Write for ByteCounter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0 += buf.len();
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<W: Write + Seek> WalWriter<W> {
    /// Create a new WAL with a header at the latest supported version.
    pub fn create(writer: W) -> Result<Self, StorageError> {
        Self::create_with_version(writer, WAL_VERSION)
    }

    /// Create a WAL at a version that supports appending current records.
    pub fn create_with_version(mut writer: W, version: u32) -> Result<Self, StorageError> {
        if !(WAL_BASE_WRITE_VERSION..=WAL_VERSION).contains(&version) {
            return Err(StorageError::IoError(format!("Unsupported WAL write version: {version}")));
        }
        if writer.seek(SeekFrom::End(0)).map_err(|e| StorageError::IoError(e.to_string()))? != 0 {
            return Err(StorageError::IoError(
                "Cannot create a WAL in a nonempty sink".to_string(),
            ));
        }
        write_header(&mut writer, version)?;

        Ok(Self { writer, version, next_lsn: 1, entry_count: 0 })
    }

    /// Open an existing WAL file for appending
    /// Returns the writer positioned at the end, ready to append
    pub fn open(mut writer: W, next_lsn: Lsn) -> Result<Self, StorageError>
    where
        W: Read,
    {
        writer.rewind().map_err(|e| StorageError::IoError(e.to_string()))?;
        let header = WalHeader::read(&mut writer)?;
        Self::open_with_version(writer, next_lsn, header.version)
    }

    // File-backed engines have already read the header before wrapping the
    // file in a write-only BufWriter.
    pub(super) fn open_with_version(
        mut writer: W,
        next_lsn: Lsn,
        version: u32,
    ) -> Result<Self, StorageError> {
        if version < WAL_BASE_WRITE_VERSION {
            return Err(StorageError::IoError(format!(
                "WAL v{version} must be upgraded before appending"
            )));
        }
        writer.seek(SeekFrom::End(0)).map_err(|e| StorageError::IoError(e.to_string()))?;

        Ok(Self { writer, version, next_lsn, entry_count: 0 })
    }

    pub(super) fn version(&self) -> u32 {
        self.version
    }

    /// Append an entry to the WAL
    /// Returns the LSN assigned to the entry
    pub fn append(&mut self, entry: &WalEntry) -> Result<Lsn, StorageError> {
        let required = entry.op.write_version();
        if self.version < required {
            return Err(StorageError::IoError(format!(
                "WAL operation requires format v{required}, found v{}",
                self.version
            )));
        }
        // Serialize the entry to a buffer first to calculate length and checksum
        let mut entry_buf = Vec::new();
        entry.serialize(&mut entry_buf)?;

        let len = checked_entry_len(entry_buf.len(), MAX_WAL_ENTRY_SIZE)?;
        let checksum = crc32(&entry_buf);

        // Write: [len:u32][crc:u32][data:...]
        write_u32(&mut self.writer, len)?;
        write_u32(&mut self.writer, checksum)?;
        self.writer.write_all(&entry_buf).map_err(|e| StorageError::IoError(e.to_string()))?;

        let assigned_lsn = entry.lsn;
        self.next_lsn = assigned_lsn + 1;
        self.entry_count += 1;

        Ok(assigned_lsn)
    }

    /// Append an operation, automatically assigning LSN and timestamp
    pub fn append_op(&mut self, op: super::entry::WalOp) -> Result<Lsn, StorageError> {
        let lsn = self.next_lsn;
        let timestamp_ms = current_timestamp_ms();

        let entry = WalEntry::new(lsn, timestamp_ms, op);
        self.append(&entry)
    }

    /// Get the next LSN that will be assigned
    pub fn next_lsn(&self) -> Lsn {
        self.next_lsn
    }

    /// Get the number of entries written
    pub fn entry_count(&self) -> u64 {
        self.entry_count
    }

    /// Flush any buffered writes to the underlying storage.
    ///
    /// This only hands bytes to the OS (they survive a process crash but not
    /// a power loss / kernel crash). Use [`WalWriter::sync`] for a durability
    /// barrier.
    pub fn flush(&mut self) -> Result<(), StorageError> {
        self.writer.flush().map_err(|e| StorageError::IoError(e.to_string()))
    }

    /// Get a reference to the underlying writer
    pub fn get_ref(&self) -> &W {
        &self.writer
    }

    /// Consume the writer and return the underlying writer
    pub fn into_inner(self) -> W {
        self.writer
    }
}

impl<W: WalSink> WalWriter<W> {
    /// Durability barrier: flush application buffers, then sync the sink to
    /// stable storage (`File::sync_data` for a native file, issue #6774).
    ///
    /// Returns an error if either the flush or the storage sync fails; a
    /// successful return means every entry appended so far is durable on a
    /// sink whose [`WalSink::provides_durable_sync`] is `true`.
    pub fn sync(&mut self) -> Result<(), StorageError> {
        self.writer
            .sync_durable()
            .map_err(|e| StorageError::IoError(format!("Failed to sync WAL: {}", e)))
    }

    /// Whether [`WalWriter::sync`] reaches stable storage for this sink.
    pub fn provides_durable_sync(&self) -> bool {
        self.writer.provides_durable_sync()
    }
}

/// Write the WAL file header
fn write_header<W: Write>(writer: &mut W, version: u32) -> Result<(), StorageError> {
    // Magic number (4 bytes)
    writer.write_all(WAL_MAGIC).map_err(|e| StorageError::IoError(e.to_string()))?;

    // Version (4 bytes)
    write_u32(writer, version)?;

    // Created timestamp (8 bytes)
    write_u64(writer, current_timestamp_ms())?;

    // Reserved (16 bytes)
    writer.write_all(&[0u8; 16]).map_err(|e| StorageError::IoError(e.to_string()))?;

    Ok(())
}

/// Get current timestamp in milliseconds since epoch
fn current_timestamp_ms() -> u64 {
    // Use instant crate for WASM compatibility
    use instant::SystemTime;
    SystemTime::now()
        .duration_since(instant::SystemTime::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Verify a CRC32 checksum
pub fn verify_checksum(data: &[u8], expected: u32) -> bool {
    crc32(data) == expected
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use vibesql_types::SqlValue;

    use super::*;
    use crate::wal::entry::WalOp;

    /// An entry too large for the `u32` length prefix is refused, never
    /// framed with a wrapped length.
    #[test]
    fn test_oversized_entry_is_refused() {
        assert_eq!(checked_entry_len(100, 100).unwrap(), 100);
        let err = checked_entry_len(101, 100).unwrap_err();
        assert!(err.to_string().contains("exceeds the maximum entry size"), "{err}");
        // The real limit applies even when a larger one is requested.
        assert!(checked_entry_len(MAX_WAL_ENTRY_SIZE, usize::MAX).is_ok());
        #[cfg(target_pointer_width = "64")]
        assert!(checked_entry_len(MAX_WAL_ENTRY_SIZE + 1, usize::MAX).is_err());
    }

    #[test]
    fn direct_append_checks_the_existing_wal_version_before_writing() {
        let mut file = tempfile::tempfile().unwrap();
        WalWriter::create_with_version(&mut file, WAL_BASE_WRITE_VERSION).unwrap();
        let original_len = file.metadata().unwrap().len();
        assert!(WalWriter::create(&mut file).is_err());
        let mut writer = WalWriter::open(file, 12).unwrap();
        for op in [
            WalOp::DropTrigger { schema: None, name: "tr".to_string() },
            WalOp::PutTrigger { definition_data: vec![] },
        ] {
            let err = writer.append_op(op).unwrap_err();
            assert!(err.to_string().contains("requires format v9"), "{err}");
        }
        writer.flush().unwrap();
        assert_eq!(writer.get_ref().metadata().unwrap().len(), original_len);
        assert_eq!(writer.next_lsn(), 12);
        assert_eq!(writer.entry_count(), 0);
        assert_eq!(writer.append_op(WalOp::TxnBegin { txn_id: 1 }).unwrap(), 12);
    }

    #[test]
    fn test_create_wal_file() {
        let buf = Vec::new();
        let cursor = Cursor::new(buf);

        let writer = WalWriter::create(cursor).unwrap();
        assert_eq!(writer.next_lsn(), 1);
        assert_eq!(writer.entry_count(), 0);
    }

    #[test]
    fn test_append_entry() {
        let buf = Vec::new();
        let cursor = Cursor::new(buf);

        let mut writer = WalWriter::create(cursor).unwrap();

        let entry = WalEntry::new(
            1,
            1234567890,
            WalOp::Insert {
                table_id: 1,
                table_name: "main.t".to_string(),
                row_id: 100,
                values: vec![SqlValue::Integer(42)],
                rowid: None,
            },
        );

        let lsn = writer.append(&entry).unwrap();
        assert_eq!(lsn, 1);
        assert_eq!(writer.next_lsn(), 2);
        assert_eq!(writer.entry_count(), 1);
    }

    #[test]
    fn test_append_multiple_entries() {
        let buf = Vec::new();
        let cursor = Cursor::new(buf);

        let mut writer = WalWriter::create(cursor).unwrap();

        for i in 1..=10 {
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
            let lsn = writer.append(&entry).unwrap();
            assert_eq!(lsn, i);
        }

        assert_eq!(writer.next_lsn(), 11);
        assert_eq!(writer.entry_count(), 10);
    }

    #[test]
    fn test_append_op() {
        let buf = Vec::new();
        let cursor = Cursor::new(buf);

        let mut writer = WalWriter::create(cursor).unwrap();

        let lsn = writer
            .append_op(WalOp::Insert {
                table_id: 1,
                table_name: "main.t".to_string(),
                row_id: 100,
                values: vec![SqlValue::Varchar(arcstr::ArcStr::from("test"))],
                rowid: None,
            })
            .unwrap();

        assert_eq!(lsn, 1);
        assert_eq!(writer.next_lsn(), 2);
    }

    #[test]
    fn test_crc32() {
        // Test vectors from the CRC-32 IEEE standard
        assert_eq!(crc32(b"123456789"), 0xCBF43926);
        assert_eq!(crc32(b""), 0x00000000);
        assert_eq!(crc32(b"a"), 0xE8B7BE43);
    }

    #[test]
    fn test_verify_checksum() {
        let data = b"test data for checksum";
        let checksum = crc32(data);
        assert!(verify_checksum(data, checksum));
        assert!(!verify_checksum(data, checksum + 1));
    }

    #[test]
    fn test_header_size() {
        let buf = Vec::new();
        let cursor = Cursor::new(buf);

        let writer = WalWriter::create(cursor).unwrap();
        let inner = writer.into_inner().into_inner();
        assert_eq!(inner.len(), WAL_HEADER_SIZE);
    }
}
