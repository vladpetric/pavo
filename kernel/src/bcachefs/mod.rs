// SPDX-License-Identifier: GPL-2.0

//! bcachefs Rust support — crate root.
//!
//! The Rust sources live alongside the C they bind, organized by subsystem
//! (`fs/btree/*.rs` next to `fs/btree/*.c`, …); this file is the crate root
//! that ties them together. The generated C bindings are namespaced as `c`;
//! the kernel-compat types they reference (bio, locks, `__le*`/`__u*`) are
//! resolved from `bcachefs-shim` in userspace or the `kernel` crate in-kernel.

// no_std is not declared here: both kernel builds pass -Zcrate-attr=no_std on
// the command line - kbuild's Rust rule does it for CONFIG_RUST=y, and
// Makefile.rust.vendor's mod.o rule does it for CONFIG_RUST=n. Declaring it
// here as well was an unused_attributes error on the first of those, fatal
// under CONFIG_WERROR, and no cfg separates the two paths (both set --cfg
// kernel). The userspace build is std and wants none of it.
//
// This crate is edition 2021, where unsafe ops inside unsafe fns don't need an
// inner unsafe block; the in-kernel build compiles us with -D
// unsafe-op-in-unsafe-fn (the kernel's policy), so opt back out crate-wide
// rather than re-styling the hand-written fs/ code and bindgen's output.
#![allow(unsafe_op_in_unsafe_fn)]
// The in-kernel build enables missing_docs; the generated bindings (bindgen's C
// enums + the codegen *Typed enums) have undocumented variants. The kernel's
// own bindings crate allows it for the same reason.
#![allow(missing_docs)]
// The kernel passes its whole rust_allowed_features list as a crate attribute,
// and we take it as given - matching what the kernel permits is the point. Not
// using every feature in it is not a defect in this crate, but under
// -D warnings (CONFIG_WERROR) unused_features makes it a build failure.
#![allow(unused_features)]
// The kernel build's generated extern blocks reference kernel types bindgen
// flags as not FFI-safe (e.g. its_array); harmless, and allowed on the
// kernel's own bindings crate. Userspace's are clean, so there it warns.
#![cfg_attr(kernel, allow(improper_ctypes))]
// util/rcu.rs's FreeAnytime, an auto trait, which its frees specialize on
// (rustc_attrs is #[rustc_specialization_trait]), and util/task's
// Context::ext(), how a poll finds its task - its ContextBuilder is
// local_waker's, too. And #[in_place]'s futures: what holds a task in place,
// or a pool sized for a task's box, says its future's type. And util/task's
// TaskBox names the future an async closure makes from its home
// (async_fn_traits, in the trait's unboxed_closures form). And util/alloc's
// allocators are core's Allocator (allocator_api). And a vstruct family's
// impls for X<Whole> and for X<S: InPlace> don't overlap only as Whole isn't
// InPlace (with_negative_coherence). Unstable, as the kernel's own features
// are: the kernel build has RUSTC_BOOTSTRAP=1, and so does ours
// (.cargo/config.toml).
#![feature(auto_traits, negative_impls, min_specialization, rustc_attrs, context_ext, local_waker,
           type_alias_impl_trait, async_fn_traits, unboxed_closures, allocator_api, marker_trait_attr,
           with_negative_coherence, associated_type_defaults, unsize, coerce_unsized)]
#![allow(internal_features)]
// os/linux_kernel/alloc_tag.rs: a type's codetag has its name, type_name(), as
// a const of the asm that makes it.
#![feature(const_type_name)]
// util/thin.rs's ThinBox::pin_init(): a DST made at a length - its pointer from
// an address and the length (ptr_metadata), its layout from that
// (layout_for_ptr, stable from 1.99 - its feature then a stable_features
// warning, which -D warnings would fail the build on).
#![feature(ptr_metadata, layout_for_ptr)]
#![allow(stable_features)]
// types.rs's Biased: an Option<NonZero<R>> at a field's width, R any of
// NonZero's integers - ZeroablePrimitive, core's bound for them.
#![feature(nonzero_internals)]
// ret_ip!(), C's _RET_IP_ - see os/linux_kernel/kernel.rs.
#![cfg_attr(bch_return_address, feature(core_intrinsics))]
// A cfg the build doesn't declare is an error, not a warning: a misspelled
// CONFIG_ is code silently compiled out. And the kernel version checks,
// cfg(linux_ge = "X.Y"), are declared only by a kernel build: userspace has
// no kernel version, so one there - not inside #[cfg(kernel)] - is a mistake.
// Not in the kernel build: its cfgs are the kernel's .config's, and an option
// a kernel doesn't have that the code tests must be code compiled out, not a
// failed build.
#![cfg_attr(not(kernel), deny(unexpected_cfgs))]
#![cfg_attr(kernel, allow(unexpected_cfgs))]

#[cfg(kernel)]
const __LOG_PREFIX: &[u8] = b"pavofs\0";

/// The kernel crate's concat_literals!(), for the asm the C preprocessor makes
/// from the kernel's headers (os/linux_kernel/*_asm.rs.S, Makefile.rust): what C's asm
/// macros expand to is string literals side by side, which Rust concatenates
/// only through concat!(). Here, before every module: the asm's macros are
/// expanded where they're used - static_branch_unlikely!()'s anywhere - and
/// that's where concat_literals!() is looked up.
#[cfg(kernel)]
#[allow(unused_macros)] // the architectures with no such asm
macro_rules! concat_literals {
    ($($s:literal)*) => { ::core::concat!($($s),*) };
}

/// EBUG_ON(), as an assertion: checked in CONFIG_BCACHEFS_DEBUG builds.
macro_rules! ebug_assert {
    ($($arg:tt)*) => {
        if cfg!(CONFIG_BCACHEFS_DEBUG) {
            assert!($($arg)*);
        }
    };
}

/// An invariant - of a node's format, its keys, its sets; of a buffer sized
/// for what's written to it: checked in CONFIG_BCACHEFS_DEBUG builds,
/// otherwise assumed, and the checks it implies optimized out - code that
/// breaks it is then undefined behaviour, as in C. Each is a precondition for
/// formal verification to prove.
/// Several are checked together, so the optimizer can merge their compares,
/// and assumed one by one - it doesn't split an assumed conjunction. A
/// condition is evaluated before it's assumed: its own arithmetic stays
/// checked, so it compares values the code computes anyway. The conditions
/// are the message, with the caller's location: a message's arguments would
/// cost the fastpaths they're on.
///
/// A check validate makes, of a value in state S, is State::check()'s:
/// assumed of a Validated value, an error of an Unvalidated one.
macro_rules! invariant {
    ($($cond:expr),+ $(,)?) => {
        if !cfg!(CONFIG_BCACHEFS_DEBUG) {
            $(#[allow(unused_unsafe)] unsafe { core::hint::assert_unchecked($cond) };)+
        } else if !($($cond)&&+) {
            panic!(concat!("invariant failed: ", $(stringify!($cond), "; "),+))
        }
    };
}

#[cold]
#[inline(never)]
#[track_caller]
pub(crate) fn invariant_failed(cond: &'static str) -> ! {
    panic!("invariant failed: {cond}")
}

/// The records types defined in Rust that C shares are written from.
pub mod types;
pub mod data_structures;
pub mod locking;
#[cfg_attr(kernel, path = "../os/linux_kernel/mod.rs")]
#[cfg_attr(not(kernel), path = "../os/linux_user/mod.rs")]
pub mod os;
pub use bcachefs_vstructs::{typeinfo, vstruct_family};
pub mod errcode;
/// What a #[derive(Init)] struct's init() fails with, unless it says.
pub type InitError = errcode::BchError;
pub mod posix { pub mod dev; pub mod inode; pub mod mode; }
pub mod init { pub mod module; }
#[cfg(kernel)]
pub(crate) mod pavo;
pub mod util;

pub use paste::paste;
#[doc(hidden)]
pub use cstruct_macros::__prt;
pub mod c {
    #![allow(clippy::missing_safety_doc)]
    #![allow(clippy::too_many_arguments)]
    #![allow(clippy::transmute_int_to_bool)]
    #![allow(clippy::unnecessary_cast)]
    #![allow(clippy::useless_transmute)]
    #![allow(non_upper_case_globals)]
    #![allow(non_camel_case_types)]
    #![allow(non_snake_case)]
    #![allow(unused)]
    #![allow(unnecessary_transmutes)]

    // The kernel's types and functions (bio, __u64, locks, …). Userspace
    // builds take them from bcachefs-shim; the in-kernel build (`--cfg
    // kernel`) from the kernel crate's raw bindings, and what those don't
    // cover - the CRCs, the C shim's - from codegen.rs's.
    #[cfg(not(kernel))]
    pub use bcachefs_shim::c::*;
    // and what the shim's headers had, which the userspace port defines now
    #[cfg(not(kernel))]
    pub use crate::os::c::*;
    #[cfg(kernel)]
    pub use kernel::bindings::*;
    #[cfg(kernel)]
    include!(concat!(env!("BCACHEFS_GEN_DIR"), "/bindings.rs"));

    // kernel::bindings', private here so they're unnameable: a Bio's bvecs
    // are its vec, which C's fillers would write behind
    macro_rules! hidden { ($($f:ident),*) => { $(#[cfg(kernel)] const $f: () = ();)* } }
    hidden!(bio_add_page, __bio_add_page, bio_add_folio, bio_add_folio_nofail, bio_add_virt_nofail,
            bio_add_vmalloc, bio_add_vmalloc_chunk, bio_add_hw_page, bio_add_hw_folio, bio_add_pc_page,
            bio_add_zone_append_page, bio_iov_iter_get_pages, bio_iov_bvec_set);

    // codegen.rs blocklists it: ours, whether kernel::bindings has it or not
    #[cfg(kernel)]
    #[repr(C)]
    pub struct trace_array {
        _unused: [u8; 0],
    }

    // A union bindgen can't make a Rust union - a member isn't Copy - is a
    // struct of these markers over its storage. Zeroed storage is each member zeroed: Zeroable if they
    // all are, which this leaves the derive to check. (The storage, from
    // bindgen 0.73 an __BindgenOpaqueArrayN, codegen.rs makes Zeroable.)
    //
    // SAFETY: a PhantomData - no bytes
    #[cfg(kernel)]
    unsafe impl<T: ::pin_init::Zeroable> ::pin_init::Zeroable for __BindgenUnionField<T> {}

    // C's limits, which the constants use.
    pub const U8_MAX:  u8  = u8::MAX;
    pub const U16_MAX: u16 = u16::MAX;
    pub const U32_MAX: u32 = u32::MAX;
    pub const U64_MAX: u64 = u64::MAX;
    pub const INT_MAX: i32 = i32::MAX;

    // The kernel's rcu_head, which is #define rcu_head callback_head: a
    // macro, which the kernel crate's bindings don't have.
    #[cfg(kernel)]
    pub type rcu_head = callback_head;
    // And file_kattr, struct fileattr before 6.17: fs.h #defines the one
    // name to the other, for C.
    #[cfg(kernel)]
    #[cfg(not(linux_ge = "6.17"))]
    pub type file_kattr = fileattr;
    // And system_dfl_wq and system_percpu_wq, system_unbound_wq and system_wq
    // before 6.17.
    #[cfg(kernel)]
    #[cfg(not(linux_ge = "6.17"))]
    pub use self::{system_unbound_wq as system_dfl_wq, system_wq as system_percpu_wq};
}

