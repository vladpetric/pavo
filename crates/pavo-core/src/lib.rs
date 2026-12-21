//! PAVO core: the RAM tier, the log, writeback and the FUSE filesystem.

pub mod acl;
pub mod apply;
pub mod classify;
pub mod fs;
pub mod integrity;
pub mod limits;
pub mod log;
pub mod lower;
pub mod memfile;
pub mod pressure;
pub mod record;
pub mod recovery;
pub mod sys;
pub mod writeback;
