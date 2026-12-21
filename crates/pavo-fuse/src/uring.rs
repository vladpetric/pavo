//! FUSE over io_uring (DESIGN.md §12). The kernel keeps one request queue
//! per possible CPU and hands each request to an entry registered for the
//! queue of the CPU it came from, so submitters on different CPUs no longer
//! meet on one lock. Here every ring has one entry and one thread; each
//! queue gets `slots` of them, so a request that blocks (an fsync waiting
//! for the log) stalls only one slot of one CPU. FORGET, INTERRUPT and
//! notifications still go through /dev/fuse.

use crate::abi::{self, uring};
use io_uring::{IoUring, cqueue, opcode, squeue, types};
use std::io;
use std::os::fd::RawFd;

/// The number of queues the kernel makes: possible CPUs.
pub fn queues() -> usize {
    std::fs::read_to_string("/sys/devices/system/cpu/possible")
        .ok()
        .and_then(|s| s.trim().rsplit(['-', ',']).next().and_then(|n| n.parse::<usize>().ok()))
        .map_or_else(|| std::thread::available_parallelism().map_or(1, |n| n.get()), |last| last + 1)
}

/// One ring entry's buffers, at fixed addresses for the kernel.
pub struct Entry {
    header: Box<uring::ReqHeader>,
    payload: Vec<u8>,
    iov: Box<[libc::iovec; 2]>,
    ring: IoUring<squeue::Entry128, cqueue::Entry>,
    dev: RawFd,
    qid: u16,
}

pub enum Next<'a> {
    /// A request in classic layout (in header, op header, payload).
    Request(&'a [u8]),
    /// The connection is gone.
    Closed,
}

impl Entry {
    pub fn new(dev: RawFd, qid: u16, max_payload: usize) -> io::Result<Entry> {
        // SAFETY: a plain-old-data struct, valid when zeroed.
        let mut header: Box<uring::ReqHeader> = Box::new(unsafe { std::mem::zeroed() });
        let mut payload = vec![0u8; max_payload];
        let iov = Box::new([
            libc::iovec { iov_base: (&mut *header as *mut uring::ReqHeader).cast(), iov_len: size_of::<uring::ReqHeader>() },
            libc::iovec { iov_base: payload.as_mut_ptr().cast(), iov_len: payload.len() },
        ]);
        // One thread per ring: completions run in it when it waits, not
        // through a signal (DEFER_TASKRUN needs SINGLE_ISSUER).
        let ring = IoUring::<squeue::Entry128, cqueue::Entry>::builder()
            .setup_single_issuer()
            .setup_defer_taskrun()
            .build(2)?;
        let mut e = Entry { header, payload, iov, ring, dev, qid };
        e.submit(uring::CMD_REGISTER, 0)?;
        Ok(e)
    }

    fn submit(&mut self, cmd_op: u32, commit_id: u64) -> io::Result<()> {
        let req = uring::CmdReq { flags: 0, commit_id, qid: self.qid, padding: [0; 6] };
        let mut cmd = [0u8; 80];
        // SAFETY: CmdReq is repr(C) plain data, smaller than the area.
        let bytes = unsafe { std::slice::from_raw_parts((&req as *const uring::CmdReq).cast::<u8>(), size_of::<uring::CmdReq>()) };
        cmd[..bytes.len()].copy_from_slice(bytes);
        let sqe = opcode::UringCmd80::new(types::Fd(self.dev), cmd_op)
            .cmd(cmd)
            .addr(Some(self.iov.as_ptr() as u64))
            .len(2)
            .build();
        // SAFETY: the buffers the SQE points at live as long as `self`.
        unsafe { self.ring.submission().push(&sqe).map_err(|_| io::Error::other("submission queue full"))? };
        self.ring.submit()?;
        Ok(())
    }

    /// Waits for the next request, in `msg` (the classic layout, so the
    /// usual parser reads it).
    pub fn next<'a>(&mut self, msg: &'a mut Vec<u8>) -> io::Result<Next<'a>> {
        loop {
            self.ring.submit_and_wait(1)?;
            let Some(cqe) = self.ring.completion().next() else { continue };
            let res = cqe.result();
            if res < 0 {
                return match -res {
                    libc::ENOTCONN | libc::ECONNABORTED | libc::ECANCELED | libc::ENODEV => Ok(Next::Closed),
                    libc::EINTR | libc::EAGAIN => continue,
                    e => Err(io::Error::from_raw_os_error(e)),
                };
            }
            let h: abi::InHeader = abi::read_pod(&self.header.in_out);
            let psz = (self.header.ent.payload_sz as usize).min(self.payload.len());
            let op_len = (h.len as usize).saturating_sub(size_of::<abi::InHeader>() + psz).min(uring::OP_IN_OUT_SZ);
            msg.clear();
            msg.extend_from_slice(&self.header.in_out[..size_of::<abi::InHeader>()]);
            msg.extend_from_slice(&self.header.op_in[..op_len]);
            msg.extend_from_slice(&self.payload[..psz]);
            return Ok(Next::Request(msg));
        }
    }

    /// Commits `reply` (out header and body, as for /dev/fuse) and asks for
    /// the next request. A reply that does not fit goes out as EIO: the
    /// entry must stay registered, or its CPU's requests could wait forever.
    pub fn commit(&mut self, unique: u64, reply: &[u8]) -> io::Result<()> {
        let hdr = size_of::<abi::OutHeader>();
        let body = &reply[hdr.min(reply.len())..];
        if reply.len() < hdr || body.len() > self.payload.len() {
            log::error!("reply to request {unique}: {} bytes do not fit a ring entry; EIO instead", reply.len());
            let eio = abi::OutHeader { len: hdr as u32, error: -libc::EIO, unique };
            self.header.in_out[..hdr].copy_from_slice(abi::as_bytes(&eio));
            self.header.ent.payload_sz = 0;
        } else {
            self.header.in_out[..hdr].copy_from_slice(&reply[..hdr]);
            self.payload[..body.len()].copy_from_slice(body);
            self.header.ent.payload_sz = body.len() as u32;
        }
        self.submit(uring::CMD_COMMIT_AND_FETCH, unique)
    }
}
