// SPDX-License-Identifier: MPL-2.0

use alloc::sync::Arc;

use aster_core::prelude::*;

use super::{DrmAtomicRequest, DrmAtomicState};
use crate::kms::{
    modeset::KmsModesetState,
    objects::{
        KmsObjectStore, crtc::DrmCrtc, framebuffer::DrmFramebuffer, property::DrmStandardProperty,
    },
};

impl DrmAtomicState {
    /// Builds a legacy page flip that replaces the primary plane's framebuffer.
    pub fn build_from_page_flip(
        modeset_state: &KmsModesetState,
        object_store: &KmsObjectStore,
        crtc: &Arc<DrmCrtc>,
        framebuffer: &Arc<DrmFramebuffer>,
    ) -> Result<Self> {
        if !modeset_state.crtc_state(crtc.index()).is_active() {
            return Err(errno!(EINVAL, "a page flip requires an active CRTC"));
        }

        let primary_plane = crtc.primary_plane().upgrade().ok_or(Errno::ENOENT)?;
        let plane_index = primary_plane.index();
        let plane_state = modeset_state.plane_state(plane_index);
        let current_framebuffer = plane_state
            .framebuffer()
            .filter(|_| plane_state.crtc().ptr_eq(&Arc::downgrade(crtc)))
            .ok_or_else(|| errno!(EBUSY, "the CRTC has no primary scanout framebuffer"))?;

        let request = DrmAtomicRequest::from_standard_properties(
            object_store.static_objects(),
            primary_plane.id(),
            &[(DrmStandardProperty::FbId, u64::from(framebuffer.id()))],
        )?;
        let atomic_state = Self::build_from_requests(modeset_state, object_store, &[request])?;

        let pending_framebuffer = atomic_state.plane_states[&plane_index]
            .framebuffer()
            .ok_or(Errno::ENOENT)?;
        if pending_framebuffer.pixel_format() != current_framebuffer.pixel_format() {
            return Err(errno!(
                EINVAL,
                "a page flip cannot change the framebuffer format"
            ));
        }

        Ok(atomic_state)
    }
}
