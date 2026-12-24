// SPDX-License-Identifier: MPL-2.0

pub(crate) mod control;
pub(crate) mod cursor;

// VirtIO 1.3, section 5.7.6.7. Only the wire header stores raw type codes.
#[repr(u32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum CommandType {
    GetDisplayInfo = 0x0100,
    ResourceCreate2d = 0x0101,
    ResourceUnref = 0x0102,
    SetScanout = 0x0103,
    ResourceFlush = 0x0104,
    TransferToHost2d = 0x0105,
    ResourceAttachBacking = 0x0106,
}

#[repr(u32)]
pub(super) enum ResponseType {
    NoData = 0x1100,
    DisplayInfo = 0x1101,
}
