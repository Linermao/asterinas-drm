// SPDX-License-Identifier: MPL-2.0

//! A DRM device backed by a VirtIO GPU.

use alloc::{boxed::Box, sync::Arc, vec, vec::Vec};
use core::num::NonZeroU32;

use aster_core::prelude::*;
use aster_drm::{
    device::{DrmDevice, DrmFeatures},
    gem::{DrmGemOps, object::DrmGemObject},
    kms::{
        DrmKms, DrmKmsOps, KmsModeConfig,
        display_info::DrmDisplayInfo,
        display_mode::DrmDisplayMode,
        modeset::{
            KmsModesetState,
            atomic::{
                DrmAtomicOps, DrmAtomicState, DrmModeCheckLimits, DrmPlaneCheckLimits,
                set_crtc::KmsSetCrtcConfig,
            },
        },
        objects::{
            KmsObjectStore,
            builder::KmsObjectStoreBuilder,
            connector::{
                DrmConnector, DrmConnectorProbeState, DrmConnectorStatus, DrmConnectorType,
            },
            crtc::DrmCrtc,
            encoder::DrmEncoderType,
            framebuffer::DrmFramebuffer,
            plane::DrmPlaneType,
        },
        pixel_format::DrmPixelFormat,
    },
    utils::{DrmRect, DrmSize, DrmSourceRect},
};
use aster_virtio::{bus::VirtioDevice, device::VirtioDeviceError, transport::DeviceStatus};
use ostd::{arch::trap::TrapFrame, io::IoMem, mm::VmIoOnce, sync::Mutex};

use crate::{
    gem::{VirtioGpuGemBackend, VirtioGpuResources, XRGB8888_BYTES_PER_PIXEL},
    queue::{
        control::{ControlQueue, ScanoutInfo},
        cursor::CursorQueue,
    },
};

pub(super) const MAX_SCANOUTS: u32 = 16;

#[repr(usize)]
enum ConfigRegister {
    EventsRead = 0,
    EventsClear = 4,
    NumScanouts = 8,
}

const MAX_FB_DIMENSION: u32 = 8192;
const DEFAULT_REFRESH_HZ: NonZeroU32 = NonZeroU32::new(60).unwrap();

#[derive(Debug)]
pub(super) struct VirtioGpuDevice {
    virtio_device: Arc<VirtioDevice>,
    config: IoMem, 

    control_queue: Arc<ControlQueue>,
    #[expect(dead_code)]
    cursor_queue: CursorQueue,

    resources: Arc<VirtioGpuResources>,
    display_infos: Mutex<Option<[ScanoutInfo; MAX_SCANOUTS as usize]>>,
    scanouts: Mutex<Box<[ScanoutState]>>,

    kms: DrmKms,
}

impl VirtioGpuDevice {
    pub(super) fn init(virtio_device: Arc<VirtioDevice>) -> Result<(), VirtioDeviceError> {
        let transport = virtio_device.payload().as_ref();
        let config = transport
            .device_config_mem()
            .ok_or(VirtioDeviceError::UnsupportedConfig)?;
        let num_scanouts = u32::from_le(
            config
                .read_once::<u32>(ConfigRegister::NumScanouts as usize)
                .map_err(|_| VirtioDeviceError::UnsupportedConfig)?,
        );
        if num_scanouts == 0 || num_scanouts > MAX_SCANOUTS {
            return Err(VirtioDeviceError::UnsupportedConfig);
        }

        let kms = Self::build_kms(num_scanouts).map_err(|error| {
            ostd::error!("failed to initialize DRM state: {error:?}");
            VirtioDeviceError::Initialization(error.into())
        })?;

        let control_queue = Arc::new(ControlQueue::new(transport)?);
        let cursor_queue = CursorQueue::new(transport)?;

        let resources = VirtioGpuResources::new(control_queue.clone());
        let device = Arc::new(Self {
            virtio_device,
            config,
            control_queue,
            resources,
            cursor_queue,
            display_infos: Mutex::new(None),
            scanouts: Mutex::new((0..num_scanouts).map(|_| ScanoutState::default()).collect()),
            kms,
        });

        let transport = device.virtio_device.payload().as_ref();
        // Registers IRQ callbacks.
        transport.register_queue_callback(
            ControlQueue::QUEUE_INDEX,
            Box::new({
                let device = Arc::downgrade(&device);
                move |_: &TrapFrame| {
                    if let Some(device) = device.upgrade() {
                        device.control_queue.handle_irq();
                    }
                }
            }),
            false,
        )?;
        transport.add_device_status(DeviceStatus::DRIVER_OK)?;
        aster_drm::register_device(device.clone()).map_err(|error| {
            ostd::error!("failed to register DRM device: {error:?}");
            VirtioDeviceError::Initialization(error.into())
        })
    }

    fn build_kms(num_scanouts: u32) -> Result<DrmKms> {
        let mut builder = KmsObjectStoreBuilder::default();

        for _ in 0..num_scanouts {
            let primary =
                builder.add_plane(DrmPlaneType::Primary, vec![DrmPixelFormat::XRGB8888])?;
            let crtc = builder.add_crtc(0, primary, None)?;
            builder.set_crtc_vblank_timer(crtc, DEFAULT_REFRESH_HZ)?;
            let encoder = builder.add_encoder(DrmEncoderType::Virtual)?;
            let connector = builder.add_connector(DrmConnectorType::Virtual)?;

            builder.attach_plane_to_crtc(primary, crtc)?;
            builder.attach_encoder_to_crtc(encoder, crtc)?;
            builder.attach_connector_to_encoder(connector, encoder)?;
        }

        let mode_config = KmsModeConfig::new(
            DrmSize::new(1, 1),
            DrmSize::new(MAX_FB_DIMENSION, MAX_FB_DIMENSION),
        )?;

        Ok(DrmKms::new(mode_config, builder.build()?))
    }
}

impl DrmDevice for VirtioGpuDevice {
    fn name(&self) -> &str {
        "virtio_gpu"
    }

    fn desc(&self) -> &str {
        "virtio GPU"
    }

    fn features(&self) -> DrmFeatures {
        DrmFeatures::empty()
    }

    fn as_gem_ops(&self) -> Option<&dyn DrmGemOps> {
        Some(self)
    }

    fn as_kms_ops(&self) -> Option<&dyn DrmKmsOps> {
        Some(self)
    }
}

impl DrmGemOps for VirtioGpuDevice {
    fn create_dumb(
        &self,
        dimensions: DrmSize,
        bpp: u32,
        size_bytes: usize,
    ) -> Result<Arc<DrmGemObject>> {
        if !dimensions.is_within(1..=MAX_FB_DIMENSION, 1..=MAX_FB_DIMENSION) {
            return Err(errno!(
                EINVAL,
                "the VirtIO GPU dumb buffer dimensions are unsupported"
            ));
        }
        if bpp != XRGB8888_BYTES_PER_PIXEL * u8::BITS {
            return Err(errno!(
                EINVAL,
                "the VirtIO GPU dumb buffer must be packed XRGB8888"
            ));
        }

        self.resources.create_dumb(dimensions, size_bytes)
    }
}

impl DrmKmsOps for VirtioGpuDevice {
    fn kms(&self) -> &DrmKms {
        &self.kms
    }

    fn as_atomic_ops(&self) -> Option<&dyn DrmAtomicOps> {
        Some(self)
    }

    fn probe_connector(&self, connector: &DrmConnector) -> Result<DrmConnectorProbeState> {
        const DISPLAY_EVENT: u32 = 1 << 0;

        let scanout_info = {
            let mut caches = self.display_infos.lock();
            let events = u32::from_le(
                self.config
                    .read_once::<u32>(ConfigRegister::EventsRead as usize)?,
            );
            if events & DISPLAY_EVENT != 0 {
                *caches = None;
                self.config
                    .write_once(ConfigRegister::EventsClear as usize, &DISPLAY_EVENT.to_le())?;
            }

            if caches.is_none() {
                *caches = Some(self.control_queue.get_display_info()?);
            }

            let connector_index = connector.index().get();
            caches
                .as_ref()
                .and_then(|scanouts| scanouts.get(connector_index))
                .copied()
                .ok_or(errno!(EINVAL, "TODO: "))?
        };

        let status = if scanout_info.enabled() {
            DrmConnectorStatus::Connected
        } else {
            DrmConnectorStatus::Disconnected
        };

        let size = scanout_info.rect().size();
        let modes = if scanout_info.enabled()
            && size.is_within(1..=MAX_FB_DIMENSION, 1..=MAX_FB_DIMENSION)
        {
            vec![DrmDisplayMode::from_size(size, DEFAULT_REFRESH_HZ.get())?]
        } else {
            Vec::new()
        };

        Ok(DrmConnectorProbeState::new(
            status,
            modes,
            DrmDisplayInfo::default(),
        ))
    }

    fn set_crtc(
        &self,
        modeset_state: &mut KmsModesetState,
        object_store: &KmsObjectStore,
        crtc: &Arc<DrmCrtc>,
        set_crtc_config: Option<KmsSetCrtcConfig>,
    ) -> Result<()> {
        let mut atomic_state = DrmAtomicState::build_from_set_crtc_requests(
            modeset_state,
            object_store,
            crtc,
            set_crtc_config.as_ref(),
        )?;

        self.atomic_check(modeset_state, object_store, &mut atomic_state)?;
        self.atomic_commit(modeset_state, object_store, &atomic_state)?;
        self.atomic_commit_tail(modeset_state, object_store);

        Ok(())
    }

    fn refresh_dirty_fb(
        &self,
        modeset_state: &mut KmsModesetState,
        object_store: &KmsObjectStore,
        framebuffer: &Arc<DrmFramebuffer>,
    ) -> Result<()> {
        let Some(mut atomic_state) =
            DrmAtomicState::build_from_refresh_dirty_fb(modeset_state, object_store, framebuffer)?
        else {
            return Ok(());
        };

        self.atomic_check(modeset_state, object_store, &mut atomic_state)?;
        self.atomic_commit(modeset_state, object_store, &atomic_state)?;
        self.atomic_commit_tail(modeset_state, object_store);

        Ok(())
    }
}

impl DrmAtomicOps for VirtioGpuDevice {
    fn atomic_check(
        &self,
        modeset_state: &KmsModesetState,
        object_store: &KmsObjectStore,
        atomic_state: &mut DrmAtomicState,
    ) -> Result<()> {
        atomic_state.check(
            modeset_state,
            object_store,
            DrmPlaneCheckLimits::new(1 << 16, 1 << 16, false, false),
            DrmModeCheckLimits::new(
                DrmSize::new(1, 1),
                DrmSize::new(MAX_FB_DIMENSION, MAX_FB_DIMENSION),
            ),
        )?;
        Ok(())
    }

    fn atomic_commit(
        &self,
        modeset_state: &mut KmsModesetState,
        object_store: &KmsObjectStore,
        atomic_state: &DrmAtomicState,
    ) -> Result<()> {
        atomic_state.commit(modeset_state, object_store)
    }

    fn atomic_commit_tail(&self, modeset_state: &KmsModesetState, object_store: &KmsObjectStore) {
        let mut scanouts = self.scanouts.lock();
        for crtc in object_store.static_objects().crtcs() {
            let index = crtc.index();
            let scanout_id = index.get() as u32;
            let scanout_state = &mut scanouts[index.get()];
            let primary = crtc.primary_plane().upgrade().unwrap();
            let plane_state = modeset_state.plane_state(primary.index());
            let framebuffer = if modeset_state.crtc_state(index).is_active() {
                plane_state.framebuffer()
            } else {
                None
            };
            if let Err(error) = scanout_state.update(
                &self.control_queue,
                scanout_id,
                framebuffer,
                plane_state.source_rect(),
            ) {
                ostd::warn!("failed to update VirtIO GPU scanout {scanout_id}: {error:?}");
            }
        }
    }
}

#[derive(Debug, Default)]
struct ScanoutState {
    resource_id: u32,
    rect: DrmRect,
    // Keep the last confirmed binding alive until the device accepts a new one.
    _framebuffer: Option<Arc<DrmFramebuffer>>,
    needs_rebind: bool,
}

impl ScanoutState {
    fn update(
        &mut self,
        queue: &ControlQueue,
        scanout_id: u32,
        framebuffer: Option<&Arc<DrmFramebuffer>>,
        source: DrmSourceRect,
    ) -> Result<()> {
        let (resource_id, rect) = if let Some(framebuffer) = framebuffer {
            let (Some(x), Some(y), Some(width), Some(height)) = (
                source.x().try_to_pixels(),
                source.y().try_to_pixels(),
                source.width().try_to_pixels(),
                source.height().try_to_pixels(),
            ) else {
                return Err(errno!(
                    EINVAL,
                    "the VirtIO GPU requires a pixel-aligned source rectangle"
                ));
            };
            let rect = DrmRect::new(x, y, width, height);
            if rect.is_empty() {
                return Err(errno!(EINVAL, "the VirtIO GPU source rectangle is empty"));
            }
            let backend = VirtioGpuGemBackend::for_framebuffer(framebuffer)?;
            backend.transfer_to_host(rect)?;
            (backend.resource_id(), rect)
        } else {
            // Resource ID zero disables the scanout.
            (0, DrmRect::default())
        };

        if self.needs_rebind || self.resource_id != resource_id || self.rect != rect {
            // A timeout leaves the actual device binding uncertain until the next commit.
            self.needs_rebind = true;
            queue.set_scanout(scanout_id, resource_id, rect)?;
            *self = Self {
                resource_id,
                rect,
                _framebuffer: framebuffer.cloned(),
                needs_rebind: false,
            };
        }
        if framebuffer.is_some() {
            queue.flush_resource(resource_id, rect)?;
        }
        Ok(())
    }
}
