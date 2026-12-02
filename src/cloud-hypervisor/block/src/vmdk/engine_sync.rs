// Copyright © 2026, Microsoft Corporation
//
// SPDX-License-Identifier: Apache-2.0

use std::collections::VecDeque;
use std::fs::File;
use std::io::{IoSlice, IoSliceMut};
use std::os::unix::fs::FileExt;
use std::sync::Arc;
use std::{cmp, io};

use smallvec::SmallVec;
use vmm_sys_util::eventfd::EventFd;

use crate::async_io::{
    AsyncIo, AsyncIoCompletion, AsyncIoError, AsyncIoOperation, AsyncIoResult,
};
use crate::request::DEFAULT_DESCRIPTOR_VEC_SIZE;
use crate::vmdk::flat::{ExtentAccess, VmdkExtent};

/// Synchronous, extent-aware I/O worker for flat VMDK images.
///
/// Maps each guest I/O request to one or more backing extents.
///
/// Async backends (io_uring/AIO) are not supported.
pub(crate) struct FlatVmdkSync {
    extents: Arc<Vec<VmdkExtent>>,
    size: u64,
    eventfd: EventFd,
    completion_list: VecDeque<AsyncIoCompletion>,
}

impl FlatVmdkSync {
    pub fn new(extents: Arc<Vec<VmdkExtent>>, size: u64) -> Self {
        FlatVmdkSync {
            extents,
            size,
            eventfd: EventFd::new(libc::EFD_NONBLOCK)
                .expect("Failed creating EventFd for FlatVmdkSync"),
            completion_list: VecDeque::new(),
        }
    }

    // Returns the extent containing virtual `offset`, or `None` if out of range.
    fn extent_at(&self, offset: u64) -> Option<&VmdkExtent> {
        self.extents
            .iter()
            .find(|e| offset >= e.virtual_start && offset < e.virtual_start + e.length)
    }

    fn check_access(&self, start: u64, total: u64, is_read: bool) -> io::Result<()> {
        let end = start + total;
        let mut cur = start;
        while cur < end {
            let extent = self.extent_at(cur).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "offset outside any VMDK extent")
            })?;
            match extent.access {
                ExtentAccess::NoAccess => {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!("VMDK extent at offset {cur} is NOACCESS; request rejected"),
                    ));
                }
                ExtentAccess::ReadOnly if !is_read => {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!("write to read-only VMDK extent at offset {cur} rejected"),
                    ));
                }
                _ => {}
            }
            cur = extent.virtual_start + extent.length;
        }
        Ok(())
    }

    // Reads or writes a single contiguous segment of one extent through the
    // extent's `File` using positional I/O.
    fn segment_io(
        file: &File,
        file_offset: u64,
        op: &mut AsyncIoOperation,
        buf_start: usize,
        seg_len: usize,
        is_read: bool,
    ) -> io::Result<usize> {
        let mut buf = vec![0u8; seg_len];
        let mut done = 0usize;
        if is_read {
            while done < seg_len {
                match file.read_at(&mut buf[done..], file_offset + done as u64) {
                    Ok(0) => break, // EOF: nothing more to read
                    Ok(n) => done += n,
                    Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                }
            }
            op.write_bytes_at(buf_start, &buf[..done])?;
            Ok(done)
        } else {
            op.read_bytes_at(buf_start, &mut buf)?;
            while done < seg_len {
                match file.write_at(&buf[done..], file_offset + done as u64) {
                    Ok(0) => break, // no progress: avoid spinning forever
                    Ok(n) => done += n,
                    Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                }
            }
            Ok(done)
        }
    }

    // Single-extent path: the whole request lives in `extent`.
    //
    // The guest iovecs are converted to IoSlice/IoSliceMut and submitted via
    // positional vectored I/O.
    fn single_extent_io(
        &self,
        extent: &VmdkExtent,
        op: &mut AsyncIoOperation,
    ) -> io::Result<usize> {
        let file = extent.file.as_ref().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                "VMDK extent is not accessible",
            )
        })?;
        let file_offset = extent.file_base_offset + (op.offset() as u64 - extent.virtual_start);
        let iovecs = op.iovecs();

        if op.is_read() {
            // SAFETY: the iovec buffers are owned by `op` and remain valid for
            // the duration of this synchronous call.
            unsafe { read_vectored_at(file, iovecs, file_offset) }
        } else {
            // SAFETY: the iovec buffers are owned by `op` and remain valid for
            // the duration of this synchronous call.
            unsafe { write_vectored_at(file, iovecs, file_offset) }
        }
    }

    // Slow path: the request straddles >= 2 extents.
    //
    // A single guest request here maps onto several different backing files,
    // Every segment goes through `segment_io`.
    fn spanning_io(&self, op: &mut AsyncIoOperation) -> io::Result<usize> {
        let start = op.offset() as u64;
        let total = op.total_len() as u64;
        let is_read = op.is_read();

        let mut done: u64 = 0;
        while done < total {
            let cur = start + done;
            let extent = self.extent_at(cur).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "offset outside any VMDK extent")
            })?;
            let extent_end = extent.virtual_start + extent.length;
            // Bytes handled in this extent before reaching its boundary.
            let seg_len = cmp::min(total - done, extent_end - cur) as usize;
            let file = extent.file.as_ref().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "VMDK extent is not accessible",
                )
            })?;
            let file_offset = extent.file_base_offset + (cur - extent.virtual_start);

            let n = Self::segment_io(file, file_offset, op, done as usize, seg_len, is_read)?;
            done += n as u64;
            if n < seg_len {
                break; // short read/write
            }
        }

        Ok(done as usize)
    }
}

// SAFETY: each iovec must describe writable memory that remains valid for
// this synchronous call. The caller must also ensure that creating a
// mutable slice from each iovec does not violate Rust aliasing rules.
unsafe fn read_vectored_at(
    file: &File,
    iovecs: &[libc::iovec],
    offset: u64,
) -> io::Result<usize> {
    let mut slices: SmallVec<[IoSliceMut; DEFAULT_DESCRIPTOR_VEC_SIZE]> =
        SmallVec::with_capacity(iovecs.len());
    for iovec in iovecs.iter() {
        if iovec.iov_len == 0 {
            continue;
        }
        // SAFETY: Guaranteed by read_vectored_at's caller.
        let slice =
            unsafe { std::slice::from_raw_parts_mut(iovec.iov_base.cast::<u8>(), iovec.iov_len) };
        slices.push(IoSliceMut::new(slice));
    }

    let mut total = 0usize;
    let mut cur_offset = offset;
    for slice in slices.iter_mut() {
        let n = file.read_at(slice, cur_offset)?;
        total += n;
        cur_offset += n as u64;
        if n < slice.len() {
            break;
        }
    }
    Ok(total)
}

// SAFETY: each iovec must describe readable memory that remains valid for
// this synchronous call. The caller must also ensure that creating a shared
// slice from each iovec does not violate Rust aliasing rules.
unsafe fn write_vectored_at(
    file: &File,
    iovecs: &[libc::iovec],
    offset: u64,
) -> io::Result<usize> {
    let mut slices: SmallVec<[IoSlice; DEFAULT_DESCRIPTOR_VEC_SIZE]> =
        SmallVec::with_capacity(iovecs.len());
    for iovec in iovecs.iter() {
        if iovec.iov_len == 0 {
            continue;
        }
        // SAFETY: Guaranteed by write_vectored_at's caller.
        let slice =
            unsafe { std::slice::from_raw_parts(iovec.iov_base.cast::<u8>(), iovec.iov_len) };
        slices.push(IoSlice::new(slice));
    }

    let mut total = 0usize;
    let mut cur_offset = offset;
    for slice in slices.iter() {
        let n = file.write_at(slice, cur_offset)?;
        total += n;
        cur_offset += n as u64;
        if n < slice.len() {
            break;
        }
    }
    Ok(total)
}

impl AsyncIo for FlatVmdkSync {
    fn notifier(&self) -> &EventFd {
        &self.eventfd
    }

    fn submit_data_operation(&mut self, mut op: AsyncIoOperation) -> AsyncIoResult<()> {
        let start = op.offset() as u64;
        let total = op.total_len() as u64;
        let is_read = op.is_read();

        // Bounds check against the virtual disk size (overflow-safe: `start`
        // is checked before subtracting it from `size`).
        if start > self.size || total > self.size - start {
            let error = io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "VMDK request [{start}, {}) exceeds virtual size {}",
                    start + total,
                    self.size
                ),
            );
            return Err(if is_read {
                AsyncIoError::ReadVectored(error)
            } else {
                AsyncIoError::WriteVectored(error)
            });
        }

        // Reject the request up front if any extent it touches forbids it:
        // NOACCESS extents reject all I/O.
        if total != 0
            && let Err(error) = self.check_access(start, total, is_read)
        {
            return Err(if is_read {
                AsyncIoError::ReadVectored(error)
            } else {
                AsyncIoError::WriteVectored(error)
            });
        }

        let result = if total == 0 {
            Ok(0)
        } else if let Some(extent) = self.extent_at(start) {
            if start + total <= extent.virtual_start + extent.length {
                // Entire request fits in one extent
                self.single_extent_io(extent, &mut op)
            } else {
                // Request crosses an extent boundary
                self.spanning_io(&mut op)
            }
        } else {
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "offset outside any VMDK extent",
            ))
        };

        let bytes = result.map_err(|e| {
            if is_read {
                AsyncIoError::ReadVectored(e)
            } else {
                AsyncIoError::WriteVectored(e)
            }
        })?;

        self.completion_list
            .push_back(AsyncIoCompletion::from_operation(op, bytes as i32));
        self.eventfd.write(1).unwrap();
        Ok(())
    }

    fn fsync(&mut self, user_data: Option<u64>) -> AsyncIoResult<()> {
        // Flush every extent: a single guest flush must durably persist data
        // that may have been written across multiple extent files.
        for extent in self.extents.iter() {
            // Skip NoAccess extents, which have no open file.
            if let Some(file) = extent.file.as_ref() {
                file.sync_all().map_err(AsyncIoError::Fsync)?;
            }
        }

        if let Some(user_data) = user_data {
            self.completion_list
                .push_back(AsyncIoCompletion::new(user_data, 0, None));
            self.eventfd.write(1).unwrap();
        }

        Ok(())
    }

    fn next_completed_request(&mut self) -> Option<AsyncIoCompletion> {
        self.completion_list.pop_front()
    }

    fn punch_hole(&mut self, _offset: u64, _length: u64, _user_data: u64) -> AsyncIoResult<()> {
        // Flat VMDK is not sparse-capable (see `SparseCapable` impl), so this
        // should never be negotiated by the guest.
        Err(AsyncIoError::PunchHole(io::Error::other(
            "punch_hole not supported for flat VMDK",
        )))
    }

    fn write_zeroes(&mut self, _offset: u64, _length: u64, _user_data: u64) -> AsyncIoResult<()> {
        Err(AsyncIoError::WriteZeroes(io::Error::other(
            "write_zeroes not supported for flat VMDK",
        )))
    }
}
