// SPDX-License-Identifier: MPL-2.0

use aster_virtio::{
    queue::{CreationError, VirtQueue},
    transport::VirtioTransport,
};
use ostd::sync::Mutex;

/// A cursor queue with at most one command in flight.
#[derive(Debug)]
pub(crate) struct CursorQueue {
    #[expect(dead_code)]
    queue: Mutex<VirtQueue>,
}

impl CursorQueue {
    pub(crate) const INDEX: u16 = 1;
    const SIZE: u16 = 16;

    pub(crate) fn new(transport: &dyn VirtioTransport) -> Result<Self, CreationError> {
        let queue = Mutex::new(VirtQueue::new(Self::INDEX, Self::SIZE, transport)?);

        Ok(Self { queue })
    }
}
