// SPDX-License-Identifier: MPL-2.0

//! VirtIO GPU matching and probing.

use alloc::sync::Arc;

use aster_virtio::{
    bus::VirtioDevice,
    device::{VirtioDeviceError, VirtioDeviceType},
    driver::VirtioDriver,
};

use super::device::VirtioGpuDevice;

pub(super) struct VirtioGpuDriver;

impl VirtioDriver for VirtioGpuDriver {
    fn name(&self) -> &str {
        "virtio_gpu"
    }

    fn match_data(&self) -> &VirtioDeviceType {
        &VirtioDeviceType::Gpu
    }

    fn negotiate_features(&self, _offered: u64) -> u64 {
        0
    }

    fn probe(
        &self,
        device: Arc<VirtioDevice>,
        _negotiated_features: u64,
    ) -> Result<(), VirtioDeviceError> {
        ostd::debug!("probing {device:?}");
        VirtioGpuDevice::init(device)
    }
}
