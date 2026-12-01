// SPDX-License-Identifier: MPL-2.0

//! A simpledrm driver backed by the bootloader-provided framebuffer.
//!
//! It obtains framebuffer information from `aster-framebuffer` and registers
//! the resulting DRM device with `aster-drm`.

#![no_std]
#![deny(unsafe_code)]

extern crate alloc;

// Set this crate's log prefix for `ostd::log`.
macro_rules! __log_prefix {
    () => {
        "simpledrm: "
    };
}

use alloc::{sync::Arc, vec};
use core::{fmt::Debug, num::NonZeroU32};

use aster_core::prelude::*;
use aster_drm::{
    device::{DrmDevice, DrmFeatures},
    gem::{DrmGemOps, object::DrmGemObject, shmem::DrmGemShmemBackend},
    kms::{
        DrmKms, DrmKmsOps, KmsModeConfig,
        display_info::{DrmDisplayInfo, SubpixelOrder},
        display_mode::DrmDisplayMode,
        modeset::{
            KmsModesetState,
            atomic::{
                DrmAtomicOps, DrmAtomicState, DrmPlaneCheckLimits,
                atomic_helper_check_connector_routing, atomic_helper_check_crtc_connectors,
                atomic_helper_check_crtc_mode_size, atomic_helper_check_crtc_primary_plane,
                atomic_helper_check_plane, atomic_helper_commit,
                refresh_dirty_fb::atomic_helper_refresh_dirty_fb,
                set_crtc::{KmsSetCrtcConfig, atomic_helper_set_crtc},
            },
        },
        objects::{
            KmsObjectIndex, KmsObjectStore,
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
        software_vblank::DrmSoftwareVblank,
    },
    utils::{DrmSize, DrmSourceRect},
};
use aster_framebuffer::{
    framebuffer::{self, FrameBuffer},
    pixel::PixelFormat,
};
use component::{ComponentInitError, init_component};

const SIMPLEDRM_NAME: &str = "simpledrm";
const SIMPLEDRM_DESC: &str = "DRM driver for simple-framebuffer platform devices";
const SIMPLEDRM_VREFRESH_HZ: u32 = 60;

#[init_component(process)]
fn init() -> Result<(), ComponentInitError> {
    let Some(boot_framebuffer) = framebuffer::FRAMEBUFFER.get() else {
        ostd::warn!("Failed to init: boot framebuffer is unavailable");
        return Ok(());
    };

    let device = match SimpleDrmDevice::new(boot_framebuffer) {
        Ok(device) => device,
        Err(err) => {
            ostd::warn!("Failed to create device: {:?}", err);
            return Ok(());
        }
    };

    if let Err(err) = aster_drm::register_device(Arc::new(device)) {
        ostd::warn!("Failed to register device: {:?}", err);
    }

    Ok(())
}

#[derive(Debug)]
struct SimpleDrmDevice {
    boot_framebuffer: Arc<FrameBuffer>,
    features: DrmFeatures,
    kms: DrmKms,
    software_vblank: DrmSoftwareVblank,
}

impl SimpleDrmDevice {
    fn new(boot_framebuffer: &Arc<FrameBuffer>) -> Result<Self> {
        let mut builder = KmsObjectStoreBuilder::default();
        let pixel_format = match boot_framebuffer.pixel_format() {
            PixelFormat::BgrReserved => DrmPixelFormat::XRGB8888,
            format => {
                // TODO: Derive the exact DRM format once framebuffer initialization
                // preserves the complete boot framebuffer layout.
                // See `aster_framebuffer::framebuffer::init` for boot framebuffer initialization.
                //
                // Until then, advertise XRGB8888 so simpledrm remains available for
                // KMS query tests. This may not match the actual framebuffer layout.
                ostd::warn!(
                    "Boot framebuffer format {:?} has no DRM mapping; assuming XRGB8888",
                    format
                );
                DrmPixelFormat::XRGB8888
            }
        };
        let primary_index = builder.add_plane(DrmPlaneType::Primary, vec![pixel_format])?;
        let crtc_index = builder.add_crtc(0, primary_index, None)?;
        let encoder_index = builder.add_encoder(DrmEncoderType::Virtual)?;
        let connector_index = builder.add_connector(DrmConnectorType::Virtual)?;

        builder.attach_plane_to_crtc(primary_index, crtc_index)?;
        builder.attach_encoder_to_crtc(encoder_index, crtc_index)?;
        builder.attach_connector_to_encoder(connector_index, encoder_index)?;

        let width = u32::try_from(boot_framebuffer.width())?;
        let height = u32::try_from(boot_framebuffer.height())?;

        let mode_config = KmsModeConfig::new(DrmSize::new(1, 1), DrmSize::new(width, height))?
            .set_shadow_buffer();
        let kms = DrmKms::new(mode_config, builder.build()?);

        let crtc = kms
            .object_store()
            .static_objects()
            .lookup_crtc_by_index(crtc_index)
            .unwrap();
        let vblank = crtc.vblank();
        let software_vblank =
            DrmSoftwareVblank::new(vblank, NonZeroU32::new(SIMPLEDRM_VREFRESH_HZ).unwrap());

        Ok(Self {
            boot_framebuffer: boot_framebuffer.clone(),
            features: DrmFeatures::empty(),
            kms,
            software_vblank,
        })
    }

    fn flush_framebuffer(
        &self,
        framebuffer: &DrmFramebuffer,
        source_rect: DrmSourceRect,
    ) -> Result<()> {
        let (Some(x), Some(y), Some(width), Some(height)) = (
            source_rect.x().try_to_pixels(),
            source_rect.y().try_to_pixels(),
            source_rect.width().try_to_pixels(),
            source_rect.height().try_to_pixels(),
        ) else {
            return Err(errno!(
                EINVAL,
                "simpledrm requires a pixel-aligned source rectangle"
            ));
        };
        let output_width = self.boot_framebuffer.width();
        let output_height = self.boot_framebuffer.height();
        if width as usize != output_width || height as usize != output_height {
            return Err(errno!(
                EINVAL,
                "the simpledrm scanout size does not match the physical framebuffer"
            ));
        }

        let bytes_per_pixel = framebuffer.pixel_format().bytes_per_pixel();
        let row_len = width as usize * bytes_per_pixel;
        let destination_pitch = self.boot_framebuffer.line_size();
        if row_len > destination_pitch {
            return Err(errno!(
                EINVAL,
                "the simpledrm scanout row exceeds the physical framebuffer pitch"
            ));
        }

        let source_pitch = framebuffer.pitch() as usize;
        // Modeset validation guarantees that the source rectangle fits in the framebuffer.
        let source_start = framebuffer.offset() as usize
            + y as usize * source_pitch
            + x as usize * bytes_per_pixel;
        let mut row = vec![0; row_len];

        for row_index in 0..output_height {
            let source_offset = source_start + row_index * source_pitch;
            framebuffer
                .gem_object()
                .read_bytes(source_offset, row.as_mut_slice())?;
            let destination_offset = row_index * destination_pitch;
            self.boot_framebuffer
                .write_bytes_at(destination_offset, row.as_slice())?;
        }

        Ok(())
    }
}

impl DrmDevice for SimpleDrmDevice {
    fn name(&self) -> &str {
        SIMPLEDRM_NAME
    }

    fn desc(&self) -> &str {
        SIMPLEDRM_DESC
    }

    fn features(&self) -> DrmFeatures {
        self.features
    }

    fn as_gem_ops(&self) -> Option<&dyn DrmGemOps> {
        Some(self)
    }

    fn as_kms_ops(&self) -> Option<&dyn DrmKmsOps> {
        Some(self)
    }
}

impl DrmGemOps for SimpleDrmDevice {
    fn create_dumb(&self, size: usize) -> Result<Arc<DrmGemObject>> {
        DrmGemShmemBackend::new_object(size)
    }
}

impl DrmKmsOps for SimpleDrmDevice {
    fn kms(&self) -> &DrmKms {
        &self.kms
    }

    fn as_atomic_ops(&self) -> Option<&dyn DrmAtomicOps> {
        Some(self)
    }

    fn probe_connector(&self, _connector: &DrmConnector) -> Result<DrmConnectorProbeState> {
        const SIMPLEDRM_VREFRESH_HZ: u32 = 60;
        const SIMPLEDRM_ASSUMED_DPI: u32 = 96;

        let width = u32::try_from(self.boot_framebuffer.width())?;
        let height = u32::try_from(self.boot_framebuffer.height())?;
        let resolution = DrmSize::new(width, height);

        let display_mode = DrmDisplayMode::from_size(resolution, SIMPLEDRM_VREFRESH_HZ)?;
        // `simpledrm` only has the boot framebuffer's pixel geometry here,
        // so it relies on the shared physical-size fallback path.
        let display_info =
            DrmDisplayInfo::from_dpi(resolution, SIMPLEDRM_ASSUMED_DPI, SubpixelOrder::Unknown)?;
        Ok(DrmConnectorProbeState::new(
            DrmConnectorStatus::Connected,
            vec![display_mode],
            display_info,
        ))
    }

    fn set_crtc(
        &self,
        modeset_state: &mut KmsModesetState,
        object_store: &KmsObjectStore,
        crtc: &Arc<DrmCrtc>,
        set_crtc_config: Option<KmsSetCrtcConfig>,
    ) -> Result<()> {
        atomic_helper_set_crtc(modeset_state, object_store, crtc, set_crtc_config, self)
    }

    fn refresh_dirty_fb(
        &self,
        modeset_state: &mut KmsModesetState,
        object_store: &KmsObjectStore,
        framebuffer: &Arc<DrmFramebuffer>,
    ) -> Result<()> {
        atomic_helper_refresh_dirty_fb(modeset_state, object_store, framebuffer, self)
    }

    fn enable_vblank(&self, crtc_index: KmsObjectIndex) -> Result<()> {
        if crtc_index.get() != 0 {
            return Err(errno!(EINVAL, "the DRM CRTC index is invalid"));
        }
        self.software_vblank.enable()?;

        Ok(())
    }

    fn disable_vblank(&self, crtc_index: KmsObjectIndex) {
        if crtc_index.get() != 0 {
            return;
        }
        self.software_vblank.disable();
    }
}

impl DrmAtomicOps for SimpleDrmDevice {
    fn atomic_check(
        &self,
        modeset_state: &KmsModesetState,
        object_store: &KmsObjectStore,
        atomic_state: &mut DrmAtomicState,
    ) -> Result<()> {
        atomic_helper_check_plane(
            modeset_state,
            object_store,
            atomic_state,
            DrmPlaneCheckLimits::new(1 << 16, 1 << 16, false, false),
        )?;
        atomic_helper_check_crtc_mode_size(
            modeset_state,
            object_store,
            atomic_state,
            DrmSize::new(
                u32::try_from(self.boot_framebuffer.width())?,
                u32::try_from(self.boot_framebuffer.height())?,
            ),
        )?;
        atomic_helper_check_crtc_primary_plane(modeset_state, object_store, atomic_state)?;
        atomic_helper_check_crtc_connectors(modeset_state, object_store, atomic_state)?;
        atomic_helper_check_connector_routing(modeset_state, object_store, atomic_state)?;
        Ok(())
    }

    fn atomic_commit(
        &self,
        modeset_state: &mut KmsModesetState,
        object_store: &KmsObjectStore,
        atomic_state: &DrmAtomicState,
    ) -> Result<()> {
        for (crtc_index, new_crtc_state) in atomic_state.crtc_states.iter() {
            let old_state = modeset_state.crtc_state(*crtc_index);
            let crtc = object_store
                .static_objects()
                .lookup_crtc_by_index(*crtc_index)
                .unwrap();

            match (old_state.is_active(), new_crtc_state.is_active()) {
                (false, true) => {
                    crtc.vblank().enable();
                    if let Err(error) = self.enable_vblank(*crtc_index) {
                        crtc.vblank().disable();
                        return Err(error);
                    }
                }
                (true, false) => {
                    self.disable_vblank(*crtc_index);
                    crtc.vblank().disable();
                }
                _ => {}
            }
        }

        atomic_helper_commit(modeset_state, object_store, atomic_state)?;
        Ok(())
    }

    fn atomic_commit_tail(&self, modeset_state: &KmsModesetState, object_store: &KmsObjectStore) {
        let crtc = object_store
            .static_objects()
            .crtcs()
            .next()
            .expect("simpledrm only has one CRTC");
        if !modeset_state.crtc_state(crtc.index()).is_active() {
            return;
        }

        // Static objects keeps the primary plane alive.
        let primary_plane = crtc.primary_plane().upgrade().unwrap();
        let plane_state = modeset_state.plane_state(primary_plane.index());
        let Some(framebuffer) = plane_state.framebuffer() else {
            return;
        };

        if let Err(error) = self.flush_framebuffer(framebuffer.as_ref(), plane_state.source_rect())
        {
            ostd::warn!("simpledrm framebuffer flush failed: {:?}", error);
        }
    }
}
