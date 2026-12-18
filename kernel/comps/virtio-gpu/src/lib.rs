// SPDX-License-Identifier: MPL-2.0

//! VirtIO GPU driver registered on the VirtIO bus.

#![no_std]
#![deny(unsafe_code)]

extern crate alloc;

use aster_virtio::driver as virtio_driver;
use component::{ComponentInitError, init_component};

use self::driver::VirtioGpuDriver;

macro_rules! __log_prefix {
    () => {
        "virtio-gpu: "
    };
}

mod driver;

#[init_component(process)]
fn init() -> Result<(), ComponentInitError> {
    virtio_driver::register_driver(VirtioGpuDriver::new()).unwrap();
    Ok(())
}
