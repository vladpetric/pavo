// SPDX-License-Identifier: GPL-2.0

//! The errors the kernel wrappers name: plain errnos here.

use crate::util::errno::Errno;

pub type BchError = Errno;

pub struct Errcode;

#[allow(non_upper_case_globals)]
impl Errcode {
    pub const ENOMEM_page_address_check: Errno = Errno::ENOMEM;
    pub const EINVAL_page_address_mismatch: Errno = Errno::EINVAL;
}
