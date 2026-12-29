// SPDX-License-Identifier: MPL-2.0

use alloc::{boxed::Box, sync::Arc, vec::Vec};

use aster_core::{fs::file::MappedObject, prelude::*, vm::vmar::MapHandle};
use ostd::mm::{FrameAllocOptions, PAGE_SIZE, UFrame, USegment, VmIo};

use crate::gem::object::DrmGemObjectBackend;

/// A VM-facing view into a shmem-backed GEM object.
#[derive(Debug)]
struct DrmGemShmemMappedObject {
    backend: DrmGemShmemBackend,
    object_offset: usize,
}

impl MappedObject for DrmGemShmemMappedObject {
    fn dup_at_offset(&self, offset: usize) -> Box<dyn MappedObject> {
        Box::new(Self {
            backend: self.backend.clone(),
            object_offset: self.object_offset + offset,
        })
    }

    fn handle_page_fault(&self, offset: usize, mut handle: MapHandle) -> Result<()> {
        let Some(object_offset) = self.object_offset.checked_add(offset) else {
            return Err(errno!(EFAULT, "the GEM page offset overflows"));
        };
        let page_index = object_offset / PAGE_SIZE;
        let Some(page) = self.backend.pages.get(page_index) else {
            return Err(errno!(EFAULT, "the GEM page offset is out of bounds"));
        };

        handle.map_frame(offset, page.clone());
        Ok(())
    }
}

/// A shared, RAM-backed GEM object backend.
///
/// Backing frames are currently allocated eagerly when an object is created.
/// This is intentional for the initial implementation.
/// Future work should allocate frames lazily on page faults
/// to avoid large upfront allocations.
#[derive(Clone, Debug)]
pub struct DrmGemShmemBackend {
    // Keep a flat page index for faults and reads across variable-sized segments.
    pages: Arc<[UFrame]>,
    segments: Arc<[USegment]>,
}

impl DrmGemShmemBackend {
    /// Allocates zeroed backing pages in physically contiguous segments.
    pub fn new(size_bytes: usize) -> Result<Self> {
        // Limit the number of DMA mappings without requiring large contiguous allocations.
        const MAX_SEGMENT_PAGES: usize = 16;

        if size_bytes == 0 || !size_bytes.is_multiple_of(PAGE_SIZE) {
            return Err(errno!(
                EINVAL,
                "the shmem size must be nonzero and page-aligned"
            ));
        }

        let num_pages = size_bytes / PAGE_SIZE;
        let mut pages = Vec::<UFrame>::with_capacity(num_pages);
        let mut segments = Vec::<USegment>::with_capacity(num_pages.div_ceil(MAX_SEGMENT_PAGES));
        let mut num_segment_pages = MAX_SEGMENT_PAGES;
        let allocator = FrameAllocOptions::new();

        while pages.len() < num_pages {
            let count = num_segment_pages.min(num_pages - pages.len());
            let segment = match allocator.alloc_segment(count) {
                Ok(segment) => segment,
                Err(err) if count == 1 => return Err(err.into()),
                Err(_) => {
                    num_segment_pages = count / 2;
                    continue;
                }
            };
            segments.push(segment.clone().into());
            pages.extend(segment.into_iter().map(UFrame::from));
        }

        Ok(Self {
            pages: pages.into(),
            segments: segments.into(),
        })
    }

    /// Returns the backing segments in object-relative order.
    pub fn segments(&self) -> &[USegment] {
        &self.segments
    }
}

impl DrmGemObjectBackend for DrmGemShmemBackend {
    fn read_bytes(&self, offset: usize, buf: &mut [u8]) -> Result<()> {
        let mut object_offset = offset;
        let mut copied = 0;

        while copied < buf.len() {
            let page_index = object_offset / PAGE_SIZE;
            let page_offset = object_offset % PAGE_SIZE;
            let copy_len = (PAGE_SIZE - page_offset).min(buf.len() - copied);
            let page = self
                .pages
                .get(page_index)
                .ok_or_else(|| errno!(EINVAL, "the GEM read exceeds the shmem object"))?;

            page.read_bytes(page_offset, &mut buf[copied..copied + copy_len])?;
            object_offset += copy_len;
            copied += copy_len;
        }

        Ok(())
    }

    fn create_mapped_object(&self, offset: usize, _size: usize) -> Result<Box<dyn MappedObject>> {
        Ok(Box::new(DrmGemShmemMappedObject {
            backend: self.clone(),
            object_offset: offset,
        }))
    }
}
