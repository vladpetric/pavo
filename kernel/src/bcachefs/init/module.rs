// SPDX-License-Identifier: GPL-2.0

//! PAVO's module: what its init makes and its exit undoes.

use crate::errcode::BchError;
use crate::message;
use crate::os::module::{ModuleExit, ThisModule};
use crate::util::log::Log;

/// Undoes what of bcachefs_init() was done: each exit a no-op on what wasn't
/// made.
pub(crate) fn bcachefs_exit(m: &ModuleExit) {
    crate::pavo::unregister();
    let q = m.quiesce();
    crate::pavo::exit(&q);
    crate::util::maybe_rcu_alloc::free_exit(&q);
    crate::util::task::TASKS.exit(&q);
    Log::NO_FS.info(message!("unloaded"));
}

crate::init_fn! {
    pub(crate) fn bcachefs_init(m: &ThisModule) -> Result<(), BchError> {
        crate::os::kernel::page_address_check()?;
        crate::os::simd::init(|_isa| {});
        crate::util::maybe_rcu_alloc::free_init()?;
        crate::util::task::TASKS.init(m, crate::util::task::TaskList::new)?;
        crate::pavo::init(m)?;
        Log::NO_FS.info(message!("loaded"));
        Ok(())
    }
}

crate::module_info!("license" = "GPL");
crate::module_info!("description" = "PAVO: a git-aware filesystem");
crate::module_info!("version" = "0.9.0");
crate::module_info!("author" = "Vlad Petric");
