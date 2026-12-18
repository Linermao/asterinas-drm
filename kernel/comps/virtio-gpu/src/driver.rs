// SPDX-License-Identifier: MPL-2.0

//! VirtIO GPU matching and queue initialization.

use alloc::{sync::Arc, vec::Vec};

use aster_virtio::{
    bus::VirtioDevice,
    device::{VirtioDeviceError, VirtioDeviceType},
    driver::VirtioDriver,
    queue::VirtQueue,
    transport::DeviceStatus,
};
use ostd::sync::Mutex;

const CONTROL_QUEUE_INDEX: u16 = 0;
const CURSOR_QUEUE_INDEX: u16 = 1;
const CONTROL_QUEUE_SIZE: u16 = 64;
const CURSOR_QUEUE_SIZE: u16 = 16;

pub(super) struct VirtioGpuDriver {
    queues: Mutex<Vec<[VirtQueue; 2]>>,
}

impl VirtioGpuDriver {
    pub(super) fn new() -> Self {
        Self {
            queues: Mutex::new(Vec::new()),
        }
    }
}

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
        let transport = device.payload().as_ref();
        let control_queue = VirtQueue::new(CONTROL_QUEUE_INDEX, CONTROL_QUEUE_SIZE, transport)?;
        let cursor_queue = VirtQueue::new(CURSOR_QUEUE_INDEX, CURSOR_QUEUE_SIZE, transport)?;
        transport.add_device_status(DeviceStatus::DRIVER_OK)?;
        self.queues.lock().push([control_queue, cursor_queue]);
        Ok(())
    }
}
