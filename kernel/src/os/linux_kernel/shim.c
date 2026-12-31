// SPDX-License-Identifier: GPL-2.0

/*
 * The C that the kernel port's Rust calls: what C has as a macro - lockdep's
 * classes and asserts, spin_lock_irqsave() - or as a static inline.
 *
 * A lock initialized from Rust has a lockdep class per call site, as C's
 * init macros give theirs: Rust passes its own, @key.
 */

#include <linux/blkdev.h>
#include <linux/gfp.h>
#include <linux/hash.h>
#include <linux/irqflags.h>
#include <linux/jump_label.h>
#include <linux/local_lock.h>
#include <linux/mutex.h>
#include <linux/delay.h>
#include <linux/fs_context.h>
#include <linux/ktime.h>
#include <linux/pagemap.h>
#include <linux/percpu.h>
#include <linux/percpu-rwsem.h>
#include <linux/preempt.h>
#include <linux/rcupdate.h>
#include <linux/rwsem.h>
#include <linux/sched/mm.h>
#include <linux/sched/signal.h>
#include <linux/slab.h>
#include <linux/spinlock.h>
#include <linux/srcu.h>
#include <linux/swap.h>
#include <linux/uio.h>
#include <linux/splice.h>
#include <linux/statfs.h>
#include <linux/version.h>
#include <crypto/sha2.h>
#include <linux/bvec.h>
#include <linux/crc32c.h>
#include <linux/vmalloc.h>
#include <linux/magic.h>
#include <linux/oom.h>
#include <linux/kobject.h>
#include <linux/sysfs.h>
#include <linux/shmem_fs.h>
#include <linux/shrinker.h>
#include <linux/swap.h>
#include <linux/wait.h>
#include <linux/workqueue.h>
#include <trace/events/lock.h>

#include "shim.h"

/*
 * What older kernels have by another name or not at all. By what's there where
 * that can be told, not by version: distributions take newer kernels' parts.
 */
#ifndef kthread_run_worker
#define kthread_run_worker kthread_create_worker
#endif
#ifndef kmalloc_obj
#define kmalloc_obj(what) kmalloc(sizeof(what), GFP_KERNEL)
#endif
#ifndef IOCB_DONTCACHE
#define IOCB_DONTCACHE 0
#define folio_test_dropbehind(folio) false
#endif
#if LINUX_VERSION_CODE < KERNEL_VERSION(6,19,0)
#define inode_state_set(inode, flags) ((inode)->i_state |= (flags))
#endif
/* whichever of the two sha256_init() takes */
struct sha256_ctx;
struct sha256_state;
#define PAVO_SHA256 typeof(*_Generic(&sha256_init,			\
	void (*)(struct sha256_ctx *): (struct sha256_ctx *)NULL,	\
	void (*)(struct sha256_state *): (struct sha256_state *)NULL))

/* os/linux_kernel/lockdep.rs: the C locks' asserts */

void rust_mutex_assert_held(struct mutex *lock)
{
	lockdep_assert_held(lock);
}

void rust_spin_lock_assert_held(spinlock_t *lock)
{
	lockdep_assert_held(lock);
}

void rust_raw_spin_lock_assert_held(raw_spinlock_t *lock)
{
	lockdep_assert_held(lock);
}

void rust_rwsem_assert_held(struct rw_semaphore *sem)
{
	lockdep_assert_held(sem);
}

void rust_rwsem_assert_held_write(struct rw_semaphore *sem)
{
	lockdep_assert_held_write(sem);
}

void rust_percpu_rwsem_assert_held(struct percpu_rw_semaphore *sem)
{
	percpu_rwsem_assert_held(sem);
}

void rust_percpu_rwsem_assert_held_write(struct percpu_rw_semaphore *sem)
{
	lockdep_assert_held_write(sem);
}

/* a lock whose state is Rust's - six - by its map: the macro wants the lock */
void rust_lockdep_set_notrack_class(struct lockdep_map *map)
{
	lockdep_set_notrack_class((struct { struct lockdep_map dep_map; } *) map);
}

/* os/linux_kernel/lockdep.rs: lockdep's hooks, for a lock whose state is ours */

#ifdef CONFIG_DEBUG_LOCK_ALLOC
void rust_lockdep_init_map(void *map, const char *name, void *key)
{
	lockdep_init_map(map, name, key, 0);
}

void rust_lock_acquire(void *map, int trylock, int read, unsigned long ip)
{
	lock_acquire(map, 0, trylock, read, 1, NULL, ip);
}

void rust_lock_release(void *map, unsigned long ip)
{
	lock_release(map, ip);
}

void rust_lock_contended(void *map, unsigned long ip)
{
	lock_contended(map, ip);
}

void rust_lock_acquired(void *map, unsigned long ip)
{
	lock_acquired(map, ip);
}

void rust_debug_check_no_locks_freed(const void *p, unsigned long len)
{
	debug_check_no_locks_freed(p, len);
}
#endif

/* os/linux_kernel/spinlock.rs: spinlock_t, as the kernel's Rust helper initializes it */

void rust_spin_lock_init(spinlock_t *lock, const char *name, void *key)
{
#ifdef CONFIG_DEBUG_SPINLOCK
# ifdef CONFIG_PREEMPT_RT
	__spin_lock_init(lock, name, key, false);
# else
	__raw_spin_lock_init(spinlock_check(lock), name, key, LD_WAIT_CONFIG);
# endif
#else
	spin_lock_init(lock);
#endif
}

unsigned long rust_spin_lock_irqsave(spinlock_t *lock)
{
	unsigned long flags;

	spin_lock_irqsave(lock, flags);
	return flags;
}

unsigned long rust_spin_lock_irqsave_nested(spinlock_t *lock, unsigned subclass)
{
	unsigned long flags;

	spin_lock_irqsave_nested(lock, flags, subclass);
	return flags;
}

void rust_spin_unlock_irqrestore(spinlock_t *lock, unsigned long flags)
{
	spin_unlock_irqrestore(lock, flags);
}

/* os/linux_kernel/spinlock.rs: raw_spinlock_t */

void rust_raw_spin_lock_init(raw_spinlock_t *lock, const char *name, void *key)
{
#ifdef CONFIG_DEBUG_SPINLOCK
	__raw_spin_lock_init(lock, name, key, LD_WAIT_SPIN);
#else
	raw_spin_lock_init(lock);
#endif
}

void rust_raw_spin_lock(raw_spinlock_t *lock)
{
	raw_spin_lock(lock);
}

void rust_raw_spin_unlock(raw_spinlock_t *lock)
{
	raw_spin_unlock(lock);
}

/* os/linux_kernel/rwsem.rs: rw_semaphore */

void rust_init_rwsem(struct rw_semaphore *sem, const char *name, void *key)
{
	__init_rwsem(sem, name, key);
}

/* os/linux_kernel/mutex.rs: struct mutex */

void rust_mutex_init(struct mutex *lock, const char *name, void *key)
{
	__mutex_init(lock, name, key);
}

/* os/linux_kernel/lockdep.rs: the contention tracepoints, for a lock whose state is ours */

void rust_trace_contention_begin(const void *lock, unsigned int flags)
{
	trace_contention_begin((void *) lock, flags);
}

void rust_trace_contention_end(const void *lock, int ret)
{
	trace_contention_end((void *) lock, ret);
}

/*
 * os/linux_kernel/percpu.rs: local_lock_t - one cpu's copy initialized, and
 * this cpu's taken irqsave, by its percpu pointer, as the percpu helpers
 * below take theirs
 */

void rust_local_lock_init(local_lock_t *lock)
{
	local_lock_init(lock);
}

unsigned long rust_local_lock_irqsave(local_lock_t *pcp)
{
	unsigned long flags;

	local_lock_irqsave((local_lock_t __percpu *) (unsigned long) pcp, flags);
	return flags;
}

void rust_local_unlock_irqrestore(local_lock_t *pcp, unsigned long flags)
{
	local_unlock_irqrestore((local_lock_t __percpu *) (unsigned long) pcp, flags);
}

/* os/linux_kernel/percpu.rs: IrqGuard - this cpu's interrupts off, for what they change too */

unsigned long rust_local_irq_save(void)
{
	unsigned long flags;

	local_irq_save(flags);
	return flags;
}

void rust_local_irq_restore(unsigned long flags)
{
	local_irq_restore(flags);
}

/*
 * 7.1 introduced bdev_rot() and removed bdev_nonrot(). Shim bdev_rot for
 * older kernels so call sites can always use bdev_rot.
 */
#if LINUX_VERSION_CODE < KERNEL_VERSION(7,0,0)
static inline bool bdev_rot(struct block_device *bdev)
{
	return !bdev_nonrot(bdev);
}
#endif

/*
 * this_cpu_add() and _cmpxchg(), for Rust where it has no asm of its own
 * (util/percpu.rs). @pcp is a _t __percpu *: the prototype Rust generates
 * can't say so, and on x86 __percpu can be an address space of its own.
 */
#define BCH2_THIS_CPU_OPS(_t)							\
void bch2_this_cpu_add_##_t(_t *pcp, _t val)					\
{										\
	this_cpu_add(*(_t __percpu *) (unsigned long) pcp, val);		\
}										\
										\
_t bch2_this_cpu_cmpxchg_##_t(_t *pcp, _t old, _t new)				\
{										\
	return this_cpu_cmpxchg(*(_t __percpu *) (unsigned long) pcp, old, new);\
}

BCH2_THIS_CPU_OPS(u32)
BCH2_THIS_CPU_OPS(u64)
#undef BCH2_THIS_CPU_OPS

/*
 * this_cpu_cmpxchg128() of the two words at @pcp, @lo's first: 1 if it
 * exchanged, 0 if not, -1 where there's none. Not x86's: that's Rust's own,
 * as C's calls an emulation modules can't.
 */
int bch2_this_cpu_cmpxchg_double(u64 *pcp, u64 old_lo, u64 old_hi, u64 new_lo, u64 new_hi)
{
#if defined(system_has_cmpxchg128) && !defined(CONFIG_X86)
	if (system_has_cmpxchg128()) {
#ifdef __BIG_ENDIAN
		u128 old = (u128) old_lo << 64 | old_hi, new = (u128) new_lo << 64 | new_hi;
#else
		u128 old = (u128) old_hi << 64 | old_lo, new = (u128) new_hi << 64 | new_lo;
#endif
		return this_cpu_cmpxchg128(*(u128 __percpu *) (unsigned long) pcp, old, new) == old;
	}
#endif
	return -1;
}

/* ...per_cpu_ptr() */
void *bch2_per_cpu_ptr(void *pcp, unsigned cpu)
{
	return per_cpu_ptr((void __percpu *) (unsigned long) pcp, cpu);
}

/* ...this CPU's copy */
void *bch2_this_cpu_ptr(void *pcp)
{
	return this_cpu_ptr((void __percpu *) (unsigned long) pcp);
}

/* ...this CPU's: preemption and migration, and its id */
void bch2_preempt_disable(void)
{
	preempt_disable();
}

void bch2_preempt_enable(void)
{
	preempt_enable();
}

/* preempt_enable()'s reschedule, for Rust's inline preempt count */
void bch2_preempt_schedule(void)
{
#ifdef CONFIG_PREEMPTION
	__preempt_schedule();
#endif
}

unsigned bch2_raw_smp_processor_id(void)
{
	return raw_smp_processor_id();
}

void bch2_migrate_disable(void)
{
	migrate_disable();
}

void bch2_migrate_enable(void)
{
	migrate_enable();
}

/* ...and a task's: its pid, and the CPU it's to be woken on */
int bch2_task_pid(struct task_struct *task)
{
	return task->pid;
}

/*
 * Compiled out under CONFIG_SCHED_ALT (BMQ/PDS): those schedulers don't have
 * select_task_rq_fair() and drop task_struct.wake_cpu.
 */
void bch2_set_current_wake_cpu(int cpu)
{
#ifndef CONFIG_SCHED_ALT
	WRITE_ONCE(current->wake_cpu, cpu);
#endif
}

bool bch2_fatal_signal_pending(void)
{
	return fatal_signal_pending(current);
}

unsigned bch2_num_online_cpus(void)
{
	return num_online_cpus();
}

/* bdev_rot() is the shim's above, before 7.0 */
bool bch2_bdev_rot(struct block_device *bdev)
{
	return bdev_rot(bdev);
}

/* For os/linux_kernel/workqueue.rs: alloc_workqueue() is a macro, its name a format */
struct workqueue_struct *bch2_alloc_workqueue(const char *name, unsigned flags, int max_active)
{
	return alloc_workqueue("%s", flags, max_active, name);
}

#include <linux/kthread.h>

/* For os/linux_kernel/kthread.rs: kthread_create() is a macro */
struct task_struct *bch2_kthread_create(int (*fn)(void *), void *data, const char *name)
{
	return kthread_create(fn, data, "%s", name);
}

/*
 * os/linux_kernel/sched.rs: current and signal_pending_state() are macros, or
 * inlines over current
 */
struct task_struct *bch2_current(void)
{
	return current;
}

bool bch2_signal_pending_state(unsigned int state)
{
	return signal_pending_state(state, current);
}

#ifdef CONFIG_SMP
#include <linux/sched/rt.h>

/*
 * For locking/six.rs's optimistic spin: inlines over current and its owner -
 * sched.h's, which codegen can't unblocklist: its structs don't bind
 */
bool bch2_owner_on_cpu(struct task_struct *owner)
{
	return owner_on_cpu(owner);
}

bool bch2_rt_or_dl_task_current(void)
{
	return rt_or_dl_task(current);
}
#endif

/* For os/linux_kernel/workqueue.rs: set_worker_desc() takes a format */
void bch2_set_worker_desc(const char *desc)
{
	set_worker_desc("%s", desc);
}

#include <linux/cpumask.h>

/*
 * For os/linux_kernel/printk.rs's warn_at(), warn_on!()'s: the kernel's own
 * warn_on!() pulls the arch's WARN asm from a file generated in the kernel's
 * build tree (rust/kernel/generated_arch_warn_asm.rs), which distro headers
 * packages don't ship, so a DKMS build against them fails:
 */
void bch2_rust_warn(const char *file, unsigned line)
{
	WARN(1, "WARNING at %s:%u\n", file, line);
}

/* os/linux_kernel/kernel.rs: cond_resched() is a macro, or an inline over current */
void bch2_cond_resched(void)
{
	cond_resched();
}

/* ...and capable(), a function: whether the current task has @cap */
bool bch2_capable(int cap)
{
	return capable(cap);
}

/*
 * static_branch_unlikely(), for Rust where it has no asm of its own
 * (jump_label.rs): out of line, @key isn't a constant the asm can name -
 * the key's count, as static_branch_unlikely() reads it without
 * CONFIG_JUMP_LABEL.
 */
bool bch2_static_branch_unlikely(struct static_key_false *key)
{
	return static_key_enabled(&key->key);
}

/* os/linux_kernel/sched.rs: set_current_state() is a macro */
void bch2_set_current_state(unsigned int state)
{
	set_current_state(state);
}

void bch2_set_current_state_running(void)
{
	__set_current_state(TASK_RUNNING);
}

/* os/linux_kernel/percpu_rwsem.rs: percpu_rw_semaphore */

int rust_percpu_init_rwsem(struct percpu_rw_semaphore *sem, const char *name, void *key)
{
	return __percpu_init_rwsem(sem, name, key);
}

void rust_percpu_free_rwsem(struct percpu_rw_semaphore *sem)
{
	percpu_free_rwsem(sem);
}

void rust_percpu_down_read(struct percpu_rw_semaphore *sem)
{
	percpu_down_read(sem);
}

void rust_percpu_up_read(struct percpu_rw_semaphore *sem)
{
	percpu_up_read(sem);
}

void rust_percpu_down_write(struct percpu_rw_semaphore *sem)
{
	percpu_down_write(sem);
}

void rust_percpu_up_write(struct percpu_rw_semaphore *sem)
{
	percpu_up_write(sem);
}

/*
 * kvfree_rcu(p, field), for a head the macro can't name: anywhere in @p. As a
 * void *, as the macro casts it: newer kernels take a struct kvfree_rcu_head,
 * no bigger than an rcu_head.
 */
void rust_kvfree_rcu(void *p, struct rcu_head *head)
{
	kvfree_call_rcu((void *) head, p);
}

void rust_kfree_rcu_mightsleep(void *p)
{
	kfree_rcu_mightsleep(p);
}

/* ...and __get_free_pages() is a macro: page aligned, as we don't know the device's dma alignment */
void *rust_bio_pages_alloc(size_t size, gfp_t gfp)
{
	return (void *) __get_free_pages(gfp, get_order(size));
}

void rust_bio_pages_free(void *p, size_t size)
{
	free_pages((unsigned long) p, get_order(size));
}

/* lower.rs's on_worker() */
struct rust_call {
	struct work_struct	work;
	void			(*fn)(void *);
	void			*arg;
};

static void rust_call_work(struct work_struct *work)
{
	struct rust_call *call = container_of(work, struct rust_call, work);

	call->fn(call->arg);
}

void rust_call_on_worker(void (*fn)(void *), void *arg)
{
	struct rust_call call = { .fn = fn, .arg = arg };

	INIT_WORK_ONSTACK(&call.work, rust_call_work);
	queue_work(system_dfl_wq, &call.work);
	flush_work(&call.work);
	destroy_work_on_stack(&call.work);
}

/* pavo/content.rs's: readers of a file whose contents may be moved */
DEFINE_STATIC_SRCU(pavo_reading);

int rust_pavo_read_lock(void)
{
	return srcu_read_lock(&pavo_reading);
}

void rust_pavo_read_unlock(int idx)
{
	srcu_read_unlock(&pavo_reading, idx);
}

void rust_pavo_synchronize(void)
{
	rust_pavo_waits(true);
	synchronize_srcu_expedited(&pavo_reading);
	rust_pavo_waits(false);
}

/* For the worker, which waits for no reader: those there are now, */
unsigned long rust_pavo_readers_now(void)
{
	return start_poll_synchronize_srcu(&pavo_reading);
}

/* and whether they are through */
bool rust_pavo_readers_gone(unsigned long now)
{
	return poll_state_synchronize_srcu(&pavo_reading, now);
}

/*
 * pavo/share.rs's: the worker's lock, and that of the table of contents, in
 * which nothing may be evicted
 */
static DEFINE_MUTEX(pavo_sharing);
/* who has it: the worker waits for them, so they aren't to wait for the worker */
static struct task_struct *pavo_holder;
/* since when, in jiffies */
static unsigned long pavo_held;
static DEFINE_MUTEX(pavo_objects);
static void (*pavo_share_fn)(void);

static void pavo_share_work(struct kthread_work *work)
{
	pavo_share_fn();
}
static DEFINE_KTHREAD_DELAYED_WORK(pavo_share, pavo_share_work);
/*
 * A thread of its own: one of a workqueue's may not be there when there's no memory
 * left, and one that's promised for then may not wait for others, as ext4 does.
 */
static struct kthread_worker *pavo_worker;
/* What it reads files to */
#define PAVO_BUF	(128 << 10)
static void *pavo_buf;

void rust_pavo_sharing_lock(void)
{
	mutex_lock(&pavo_sharing);
	WRITE_ONCE(pavo_held, jiffies);
	WRITE_ONCE(pavo_holder, current);
}

void rust_pavo_sharing_unlock(void)
{
	WRITE_ONCE(pavo_holder, NULL);
	mutex_unlock(&pavo_sharing);
}

unsigned int rust_pavo_objects_lock(void)
{
	mutex_lock(&pavo_objects);
	return memalloc_nofs_save();
}

void rust_pavo_objects_unlock(unsigned int flags)
{
	memalloc_nofs_restore(flags);
	mutex_unlock(&pavo_objects);
}

void rust_pavo_share_later(void (*fn)(void), unsigned int ms)
{
	WRITE_ONCE(pavo_share_fn, fn);
	kthread_queue_delayed_work(pavo_worker, &pavo_share, msecs_to_jiffies(ms));
}

void rust_pavo_share_now(void (*fn)(void))
{
	WRITE_ONCE(pavo_share_fn, fn);
	kthread_mod_delayed_work(pavo_worker, &pavo_share, 0);
}

/*
 * Memory is short, and the worker makes room: which takes some memory, for the
 * filesystem below to write with. So programs that want some wait for a while,
 * in pavo_shrink_scan(), or they'd take each page as it gets free. And the
 * kernel doesn't kill anybody meanwhile, in pavo_oom().
 */
static DECLARE_WAIT_QUEUE_HEAD(pavo_room);
static atomic_t pavo_rooms;
/* there was none to be made, when it last looked, from pavo_looked on, in jiffies */
static bool pavo_no_room;
static unsigned long pavo_looked;
/* there are files in RAM, or can be */
static bool pavo_mounted;
/* mounts that are being unmounted, and when the last one was, in jiffies */
static atomic_t pavo_leaving;
static unsigned long pavo_left;
/* when the kernel last had no memory for somebody, in jiffies */
static unsigned long pavo_asked;
/* jiffies, when it last got on */
static unsigned long pavo_got_on;
/* the worker waits for others: for them not to wait for it */
static bool pavo_waits;
static struct shrinker *pavo_shrinker;
/*
 * One in so many pages, kept from when there's enough, for when the worker is stuck:
 * whoever writes for it, as a loop device's threads do, may wait for memory, which
 * there'd be when the worker got on. They ask again each tick, and programs that wait
 * for the worker don't.
 */
#define PAVO_SPARE	128
/* and no more than this, in pages: what's written at once doesn't grow with memory */
#define PAVO_SPARE_MAX	(SZ_256M >> PAGE_SHIFT)
static LIST_HEAD(pavo_spares);
static unsigned long pavo_spare;
module_param(pavo_spare, ulong, 0444);
MODULE_PARM_DESC(pavo_spare, "Pages kept for when there are none, now");
static DEFINE_SPINLOCK(pavo_spare_lock);
/* since when the worker makes room for want of memory, in jiffies, if it does */
static unsigned long pavo_began;
static bool pavo_busy;

static bool pavo_is_worker(void)
{
	return pavo_worker && current == pavo_worker->task;
}

/* pavo/spill.rs's: several threads at what one waits for */
struct pavo_hand {
	struct work_struct	work;
	void			(*fn)(void *);
	void			*arg;
	struct task_struct	*whose;
};

static void pavo_hand_work(struct work_struct *work)
{
	struct pavo_hand *h = container_of(work, struct pavo_hand, work);

	h->fn(h->arg);
}

/* Who the current task works for: itself, or who waits for it */
static struct task_struct *pavo_whose(void)
{
	struct work_struct *work = current_work();

	return work && work->func == pavo_hand_work ? container_of(work, struct pavo_hand, work)->whose : current;
}

/*
 * @fn called by the current task, and by up to @most others meanwhile: it returns
 * when there's nothing left to be done. One that hasn't begun by then never does,
 * so it isn't waited for: without memory there may be no thread for it.
 */
void rust_pavo_hands(void (*fn)(void *), void *arg, unsigned int most)
{
	unsigned int n = min(most, num_online_cpus()), i;
	struct pavo_hand *hands = NULL;

	n = n ? n - 1 : 0;
	if (n)
		hands = kcalloc(n, sizeof(*hands), GFP_KERNEL | __GFP_NORETRY | __GFP_NOWARN);
	for (i = 0; hands && i < n; i++) {
		hands[i].fn = fn;
		hands[i].arg = arg;
		hands[i].whose = current;
		INIT_WORK(&hands[i].work, pavo_hand_work);
		queue_work(system_dfl_wq, &hands[i].work);
	}
	fn(arg);
	for (i = 0; hands && i < n; i++)
		cancel_work_sync(&hands[i].work);
	kfree(hands);
}

/* What's to be written on @sb given to the disk by another thread, when it's asked to */
struct pavo_writer {
	struct work_struct	work;
	struct super_block	*sb;
};

static void pavo_writer_work(struct work_struct *work)
{
	/* it waits till the disk has been given it */
	try_to_writeback_inodes_sb(container_of(work, struct pavo_writer, work)->sb, WB_REASON_SYNC);
}

/* NULL if there's no memory. @sb stays till it's freed. */
struct pavo_writer *rust_pavo_writer_new(struct super_block *sb)
{
	struct pavo_writer *w = kzalloc(sizeof(*w), GFP_KERNEL | __GFP_NORETRY | __GFP_NOWARN);

	if (w) {
		w->sb = sb;
		INIT_WORK(&w->work, pavo_writer_work);
	}
	return w;
}

void rust_pavo_writer_go(struct pavo_writer *w)
{
	if (w)
		queue_work(system_dfl_wq, &w->work);
}

/* Waits for what it has begun */
void rust_pavo_writer_free(struct pavo_writer *w)
{
	if (!w)
		return;
	cancel_work_sync(&w->work);
	kfree(w);
}

/* Whether who waits for this has been killed */
bool rust_pavo_killed(void)
{
	return fatal_signal_pending(pavo_whose());
}

/* It's the worker, or who keeps it from its work: there's no room till they get on */
static bool pavo_is_first(void)
{
	return pavo_is_worker() || READ_ONCE(pavo_holder) == pavo_whose();
}

/*
 * What the kernel has for itself: what's set aside for contiguous memory is
 * there for programs, and files in RAM, but not for a filesystem to write with.
 */
static long pavo_usable(void)
{
	return si_mem_available() - (long)global_zone_page_state(NR_FREE_CMA_PAGES);
}

/* Next to none: evict.rs's KERNEL */
static bool pavo_short(void)
{
	return pavo_usable() < (long)(totalram_pages() / 64);
}

/*
 * Little enough for contents to go below: evict.rs's MEMORY, or KERNEL. Or the
 * kernel says so: what there is by its count has some that can't be had.
 */
static bool pavo_low(void)
{
	return si_mem_available() < (long)(totalram_pages() / 16) || pavo_short() ||
		time_before(jiffies, READ_ONCE(pavo_asked) + HZ);
}

/*
 * There's no room to be made. That's so for a moment only: files are written in no
 * time, and the worker looks once a second if nobody asks.
 */
static bool pavo_none(void)
{
	/* what an unmounted one has is free only once the unmount has returned */
	if (atomic_read(&pavo_leaving) || time_before(jiffies, READ_ONCE(pavo_left) + 5 * HZ))
		return false;
	return !READ_ONCE(pavo_mounted) ||
		(READ_ONCE(pavo_no_room) && time_before(jiffies, READ_ONCE(pavo_looked) + HZ / 10));
}

/* The pages kept, for whoever wants them. Returns how many. */
static unsigned long pavo_spare_give(void)
{
	LIST_HEAD(pages);
	struct page *page, *next;
	unsigned long n;

	if (!READ_ONCE(pavo_spare))
		return 0;
	spin_lock(&pavo_spare_lock);
	list_splice_init(&pavo_spares, &pages);
	n = pavo_spare;
	WRITE_ONCE(pavo_spare, 0);
	spin_unlock(&pavo_spare_lock);
	list_for_each_entry_safe(page, next, &pages, lru) {
		list_del(&page->lru);
		__free_page(page);
	}
	return n;
}

/*
 * The worker has been at the same thing for long, or who keeps it from its work
 * has, or an unmount: a disk takes far less
 */
static bool pavo_stuck(void)
{
	return (atomic_read(&pavo_leaving) ||
		(READ_ONCE(pavo_busy) && time_after(jiffies, READ_ONCE(pavo_began) + HZ / 2)) ||
		(READ_ONCE(pavo_holder) && time_after(jiffies, READ_ONCE(pavo_held) + HZ / 2))) &&
		time_after(jiffies, READ_ONCE(pavo_got_on) + HZ / 2);
}

/* Pages kept, till that's all of them, or there are no more than @leave */
static void pavo_spare_fill(gfp_t gfp, long leave)
{
	unsigned long most = min(totalram_pages() / PAVO_SPARE, (unsigned long)PAVO_SPARE_MAX);

	while (READ_ONCE(pavo_spare) < most && pavo_usable() > leave) {
		struct page *page = alloc_page(gfp | __GFP_NOWARN);

		if (!page)
			return;
		spin_lock(&pavo_spare_lock);
		list_add(&page->lru, &pavo_spares);
		WRITE_ONCE(pavo_spare, pavo_spare + 1);
		spin_unlock(&pavo_spare_lock);
		cond_resched();
	}
}

/* Pages kept, if there's enough of them */
void rust_pavo_spare(void)
{
	pavo_spare_fill(GFP_KERNEL | __GFP_NORETRY, totalram_pages() / 8);
}

static unsigned long pavo_shrink_count(struct shrinker *s, struct shrink_control *sc)
{
	return pavo_none() || !pavo_short() ? 0 : global_node_page_state(NR_SHMEM);
}

static unsigned long pavo_shrink_scan(struct shrinker *s, struct shrink_control *sc)
{
	unsigned long before = global_node_page_state(NR_SHMEM), after;

	kthread_mod_delayed_work(pavo_worker, &pavo_share, 0);
	/* if it's the worker that wants some, nobody else makes room */
	if (pavo_is_worker() || pavo_stuck())
		pavo_spare_give();
	/* not who may be writing what the worker moves: a filesystem, or the kernel */
	if (!(sc->gfp_mask & __GFP_FS) || (current->flags & PF_KTHREAD) || pavo_is_first())
		return SHRINK_STOP;
	wait_event_killable_timeout(pavo_room, !pavo_short() || pavo_none() || READ_ONCE(pavo_waits), HZ / 10);
	after = global_node_page_state(NR_SHMEM);
	if (after < before)
		mm_account_reclaimed_pages(before - after);
	return SHRINK_STOP;
}

static int pavo_oom(struct notifier_block *nb, unsigned long unused, void *freed)
{
	/* one at a time, by oom_lock */
	static unsigned long first, last;
	int rooms = atomic_read(&pavo_rooms);

	if (pavo_none()) {
		*(unsigned long *)freed += pavo_spare_give();
		return NOTIFY_OK;
	}
	WRITE_ONCE(pavo_asked, jiffies);
	if (!first || time_after(jiffies, last + 5 * HZ))
		first = jiffies;
	kthread_mod_delayed_work(pavo_worker, &pavo_share, 0);
	if (pavo_is_first() || pavo_stuck())
		*(unsigned long *)freed += pavo_spare_give();
	if (pavo_is_first())
		schedule_timeout_uninterruptible(HZ / 50);
	else
		wait_event_timeout(pavo_room, atomic_read(&pavo_rooms) != rooms, HZ / 10);
	last = jiffies;
	/* if it doesn't get on, it's not to be waited for for ever */
	if (time_before(jiffies, first + 10 * HZ) || time_before(jiffies, READ_ONCE(pavo_got_on) + 10 * HZ))
		*(unsigned long *)freed += 1;
	else
		*(unsigned long *)freed += pavo_spare_give();
	return NOTIFY_OK;
}

static struct notifier_block pavo_oom_nb = { .notifier_call = pavo_oom };

/*
 * Whether the caller is the worker, and makes room in memory: then what it moves
 * doesn't go by the page cache. That takes memory, and the kernel's writeback of
 * the start of a file, waiting for some, would have its end wait too.
 */
bool rust_pavo_low(void)
{
	return pavo_is_worker() && pavo_low();
}

/*
 * Whether there'd be next to no memory with @bytes more taken: the worker, which
 * begins at pavo_low(), is behind.
 */
bool rust_pavo_behind(u64 bytes)
{
	return si_mem_available() - (long)(bytes >> PAGE_SHIFT) < (long)(totalram_pages() / 32) || pavo_short();
}

/*
 * What the worker does from here on, till it's no longer @first, frees memory
 * that others wait for: so it goes first, and has some of what the kernel keeps
 * for such, as a realtime thread does. PF_MEMALLOC is for all of it, but not for
 * filesystems, which take some that they can't do without.
 */
void rust_pavo_first(bool first)
{
	if (first)
		WRITE_ONCE(pavo_began, jiffies);
	WRITE_ONCE(pavo_busy, first);
	if (first)
		sched_set_fifo_low(current);
	else
		sched_set_normal(current, 0);
}

/*
 * As much of @len bytes at @pos of @old, a tmpfs's that nobody writes to, as can
 * be, written to @new from where they are: that takes no memory to speak of.
 * Only for the worker. Returns how much, or -EOPNOTSUPP.
 */
ssize_t rust_pavo_copy_direct(struct file *old, struct file *new, loff_t pos, size_t len)
{
	static struct bio_vec vecs[256];
	unsigned int n = 0, i;
	size_t bytes = 0;
	struct iov_iter iter;
	struct kiocb iocb;
	ssize_t ret = -EOPNOTSUPP;

	len = round_down(len, PAGE_SIZE);
	if (!len || !PAGE_ALIGNED(pos) || !(new->f_mode & FMODE_CAN_ODIRECT) || 
	    file_inode(old)->i_sb->s_magic != TMPFS_MAGIC || file_inode(new)->i_sb->s_magic == TMPFS_MAGIC)
		return -EOPNOTSUPP;
	while (bytes < len && n < ARRAY_SIZE(vecs)) {
		struct folio *folio = shmem_read_folio(old->f_mapping, (pos + bytes) >> PAGE_SHIFT);
		size_t at, part;

		if (IS_ERR(folio)) {
			ret = PTR_ERR(folio);
			goto out;
		}
		at = offset_in_folio(folio, pos + bytes);
		part = min(folio_size(folio) - at, len - bytes);
		bvec_set_folio(&vecs[n++], folio, part, at);
		bytes += part;
	}
	init_sync_kiocb(&iocb, new);
	iocb.ki_pos = pos;
	iocb.ki_flags |= IOCB_DIRECT;
	iov_iter_bvec(&iter, ITER_SOURCE, vecs, n, bytes);
	ret = vfs_iocb_iter_write(new, &iocb, &iter);
	/* a disk with larger blocks, say */
	if (ret == -EINVAL || ret == 0)
		ret = -EOPNOTSUPP;
out:
	for (i = 0; i < n; i++)
		folio_put(page_folio(vecs[i].bv_page));
	return ret;
}

/* What was written to @file there is on disk, and its memory free */
int rust_pavo_flush(struct file *file, loff_t pos, size_t len)
{
	struct address_space *mapping = file->f_mapping;
	int ret = filemap_write_and_wait_range(mapping, pos, pos + len - 1);

	invalidate_mapping_pages(mapping, pos >> PAGE_SHIFT, (pos + len - 1) >> PAGE_SHIFT);
	return ret;
}

/* The worker, or who does its work, has moved something */
void rust_pavo_got_on(void)
{
	WRITE_ONCE(pavo_got_on, jiffies);
	/*
	 * What it has freed is for the next time it's stuck, first: before programs have
	 * any, which wait till there's more. Not from what the kernel keeps back.
	 */
	if (pavo_is_worker() && READ_ONCE(pavo_busy))
		pavo_spare_fill(GFP_NOWAIT | __GFP_NOMEMALLOC, 0);
}

/*
 * It's still looking for what to move, which takes long if there's much. Nothing
 * is free yet for it: so none is kept, and what's kept is for when it moves some.
 */
void rust_pavo_still_looks(void)
{
	if (pavo_is_first() && READ_ONCE(pavo_got_on) != jiffies)
		WRITE_ONCE(pavo_got_on, jiffies);
}

#if LINUX_VERSION_CODE < KERNEL_VERSION(6,15,0) && defined(CONFIG_X86_64)
/* percpu_asm.rs.S's offsets */
static_assert(offsetof(struct pcpu_hot, current_task) == 0);
static_assert(offsetof(struct pcpu_hot, preempt_count) == 8);
static_assert(offsetof(struct pcpu_hot, cpu_number) == 12);
#endif

#if LINUX_VERSION_CODE < KERNEL_VERSION(7,0,0)
/*
 * d_exchange(), which isn't exported everywhere, in two moves: @a to @b's
 * place, and @b, which that has left without one, to where @a was. The
 * directories are locked, so who doesn't find a name in between waits.
 */
void rust_d_exchange(struct dentry *a, struct dentry *b)
{
	struct dentry *was = d_alloc(a->d_parent, &a->d_name);

	if (was) {
		d_move(a, b);
		d_move(b, was);
		dput(was);
	} else {
		/* they're looked up again */
		d_drop(a);
		d_drop(b);
	}
}
#endif

#ifdef PAVO_NO_MOUNT_LONGTERM
/*
 * lower.rs's: a tmpfs of @size, mounted nowhere, for kern_unmount(). Only
 * kern_mount() makes one whose references are counted per CPU, and it takes no
 * options: so it's given a type that sets them, else tmpfs.
 */
static struct file_system_type pavo_tmpfs;
static int (*pavo_tmpfs_init_real)(struct fs_context *fc);
static const char *pavo_tmpfs_size;

static int pavo_tmpfs_init(struct fs_context *fc)
{
	int ret = pavo_tmpfs_init_real(fc);

	if (ret)
		return ret;
	/* with it, tmpfs has no limits */
	fc->sb_flags &= ~SB_KERNMOUNT;
	ret = vfs_parse_fs_string(fc, "size", pavo_tmpfs_size, strlen(pavo_tmpfs_size));
	if (!ret)
		ret = vfs_parse_fs_string(fc, "nr_inodes", "0", 1);
	if (ret) {
		fc->ops->free(fc);
		fc->ops = NULL;
		return ret;
	}
	/* a kernel without large folios for it has no such option */
	vfs_parse_fs_string(fc, "huge", "within_size", 11);
	return 0;
}

struct vfsmount *rust_pavo_tmpfs(const char *size)
{
	if (!pavo_tmpfs.name) {
		struct file_system_type *real = get_fs_type("tmpfs");

		if (!real)
			return ERR_PTR(-ENODEV);
		pavo_tmpfs.fs_flags = real->fs_flags;
		pavo_tmpfs.parameters = real->parameters;
		pavo_tmpfs.kill_sb = real->kill_sb;
		pavo_tmpfs.owner = THIS_MODULE;
		pavo_tmpfs.init_fs_context = pavo_tmpfs_init;
		pavo_tmpfs_init_real = real->init_fs_context;
		pavo_tmpfs.name = real->name;
		module_put(real->owner);
	}
	pavo_tmpfs_size = size;
	return kern_mount(&pavo_tmpfs);
}
#endif

/*
 * What's in the file @name, at most @max bytes, in @buf, to be vfree()d. Not
 * kernel_read_file(): it takes what the file is for, for security modules to
 * judge by, and has nothing for a table of ours.
 */
ssize_t rust_pavo_read_file(const char *name, void **buf, size_t max)
{
	struct file *file = filp_open(name, O_RDONLY, 0);
	loff_t size, pos = 0;
	ssize_t n;

	if (IS_ERR(file))
		return PTR_ERR(file);
	size = i_size_read(file_inode(file));
	n = !S_ISREG(file_inode(file)->i_mode) || size <= 0 ? -EINVAL : size > max ? -EFBIG : 0;
	if (n)
		goto out;
	*buf = vmalloc(size);
	if (!*buf) {
		n = -ENOMEM;
		goto out;
	}
	while (pos < size) {
		n = kernel_read(file, *buf + pos, size - pos, &pos);
		if (n <= 0) {
			/* cut short meanwhile, or so it is */
			n = n ?: -EIO;
			goto out;
		}
	}
	n = size;
out:
	fput(file);
	return n;
}

/* @dir locked before what's in it is, for lockdep to know which is which */
void rust_inode_lock_parent(struct inode *dir)
{
	inode_lock_nested(dir, I_MUTEX_PARENT);
}

/*
 * A directory that's removed, for who may have locked one that it was in, which
 * the VFS does as the parent, or the child, or neither: so as none of those
 */
void rust_inode_lock_removed(struct inode *dir)
{
	inode_lock_nested(dir, I_MUTEX_XATTR);
}

/* The worker waits for others, till it says that it doesn't */
void rust_pavo_waits(bool waits)
{
	if (!pavo_is_worker())
		return;
	WRITE_ONCE(pavo_waits, waits);
	if (waits)
		wake_up_all(&pavo_room);
}

/* The worker looks for room to make, from here on */
void rust_pavo_looks(void)
{
	WRITE_ONCE(pavo_looked, jiffies);
}

/* There are mounts with files in RAM, or the last one goes */
void rust_pavo_mounted(bool any)
{
	WRITE_ONCE(pavo_mounted, any);
}

/* A mount with files in RAM is being unmounted, or has been: the RAM is free soon */
void rust_pavo_leaves(bool leaves)
{
	rust_pavo_got_on();
	if (leaves) {
		atomic_inc(&pavo_leaving);
		return;
	}
	WRITE_ONCE(pavo_left, jiffies);
	/* kept till then, as an unmount writes too */
	if (atomic_dec_and_test(&pavo_leaving) && !READ_ONCE(pavo_mounted))
		pavo_spare_give();
}

/* What @inode has in memory, a tmpfs's file that nobody uses any more */
void rust_pavo_free_pages(struct inode *inode)
{
	if (S_ISREG(inode->i_mode) && inode->i_sb->s_magic == TMPFS_MAGIC)
		shmem_truncate_range(inode, 0, -1);
}

/* The worker has made some room, or there was @none to be made */
void rust_pavo_room(bool none)
{
	WRITE_ONCE(pavo_no_room, none);
	atomic_inc(&pavo_rooms);
	wake_up_all(&pavo_room);
}

/* Whether there's little enough memory for the worker to make room */
bool rust_pavo_wanted(void)
{
	return pavo_low();
}

/* Whether there was none to be made, when the worker last looked */
bool rust_pavo_no_room(void)
{
	return READ_ONCE(pavo_no_room);
}

/*
 * The worker has begun to make room, or found none: it's through with that when
 * it's no longer locked. -EINTR if the caller is killed meanwhile.
 */
int rust_pavo_make_way(void)
{
	int rooms = atomic_read(&pavo_rooms);

	kthread_mod_delayed_work(pavo_worker, &pavo_share, 0);
	return wait_event_killable(pavo_room, atomic_read(&pavo_rooms) != rooms) ? -EINTR : 0;
}

/*
 * The same, for 10 seconds at most, as the caller has a file locked that the
 * worker may want. Whether it has made some room, as far as is known.
 */
bool rust_pavo_others_make_way(void)
{
	int rooms = atomic_read(&pavo_rooms);

	kthread_mod_delayed_work(pavo_worker, &pavo_share, 0);
	return wait_event_killable_timeout(pavo_room, atomic_read(&pavo_rooms) != rooms, 10 * HZ) > 0 &&
		!READ_ONCE(pavo_no_room);
}

int rust_pavo_share_start(void)
{
	int ret;

	pavo_buf = kvmalloc(PAVO_BUF, GFP_KERNEL);
	if (!pavo_buf)
		return -ENOMEM;
	pavo_worker = kthread_run_worker(0, "pavo");
	if (IS_ERR(pavo_worker)) {
		ret = PTR_ERR(pavo_worker);
		pavo_worker = NULL;
		kvfree(pavo_buf);
		return ret;
	}
	pavo_left = jiffies - 5 * HZ;
	pavo_asked = jiffies - HZ;
	pavo_shrinker = shrinker_alloc(0, "pavo");
	ret = pavo_shrinker ? register_oom_notifier(&pavo_oom_nb) : -ENOMEM;
	if (ret) {
		shrinker_free(pavo_shrinker);
		kthread_destroy_worker(pavo_worker);
		pavo_worker = NULL;
		kvfree(pavo_buf);
		return ret;
	}
	pavo_shrinker->count_objects = pavo_shrink_count;
	pavo_shrinker->scan_objects = pavo_shrink_scan;
	shrinker_register(pavo_shrinker);
	return 0;
}

void rust_pavo_share_stop(void)
{
	if (!pavo_worker)
		return;
	/* first, as they queue the work */
	shrinker_free(pavo_shrinker);
	unregister_oom_notifier(&pavo_oom_nb);
	kthread_cancel_delayed_work_sync(&pavo_share);
	kthread_destroy_worker(pavo_worker);
	pavo_worker = NULL;
	pavo_spare_give();
	kvfree(pavo_buf);
}

void rust_pavo_nap(void)
{
	usleep_range(50, 200);
}

/*
 * Mappings being made. A file's ->mmap() is called before the mapping is among
 * those of the file below, which is when mapping_mapped() and
 * mapping_deny_writable() know of it. That's done before the mmap_lock is let go
 * of, which its mm's sequence tells: so it's noted here until that's another.
 */
struct pavo_mapping {
	struct hlist_node node;
	struct address_space *mapping;
	/* held for its sequence alone */
	struct mm_struct *mm;
	unsigned int seq;
	bool to_write;
};

static struct pavo_mappings {
	spinlock_t lock;
	struct hlist_head all;
} pavo_mappings[64] = {
	[0 ... 63] = { .lock = __SPIN_LOCK_UNLOCKED(pavo_mappings.lock) },
};

static struct pavo_mappings *pavo_mappings_of(struct address_space *mapping)
{
	return &pavo_mappings[hash_ptr(mapping, 6)];
}

static bool pavo_mapping_made(struct pavo_mapping *m)
{
	return raw_read_seqcount(&m->mm->mm_lock_seq) != m->seq;
}

/*
 * @vma, whose mm is locked, is about to be a mapping of @real. Who has moved what's
 * in @real and then asks rust_pavo_mapped() sees it, or has moved it before this
 * returns.
 */
int rust_pavo_mapping(struct file *real, struct vm_area_struct *vma)
{
	struct pavo_mappings *of = pavo_mappings_of(real->f_mapping);
	struct pavo_mapping *m;

	/* one that's done is used again, so there are few */
	spin_lock(&of->lock);
	hlist_for_each_entry(m, &of->all, node)
		if (pavo_mapping_made(m)) {
			hlist_del(&m->node);
			break;
		}
	spin_unlock(&of->lock);
	if (m) {
		mmdrop(m->mm);
	} else {
		m = kmalloc_obj(*m);
		if (!m)
			return -ENOMEM;
	}

	m->mapping = real->f_mapping;
	m->mm = vma->vm_mm;
	m->seq = raw_read_seqcount(&m->mm->mm_lock_seq);
	m->to_write = (vma->vm_flags & VM_SHARED) && (vma->vm_flags & VM_MAYWRITE);
	mmgrab(m->mm);
	spin_lock(&of->lock);
	hlist_add_head(&m->node, &of->all);
	spin_unlock(&of->lock);
	smp_mb();
	return 0;
}

static bool pavo_mapping_now(struct address_space *mapping, bool to_write)
{
	struct pavo_mappings *of = pavo_mappings_of(mapping);
	struct pavo_mapping *m;
	bool some = false;

	spin_lock(&of->lock);
	hlist_for_each_entry(m, &of->all, node)
		if (m->mapping == mapping && (m->to_write || !to_write) &&
		    !pavo_mapping_made(m)) {
			some = true;
			break;
		}
	spin_unlock(&of->lock);
	return some;
}

/*
 * Whether @mapping is mapped, or is about to be: by one that can write to it, if
 * it's @to_write. One about to be is waited for a little, as it may be over soon.
 */
bool rust_pavo_mapped(struct address_space *mapping, bool to_write)
{
	int i;

	smp_mb();
	for (i = 0; pavo_mapping_now(mapping, to_write); i++) {
		if (i == 100)
			return true;
		rust_pavo_nap();
	}
	return to_write ? mapping_writably_mapped(mapping) :
			  mapping_mapped(mapping);
}

/*
 * tmpfs's operations for a mapping, but with a fault that has others make way.
 * Those are for a file that has a name, and for one that hasn't.
 */
struct pavo_vm_ops {
	const struct vm_operations_struct *of;
	struct vm_operations_struct ops;
};

static struct pavo_vm_ops pavo_vm_ops[4];
static DEFINE_SPINLOCK(pavo_vm_ops_lock);

/* Who found no room by a fault, and none was made: the fault that's tried again says so */
static struct task_struct *pavo_gave_up[64];

/* What a write may take there, at most: a folio of 2 MiB */
static bool pavo_has_room(struct file *file)
{
	struct kstatfs st;

	return !vfs_statfs(&file->f_path, &st) && st.f_bavail * st.f_bsize > SZ_2M;
}

/*
 * A fault that finds no room in RAM has others go below, as a write does, with
 * the mm's lock let go of: the worker may wait for what has it, or for a filesystem
 * that does. Then nothing but VM_FAULT_RETRY can be returned.
 */
static vm_fault_t pavo_ram_fault(struct vm_fault *vmf)
{
	const struct pavo_vm_ops *ops = container_of(vmf->vma->vm_ops, struct pavo_vm_ops, ops);
	struct task_struct **gave_up = &pavo_gave_up[hash_ptr(current, 6)];
	bool failed = READ_ONCE(*gave_up) == current;
	struct file *file = vmf->vma->vm_file;
	vm_fault_t ret;

	if (failed)
		WRITE_ONCE(*gave_up, NULL);
	ret = ops->of->fault(vmf);
	if (!(ret & VM_FAULT_SIGBUS) || !(vmf->flags & FAULT_FLAG_ALLOW_RETRY) ||
	    vmf->pgoff >= DIV_ROUND_UP_ULL(i_size_read(file_inode(file)), PAGE_SIZE))
		return ret;
	if (failed && (vmf->flags & FAULT_FLAG_TRIED))
		return ret;
	if (vmf->flags & FAULT_FLAG_RETRY_NOWAIT)
		return VM_FAULT_RETRY;

	/* the mapping may be gone once it's not locked */
	get_file(file);
	release_fault_lock(vmf);
	/* if there's room by now, it's tried once more: it may be something else */
	if (pavo_has_room(file) || !rust_pavo_others_make_way())
		WRITE_ONCE(*gave_up, current);
	fput(file);
	/* x86 says that it's been tried only after a major one */
	return VM_FAULT_RETRY | VM_FAULT_MAJOR;
}

/* @vma is a mapping now, if it's of a file in RAM: of one of tmpfs's */
void rust_pavo_ram_mapping(struct vm_area_struct *vma)
{
	const struct vm_operations_struct *of = vma->vm_ops;
	int i;

	if (!of || !of->fault || file_inode(vma->vm_file)->i_sb->s_magic != TMPFS_MAGIC)
		return;
	for (i = 0; i < ARRAY_SIZE(pavo_vm_ops); i++) {
		struct pavo_vm_ops *ops = &pavo_vm_ops[i];

		if (!smp_load_acquire(&ops->of)) {
			spin_lock(&pavo_vm_ops_lock);
			if (!ops->of) {
				ops->ops = *of;
				ops->ops.fault = pavo_ram_fault;
				smp_store_release(&ops->of, of);
			}
			spin_unlock(&pavo_vm_ops_lock);
		}
		if (ops->of == of) {
			vma->vm_ops = &ops->ops;
			return;
		}
	}
}

/* Nothing is mounted, or will be */
void rust_pavo_mapping_exit(void)
{
	struct pavo_mapping *m;
	struct hlist_node *next;
	int i;

	for (i = 0; i < ARRAY_SIZE(pavo_mappings); i++)
		hlist_for_each_entry_safe(m, next, &pavo_mappings[i].all, node) {
			hlist_del(&m->node);
			mmdrop(m->mm);
			kfree(m);
		}
}

/* What could be had without swapping, and all there is: bytes */
void rust_pavo_memory(u64 *available, u64 *usable, u64 *all)
{
	*available = (u64)max(si_mem_available(), 0L) << PAGE_SHIFT;
	*usable = (u64)max(pavo_usable(), 0L) << PAGE_SHIFT;
	*all = (u64)totalram_pages() << PAGE_SHIFT;
}

/* @inode is new */
void rust_inode_has_no_xattr(struct inode *inode)
{
	spin_lock(&inode->i_lock);
	inode_has_no_xattr(inode);
	spin_unlock(&inode->i_lock);
}

void rust_mark_inode_dirty(struct inode *inode)
{
	mark_inode_dirty(inode);
}

u64 rust_ms(void)
{
	return ktime_to_ms(ktime_get());
}

bool rust_open_for_write(struct inode *inode)
{
	return inode_is_open_for_write(inode);
}

bool rust_vma_shared(struct vm_area_struct *vma)
{
	return vma->vm_flags & VM_MAYSHARE;
}

/*
 * The SHA-256 git gives a blob with what's in @file. Only for the worker: it has a
 * buffer for it, as one that it'd wait for may be what it has to make room for.
 */
int rust_pavo_blob_id(struct file *file, u8 *id)
{
	loff_t pos = 0, size = i_size_read(file_inode(file));
	PAVO_SHA256 sha;
	char head[32];
	ssize_t n = 0;

	sha256_init(&sha);
	sha256_update(&sha, head, 1 + scnprintf(head, sizeof(head), "blob %lld", size));
	while (pos < size) {
		if (pavo_low())
			return -EAGAIN;
		n = kernel_read(file, pavo_buf, min_t(loff_t, PAVO_BUF, size - pos), &pos);
		if (n <= 0)
			break;
		sha256_update(&sha, pavo_buf, n);
		cond_resched();
	}
	sha256_final(&sha, id);
	return n < 0 ? n : pos < size ? -EBUSY : 0;
}

/* pavo/file.rs's: rust_pavo_read_cached()'s rest, from an object's own file */
ssize_t rust_pavo_read_object(struct file *file, struct kiocb *iocb,
			      struct iov_iter *to)
{
	if (iocb->ki_flags & IOCB_NOWAIT)
		return -EAGAIN;
	return vfs_iter_read(file, to, &iocb->ki_pos, 0);
}

ssize_t rust_pavo_splice_object(struct file *file, loff_t *pos,
				struct pipe_inode_info *pipe, size_t len,
				unsigned int flags)
{
	/* not its pages: its host may be written to once it's no longer that */
	return copy_splice_read(file, pos, pipe, len, flags);
}

/*
 * pavo/file.rs's: a read of @iocb's file from @inode's page cache, as
 * filemap_read() does, but only of what's there: @inode is below the file's
 * own, and no file is open on it. It stops at the first folio that a read of
 * the filesystem's own would do anything about - read, wait for, read ahead of,
 * drop - and says in @rest that one has to go on from there; or at a page of the
 * reader's that isn't there, and says that in @fault: it may take memory that's
 * to be had from what is read here. Returns what it read.
 */
ssize_t rust_pavo_read_cached(struct inode *inode, struct kiocb *iocb,
			      struct iov_iter *to, bool *rest, bool *fault)
{
	struct address_space *mapping = inode->i_mapping;
	struct file_ra_state *ra = &iocb->ki_filp->f_ra;
	loff_t last_pos = ra->prev_pos;
	ssize_t done = 0;

	/* a write may be half done, which some filesystems show no reader */
	*rest = inode_is_open_for_write(file_inode(iocb->ki_filp)) ||
		iocb->ki_pos < 0 ||
		(iocb->ki_flags & (IOCB_DIRECT|IOCB_NOWAIT|IOCB_WAITQ|
				   IOCB_NOIO|IOCB_DONTCACHE|IOCB_ATOMIC));
	if (*rest)
		return 0;

	while (iov_iter_count(to)) {
		struct folio *folio;
		size_t offset, bytes, copied;
		loff_t isize;

		cond_resched();
		if (iocb->ki_pos >= i_size_read(inode))
			break;

		folio = filemap_get_folio(mapping, iocb->ki_pos >> PAGE_SHIFT);
		if (IS_ERR(folio)) {
			*rest = true;
			break;
		}
		if (!folio_test_uptodate(folio) ||
		    folio_test_readahead(folio) ||
		    folio_test_dropbehind(folio) ||
		    folio_contain_hwpoisoned_page(folio)) {
			folio_put(folio);
			*rest = true;
			break;
		}

		/* after the folio is known to be uptodate: filemap_read() */
		isize = i_size_read(inode);
		if (iocb->ki_pos >= isize) {
			folio_put(folio);
			break;
		}
		offset = offset_in_folio(folio, iocb->ki_pos);
		bytes = min_t(loff_t, isize - iocb->ki_pos,
			      min(iov_iter_count(to), folio_size(folio) - offset));

		if (mapping_writably_mapped(mapping))
			flush_dcache_folio(folio);
		/* once, of several reads of the same one */
		if (last_pos <= 0 ||
		    !folio_contains(folio, (last_pos - 1) >> PAGE_SHIFT))
			folio_mark_accessed(folio);

		pagefault_disable();
		copied = copy_folio_to_iter(folio, offset, bytes, to);
		pagefault_enable();
		folio_put(folio);
		done += copied;
		iocb->ki_pos += copied;
		last_pos = iocb->ki_pos;
		if (copied < bytes) {
			*fault = true;
			break;
		}
	}
	ra->prev_pos = last_pos;
	return done;
}

/*
 * Some of the pages that a read of @inode, by @iocb, is to put next in @to: false
 * if not even the first can be had. No more than there is to read, nor many at once.
 */
bool rust_pavo_fault_in(struct inode *inode, struct kiocb *iocb,
			struct iov_iter *to)
{
	loff_t left = i_size_read(inode) - iocb->ki_pos;
	size_t n = min_t(size_t, iov_iter_count(to), SZ_1M);

	if (left > 0)
		n = min_t(loff_t, n, left);
	return !n || fault_in_iov_iter_writeable(to, n) != n;
}

/*
 * pavo/content.rs's: @inode, which we have open, can have a name though it has
 * none, as an O_TMPFILE can till vfs_link() gives it its first.
 */
void rust_make_linkable(struct inode *inode)
{
	spin_lock(&inode->i_lock);
	if (!inode->i_nlink)
		inode_state_set(inode, I_LINKABLE);
	spin_unlock(&inode->i_lock);
}

/*
 * lower.rs's: there's no @name in @dir, which is locked for writing, and no
 * lookup has to ask. Best effort.
 */
void rust_d_add_negative(struct dentry *dir, const struct qstr *name)
{
	struct qstr n = *name;
	struct dentry *d = d_lookup(dir, &n);

	if (!d) {
		d = d_alloc(dir, &n);
		if (d)
			d_add(d, NULL);
	}
	dput(d);
}

/* lower.rs's: the one tmpfs that all PAVO's mounts keep files in */
static DEFINE_MUTEX(pavo_store_lock);

void rust_pavo_store_lock(void)
{
	mutex_lock(&pavo_store_lock);
}

void rust_pavo_store_unlock(void)
{
	mutex_unlock(&pavo_store_lock);
}

u32 rust_pavo_random(void)
{
	return get_random_u32();
}

/*
 * A file that was made in RAM keeps the number it had there when it's below: git
 * would read one again that has another. 0 if @inode has none but its own: nor
 * if it's a copy of one that has, xattrs and all.
 */
struct pavo_ino {
	__le64 kept, below;
	/* and when it was made */
	__le64 sec;
	__le32 nsec, pad;
};

u64 rust_pavo_ino(struct inode *inode, struct timespec64 *btime)
{
	struct dentry *dentry;
	struct pavo_ino v;
	int len;

	if (!S_ISREG(inode->i_mode) || !(inode->i_opflags & IOP_XATTR))
		return 0;
	dentry = d_find_any_alias(inode);
	if (!dentry)
		return 0;
	len = __vfs_getxattr(dentry, inode, "trusted.pavo.ino", &v, sizeof(v));
	dput(dentry);
	if (len != sizeof(v) || le64_to_cpu(v.below) != inode->i_ino)
		return 0;
	if (btime) {
		btime->tv_sec = le64_to_cpu(v.sec);
		btime->tv_nsec = le32_to_cpu(v.nsec);
	}
	return le64_to_cpu(v.kept);
}

/* The number of @name in @dir, one of ours, if its inode is in memory, or 0 */
u64 rust_pavo_cached_ino(struct dentry *dir, const char *name, unsigned int len)
{
	struct qstr n = QSTR_INIT(name, len);
	struct dentry *d;
	u64 ino = 0;

	n.hash = full_name_hash(dir, name, len);
	d = d_lookup(dir, &n);
	if (d && d_really_is_positive(d))
		ino = d_inode(d)->i_ino;
	dput(d);
	return ino;
}

int rust_pavo_keep_ino(struct dentry *dentry, u64 ino, struct timespec64 btime)
{
	struct pavo_ino v = {
		.kept = cpu_to_le64(ino), .below = cpu_to_le64(d_inode(dentry)->i_ino),
		.sec = cpu_to_le64(btime.tv_sec), .nsec = cpu_to_le32(btime.tv_nsec),
	};

	return vfs_setxattr(&nop_mnt_idmap, dentry, "trusted.pavo.ino", &v, sizeof(v), 0);
}

/*
 * Whether what's made in @dir, below, has to be there at once: it's to be durable
 * then, or can't be made without a key
 */
bool rust_pavo_at_once(struct inode *dir)
{
	return IS_DIRSYNC(dir) || IS_ENCRYPTED(dir);
}

/* What a queue does below isn't a change that anybody made: it was made before */
void rust_pavo_set_times(struct inode *inode, struct timespec64 mtime, struct timespec64 ctime)
{
	struct timespec64 m = inode_get_mtime(inode), c = inode_get_ctime(inode);

	if (timespec64_equal(&m, &mtime) && timespec64_equal(&c, &ctime))
		return;
	inode_lock_nested(inode, I_MUTEX_NONDIR2);
	inode_set_mtime_to_ts(inode, mtime);
	inode_set_ctime_to_ts(inode, ctime);
	inode_unlock(inode);
	mark_inode_dirty(inode);
}

/*
 * @inode, below, as if a name in it (@dir), or its own, was removed now: which it
 * is later, and that writes it
 */
void rust_pavo_changed(struct inode *inode, bool dir)
{
	struct timespec64 now = current_time(inode);

	inode_lock_nested(inode, I_MUTEX_NONDIR2);
	inode_set_ctime_to_ts(inode, now);
	if (dir)
		inode_set_mtime_to_ts(inode, now);
	inode_unlock(inode);
}

/*
 * The thread of a queue (pavo/queue.rs): @apply is called for each thing pushed,
 * in order.
 */
struct pavo_queue {
	void (*apply)(void *arg);
	void *arg;
	atomic64_t pushed, applied;
	atomic_t waiting;
	bool stop;
	wait_queue_head_t work, done;
	struct task_struct *thread;
};

bool rust_pavo_queue_empty(struct pavo_queue *q)
{
	return atomic64_read_acquire(&q->applied) == atomic64_read(&q->pushed);
}

bool rust_pavo_queue_hurried(struct pavo_queue *q)
{
	return atomic_read(&q->waiting) || READ_ONCE(q->stop);
}

bool rust_pavo_queue_stops(struct pavo_queue *q)
{
	return READ_ONCE(q->stop);
}

/*
 * @f, with @dir, that's locked shared for a listing, unlocked meanwhile: whether
 * it's still there
 */
bool rust_pavo_unlisted(struct inode *dir, void (*f)(void *arg), void *arg)
{
	inode_unlock_shared(dir);
	f(arg);
	inode_lock_shared(dir);
	return !IS_DEADDIR(dir);
}

/* For @ms, or till somebody waits: by the queue's thread */
void rust_pavo_queue_lag(struct pavo_queue *q, unsigned int ms)
{
	wait_event_idle_timeout(q->work, rust_pavo_queue_hurried(q), msecs_to_jiffies(ms));
}

static int pavo_queue_thread(void *arg)
{
	struct pavo_queue *q = arg;

	for (;;) {
		wait_event_idle(q->work, !rust_pavo_queue_empty(q) || READ_ONCE(q->stop));
		if (rust_pavo_queue_empty(q))
			break;
		while (!rust_pavo_queue_empty(q)) {
			q->apply(q->arg);
			atomic64_inc_return_release(&q->applied);
			if (atomic_read(&q->waiting))
				wake_up_all(&q->done);
			cond_resched();
		}
	}
	wait_event_idle(q->work, kthread_should_stop());
	return 0;
}

struct pavo_queue *rust_pavo_queue_start(void (*apply)(void *arg), void *arg)
{
	struct pavo_queue *q = kzalloc(sizeof(*q), GFP_KERNEL);

	if (!q)
		return NULL;
	q->apply = apply;
	q->arg = arg;
	init_waitqueue_head(&q->work);
	init_waitqueue_head(&q->done);
	q->thread = kthread_run(pavo_queue_thread, q, "pavo-queue");
	if (IS_ERR(q->thread)) {
		kfree(q);
		return NULL;
	}
	return q;
}

/* All that's in it is applied first */
void rust_pavo_queue_stop(struct pavo_queue *q)
{
	WRITE_ONCE(q->stop, true);
	wake_up_all(&q->work);
	/* what a kthread that is to stop does may be cut short */
	atomic_inc(&q->waiting);
	wait_event(q->done, rust_pavo_queue_empty(q));
	kthread_stop(q->thread);
	kfree(q);
}

void rust_pavo_queue_pushed(struct pavo_queue *q)
{
	atomic64_inc_return(&q->pushed);
	if (waitqueue_active(&q->work))
		wake_up(&q->work);
}

/* All that has been pushed is applied after */
void rust_pavo_queue_drain(struct pavo_queue *q)
{
	s64 till = atomic64_read(&q->pushed);

	atomic_inc(&q->waiting);
	smp_mb__after_atomic();
	wake_up_all(&q->work);
	wait_event(q->done, atomic64_read_acquire(&q->applied) >= till);
	atomic_dec(&q->waiting);
}

/*
 * The log's writer (pavo/log.rs). Records are encoded into a buffer, in the order
 * of their LSNs, by who makes the change; one thread writes what there is and
 * flushes it, and while it does others gather in the other buffer. So the more
 * wait for the disk at once, the more share a flush.
 *
 * What's written ends with a block, padded: a durable block is never written again.
 */
#define PAVO_LOG_BUF	(4U << 20)
#define PAVO_LOG_DATA	(2ULL * 4096)

struct pavo_log {
	struct file *file;
	u64 capacity, stamp;
	pavo_pad_fn pad;
	struct mutex lock;
	/* what's being filled, from @start on, with @fill bytes; the other's written */
	void *buf[2];
	unsigned int cur;
	u32 fill;
	u64 start;
	/* all before @durable is on disk; what's before @tail isn't needed there */
	u64 durable, tail;
	int failed;
	bool stop;
	wait_queue_head_t work, progress;
	struct task_struct *thread;
};

/* @len bytes of vmalloc()'s, of whole blocks, at @pos of @file, past any cache */
static int pavo_log_io(struct file *file, void *buf, size_t len, loff_t pos, bool write)
{
	while (len) {
		struct bio_vec vecs[64];
		unsigned int n = 0;
		size_t bytes = 0;
		struct iov_iter iter;
		struct kiocb iocb;
		ssize_t ret;

		while (bytes < len && n < ARRAY_SIZE(vecs)) {
			bvec_set_page(&vecs[n++], vmalloc_to_page(buf + bytes), PAGE_SIZE, 0);
			bytes += PAGE_SIZE;
		}
		init_sync_kiocb(&iocb, file);
		iocb.ki_pos = pos;
		iocb.ki_flags |= IOCB_DIRECT;
		iov_iter_bvec(&iter, write ? ITER_SOURCE : ITER_DEST, vecs, n, bytes);
		ret = write ? vfs_iocb_iter_write(file, &iocb, &iter) : vfs_iocb_iter_read(file, &iocb, &iter);
		if (ret < 0)
			return ret;
		if (!ret || !PAGE_ALIGNED(ret))
			return -EIO;
		buf += ret;
		pos += ret;
		len -= ret;
	}
	return 0;
}

/* The block at @pos, by itself; a write is on disk after */
int rust_pavo_log_block(struct file *file, u64 pos, void *page, bool write)
{
	int ret = pavo_log_io(file, page, PAGE_SIZE, pos, write);

	return ret || !write ? ret : vfs_fsync(file, 1);
}

static int pavo_log_write(struct pavo_log *l, void *buf, u32 len, u64 lsn)
{
	u64 pos = lsn % l->capacity;
	u32 first = min_t(u64, len, l->capacity - pos);
	int ret = pavo_log_io(l->file, buf, first, PAVO_LOG_DATA + pos, true);

	if (!ret && first < len)
		ret = pavo_log_io(l->file, buf + first, len - first, PAVO_LOG_DATA, true);
	/* the file's blocks are all there, and written: no metadata goes with it */
	return ret ?: vfs_fsync(l->file, 1);
}

static int pavo_log_thread(void *arg)
{
	struct pavo_log *l = arg;

	for (;;) {
		void *buf;
		u64 end;
		u32 len, pad;
		int ret;

		wait_event_idle(l->work, READ_ONCE(l->fill) || READ_ONCE(l->stop));
		mutex_lock(&l->lock);
		if (!l->fill) {
			mutex_unlock(&l->lock);
			break;
		}
		buf = l->buf[l->cur];
		end = l->start + l->fill;
		pad = round_up(end, PAGE_SIZE) - end;
		/* room for a header */
		if (pad && pad < 32)
			pad += PAGE_SIZE;
		if (pad)
			l->pad(buf + l->fill, pad, end, l->stamp);
		len = l->fill + pad;
		l->cur ^= 1;
		l->fill = 0;
		l->start = end + pad;
		mutex_unlock(&l->lock);
		/* there's a buffer to fill again */
		wake_up_all(&l->progress);

		ret = l->failed ?: pavo_log_write(l, buf, len, end + pad - len);
		/* for the next: a record is encoded over zeros */
		memset(buf, 0, len);
		if (ret) {
			pr_err("pavofs: the log can't be written: %d\n", ret);
			WRITE_ONCE(l->failed, ret);
		} else {
			smp_store_release(&l->durable, end + pad);
		}
		wake_up_all(&l->progress);
	}
	/* kthread_stop() waits for it */
	wait_event_idle(l->work, kthread_should_stop());
	return 0;
}

struct pavo_log *rust_pavo_log_start(struct file *file, u64 capacity, u64 start, u64 stamp, pavo_pad_fn pad)
{
	struct pavo_log *l = kzalloc(sizeof(*l), GFP_KERNEL);

	if (!l)
		return ERR_PTR(-ENOMEM);
	mutex_init(&l->lock);
	init_waitqueue_head(&l->work);
	init_waitqueue_head(&l->progress);
	l->capacity = capacity;
	l->stamp = stamp;
	l->pad = pad;
	l->start = l->durable = l->tail = start;
	/* and two blocks: the padding */
	l->buf[0] = vzalloc(PAVO_LOG_BUF + 2 * PAGE_SIZE);
	l->buf[1] = vzalloc(PAVO_LOG_BUF + 2 * PAGE_SIZE);
	l->thread = l->buf[0] && l->buf[1] ? kthread_run(pavo_log_thread, l, "pavo-log") : ERR_PTR(-ENOMEM);
	if (IS_ERR(l->thread)) {
		void *e = ERR_CAST(l->thread);

		vfree(l->buf[0]);
		vfree(l->buf[1]);
		kfree(l);
		return e;
	}
	l->file = get_file(file);
	return l;
}

/* All that's there is written first. Nobody else uses it any more */
void rust_pavo_log_stop(struct pavo_log *l)
{
	WRITE_ONCE(l->stop, true);
	wake_up_all(&l->work);
	kthread_stop(l->thread);
	vfree(l->buf[0]);
	vfree(l->buf[1]);
	fput(l->file);
	kfree(l);
}

static bool pavo_log_room(struct pavo_log *l, u32 len)
{
	return l->fill + len <= PAVO_LOG_BUF && l->start + l->fill + len + 2 * PAGE_SIZE <= READ_ONCE(l->tail) + l->capacity;
}

/*
 * Room for @len bytes at @lsn, zeros, and the log locked till they are there:
 * rust_pavo_log_commit(). Waits while the log is full. An ERR_PTR if it failed.
 */
void *rust_pavo_log_reserve(struct pavo_log *l, u32 len, u64 *lsn)
{
	if (len > PAVO_LOG_BUF || len + 2 * PAGE_SIZE > l->capacity)
		return ERR_PTR(-EFBIG);
	mutex_lock(&l->lock);
	while (!l->failed && !pavo_log_room(l, len)) {
		mutex_unlock(&l->lock);
		wait_event(l->progress, READ_ONCE(l->failed) || data_race(pavo_log_room(l, len)));
		mutex_lock(&l->lock);
	}
	if (l->failed) {
		int ret = l->failed;

		mutex_unlock(&l->lock);
		return ERR_PTR(ret);
	}
	*lsn = l->start + l->fill;
	return l->buf[l->cur] + l->fill;
}

void rust_pavo_log_commit(struct pavo_log *l, u32 len)
{
	WRITE_ONCE(l->fill, l->fill + len);
	mutex_unlock(&l->lock);
	wake_up(&l->work);
}

/* All before @lsn is on disk after, or an error */
int rust_pavo_log_wait(struct pavo_log *l, u64 lsn)
{
	wait_event(l->progress, READ_ONCE(l->failed) || smp_load_acquire(&l->durable) >= lsn);
	return smp_load_acquire(&l->durable) >= lsn ? 0 : l->failed;
}

u64 rust_pavo_log_durable(struct pavo_log *l)
{
	return smp_load_acquire(&l->durable);
}

/* What's before @lsn isn't needed any more, and the superblock says so */
void rust_pavo_log_tail(struct pavo_log *l, u64 lsn)
{
	WRITE_ONCE(l->tail, lsn);
	wake_up_all(&l->progress);
}

void *rust_vzalloc(size_t len)
{
	return vzalloc(len);
}

void rust_get_file(struct file *file)
{
	get_file(file);
}

u32 rust_crc32c(const void *buf, size_t len)
{
	return ~crc32c(~0U, buf, len);
}

#ifdef CONFIG_BCACHEFS_TESTS
/* A test of the writer (pavo/log_test.rs): what it was told is on disk */
u64 pavo_logtest_acked;

struct pavo_logtest {
	void *log;
	u32 seed, thread, count;
	struct completion done;
};

static int pavo_logtest_thread(void *arg)
{
	struct pavo_logtest *t = arg;

	pavo_logtest_append(t->log, t->seed, t->thread, t->count, &pavo_logtest_acked);
	complete(&t->done);
	return 0;
}

/* PATH SEED THREADS COUNT: that many records by each, to the log in the file PATH */
int pavo_logtest(const char *args)
{
	static char path[256];
	struct pavo_logtest *t;
	u32 seed, threads, count, i;
	struct file *file;
	void *log;
	int ret;

	/* anything else is for only this */
	WRITE_ONCE(pavo_logtest_acked, 0);
	if (sscanf(args, "%255s %u %u %u", path, &seed, &threads, &count) != 4 || !threads || threads > 64)
		return -EINVAL;
	file = filp_open(path, O_RDWR | O_LARGEFILE | O_DIRECT, 0);
	if (IS_ERR(file))
		return PTR_ERR(file);
	t = kcalloc(threads, sizeof(*t), GFP_KERNEL);
	log = t ? pavo_logtest_open(file) : ERR_PTR(-ENOMEM);
	fput(file);
	if (IS_ERR(log)) {
		kfree(t);
		return PTR_ERR(log);
	}
	for (i = 0; i < threads; i++) {
		t[i] = (struct pavo_logtest) { .log = log, .seed = seed, .thread = i, .count = count };
		init_completion(&t[i].done);
		if (IS_ERR(kthread_run(pavo_logtest_thread, &t[i], "pavo-logtest")))
			complete(&t[i].done);
	}
	for (i = 0; i < threads; i++)
		/* and one who appends nothing gives room back: they may all wait for it */
		while (!wait_for_completion_timeout(&t[i].done, msecs_to_jiffies(20)))
			pavo_logtest_checkpoint(log);
	ret = pavo_logtest_close(log);
	kfree(t);
	return ret;
}
#endif


/*
 * /sys/fs/pavofs/mounts: a line for each mount with a RAM layer, MAJOR:MINOR and
 * how often there's been a change to what its table of ignored names is made from.
 * It polls as sysfs's files do: EPOLLPRI, for what's changed since a read. A file in
 * /proc of our own would have pollers wait on what goes with the module.
 *
 * /sys/fs/pavofs/changes: what has changed, the last so many, numbered from 1 for all
 * mounts. A pread(2) at N is of those after the Nth, as many as fit a page, each with
 * a NUL at its end: "NUMBER MAJOR:MINOR PATH", relative to the mount. A path that's a
 * directory's is of all that's in it; none, of everything. If the first isn't N + 1,
 * those between are lost.
 */
struct pavo_touched {
	struct list_head list;
	dev_t dev;
	atomic64_t count;
};
static LIST_HEAD(pavo_mounts);
static DEFINE_MUTEX(pavo_mounts_lock);
static struct kobject *pavo_kobj;

#define PAVO_CHANGES	256
static struct pavo_change {
	dev_t dev;
	char *path;
} pavo_changes[PAVO_CHANGES];
static u64 pavo_changes_nr;
static DEFINE_SPINLOCK(pavo_changes_lock);

static void pavo_told(void)
{
	sysfs_notify(pavo_kobj, NULL, "mounts");
}

struct pavo_touched *rust_pavo_touched_new(dev_t dev)
{
	struct pavo_touched *t = kzalloc(sizeof(*t), GFP_KERNEL);

	if (!t)
		return NULL;
	t->dev = dev;
	mutex_lock(&pavo_mounts_lock);
	list_add_tail(&t->list, &pavo_mounts);
	mutex_unlock(&pavo_mounts_lock);
	pavo_told();
	return t;
}

/* Nobody touches it any more */
void rust_pavo_touched_free(struct pavo_touched *t)
{
	if (!t)
		return;
	mutex_lock(&pavo_mounts_lock);
	list_del(&t->list);
	mutex_unlock(&pavo_mounts_lock);
	kfree(t);
	pavo_told();
}

/* @path, @len of it: NULL is everything */
void rust_pavo_touch(struct pavo_touched *t, const char *path, size_t len)
{
	struct pavo_change *c;
	char *old, *new = NULL;

	if (!t)
		return;
	/* one that wouldn't fit a page, with its number, is everything too */
	if (path && len < PAGE_SIZE - 64)
		new = kmemdup_nul(path, len, GFP_NOFS);
	spin_lock(&pavo_changes_lock);
	c = &pavo_changes[++pavo_changes_nr % PAVO_CHANGES];
	old = c->path;
	c->path = new;
	c->dev = t->dev;
	spin_unlock(&pavo_changes_lock);
	kfree(old);
	atomic64_inc(&t->count);
	pavo_told();
}

static bool pavo_named(struct dentry *d, const char *name, unsigned int len)
{
	bool is;

	spin_lock(&d->d_lock);
	is = d->d_name.len == len && !memcmp(d->d_name.name, name, len);
	spin_unlock(&d->d_lock);
	return is;
}
#define PAVO_NAMED(d, name) pavo_named(d, name, sizeof(name) - 1)

bool rust_pavo_is_git(struct dentry *dentry)
{
	return READ_ONCE(dentry->d_name.len) == 4 && PAVO_NAMED(dentry, ".git");
}

/*
 * Whether @dentry is a .gitignore, or a .git, or one of the files in one that say
 * too: a submodule's and a linked work tree's are further down in another's
 */
bool rust_pavo_makes_rules(struct dentry *dentry)
{
	unsigned int len = READ_ONCE(dentry->d_name.len);
	struct dentry *at, *up;
	bool is;

	/* nearly nothing is */
	if (len != 10 && (len < 4 || len > 7))
		return false;
	if (PAVO_NAMED(dentry, ".gitignore") || rust_pavo_is_git(dentry))
		return true;
	at = dget_parent(dentry);
	if (PAVO_NAMED(dentry, "HEAD")) {
		is = rust_pavo_is_git(at);
		dput(at);
		return is;
	}
	is = PAVO_NAMED(dentry, "index") || PAVO_NAMED(dentry, "config") ||
	     (PAVO_NAMED(dentry, "exclude") && PAVO_NAMED(at, "info"));
	while (is && !IS_ROOT(at) && !rust_pavo_is_git(at)) {
		up = dget_parent(at);
		dput(at);
		at = up;
	}
	is = is && !IS_ROOT(at);
	dput(at);
	return is;
}

/* A page has room for some 200 */
static ssize_t mounts_show(struct kobject *kobj, struct kobj_attribute *attr, char *buf)
{
	struct pavo_touched *t;
	int len = 0;

	mutex_lock(&pavo_mounts_lock);
	list_for_each_entry(t, &pavo_mounts, list)
		len += sysfs_emit_at(buf, len, "%u:%u %lld\n", MAJOR(t->dev), MINOR(t->dev), atomic64_read(&t->count));
	mutex_unlock(&pavo_mounts_lock);
	return len;
}
static struct kobj_attribute pavo_mounts_attr = __ATTR_RO(mounts);

static ssize_t changes_fill(char *buf, loff_t after, size_t size)
{
	size_t len = 0;
	u64 nr;

	spin_lock(&pavo_changes_lock);
	nr = after;
	if (pavo_changes_nr > PAVO_CHANGES && nr < pavo_changes_nr - PAVO_CHANGES)
		nr = pavo_changes_nr - PAVO_CHANGES;
	while (nr < pavo_changes_nr) {
		struct pavo_change *c = &pavo_changes[++nr % PAVO_CHANGES];
		int n = snprintf(buf + len, size - len, "%llu %u:%u %s", nr, MAJOR(c->dev), MINOR(c->dev), c->path ?: "");

		if (n >= size - len)
			break;
		len += n + 1;
	}
	spin_unlock(&pavo_changes_lock);
	return len;
}
static __maybe_unused ssize_t changes_read(struct file *file, struct kobject *kobj,
		const struct bin_attribute *attr, char *buf, loff_t after, size_t size)
{
	return changes_fill(buf, after, size);
}
/* as it was before 6.17: a call through a pointer of another type is one that CFI stops */
static __maybe_unused ssize_t changes_read_old(struct file *file, struct kobject *kobj,
		struct bin_attribute *attr, char *buf, loff_t after, size_t size)
{
	return changes_fill(buf, after, size);
}
static const struct bin_attribute pavo_changes_attr = {
	.attr = { .name = "changes", .mode = 0400 },
	.read = _Generic(((struct bin_attribute *)NULL)->read,
			 typeof(&changes_read): changes_read,
			 typeof(&changes_read_old): changes_read_old),
};

#ifdef CONFIG_BCACHEFS_TESTS
static ssize_t logtest_store(struct kobject *kobj, struct kobj_attribute *attr, const char *buf, size_t len)
{
	int ret = pavo_logtest(buf);

	return ret ? ret : len;
}
static ssize_t logtest_show(struct kobject *kobj, struct kobj_attribute *attr, char *buf)
{
	return sysfs_emit(buf, "%llu\n", READ_ONCE(pavo_logtest_acked));
}
static struct kobj_attribute pavo_logtest_attr = __ATTR(logtest, 0600, logtest_show, logtest_store);
#endif

int rust_pavo_sysfs_make(void)
{
	int ret;

	pavo_kobj = kobject_create_and_add("pavofs", fs_kobj);
	if (!pavo_kobj)
		return -ENOMEM;
	ret = sysfs_create_file(pavo_kobj, &pavo_mounts_attr.attr);
	if (!ret)
		ret = sysfs_create_bin_file(pavo_kobj, &pavo_changes_attr);
#ifdef CONFIG_BCACHEFS_TESTS
	if (!ret)
		ret = sysfs_create_file(pavo_kobj, &pavo_logtest_attr.attr);
#endif
	if (ret) {
		kobject_put(pavo_kobj);
		pavo_kobj = NULL;
	}
	return ret;
}

void rust_pavo_sysfs_remove(void)
{
	kobject_put(pavo_kobj);
	pavo_kobj = NULL;
	for (int i = 0; i < PAVO_CHANGES; i++)
		kfree(pavo_changes[i].path);
}
