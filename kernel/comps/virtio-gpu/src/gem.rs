// SPDX-License-Identifier: MPL-2.0

//! GEM backing and host resources for VirtIO GPU dumb buffers.

use alloc::{
    boxed::Box,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{
    fmt, mem,
    sync::atomic::{AtomicU32, Ordering},
};

use aster_core::{
    fs::file::MappedObject,
    prelude::*,
    thread::work_queue::{self, WorkItem, WorkPriority},
};
use aster_drm::{
    gem::{
        object::{DrmGemObject, DrmGemObjectBackend},
        shmem::DrmGemShmemBackend,
    },
    kms::{objects::framebuffer::DrmFramebuffer, pixel_format::DrmPixelFormat},
    utils::{DrmRect, DrmSize},
};
use ostd::{
    mm::{
        FrameAllocOptions, HasDaddr, HasSize, PAGE_SIZE, UFrame,
        dma::{DmaStream, ToDevice},
    },
    sync::{LocalIrqDisabled, SpinLock},
};

use crate::queue::control::{ControlQueue, MemoryEntry, ResourceFormat};

// Group pages into small segments to limit the number of backing entries.
const DMA_SEGMENT_PAGES: usize = 16;
pub(super) const XRGB8888_BYTES_PER_PIXEL: u32 = 4;

pub(super) struct VirtioGpuResources {
    control_queue: Arc<ControlQueue>,
    last_resource_id: AtomicU32,
    retired: SpinLock<Vec<RetiredResource>, LocalIrqDisabled>,
    unconfirmed: SpinLock<Vec<RetiredResource>, LocalIrqDisabled>,
    cleanup_work: Arc<WorkItem>,
}

impl VirtioGpuResources {
    pub(super) fn new(control_queue: Arc<ControlQueue>) -> Arc<Self> {
        Arc::new_cyclic(|weak: &Weak<Self>| {
            let resources = weak.clone();
            let cleanup_work = WorkItem::new(Box::new(move || {
                if let Some(resources) = resources.upgrade() {
                    resources.reclaim_retired();
                }
            }));
            Self {
                control_queue,
                last_resource_id: AtomicU32::new(0),
                retired: SpinLock::new(Vec::new()),
                unconfirmed: SpinLock::new(Vec::new()),
                cleanup_work,
            }
        })
    }

    pub(super) fn on_control_completion(&self) {
        if !self.retired.lock().is_empty() {
            self.schedule_cleanup();
        }
    }

    pub(super) fn create_dumb(
        self: &Arc<Self>,
        dimension: DrmSize,
        size_bytes: usize,
    ) -> Result<Arc<DrmGemObject>> {
        let (shmem, dma) = alloc_backing(size_bytes)?;
        let entries = dma
            .iter()
            .map(|segment| MemoryEntry::new(segment.daddr() as u64, segment.size() as u32))
            .collect::<Vec<_>>();
        let resource_id = self
            .last_resource_id
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map_err(|_| Errno::ENOSPC)?
            + 1;
            
        // Retire the resource on failure too, since a timed-out command may complete later.
        let backend = Arc::new(VirtioGpuGemBackend {
            owner: self.clone(),
            resource_id,
            dimension,
            shmem,
            dma,
        });
        self.control_queue.create_resource_2d(
            resource_id,
            ResourceFormat::B8G8R8X8Unorm,
            dimension,
        )?;
        self.control_queue
            .attach_resource_backing(resource_id, entries)?;

        Ok(Arc::new(DrmGemObject::new(size_bytes, backend)?))
    }

    fn reclaim_retired(&self) {
        let retired = mem::take(&mut *self.retired.lock());
        let mut retry = Vec::new();
        for resource in retired {
            match self.control_queue.unref_resource(resource.id) {
                Ok(()) => (),
                Err(error) if matches!(error.error(), Errno::EBUSY | Errno::ETIME) => {
                    retry.push(resource);
                }
                Err(error) => {
                    ostd::warn!(
                        "failed to release VirtIO GPU resource {}: {error:?}",
                        resource.id
                    );
                    // Retain the DMA mapping until the device can no longer use it.
                    self.unconfirmed.lock().push(resource);
                }
            }
        }

        if !retry.is_empty() {
            self.retired.lock().extend(retry);
            // The interrupt may have arrived before the resources were requeued.
            if !self.control_queue.has_in_flight() {
                self.schedule_cleanup();
            }
        }
    }

    fn schedule_cleanup(&self) {
        work_queue::submit_work_item(self.cleanup_work.clone(), WorkPriority::Normal);
    }
}

impl fmt::Debug for VirtioGpuResources {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VirtioGpuResources").finish_non_exhaustive()
    }
}

#[derive(Debug)]
pub(super) struct VirtioGpuGemBackend {
    owner: Arc<VirtioGpuResources>,
    resource_id: u32,
    dimension: DrmSize,
    shmem: DrmGemShmemBackend,
    dma: Vec<DmaStream<ToDevice>>,
}

impl VirtioGpuGemBackend {
    pub(super) fn for_framebuffer(framebuffer: &DrmFramebuffer) -> Result<&Self> {
        let backend = framebuffer
            .gem_object()
            .backend::<Self>()
            .ok_or(Errno::EINVAL)?;
        let pitch = backend.dimension.width() * XRGB8888_BYTES_PER_PIXEL;
        if framebuffer.pixel_format() != DrmPixelFormat::XRGB8888
            || framebuffer.size() != backend.dimension
            || framebuffer.pitch() != pitch
            || framebuffer.offset() != 0
        {
            return Err(errno!(
                EINVAL,
                "the framebuffer layout differs from the VirtIO GPU resource"
            ));
        }
        Ok(backend)
    }

    pub(super) fn resource_id(&self) -> u32 {
        self.resource_id
    }

    pub(super) fn transfer_to_host(&self, rect: DrmRect) -> Result<()> {
        // The backing is tightly packed, with the same stride as the host resource.
        let pixel = u64::from(rect.y()) * u64::from(self.dimension.width()) + u64::from(rect.x());
        let offset = pixel * u64::from(XRGB8888_BYTES_PER_PIXEL);
        self.owner
            .control_queue
            .transfer_to_host_2d(self.resource_id, rect, offset, &self.dma)
    }
}

impl DrmGemObjectBackend for VirtioGpuGemBackend {
    fn read_bytes(&self, offset: usize, buf: &mut [u8]) -> Result<()> {
        self.shmem.read_bytes(offset, buf)
    }

    fn create_mapped_object(&self, offset: usize, size: usize) -> Result<Box<dyn MappedObject>> {
        self.shmem.create_mapped_object(offset, size)
    }
}

impl Drop for VirtioGpuGemBackend {
    fn drop(&mut self) {
        self.owner.retired.lock().push(RetiredResource {
            id: self.resource_id,
            _dma: mem::take(&mut self.dma),
        });
        self.owner.schedule_cleanup();
    }
}

#[derive(Debug)]
struct RetiredResource {
    id: u32,
    _dma: Vec<DmaStream<ToDevice>>,
}

fn alloc_backing(size_bytes: usize) -> Result<(DrmGemShmemBackend, Vec<DmaStream<ToDevice>>)> {
    let num_pages = size_bytes / PAGE_SIZE;
    let mut pages = Vec::<UFrame>::with_capacity(num_pages);
    let mut dma = Vec::new();
    let mut segment_pages = DMA_SEGMENT_PAGES;
    let alloc = FrameAllocOptions::new();

    while pages.len() < num_pages {
        let count = segment_pages.min(num_pages - pages.len());
        let segment = match alloc.alloc_segment(count) {
            Ok(segment) => segment,
            Err(err) if count == 1 => return Err(err.into()),
            Err(_) => {
                segment_pages = count / 2;
                continue;
            }
        };
        let mapping = DmaStream::map(segment.clone().into(), false)?;
        // A mapping may use a separate DMA buffer that needs the initial zeroed contents.
        mapping.sync_to_device(0..mapping.size())?;
        dma.push(mapping);
        pages.extend(segment.into_iter().map(UFrame::from));
    }
    Ok((DrmGemShmemBackend::from_pages(pages.into()), dma))
}
