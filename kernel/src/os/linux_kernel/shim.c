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
#include <linux/irqflags.h>
#include <linux/jump_label.h>
#include <linux/local_lock.h>
#include <linux/mutex.h>
#include <linux/delay.h>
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
#include <linux/version.h>
#include <crypto/sha2.h>
#include <linux/bvec.h>
#include <linux/magic.h>
#include <linux/oom.h>
#include <linux/poll.h>
#include <linux/proc_fs.h>
#include <linux/seq_file.h>
#include <linux/shmem_fs.h>
#include <linux/shrinker.h>
#include <linux/swap.h>
#include <linux/wait.h>
#include <linux/workqueue.h>
#include <trace/events/lock.h>

#include "shim.h"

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

/*
 * pavo/share.rs's: the worker's lock, and that of the table of contents, in
 * which nothing may be evicted
 */
static DEFINE_MUTEX(pavo_sharing);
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

void rust_pavo_sharing_lock(void)
{
	mutex_lock(&pavo_sharing);
}

void rust_pavo_sharing_unlock(void)
{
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
static bool pavo_no_room = true;
/* jiffies, when it last got on */
static unsigned long pavo_got_on;
/* the worker waits for others: for them not to wait for it */
static bool pavo_waits;
static struct shrinker *pavo_shrinker;

static bool pavo_is_worker(void)
{
	return pavo_worker && current == pavo_worker->task;
}

static bool pavo_short(void)
{
	return si_mem_available() < (long)(totalram_pages() / 64);
}

static unsigned long pavo_shrink_count(struct shrinker *s, struct shrink_control *sc)
{
	return READ_ONCE(pavo_no_room) || !pavo_short() ? 0 : global_node_page_state(NR_SHMEM);
}

static unsigned long pavo_shrink_scan(struct shrinker *s, struct shrink_control *sc)
{
	unsigned long before = global_node_page_state(NR_SHMEM), after;

	kthread_mod_delayed_work(pavo_worker, &pavo_share, 0);
	/* not who may be writing what the worker moves: a filesystem, or the kernel */
	if (!(sc->gfp_mask & __GFP_FS) || (current->flags & PF_KTHREAD))
		return SHRINK_STOP;
	wait_event_killable_timeout(pavo_room, !pavo_short() || READ_ONCE(pavo_no_room) || READ_ONCE(pavo_waits), HZ / 10);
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

	/* short of some kind of memory only: files in RAM aren't why */
	if (READ_ONCE(pavo_no_room) || si_mem_available() > (long)(totalram_pages() / 16))
		return NOTIFY_OK;
	if (!first || time_after(jiffies, last + 5 * HZ))
		first = jiffies;
	kthread_mod_delayed_work(pavo_worker, &pavo_share, 0);
	if (pavo_is_worker())
		schedule_timeout_uninterruptible(HZ / 50);
	else
		wait_event_timeout(pavo_room, atomic_read(&pavo_rooms) != rooms, HZ / 10);
	last = jiffies;
	/* if it doesn't get on, it's not to be waited for for ever */
	if (time_before(jiffies, first + 10 * HZ) || time_before(jiffies, READ_ONCE(pavo_got_on) + 10 * HZ))
		*(unsigned long *)freed += 1;
	return NOTIFY_OK;
}

static struct notifier_block pavo_oom_nb = { .notifier_call = pavo_oom };

/*
 * Whether the caller is the worker, and has to make room out of next to none:
 * then it takes no more than a little at a time.
 */
bool rust_pavo_short(void)
{
	return pavo_is_worker() && pavo_short();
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

/* The worker has made some room, or there's @none to be made */
void rust_pavo_room(bool none)
{
	WRITE_ONCE(pavo_no_room, none);
	atomic_inc(&pavo_rooms);
	wake_up_all(&pavo_room);
}

int rust_pavo_share_start(void)
{
	int ret;

	pavo_worker = kthread_run_worker(0, "pavo");
	if (IS_ERR(pavo_worker)) {
		ret = PTR_ERR(pavo_worker);
		pavo_worker = NULL;
		return ret;
	}
	pavo_shrinker = shrinker_alloc(0, "pavo");
	ret = pavo_shrinker ? register_oom_notifier(&pavo_oom_nb) : -ENOMEM;
	if (ret) {
		shrinker_free(pavo_shrinker);
		kthread_destroy_worker(pavo_worker);
		pavo_worker = NULL;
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
}

void rust_pavo_nap(void)
{
	usleep_range(50, 200);
}

/* What could be had without swapping, and all there is: bytes */
void rust_pavo_memory(u64 *available, u64 *all)
{
	*available = (u64)max(si_mem_available(), 0L) << PAGE_SHIFT;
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

/* The SHA-256 git gives a blob with what's in @file */
int rust_pavo_blob_id(struct file *file, u8 *id)
{
	const size_t max = 128 << 10;
	loff_t pos = 0, size = i_size_read(file_inode(file));
	struct sha256_ctx sha;
	char head[32];
	void *buf = kvmalloc(max, GFP_KERNEL);
	ssize_t n = 0;

	if (!buf)
		return -ENOMEM;
	sha256_init(&sha);
	sha256_update(&sha, head, 1 + scnprintf(head, sizeof(head), "blob %lld", size));
	while (pos < size) {
		n = kernel_read(file, buf, min_t(loff_t, max, size - pos), &pos);
		if (n <= 0)
			break;
		sha256_update(&sha, buf, n);
		cond_resched();
	}
	sha256_final(&sha, id);
	kvfree(buf);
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
 * drop - and says in @rest that one has to go on from there. Returns what it
 * read, or -EFAULT.
 */
ssize_t rust_pavo_read_cached(struct inode *inode, struct kiocb *iocb,
			      struct iov_iter *to, bool *rest)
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

		copied = copy_folio_to_iter(folio, offset, bytes, to);
		folio_put(folio);
		done += copied;
		iocb->ki_pos += copied;
		last_pos = iocb->ki_pos;
		if (copied < bytes) {
			if (!done)
				done = -EFAULT;
			break;
		}
	}
	ra->prev_pos = last_pos;
	return done;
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

/*
 * /proc/fs/pavofs: a line for each mount with a RAM layer, MAJOR:MINOR and how
 * often there's been a change to what its table of ignored names is made from. It
 * polls as /proc/mounts does: EPOLLPRI, once for what's changed since a read.
 */
struct pavo_touched {
	struct list_head list;
	dev_t dev;
	atomic64_t count;
};
static LIST_HEAD(pavo_mounts);
static DEFINE_MUTEX(pavo_mounts_lock);
static DECLARE_WAIT_QUEUE_HEAD(pavo_touches);
static atomic_t pavo_touch_count;

static void pavo_told(void)
{
	atomic_inc(&pavo_touch_count);
	wake_up_interruptible(&pavo_touches);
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

void rust_pavo_touch(struct pavo_touched *t)
{
	if (!t)
		return;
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

/* Whether @dentry is a .gitignore, or one of the files in .git that say too */
bool rust_pavo_makes_rules(struct dentry *dentry)
{
	unsigned int len = READ_ONCE(dentry->d_name.len);
	struct dentry *dir, *up;
	bool is;

	/* nearly nothing is */
	if (len != 10 && len != 5 && len != 6 && len != 7)
		return false;
	if (PAVO_NAMED(dentry, ".gitignore"))
		return true;
	if (!PAVO_NAMED(dentry, "index") && !PAVO_NAMED(dentry, "config") && !PAVO_NAMED(dentry, "exclude"))
		return false;
	dir = dget_parent(dentry);
	up = dget_parent(dir);
	is = PAVO_NAMED(dir, ".git") || (PAVO_NAMED(dir, "info") && PAVO_NAMED(up, ".git"));
	dput(up);
	dput(dir);
	return is;
}

static int pavo_proc_show(struct seq_file *m, void *v)
{
	struct pavo_touched *t;

	mutex_lock(&pavo_mounts_lock);
	list_for_each_entry(t, &pavo_mounts, list)
		seq_printf(m, "%u:%u %lld\n", MAJOR(t->dev), MINOR(t->dev), atomic64_read(&t->count));
	mutex_unlock(&pavo_mounts_lock);
	return 0;
}

static int pavo_proc_open(struct inode *inode, struct file *file)
{
	int ret = single_open(file, pavo_proc_show, NULL);

	if (!ret)
		((struct seq_file *)file->private_data)->poll_event = atomic_read(&pavo_touch_count);
	return ret;
}

static __poll_t pavo_proc_poll(struct file *file, poll_table *wait)
{
	struct seq_file *m = file->private_data;
	int now;

	poll_wait(file, &pavo_touches, wait);
	now = atomic_read(&pavo_touch_count);
	if (m->poll_event == now)
		return EPOLLIN | EPOLLRDNORM;
	m->poll_event = now;
	return EPOLLIN | EPOLLRDNORM | EPOLLERR | EPOLLPRI;
}

static const struct proc_ops pavo_proc_ops = {
	.proc_open	= pavo_proc_open,
	.proc_read	= seq_read,
	.proc_lseek	= seq_lseek,
	.proc_poll	= pavo_proc_poll,
	.proc_release	= single_release,
};

int rust_pavo_proc_make(void)
{
	return proc_create("fs/pavofs", 0444, NULL, &pavo_proc_ops) ? 0 : -ENOMEM;
}

void rust_pavo_proc_remove(void)
{
	remove_proc_entry("fs/pavofs", NULL);
}
