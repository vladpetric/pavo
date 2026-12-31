/* SPDX-License-Identifier: GPL-2.0 */
#ifndef _BCACHEFS_OS_LINUX_KERNEL_SHIM_H
#define _BCACHEFS_OS_LINUX_KERNEL_SHIM_H

/* shim.c's: the kernel's macros and inlines, for the kernel port's Rust */

#include <linux/blkdev.h>
#include <linux/debugfs.h>
#include <linux/gfp.h>
#include <linux/local_lock.h>
#include <linux/mutex.h>
#include <linux/percpu-rwsem.h>
#include <linux/rwsem.h>
#include <linux/spinlock.h>
#include <linux/srcu.h>
#include <linux/workqueue.h>

struct lockdep_map;
void rust_mutex_assert_held(struct mutex *lock);
void rust_spin_lock_assert_held(spinlock_t *lock);
void rust_raw_spin_lock_assert_held(raw_spinlock_t *lock);
void rust_rwsem_assert_held(struct rw_semaphore *sem);
void rust_rwsem_assert_held_write(struct rw_semaphore *sem);
void rust_percpu_rwsem_assert_held(struct percpu_rw_semaphore *sem);
void rust_percpu_rwsem_assert_held_write(struct percpu_rw_semaphore *sem);
void rust_lockdep_set_notrack_class(struct lockdep_map *map);

#ifdef CONFIG_DEBUG_LOCK_ALLOC
void rust_lockdep_init_map(void *map, const char *name, void *key);
void rust_lock_acquire(void *map, int trylock, int read, unsigned long ip);
void rust_lock_release(void *map, unsigned long ip);
void rust_lock_contended(void *map, unsigned long ip);
void rust_lock_acquired(void *map, unsigned long ip);
void rust_debug_check_no_locks_freed(const void *p, unsigned long len);
#endif

void rust_spin_lock_init(spinlock_t *lock, const char *name, void *key);
unsigned long rust_spin_lock_irqsave(spinlock_t *lock);
unsigned long rust_spin_lock_irqsave_nested(spinlock_t *lock, unsigned subclass);
void rust_spin_unlock_irqrestore(spinlock_t *lock, unsigned long flags);

void rust_raw_spin_lock_init(raw_spinlock_t *lock, const char *name, void *key);
void rust_raw_spin_lock(raw_spinlock_t *lock);
void rust_raw_spin_unlock(raw_spinlock_t *lock);

void rust_init_rwsem(struct rw_semaphore *sem, const char *name, void *key);

void rust_mutex_init(struct mutex *lock, const char *name, void *key);

int rust_percpu_init_rwsem(struct percpu_rw_semaphore *sem, const char *name, void *key);
void rust_percpu_free_rwsem(struct percpu_rw_semaphore *sem);
void rust_percpu_down_read(struct percpu_rw_semaphore *sem);
void rust_percpu_up_read(struct percpu_rw_semaphore *sem);
void rust_percpu_down_write(struct percpu_rw_semaphore *sem);
void rust_percpu_up_write(struct percpu_rw_semaphore *sem);

void rust_trace_contention_begin(const void *lock, unsigned int flags);
void rust_trace_contention_end(const void *lock, int ret);

void rust_local_lock_init(local_lock_t *lock);
unsigned long rust_local_lock_irqsave(local_lock_t *pcp);
void rust_local_unlock_irqrestore(local_lock_t *pcp, unsigned long flags);
unsigned long rust_local_irq_save(void);
void rust_local_irq_restore(unsigned long flags);

void bch2_this_cpu_add_u32(u32 *pcp, u32 val);
void bch2_this_cpu_add_u64(u64 *pcp, u64 val);
u32 bch2_this_cpu_cmpxchg_u32(u32 *pcp, u32 old, u32 new);
u64 bch2_this_cpu_cmpxchg_u64(u64 *pcp, u64 old, u64 new);
int bch2_this_cpu_cmpxchg_double(u64 *pcp, u64 old_lo, u64 old_hi, u64 new_lo, u64 new_hi);
void *bch2_this_cpu_ptr(void *pcp);
void *bch2_per_cpu_ptr(void *pcp, unsigned cpu);
void bch2_preempt_disable(void);
void bch2_preempt_enable(void);
void bch2_preempt_schedule(void);
void bch2_migrate_disable(void);
void bch2_migrate_enable(void);
unsigned bch2_raw_smp_processor_id(void);
int bch2_task_pid(struct task_struct *task);
void bch2_set_current_wake_cpu(int cpu);
unsigned bch2_num_online_cpus(void);
bool bch2_fatal_signal_pending(void);
bool bch2_bdev_rot(struct block_device *bdev);
struct workqueue_struct *bch2_alloc_workqueue(const char *name, unsigned flags, int max_active);
void bch2_set_worker_desc(const char *desc);
struct task_struct *bch2_kthread_create(int (*fn)(void *), void *data, const char *name);
struct task_struct *bch2_current(void);
bool bch2_signal_pending_state(unsigned int state);
void bch2_set_current_state(unsigned int state);
void bch2_set_current_state_running(void);

void rust_kvfree_rcu(void *p, struct rcu_head *head);
void rust_kfree_rcu_mightsleep(void *p);
void *rust_bio_pages_alloc(size_t size, gfp_t gfp);
void rust_bio_pages_free(void *p, size_t size);

int rust_pavo_read_lock(void);
void rust_pavo_read_unlock(int idx);
void rust_pavo_synchronize(void);
unsigned long rust_pavo_readers_now(void);
bool rust_pavo_readers_gone(unsigned long now);
void rust_call_on_worker(void (*fn)(void *), void *arg);
ssize_t rust_pavo_read_cached(struct inode *inode, struct kiocb *iocb,
			      struct iov_iter *to, bool *rest, bool *fault);
bool rust_pavo_fault_in(struct inode *inode, struct kiocb *iocb,
			struct iov_iter *to);

void rust_pavo_sharing_lock(void);
void rust_pavo_sharing_unlock(void);
unsigned int rust_pavo_objects_lock(void);
void rust_pavo_objects_unlock(unsigned int flags);
void rust_pavo_share_later(void (*fn)(void), unsigned int ms);
void rust_pavo_share_now(void (*fn)(void));
int rust_pavo_share_start(void);
void rust_pavo_share_stop(void);
void rust_pavo_room(bool none);
void rust_pavo_hands(void (*fn)(void *), void *arg, unsigned int most);
bool rust_pavo_killed(void);
struct pavo_writer;
struct pavo_writer *rust_pavo_writer_new(struct super_block *sb);
void rust_pavo_writer_go(struct pavo_writer *w);
void rust_pavo_writer_free(struct pavo_writer *w);
bool rust_pavo_wanted(void);
bool rust_pavo_no_room(void);
int rust_pavo_make_way(void);
bool rust_pavo_others_make_way(void);
void rust_pavo_got_on(void);
void rust_pavo_still_looks(void);
bool rust_pavo_low(void);
bool rust_pavo_behind(u64 bytes);
void rust_pavo_first(bool first);
void rust_pavo_spare(void);
void rust_pavo_looks(void);
void rust_pavo_mounted(bool any);
void rust_pavo_leaves(bool leaves);
void rust_pavo_free_pages(struct inode *inode);
void rust_pavo_waits(bool waits);
ssize_t rust_pavo_read_file(const char *name, void **buf, size_t max);
void rust_inode_lock_parent(struct inode *dir);
void rust_d_exchange(struct dentry *a, struct dentry *b);
#ifdef PAVO_NO_MOUNT_LONGTERM
struct vfsmount *rust_pavo_tmpfs(const char *size);
#endif
void rust_inode_lock_removed(struct inode *dir);
struct pavo_touched;
struct pavo_touched *rust_pavo_touched_new(dev_t dev);
void rust_pavo_touched_free(struct pavo_touched *t);
void rust_pavo_touch(struct pavo_touched *t, const char *path, size_t len);
bool rust_pavo_is_git(struct dentry *dentry);
bool rust_pavo_makes_rules(struct dentry *dentry);
int rust_pavo_sysfs_make(void);
void rust_pavo_sysfs_remove(void);
ssize_t rust_pavo_copy_direct(struct file *old, struct file *new, loff_t pos, size_t len);
int rust_pavo_flush(struct file *file, loff_t pos, size_t len);
void rust_pavo_nap(void);
int rust_pavo_mapping(struct file *real, struct vm_area_struct *vma);
void rust_pavo_ram_mapping(struct vm_area_struct *vma);
bool rust_pavo_mapped(struct address_space *mapping, bool to_write);
void rust_pavo_mapping_exit(void);
void rust_pavo_memory(u64 *available, u64 *usable, u64 *all);
void rust_inode_has_no_xattr(struct inode *inode);
void rust_mark_inode_dirty(struct inode *inode);
u64 rust_ms(void);
bool rust_open_for_write(struct inode *inode);
bool rust_vma_shared(struct vm_area_struct *vma);
int rust_pavo_blob_id(struct file *file, u8 *id);
ssize_t rust_pavo_read_object(struct file *file, struct kiocb *iocb,
			      struct iov_iter *to);
ssize_t rust_pavo_splice_object(struct file *file, loff_t *pos,
				struct pipe_inode_info *pipe, size_t len,
				unsigned int flags);
void rust_make_linkable(struct inode *inode);
void rust_d_add_negative(struct dentry *dir, const struct qstr *name);

void rust_pavo_store_lock(void);
void rust_pavo_store_unlock(void);
#ifdef CONFIG_SMP
bool bch2_owner_on_cpu(struct task_struct *owner);
bool bch2_rt_or_dl_task_current(void);
#endif

void bch2_rust_warn(const char *file, unsigned line);
void bch2_cond_resched(void);
bool bch2_capable(int cap);

struct static_key_false;
bool bch2_static_branch_unlikely(struct static_key_false *key);

#endif /* _BCACHEFS_OS_LINUX_KERNEL_SHIM_H */

/* pavo/queue.rs's */
u32 rust_pavo_random(void);
u64 rust_pavo_ino(struct inode *inode, struct timespec64 *btime);
u64 rust_pavo_cached_ino(struct dentry *dir, const char *name, unsigned int len);
int rust_pavo_keep_ino(struct dentry *dentry, u64 ino, struct timespec64 btime);
bool rust_pavo_at_once(struct inode *dir);
void rust_pavo_set_times(struct inode *inode, struct timespec64 mtime, struct timespec64 ctime);
void rust_pavo_changed(struct inode *inode, bool dir);
struct pavo_queue;
struct pavo_queue *rust_pavo_queue_start(void (*apply)(void *arg), void *arg);
void rust_pavo_queue_stop(struct pavo_queue *q);
void rust_pavo_queue_pushed(struct pavo_queue *q);
void rust_pavo_queue_drain(struct pavo_queue *q);
void rust_pavo_queue_lag(struct pavo_queue *q, unsigned int ms);
bool rust_pavo_unlisted(struct inode *dir, void (*f)(void *arg), void *arg);
bool rust_pavo_queue_stops(struct pavo_queue *q);
bool rust_pavo_queue_hurried(struct pavo_queue *q);
bool rust_pavo_queue_empty(struct pavo_queue *q);

/* The log: pavo/log.rs's */
struct pavo_log;
typedef void (*pavo_pad_fn)(void *buf, u32 len, u64 lsn, u64 stamp);
struct pavo_log *rust_pavo_log_start(struct file *file, u64 capacity, u64 start, u64 stamp, pavo_pad_fn pad);
void rust_pavo_log_stop(struct pavo_log *l);
void *rust_pavo_log_reserve(struct pavo_log *l, u32 len, u64 *lsn);
void rust_pavo_log_commit(struct pavo_log *l, u32 len);
int rust_pavo_log_wait(struct pavo_log *l, u64 lsn);
u64 rust_pavo_log_durable(struct pavo_log *l);
void rust_pavo_log_tail(struct pavo_log *l, u64 lsn);
int rust_pavo_log_block(struct file *file, u64 pos, void *page, bool write);
u32 rust_crc32c(const void *buf, size_t len);
void *rust_vzalloc(size_t len);
void rust_get_file(struct file *file);
int pavo_logtest(const char *args);
/* pavo/log_test.rs's, if there are tests */
extern u64 pavo_logtest_acked;
void *pavo_logtest_open(struct file *file);
void pavo_logtest_append(void *log, u32 seed, u32 thread, u32 count, u64 *acked);
void pavo_logtest_checkpoint(void *log);
int pavo_logtest_close(void *log);
