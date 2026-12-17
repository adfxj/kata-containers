// Copyright © 2026 Contributors to the Cloud Hypervisor project
//
// SPDX-License-Identifier: Apache-2.0
//

//! Delta (differential) snapshot support for copy-on-write VMs.
//!
//! A delta snapshot stores only the pages that the guest has written to
//! since being restored with `MAP_PRIVATE` (copy-on-write).  The base
//! `memory-ranges` file is left untouched; the delta is written to a
//! separate `memory-ranges-delta` file.
//!
//! On restore, the base is mmap'd `MAP_PRIVATE` (page cache shared across
//! VMs), then the delta is applied so only the changed pages become
//! private.
//!
//! File format (all integers little-endian):
//!
//! ```text
//! +------------------+
//! | magic  8 bytes   |   b"CH_DELTA"
//! | count  u32       |   number of entries
//! | pad    u32       |   reserved (0)
//! +------------------+
//! | entry 0          |
//! |   gpa    u64     |
//! |   length u64     |
//! | entry 1          |
//! |   ...            |
//! +------------------+
//! | data 0           |   `length` bytes read from guest memory at `gpa`
//! | data 1           |
//! |   ...            |
//! +------------------+
//! ```

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::Path;

use vm_memory::{Bytes, GuestAddress, GuestMemory, GuestMemoryError};
use vm_migration::protocol::{MemoryRange, MemoryRangeTable};

const MAGIC: &[u8; 8] = b"CH_DELTA";
const HEADER_SIZE: u64 = 16;
const ENTRY_SIZE: u64 = 16;
const CHUNK: usize = 1 << 20;

#[derive(Debug, thiserror::Error)]
pub enum DeltaError {
    #[error("delta file I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("invalid delta magic: expected {expected:?}, got {got:?}")]
    InvalidMagic { expected: [u8; 8], got: [u8; 8] },
    #[error("delta entry {index} gpa 0x{gpa:x} is not page-aligned")]
    UnalignedGpa { index: usize, gpa: u64 },
    #[error("delta entry {index} length {length} is not page-aligned")]
    UnalignedLength { index: usize, length: u64 },
    #[error("delta file too small: header says {expected} bytes of data but only {actual} remain")]
    Truncated { expected: u64, actual: u64 },
    #[error("failed to read guest memory at gpa 0x{gpa:x}: {source}")]
    GuestMemoryRead {
        gpa: u64,
        #[source]
        source: GuestMemoryError,
    },
    #[error("failed to write guest memory at gpa 0x{gpa:x}: {source}")]
    GuestMemoryWrite {
        gpa: u64,
        #[source]
        source: GuestMemoryError,
    },
}

/// Write a delta snapshot file.
///
/// `ranges` contains only the CoW private pages (already filtered by
/// `pagemap_anon`).  For each range the guest memory at `[gpa, gpa+length)`
/// is read and appended to the delta file after the header/entry table.
pub fn write_memory_delta<M: GuestMemory>(
    guest_memory: &M,
    ranges: &MemoryRangeTable,
    path: &Path,
) -> Result<(), DeltaError> {
    let entries: Vec<&MemoryRange> = ranges.regions().iter().collect();

    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)?;

    // --- Header ---
    file.write_all(MAGIC)?;
    let count = entries.len() as u32;
    file.write_all(&count.to_le_bytes())?;
    file.write_all(&0u32.to_le_bytes())?;

    // --- Entry table ---
    for entry in &entries {
        file.write_all(&entry.gpa.to_le_bytes())?;
        file.write_all(&entry.length.to_le_bytes())?;
    }

    // --- Page data ---
    let mut buf = vec![0u8; CHUNK];
    for entry in &entries {
        let mut offset: u64 = 0;
        while offset < entry.length {
            let remaining = (entry.length - offset) as usize;
            let to_read = remaining.min(CHUNK);

            guest_memory
                .read_slice(&mut buf[..to_read], GuestAddress(entry.gpa + offset))
                .map_err(|e| DeltaError::GuestMemoryRead {
                    gpa: entry.gpa + offset,
                    source: e,
                })?;

            file.write_all(&buf[..to_read])?;
            offset += to_read as u64;
        }
    }

    file.sync_all()?;
    Ok(())
}

/// Read a delta snapshot file and apply it to guest memory.
///
/// For each entry the corresponding data bytes are read from the delta
/// file and written into guest memory at `[gpa, gpa+length)`.  This
/// turns those pages from file-backed (shared) into private copies.
pub fn apply_memory_delta<M: GuestMemory>(
    guest_memory: &M,
    path: &Path,
) -> Result<(), DeltaError> {
    let mut file = File::open(path)?;

    // --- Header ---
    let mut magic = [0u8; 8];
    file.read_exact(&mut magic)?;
    if &magic != MAGIC {
        return Err(DeltaError::InvalidMagic {
            expected: *MAGIC,
            got: magic,
        });
    }

    let mut buf4 = [0u8; 4];
    file.read_exact(&mut buf4)?;
    let count = u32::from_le_bytes(buf4) as usize;

    let mut buf4_pad = [0u8; 4];
    file.read_exact(&mut buf4_pad)?;

    // --- Entry table ---
    let mut entries: Vec<(u64, u64)> = Vec::with_capacity(count);
    for i in 0..count {
        let mut gpa_buf = [0u8; 8];
        file.read_exact(&mut gpa_buf)?;
        let gpa = u64::from_le_bytes(gpa_buf);

        let mut len_buf = [0u8; 8];
        file.read_exact(&mut len_buf)?;
        let length = u64::from_le_bytes(len_buf);

        if gpa % 4096 != 0 {
            return Err(DeltaError::UnalignedGpa { index: i, gpa });
        }
        if length % 4096 != 0 || length == 0 {
            return Err(DeltaError::UnalignedLength {
                index: i,
                length,
            });
        }

        entries.push((gpa, length));
    }

    // --- Validate remaining data size ---
    let data_start = HEADER_SIZE + (count as u64) * ENTRY_SIZE;
    let total_data: u64 = entries.iter().map(|(_, l)| *l).sum();
    let file_size = file.metadata()?.len();
    if file_size < data_start + total_data {
        return Err(DeltaError::Truncated {
            expected: data_start + total_data,
            actual: file_size,
        });
    }

    // --- Apply page data ---
    let mut chunk_buf = vec![0u8; CHUNK];
    for (gpa, length) in &entries {
        let mut offset: u64 = 0;
        while offset < *length {
            let remaining = (*length - offset) as usize;
            let to_read = remaining.min(CHUNK);
            file.read_exact(&mut chunk_buf[..to_read])?;

            guest_memory
                .write_slice(&chunk_buf[..to_read], GuestAddress(gpa + offset))
                .map_err(|e| DeltaError::GuestMemoryWrite {
                    gpa: gpa + offset,
                    source: e,
                })?;

            offset += to_read as u64;
        }
    }

    Ok(())
}

/// Read the entry table from a delta snapshot file (without reading page data).
///
/// Returns a vector of `(gpa, length)` pairs.  Used by the two-phase
/// snapshot Phase 2 to merge Phase 1 entries with dirty-log delta entries
/// and rewrite the delta file.
pub fn read_delta_entries(path: &Path) -> Result<Vec<(u64, u64)>, DeltaError> {
    let mut file = File::open(path)?;

    let mut magic = [0u8; 8];
    file.read_exact(&mut magic)?;
    if &magic != MAGIC {
        return Err(DeltaError::InvalidMagic {
            expected: *MAGIC,
            got: magic,
        });
    }

    let mut buf4 = [0u8; 4];
    file.read_exact(&mut buf4)?;
    let count = u32::from_le_bytes(buf4) as usize;

    let mut buf4_pad = [0u8; 4];
    file.read_exact(&mut buf4_pad)?;

    let mut entries: Vec<(u64, u64)> = Vec::with_capacity(count);
    for i in 0..count {
        let mut gpa_buf = [0u8; 8];
        file.read_exact(&mut gpa_buf)?;
        let gpa = u64::from_le_bytes(gpa_buf);

        let mut len_buf = [0u8; 8];
        file.read_exact(&mut len_buf)?;
        let length = u64::from_le_bytes(len_buf);

        if gpa % 4096 != 0 {
            return Err(DeltaError::UnalignedGpa { index: i, gpa });
        }
        if length % 4096 != 0 || length == 0 {
            return Err(DeltaError::UnalignedLength {
                index: i,
                length,
            });
        }

        entries.push((gpa, length));
    }

    Ok(entries)
}
