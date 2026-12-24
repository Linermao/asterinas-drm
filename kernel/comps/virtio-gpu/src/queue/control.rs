// SPDX-License-Identifier: MPL-2.0

//! Synchronous commands on the VirtIO GPU control queue.

use alloc::{boxed::Box, sync::Arc, vec, vec::Vec};
use core::{
    fmt, iter,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use aster_core::{
    prelude::*,
    thread::work_queue::{self, WorkItem, WorkPriority},
    time::wait::WaitTimeout,
};
use aster_drm::utils::{DrmRect, DrmSize};
use aster_util::mem_obj_slice::Slice;
use aster_virtio::{
    queue::{CreationError, VirtQueue},
    transport::VirtioTransport,
};
use hashbrown::HashMap;
use ostd::{
    mm::{
        PAGE_SIZE, VmIo,
        dma::{DmaStream, FromDevice, ToDevice},
    },
    sync::{Mutex, SpinLock, WaitQueue},
};
use zerocopy::{
    FromBytes, Immutable, IntoBytes,
    byteorder::little_endian::{U32, U64},
};

use crate::{
    device::MAX_SCANOUTS,
    queue::{CommandType, ResponseType},
};

/// A control queue that reclaims completed commands in a worker.
pub(crate) struct ControlQueue {
    next_fence_id: AtomicU64,
    inner: Arc<SpinLock<ControlQueueInner>>,
    dequeue_work: Arc<WorkItem>,
}

struct ControlQueueInner {
    queue: VirtQueue,
    pending_commands: HashMap<u16, Arc<PendingCommand>>,
}

impl fmt::Debug for ControlQueue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ControlQueue").finish_non_exhaustive()
    }
}

impl ControlQueue {
    pub(crate) const QUEUE_INDEX: u16 = 0;
    const QUEUE_SIZE: u16 = 64;

    pub(crate) fn new(transport: &dyn VirtioTransport) -> Result<Self, CreationError> {
        let queue = VirtQueue::new(Self::QUEUE_INDEX, Self::QUEUE_SIZE, transport)?;
        let inner = Arc::new(SpinLock::new(ControlQueueInner {
            queue,
            pending_commands: HashMap::with_capacity(Self::QUEUE_SIZE as usize),
        }));
        let dequeue_work = WorkItem::new(Box::new({
            let inner = Arc::downgrade(&inner);
            let dequeue_lock = Mutex::new(());
            move || {
                if let Some(inner) = inner.upgrade() {
                    // The work item can be queued while its previous invocation is running.
                    let _guard = dequeue_lock.lock();
                    Self::dequeue_used(&inner);
                }
            }
        }));

        Ok(Self {
            next_fence_id: AtomicU64::new(0),
            inner,
            dequeue_work,
        })
    }

    fn next_fence_id(&self) -> u64 {
        self.next_fence_id.fetch_add(1, Ordering::Relaxed)
    }

    pub(crate) fn get_display_info(&self) -> Result<[ScanoutInfo; MAX_SCANOUTS as usize]> {
        self.submit_command(GetDisplayInfoCmd)
    }

    pub(crate) fn create_resource_2d(
        &self,
        resource_id: u32,
        format_type: ResourceFormat,
        dimension: DrmSize,
    ) -> Result<()> {
        let command =
            CreateResource2dCmd(ResourceCreate2d::new(resource_id, format_type, dimension));
        self.submit_command(command)
    }

    pub(crate) fn attach_resource_backing(
        &self,
        resource_id: u32,
        entries: Vec<MemoryEntry>,
    ) -> Result<()> {
        let command = AttachBacingResourceCmd {
            payload: ResourceAttachBacking::new(resource_id, u32::try_from(entries.len())?),
            entries,
        };
        self.submit_command(command)
    }

    pub(crate) fn unref_resource(&self, resource_id: u32) -> Result<()> {
        let command = UnrefResourceCmd(ResourceUnref::new(resource_id));
        self.submit_command(command)
    }

    pub(crate) fn transfer_to_host_2d(
        &self,
        resource_id: u32,
        rect: DrmRect,
        offset: u64,
        backing: &[DmaStream<ToDevice>],
    ) -> Result<()> {
        let command = TransferToHost2dCmd(TransferToHost2d::new(resource_id, rect, offset));
        self.submit_command(command)
    }

    pub(crate) fn set_scanout(
        &self,
        scanout_id: u32,
        resource_id: u32,
        rect: DrmRect,
    ) -> Result<()> {
        let command = SetScanoutCmd(SetScanout::new(scanout_id, resource_id, rect));
        self.submit_command(command)
    }

    pub(crate) fn flush_resource(&self, resource_id: u32, rect: DrmRect) -> Result<()> {
        let command = FlushResourceCmd(ResourceFlush::new(resource_id, rect));
        self.submit_command(command)
    }

    fn submit_command<C: ControlCommand>(&self, command: C) -> Result<C::Response> {
        let fence_id = C::USE_FENCE.then(|| self.next_fence_id());
        let header = ControlHeader::new(C::COMMAND_TYPE, fence_id);

        let request_len = size_of::<ControlHeader>()
            + command
                .payload_parts()
                .into_iter()
                .map(|part| part.len())
                .sum::<usize>();
        let response_len = size_of::<ControlHeader>() + size_of::<C::Response>();

        let request_dma = DmaStream::<ToDevice>::alloc(request_len.div_ceil(PAGE_SIZE), false)?;
        let response_dma =
            DmaStream::<FromDevice>::alloc_uninit(response_len.div_ceil(PAGE_SIZE), false)?;

        // TODO: write bytes
        let mut offset = 0;
        let request_parts = iter::once(header.as_bytes()).chain(command.payload_parts());
        for part in request_parts.filter(|part| !part.is_empty()) {
            request_dma.write_bytes(offset, part)?;
            offset += part.len();
        }
        request_dma.sync_to_device(0..request_len)?;

        let pending = Arc::new(PendingCommand {
            request_dma,
            response_dma,
            used_len: SpinLock::new(None),
            wait_queue: WaitQueue::new(),
        });
        {
            let mut inner = self.inner.lock();
            let input = Slice::new(&pending.request_dma, 0..request_len);
            let output = Slice::new(&pending.response_dma, 0..response_len);
            let token = inner
                .queue
                .add_dma_bufs(&[&input], &[&output])
                .map_err(|_| errno!(EIO, "failed to submit the VirtIO GPU control command"))?;
            inner.pending_commands.insert(token, pending.clone());

            if inner.queue.should_notify() {
                inner.queue.notify();
            }
        }

        // A timed-out command stays in the pending table until the worker reclaims it.
        const COMMAND_TIMEOUT: Duration = Duration::from_secs(5);
        let used_len = pending
            .wait_queue
            .wait_until_or_timeout(|| *pending.used_len.lock(), &COMMAND_TIMEOUT)?;
        let mut response = vec![0; used_len];
        if used_len != 0 {
            pending.response_dma.sync_from_device(0..used_len)?;
            pending.response_dma.read_bytes(0, &mut response)?;
        }

        let (response_header, response_body) = ControlHeader::read_from_prefix(&response)
            .map_err(|_| errno!(EIO, "invalid VirtIO GPU response header"))?;

        if response_header.type_.get() != C::RESPONSE_TYPE as u32 {
            return Err(errno!(EIO, "invalid VirtIO GPU response type"));
        }

        C::Response::read_from_bytes(response_body)
            .map_err(|_| errno!(EIO, "invalid VirtIO GPU response body"))
    }

    pub(crate) fn has_in_flight(&self) -> bool {
        !self.inner.lock().pending_commands.is_empty()
    }

    pub(crate) fn handle_irq(&self) {
        work_queue::submit_work_item(self.dequeue_work.clone(), WorkPriority::Normal);
    }

    fn dequeue_used(inner: &SpinLock<ControlQueueInner>) {
        loop {
            let (pending, used_len) = {
                let mut inner = inner.lock();
                // Reclaim even short replies so the waiting task can report a protocol error.
                let Ok((token, len)) = inner.queue.pop_used_with_min_bytes(0) else {
                    break;
                };
                (inner.pending_commands.remove(&token), len as usize)
            };

            if let Some(pending) = pending {
                pending.complete(used_len);
            }
        }
    }
}

struct PendingCommand {
    request_dma: DmaStream<ToDevice>,
    response_dma: DmaStream<FromDevice>,
    used_len: SpinLock<Option<usize>>,
    wait_queue: WaitQueue,
}

impl PendingCommand {
    fn complete(&self, used_len: usize) {
        *self.used_len.lock() = Some(used_len);
        self.wait_queue.wake_one();
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, FromBytes, Immutable, IntoBytes)]
struct ControlHeader {
    type_: U32,
    flags: U32,
    fence_id: U64,
    ctx_id: U32,
    ring_idx: u8,
    padding: [u8; 3],
}

impl ControlHeader {
    fn new(command: CommandType, fence_id: Option<u64>) -> Self {
        Self {
            type_: U32::new(command as u32),
            flags: U32::new(if fence_id.is_some() { 1 } else { 0 }),
            fence_id: U64::new(fence_id.unwrap_or_default()),
            ..Self::default()
        }
    }
}

trait ControlCommand {
    type Response: FromBytes;

    const COMMAND_TYPE: CommandType;
    const RESPONSE_TYPE: ResponseType;
    const USE_FENCE: bool;

    fn payload_parts(&self) -> impl IntoIterator<Item = &[u8]>;
}

struct GetDisplayInfoCmd;

impl ControlCommand for GetDisplayInfoCmd {
    type Response = [ScanoutInfo; MAX_SCANOUTS as usize];

    const COMMAND_TYPE: CommandType = CommandType::GetDisplayInfo;
    const RESPONSE_TYPE: ResponseType = ResponseType::DisplayInfo;
    const USE_FENCE: bool = false;

    fn payload_parts(&self) -> impl IntoIterator<Item = &[u8]> {
        iter::empty()
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, FromBytes, Immutable)]
pub(crate) struct ScanoutInfo {
    rect: GpuRect,
    enabled: U32,
    flags: U32,
}

impl ScanoutInfo {
    pub(crate) fn rect(&self) -> DrmRect {
        DrmRect::new(
            self.rect.x.get(),
            self.rect.y.get(),
            self.rect.width.get(),
            self.rect.height.get(),
        )
    }

    pub(crate) fn enabled(&self) -> bool {
        self.enabled.get() != 0
    }
}

struct CreateResource2dCmd(ResourceCreate2d);

impl ControlCommand for CreateResource2dCmd {
    type Response = ();

    const COMMAND_TYPE: CommandType = CommandType::ResourceCreate2d;
    const RESPONSE_TYPE: ResponseType = ResponseType::NoData;
    const USE_FENCE: bool = true;

    fn payload_parts(&self) -> impl IntoIterator<Item = &[u8]> {
        [self.0.as_bytes()]
    }
}

#[repr(u32)]
pub(crate) enum ResourceFormat {
    B8G8R8X8Unorm = 2,
}

// Command payloads following the control header.
#[repr(C)]
#[derive(Immutable, IntoBytes)]
pub(crate) struct ResourceCreate2d {
    resource_id: U32,
    format: U32,
    width: U32,
    height: U32,
}

impl ResourceCreate2d {
    pub(crate) fn new(resource_id: u32, format_type: ResourceFormat, dimension: DrmSize) -> Self {
        Self {
            resource_id: U32::new(resource_id),
            format: U32::new(format_type as u32),
            width: U32::new(dimension.width()),
            height: U32::new(dimension.height()),
        }
    }
}

struct AttachBacingResourceCmd {
    payload: ResourceAttachBacking,
    entries: Vec<MemoryEntry>,
}

impl ControlCommand for AttachBacingResourceCmd {
    type Response = ();

    const COMMAND_TYPE: CommandType = CommandType::ResourceAttachBacking;
    const RESPONSE_TYPE: ResponseType = ResponseType::NoData;
    const USE_FENCE: bool = true;

    fn payload_parts(&self) -> impl IntoIterator<Item = &[u8]> {
        [self.payload.as_bytes(), self.entries.as_bytes()]
    }
}

#[repr(C)]
#[derive(Immutable, IntoBytes)]
pub(crate) struct ResourceAttachBacking {
    resource_id: U32,
    nr_entries: U32,
}

impl ResourceAttachBacking {
    pub(crate) fn new(resource_id: u32, nr_entries: u32) -> Self {
        Self {
            resource_id: U32::new(resource_id),
            nr_entries: U32::new(nr_entries),
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Immutable, IntoBytes)]
pub(crate) struct MemoryEntry {
    addr: U64,
    length: U32,
    padding: U32,
}

impl MemoryEntry {
    pub(crate) fn new(addr: u64, length: u32) -> Self {
        Self {
            addr: U64::new(addr),
            length: U32::new(length),
            padding: U32::new(0),
        }
    }
}

struct UnrefResourceCmd(ResourceUnref);

impl ControlCommand for UnrefResourceCmd {
    type Response = ();

    const COMMAND_TYPE: CommandType = CommandType::ResourceUnref;
    const RESPONSE_TYPE: ResponseType = ResponseType::NoData;
    const USE_FENCE: bool = true;

    fn payload_parts(&self) -> impl IntoIterator<Item = &[u8]> {
        [self.0.as_bytes()]
    }
}

#[repr(C)]
#[derive(Immutable, IntoBytes)]
pub(crate) struct ResourceUnref {
    resource_id: U32,
    padding: U32,
}

impl ResourceUnref {
    pub(crate) fn new(resource_id: u32) -> Self {
        Self {
            resource_id: U32::new(resource_id),
            padding: U32::new(0),
        }
    }
}

struct TransferToHost2dCmd(TransferToHost2d);

impl ControlCommand for TransferToHost2dCmd {
    type Response = ();

    const COMMAND_TYPE: CommandType = CommandType::TransferToHost2d;
    const RESPONSE_TYPE: ResponseType = ResponseType::NoData;
    const USE_FENCE: bool = true;

    fn payload_parts(&self) -> impl IntoIterator<Item = &[u8]> {
        [self.0.as_bytes()]
    }
}

#[repr(C)]
#[derive(Immutable, IntoBytes)]
pub(crate) struct TransferToHost2d {
    rect: GpuRect,
    offset: U64,
    resource_id: U32,
    padding: U32,
}

impl TransferToHost2d {
    pub(crate) fn new(resource_id: u32, rect: DrmRect, offset: u64) -> Self {
        Self {
            rect: rect.into(),
            offset: U64::new(offset),
            resource_id: U32::new(resource_id),
            padding: U32::new(0),
        }
    }
}

struct SetScanoutCmd(SetScanout);

impl ControlCommand for SetScanoutCmd {
    type Response = ();

    const COMMAND_TYPE: CommandType = CommandType::SetScanout;
    const RESPONSE_TYPE: ResponseType = ResponseType::NoData;
    const USE_FENCE: bool = true;

    fn payload_parts(&self) -> impl IntoIterator<Item = &[u8]> {
        [self.0.as_bytes()]
    }
}

#[repr(C)]
#[derive(Immutable, IntoBytes)]
pub(crate) struct SetScanout {
    rect: GpuRect,
    scanout_id: U32,
    resource_id: U32,
}

impl SetScanout {
    pub(crate) fn new(scanout_id: u32, resource_id: u32, rect: DrmRect) -> Self {
        Self {
            rect: rect.into(),
            scanout_id: U32::new(scanout_id),
            resource_id: U32::new(resource_id),
        }
    }
}

struct FlushResourceCmd(ResourceFlush);

impl ControlCommand for FlushResourceCmd {
    type Response = ();

    const COMMAND_TYPE: CommandType = CommandType::ResourceFlush;
    const RESPONSE_TYPE: ResponseType = ResponseType::NoData;
    const USE_FENCE: bool = true;

    fn payload_parts(&self) -> impl IntoIterator<Item = &[u8]> {
        [self.0.as_bytes()]
    }
}

#[repr(C)]
#[derive(Immutable, IntoBytes)]
pub(crate) struct ResourceFlush {
    rect: GpuRect,
    resource_id: U32,
    padding: U32,
}

impl ResourceFlush {
    pub(crate) fn new(resource_id: u32, rect: DrmRect) -> Self {
        Self {
            rect: rect.into(),
            resource_id: U32::new(resource_id),
            padding: U32::new(0),
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, FromBytes, Immutable, IntoBytes)]
struct GpuRect {
    x: U32,
    y: U32,
    width: U32,
    height: U32,
}

impl From<DrmRect> for GpuRect {
    fn from(rect: DrmRect) -> Self {
        Self {
            x: U32::new(rect.x()),
            y: U32::new(rect.y()),
            width: U32::new(rect.width()),
            height: U32::new(rect.height()),
        }
    }
}
