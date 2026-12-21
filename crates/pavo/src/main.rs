//! The `pavo` command: format a log, mount, recover, inspect.

use clap::{Parser, Subcommand};
use pavo_core::fs::Pavo;
use pavo_core::integrity::Integrity;
use pavo_core::log::{self as plog, Log};
use pavo_core::lower::Lower;
use pavo_core::pressure;
use pavo_core::record::Record;
use pavo_core::recovery;
use pavo_core::writeback::Writeback;
use pavo_fuse::{MountOptions, Session};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

#[derive(Parser)]
#[command(name = "pavo", about = "PAVO: a git-aware overlay filesystem with a RAM tier and a log")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Writes an empty log to a file or block device.
    FormatLog {
        log: PathBuf,
        /// Capacity of the data area; default: the whole device.
        #[arg(long)]
        size: Option<String>,
    },
    /// Replays the log onto the lower filesystem, then mounts PAVO over
    /// MOUNTPOINT and serves it until unmounted.
    Mount {
        #[arg(long)]
        lower: PathBuf,
        #[arg(long, required_unless_present = "no_log")]
        log: Option<PathBuf>,
        /// Keep changes in RAM only; nothing reaches the lower filesystem.
        #[arg(long)]
        no_log: bool,
        /// FUSE workers. More than a few contend on the kernel's request
        /// queue lock: a Linux build took 130 s with 2-4, 149 s with 16.
        #[arg(long, default_value_t = 4)]
        threads: usize,
        /// Mount source shown in /proc/mounts.
        #[arg(long, default_value = "pavo")]
        fsname: String,
        /// Seconds between scrubs of the RAM tier (0: never).
        #[arg(long, default_value_t = 300)]
        scrub_interval: u64,
        /// Scrub rate limit, bytes per second.
        #[arg(long, default_value = "1G")]
        scrub_rate: String,
        /// Accept trusted.pavo.debug.* xattrs (bit flips etc.); tests only.
        #[arg(long)]
        debug_hooks: bool,
        /// Mount options: dev, nodev, suid, nosuid (default nodev,nosuid);
        /// integrity=persist|serve|full (default: serve with ECC, else full);
        /// ram=SIZE, the RAM tier's budget (default: half the memory);
        /// evict_idle=SECONDS, how long a file must be unused before it is
        /// evicted for the budget (default 2; 0 with ram=1 tests eviction);
        /// passthrough=on|off, for ignored files (default on; never at full);
        /// test_ignore_all, tests only: every file counts as ignored;
        /// uring=on|off, FUSE over io_uring where the kernel offers it
        /// (fuse.enable_uring; default on);
        /// fsmonitor=on|off, answer git's fsmonitor queries (default on in a
        /// git work tree); fsmonitor_dir=DIR, where the socket goes (default
        /// /run/pavo; git's fsmonitor.socketDir must name the same).
        /// Others are ignored, so fstab-style lists pass through.
        #[arg(short = 'o', long = "options", default_value = "")]
        options: String,
        mountpoint: PathBuf,
    },
    /// Replays the log onto the lower filesystem without mounting.
    Recover {
        #[arg(long)]
        lower: PathBuf,
        #[arg(long)]
        log: PathBuf,
    },
    /// Prints the superblock and the records after the checkpoint.
    DumpLog {
        log: PathBuf,
        /// Every record from LSN 0 that still chains, older epochs too,
        /// with its epoch: what a crash test's log held before recovery.
        #[arg(long)]
        all: bool,
    },
}

fn parse_size(s: &str) -> Result<u64, String> {
    let (num, mult) = match s.chars().last() {
        Some('K' | 'k') => (&s[..s.len() - 1], 1u64 << 10),
        Some('M' | 'm') => (&s[..s.len() - 1], 1 << 20),
        Some('G' | 'g') => (&s[..s.len() - 1], 1 << 30),
        _ => (s, 1),
    };
    num.parse::<u64>().map(|n| n * mult).map_err(|e| format!("bad size {s}: {e}"))
}

/// Blocks SIGINT/SIGTERM in every thread and unmounts on the first one.
fn unmount_on_signal(mountpoint: PathBuf) {
    // SAFETY: plain signal-mask manipulation before any thread starts.
    let set = unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGINT);
        libc::sigaddset(&mut set, libc::SIGTERM);
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        set
    };
    std::thread::spawn(move || {
        let mut sig = 0;
        // SAFETY: valid pointers.
        unsafe { libc::sigwait(&set, &mut sig) };
        log::warn!("pid {}: signal {sig}: unmounting {}", std::process::id(), mountpoint.display());
        if let Err(e) = pavo_fuse::unmount(&mountpoint) {
            log::error!("unmount: {e}");
        }
    });
}

fn run(cli: Cli) -> Result<(), String> {
    match cli.cmd {
        Cmd::FormatLog { log, size } => {
            let size = size.map(|s| parse_size(&s)).transpose()?;
            let sb = plog::format(&log, size).map_err(|e| format!("format {}: {e}", log.display()))?;
            println!("formatted {}: capacity {} bytes", log.display(), sb.capacity);
            Ok(())
        }
        Cmd::Recover { lower, log } => {
            let l = Lower::open(&lower).map_err(|e| format!("open {}: {e}", lower.display()))?;
            let r = recovery::recover(&l, &log).map_err(|e| format!("recover: {e}"))?;
            // Start (and immediately close) a new epoch, so the replayed records
            // are checkpointed away.
            let lg = Log::start(&log, &r.sb, r.end).map_err(|e| format!("log: {e}"))?;
            lg.checkpoint(r.end.next_multiple_of(plog::BLOCK), true).map_err(|e| format!("checkpoint: {e}"))?;
            lg.shutdown();
            println!("recovered: {} records applied, {} skipped", r.applied, r.skipped);
            Ok(())
        }
        Cmd::DumpLog { log, all } => {
            let show = |rec: &Record| rec.summary();
            if all {
                let (sb, recs) = plog::scan_all(&log, 0).map_err(|e| format!("{}: {e}", log.display()))?;
                println!("{sb:?}");
                for (lsn, epoch, rec) in &recs {
                    println!("{lsn:>12} e{epoch} {}", show(rec));
                }
                return Ok(());
            }
            let r = plog::recover(&log).map_err(|e| format!("{}: {e}", log.display()))?;
            println!("{:?}", r.sb);
            for (lsn, rec) in &r.records {
                println!("{lsn:>12} {}", show(rec));
            }
            println!("end {}", r.end);
            Ok(())
        }
        Cmd::Mount { lower, log, no_log, threads, fsname, scrub_interval, scrub_rate, debug_hooks, options, mountpoint } => {
            let scrub_rate = parse_size(&scrub_rate)?;
            let l = Arc::new(Lower::open(&lower).map_err(|e| format!("open {}: {e}", lower.display()))?);
            l.ensure_meta().map_err(|e| format!("{}: {e}", lower.display()))?;
            let lock = l
                .open_path(b".pavo/lock", libc::O_RDWR | libc::O_CREAT)
                .map_err(|e| format!("lock file: {e}"))?;
            // A previous daemon may still be finishing writeback after its
            // unmount; give it a while.
            let mut tries = 0;
            // SAFETY: plain syscall on our descriptor.
            while unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&lock), libc::LOCK_EX | libc::LOCK_NB) } < 0 {
                tries += 1;
                if tries > 600 {
                    return Err(format!("{} is already mounted by another pavo", lower.display()));
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            let (plog_, wb) = match (&log, no_log) {
                (Some(path), false) => {
                    let r = recovery::recover(&l, path).map_err(|e| format!("recover: {e}"))?;
                    if r.applied + r.skipped > 0 {
                        log::info!("recovery: {} records applied, {} skipped", r.applied, r.skipped);
                    }
                    let lg = Log::start(path, &r.sb, r.end).map_err(|e| format!("log: {e}"))?;
                    let wb = Writeback::start(l.clone(), lg.clone());
                    (Some(lg), Some(wb))
                }
                _ => (None, None),
            };
            let limits = pavo_core::limits::Limits::probe(&l).map_err(|e| format!("probing {}: {e}", lower.display()))?;
            log::info!("lower limits: {limits:?}");
            let fs = Arc::new(Pavo::new(l.clone(), plog_.clone(), limits).map_err(|e| format!("init: {e}"))?);
            if debug_hooks {
                log::warn!("debug hooks are on: trusted.pavo.debug.* can corrupt data");
                fs.enable_debug_hooks();
            }
            if scrub_interval > 0 {
                let f = fs.clone();
                std::thread::Builder::new()
                    .name("scrub".into())
                    .spawn(move || {
                        loop {
                            std::thread::sleep(std::time::Duration::from_secs(scrub_interval));
                            f.scrub(scrub_rate);
                        }
                    })
                    .map_err(|e| format!("scrub thread: {e}"))?;
            }
            unmount_on_signal(mountpoint.clone());
            let mut opts = MountOptions { fsname, ..MountOptions::default() };
            let mut integrity = None;
            let mut ram = None;
            let mut evict_idle = None;
            let mut fsmonitor = None;
            let mut fsmonitor_dir = PathBuf::from(pavo_core::fsmonitor::DEFAULT_DIR);
            for o in options.split(',') {
                match o {
                    "dev" => opts.dev = true,
                    "nodev" => opts.dev = false,
                    "suid" => opts.suid = true,
                    "nosuid" => opts.suid = false,
                    "passthrough=on" => fs.set_passthrough(true),
                    "passthrough=off" => fs.set_passthrough(false),
                    "uring=on" => fs.set_uring(true),
                    "uring=off" => fs.set_uring(false),
                    "fsmonitor=on" => fsmonitor = Some(true),
                    "fsmonitor=off" => fsmonitor = Some(false),
                    "test_ignore_all" => {
                        log::warn!("test_ignore_all: every file is taken for ignored; a crash loses them all");
                        fs.set_test_ignore_all();
                    }
                    _ => {
                        if let Some(v) = o.strip_prefix("integrity=") {
                            integrity = Some(v.parse::<Integrity>()?);
                        } else if let Some(v) = o.strip_prefix("ram=") {
                            ram = Some(parse_size(v)?);
                        } else if let Some(v) = o.strip_prefix("fsmonitor_dir=") {
                            fsmonitor_dir = PathBuf::from(v);
                        } else if let Some(v) = o.strip_prefix("evict_idle=") {
                            evict_idle = Some(v.parse::<u32>().map_err(|e| format!("evict_idle={v}: {e}"))?);
                        }
                    }
                }
            }
            let ecc = pavo_core::integrity::host_has_ecc();
            if !ecc {
                log::warn!(
                    "this machine has no ECC memory (no EDAC memory controller): a flipped bit in RAM goes \
                     unnoticed everywhere except in PAVO's checksummed data"
                );
            }
            let integrity = integrity.unwrap_or(pavo_core::integrity::default_level(ecc));
            log::info!("integrity level {integrity} (ECC {})", if ecc { "present" } else { "absent" });
            fs.set_integrity(integrity);
            let budget = ram.unwrap_or_else(|| pressure::default_budget(pressure::MemInfo::read()));
            log::info!("RAM tier budget {} MiB", budget >> 20);
            let stop_evict = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let evictor = {
                let f = fs.clone();
                let stop = stop_evict.clone();
                std::thread::Builder::new()
                    .name("evict".into())
                    .spawn(move || {
                        while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                            std::thread::sleep(std::time::Duration::from_secs(1));
                            f.tick();
                            let resident = pavo_core::memfile::resident_bytes();
                            let (want, idle) = pressure::target(resident, budget, pressure::MemInfo::read());
                            let idle = evict_idle.map_or(idle, |i: u32| i.min(idle));
                            if want > 0 {
                                let freed = f.evict(want, idle, std::time::Duration::from_secs(10));
                                log::debug!("evict: {resident} resident, wanted {want}, freed {freed}");
                            }
                        }
                    })
                    .map_err(|e| format!("evict thread: {e}"))?
            };
            // Listening before the mount appears: a git command that finds no
            // daemon starts its own (DESIGN.md §11).
            let _fsmonitor = match fsmonitor.unwrap_or_else(|| lower.join(".git").exists()) {
                true => Some(start_fsmonitor(&fs, &lower, &mountpoint, &fsmonitor_dir)?),
                false => None,
            };
            let session = Session::mount(&mountpoint, &opts)
                .map_err(|e| format!("mount {}: {e}", mountpoint.display()))?;
            fs.set_channel(session.channel());
            let ppid = unsafe { libc::getppid() };
            let parent = std::fs::read(format!("/proc/{ppid}/cmdline"))
                .map(|b| String::from_utf8_lossy(&b).replace('\0', " "))
                .unwrap_or_default();
            log::info!(
                "pid {}: mounted {} over {} (parent {ppid}: {})",
                std::process::id(),
                mountpoint.display(),
                lower.display(),
                parent.trim()
            );
            let served = session.run(fs.clone(), threads);
            // Nothing is evicted while writeback drains and the spill runs.
            stop_evict.store(true, std::sync::atomic::Ordering::Relaxed);
            let _ = evictor.join();
            if let Some(wb) = wb {
                wb.finish();
                // Writeback has drained; now the ignored files go down too.
                if let Err(e) = fs.spill() {
                    log::error!("spilling ignored files to {}: {e}", lower.display());
                }
            }
            if let Some(lg) = plog_ {
                lg.shutdown();
            }
            served.map_err(|e| format!("serving: {e}"))?;
            log::info!("pid {}: unmounted cleanly", std::process::id());
            Ok(())
        }
    }
}

/// Serves git's fsmonitor queries for the work tree at `mountpoint`, on the
/// socket git looks for, owned by the clone's owner.
fn start_fsmonitor(fs: &Arc<Pavo>, lower: &std::path::Path, mountpoint: &std::path::Path, dir: &std::path::Path) -> Result<pavo_core::fsmonitor::Server, String> {
    use std::os::unix::fs::MetadataExt;
    let worktree = std::fs::canonicalize(mountpoint).map_err(|e| format!("{}: {e}", mountpoint.display()))?;
    let md = std::fs::metadata(lower).map_err(|e| format!("{}: {e}", lower.display()))?;
    let path = pavo_core::fsmonitor::socket_path(dir, &worktree);
    let server = pavo_core::fsmonitor::serve(fs.clone(), path.clone(), (md.uid(), md.gid()))
        .map_err(|e| format!("fsmonitor socket {}: {e}", path.display()))?;
    log::info!(
        "fsmonitor: serving {}; git 2.55+ uses it with core.fsmonitor=true, fsmonitor.allowRemote=true, \
         fsmonitor.socketDir={}",
        path.display(),
        dir.display()
    );
    Ok(server)
}

/// Every RAM-tier file with data holds a memfd, so allow as many open files
/// as the system does.
fn raise_nofile() {
    let max = std::fs::read_to_string("/proc/sys/fs/nr_open")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(1 << 20);
    let lim = libc::rlimit { rlim_cur: max, rlim_max: max };
    // SAFETY: valid pointer.
    if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &lim) } < 0 {
        let mut cur = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        // SAFETY: valid pointers.
        unsafe {
            libc::getrlimit(libc::RLIMIT_NOFILE, &mut cur);
            cur.rlim_cur = cur.rlim_max;
            libc::setrlimit(libc::RLIMIT_NOFILE, &cur);
        }
    }
}

fn main() -> ExitCode {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        log::error!("pid {}: panic: {info}", std::process::id());
        default_hook(info);
    }));
    raise_nofile();
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("pavo: {e}");
            ExitCode::FAILURE
        }
    }
}
