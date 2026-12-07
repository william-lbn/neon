/*-------------------------------------------------------------------------
 *
 * file_cache.c
 *
 *
 * Portions Copyright (c) 1996-2021, PostgreSQL Global Development Group
 * Portions Copyright (c) 1994, Regents of the University of California
 *
 *-------------------------------------------------------------------------
 */

#include "postgres.h"

#include <sys/file.h>
#include <sys/stat.h>
#include <unistd.h>
#include <fcntl.h>

#include "neon_pgversioncompat.h"

#include "access/parallel.h"
#include "access/xlog.h"
#include "funcapi.h"
#include "lib/stringinfo.h"
#include "miscadmin.h"
#include "common/hashfn.h"
#include "common/cryptohash.h"
#include "access/detoast.h"
#include "utils/json.h"
#include <signal.h>
#include "lfc_prewarm_envelope.h"
#include "pgstat.h"
#include "port/pg_bitutils.h"
#include "port/pg_iovec.h"
#include "postmaster/bgworker.h"
#include "postmaster/interrupt.h"
#include RELFILEINFO_HDR
#include "storage/buf_internals.h"
#include "storage/fd.h"
#include "storage/ipc.h"
#include "storage/latch.h"
#include "storage/lwlock.h"
#include "storage/pg_shmem.h"
#include "storage/procarray.h"
#include "storage/procsignal.h"
#include "tcop/tcopprot.h"
#include "utils/builtins.h"
#include "utils/dynahash.h"
#include "utils/guc.h"
#include "utils/jsonb.h"
#include "utils/memutils.h"
#include "utils/resowner.h"
#include "utils/timestamp.h"

#if PG_VERSION_NUM >= 150000
#include "access/xlogrecovery.h"
#endif

#if PG_VERSION_NUM >= 170000
#include "utils/injection_point.h"
#else
#define INJECTION_POINT(name) ((void) 0)
#endif

#include "hll.h"
#include "bitmap.h"
#include "file_cache.h"
#include "lfc_allocation.h"
#if defined(__has_include)
#if __has_include("storage/dynamic_shared_buffers.h")
#include "storage/dynamic_shared_buffers.h"
#endif
#endif
#include "utils/datetime.h"
#include "lfc_descriptor_tracker.h"
#include "lfc_access_tracker.h"
#include "lfc_prewarm_rate.h"
#include "lfc_prewarm_task.h"
#include "lfc_prewarm_task_auth.h"
#include "neon.h"
#include "neon_lwlsncache.h"
#include "neon_perf_counters.h"
#include "neon_utils.h"
#include "pagestore_client.h"
#include "communicator.h"

#include "communicator/communicator_bindings.h"

#define CriticalAssert(cond) do if (!(cond)) elog(PANIC, "LFC: assertion %s failed at %s:%d: ", #cond, __FILE__, __LINE__); while (0)

/*
 * Local file cache is used to temporary store relations pages in local file system.
 * All blocks of all relations are stored inside one file and addressed using shared hash map.
 * Currently LRU eviction policy based on L2 list is used as replacement algorithm.
 * As far as manipulation of L2-list requires global critical section, we are not using partitioned hash.
 * Also we are using exclusive lock even for read operation because LRU requires relinking element in L2 list.
 * If this lock become a bottleneck, we can consider other eviction strategies, for example clock algorithm.
 *
 * Cache is always reconstructed at node startup, so we do not need to save mapping somewhere and worry about
 * its consistency.

 *
 * ## Holes
 *
 * The LFC can be resized on the fly, up to a maximum size that's determined
 * at server startup (neon.max_file_cache_size). After server startup, we
 * expand the underlying file when needed, until it reaches the soft limit
 * (neon.file_cache_size_limit). If the soft limit is later reduced, we shrink
 * the LFC by punching holes in the underlying file with a
 * fallocate(FALLOC_FL_PUNCH_HOLE) call. The nominal size of the file doesn't
 * shrink, but the disk space it uses does.
 *
 * Each hole is tracked by a dummy FileCacheEntry, which are kept in the
 * 'holes' linked list. They are entered into the chunk hash table, with a
 * special key where the blockNumber is used to store the 'offset' of the
 * hole, and all other fields are zero. Holes are never looked up in the hash
 * table, we only enter them there to have a FileCacheEntry that we can keep
 * in the linked list. If the soft limit is raised again, we reuse the holes
 * before extending the nominal size of the file.
 */

/* Local file storage allocation chunk.
 * Should be power of two. Using larger than page chunks can
 * 1. Reduce hash-map memory footprint: 8TB database contains billion pages
 *    and size of hash entry is 40 bytes, so we need 40Gb just for hash map.
 *    1Mb chunks can reduce hash map size to 320Mb.
 * 2. Improve access locality, subsequent pages will be allocated together improving seqscan speed
 */
#define MAX_BLOCKS_PER_CHUNK_LOG  7 /* 1Mb chunk */
#define MAX_BLOCKS_PER_CHUNK	  (1 << MAX_BLOCKS_PER_CHUNK_LOG)

#ifndef NEON_LFC_PREWARM_LIBRARY
#define NEON_LFC_PREWARM_LIBRARY "neon"
#endif

#define MB					((uint64)1024*1024)

#define SIZE_MB_TO_CHUNKS(size) ((uint32)((size) * MB / BLCKSZ >> lfc_chunk_size_log))
#define BLOCK_TO_CHUNK_OFF(blkno) ((blkno) & (lfc_blocks_per_chunk-1))

/*
 * Blocks are read or written to LFC file outside LFC critical section.
 * To synchronize access to such block, writer set state of such block to PENDING.
 * If some other backend (read or writer) see PENDING status, it change it to REQUESTED and start
 * waiting until status is changed on conditional variable.
 * When writer completes is operation, it checks if status is REQUESTED and if so, broadcast conditional variable,
 * waking up all backend waiting for access to this block.
 */
typedef enum FileCacheBlockState
{
	UNAVAILABLE, /* block is not present in cache */
	AVAILABLE,   /* block can be used */
	PENDING,     /* block is loaded */
	REQUESTED    /* some other backend is waiting for block to be loaded */
} FileCacheBlockState;


typedef struct FileCacheEntry
{
	BufferTag	key;
	uint32		hash;
	uint32		offset;
	uint32		access_count;
	dlist_node	list_node;		/* LRU/holes list node */
	uint32		state[FLEXIBLE_ARRAY_MEMBER]; /* two bits per block */
} FileCacheEntry;

#define FILE_CACHE_ENRTY_SIZE MAXALIGN(offsetof(FileCacheEntry, state) + (lfc_blocks_per_chunk*2+31)/32*4)
#define GET_STATE(entry, i) (((entry)->state[(i) / 16] >> ((i) % 16 * 2)) & 3)
#define SET_STATE(entry, i, new_state) (entry)->state[(i) / 16] = ((entry)->state[(i) / 16] & ~(3 << ((i) % 16 * 2))) | ((new_state) << ((i) % 16 * 2))

#define N_COND_VARS 	64
#define CV_WAIT_TIMEOUT	10

#define MAX_PREWARM_WORKERS 8

typedef struct PrewarmWorkerState
{
	uint32		prewarmed_pages;
	uint32		skipped_pages;
	/* Independent of completed, which error cleanup also sets. */
	uint32		confirmed_reads;
	bool		readback_sealed;
	TimestampTz completed;
} PrewarmWorkerState;

/* 原注册记录携带值副本，不从后继共享任务借 DSM、分区或缓存身份。 */
typedef struct LfcPrewarmWorkerArguments
{
	uint32 version;
	uint32 worker_id;
	uint32 workers;
	uint32 entries;
	uint32 batch;
	dsm_handle manifest;
	uint64 sequence;
	uint64 cache_generation;
	uint32 communicator_slots;
	uint32 provider_bytes;
} LfcPrewarmWorkerArguments;
StaticAssertDecl(sizeof(LfcPrewarmWorkerArguments) <= BGW_EXTRALEN,
				 "original prewarm worker arguments exceed PG bound");

/*
 * 此处只保留原执行器的有限观察，不持有额外文件引用，也不是降限回执。
 * generation 只在关闭时改变，故单独记录目标执行序列以识别非零缩小。
 * 最后事件允许覆盖；使用者丢失原序列时必须保留未知，不能套用新事件。
 */
typedef enum LfcReclaimTrigger
{
	LFC_RECLAIM_NONE,
	LFC_RECLAIM_LIMIT,
	LFC_RECLAIM_READ,
	LFC_RECLAIM_WRITE,
	LFC_RECLAIM_OPEN,
	LFC_RECLAIM_ABORT
} LfcReclaimTrigger;

typedef enum LfcReclaimFailure
{
	LFC_RECLAIM_FAILURE_NONE,
	LFC_RECLAIM_FAILURE_UNSUPPORTED,
	LFC_RECLAIM_FAILURE_PERMISSION,
	LFC_RECLAIM_FAILURE_IO,
	LFC_RECLAIM_FAILURE_SPACE,
	LFC_RECLAIM_FAILURE_OTHER
} LfcReclaimFailure;

typedef struct LfcFileObservation
{
	bool		available;
	LfcReclaimFailure failure;
	uint64		device;
	uint64		inode;
	uint64		links;
	uint64		size;
	uint64		allocated_bytes;
} LfcFileObservation;

typedef struct LfcReclaimObservation
{
	bool		available;
	LfcReclaimTrigger trigger;
	uint64		sequence;
	uint64		generation_before;
	uint64		generation_after;
	uint64		original_file_generation;
	uint64		target_bytes;
	uint32		pinned_before;
	uint64		punch_attempts;
	uint64		punch_failures;
	LfcReclaimFailure punch_failure;
	int			unlink_status; /* 0 未尝试，1 成功，2 失败 */
	int			recreate_status;
	LfcReclaimFailure unlink_failure;
	LfcReclaimFailure recreate_failure;
	LfcFileObservation original_file;
	LfcFileObservation original_file_after;
} LfcReclaimObservation;

typedef struct FileCacheControl
{
	uint64		generation;		/* generation is needed to handle correct hash
								 * reenabling */
	uint32		size;			/* size of cache file in chunks */
	uint32		used;			/* number of used chunks */
	uint32		used_pages;		/* number of used pages */
	uint32		pinned;			/* number of pinned chunks */
	uint32		limit;			/* shared copy of lfc_size_limit */
	pid_t prewarm_heavy_owner;
	uint64 prewarm_deadline_us;
	uint64		hits;
	uint64		misses;
	uint64		writes;			/* number of writes issued */
	uint64		time_read;		/* time spent reading (us) */
	uint64		time_write;		/* time spent writing (us) */
	uint64		resizes;        /* number of LFC resizes   */
	uint64		evicted_pages;	/* number of evicted pages */
	/* 原 lfc_lock 保护；序列耗尽后观察永久不可用，绝不回绕或复用旧号。 */
	uint64		reclaim_sequence;
	bool		reclaim_exhausted;
	LfcReclaimObservation reclaim;
	LfcAllocationState allocation;
	LfcDescriptorTracker descriptors;
	LfcAccessTracker accesses;
	dlist_head	lru;			/* double linked list for LRU replacement
								 * algorithm */
	dlist_head  holes;          /* double linked list of punched holes */

	ConditionVariable cv[N_COND_VARS]; /* turnstile of condition variables */

	/*
	 * Estimation of working set size.
	 *
	 * This is not guarded by the lock. No locking is needed because all the
	 * writes to the "registers" are simple 64-bit stores, to update a
	 * timestamp. We assume that:
	 *
	 * - 64-bit stores are atomic. We could enforce that by using
	 *   pg_atomic_uint64 instead of TimestampTz as the datatype in hll.h, but
	 *   for now we just rely on it implicitly.
	 *
	 * - Even if they're not, and there is a race between two stores, it
	 *   doesn't matter much which one wins because they're both updating the
	 *   register with the current timestamp. Or you have a race between
	 *   resetting the register and updating it, in which case it also doesn't
	 *   matter much which one wins.
	 *
	 * - If they're not atomic, you might get an occasional "torn write" if
	 *   you're really unlucky, but we tolerate that too. It just means that
	 *   the estimate will be a little off, until the register is updated
	 *   again.
	 */
	HyperLogLogState wss_estimation;

	/* Prewarmer state */
	PrewarmWorkerState prewarm_workers[MAX_PREWARM_WORKERS];
	size_t n_prewarm_workers;
	size_t n_prewarm_entries;
	size_t total_prewarm_pages;
	size_t prewarm_batch;
	uint64 prewarm_rate_bytes;
	uint64 prewarm_next_request_us;
	bool   prewarm_active;
	bool   prewarm_canceled;
	dsm_handle prewarm_lfc_state_handle;
	uint64 prewarm_cache_generation;
	LfcPrewarmIdentity prewarm_identity;
	uint8 prewarm_task_key[LFC_TASK_KEY_BYTES];
	bool prewarm_task_key_available;
	uint8 prewarm_guard_key[LFC_TASK_KEY_BYTES];
	bool prewarm_guard_key_available;
} FileCacheControl;

#define FILE_CACHE_STATE_MAGIC 0xfcfcfcfc

#define FILE_CACHE_STATE_BITMAP(fcs)	((uint8*)&(fcs)->chunks[(fcs)->n_chunks])
#define FILE_CACHE_STATE_SIZE_FOR_CHUNKS(n_chunks)	(sizeof(FileCacheState) + (n_chunks)*sizeof(BufferTag) + (((n_chunks) * lfc_blocks_per_chunk)+7)/8)

static HTAB *lfc_hash;
static int	lfc_desc = -1;
static bool lfc_exit_registered;
static LWLockId lfc_lock;
static int	lfc_max_size;
static int	lfc_size_limit;
static int	lfc_prewarm_limit;
static int	lfc_prewarm_batch;
static int lfc_prewarm_rate_kb;
static LfcPrewarmEnvelope lfc_static_envelope;
static bool lfc_cache_allocation_control;

/* 只在preload读取一次。后继GUC/环境写入不能修改出生预算。 */
static bool
lfc_envelope_decimal(const char **input, uint64 *value, bool last)
{
    const char *p = *input;
    uint64 n = 0;
    if (*p < '0' || *p > '9' || (*p == '0' && p[1] >= '0' && p[1] <= '9'))
        return false;
    do
    {
        unsigned int d = *p - '0';
        if (n > (PG_UINT64_MAX - d) / 10)
            return false;
        n = n * 10 + d;
        p++;
    } while (*p >= '0' && *p <= '9');
    if ((last && *p != '\0') || (!last && *p != ':'))
        return false;
    *input = last ? p : p + 1;
    *value = n;
    return true;
}

static void
lfc_envelope_init(void)
{
    const char *wire = getenv("NEON_DSGA_PREWARM_ENVELOPE_V1");
    const char *source = getenv("NEON_DSGA_PREWARM_SOURCE_V1");
    const char *control = getenv("NEON_DSGA_CACHE_ALLOCATION_CONTROL_V1");
    uint64 v[11];
    const char *p;
    unsigned char digest[32];
    char hex[65];
    pg_cryptohash_ctx *ctx;
    int i, j;

    if (control != NULL)
    {
        if (strcmp(control, "enabled-v1") != 0)
            elog(FATAL, "invalid original cache allocation control profile");
        lfc_cache_allocation_control = true;
    }
    if (wire == NULL && source == NULL)
        return; /* legacy absence保留，不能回填数字。 */
    if (wire == NULL || source == NULL || strlen(wire) > 512 ||
        strlen(source) != 3 + 4 * 64 + 3 || strncmp(wire, "v1:", 3) != 0 ||
        strncmp(source, "v1:", 3) != 0)
        elog(FATAL, "invalid original prewarm envelope source");
    p = wire + 3;
    for (i = 0; i < 11; i++)
        if (!lfc_envelope_decimal(&p, &v[i], i == 10))
            elog(FATAL, "noncanonical original prewarm envelope");
    if (v[0] > 1)
        elog(FATAL, "invalid original prewarm enabled value");
    for (i = 1; i < 11; i++)
        if ((!v[0] && v[i] != 0) || (v[0] && v[i] == 0) ||
            (i >= 6 && v[i] > PG_UINT32_MAX))
            elog(FATAL, "invalid original prewarm static limit");
    p = source + 3;
    for (i = 0; i < 4; i++)
    {
        bool nonzero = false;
        for (j = 0; j < 64; j++)
        {
            char c = *p++;
            if (!((c >= '0' && c <= '9') || (c >= 'a' && c <= 'f')))
                elog(FATAL, "invalid original prewarm source digest");
            lfc_static_envelope.source[i][j] = c;
            nonzero |= c != '0';
        }
        if (!nonzero || (i < 3 && *p++ != ':') || (i == 3 && *p != '\0'))
            elog(FATAL, "invalid original prewarm source reference");
    }
    ctx = pg_cryptohash_create(PG_SHA256);
    if (ctx == NULL || pg_cryptohash_init(ctx) < 0 ||
        pg_cryptohash_update(ctx, (const uint8 *) wire, strlen(wire)) < 0 ||
        pg_cryptohash_final(ctx, digest, sizeof(digest)) < 0)
        elog(FATAL, "could not authenticate original prewarm wire");
    pg_cryptohash_free(ctx);
    for (i = 0; i < 32; i++)
        snprintf(hex + i * 2, 3, "%02x", digest[i]);
    if (strcmp(hex, lfc_static_envelope.source[3]) != 0)
        elog(FATAL, "original prewarm envelope wire digest differs");
    lfc_static_envelope.present = true;
    lfc_static_envelope.enabled = v[0] != 0;
    lfc_static_envelope.pg_private_reserve_bytes = v[1];
    lfc_static_envelope.compute_outside_reserve_bytes = v[2];
    lfc_static_envelope.metadata_decoded_max_bytes = v[3];
    lfc_static_envelope.metadata_encoded_max_bytes = v[4];
    lfc_static_envelope.decompress_window_max_bytes = v[5];
    lfc_static_envelope.workers_max = (uint32) v[6];
    lfc_static_envelope.batch_pages_max = (uint32) v[7];
    lfc_static_envelope.requests_per_second_max = (uint32) v[8];
    lfc_static_envelope.task_pages_max = (uint32) v[9];
    lfc_static_envelope.task_lifetime_ms_max = (uint32) v[10];
}

static uint64 lfc_prewarm_now_us(void);
static bool lfc_prewarm_export_static_ready(void);

static bool lfc_prewarm_heavy_available_locked(void);

static int	lfc_chunk_size_log = MAX_BLOCKS_PER_CHUNK_LOG;
static int	lfc_blocks_per_chunk = MAX_BLOCKS_PER_CHUNK;
static char *lfc_path;
static uint64 lfc_generation;
static FileCacheControl *lfc_ctl;
static bool lfc_do_prewarm;

#define LFC_ENABLED() (lfc_ctl->limit != 0)

/* 只记录原 ResourceOwner 的同步持有量，不增加文件引用或第二个执行队列。
 * 中断回调可能递归预取；有任一旧 pin 时禁止换代复用进程内的 fd。
 * 槽位耗尽仅跳过可选缓存，不动态扩张后端内存。 */
#define LFC_ACCESS_OWNER_SLOTS 32
typedef struct LfcAccessOwner
{
	ResourceOwner owner;
	uint64 operations;
	uint64 io_scopes;
} LfcAccessOwner;
static LfcAccessOwner lfc_access_owners[LFC_ACCESS_OWNER_SLOTS];
static uint64 lfc_local_operations;
static process_interrupts_callback_t lfc_previous_interrupts;

static void lfc_switch_off(void);
static void lfc_close_file(void);
static void lfc_register_exit_cleanup(void);
static void lfc_release_accesses(ResourceReleasePhase phase, bool isCommit,
								 bool isTopLevel, void *arg);

static LfcAccessOwner *
lfc_access_owner(bool create)
{
	LfcAccessOwner *empty = NULL;

	for (int i = 0; i < LFC_ACCESS_OWNER_SLOTS; i++)
	{
		LfcAccessOwner *slot = &lfc_access_owners[i];

		if (slot->owner == CurrentResourceOwner && slot->owner != NULL)
			return slot;
		if (slot->operations == 0 && slot->io_scopes == 0 && empty == NULL)
			empty = slot;
	}
	if (create && empty != NULL && CurrentResourceOwner != NULL)
	{
		empty->owner = CurrentResourceOwner;
		return empty;
	}
	return NULL;
}

static bool
lfc_prepare_access(void)
{
	/* 回调注册可能分配内存，必须先于持锁、pin 或 I/O。 */
	lfc_register_exit_cleanup();
	return lfc_access_owner(true) != NULL;
}

static void
lfc_begin_access(void)
{
	LfcAccessOwner *owner = lfc_access_owner(true);

	Assert(LWLockHeldByMeInMode(lfc_lock, LW_EXCLUSIVE));
	Assert(owner != NULL);
	lfc_access_count_add(&lfc_ctl->accesses.operations, &lfc_ctl->accesses.uncertain);
	lfc_access_count_add(&owner->operations, &lfc_ctl->accesses.uncertain);
	lfc_access_count_add(&lfc_local_operations, &lfc_ctl->accesses.uncertain);
}

static void
lfc_begin_io(void)
{
	LfcAccessOwner *owner = lfc_access_owner(false);

	Assert(LWLockHeldByMeInMode(lfc_lock, LW_EXCLUSIVE));
	Assert(owner != NULL && owner->operations > owner->io_scopes);
	lfc_access_count_add(&lfc_ctl->accesses.io_scopes, &lfc_ctl->accesses.uncertain);
	lfc_access_count_add(&owner->io_scopes, &lfc_ctl->accesses.uncertain);
}

static void
lfc_end_access(bool io)
{
	LfcAccessOwner *owner = lfc_access_owner(false);

	Assert(LWLockHeldByMeInMode(lfc_lock, LW_EXCLUSIVE));
	Assert(owner != NULL);
	if (io)
	{
		lfc_access_count_remove(&lfc_ctl->accesses.io_scopes, 1, &lfc_ctl->accesses.uncertain);
		lfc_access_count_remove(&owner->io_scopes, 1, &lfc_ctl->accesses.uncertain);
	}
	lfc_access_count_remove(&lfc_ctl->accesses.operations, 1, &lfc_ctl->accesses.uncertain);
	lfc_access_count_remove(&owner->operations, 1, &lfc_ctl->accesses.uncertain);
	lfc_access_count_remove(&lfc_local_operations, 1, &lfc_ctl->accesses.uncertain);
	if (lfc_local_operations == 0 &&
		(!LFC_ENABLED() || lfc_generation != lfc_ctl->generation))
		lfc_close_file();
}

static bool
lfc_process_interrupts(void)
{
	/* 不能关闭 CV 等待者/递归预取仍使用的 fd，也不能递归取得原锁。 */
	if (lfc_ctl != NULL && lfc_desc >= 0 && lfc_local_operations == 0 &&
		!LWLockHeldByMe(lfc_lock))
	{
		LWLockAcquire(lfc_lock, LW_EXCLUSIVE);
		if (!LFC_ENABLED() || lfc_generation != lfc_ctl->generation)
			lfc_close_file();
		LWLockRelease(lfc_lock);
	}
	return lfc_previous_interrupts != NULL ? lfc_previous_interrupts() : false;
}

bool lfc_store_prefetch_result;
bool lfc_prewarm_update_ws_estimation;

bool AmPrewarmWorker;
static bool lfc_allocation_dispatch;
static uint64 lfc_worker_sequence;
static uint64 lfc_worker_cache_generation;

static bool
lfc_prewarm_worker_current_locked(void)
{
	return (lfc_ctl->prewarm_deadline_us == 0 || lfc_prewarm_now_us() < lfc_ctl->prewarm_deadline_us) &&
		lfc_ctl->prewarm_active && !lfc_ctl->prewarm_canceled &&
		LFC_ENABLED() && lfc_ctl->generation == lfc_worker_cache_generation &&
		lfc_ctl->prewarm_cache_generation == lfc_worker_cache_generation &&
		lfc_ctl->prewarm_identity.sequence == lfc_worker_sequence;
}

static LfcReclaimFailure
lfc_reclaim_failure(int error)
{
	switch (error)
	{
		case 0: return LFC_RECLAIM_FAILURE_NONE;
		case ENOSYS:
		case EOPNOTSUPP: return LFC_RECLAIM_FAILURE_UNSUPPORTED;
		case EACCES:
		case EPERM: return LFC_RECLAIM_FAILURE_PERMISSION;
		case EIO: return LFC_RECLAIM_FAILURE_IO;
		case ENOSPC:
		case EDQUOT: return LFC_RECLAIM_FAILURE_SPACE;
		default: return LFC_RECLAIM_FAILURE_OTHER;
	}
}

static LfcFileObservation
lfc_observe_file(int descriptor, bool path)
{
	LfcFileObservation result = {0};
	struct stat st;
	int saved_errno = errno;
	int rc;

	/* 不打开文件，不调用 ensure_opened；缺失/符号链接/溢出都不能伪装零。 */
	if (!path && descriptor < 0)
		return result;
	rc = path ? lstat(lfc_path, &st) : fstat(descriptor, &st);
	if (rc != 0)
		result.failure = lfc_reclaim_failure(errno);
	else if (!S_ISREG(st.st_mode) || st.st_size < 0 || st.st_blocks < 0 ||
			 (uint64) st.st_blocks > PG_UINT64_MAX / 512)
		result.failure = LFC_RECLAIM_FAILURE_OTHER;
	else
	{
		result.available = true;
		result.device = (uint64) st.st_dev;
		result.inode = (uint64) st.st_ino;
		result.links = (uint64) st.st_nlink;
		result.size = (uint64) st.st_size;
		result.allocated_bytes = (uint64) st.st_blocks * 512;
	}
	errno = saved_errno;
	return result;
}

/* 仅在原目标变化/错误关闭的锁内慢路径调用；不增加每次读写的 stat。 */
static void
lfc_reclaim_begin(LfcReclaimTrigger trigger, uint64 target_bytes)
{
	LfcReclaimObservation *event = &lfc_ctl->reclaim;

	memset(event, 0, sizeof(*event));
	if (lfc_ctl->reclaim_exhausted || lfc_ctl->reclaim_sequence == PG_UINT64_MAX ||
		lfc_ctl->generation == PG_UINT64_MAX)
	{
		lfc_ctl->reclaim_exhausted = true;
		return;
	}
	event->available = true;
	event->sequence = ++lfc_ctl->reclaim_sequence;
	event->trigger = trigger;
	event->generation_before = event->generation_after = lfc_ctl->generation;
	/* 失败 IO 可能仍握着旧 FD，而其他后台已切换共享代次，不能把两者混同。 */
	event->original_file_generation = lfc_generation;
	event->target_bytes = target_bytes;
	/* switch_off 会清空 pinned；必须先保留旧代次的原事实。 */
	event->pinned_before = lfc_ctl->pinned;
	event->original_file = lfc_observe_file(lfc_desc, false);
}

PGDLLEXPORT void lfc_prewarm_main(Datum main_arg);
static void lfc_prewarm_abandon_owned_reservation(void);

/*
 * Close LFC file if opened.
 * All backends should close their LFC files once LFC is disabled.
 */
static void
lfc_close_file(void)
{
	if (lfc_desc >= 0 && lfc_local_operations == 0)
	{
		bool held = LWLockHeldByMe(lfc_lock);
		bool closed;

		if (!held)
			LWLockAcquire(lfc_lock, LW_EXCLUSIVE);
		closed = close(lfc_desc) == 0;
		/* close 返回未知时不能重试可能已复用的 fd，也不能减掉原责任。 */
		lfc_descriptor_closed(&lfc_ctl->descriptors, closed);
		lfc_desc = -1;
		if (!held)
			LWLockRelease(lfc_lock);
	}
}

static void
lfc_close_on_exit(int code, Datum arg)
{
	lfc_prewarm_abandon_owned_reservation();
	/* 正常/FATAL 退出可能跳过事务清理；先使未完成的 pin 失效，再结清
	 * 本进程同步作用域。SIGKILL 未运行此回调时仍保留共享责任。 */
	for (int i = 0; i < LFC_ACCESS_OWNER_SLOTS; i++)
	{
		ResourceOwner saved = CurrentResourceOwner;

		CurrentResourceOwner = lfc_access_owners[i].owner;
		lfc_release_accesses(RESOURCE_RELEASE_BEFORE_LOCKS, false, true, NULL);
		CurrentResourceOwner = saved;
	}
	lfc_close_file();
}

static void
lfc_register_exit_cleanup(void)
{
	static bool resource_callback_registered;

	if (!resource_callback_registered)
	{
		RegisterResourceReleaseCallback(lfc_release_accesses, NULL);
		resource_callback_registered = true;
	}
	if (!lfc_exit_registered)
	{
		before_shmem_exit(lfc_close_on_exit, 0);
		lfc_exit_registered = true;
	}
}

/*
 * Local file cache is optional and Neon can work without it.
 * In case of any any errors with this cache, we should disable it but to not throw error.
 * Also we should allow  re-enable it if source of failure (lack of disk space, permissions,...) is fixed.
 * All cache content should be invalidated to avoid reading of stale or corrupted data
 */
static void
lfc_switch_off(void)
{
	int			fd;

	if (LFC_ENABLED())
	{
		HASH_SEQ_STATUS status;
		FileCacheEntry *entry;

		/* 原父执行器轮询后用自己的 BGW 句柄取消；这里不按可复用 PID 杀进程。 */
		if (lfc_ctl->prewarm_active)
			lfc_ctl->prewarm_canceled = true;

		/* Invalidate hash */
		hash_seq_init(&status, lfc_hash);
		while ((entry = hash_seq_search(&status)) != NULL)
		{
			hash_search_with_hash_value(lfc_hash, &entry->key, entry->hash, HASH_REMOVE, NULL);
		}
		if (lfc_ctl->generation == PG_UINT64_MAX)
			lfc_ctl->reclaim_exhausted = true;
		else
			lfc_ctl->generation += 1;
		lfc_ctl->size = 0;
		lfc_ctl->pinned = 0;
		lfc_ctl->used = 0;
		lfc_ctl->used_pages = 0;
		lfc_ctl->limit = 0;
		dlist_init(&lfc_ctl->lru);
		dlist_init(&lfc_ctl->holes);

		/*
		 * We need to use unlink to to avoid races in LFC write, because it is not
		 * protected by lock
		 */
		if (unlink(lfc_path) == 0)
			lfc_ctl->reclaim.unlink_status = 1;
		else
		{
			lfc_ctl->reclaim.unlink_status = 2;
			lfc_ctl->reclaim.unlink_failure = lfc_reclaim_failure(errno);
		}

		fd = BasicOpenFile(lfc_path, O_RDWR | O_CREAT | O_TRUNC);
		if (fd < 0)
		{
			lfc_ctl->reclaim.recreate_status = 2;
			lfc_ctl->reclaim.recreate_failure = lfc_reclaim_failure(errno);
			elog(WARNING, "LFC: failed to recreate local file cache %s: %m", lfc_path);
		}
		else
		{
			lfc_ctl->reclaim.recreate_status = 1;
			/* 临时重建 fd 也属于原计数；close 未知不能留下一个漏记引用。 */
			lfc_descriptor_opened(&lfc_ctl->descriptors);
			lfc_descriptor_closed(&lfc_ctl->descriptors, close(fd) == 0);
		}
		lfc_ctl->reclaim.generation_after = lfc_ctl->generation;
		/* 原 descriptor 尚未关闭；观察不会替旧 inode 增添一个新引用。 */
		lfc_ctl->reclaim.original_file_after = lfc_observe_file(lfc_desc, false);

		/* Wakeup waiting backends */
		for (int i = 0; i < N_COND_VARS; i++)
			ConditionVariableBroadcast(&lfc_ctl->cv[i]);
		/* 仅关闭换代时唤醒原 Backend 中断链，同时释放 storage handles。
		 * 此信号/PG barrier 的完成不是 LFC 退出回执；最终仍核真实计数。
		 * PG 保证 Emit 不抛 ERROR/FATAL；这里不等待其他进程。 */
		EmitProcSignalBarrier(PROCSIGNAL_BARRIER_SMGRRELEASE);
	}
	lfc_close_file();
}

static void
lfc_release_accesses(ResourceReleasePhase phase, bool isCommit,
					 bool isTopLevel, void *arg)
{
	LfcAccessOwner *owner;
	bool held;

	if (phase != RESOURCE_RELEASE_BEFORE_LOCKS || lfc_ctl == NULL ||
		(owner = lfc_access_owner(false)) == NULL)
		return;
	if (owner->operations == 0 && owner->io_scopes == 0)
	{
		owner->owner = NULL;
		return;
	}
	/* ERROR/FATAL 已从同步调用栈退出；不能把 PENDING 页面或旧 entry
	 * 留给后继。先使整个可选缓存失效，随后只减本原 Owner 的已知持有量。
	 * 不证明内核回写/normal 释放；关闭未知继续由 descriptor tracker 保留。 */
	held = LWLockHeldByMe(lfc_lock);
	if (!held)
		LWLockAcquire(lfc_lock, LW_EXCLUSIVE);
	if (LFC_ENABLED())
		lfc_reclaim_begin(LFC_RECLAIM_ABORT, 0);
	lfc_switch_off();
	lfc_access_count_remove(&lfc_ctl->accesses.operations, owner->operations,
							&lfc_ctl->accesses.uncertain);
	lfc_access_count_remove(&lfc_ctl->accesses.io_scopes, owner->io_scopes,
							&lfc_ctl->accesses.uncertain);
	lfc_access_count_remove(&lfc_local_operations, owner->operations,
							&lfc_ctl->accesses.uncertain);
	memset(owner, 0, sizeof(*owner));
	lfc_close_file();
	if (!held)
		LWLockRelease(lfc_lock);
}

static void
lfc_disable(char const *op)
{
	bool held = LWLockHeldByMe(lfc_lock);

	elog(WARNING, "LFC: failed to %s local file cache at %s: %m, disabling local file cache", op, lfc_path);

	/* open 失败的调用方已持原排他锁，不能再次申请同一把锁。 */
	if (!held)
		LWLockAcquire(lfc_lock, LW_EXCLUSIVE);
	if (LFC_ENABLED())
		lfc_reclaim_begin(strcmp(op, "read") == 0 ? LFC_RECLAIM_READ :
						  strcmp(op, "write") == 0 ? LFC_RECLAIM_WRITE : LFC_RECLAIM_OPEN, 0);
	lfc_switch_off();
	if (!held)
		LWLockRelease(lfc_lock);
}

/*
 * This check is done without obtaining lfc_lock, so it is unreliable
 */
static bool
lfc_maybe_disabled(void)
{
	bool disabled = !lfc_ctl || !LFC_ENABLED();

	if (disabled && lfc_ctl != NULL && lfc_local_operations == 0)
		lfc_close_file();
	return disabled;
}

/*
 * Open LFC file if not opened yet or generation is changed.
 * Should be called under LFC lock.
 */
static bool
lfc_ensure_opened(void)
{
	Assert(LWLockHeldByMeInMode(lfc_lock, LW_EXCLUSIVE));

	if (lfc_generation != lfc_ctl->generation)
	{
		/* 中断中的新预取不能借换代覆盖外层尚在使用的旧 fd。 */
		if (lfc_local_operations != 0)
			return false;
		lfc_close_file();
		lfc_generation = lfc_ctl->generation;
	}
	/* Open cache file if not done yet */
	if (lfc_desc < 0)
	{
		/* 在打开前注册，避免注册失败后留下未计数的描述符。正常退出先关闭
		 * 再减原计数；异常退出未执行回调时保留计数，不猜测进程已释放。 */
		lfc_register_exit_cleanup();
		lfc_desc = BasicOpenFile(lfc_path, O_RDWR);

		if (lfc_desc < 0)
		{
			lfc_disable("open");
			return false;
		}
		lfc_descriptor_opened(&lfc_ctl->descriptors);
	}
	return true;
}

void
LfcShmemInit(void)
{
	bool		found;
	static HASHCTL info;

	if (lfc_max_size <= 0)
		return;

	lfc_ctl = (FileCacheControl *) ShmemInitStruct("lfc", sizeof(FileCacheControl), &found);
	if (!found)
	{
		int			fd;
		uint32		n_chunks = SIZE_MB_TO_CHUNKS(lfc_max_size);

		lfc_lock = (LWLockId) GetNamedLWLockTranche("lfc_lock");
		info.keysize = sizeof(BufferTag);
		info.entrysize = FILE_CACHE_ENRTY_SIZE;

		/*
		 * n_chunks+1 because we add new element to hash table before eviction
		 * of victim
		 */
		lfc_hash = ShmemInitHash("lfc_hash",
								 n_chunks + 1, n_chunks + 1,
								 &info,
								 HASH_ELEM | HASH_BLOBS);
		memset(lfc_ctl, 0, sizeof(FileCacheControl));
		lfc_ctl->allocation.controlled = lfc_cache_allocation_control;
		/* 身份秘密只生于本次 PG shared-memory boot；失败关闭新协议，旧缓存仍可用。 */
		lfc_ctl->prewarm_task_key_available =
			pg_strong_random(lfc_ctl->prewarm_task_key, sizeof(lfc_ctl->prewarm_task_key));
		lfc_ctl->prewarm_guard_key_available =
			pg_strong_random(lfc_ctl->prewarm_guard_key, sizeof(lfc_ctl->prewarm_guard_key));
		dlist_init(&lfc_ctl->lru);
		dlist_init(&lfc_ctl->holes);

		/* Initialize hyper-log-log structure for estimating working set size */
		initSHLL(&lfc_ctl->wss_estimation);

		/* Recreate file cache on restart */
		fd = BasicOpenFile(lfc_path, O_RDWR | O_CREAT | O_TRUNC);
		if (fd < 0)
		{
			elog(WARNING, "LFC: failed to create local file cache %s: %m", lfc_path);
			lfc_ctl->limit = 0;
		}
		else
		{
			/* postmaster 尚未 fork，启动临时 fd 同样核实关闭结果。 */
			lfc_descriptor_opened(&lfc_ctl->descriptors);
			lfc_descriptor_closed(&lfc_ctl->descriptors, close(fd) == 0);
			lfc_ctl->limit = lfc_cache_allocation_control ? 0 : SIZE_MB_TO_CHUNKS(lfc_size_limit);
		}

		/* Initialize turnstile of condition variables */
		for (int i = 0; i < N_COND_VARS; i++)
			ConditionVariableInit(&lfc_ctl->cv[i]);

	}
}

void
LfcShmemRequest(void)
{
	if (lfc_max_size > 0)
	{
		RequestAddinShmemSpace(sizeof(FileCacheControl) + hash_estimate_size(SIZE_MB_TO_CHUNKS(lfc_max_size) + 1, FILE_CACHE_ENRTY_SIZE));
		RequestNamedLWLockTranche("lfc_lock", 1);
	}
}

static bool
is_normal_backend(void)
{
	/*
	 * Stats collector detach shared memory, so we should not try to access
	 * shared memory here. Parallel workers first assign default value (0), so
	 * not perform truncation in parallel workers. The Postmaster can handle
	 * SIGHUP and it has access to shared memory (UsedShmemSegAddr != NULL),
	 * but has no PGPROC.
	 */
	return lfc_ctl && MyProc && UsedShmemSegAddr && !IsParallelWorker();
}

static bool
lfc_check_chunk_size(int *newval, void **extra, GucSource source)
{
	if (*newval & (*newval - 1))
	{
		elog(ERROR, "LFC chunk size should be power of two");
		return false;
	}
	return true;
}

static void
lfc_change_chunk_size(int newval, void* extra)
{
	lfc_chunk_size_log = pg_ceil_log2_32(newval);
}


static bool
lfc_check_limit_hook(int *newval, void **extra, GucSource source)
{
	if (*newval > lfc_max_size)
	{
		elog(ERROR, "LFC: neon.file_cache_size_limit can not be larger than neon.max_file_cache_size");
		return false;
	}
	return true;
}

static void
lfc_change_limit_hook(int newval, void *extra)
{
	uint32		new_size = SIZE_MB_TO_CHUNKS(newval);
	bool		new_reclaim = false;

	if (!lfc_ctl || !is_normal_backend())
		return;

	LWLockAcquire(lfc_lock, LW_EXCLUSIVE);

	/* 受控模式归原 Owner；旧 SIGHUP/SET 不再竞争写同一个共享目标。 */
	if (lfc_ctl->allocation.controlled && !lfc_allocation_dispatch)
	{
		LWLockRelease(lfc_lock);
		return;
	}

	/* 代次耗尽后只能保持关闭，不能复用最后一代的 entry/fd 身份。 */
	if ((lfc_ctl->reclaim_exhausted || lfc_ctl->generation == PG_UINT64_MAX) && new_size != 0)
	{
		lfc_ctl->reclaim_exhausted = true;
		LWLockRelease(lfc_lock);
		return;
	}

	/* Open LFC file only if LFC was enabled or we are going to reenable it */
	if (newval == 0 && !LFC_ENABLED())
	{
		LWLockRelease(lfc_lock);
		/* File should be reopened if LFC is reenabled */
		lfc_close_file();
		return;
	}

	if (!lfc_ensure_opened())
	{
		LWLockRelease(lfc_lock);
		return;
	}

	if (lfc_ctl->limit != new_size)
	{
		lfc_ctl->resizes += 1;
		/* 增大/缩小也改变原缓存预算目标；旧预热不能沿用先前计划继续执行。 */
		if (lfc_ctl->prewarm_active)
			lfc_ctl->prewarm_canceled = true;
	}
	if (lfc_ctl->limit != new_size || new_size < lfc_ctl->used)
	{
		lfc_reclaim_begin(LFC_RECLAIM_LIMIT,
						 (uint64) new_size * lfc_blocks_per_chunk * BLCKSZ);
		new_reclaim = true;
	}

	while (new_size < lfc_ctl->used && !dlist_is_empty(&lfc_ctl->lru))
	{
		/*
		 * Shrink cache by throwing away least recently accessed chunks and
		 * returning their space to file system
		 */
		FileCacheEntry *victim = dlist_container(FileCacheEntry, list_node, dlist_pop_head_node(&lfc_ctl->lru));
		FileCacheEntry *hole;
		uint32		offset = victim->offset;
		uint32		hash;
		bool		found;
		BufferTag	holetag;

		CriticalAssert(victim->access_count == 0);
#ifdef FALLOC_FL_PUNCH_HOLE
		lfc_ctl->reclaim.punch_attempts++;
		if (fallocate(lfc_desc, FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE, (off_t) victim->offset * lfc_blocks_per_chunk * BLCKSZ, lfc_blocks_per_chunk * BLCKSZ) < 0)
		{
			lfc_ctl->reclaim.punch_failures++;
			lfc_ctl->reclaim.punch_failure = lfc_reclaim_failure(errno);
			neon_log(LOG, "Failed to punch hole in file: %m");
		}
#endif
		/* We remove the old entry, and re-enter a hole to the hash table */
		for (int i = 0; i < lfc_blocks_per_chunk; i++)
		{
			bool is_page_cached = GET_STATE(victim, i) == AVAILABLE;
			lfc_ctl->used_pages -= is_page_cached;
			lfc_ctl->evicted_pages += is_page_cached;
		}
		hash_search_with_hash_value(lfc_hash, &victim->key, victim->hash, HASH_REMOVE, NULL);

		memset(&holetag, 0, sizeof(holetag));
		holetag.blockNum = offset;
		hash = get_hash_value(lfc_hash, &holetag);
		hole = hash_search_with_hash_value(lfc_hash, &holetag, hash, HASH_ENTER, &found);
		hole->hash = hash;
		hole->offset = offset;
		hole->access_count = 0;
		CriticalAssert(!found);
		dlist_push_tail(&lfc_ctl->holes, &hole->list_node);

		lfc_ctl->used -= 1;
	}
	if (new_size == 0)
		lfc_switch_off();
	else
	{
		lfc_ctl->limit = new_size;
		if (new_reclaim)
			lfc_ctl->reclaim.original_file_after = lfc_observe_file(lfc_desc, false);
	}

	neon_log(DEBUG1, "set local file cache limit to %d", new_size);

	LWLockRelease(lfc_lock);
}

void
lfc_init(void)
{
	lfc_envelope_init();
	/*
	 * In order to create our shared memory area, we have to be loaded via
	 * shared_preload_libraries.
	 */
	if (!process_shared_preload_libraries_in_progress)
		neon_log(ERROR, "Neon module should be loaded via shared_preload_libraries");

	lfc_previous_interrupts = ProcessInterruptsCallback;
	ProcessInterruptsCallback = lfc_process_interrupts;


	DefineCustomBoolVariable("neon.store_prefetch_result_in_lfc",
							"Immediately store received prefetch result in LFC",
							NULL,
							&lfc_store_prefetch_result,
							false,
							PGC_SUSET,
							0,
							NULL,
							NULL,
							NULL);

	DefineCustomBoolVariable("neon.prewarm_update_ws_estimation",
							"Consider prewarmed pages for working set estimation",
							NULL,
							&lfc_prewarm_update_ws_estimation,
							true,
							PGC_SUSET,
							0,
							NULL,
							NULL,
							NULL);

	DefineCustomIntVariable("neon.max_file_cache_size",
							"Maximal size of Neon local file cache",
							NULL,
							&lfc_max_size,
							0,	/* disabled by default */
							0,
							INT_MAX,
							PGC_POSTMASTER,
							GUC_UNIT_MB,
							NULL,
							NULL,
							NULL);

	DefineCustomIntVariable("neon.file_cache_size_limit",
							"Current limit for size of Neon local file cache",
							NULL,
							&lfc_size_limit,
							0,	/* disabled by default */
							0,
							INT_MAX,
							PGC_SIGHUP,
							GUC_UNIT_MB,
							lfc_check_limit_hook,
							lfc_change_limit_hook,
							NULL);

	DefineCustomStringVariable("neon.file_cache_path",
							   "Path to local file cache (can be raw device)",
							   NULL,
							   &lfc_path,
							   "file.cache",
							   PGC_POSTMASTER,
							   0,
							   NULL,
							   NULL,
							   NULL);

	DefineCustomIntVariable("neon.file_cache_chunk_size",
							"LFC chunk size in blocks (should be power of two)",
							NULL,
							&lfc_blocks_per_chunk,
							MAX_BLOCKS_PER_CHUNK,
							1,
							MAX_BLOCKS_PER_CHUNK,
							PGC_POSTMASTER,
							GUC_UNIT_BLOCKS,
							lfc_check_chunk_size,
							lfc_change_chunk_size,
							NULL);

	DefineCustomIntVariable("neon.file_cache_prewarm_limit",
							"Maximal number of prewarmed chunks",
							NULL,
							&lfc_prewarm_limit,
							INT_MAX,	/* no limit by default */
							0,
							INT_MAX,
							PGC_SIGHUP,
							0,
							NULL,
							NULL,
							NULL);

	DefineCustomIntVariable("neon.file_cache_prewarm_batch",
							"Number of pages retrivied by prewarm from page server",
							NULL,
							&lfc_prewarm_batch,
							64,
							1,
							INT_MAX,
							PGC_SIGHUP,
							0,
							NULL,
							NULL,
							NULL);

	/* 整个任务共用一份额度，SIGHUP 只改变下一次任务，不改已接受任务。 */
	DefineCustomIntVariable("neon.file_cache_prewarm_rate_limit",
							"Maximum aggregate LFC prewarm request rate in KiB/s (0 is unlimited)",
							NULL,
							&lfc_prewarm_rate_kb,
							0, 0, INT_MAX,
							PGC_SIGHUP, 0, NULL, NULL, NULL);
}

/*
 * Dump a list of pages that are currently in the LFC
 *
 * This is used to get a snapshot that can be used to prewarm the LFC later.
 */
FileCacheState*
lfc_get_state(size_t max_entries)
{
	FileCacheState* fcs = NULL;
	bool managed = lfc_static_envelope.present || lfc_cache_allocation_control;

	if (lfc_maybe_disabled() || max_entries == 0)	/* fast exit if file cache is disabled */
		return NULL;


    LWLockAcquire(lfc_lock, managed ? LW_EXCLUSIVE : LW_SHARED);
    if (managed)
    {
        if (!LFC_ENABLED() || !lfc_prewarm_export_static_ready() ||
            (lfc_cache_allocation_control && (lfc_ctl->allocation.phase != 2 ||
             lfc_ctl->allocation.result_generation != lfc_ctl->generation ||
             lfc_ctl->allocation.result_sequence != lfc_ctl->reclaim_sequence)))
        {
            LWLockRelease(lfc_lock);
            return NULL;
        }
        if (lfc_ctl->prewarm_active || lfc_task_active(&lfc_ctl->prewarm_identity) ||
            !lfc_prewarm_heavy_available_locked())
        {
            LWLockRelease(lfc_lock);
            ereport(ERROR,(errcode(ERRCODE_OBJECT_NOT_IN_PREREQUISITE_STATE),
                errmsg("original native heavy window remains occupied")));
        }
        lfc_ctl->prewarm_heavy_owner = MyProcPid;
    }

	if (LFC_ENABLED())
	{
		dlist_iter iter;
		size_t i = 0;
		uint8* bitmap;
		size_t n_pages = 0;
		size_t n_entries = Min(max_entries, lfc_ctl->used - lfc_ctl->pinned);

        size_t state_size = FILE_CACHE_STATE_SIZE_FOR_CHUNKS(n_entries);
        if (managed && state_size > lfc_static_envelope.metadata_decoded_max_bytes)
        {
            LWLockRelease(lfc_lock);
            ereport(ERROR,(errcode(ERRCODE_PROGRAM_LIMIT_EXCEEDED),errmsg("original metadata export exceeds static budget")));
        }
		fcs = (FileCacheState*)palloc0(state_size);
		SET_VARSIZE(fcs, state_size);
		fcs->magic = FILE_CACHE_STATE_MAGIC;
		fcs->chunk_size_log = lfc_chunk_size_log;
		fcs->n_chunks = n_entries;
		bitmap = FILE_CACHE_STATE_BITMAP(fcs);

		dlist_reverse_foreach(iter, &lfc_ctl->lru)
		{
			FileCacheEntry *entry = dlist_container(FileCacheEntry, list_node, iter.cur);
			fcs->chunks[i] = entry->key;
			for (int j = 0; j < lfc_blocks_per_chunk; j++)
			{
				if (GET_STATE(entry, j) != UNAVAILABLE)
				{
					/* Validate the buffer tag before including it */
					BufferTag test_tag = entry->key;
					test_tag.blockNum += j;

					if (BufferTagIsValid(&test_tag))
					{
						BITMAP_SET(bitmap, i*lfc_blocks_per_chunk + j);
						n_pages += 1;
					}
					else
					{
						elog(ERROR, "LFC: Skipping invalid buffer tag during cache state capture: blockNum=%u", test_tag.blockNum);
					}
				}
			}
			if (++i == n_entries)
				break;
		}
		Assert(i == n_entries);
		fcs->n_pages = n_pages;
		Assert(pg_popcount((char*)bitmap, ((n_entries << lfc_chunk_size_log) + 7)/8) == n_pages);
		elog(LOG, "LFC: save state of %d chunks %d pages (validated)", (int)n_entries, (int)n_pages);
	}

	LWLockRelease(lfc_lock);

	return fcs;
}

/* 注册后的句柄放在堆上，ERROR/FATAL 的 longjmp 不得丢失已启动的原任务。 */
typedef struct LfcPrewarmTask
{
	dsm_segment *segment;
	BackgroundWorkerHandle *workers[MAX_PREWARM_WORKERS];
	uint32 registered;
	bool published;
	bool registration_unknown;
	uint64 task_sequence;
	bool identity_started;
	bool dsm_creation_unknown;
	uint8_t *provider_data;
	size_t provider_bytes;
} LfcPrewarmTask;


/* 同原lfc_lock的单窗口；任务结束/future退出不是Backend大缓冲已消失。
 * ESRCH才回收原占用。权限错误、仍活、PID复用均保守busy，不靠TTL。 */
static bool
lfc_prewarm_heavy_available_locked(void)
{
    if (lfc_ctl->prewarm_heavy_owner != 0 &&
        kill(lfc_ctl->prewarm_heavy_owner, 0) < 0 && errno == ESRCH)
        lfc_ctl->prewarm_heavy_owner = 0;
    return lfc_ctl->prewarm_heavy_owner == 0;
}

typedef struct LfcNativePrewarmCost
{
    bool supported;
    const char *reason;
    uint64 slots, input, manifest, task, communicator, workers, required;
} LfcNativePrewarmCost;

static bool
lfc_prewarm_cost_add(uint64 *total, uint64 amount)
{
    if (amount > PG_UINT64_MAX - *total)
        return false;
    *total += amount;
    return true;
}

static LfcNativePrewarmCost
lfc_native_prewarm_cost(void)
{
    const LfcPrewarmEnvelope *e = &lfc_static_envelope;
    LfcNativePrewarmCost c = {0};
    uint64 d, page;
    c.reason = "disabled_or_absent";
    if (!e->present || !e->enabled)
        return c;
    c.reason = "unsupported_native_geometry";
    d = e->metadata_decoded_max_bytes;
    if (d < sizeof(FileCacheState) || d > MaxAllocSize ||
        e->workers_max > MAX_PREWARM_WORKERS || e->batch_pages_max < 16 ||
        e->batch_pages_max > 1024 || e->task_lifetime_ms_max > PG_UINT64_MAX / 1000)
        return c;
    c.slots = e->batch_pages_max;
    if (!communicator_prewarm_cost((uint32) c.slots, &c.communicator))
        return c;
    page = (uint64) sysconf(_SC_PAGESIZE);
    if (page == 0 || page > (64 << 10) || (page & (page - 1)) != 0 ||
        d > PG_UINT64_MAX - page + 1 || d > PG_UINT64_MAX / 3)
        return c;
    /* extended bytea Bind body + bytea receive result + possible detoast copy。
     * 不生成hex SQL；调用方使用其他格式不得消费此成本资格。 */
    c.input = d * 3;
    c.manifest = (d + page - 1) & ~(page - 1);
    c.task = sizeof(LfcPrewarmTask) + sizeof(uint64);
    if (c.communicator > PG_UINT64_MAX / e->workers_max)
        return c;
    c.workers = c.communicator * e->workers_max;
    c.required = c.input;
    if (!lfc_prewarm_cost_add(&c.required, c.manifest) ||
        !lfc_prewarm_cost_add(&c.required, c.task) ||
        !lfc_prewarm_cost_add(&c.required, c.workers) ||
        /* 主backend两个可变palloc的allocator余量。栈/PG/libpq/不透明注册
         * 基线由原private base持续覆盖，不能将这份C增量冒充全P。 */
        !lfc_prewarm_cost_add(&c.required, 2 * (uint64) ALLOCSET_DEFAULT_MAXSIZE))
        return c;
    c.reason = "ok";
    c.supported = true;
    return c;
}

static bool
lfc_prewarm_export_static_ready(void)
{
    LfcNativePrewarmCost c = lfc_native_prewarm_cost();
    return c.supported && lfc_static_envelope.enabled &&
        c.required <= lfc_static_envelope.pg_private_reserve_bytes;
}

static void
lfc_prewarm_require_static_window(bool starting)
{
    LfcNativePrewarmCost c;
    if (!lfc_static_envelope.present && !lfc_cache_allocation_control)
        return;
    c = lfc_native_prewarm_cost();
    if (!c.supported || !lfc_static_envelope.enabled ||
        c.required > lfc_static_envelope.pg_private_reserve_bytes)
        ereport(ERROR, (errcode(ERRCODE_OBJECT_NOT_IN_PREREQUISITE_STATE),
                        errmsg("original static prewarm budget is unavailable")));
    LWLockAcquire(lfc_lock, LW_EXCLUSIVE);
    if (!LFC_ENABLED() || (lfc_cache_allocation_control &&
        (lfc_ctl->allocation.phase != 2 || lfc_ctl->allocation.result_generation != lfc_ctl->generation ||
         lfc_ctl->allocation.result_sequence != lfc_ctl->reclaim_sequence)) ||
        (starting ? !lfc_prewarm_heavy_available_locked() : lfc_ctl->prewarm_heavy_owner != MyProcPid))
    {
        LWLockRelease(lfc_lock);
        ereport(ERROR, (errcode(ERRCODE_OBJECT_NOT_IN_PREREQUISITE_STATE),
                        errmsg("original cache or heavy Backend window is unavailable")));
    }
    if (starting)
        lfc_ctl->prewarm_heavy_owner = MyProcPid;
    LWLockRelease(lfc_lock);
}

char *
LfcPrewarmEnvelopeJson(const char *vm_uid, const char *compute_id, uint64 boot)
{
    const LfcPrewarmEnvelope *e = &lfc_static_envelope;
    LfcNativePrewarmCost c = lfc_native_prewarm_cost();
    StringInfoData o;
    initStringInfo(&o);
    appendStringInfo(&o, "{\"protocol_version\":1,\"scope\":\"original_prewarm_static_envelope\","
                         "\"supported\":true,\"present\":%s,", e->present ? "true" : "false");
    if (!e->present)
    {
        appendStringInfoString(&o, "\"instance\":null,\"source\":null,\"envelope\":null,\"native_cost\":null}");
        return o.data;
    }
    appendStringInfoString(&o, "\"instance\":{\"vm_uid\":");escape_json(&o, vm_uid);
    appendStringInfoString(&o, ",\"compute_instance_id\":");escape_json(&o, compute_id);
    appendStringInfo(&o, ",\"pg_boot_id\":\"" UINT64_FORMAT "\"},\"source\":{"
        "\"runtime_document_sha256\":\"%s\",\"resource_source_sha256\":\"%s\","
        "\"native_policy_sha256\":\"%s\",\"envelope_wire_sha256\":\"%s\"},"
        "\"envelope\":{\"protocol_version\":1,\"enabled\":%s,"
        "\"pg_private_reserve_bytes\":\"" UINT64_FORMAT "\","
        "\"compute_outside_reserve_bytes\":\"" UINT64_FORMAT "\","
        "\"metadata_decoded_max_bytes\":\"" UINT64_FORMAT "\","
        "\"metadata_encoded_max_bytes\":\"" UINT64_FORMAT "\","
        "\"decompress_window_max_bytes\":\"" UINT64_FORMAT "\","
        "\"workers_max\":%u,\"batch_pages_max\":%u,\"requests_per_second_max\":%u,"
        "\"task_pages_max\":%u,\"task_lifetime_ms_max\":%u},"
        "\"native_cost\":{\"protocol_version\":1,\"scope\":\"c_visible_prewarm_increment\","
        "\"supported\":%s,\"reason_code\":\"%s\",\"requires_original_private_base\":true,",
        boot,e->source[0],e->source[1],e->source[2],e->source[3],e->enabled?"true":"false",
        e->pg_private_reserve_bytes,e->compute_outside_reserve_bytes,e->metadata_decoded_max_bytes,
        e->metadata_encoded_max_bytes,e->decompress_window_max_bytes,e->workers_max,e->batch_pages_max,
        e->requests_per_second_max,e->task_pages_max,e->task_lifetime_ms_max,c.supported?"true":"false",c.reason);
    if (!c.supported)
        appendStringInfoString(&o,"\"communicator_slots\":null,\"metadata_input_upper_bytes\":null,"
            "\"manifest_upper_bytes\":null,\"task_private_upper_bytes\":null,"
            "\"communicator_per_worker_upper_bytes\":null,\"workers_upper_bytes\":null,\"pg_private_required_bytes\":null}}");
    else
        appendStringInfo(&o,"\"communicator_slots\":\"" UINT64_FORMAT "\","
            "\"metadata_input_upper_bytes\":\"" UINT64_FORMAT "\",\"manifest_upper_bytes\":\"" UINT64_FORMAT "\","
            "\"task_private_upper_bytes\":\"" UINT64_FORMAT "\",\"communicator_per_worker_upper_bytes\":\"" UINT64_FORMAT "\","
            "\"workers_upper_bytes\":\"" UINT64_FORMAT "\",\"pg_private_required_bytes\":\"" UINT64_FORMAT "\"}}",
            c.slots,c.input,c.manifest,c.task,c.communicator,c.workers,c.required);
    return o.data;
}

typedef struct LfcPrewarmReceipt
{
	uint64 sequence;
	LfcPrewarmTaskObservation observation;
	uint32 total_pages;
	uint32 prewarmed_pages;
	uint32 skipped_pages;
	uint32 active_workers;
	uint32 confirmed_reads;
	bool readback_sealed;
} LfcPrewarmReceipt;

static uint64
lfc_prewarm_now_us(void)
{
	instr_time now;

	INSTR_TIME_SET_CURRENT(now);
	return (uint64) INSTR_TIME_GET_MICROSEC(now);
}

static LfcPrewarmActor
lfc_prewarm_actor(void)
{
	LfcPrewarmActor actor = {MyProcPid, GetUserId(), MyDatabaseId};

	return actor;
}

static bool
lfc_prewarm_may_start_locked(uint64 reservation)
{
	LfcPrewarmIdentity *identity = &lfc_ctl->prewarm_identity;
	LfcPrewarmActor actor = lfc_prewarm_actor();
	bool was_reserved = identity->phase == LFC_TASK_RESERVED;

	lfc_task_expire(identity, lfc_prewarm_now_us());
	if (was_reserved && identity->phase == LFC_TASK_STOPPED && !identity->poisoned)
		lfc_ctl->prewarm_active = false;
	if (reservation == 0)
		return !lfc_ctl->prewarm_active && !lfc_task_active(identity);
	return !identity->poisoned && lfc_task_shape_valid(identity) &&
		identity->sequence == reservation && identity->phase == LFC_TASK_RESERVED &&
		identity->owner.backend == actor.backend && identity->owner.user == actor.user &&
		identity->owner.database == actor.database;
}

static void
lfc_prewarm_activate_locked(LfcPrewarmTask *task, uint64 reservation)
{
	LfcPrewarmIdentity *identity = &lfc_ctl->prewarm_identity;
	LfcPrewarmActor actor = lfc_prewarm_actor();
	uint64 now = lfc_prewarm_now_us();

	if (reservation == 0)
	{
		LfcPrewarmReserveResult status = lfc_task_reserve(identity, actor, now, 5000000);

		if (status != LFC_TASK_ACCEPTED)
			elog(ERROR, "LFC: original prewarm identity could not be reserved");
		reservation = identity->sequence;
	}
	if (!lfc_task_claim(identity, reservation, actor, now))
		elog(ERROR, "LFC: original prewarm reservation changed or expired");
	task->task_sequence = reservation;
	task->identity_started = true;
	lfc_ctl->prewarm_active = true;
	lfc_ctl->prewarm_canceled = false;
}

/* 调用者持原锁，计数只来自相同原序号；旧票据只读退出事实，不借新统计。 */
static void
lfc_prewarm_capture_locked(uint64 sequence, LfcPrewarmReceipt *receipt)
{
	uint64 loaded = 0, skipped = 0, replies = 0;

	memset(receipt, 0, sizeof(*receipt));
	receipt->sequence = sequence;
	receipt->observation = lfc_task_observe(&lfc_ctl->prewarm_identity, sequence);
	if (!receipt->observation.counters_available)
		return;
	if (lfc_ctl->n_prewarm_workers > MAX_PREWARM_WORKERS ||
		lfc_ctl->total_prewarm_pages > UINT32_MAX)
	{
		receipt->observation.known = false;
		return;
	}
	receipt->total_pages = lfc_ctl->total_prewarm_pages;
	receipt->readback_sealed = receipt->observation.quiescent && lfc_ctl->n_prewarm_workers > 0;
	for (size_t i = 0; i < lfc_ctl->n_prewarm_workers; i++)
	{
		PrewarmWorkerState *worker = &lfc_ctl->prewarm_workers[i];

		loaded += worker->prewarmed_pages;
		skipped += worker->skipped_pages;
		replies += worker->confirmed_reads;
		receipt->readback_sealed &= worker->readback_sealed;
		receipt->active_workers += worker->completed == 0;
	}
	if (loaded + skipped > receipt->total_pages || replies > receipt->total_pages ||
		(receipt->observation.quiescent && receipt->active_workers != 0))
	{
		receipt->observation.known = false;
		return;
	}
	receipt->readback_sealed &= loaded + skipped == receipt->total_pages;
	receipt->prewarmed_pages = (uint32) loaded;
	receipt->skipped_pages = (uint32) skipped;
	receipt->confirmed_reads = (uint32) replies;
	if (!receipt->observation.quiescent && receipt->active_workers == 0)
		receipt->active_workers = 1;
}

/* Backend 退出只撤它尚未开始资源工作的预约。真实资源/Worker 留给原管理器。 */
static void
lfc_prewarm_abandon_owned_reservation(void)
{
	bool held;
	LfcPrewarmIdentity *identity;

	if (lfc_ctl == NULL)
		return;
	held = LWLockHeldByMe(lfc_lock);
	if (!held)
		LWLockAcquire(lfc_lock, LW_EXCLUSIVE);
	identity = &lfc_ctl->prewarm_identity;
	if (!identity->poisoned && identity->owner.backend == MyProcPid &&
		(identity->phase == LFC_TASK_RESERVED || identity->phase == LFC_TASK_PREPARING) &&
		!identity->resources_started)
	{
		(void) lfc_task_finish(identity, identity->sequence, true, true);
		lfc_ctl->prewarm_active = lfc_task_active(identity);
	}
	if (!held)
		LWLockRelease(lfc_lock);
}

/* 生产调用在清理原句柄后提供证明；错身份会保留 unknown，不能开放后继。 */
static void
lfc_prewarm_finish_identity_locked(LfcPrewarmTask *task, bool workers_stopped,
								  bool attachments_released)
{
	if (!task->identity_started)
		return;
	(void) lfc_task_finish(&lfc_ctl->prewarm_identity, task->task_sequence,
						  workers_stopped, attachments_released);
	lfc_ctl->prewarm_active = lfc_task_active(&lfc_ctl->prewarm_identity);
	if (!lfc_ctl->prewarm_active)
		task->identity_started = false;
}

/*
 * 只清理本次发布的任务。取消等待最多五秒；停机未知、核心注册已发布但
 * 句柄分配失败等情况继续保留 active，禁止后继覆盖原 DSM/worker 身份。
 * 不吞掉原异常，不在锁内等待，不把“已发 SIGTERM”当作已退出。
 */
static void
lfc_prewarm_detach_manifest(LfcPrewarmTask *task)
{
	if (task->segment == NULL)
		return;
	if (task->provider_data != NULL)
		explicit_bzero(task->provider_data, task->provider_bytes);
	dsm_detach(task->segment);
	task->segment = NULL;
	task->provider_data = NULL;
}

static void
lfc_prewarm_error_cleanup(int code, Datum arg)
{
	LfcPrewarmTask *task = (LfcPrewarmTask *) DatumGetPointer(arg);
	instr_time started, now;
	bool stopped;

	if (!task->published)
	{
		bool held = LWLockHeldByMe(lfc_lock);

		lfc_prewarm_detach_manifest(task);
		if (!held)
			LWLockAcquire(lfc_lock, LW_EXCLUSIVE);
		lfc_prewarm_finish_identity_locked(task, true, !task->dsm_creation_unknown);
		LWLockRelease(lfc_lock);
		return;
	}
	if (LWLockHeldByMe(lfc_lock))
		LWLockRelease(lfc_lock);
	HOLD_INTERRUPTS();
	LWLockAcquire(lfc_lock, LW_EXCLUSIVE);
	lfc_ctl->prewarm_canceled = true;
	LWLockRelease(lfc_lock);
	for (uint32 i = 0; i < task->registered; i++)
		TerminateBackgroundWorker(task->workers[i]);
	INSTR_TIME_SET_CURRENT(started);
	for (;;)
	{
		stopped = !task->registration_unknown;
		ResetLatch(MyLatch);
		for (uint32 i = 0; i < task->registered; i++)
		{
			pid_t pid;

			if (GetBackgroundWorkerPid(task->workers[i], &pid) != BGWH_STOPPED)
				stopped = false;
		}
		if (stopped)
			break;
		INSTR_TIME_SET_CURRENT(now);
		INSTR_TIME_SUBTRACT(now, started);
		if (task->registration_unknown || INSTR_TIME_GET_MILLISEC(now) >= 5000 ||
			(WaitLatch(MyLatch, WL_LATCH_SET | WL_TIMEOUT | WL_POSTMASTER_DEATH,
					   10L, PG_WAIT_EXTENSION) & WL_POSTMASTER_DEATH))
			break;
	}
	if (stopped)
	{
		/* 没有 worker 再使用原段，先撤掉父 attachment 再允许后继。 */
		lfc_prewarm_detach_manifest(task);
		LWLockAcquire(lfc_lock, LW_EXCLUSIVE);
		for (uint32 i = 0; i < lfc_ctl->n_prewarm_workers; i++)
			if (!lfc_ctl->prewarm_workers[i].completed)
				lfc_ctl->prewarm_workers[i].completed = GetCurrentTimestamp();
		lfc_prewarm_finish_identity_locked(task, true, true);
		if (!task->identity_started)
			lfc_ctl->prewarm_active = false;
		LWLockRelease(lfc_lock);
		task->published = false;
	}
	else
	{
		LWLockAcquire(lfc_lock, LW_EXCLUSIVE);
		lfc_prewarm_finish_identity_locked(task, false, false);
		LWLockRelease(lfc_lock);
	}
	RESUME_INTERRUPTS();
	/* 未确认退出时，原 ResourceOwner/退出路径负责剩余 attachment。 */
}

/*
 * Prewarm LFC cache to the specified state. It uses lfc_prefetch function to load prewarmed page without hoilding shared buffer lock
 * and avoid race conditions with other backends.
 */
static void
lfc_prewarm_run(FileCacheState* fcs, uint32 n_workers, uint64 reservation,
				LfcPrewarmReceipt *receipt, const LfcProviderBundle *provider)
{
	size_t fcs_chunk_size_log;
	size_t n_entries;
	size_t prewarm_batch = Min(lfc_prewarm_batch, readahead_buffer_size);
	size_t fcs_size;
	size_t snapshot_blocks;
	size_t selected_blocks;
	size_t selected_size;
	uint32 selected_pages;
	const uint8 *bitmap;
	FileCacheState *selected;
	uint8 *selected_bitmap;
	dsm_segment *seg;
	LfcPrewarmTask *task;
	LfcPrewarmWorkerArguments arguments = {0};

	if (lfc_static_envelope.present)
		prewarm_batch = Min(prewarm_batch, lfc_static_envelope.batch_pages_max);



	/* ensure_opened 与描述符计数都受原锁保护；关闭的缓存不能被预热重开。 */
	if (lfc_ctl == NULL)
		return;
	LWLockAcquire(lfc_lock, LW_EXCLUSIVE);
	if (!lfc_prewarm_may_start_locked(reservation))
	{
		LWLockRelease(lfc_lock);
		elog(ERROR, "LFC: skip prewarm because another prewarm is still active");
	}
	if (!LFC_ENABLED() || !lfc_ensure_opened())
	{
		LWLockRelease(lfc_lock);
		return;
	}
	LWLockRelease(lfc_lock);

	if (prewarm_batch == 0 || lfc_prewarm_limit == 0 || n_workers == 0)
	{
		elog(LOG, "LFC: prewarm is disabled");
		return;
	}

	if (lfc_static_envelope.present && (n_workers > lfc_static_envelope.workers_max || prewarm_batch < 16))
		elog(ERROR,"original prewarm concurrency exceeds static budget");
	if (n_workers > MAX_PREWARM_WORKERS)
	{
		elog(ERROR, "LFC: Too much prewarm workers, maximum is %d", MAX_PREWARM_WORKERS);
	}

	if (fcs == NULL)
	{
		elog(LOG, "LFC: nothing to prewarm");
		return;
	}

	fcs_size = VARSIZE(fcs);
	if (lfc_static_envelope.present && fcs_size > lfc_static_envelope.metadata_decoded_max_bytes)
		elog(ERROR,"original prewarm metadata exceeds static budget");
	if (fcs_size < sizeof(FileCacheState))
		elog(ERROR, "LFC: Invalid file cache state size: %zu", fcs_size);

	if (fcs->magic != FILE_CACHE_STATE_MAGIC)
		elog(ERROR, "LFC: Invalid file cache state magic: %X", fcs->magic);

	fcs_chunk_size_log = fcs->chunk_size_log;
	if (fcs_chunk_size_log > MAX_BLOCKS_PER_CHUNK_LOG)
		elog(ERROR, "LFC: Invalid chunk size log: %u", fcs->chunk_size_log);

	snapshot_blocks = (size_t) fcs->n_chunks << fcs_chunk_size_log;
	if (sizeof(FileCacheState) + (size_t) fcs->n_chunks * sizeof(BufferTag)
		+ (snapshot_blocks + 7) / 8 != fcs_size)
		elog(ERROR, "LFC: Invalid file cache state size: %zu", fcs_size);
	if (fcs->n_pages > snapshot_blocks)
		elog(ERROR, "LFC: Invalid file cache state page count: %u", fcs->n_pages);

	if (fcs->n_chunks == 0)
	{
		elog(LOG, "LFC: nothing to prewarm");
		return;
	}

	/* Restore a prefix of the offloaded state when this endpoint has a lower limit. */
	n_entries = Min(fcs->n_chunks, lfc_prewarm_limit);
	selected_blocks = n_entries << fcs_chunk_size_log;
	bitmap = FILE_CACHE_STATE_BITMAP(fcs);
	selected_pages = pg_popcount((const char *) bitmap, selected_blocks / 8);
	for (size_t i = selected_blocks & ~(size_t) 7; i < selected_blocks; i++)
		selected_pages += BITMAP_ISSET(bitmap, i) != 0;
	if (selected_pages > fcs->n_pages ||
		(n_entries == fcs->n_chunks && selected_pages != fcs->n_pages))
		elog(ERROR, "LFC: Invalid file cache state page count: %u", fcs->n_pages);

	if (lfc_static_envelope.present && selected_pages > lfc_static_envelope.task_pages_max)
		elog(ERROR,"original prewarm task page budget exceeded");
	task = palloc0(sizeof(*task));
	LWLockAcquire(lfc_lock, LW_EXCLUSIVE);

	if (!lfc_prewarm_may_start_locked(reservation))
	{
		LWLockRelease(lfc_lock);
		elog(ERROR, "LFC: skip prewarm because another prewarm is still active");
	}

	/* Do not prewarm more entries than LFC limit */
	if (lfc_ctl->limit <= lfc_ctl->size)
	{
		elog(LOG, "LFC: skip prewarm because LFC is already filled");
		LWLockRelease(lfc_lock);
		pfree(task);
		return;
	}

	PG_ENSURE_ERROR_CLEANUP(lfc_prewarm_error_cleanup, PointerGetDatum(task));
	{
		lfc_prewarm_activate_locked(task, reservation);
		/*
		 * 目标只消费已验证的前缀，因此DSM也只承担该前缀的实际成本。来源
		 * chunk粒度可能与当前配置不同，不能用依赖lfc_blocks_per_chunk的
		 * SIZE_FOR_CHUNKS宏；bitmap必须从来源尾部复制到新n_chunks之后。
		 */
		selected_size = sizeof(FileCacheState) + n_entries * sizeof(BufferTag)
			+ (selected_blocks + 7) / 8;
		NEON_INJECTION_POINT("neon-lfc-prewarm-before-dsm-create");
		if (!lfc_task_start_resources(&lfc_ctl->prewarm_identity, task->task_sequence))
			elog(ERROR, "LFC: original prewarm resource phase changed");
		task->dsm_creation_unknown = true;
		seg = dsm_create(selected_size + (provider == NULL ? 0 : provider->length), 0);
		task->segment = seg;
		task->dsm_creation_unknown = false;
		selected = (FileCacheState *) dsm_segment_address(seg);
		memcpy(selected, fcs, sizeof(FileCacheState) + n_entries * sizeof(BufferTag));
		SET_VARSIZE(selected, selected_size);
		selected->n_chunks = n_entries;
		selected->n_pages = selected_pages;
		selected_bitmap = FILE_CACHE_STATE_BITMAP(selected);
		memcpy(selected_bitmap, bitmap, (selected_blocks + 7) / 8);
		if (selected_blocks % 8 != 0)
			selected_bitmap[selected_blocks / 8] &= (1U << (selected_blocks % 8)) - 1;
		if (provider != NULL)
		{
			task->provider_data = (uint8_t *) selected + selected_size;
			task->provider_bytes = provider->length;
			memcpy(task->provider_data, provider->bytes, provider->length);
		}
		NEON_INJECTION_POINT("neon-lfc-prewarm-after-dsm-create");
		if (!lfc_task_run(&lfc_ctl->prewarm_identity, task->task_sequence))
			elog(ERROR, "LFC: original prewarm execution identity changed");

		/*
		 * 原身份已在可能分配前进入不可过期阶段。分配及初始化成功后，才
		 * 在原锁内发布 DSM/worker 统计；分配结果未知时由清理路径保留原
		 * 任务，不能靠 ResourceOwner 最终清理的假定开放后继。锁内分配也
		 * 避免多个后端并发占用同一个预热任务的额外 DSM。
		 */
		lfc_ctl->n_prewarm_entries = n_entries;
		lfc_ctl->n_prewarm_workers = n_workers;
		lfc_ctl->prewarm_active = true;
		lfc_ctl->prewarm_canceled = false;
		lfc_ctl->prewarm_batch = prewarm_batch;

        lfc_ctl->prewarm_rate_bytes = (uint64) lfc_prewarm_rate_kb * 1024;
        lfc_ctl->prewarm_deadline_us = 0;
        if (lfc_static_envelope.present)
        {
            uint64 budget_rate = (uint64) lfc_static_envelope.requests_per_second_max * BLCKSZ;
            if (lfc_ctl->prewarm_rate_bytes == 0 || lfc_ctl->prewarm_rate_bytes > budget_rate)
                lfc_ctl->prewarm_rate_bytes = budget_rate;
            lfc_ctl->prewarm_deadline_us = lfc_prewarm_now_us() +
                (uint64) lfc_static_envelope.task_lifetime_ms_max * 1000;
        }
		lfc_ctl->prewarm_next_request_us = 0;
		lfc_ctl->total_prewarm_pages = selected_pages;
		lfc_ctl->prewarm_lfc_state_handle = dsm_segment_handle(seg);
		lfc_ctl->prewarm_cache_generation = lfc_ctl->generation;
		memset(lfc_ctl->prewarm_workers, 0, n_workers*sizeof(PrewarmWorkerState));
		task->published = true;
		arguments.version = provider != NULL ? 3 : (lfc_static_envelope.present ? 2 : 1);
		arguments.provider_bytes = task->provider_bytes;
		arguments.communicator_slots = lfc_static_envelope.present ? prewarm_batch : 0;
		arguments.workers = n_workers;
		arguments.entries = n_entries;
		arguments.batch = prewarm_batch;
		arguments.manifest = dsm_segment_handle(seg);
		arguments.sequence = task->task_sequence;
		arguments.cache_generation = lfc_ctl->generation;

		LWLockRelease(lfc_lock);
		NEON_INJECTION_POINT("neon-lfc-prewarm-after-publish");

		/* Spawn background workers */
		for (uint32 i = 0; i < n_workers; i++)
		{
			BackgroundWorker worker = {0};

			worker.bgw_flags = BGWORKER_SHMEM_ACCESS;
			worker.bgw_start_time = BgWorkerStart_ConsistentState;
			worker.bgw_restart_time = BGW_NEVER_RESTART;
			strlcpy(worker.bgw_library_name, NEON_LFC_PREWARM_LIBRARY,
					sizeof(worker.bgw_library_name));
			strcpy(worker.bgw_function_name, "lfc_prewarm_main");
			snprintf(worker.bgw_name, BGW_MAXLEN, "LFC prewarm worker %d", i+1);
			strcpy(worker.bgw_type, "LFC prewarm worker");
			worker.bgw_main_arg = Int32GetDatum(i);
			arguments.worker_id = i;
			memcpy(worker.bgw_extra, &arguments, sizeof(arguments));
			/* must set notify PID to wait for shutdown */
			worker.bgw_notify_pid = MyProcPid;

			/* 核心 API 在共享注册后才 palloc 句柄；该间隙 OOM 不能假装未注册。 */
			HOLD_INTERRUPTS();
			task->registration_unknown = true;
			if (!RegisterDynamicBackgroundWorker(&worker, &task->workers[i]))
			{
				task->registration_unknown = false;
				ereport(ERROR,
						(errcode(ERRCODE_INSUFFICIENT_RESOURCES),
						 errmsg("LFC: registering dynamic bgworker prewarm failed"),
						 errhint("Consider increasing the configuration parameter \"%s\".", "max_worker_processes")));
			}
			task->registered++;
			task->registration_unknown = false;
			RESUME_INTERRUPTS();
			CHECK_FOR_INTERRUPTS();
			NEON_INJECTION_POINT("neon-lfc-prewarm-after-register");
		}

		for (uint32 i = 0; i < n_workers; i++)
		{
			/* 网络等待中的 Worker 不一定再检查 LFC 标志。父查询持续检查
			 * 原缓存/任务，再由原清理路径终止确切 BGW 句柄，关闭后不挂死。 */
			for (;;)
			{
				bool current;
				pid_t pid;
				BgwHandleStatus status;

				CHECK_FOR_INTERRUPTS();
				ResetLatch(MyLatch);
				LWLockAcquire(lfc_lock, LW_SHARED);
				current = (lfc_ctl->prewarm_deadline_us == 0 || lfc_prewarm_now_us() < lfc_ctl->prewarm_deadline_us) &&
					lfc_ctl->prewarm_identity.sequence == arguments.sequence &&
					lfc_ctl->prewarm_cache_generation == arguments.cache_generation &&
					lfc_ctl->generation == arguments.cache_generation &&
					LFC_ENABLED() && !lfc_ctl->prewarm_canceled;
				LWLockRelease(lfc_lock);
				if (!current)
					ereport(ERROR,
							(errcode(ERRCODE_QUERY_CANCELED),
							 errmsg("LFC: original prewarm cache allocation was canceled")));
				status = GetBackgroundWorkerPid(task->workers[i], &pid);
				if (status == BGWH_STOPPED)
					break;
				if (status == BGWH_POSTMASTER_DIED)
					elog(ERROR, "LFC: prewarm worker shutdown is unconfirmed");
				WaitLatch(MyLatch, WL_LATCH_SET | WL_TIMEOUT | WL_EXIT_ON_PM_DEATH,
						  50L, PG_WAIT_EXTENSION);
			}

			/* 等待退出时不持LFC锁；退出后在同一临界区检查并补记异常终态。 */
			LWLockAcquire(lfc_lock, LW_EXCLUSIVE);
			if (!lfc_ctl->prewarm_workers[i].completed)
			{
				LWLockRelease(lfc_lock);
				elog(ERROR, "LFC: prewarm worker %d failed", i+1);
			}
			LWLockRelease(lfc_lock);
		}
		lfc_prewarm_detach_manifest(task);

		LWLockAcquire(lfc_lock, LW_EXCLUSIVE);
		lfc_prewarm_finish_identity_locked(task, true, true);
		if (lfc_ctl->prewarm_active)
			elog(ERROR, "LFC: original prewarm completion remains unconfirmed");
		if (receipt != NULL)
			lfc_prewarm_capture_locked(task->task_sequence, receipt);
		task->published = false;
		LWLockRelease(lfc_lock);
	}
	PG_END_ENSURE_ERROR_CLEANUP(lfc_prewarm_error_cleanup, PointerGetDatum(task));
	for (uint32 i = 0; i < task->registered; i++)
		pfree(task->workers[i]);
	pfree(task);
}

void
lfc_prewarm(FileCacheState* fcs, uint32 n_workers)
{
    if (lfc_static_envelope.present || lfc_cache_allocation_control)
    {
        ereport(ERROR,(errcode(ERRCODE_OBJECT_NOT_IN_PREREQUISITE_STATE),errmsg("managed prewarm requires original task entry")));
    }
	lfc_prewarm_run(fcs, n_workers, 0, NULL, NULL);
}

/* 请求许可短暂持原锁，网络和等待均在锁外；取消最长等待 50ms 后复核。
 * 不预发未来许可：暂停/调度延迟后，每个等待者重新竞争，避免追赶突发。 */
static bool
lfc_prewarm_throttle(void)
{
	instr_time now;
	uint64 now_us, dispatch_us;
	LfcPrewarmSlotResult slot;

	for (;;)
	{
		CHECK_FOR_INTERRUPTS();
		ResetLatch(MyLatch);
		LWLockAcquire(lfc_lock, LW_EXCLUSIVE);
		if (lfc_ctl->prewarm_canceled || !lfc_ctl->prewarm_active ||
			(AmPrewarmWorker && !lfc_prewarm_worker_current_locked()))
		{
			LWLockRelease(lfc_lock);
			return false;
		}
		INSTR_TIME_SET_CURRENT(now);
		now_us = (uint64) INSTR_TIME_GET_MICROSEC(now);
		slot = lfc_prewarm_try_slot(now_us, lfc_ctl->prewarm_rate_bytes, BLCKSZ,
									 &lfc_ctl->prewarm_next_request_us, &dispatch_us);
		if (slot == LFC_PREWARM_SLOT_INVALID)
			lfc_ctl->prewarm_canceled = true;
		LWLockRelease(lfc_lock);
		if (slot == LFC_PREWARM_SLOT_INVALID)
			return false;
		if (slot == LFC_PREWARM_SLOT_READY)
			return true;
		WaitLatch(MyLatch, WL_LATCH_SET | WL_TIMEOUT | WL_EXIT_ON_PM_DEATH,
				  (long) Min((dispatch_us - now_us) / 1000 + 1, (uint64) 50),
				  PG_WAIT_EXTENSION);
	}
}

/* 发送和接收使用同一有界分区游标，稀疏位图不能越入其他 worker 的 chunk。 */
static bool
lfc_prewarm_next_page(const uint8 *bitmap, size_t max_pages, size_t chunk_log,
					 size_t workers, uint32 worker, size_t *index)
{
	while (*index < max_pages)
	{
		size_t chunk = *index >> chunk_log;

		if (chunk % workers != worker)
			*index = (chunk + 1) << chunk_log;
		else if (BITMAP_ISSET(bitmap, *index))
			return true;
		else
			(*index)++;
	}
	return false;
}

static bool
lfc_prewarm_is_canceled(void)
{
	bool canceled;

	LWLockAcquire(lfc_lock, LW_SHARED);
	canceled = !lfc_prewarm_worker_current_locked();
	LWLockRelease(lfc_lock);
	return canceled;
}

void
lfc_prewarm_main(Datum main_arg)
{
	size_t snd_idx = 0, rcv_idx = 0;
	size_t n_sent = 0, n_received = 0, successful_replies = 0;
	size_t fcs_chunk_size_log;
	size_t max_prefetch_pages;
	size_t prewarm_batch;
	size_t n_workers;
	dsm_segment *seg;
	FileCacheState* fcs;
	uint8* bitmap;
	BufferTag tag;
	PrewarmWorkerState* ws;
	uint32 worker_id = DatumGetInt32(main_arg);
	LfcPrewarmWorkerArguments arguments;
	LfcProviderBundle provider;
	uint64 deadline = 0;
	bool provider_confirmed = true;

	AmPrewarmWorker = true;

	pqsignal(SIGTERM, die);
	BackgroundWorkerUnblockSignals();

	memcpy(&arguments, MyBgworkerEntry->bgw_extra, sizeof(arguments));
	if (arguments.version < 1 || arguments.version > 3 || arguments.worker_id != worker_id ||
		arguments.workers == 0 || arguments.workers > MAX_PREWARM_WORKERS ||
		worker_id >= arguments.workers || arguments.entries == 0 || arguments.batch == 0 ||
		(arguments.version == 3) != (arguments.provider_bytes != 0))
		elog(ERROR, "LFC: invalid original prewarm worker arguments");
	lfc_worker_sequence = arguments.sequence;
	lfc_worker_cache_generation = arguments.cache_generation;
	LWLockAcquire(lfc_lock, LW_SHARED);
	if (!lfc_prewarm_worker_current_locked() ||
		lfc_ctl->prewarm_lfc_state_handle != arguments.manifest ||
		lfc_ctl->n_prewarm_entries != arguments.entries ||
		lfc_ctl->n_prewarm_workers != arguments.workers ||
		lfc_ctl->prewarm_batch != arguments.batch)
	{
		LWLockRelease(lfc_lock);
		return; /* 已退役的注册记录不能附着后继 DSM 或写入新代缓存。 */
	}
	deadline = lfc_ctl->prewarm_deadline_us;
	LWLockRelease(lfc_lock);
	/* 无数据库连接的 BGW 也须拥有原同步 pin/DSM 的错误和退出清理。 */
	if (CurrentResourceOwner == NULL)
		CreateAuxProcessResourceOwner();

    if (arguments.version >= 2)
    {
        if (!lfc_static_envelope.present || !lfc_static_envelope.enabled ||
            arguments.communicator_slots != arguments.batch || arguments.batch > lfc_static_envelope.batch_pages_max ||
            arguments.workers > lfc_static_envelope.workers_max)
            elog(ERROR,"original worker static envelope differs");
        communicator_prepare_prewarm(arguments.communicator_slots);
    }
    else if (lfc_static_envelope.present || arguments.communicator_slots != 0)
    {
        elog(ERROR,"legacy worker cannot borrow a managed static envelope");
    }
	communicator_init();
	seg = dsm_attach(arguments.manifest);
	if (seg == NULL)
		ereport(ERROR,
				(errcode(ERRCODE_OBJECT_NOT_IN_PREREQUISITE_STATE),
				 errmsg("could not map dynamic shared memory segment")));

	fcs = (FileCacheState*) dsm_segment_address(seg);
	prewarm_batch = arguments.batch;
	fcs_chunk_size_log = fcs->chunk_size_log;
	n_workers = arguments.workers;
	if (n_workers == 0 || worker_id >= n_workers)
		elog(ERROR, "LFC: invalid original prewarm worker identity");
	if (fcs->magic != FILE_CACHE_STATE_MAGIC || fcs->n_chunks != arguments.entries ||
		fcs_chunk_size_log > MAX_BLOCKS_PER_CHUNK_LOG ||
		VARSIZE(fcs) != sizeof(FileCacheState) + arguments.entries * sizeof(BufferTag) +
			(((size_t) arguments.entries << fcs_chunk_size_log) + 7) / 8)
		elog(ERROR, "LFC: original prewarm manifest differs from registration");
	if (arguments.version == 3)
	{
		size_t manifest = VARSIZE(fcs);
		size_t mapped = dsm_segment_map_length(seg);
		if (deadline == 0 || mapped < manifest || mapped - manifest < arguments.provider_bytes ||
			!lfc_provider_read_bundle((const uint8_t *) fcs + manifest, arguments.provider_bytes,
									  n_workers, MAX_SHARDS, &provider))
			elog(ERROR, "original prewarm provider credentials differ from registration");
		pageserver_bind_prewarm(&provider, worker_id);
	}
	max_prefetch_pages = (size_t) arguments.entries << fcs_chunk_size_log;
	ws = &lfc_ctl->prewarm_workers[worker_id];
	bitmap = FILE_CACHE_STATE_BITMAP(fcs);

	/* enable prefetch in LFC */
	lfc_store_prefetch_result = true;
	lfc_do_prewarm = true; /* Flag for lfc_prefetch preventing replacement of existed entries if LFC cache is full */

	elog(LOG, "LFC: worker %d start prewarming", worker_id);
	while (!lfc_prewarm_is_canceled())
	{
		CHECK_FOR_INTERRUPTS();
		if (n_sent - n_received < prewarm_batch &&
			lfc_prewarm_next_page(bitmap, max_prefetch_pages, fcs_chunk_size_log,
								 n_workers, worker_id, &snd_idx))
		{
			tag = fcs->chunks[snd_idx >> fcs_chunk_size_log];
			tag.blockNum += snd_idx & (((size_t) 1 << fcs_chunk_size_log) - 1);
			if (!BufferTagIsValid(&tag))
				elog(ERROR, "LFC: Invalid buffer tag: %u", tag.blockNum);
			if (!lfc_cache_contains(BufTagGetNRelFileInfo(tag), tag.forkNum, tag.blockNum))
			{
				if (!lfc_prewarm_throttle())
					break;
				(void)communicator_prefetch_register_bufferv(tag, NULL, 1, NULL);
				n_sent++;
			}
			else
			{
				LWLockAcquire(lfc_lock, LW_EXCLUSIVE);
				if (!lfc_prewarm_worker_current_locked())
				{
					LWLockRelease(lfc_lock);
					break;
				}
				ws->skipped_pages++;
				/* 小 chunk 的相邻 worker 可共享同一 bitmap 字节，RMW 必须串行。 */
				BITMAP_CLR(bitmap, snd_idx);
				LWLockRelease(lfc_lock);
			}
			snd_idx++;
			continue;
		}
		if (n_received < n_sent)
		{
			LfcReadCompletion received;

			if (!lfc_prewarm_next_page(bitmap, max_prefetch_pages, fcs_chunk_size_log,
									 n_workers, worker_id, &rcv_idx) || rcv_idx >= snd_idx)
				elog(ERROR, "LFC: prewarm receive differs from original requests");
			tag = fcs->chunks[rcv_idx >> fcs_chunk_size_log];
			tag.blockNum += rcv_idx & (((size_t) 1 << fcs_chunk_size_log) - 1);
			received = communicator_prewarm_receive(tag);
			if (received != LFC_READ_UNCONFIRMED)
				successful_replies++;
			LWLockAcquire(lfc_lock, LW_EXCLUSIVE);
			if (!lfc_prewarm_worker_current_locked())
			{
				LWLockRelease(lfc_lock);
				break;
			}
			if (received == LFC_READ_INSTALLED)
				ws->prewarmed_pages += 1;
			else
				ws->skipped_pages += 1;
			LWLockRelease(lfc_lock);
			rcv_idx += 1;
			n_received += 1;
		}
		else
			break;
	}
	/* No need to perform prefetch cleanup here because prewarm worker will be terminated and
	 * connection to PS dropped just after return from this function.
	 */
	Assert(n_sent == n_received || lfc_prewarm_is_canceled());
	if (arguments.version == 3)
		provider_confirmed = n_sent == n_received && n_sent == successful_replies &&
			!lfc_prewarm_is_canceled() && pageserver_finish_prewarm(deadline);
	/* 收到/处理请求不等于页面已入缓存；日志使用原实际 loaded/skipped 计数。 */
	elog(LOG, "LFC: worker %d complete prewarming: loaded %u pages, skipped %u pages",
		 worker_id, ws->prewarmed_pages, ws->skipped_pages);
	/*
	 * 最后的完成标记在原锁下发布，同时使此前累计的页数对持共享锁的
	 * 终态观察可见；逐页I/O和预取循环不增加持锁范围。
	 */
	LWLockAcquire(lfc_lock, LW_EXCLUSIVE);
	if (lfc_ctl->prewarm_identity.sequence == arguments.sequence &&
		lfc_ctl->prewarm_cache_generation == arguments.cache_generation)
	{
		/* An exact PageServer response was matched for each requested page
		 * before ending this worker. Protocol 2 does not echo request identity. */
		if (lfc_prewarm_worker_current_locked() && provider_confirmed &&
			(n_sent == 0 || neon_protocol_version >= 3) &&
			n_sent == successful_replies && n_sent == n_received &&
			n_sent <= UINT32_MAX && communicator_prewarm_response_set_intact())
		{
			ws->confirmed_reads = (uint32) successful_replies;
			ws->readback_sealed = true;
		}
		ws->completed = GetCurrentTimestamp();
	}
	LWLockRelease(lfc_lock);
}

void
lfc_invalidate(NRelFileInfo rinfo, ForkNumber forkNum, BlockNumber nblocks)
{
	BufferTag	tag;
	FileCacheEntry *entry;
	uint32		hash;

	if (lfc_maybe_disabled())	/* fast exit if file cache is disabled */
		return;

	CopyNRelFileInfoToBufTag(tag, rinfo);
	tag.forkNum = forkNum;

	CriticalAssert(BufTagGetRelNumber(&tag) != InvalidRelFileNumber);

	LWLockAcquire(lfc_lock, LW_EXCLUSIVE);
	if (LFC_ENABLED())
	{
		for (BlockNumber blkno = 0; blkno < nblocks; blkno += lfc_blocks_per_chunk)
		{
			tag.blockNum = blkno;
			hash = get_hash_value(lfc_hash, &tag);
			entry = hash_search_with_hash_value(lfc_hash, &tag, hash, HASH_FIND, NULL);
			if (entry != NULL)
			{
				for (int i = 0; i < lfc_blocks_per_chunk; i++)
				{
					if (GET_STATE(entry, i) == AVAILABLE)
					{
						lfc_ctl->used_pages -= 1;
						SET_STATE(entry, i, UNAVAILABLE);
					}
				}
			}
		}
	}
	LWLockRelease(lfc_lock);
}

/*
 * Check if page is present in the cache.
 * Returns true if page is found in local cache.
 */
bool
lfc_cache_contains(NRelFileInfo rinfo, ForkNumber forkNum, BlockNumber blkno)
{
	BufferTag	tag;
	FileCacheEntry *entry;
	int			chunk_offs = BLOCK_TO_CHUNK_OFF(blkno);
	bool		found = false;
	uint32		hash;

	if (lfc_maybe_disabled())	/* fast exit if file cache is disabled */
		return false;

	CopyNRelFileInfoToBufTag(tag, rinfo);
	tag.forkNum = forkNum;
	tag.blockNum = blkno - chunk_offs;

	CriticalAssert(BufTagGetRelNumber(&tag) != InvalidRelFileNumber);
	hash = get_hash_value(lfc_hash, &tag);

	LWLockAcquire(lfc_lock, LW_SHARED);
	if (LFC_ENABLED())
	{
		entry = hash_search_with_hash_value(lfc_hash, &tag, hash, HASH_FIND, NULL);
		found = entry != NULL && GET_STATE(entry, chunk_offs) != UNAVAILABLE;
	}
	LWLockRelease(lfc_lock);
	return found;
}

/*
 * Check if page is present in the cache.
 * Returns true if page is found in local cache.
 */
int
lfc_cache_containsv(NRelFileInfo rinfo, ForkNumber forkNum, BlockNumber blkno,
					int nblocks, bits8 *bitmap)
{
	BufferTag	tag;
	FileCacheEntry *entry;
	uint32		chunk_offs;
	int			found = 0;
	uint32		hash;
	int			i = 0;

	if (lfc_maybe_disabled())	/* fast exit if file cache is disabled */
		return 0;

	CopyNRelFileInfoToBufTag(tag, rinfo);
	tag.forkNum = forkNum;

	CriticalAssert(BufTagGetRelNumber(&tag) != InvalidRelFileNumber);

	chunk_offs = BLOCK_TO_CHUNK_OFF(blkno);
	tag.blockNum = blkno - chunk_offs;
	hash = get_hash_value(lfc_hash, &tag);

	LWLockAcquire(lfc_lock, LW_SHARED);

	if (!LFC_ENABLED())
	{
		LWLockRelease(lfc_lock);
		return 0;
	}
	while (true)
	{
		int		this_chunk = Min(nblocks - i, lfc_blocks_per_chunk - chunk_offs);
		entry = hash_search_with_hash_value(lfc_hash, &tag, hash, HASH_FIND, NULL);

		if (entry != NULL)
		{
			for (; chunk_offs < lfc_blocks_per_chunk && i < nblocks; chunk_offs++, i++)
			{
				if (GET_STATE(entry, chunk_offs) != UNAVAILABLE)
				{
					BITMAP_SET(bitmap, i);
					found++;
				}
			}
		}
		else
		{
			i += this_chunk;
		}
		/*
		 * Break out of the iteration before doing expensive stuff for
		 * a next iteration
		 */
		if (i >= nblocks)
			break;

		/*
		 * Prepare for the next iteration. We don't unlock here, as that'd
		 * probably be more expensive than the gains it'd get us.
		 */
		chunk_offs = BLOCK_TO_CHUNK_OFF(blkno + i);
		tag.blockNum = (blkno + i) - chunk_offs;
		hash = get_hash_value(lfc_hash, &tag);
	}

	LWLockRelease(lfc_lock);

#ifdef USE_ASSERT_CHECKING
	{
		int count = 0;

		for (int j = 0; j < nblocks; j++)
		{
			if (BITMAP_ISSET(bitmap, j))
				count++;
		}

		Assert(count == found);
	}
#endif

	return found;
}

#if PG_MAJORVERSION_NUM >= 16
static PGIOAlignedBlock voidblock = {0};
#else
static PGAlignedBlock voidblock = {0};
#endif
#define SCRIBBLEPAGE (&voidblock.data)

/*
 * Try to read pages from local cache.
 * Returns the number of pages read from the local cache, and sets bits in
 * 'mask' for the pages which were read. This may scribble over buffers not
 * marked in 'mask', so be careful with operation ordering.
 *
 * In case of error local file cache is disabled (lfc->limit is set to zero),
 * and -1 is returned.
 *
 * If the mask argument is supplied, we'll only try to read those pages which
 * don't have their bits set on entry. At exit, pages which were successfully
 * read from LFC will have their bits set.
 */
int
lfc_readv_select(NRelFileInfo rinfo, ForkNumber forkNum, BlockNumber blkno,
				 void **buffers, BlockNumber nblocks, bits8 *mask)
{
	BufferTag	tag;
	FileCacheEntry *entry;
	ssize_t		rc;
	uint32		hash;
	uint64		generation;
	uint32		entry_offset;
	int			blocks_read = 0;
	int			buf_offset = 0;

	if (lfc_maybe_disabled())	/* fast exit if file cache is disabled */
		return -1;
	if (!lfc_prepare_access())
		return -1;

	CopyNRelFileInfoToBufTag(tag, rinfo);
	tag.forkNum = forkNum;

	CriticalAssert(BufTagGetRelNumber(&tag) != InvalidRelFileNumber);

	/* Update working set size estimate for the blocks */
	for (int i = 0; i < nblocks; i++)
	{
		tag.blockNum = blkno + i;
		addSHLL(&lfc_ctl->wss_estimation, hash_bytes((uint8_t const*)&tag, sizeof(tag)));
	}

	/*
	 * For every chunk that has blocks we're interested in, we
	 * 1. get the chunk header
	 * 2. Check if the chunk actually has the blocks we're interested in
	 * 3. Read the blocks we're looking for (in one preadv), assuming they exist
	 * 4. Update the statistics for the read call.
	 *
	 * If there is an error, we do an early return.
	 */
	while (nblocks > 0)
	{
		struct iovec iov[PG_IOV_MAX];
		uint8	chunk_mask[MAX_BLOCKS_PER_CHUNK / 8] = {0};
		int		chunk_offs = BLOCK_TO_CHUNK_OFF(blkno);
		int		blocks_in_chunk = Min(nblocks, lfc_blocks_per_chunk - chunk_offs);
		int		iteration_hits = 0;
		int		iteration_misses = 0;
		uint64	io_time_us = 0;
		int		n_blocks_to_read = 0;
		int		iov_last_used = 0;
		int		first_block_in_chunk_read = -1;
		ConditionVariable* cv;

		Assert(blocks_in_chunk > 0);

		for (int i = 0; i < blocks_in_chunk; i++)
		{
			iov[i].iov_len = BLCKSZ;
			/* mask not set = we must do work */
			if (!BITMAP_ISSET(mask, buf_offset + i))
			{
				iov[i].iov_base = buffers[buf_offset + i];
				n_blocks_to_read++;
				iov_last_used = i + 1;

				if (first_block_in_chunk_read == -1)
				{
					first_block_in_chunk_read = i;
				}
			}
			/* mask set = we must do no work */
			else
			{
				/* don't scribble on pages we weren't requested to write to */
				iov[i].iov_base = SCRIBBLEPAGE;
			}
		}

		/* shortcut IO */
		if (n_blocks_to_read == 0)
		{
			buf_offset += blocks_in_chunk;
			nblocks -= blocks_in_chunk;
			blkno += blocks_in_chunk;
			continue;
		}

		/*
		 * The effective iov size must be >= the number of blocks we're about
		 * to read.
		 */
		Assert(iov_last_used - first_block_in_chunk_read >= n_blocks_to_read);

		tag.blockNum = blkno - chunk_offs;
		hash = get_hash_value(lfc_hash, &tag);
		cv = &lfc_ctl->cv[hash % N_COND_VARS];

		LWLockAcquire(lfc_lock, LW_EXCLUSIVE);

		/* We can return the blocks we've read before LFC got disabled;
		 * assuming we read any. */
		if (!LFC_ENABLED() || !lfc_ensure_opened())
		{
			LWLockRelease(lfc_lock);
			return blocks_read;
		}

		entry = hash_search_with_hash_value(lfc_hash, &tag, hash, HASH_FIND, NULL);
		if (entry == NULL)
		{
			/* Pages are not cached */
			lfc_ctl->misses += blocks_in_chunk;
			pgBufferUsage.file_cache.misses += blocks_in_chunk;
			LWLockRelease(lfc_lock);

			buf_offset += blocks_in_chunk;
			nblocks -= blocks_in_chunk;
			blkno += blocks_in_chunk;

			continue;
		}

		/* Unlink entry from LRU list to pin it for the duration of IO operation */
		if (entry->access_count++ == 0)
		{
			lfc_ctl->pinned += 1;
			dlist_delete(&entry->list_node);
		}
		generation = lfc_ctl->generation;
		entry_offset = entry->offset;
		lfc_begin_access();

		for (int i = first_block_in_chunk_read; i < iov_last_used; i++)
		{
			FileCacheBlockState state = UNAVAILABLE;
			bool sleeping = false;

			/* no need to work on something we're not interested in */
			if (BITMAP_ISSET(mask, buf_offset + i))
				continue;

			while (lfc_ctl->generation == generation && LFC_ENABLED())
			{
				state = GET_STATE(entry, chunk_offs + i);
				if (state == PENDING) {
					SET_STATE(entry, chunk_offs + i, REQUESTED);
				} else if (state != REQUESTED) {
					break;
				}
				if (!sleeping)
				{
					ConditionVariablePrepareToSleep(cv);
					sleeping = true;
				}
				LWLockRelease(lfc_lock);
				ConditionVariableTimedSleep(cv, CV_WAIT_TIMEOUT, WAIT_EVENT_NEON_LFC_CV_WAIT);
				LWLockAcquire(lfc_lock, LW_EXCLUSIVE);
			}
			if (sleeping)
			{
				ConditionVariableCancelSleep();
			}
			if (state == AVAILABLE)
			{
				BITMAP_SET(chunk_mask, i);
				iteration_hits++;
			}
			else
				iteration_misses++;
		}
		if (lfc_ctl->generation != generation || !LFC_ENABLED())
		{
			lfc_end_access(false);
			LWLockRelease(lfc_lock);
			return -1;
		}
		if (iteration_hits != 0)
			lfc_begin_io();
		LWLockRelease(lfc_lock);

		Assert(iteration_hits + iteration_misses > 0);

		if (iteration_hits != 0)
		{
			/* chunk offset (#
			   of pages) into the LFC file */
			off_t	first_read_offset = (off_t) entry_offset * lfc_blocks_per_chunk;
			int		nwrite = iov_last_used - first_block_in_chunk_read;
			/* offset of first IOV */
			first_read_offset += chunk_offs + first_block_in_chunk_read;

			pgstat_report_wait_start(WAIT_EVENT_NEON_LFC_READ);
			NEON_INJECTION_POINT("neon-lfc-before-read-io");

			/* Read only the blocks we're interested in, limiting */
			rc = preadv(lfc_desc, &iov[first_block_in_chunk_read],
						nwrite, first_read_offset * BLCKSZ);
			pgstat_report_wait_end();

			if (rc != (BLCKSZ * nwrite))
			{
				lfc_disable("read");
				LWLockAcquire(lfc_lock, LW_EXCLUSIVE);
				lfc_end_access(true);
				LWLockRelease(lfc_lock);
				return -1;
			}
		}

		/* Place entry to the head of LRU list */
		LWLockAcquire(lfc_lock, LW_EXCLUSIVE);

		if (lfc_ctl->generation == generation && LFC_ENABLED())
		{
			CriticalAssert(LFC_ENABLED());
			lfc_ctl->hits += iteration_hits;
			lfc_ctl->misses += iteration_misses;
			pgBufferUsage.file_cache.hits += iteration_hits;
			pgBufferUsage.file_cache.misses += iteration_misses;

			if (iteration_hits)
			{
				lfc_ctl->time_read += io_time_us;
				inc_page_cache_read_wait(io_time_us);
				/*
				 * We successfully read the pages we know were valid when we
				 * started reading; now mark those pages as read
				 */
				for (int i = first_block_in_chunk_read; i < iov_last_used; i++)
				{
					if (BITMAP_ISSET(chunk_mask, i))
						BITMAP_SET(mask, buf_offset + i);
				}
			}

			CriticalAssert(entry->access_count > 0);
			if (--entry->access_count == 0)
			{
				lfc_ctl->pinned -= 1;
				dlist_push_tail(&lfc_ctl->lru, &entry->list_node);
			}
		}
		else
		{
			/* generation mismatch, assume error condition */
			lfc_end_access(iteration_hits != 0);
			LWLockRelease(lfc_lock);
			return -1;
		}

		lfc_end_access(iteration_hits != 0);
		LWLockRelease(lfc_lock);

		buf_offset += blocks_in_chunk;
		nblocks -= blocks_in_chunk;
		blkno += blocks_in_chunk;
		blocks_read += iteration_hits;
	}

	return blocks_read;
}

/*
 * Initialize new LFC hash entry, perform eviction if needed.
 * Returns false if there are no unpinned entries and chunk can not be added.
 */
static bool
lfc_init_new_entry(FileCacheEntry* entry, uint32 hash)
{
	/*-----------
	 * If the chunk wasn't already in the LFC then we have these
	 * options, in order of preference:
	 *
	 * Unless there is no space available, we can:
	 *  1. Use an entry from the `holes` list, and
	 *  2. Create a new entry.
	 * We can always, regardless of space in the LFC:
	 *  3. evict an entry from LRU, and
	 *  4. ignore the write operation (the least favorite option)
	 */
	if (lfc_ctl->used < lfc_ctl->limit)
	{
		if (!dlist_is_empty(&lfc_ctl->holes))
		{
			/* We can reuse a hole that was left behind when the LFC was shrunk previously */
			FileCacheEntry *hole = dlist_container(FileCacheEntry, list_node,
												   dlist_pop_head_node(&lfc_ctl->holes));
			uint32 offset = hole->offset;
			bool hole_found;

			hash_search_with_hash_value(lfc_hash, &hole->key,
										hole->hash, HASH_REMOVE, &hole_found);
			CriticalAssert(hole_found);

			lfc_ctl->used += 1;
			entry->offset = offset;			/* reuse the hole */
		}
		else
		{
			lfc_ctl->used += 1;
			entry->offset = lfc_ctl->size++;/* allocate new chunk at end
											 * of file */
		}
	}
	/*
	 * We've already used up all allocated LFC entries.
	 *
	 * If we can clear an entry from the LRU, do that.
	 * If we can't (e.g. because all other slots are being accessed)
	 * then we will remove this entry from the hash and continue
	 * on to the next chunk, as we may not exceed the limit.
	 *
	 * While prewarming LFC we do not want to replace existed entries,
	 * so we just stop prewarm is LFC cache is full.
	 */
	else if (!dlist_is_empty(&lfc_ctl->lru) && !lfc_do_prewarm)
	{
		/* Cache overflow: evict least recently used chunk */
		FileCacheEntry *victim = dlist_container(FileCacheEntry, list_node,
												 dlist_pop_head_node(&lfc_ctl->lru));

		for (int i = 0; i < lfc_blocks_per_chunk; i++)
		{
			bool is_page_cached = GET_STATE(victim, i) == AVAILABLE;
			lfc_ctl->used_pages -= is_page_cached;
			lfc_ctl->evicted_pages += is_page_cached;
		}

		CriticalAssert(victim->access_count == 0);
		entry->offset = victim->offset; /* grab victim's chunk */
		hash_search_with_hash_value(lfc_hash, &victim->key,
									victim->hash, HASH_REMOVE, NULL);
		neon_log(DEBUG2, "Swap file cache page");
	}
	else
	{
		/* Can't add this chunk - we don't have the space for it */
		hash_search_with_hash_value(lfc_hash, &entry->key, hash,
									HASH_REMOVE, NULL);
		lfc_ctl->prewarm_canceled = true; /* cancel prewarm if LFC limit is reached */
		return false;
	}

	entry->access_count = 1;
	entry->hash = hash;
	lfc_ctl->pinned += 1;

	for (int i = 0; i < lfc_blocks_per_chunk; i++)
		SET_STATE(entry, i, UNAVAILABLE);

	return true;
}

/*
 * Store received prefetch result in LFC cache.
 * Unlike lfc_read/lfc_write this call is is not protected by shared buffer lock.
 * So we should be ready that other backends will try to concurrently read or write this block.
 * We do not store prefetched block if it already exists in LFC or it's not_modified_since LSN is smaller
 * than current last written LSN (LwLSN).
 *
 * We can enforce correctness of storing page in LFC by the following steps:
 * 1. Check under LFC lock that page in not present in LFC.
 * 2. Check under LFC lock that LwLSN is not changed since prefetch request time (not_modified_since).
 * 3. Change page state to "Pending" under LFC lock to prevent all other backends to read or write this
 *    pages until this write is completed.
 * 4. Assume that some other backend creates new image of the page without reading it
 *    (because reads will be blocked because of 2). This version of the page is stored in shared buffer.
 *    Any attempt to throw away this page from shared buffer will be blocked, because Postgres first
 *    needs to save dirty page and write will be blocked because of 2.
 *    So any backend trying to access this page, will take it from shared buffer without accessing
 *    SMGR and LFC.
 * 5. After write completion we once again obtain LFC lock and wake-up all waiting backends.
 *    If there is some backend waiting to write new image of the page (4) then now it will be able to
 *    do it,overwriting old (prefetched) page image. As far as this write will be completed before
 *    shared buffer can be reassigned, not other backend can see old page image.
*/
bool
lfc_prefetch(NRelFileInfo rinfo, ForkNumber forknum, BlockNumber blkno,
			 const void* buffer, XLogRecPtr lsn)
{
	BufferTag	tag;
	FileCacheEntry *entry;
	ssize_t		rc;
	bool		found;
	bool		stored = false;
	uint32		hash;
	uint64		generation;
	uint32		entry_offset;
	instr_time io_start, io_end;
	ConditionVariable* cv;
	FileCacheBlockState state;
	XLogRecPtr lwlsn;

	int		chunk_offs = BLOCK_TO_CHUNK_OFF(blkno);

	if (lfc_maybe_disabled())	/* fast exit if file cache is disabled */
		return false;
	if (!lfc_prepare_access())
		return false;

	CopyNRelFileInfoToBufTag(tag, rinfo);
	CriticalAssert(BufTagGetRelNumber(&tag) != InvalidRelFileNumber);
	tag.forkNum = forknum;

	/* Update working set size estimate for the blocks */
	if (lfc_prewarm_update_ws_estimation)
	{
		tag.blockNum = blkno;
		addSHLL(&lfc_ctl->wss_estimation, hash_bytes((uint8_t const*)&tag, sizeof(tag)));
	}

	tag.blockNum = blkno - chunk_offs;
	hash = get_hash_value(lfc_hash, &tag);
	cv = &lfc_ctl->cv[hash % N_COND_VARS];

	LWLockAcquire(lfc_lock, LW_EXCLUSIVE);

	if (!LFC_ENABLED() ||
		(AmPrewarmWorker && !lfc_prewarm_worker_current_locked()) ||
		!lfc_ensure_opened())
	{
		LWLockRelease(lfc_lock);
		return false;
	}

	lwlsn = neon_get_lwlsn(rinfo, forknum, blkno);

	if (lwlsn > lsn)
	{
		elog(DEBUG1, "Skip LFC write for %u because LwLSN=%X/%X is greater than not_nodified_since LSN %X/%X",
			 blkno, LSN_FORMAT_ARGS(lwlsn), LSN_FORMAT_ARGS(lsn));
		LWLockRelease(lfc_lock);
		return false;
	}

	entry = hash_search_with_hash_value(lfc_hash, &tag, hash, HASH_ENTER, &found);
	if (found)
	{
		state = GET_STATE(entry, chunk_offs);
		if (state != UNAVAILABLE) {
			/* Do not rewrite existed LFC entry */
			LWLockRelease(lfc_lock);
			return false;
		}
		/*
		 * Unlink entry from LRU list to pin it for the duration of IO
		 * operation
		 */
		if (entry->access_count++ == 0)
		{
			lfc_ctl->pinned += 1;
			dlist_delete(&entry->list_node);
		}
	}
	else
	{
		if (!lfc_init_new_entry(entry, hash))
		{
			/*
			 * We can't process this chunk due to lack of space in LFC,
			 * so skip to the next one
			 */
			LWLockRelease(lfc_lock);
			return false;
		}
	}

	generation = lfc_ctl->generation;
	entry_offset = entry->offset;
	lfc_begin_access();

	SET_STATE(entry, chunk_offs, PENDING);

	lfc_begin_io();
	LWLockRelease(lfc_lock);

	pgstat_report_wait_start(WAIT_EVENT_NEON_LFC_WRITE);
	NEON_INJECTION_POINT("neon-lfc-before-prefetch-io");
	INSTR_TIME_SET_CURRENT(io_start);
	rc = pwrite(lfc_desc, buffer, BLCKSZ,
				((off_t) entry_offset * lfc_blocks_per_chunk + chunk_offs) * BLCKSZ);
	INSTR_TIME_SET_CURRENT(io_end);
	pgstat_report_wait_end();

	if (rc != BLCKSZ)
	{
		lfc_disable("write");
		LWLockAcquire(lfc_lock, LW_EXCLUSIVE);
		lfc_end_access(true);
		LWLockRelease(lfc_lock);
	}
	else
	{
		LWLockAcquire(lfc_lock, LW_EXCLUSIVE);

		if (lfc_ctl->generation == generation && LFC_ENABLED())
		{
			uint64	time_spent_us;
			CriticalAssert(LFC_ENABLED());
			/* Place entry to the head of LRU list */
			CriticalAssert(entry->access_count > 0);

			lfc_ctl->writes += 1;
			INSTR_TIME_SUBTRACT(io_start, io_end);
			time_spent_us = INSTR_TIME_GET_MICROSEC(io_start);
			lfc_ctl->time_write += time_spent_us;
			inc_page_cache_write_wait(time_spent_us);

			if (--entry->access_count == 0)
			{
				lfc_ctl->pinned -= 1;
				dlist_push_tail(&lfc_ctl->lru, &entry->list_node);
			}

			state = GET_STATE(entry, chunk_offs);
			if (state == REQUESTED) {
				ConditionVariableBroadcast(cv);
			}
			if (state != AVAILABLE)
			{
				lfc_ctl->used_pages += 1;
				SET_STATE(entry, chunk_offs, AVAILABLE);
			}
			stored = true;
		}
		lfc_end_access(true);
		LWLockRelease(lfc_lock);
	}
	/* 只有原代次实际发布页面才允许调用方标记 PRFSF_LFC。 */
	return stored;
}

/*
 * Put page in local file cache.
 * If cache is full then evict some other page.
 */
void
lfc_writev(NRelFileInfo rinfo, ForkNumber forkNum, BlockNumber blkno,
		   const void *const *buffers, BlockNumber nblocks)
{
	BufferTag	tag;
	FileCacheEntry *entry;
	ssize_t		rc;
	bool		found;
	uint32		hash;
	uint64		generation;
	uint32		entry_offset;
	int			buf_offset = 0;

	if (lfc_maybe_disabled())	/* fast exit if file cache is disabled */
		return;
	if (!lfc_prepare_access())
		return;

	CopyNRelFileInfoToBufTag(tag, rinfo);
	CriticalAssert(BufTagGetRelNumber(&tag) != InvalidRelFileNumber);
	tag.forkNum = forkNum;

	/* Update working set size estimate for the blocks */
	for (int i = 0; i < nblocks; i++)
	{
		tag.blockNum = blkno + i;
		addSHLL(&lfc_ctl->wss_estimation, hash_bytes((uint8_t const*)&tag, sizeof(tag)));
	}

	LWLockAcquire(lfc_lock, LW_EXCLUSIVE);

	if (!LFC_ENABLED() || !lfc_ensure_opened())
	{
		LWLockRelease(lfc_lock);
		return;
	}
	generation = lfc_ctl->generation;

	/*
	 * For every chunk that has blocks we're interested in, we
	 * 1. get the chunk header
	 * 2. Check if the chunk actually has the blocks we're interested in
	 * 3. Read the blocks we're looking for (in one preadv), assuming they exist
	 * 4. Update the statistics for the read call.
	 *
	 * If there is an error, we do an early return.
	 */
	while (nblocks > 0)
	{
		struct iovec iov[PG_IOV_MAX];
		int		chunk_offs = BLOCK_TO_CHUNK_OFF(blkno);
		int		blocks_in_chunk = Min(nblocks, lfc_blocks_per_chunk - chunk_offs);
		instr_time io_start, io_end;
		ConditionVariable* cv;

		Assert(blocks_in_chunk > 0);

		for (int i = 0; i < blocks_in_chunk; i++)
		{
			iov[i].iov_base = unconstify(void *, buffers[buf_offset + i]);
			iov[i].iov_len = BLCKSZ;
		}

		tag.blockNum = blkno - chunk_offs;
		hash = get_hash_value(lfc_hash, &tag);
		cv = &lfc_ctl->cv[hash % N_COND_VARS];

		entry = hash_search_with_hash_value(lfc_hash, &tag, hash, HASH_ENTER, &found);
		if (found)
		{
			/*
			 * Unlink entry from LRU list to pin it for the duration of IO
			 * operation
			 */
			if (entry->access_count++ == 0)
			{
				lfc_ctl->pinned += 1;
				dlist_delete(&entry->list_node);
			}
		}
		else
		{
			if (!lfc_init_new_entry(entry, hash))
			{
				/*
				 * We can't process this chunk due to lack of space in LFC,
				 * so skip to the next one
				 */
				blkno += blocks_in_chunk;
				buf_offset += blocks_in_chunk;
				nblocks -= blocks_in_chunk;
				continue;
			}
		}

		entry_offset = entry->offset;
		lfc_begin_access();

		for (int i = 0; i < blocks_in_chunk; i++)
		{
			FileCacheBlockState state = UNAVAILABLE;
			bool sleeping = false;
			while (lfc_ctl->generation == generation && LFC_ENABLED())
			{
				state = GET_STATE(entry, chunk_offs + i);
				if (state == PENDING) {
					SET_STATE(entry, chunk_offs + i, REQUESTED);
				} else if (state == UNAVAILABLE) {
					SET_STATE(entry, chunk_offs + i, PENDING);
					break;
				} else if (state == AVAILABLE) {
					break;
				}
				if (!sleeping)
				{
					ConditionVariablePrepareToSleep(cv);
					sleeping = true;
				}
				LWLockRelease(lfc_lock);
				ConditionVariableTimedSleep(cv, CV_WAIT_TIMEOUT, WAIT_EVENT_NEON_LFC_CV_WAIT);
				LWLockAcquire(lfc_lock, LW_EXCLUSIVE);
			}
			if (sleeping)
			{
				ConditionVariableCancelSleep();
			}
		}
		if (lfc_ctl->generation != generation || !LFC_ENABLED())
		{
			lfc_end_access(false);
			break;
		}
		lfc_begin_io();
		LWLockRelease(lfc_lock);

		pgstat_report_wait_start(WAIT_EVENT_NEON_LFC_WRITE);
		NEON_INJECTION_POINT("neon-lfc-before-write-io");
		INSTR_TIME_SET_CURRENT(io_start);
		rc = pwritev(lfc_desc, iov, blocks_in_chunk,
					 ((off_t) entry_offset * lfc_blocks_per_chunk + chunk_offs) * BLCKSZ);
		{
			int saved_errno = errno;

			NEON_INJECTION_POINT("neon-lfc-after-write-io");
			errno = saved_errno;
		}
		INSTR_TIME_SET_CURRENT(io_end);
		pgstat_report_wait_end();

		if (rc != BLCKSZ * blocks_in_chunk)
		{
			lfc_disable("write");
			LWLockAcquire(lfc_lock, LW_EXCLUSIVE);
			lfc_end_access(true);
			LWLockRelease(lfc_lock);
			return;
		}
		else
		{
			LWLockAcquire(lfc_lock, LW_EXCLUSIVE);

			if (lfc_ctl->generation == generation && LFC_ENABLED())
			{
				uint64	time_spent_us;
				CriticalAssert(LFC_ENABLED());
				/* Place entry to the head of LRU list */
				CriticalAssert(entry->access_count > 0);

				lfc_ctl->writes += blocks_in_chunk;
				INSTR_TIME_SUBTRACT(io_start, io_end);
				time_spent_us = INSTR_TIME_GET_MICROSEC(io_start);
				lfc_ctl->time_write += time_spent_us;
				inc_page_cache_write_wait(time_spent_us);

				if (--entry->access_count == 0)
				{
					lfc_ctl->pinned -= 1;
					dlist_push_tail(&lfc_ctl->lru, &entry->list_node);
				}

				for (int i = 0; i < blocks_in_chunk; i++)
				{
					FileCacheBlockState state = GET_STATE(entry, chunk_offs + i);
					if (state == REQUESTED)
					{
						ConditionVariableBroadcast(cv);
					}
					if (state != AVAILABLE)
					{
						lfc_ctl->used_pages += 1;
						SET_STATE(entry, chunk_offs + i, AVAILABLE);
					}
				}
			}
			else
			{
				/* stop iteration if LFC was disabled */
				lfc_end_access(true);
				break;
			}
			lfc_end_access(true);
		}
		blkno += blocks_in_chunk;
		buf_offset += blocks_in_chunk;
		nblocks -= blocks_in_chunk;
	}
	LWLockRelease(lfc_lock);
}

static const char *
lfc_reclaim_failure_name(LfcReclaimFailure failure)
{
	static const char *const names[] = {"none", "unsupported", "permission", "io", "space", "other"};
	return names[failure];
}

static void
lfc_append_file_observation(StringInfo result, const LfcFileObservation *file)
{
	appendStringInfo(result, "{\"available\":%s,\"failure\":\"%s\"",
					 file->available ? "true" : "false", lfc_reclaim_failure_name(file->failure));
	if (file->available)
		appendStringInfo(result,
						 ",\"device\":\"" UINT64_FORMAT "\",\"inode\":\"" UINT64_FORMAT
						 "\",\"links\":\"" UINT64_FORMAT "\",\"size_bytes\":\"" UINT64_FORMAT
						 "\",\"allocated_bytes\":\"" UINT64_FORMAT "\"",
						 file->device, file->inode, file->links, file->size, file->allocated_bytes);
	appendStringInfoChar(result, '}');
}

PG_FUNCTION_INFO_V1(neon_lfc_reclaim_state);

Datum
neon_lfc_reclaim_state(PG_FUNCTION_ARGS)
{
	StringInfoData result;
	LfcReclaimObservation event = {0};
	LfcFileObservation descriptor = {0};
	LfcFileObservation path = {0};
	uint64 generation = 0, sequence = 0, limit_bytes = 0;
	LfcDescriptorTracker descriptors = {0};
	LfcAccessTracker accesses = {0};
	const char *drain_status = "unknown";
	const char *access_status = "unknown";
	uint32 used = 0, pinned = 0;
	bool exhausted = false, prewarm = false, stable = false;
	static const char *const triggers[] = {"none", "limit_change", "read_failure", "write_failure", "open_failure", "aborted_access"};
	static const char *const statuses[] = {"not_attempted", "succeeded", "failed"};

	if (lfc_ctl != NULL)
	{
		/* 锁内只复制固定大小状态。JSON 分配和观察系统调用都放在锁外。 */
		LWLockAcquire(lfc_lock, LW_SHARED);
		generation = lfc_ctl->generation;
		sequence = lfc_ctl->reclaim_sequence;
		exhausted = lfc_ctl->reclaim_exhausted;
		limit_bytes = (uint64) lfc_ctl->limit * lfc_blocks_per_chunk * BLCKSZ;
		used = lfc_ctl->used;
		pinned = lfc_ctl->pinned;
		prewarm = lfc_ctl->prewarm_active;
		event = lfc_ctl->reclaim;
		LWLockRelease(lfc_lock);

		descriptor = lfc_observe_file(lfc_desc, false);
		path = lfc_observe_file(-1, true);

		LWLockAcquire(lfc_lock, LW_SHARED);
		stable = generation == lfc_ctl->generation && sequence == lfc_ctl->reclaim_sequence &&
			!lfc_ctl->reclaim_exhausted;
		descriptors = lfc_ctl->descriptors;
		accesses = lfc_ctl->accesses;
		prewarm = lfc_ctl->prewarm_active;
		LWLockRelease(lfc_lock);

		if (stable && !descriptors.uncertain)
		{
			drain_status = "not_requested";
			if (event.available && event.target_bytes == 0 &&
				event.generation_after > event.generation_before && event.unlink_status == 1 &&
				event.original_file.available && event.original_file_generation == event.generation_before)
			{
				/* 重新启用或新回收覆盖后，不能套用旧的已关闭结果。所有旧
				 * 代次均包含在计数内；新路径的零 blocks 不能替代此检查。 */
				drain_status = limit_bytes != 0 ? "unknown" :
					lfc_descriptors_drained(&descriptors, true) ? "drained" : "pending";
			}
		}
		if (stable && !accesses.uncertain && !descriptors.uncertain)
		{
			access_status = "not_requested";
			if (strcmp(drain_status, "pending") == 0 || strcmp(drain_status, "drained") == 0)
				access_status = lfc_accesses_drained(&accesses, limit_bytes == 0) &&
					strcmp(drain_status, "drained") == 0 && !prewarm ? "drained" : "pending";
		}
	}

	/*
	 * 原读写 syscall 在锁外；即使序列未变，blocks 也只是该时点的内核值。
	 * 描述符计数补足旧进程 fd 的可见性，但不证明内核异步回写、normal 或
	 * Host 释放。旧版顶层合同仍保留 unknown/false；新字段也不能授予降限。
	 */
	initStringInfo(&result);
	appendStringInfo(&result,
		"{\"version\":1,\"scope\":\"postmaster_lfc_executor_observation\","
		"\"available\":%s,\"enabled\":%s,\"sequence_exhausted\":%s,"
		"\"generation\":\"" UINT64_FORMAT "\",\"reclaim_sequence\":\"" UINT64_FORMAT "\","
		"\"max_bytes\":\"" UINT64_FORMAT "\",\"configured_limit_bytes\":\"" UINT64_FORMAT "\","
		"\"shared_limit_bytes\":\"" UINT64_FORMAT "\",\"used_chunks\":%u,\"pinned_chunks\":%u,"
		"\"prewarm_active\":%s,\"generation_sequence_stable\":%s,"
		"\"metadata_scope\":\"point_in_time_not_io_barrier\","
		"\"old_references\":\"unknown\",\"release_proven\":false,"
		"\"caller_descriptor_generation\":\"" UINT64_FORMAT "\","
		"\"caller_descriptor_matches_shared_generation\":%s,\"caller_descriptor\":",
		lfc_ctl != NULL && !exhausted ? "true" : "false", limit_bytes != 0 ? "true" : "false",
		exhausted ? "true" : "false", generation, sequence,
		(uint64) lfc_max_size * MB, (uint64) lfc_size_limit * MB, limit_bytes, used, pinned,
		prewarm ? "true" : "false", stable ? "true" : "false", lfc_generation,
		descriptor.available && lfc_generation == generation ? "true" : "false");
	lfc_append_file_observation(&result, &descriptor);
	appendStringInfo(&result,
		",\"descriptor_drain\":{\"version\":1,\"scope\":\"all_postmaster_lfc_descriptors\","
		"\"references\":\"" UINT64_FORMAT "\",\"tracking_complete\":%s,"
		"\"reclaim_sequence\":\"" UINT64_FORMAT "\",\"generation\":\"" UINT64_FORMAT "\","
		"\"status\":\"%s\",\"release_authorized\":false}",
		descriptors.references, stable && !descriptors.uncertain ? "true" : "false",
		sequence, generation, drain_status);
	appendStringInfo(&result,
		",\"synchronous_drain\":{\"version\":1,\"scope\":\"all_postmaster_lfc_accesses\","
		"\"operations\":\"" UINT64_FORMAT "\",\"io_scopes\":\"" UINT64_FORMAT "\","
		"\"tracking_complete\":%s,\"reclaim_sequence\":\"" UINT64_FORMAT "\","
		"\"generation\":\"" UINT64_FORMAT "\",\"status\":\"%s\","
		"\"kernel_writeback_proven\":false,\"release_authorized\":false}",
		accesses.operations, accesses.io_scopes,
		stable && !accesses.uncertain && !descriptors.uncertain ? "true" : "false",
		sequence, generation, access_status);
	appendStringInfoString(&result, ",\"current_path\":");
	lfc_append_file_observation(&result, &path);
	appendStringInfoString(&result, ",\"last_reclaim\":");
	if (!event.available || exhausted)
		appendStringInfoString(&result, "null");
	else
	{
		appendStringInfo(&result,
			"{\"sequence\":\"" UINT64_FORMAT "\",\"trigger\":\"%s\","
			"\"generation_before\":\"" UINT64_FORMAT "\",\"generation_after\":\"" UINT64_FORMAT "\","
			"\"original_file_generation\":\"" UINT64_FORMAT "\","
			"\"original_file_matches_generation_before\":%s,"
			"\"target_bytes\":\"" UINT64_FORMAT "\",\"pinned_before\":%u,"
			"\"punch_attempts\":\"" UINT64_FORMAT "\",\"punch_failures\":\"" UINT64_FORMAT "\","
			"\"punch_failure\":\"%s\",\"punch_support\":\"%s\","
			"\"unlink_status\":\"%s\",\"unlink_failure\":\"%s\","
			"\"recreate_status\":\"%s\",\"recreate_failure\":\"%s\",\"original_file\":",
			event.sequence, triggers[event.trigger], event.generation_before, event.generation_after,
			event.original_file_generation,
			event.original_file.available && event.original_file_generation == event.generation_before ? "true" : "false",
			event.target_bytes, event.pinned_before, event.punch_attempts, event.punch_failures,
			lfc_reclaim_failure_name(event.punch_failure),
#ifdef FALLOC_FL_PUNCH_HOLE
			"compiled_supported",
#else
			"compiled_unsupported",
#endif
			statuses[event.unlink_status], lfc_reclaim_failure_name(event.unlink_failure),
			statuses[event.recreate_status], lfc_reclaim_failure_name(event.recreate_failure));
		lfc_append_file_observation(&result, &event.original_file);
		appendStringInfoString(&result, ",\"original_file_after\":");
		lfc_append_file_observation(&result, &event.original_file_after);
		appendStringInfoString(&result, "}");
	}
	appendStringInfoString(&result, "}");
	return DirectFunctionCall1(jsonb_in, CStringGetDatum(result.data));
}

/*
 * Return metrics about the LFC.
 *
 * The return format is a palloc'd array of LfcStatsEntrys. The size
 * of the returned array is returned in *num_entries.
 */
LfcStatsEntry *
lfc_get_stats(size_t *num_entries)
{
	LfcStatsEntry *entries;
	size_t		n = 0;
	uint64		state_chunks;
	uint64		state_bytes;

	/*-
	 * 接收清单是可选优化，不能在SQL取前缀前无限占用Compute内存。这里用
	 * 原启动LFC包络和原生格式给出完整输入上限，不把较小的运行期soft
	 * limit或prewarm_limit误作完整来源大小，保留大源到小目标的前缀语义。
	 * 来源chunk粒度可以不同：最多按每个目标页一条tag、每条最大bitmap
	 * 计算保守上界。bytea传输不含VARHDRSZ，且原生分配仍受MaxAllocSize
	 * 限制。此统计仅限制接收，不授予额外normal/Host额度或修改缓存。
	 */
	state_chunks = (uint64) lfc_max_size * MB / BLCKSZ;
	state_bytes = sizeof(FileCacheState) - VARHDRSZ
		+ state_chunks * sizeof(BufferTag)
		+ (state_chunks * MAX_BLOCKS_PER_CHUNK + 7) / 8;
	state_bytes = Min(state_bytes, (uint64) MaxAllocSize - VARHDRSZ);

#define MAX_ENTRIES 12
	entries = palloc(sizeof(LfcStatsEntry) * MAX_ENTRIES);

	entries[n++] = (LfcStatsEntry) {"file_cache_chunk_size_pages", lfc_ctl == NULL,
									lfc_ctl ? lfc_blocks_per_chunk : 0 };
	entries[n++] = (LfcStatsEntry) {"file_cache_misses", lfc_ctl == NULL,
									lfc_ctl ? lfc_ctl->misses : 0};
	entries[n++] = (LfcStatsEntry) {"file_cache_hits", lfc_ctl == NULL,
									lfc_ctl ? lfc_ctl->hits : 0 };
	entries[n++] = (LfcStatsEntry) {"file_cache_used", lfc_ctl == NULL,
									lfc_ctl ? lfc_ctl->used : 0 };
	entries[n++] = (LfcStatsEntry) {"file_cache_writes", lfc_ctl == NULL,
									lfc_ctl ? lfc_ctl->writes : 0 };
	entries[n++] = (LfcStatsEntry) {"file_cache_size", lfc_ctl == NULL,
									lfc_ctl ? lfc_ctl->size : 0 };
	entries[n++] = (LfcStatsEntry) {"file_cache_used_pages", lfc_ctl == NULL,
									lfc_ctl ? lfc_ctl->used_pages : 0 };
	entries[n++] = (LfcStatsEntry) {"file_cache_evicted_pages", lfc_ctl == NULL,
									lfc_ctl ? lfc_ctl->evicted_pages : 0 };
	entries[n++] = (LfcStatsEntry) {"file_cache_limit", lfc_ctl == NULL,
									lfc_ctl ? lfc_ctl->limit : 0 };
	entries[n++] = (LfcStatsEntry) {"file_cache_chunks_pinned", lfc_ctl == NULL,
									lfc_ctl ? lfc_ctl->pinned : 0 };
	entries[n++] = (LfcStatsEntry) {"file_cache_prewarm_state_max_bytes", lfc_ctl == NULL,
									lfc_max_size > 0 ? state_bytes : 0 };
	/* 只表示本实例原生协议可用；调用方还必须检查原扩展 SQL 目录。 */
	entries[n++] = (LfcStatsEntry) {"file_cache_prewarm_task_protocol", lfc_ctl == NULL,
										lfc_ctl && lfc_ctl->prewarm_task_key_available ? 2 : 0 };
	Assert(n <= MAX_ENTRIES);
#undef MAX_ENTRIES

	*num_entries = n;
	return entries;
}


/*
 * Function returning data from the local file cache
 * relation node/tablespace/database/blocknum and access_counter
 */
LocalCachePagesRec *
lfc_local_cache_pages(size_t *num_entries)
{
	HASH_SEQ_STATUS status;
	FileCacheEntry *entry;
	size_t		n_pages;
	size_t		n;
	LocalCachePagesRec *result;

	if (!lfc_ctl)
	{
		*num_entries = 0;
		return NULL;
	}

	LWLockAcquire(lfc_lock, LW_SHARED);
	if (!LFC_ENABLED())
	{
		LWLockRelease(lfc_lock);
		*num_entries = 0;
		return NULL;
	}

	/* Count the pages first */
	n_pages = 0;
	hash_seq_init(&status, lfc_hash);
	while ((entry = hash_seq_search(&status)) != NULL)
	{
		/* Skip hole tags */
		if (NInfoGetRelNumber(BufTagGetNRelFileInfo(entry->key)) != 0)
		{
			for (int i = 0; i < lfc_blocks_per_chunk; i++)
				n_pages += GET_STATE(entry, i) == AVAILABLE;
		}
	}

	if (n_pages == 0)
	{
		LWLockRelease(lfc_lock);
		*num_entries = 0;
		return NULL;
	}

	result = (LocalCachePagesRec *)
		MemoryContextAllocHuge(CurrentMemoryContext,
							   sizeof(LocalCachePagesRec) * n_pages);

	/*
	 * Scan through all the cache entries, saving the relevant fields
	 * in the result structure.
	 */
	n = 0;
	hash_seq_init(&status, lfc_hash);
	while ((entry = hash_seq_search(&status)) != NULL)
	{
		for (int i = 0; i < lfc_blocks_per_chunk; i++)
		{
			if (NInfoGetRelNumber(BufTagGetNRelFileInfo(entry->key)) != 0)
			{
				if (GET_STATE(entry, i) == AVAILABLE)
				{
					result[n].pageoffs = entry->offset * lfc_blocks_per_chunk + i;
					result[n].relfilenode = NInfoGetRelNumber(BufTagGetNRelFileInfo(entry->key));
					result[n].reltablespace = NInfoGetSpcOid(BufTagGetNRelFileInfo(entry->key));
					result[n].reldatabase = NInfoGetDbOid(BufTagGetNRelFileInfo(entry->key));
					result[n].forknum = entry->key.forkNum;
					result[n].blocknum = entry->key.blockNum + i;
					result[n].accesscount = entry->access_count;
					n += 1;
				}
			}
		}
	}
	Assert(n_pages == n);
	LWLockRelease(lfc_lock);

	*num_entries = n_pages;
	return result;
}

/*
 * Internal implementation of the approximate_working_set_size_seconds()
 * function.
 */
int32
lfc_approximate_working_set_size_seconds(time_t duration, bool reset)
{
	int32		dc;

	if (lfc_size_limit == 0)
		return -1;

	dc = (int32) estimateSHLL(&lfc_ctl->wss_estimation, duration);
	if (reset)
		memset(lfc_ctl->wss_estimation.regs, 0, sizeof lfc_ctl->wss_estimation.regs);
	return dc;
}

/*
 * Get metrics, for the built-in metrics exporter that's part of the communicator
 * process.
 *
 * NB: This is called from a Rust tokio task inside the communicator process.
 * Acquiring lwlocks, elog(), allocating memory or anything else non-trivial
 * is strictly prohibited here!
 */
struct LfcMetrics
callback_get_lfc_metrics_unsafe(void)
{
	struct LfcMetrics result = {
		.lfc_cache_size_limit = (int64) lfc_size_limit * 1024 * 1024,
		.lfc_hits = lfc_ctl ? lfc_ctl->hits : 0,
		.lfc_misses = lfc_ctl ? lfc_ctl->misses : 0,
		.lfc_used = lfc_ctl ? lfc_ctl->used : 0,
		.lfc_writes = lfc_ctl ? lfc_ctl->writes : 0,
	};

	if (lfc_ctl)
	{
		for (int minutes = 1; minutes <= 60; minutes++)
		{
			result.lfc_approximate_working_set_size_windows[minutes - 1] =
				lfc_approximate_working_set_size_seconds(minutes * 60, false);
		}
	}

	return result;
}


PG_FUNCTION_INFO_V1(get_local_cache_state);

Datum
get_local_cache_state(PG_FUNCTION_ARGS)
{
	size_t max_entries = PG_ARGISNULL(0) ? lfc_prewarm_limit : PG_GETARG_INT32(0);
	FileCacheState* fcs = lfc_get_state(max_entries);
	if (fcs != NULL)
		PG_RETURN_BYTEA_P((bytea*)fcs);
	else
		PG_RETURN_NULL();
}

PG_FUNCTION_INFO_V1(prewarm_local_cache);

Datum
prewarm_local_cache(PG_FUNCTION_ARGS)
{
    FileCacheState *state;
    uint32 workers;

    if (lfc_static_envelope.present || lfc_cache_allocation_control)
    {
        ereport(ERROR,(errcode(ERRCODE_OBJECT_NOT_IN_PREREQUISITE_STATE),errmsg("managed prewarm requires original task entry")));
    }
    state = (FileCacheState *) PG_GETARG_BYTEA_P(0);
    workers = PG_GETARG_UINT32(1);
    lfc_prewarm(state, workers);
    PG_RETURN_NULL();
}

/* v2 控制入口只供已有维护身份；票据本身不授予任何资源额度。 */
static void
lfc_prewarm_require_task_protocol(void)
{
	if (!superuser())
		ereport(ERROR, (errcode(ERRCODE_INSUFFICIENT_PRIVILEGE),
						errmsg("original prewarm task control requires maintenance authority")));
	if (lfc_ctl == NULL || !lfc_ctl->prewarm_task_key_available)
		ereport(ERROR, (errcode(ERRCODE_FEATURE_NOT_SUPPORTED),
						errmsg("original prewarm task protocol is unavailable")));
}

static uint64
lfc_prewarm_read_ticket(text *value, char ticket[LFC_TASK_TOKEN_LENGTH + 1])
{
	uint64 sequence;

	if (VARSIZE_ANY_EXHDR(value) != LFC_TASK_TOKEN_LENGTH)
		ereport(ERROR, (errcode(ERRCODE_OBJECT_NOT_IN_PREREQUISITE_STATE),
						errmsg("original prewarm task identity rejected")));
	memcpy(ticket, VARDATA_ANY(value), LFC_TASK_TOKEN_LENGTH);
	ticket[LFC_TASK_TOKEN_LENGTH] = '\0';
	if (!lfc_task_verify_token(lfc_ctl->prewarm_task_key, ticket, LFC_TASK_TOKEN_LENGTH,
							 GetUserId(), MyDatabaseId, &sequence))
		ereport(ERROR, (errcode(ERRCODE_OBJECT_NOT_IN_PREREQUISITE_STATE),
						errmsg("original prewarm task identity rejected")));
	return sequence;
}

static Datum
lfc_prewarm_receipt_json(const char *ticket, const LfcPrewarmReceipt *receipt)
{
	StringInfoData output;
	const char *phase;

	if (!receipt->observation.known)
		ereport(ERROR, (errcode(ERRCODE_OBJECT_NOT_IN_PREREQUISITE_STATE),
						errmsg("original prewarm task state is unknown")));
	if (receipt->observation.superseded)
		phase = "superseded";
	else
	{
		switch (receipt->observation.phase)
		{
			case LFC_TASK_RESERVED: phase = "reserved"; break;
			case LFC_TASK_PREPARING: phase = "preparing"; break;
			case LFC_TASK_RUNNING: phase = "running"; break;
			case LFC_TASK_STOPPED: phase = "stopped"; break;
			case LFC_TASK_RETAINED: phase = "retained"; break;
			default: elog(ERROR, "original prewarm task phase is unknown");
		}
	}
	initStringInfo(&output);
	appendStringInfo(&output, "{\"version\":2,\"scope\":\"original_prewarmer_task\","
					 "\"release_authorized\":false,\"ticket\":\"%s\",\"state\":\"%s\","
					 "\"quiescent\":%s,\"counters\":", ticket, phase,
					 receipt->observation.quiescent ? "true" : "false");
	if (!receipt->observation.counters_available)
		appendStringInfoString(&output, "null}");
	else
		appendStringInfo(&output, "{\"total_pages\":%u,\"prewarmed_pages\":%u,"
						 "\"skipped_pages\":%u,\"active_workers\":%u}}",
						 receipt->total_pages, receipt->prewarmed_pages,
						 receipt->skipped_pages, receipt->active_workers);
	return DirectFunctionCall1(jsonb_in, CStringGetDatum(output.data));
}

/*
 * Issued on the dedicated original Backend before begin is dispatched. This
 * signature uses a distinct postmaster-local key and cannot name a prewarm task.
 */
PG_FUNCTION_INFO_V1(get_prewarm_reservation_guard);
Datum
get_prewarm_reservation_guard(PG_FUNCTION_ARGS)
{
	char guard[LFC_TASK_TOKEN_LENGTH + 1];

	lfc_prewarm_require_task_protocol();
	if (!lfc_ctl->prewarm_guard_key_available || MyProcPid <= 0 ||
		!lfc_task_sign_token(lfc_ctl->prewarm_guard_key, (uint64) MyProcPid,
							 GetUserId(), MyDatabaseId, guard))
		ereport(ERROR, (errcode(ERRCODE_FEATURE_NOT_SUPPORTED),
						errmsg("original prewarm Backend guard is unavailable")));
	PG_RETURN_TEXT_P(cstring_to_text(guard));
}

/*
 * The ProcArray read waits for the original Backend to leave. Independently
 * require the shared LFC state to confirm no outstanding work for that PID.
 * PID reuse may delay confirmation, but cannot confirm a live original Backend.
 */
PG_FUNCTION_INFO_V1(observe_prewarm_reservation_exit);
Datum
observe_prewarm_reservation_exit(PG_FUNCTION_ARGS)
{
	text *value = PG_GETARG_TEXT_PP(0);
	uint64 pid;
	LfcPrewarmIdentity *identity;
	bool exited;

	lfc_prewarm_require_task_protocol();
	if (!lfc_ctl->prewarm_guard_key_available ||
		VARSIZE_ANY_EXHDR(value) != LFC_TASK_TOKEN_LENGTH ||
		!lfc_task_verify_token(lfc_ctl->prewarm_guard_key, VARDATA_ANY(value),
							   LFC_TASK_TOKEN_LENGTH, GetUserId(), MyDatabaseId, &pid) ||
		pid == 0 || pid > INT_MAX)
		ereport(ERROR, (errcode(ERRCODE_OBJECT_NOT_IN_PREREQUISITE_STATE),
						errmsg("original prewarm Backend guard rejected")));
	if (BackendPidGetProc((int) pid) != NULL)
		PG_RETURN_BOOL(false);

	LWLockAcquire(lfc_lock, LW_SHARED);
	identity = &lfc_ctl->prewarm_identity;
	exited = !identity->poisoned && lfc_task_shape_valid(identity) &&
		(identity->owner.backend != (int) pid || !lfc_task_active(identity));
	LWLockRelease(lfc_lock);
	PG_RETURN_BOOL(exited);
}

PG_FUNCTION_INFO_V1(begin_prewarm_task);
Datum
begin_prewarm_task(PG_FUNCTION_ARGS)
{
	LfcPrewarmIdentity next;
	LfcPrewarmReserveResult status;
	LfcPrewarmActor actor;
	char ticket[LFC_TASK_TOKEN_LENGTH + 1];

	lfc_prewarm_require_task_protocol();
	lfc_prewarm_require_static_window(true);
	lfc_register_exit_cleanup();
	actor = lfc_prewarm_actor();
	LWLockAcquire(lfc_lock, LW_EXCLUSIVE);
	if (!lfc_prewarm_may_start_locked(0))
	{
		LWLockRelease(lfc_lock);
		ereport(ERROR, (errcode(ERRCODE_OBJECT_NOT_IN_PREREQUISITE_STATE),
						errmsg("another original prewarm task remains active")));
	}
	next = lfc_ctl->prewarm_identity;
	status = lfc_task_reserve(&next, actor, lfc_prewarm_now_us(), 5000000);
	if (status != LFC_TASK_ACCEPTED ||
		!lfc_task_sign_token(lfc_ctl->prewarm_task_key, next.sequence,
							 actor.user, actor.database, ticket))
	{
		LWLockRelease(lfc_lock);
		ereport(ERROR, (errcode(ERRCODE_PROGRAM_LIMIT_EXCEEDED),
						errmsg("original prewarm task identity could not be issued")));
	}
	/* 只有固定记录在两次 SQL 间保留；DSM/Worker 必须等原 Backend 执行。 */
	lfc_ctl->prewarm_identity = next;
	lfc_ctl->prewarm_active = true;
	LWLockRelease(lfc_lock);
	PG_RETURN_TEXT_P(cstring_to_text(ticket));
}

PG_FUNCTION_INFO_V1(get_prewarm_task);
Datum
get_prewarm_task(PG_FUNCTION_ARGS)
{
	char ticket[LFC_TASK_TOKEN_LENGTH + 1];
	uint64 sequence;
	LfcPrewarmReceipt receipt;

	lfc_prewarm_require_task_protocol();
	sequence = lfc_prewarm_read_ticket(PG_GETARG_TEXT_PP(0), ticket);
	LWLockAcquire(lfc_lock, LW_SHARED);
	lfc_prewarm_capture_locked(sequence, &receipt);
	LWLockRelease(lfc_lock);
	return lfc_prewarm_receipt_json(ticket, &receipt);
}

/*
 * Versioned separately from the strict v2 local task receipt. An authentic
 * successful response covers only this task's page requests, not detached
 * Storage work, filesystem durability, or authority to return capacity.
 */
PG_FUNCTION_INFO_V1(get_prewarm_task_readback);
Datum
get_prewarm_task_readback(PG_FUNCTION_ARGS)
{
	char ticket[LFC_TASK_TOKEN_LENGTH + 1];
	uint64 sequence;
	LfcPrewarmReceipt receipt;
	StringInfoData output;

	lfc_prewarm_require_task_protocol();
	sequence = lfc_prewarm_read_ticket(PG_GETARG_TEXT_PP(0), ticket);
	LWLockAcquire(lfc_lock, LW_SHARED);
	lfc_prewarm_capture_locked(sequence, &receipt);
	LWLockRelease(lfc_lock);
	initStringInfo(&output);
	appendStringInfo(&output, "{\"version\":1,\"scope\":\"original_prewarm_page_responses\","
					 "\"release_authorized\":false,\"ticket\":\"%s\",\"acknowledged_pages\":",
					 ticket);
	if (receipt.observation.known && receipt.readback_sealed)
		appendStringInfo(&output, "%u}", receipt.confirmed_reads);
	else
		appendStringInfoString(&output, "null}");
	return DirectFunctionCall1(jsonb_in, CStringGetDatum(output.data));
}

PG_FUNCTION_INFO_V1(abandon_prewarm_task);
Datum
abandon_prewarm_task(PG_FUNCTION_ARGS)
{
	char ticket[LFC_TASK_TOKEN_LENGTH + 1];
	uint64 sequence;
	LfcPrewarmReceipt receipt;
	LfcPrewarmIdentity *identity;

	lfc_prewarm_require_task_protocol();
	sequence = lfc_prewarm_read_ticket(PG_GETARG_TEXT_PP(0), ticket);
	LWLockAcquire(lfc_lock, LW_EXCLUSIVE);
	identity = &lfc_ctl->prewarm_identity;
	if (identity->sequence == sequence && identity->phase == LFC_TASK_RESERVED &&
		identity->owner.user == GetUserId() && identity->owner.database == MyDatabaseId)
	{
		(void) lfc_task_finish(identity, sequence, true, true);
		lfc_ctl->prewarm_active = lfc_task_active(identity);
	}
	lfc_prewarm_capture_locked(sequence, &receipt);
	LWLockRelease(lfc_lock);
	return lfc_prewarm_receipt_json(ticket, &receipt);
}

typedef struct LfcPrewarmReservationGuard
{
	uint64 sequence;
} LfcPrewarmReservationGuard;

static void
lfc_prewarm_abandon_guarded(int code, Datum arg)
{
	LfcPrewarmReservationGuard *guard = (LfcPrewarmReservationGuard *) DatumGetPointer(arg);
	LfcPrewarmIdentity *identity;
	bool held = LWLockHeldByMe(lfc_lock);

	if (!held)
		LWLockAcquire(lfc_lock, LW_EXCLUSIVE);
	identity = &lfc_ctl->prewarm_identity;
	if (identity->sequence == guard->sequence && identity->owner.backend == MyProcPid &&
		(identity->phase == LFC_TASK_RESERVED || identity->phase == LFC_TASK_PREPARING) &&
		!identity->resources_started)
	{
		(void) lfc_task_finish(identity, guard->sequence, true, true);
		lfc_ctl->prewarm_active = lfc_task_active(identity);
	}
	LWLockRelease(lfc_lock);
}

static void
lfc_prewarm_read_provider(FunctionCallInfo fcinfo, uint32 workers, LfcProviderBundle *provider)
{
	LfcNativePrewarmCost cost = lfc_native_prewarm_cost();
	uint64 required = cost.required;
	bytea *value;
	/* Charge the Bind copies, DSM, and all extra libpq credentials to the existing
	 * managed PG-private reservation before consuming any additional credentials. */
	if (!cost.supported || !lfc_prewarm_cost_add(&required, 8 * (uint64) LFC_PROVIDER_BUNDLE_MAX) ||
		required > lfc_static_envelope.pg_private_reserve_bytes || neon_protocol_version != 3 ||
		strcmp(GetConfigOption("log_parameter_max_length", false, false), "0") != 0 ||
		strcmp(GetConfigOption("log_parameter_max_length_on_error", false, false), "0") != 0 ||
		toast_raw_datum_size(PG_GETARG_DATUM(3)) > VARHDRSZ + LFC_PROVIDER_BUNDLE_MAX)
		elog(ERROR, "original prewarm provider budget or private connection unavailable");
	value = PG_GETARG_BYTEA_PP(3);
	if (!lfc_provider_read_bundle((const uint8_t *) VARDATA_ANY(value), VARSIZE_ANY_EXHDR(value),
								 workers, MAX_SHARDS, provider))
		elog(ERROR, "invalid original prewarm provider credentials");
}

static Datum
lfc_prewarm_local_task(FunctionCallInfo fcinfo, bool scoped)
{
	char ticket[LFC_TASK_TOKEN_LENGTH + 1];
	uint64 sequence;
	LfcPrewarmReceipt receipt = {0};
	LfcPrewarmReservationGuard *guard;
	Datum result = (Datum) 0;

	lfc_prewarm_require_task_protocol();
	lfc_prewarm_require_static_window(false);
	sequence = lfc_prewarm_read_ticket(PG_GETARG_TEXT_PP(1), ticket);
	lfc_register_exit_cleanup();
	LWLockAcquire(lfc_lock, LW_EXCLUSIVE);
	if (!lfc_prewarm_may_start_locked(sequence))
	{
		LWLockRelease(lfc_lock);
		ereport(ERROR, (errcode(ERRCODE_OBJECT_NOT_IN_PREREQUISITE_STATE),
						errmsg("original prewarm reservation or Backend differs")));
	}
	LWLockRelease(lfc_lock);
	guard = palloc(sizeof(*guard));
	guard->sequence = sequence;
	PG_ENSURE_ERROR_CLEANUP(lfc_prewarm_abandon_guarded, PointerGetDatum(guard));
	{

        FileCacheState *state;
        uint32 workers = PG_GETARG_UINT32(2);
		LfcProviderBundle provider;
		if (scoped)
			lfc_prewarm_read_provider(fcinfo, workers, &provider);
        if (lfc_static_envelope.present &&
            toast_raw_datum_size(PG_GETARG_DATUM(0)) > lfc_static_envelope.metadata_decoded_max_bytes)
            ereport(ERROR,(errcode(ERRCODE_PROGRAM_LIMIT_EXCEEDED),errmsg("original prewarm metadata exceeds static budget")));
        state = (FileCacheState *) PG_GETARG_BYTEA_P(0);

		lfc_prewarm_run(state, workers, sequence, &receipt, scoped ? &provider : NULL);
		if (receipt.sequence == 0)
		{
			/* 被禁用/已满等正常跳过没有启动资源，也不读另一任务的页数。 */
			lfc_prewarm_abandon_guarded(0, PointerGetDatum(guard));
			LWLockAcquire(lfc_lock, LW_SHARED);
			lfc_prewarm_capture_locked(sequence, &receipt);
			LWLockRelease(lfc_lock);
		}
		if (!receipt.observation.quiescent)
			ereport(ERROR, (errcode(ERRCODE_OBJECT_NOT_IN_PREREQUISITE_STATE),
							errmsg("original prewarm task completion remains unconfirmed")));
		result = lfc_prewarm_receipt_json(ticket, &receipt);
	}
	PG_END_ENSURE_ERROR_CLEANUP(lfc_prewarm_abandon_guarded, PointerGetDatum(guard));
	pfree(guard);
	return result;
}

PG_FUNCTION_INFO_V1(prewarm_local_cache_task);
Datum
prewarm_local_cache_task(PG_FUNCTION_ARGS)
{
	return lfc_prewarm_local_task(fcinfo, false);
}

PG_FUNCTION_INFO_V1(prewarm_local_cache_provider_task);
Datum
prewarm_local_cache_provider_task(PG_FUNCTION_ARGS)
{
	return lfc_prewarm_local_task(fcinfo, true);
}

PG_FUNCTION_INFO_V1(get_prewarm_info);

Datum
get_prewarm_info(PG_FUNCTION_ARGS)
{
	Datum		values[4];
	bool		nulls[4];
	TupleDesc	tupdesc;
	uint32 prewarmed_pages = 0;
	uint32 skipped_pages = 0;
	uint32 active_workers = 0;
	uint32 total_pages;
	size_t n_workers;

	if (lfc_ctl == NULL)
		PG_RETURN_NULL();

	LWLockAcquire(lfc_lock, LW_SHARED);
	if (!lfc_ctl || lfc_ctl->n_prewarm_workers == 0)
	{
		LWLockRelease(lfc_lock);
		PG_RETURN_NULL();
	}
	n_workers = lfc_ctl->n_prewarm_workers;
	total_pages = lfc_ctl->total_prewarm_pages;
	for (size_t i = 0; i < n_workers; i++)
	{
		PrewarmWorkerState* ws = &lfc_ctl->prewarm_workers[i];
		prewarmed_pages += ws->prewarmed_pages;
		skipped_pages += ws->skipped_pages;
		active_workers += ws->completed == 0;
	}
	/* worker 的完成标记早于进程退出；保留中的原任务不能报告已完全退出。 */
	if (lfc_ctl->prewarm_active && active_workers == 0)
		active_workers = 1;
	LWLockRelease(lfc_lock);

	tupdesc = CreateTemplateTupleDesc(4);
	TupleDescInitEntry(tupdesc, (AttrNumber) 1, "total_pages", INT4OID, -1, 0);
	TupleDescInitEntry(tupdesc, (AttrNumber) 2, "prewarmed_pages", INT4OID, -1, 0);
	TupleDescInitEntry(tupdesc, (AttrNumber) 3, "skipped_pages", INT4OID, -1, 0);
	TupleDescInitEntry(tupdesc, (AttrNumber) 4, "active_workers", INT4OID, -1, 0);
	tupdesc = BlessTupleDesc(tupdesc);

	MemSet(nulls, 0, sizeof(nulls));

	values[0] = Int32GetDatum(total_pages);
	values[1] = Int32GetDatum(prewarmed_pages);
	values[2] = Int32GetDatum(skipped_pages);
	values[3] = Int32GetDatum(active_workers);

	PG_RETURN_DATUM(HeapTupleGetDatum(heap_form_tuple(tupdesc, values, nulls)));
}


/* 原 PG resize 锁同时约束 LFC 子步骤；接管必须等旧执行者实际退出才 FENCED。
 * 记录只证明 LFC 目标执行。旧 fd/同步 I/O、内核页、normal 和 Host 分别结算。 */
static void
lfc_allocation_hash_json(char *output, const unsigned char *digest)
{
    static const char hex[] = "0123456789abcdef";
    output[0] = '"';
    for (int i=0; i<32; i++)
    {
        output[1+i*2] = hex[digest[i] >> 4];
        output[2+i*2] = hex[digest[i] & 15];
    }
    output[65] = '"';
    output[66] = 0;
}

char *
LfcControlAllocation(const LfcAllocationRequest *request, bool execute)
{
#if defined(NEON_DSG_BUFFER_API_VERSION) && NEON_DSG_BUFFER_API_VERSION == 6
    StringInfoData output;
    DsgBufferSnapshot pg;
    LfcAllocationState original;
    char original_context[67] = "null";
    char requested_context[67] = "null";
    const char *disposition = "not_found";
    bool locked = false;
    bool dispatch = false;
    bool same_key;
    bool current;
    bool prewarm;
    LfcDescriptorTracker descriptors;
    LfcAccessTracker accesses;
    uint64 limit;
    uint64 generation;
    uint64 sequence;
    uint64 now_ms = (uint64) (GetCurrentTimestamp() / 1000) +
        (uint64) (POSTGRES_EPOCH_JDATE - UNIX_EPOCH_JDATE) * USECS_PER_DAY / 1000;

    if (DSBCtrl == NULL || !is_normal_backend())
        ereport(ERROR, (errcode(ERRCODE_OBJECT_NOT_IN_PREREQUISITE_STATE),
                        errmsg("original LFC allocation requires an enabled PG and LFC")));
    if (request != NULL && (request->to_limit_bytes % MB != 0 || request->from_limit_bytes % MB != 0 ||
        request->to_limit_bytes > (uint64) lfc_max_size * MB ||
        request->to_limit_bytes / MB > INT_MAX || request->capacity_generation == 0 ||
        request->to_limit_bytes % ((uint64) lfc_blocks_per_chunk * BLCKSZ) != 0 ||
        request->from_limit_bytes % ((uint64) lfc_blocks_per_chunk * BLCKSZ) != 0))
        ereport(ERROR, (errcode(ERRCODE_INVALID_PARAMETER_VALUE),
                        errmsg("LFC allocation target is not an exact supported granule")));

    /* 查询与相同意图的重放只读原记录，绝不再次执行未知副作用。 */
    LWLockAcquire(lfc_lock, LW_EXCLUSIVE);
    original = lfc_ctl->allocation;
    same_key = request != NULL && original.phase != 0 &&
        original.request.boot_id == request->boot_id &&
        original.request.issuer_epoch == request->issuer_epoch &&
        original.request.revision == request->revision &&
        original.request.operation_id_high == request->operation_id_high &&
        original.request.operation_id_low == request->operation_id_low &&
        original.request.step_ordinal == request->step_ordinal;
    if (same_key)
        disposition = memcmp(original.request.context_hash, request->context_hash, 32) != 0 ?
            "conflict" : original.phase == 2 ? "replayed" : "unconfirmed";
    else if (!execute)
        disposition = request == NULL ? "observed" : "not_found";
    else if (original.phase == 1)
        disposition = "busy";
    else if (original.phase != 0 &&
             (request->issuer_epoch < original.request.issuer_epoch ||
              (request->issuer_epoch == original.request.issuer_epoch &&
               (request->revision < original.request.revision ||
                (request->revision == original.request.revision &&
                 (request->operation_id_high != original.request.operation_id_high ||
                  request->operation_id_low != original.request.operation_id_low ||
                  request->step_ordinal <= original.request.step_ordinal))))))
        disposition = "stale";
    else if (request->deadline_unix_ms <= now_ms)
        disposition = "deadline_expired";
    else
        dispatch = true;
    LWLockRelease(lfc_lock);

    if (dispatch)
    {
        /* 不等待另一个原生资源操作。未取得串行权不登记、也不返回 NoEffect。 */
        locked = LWLockConditionalAcquire(&DSBCtrl->resize_lock, LW_EXCLUSIVE);
        if (!locked)
            disposition = "busy";
        else
        {
            RESUME_INTERRUPTS();
            PG_TRY();
            {
                DsgBufferGetSnapshot(&pg);
                LWLockAcquire(lfc_lock, LW_EXCLUSIVE);
                if (lfc_ctl->allocation.phase == 1 ||
                    lfc_ctl->allocation.phase != original.phase ||
                    (original.phase != 0 && memcmp(lfc_ctl->allocation.request.context_hash,
                                                  original.request.context_hash, 32) != 0))
                    disposition = "busy";
                else if (request->boot_id != pg.boot_id ||
                         request->issuer_epoch != pg.issuer_floor_epoch ||
                         request->capacity_generation != pg.generation)
                    disposition = "stale";
                else if (lfc_ctl->reclaim_exhausted ||
                         lfc_ctl->generation != request->cache_generation ||
                         lfc_ctl->reclaim_sequence != request->cache_sequence ||
                         (uint64) lfc_ctl->limit * lfc_blocks_per_chunk * BLCKSZ != request->from_limit_bytes)
                    disposition = "rejected";
                else
                {
                    /* 全份原文在原锁内发布后才调用可能失败的文件路径。
                     * ERROR/FATAL 保留 phase=unconfirmed，不用 current==target 清除未知。 */
                    lfc_ctl->allocation.controlled = true;
                    lfc_ctl->allocation.phase = 1;
                    lfc_ctl->allocation.request = *request;
                    dispatch = true;
                }
                if (strcmp(disposition, "not_found") != 0)
                    dispatch = false;
                LWLockRelease(lfc_lock);
                if (dispatch)
                {
                    NEON_INJECTION_POINT("neon-lfc-allocation-after-publish");
                    lfc_allocation_dispatch = true;
                    lfc_change_limit_hook((int) (request->to_limit_bytes / MB), NULL);
                    lfc_allocation_dispatch = false;
                    LWLockAcquire(lfc_lock, LW_EXCLUSIVE);
                    if ((uint64) lfc_ctl->limit * lfc_blocks_per_chunk * BLCKSZ == request->to_limit_bytes &&
                        !lfc_ctl->reclaim_exhausted)
                    {
                        lfc_ctl->allocation.phase = 2;
                        lfc_ctl->allocation.result_generation = lfc_ctl->generation;
                        lfc_ctl->allocation.result_sequence = lfc_ctl->reclaim_sequence;
                        disposition = "applied";
                    }
                    else
                        disposition = "unconfirmed";
                    LWLockRelease(lfc_lock);
                }
            }
            PG_FINALLY();
            {
                lfc_allocation_dispatch = false;
                HOLD_INTERRUPTS();
                LWLockRelease(&DSBCtrl->resize_lock);
            }
            PG_END_TRY();
        }
    }

    DsgBufferGetSnapshot(&pg);
    initStringInfo(&output);
    LWLockAcquire(lfc_lock, LW_SHARED);
    original = lfc_ctl->allocation;
    limit = (uint64) lfc_ctl->limit * lfc_blocks_per_chunk * BLCKSZ;
    generation = lfc_ctl->generation;
    sequence = lfc_ctl->reclaim_sequence;
    current = original.phase == 2 && original.result_generation == generation &&
        original.result_sequence == sequence && original.request.to_limit_bytes == limit &&
        !lfc_ctl->reclaim_exhausted;
    /* appendStringInfo 会分配，因此只在锁内复制有界原状态。 */
    prewarm = lfc_ctl->prewarm_active;
    descriptors = lfc_ctl->descriptors;
    accesses = lfc_ctl->accesses;
    LWLockRelease(lfc_lock);
    if (original.phase != 0)
        lfc_allocation_hash_json(original_context, original.request.context_hash);
    if (request != NULL)
        lfc_allocation_hash_json(requested_context, request->context_hash);
    appendStringInfo(&output,
        "{\"protocol_version\":1,\"disposition\":\"%s\",\"phase\":\"%s\",\"original\":%s,\"requested\":%s,"
        "\"observed\":{\"pg_boot_id\":\"" UINT64_FORMAT "\",\"capacity_generation\":\"" UINT64_FORMAT
        "\",\"issuer_floor_epoch\":\"" UINT64_FORMAT "\",\"lfc_generation\":\"" UINT64_FORMAT
        "\",\"lfc_sequence\":\"" UINT64_FORMAT "\",\"shared_limit_bytes\":\"" UINT64_FORMAT
        "\",\"max_bytes\":\"" UINT64_FORMAT "\",\"controlled\":%s,\"prewarm_active\":%s,"
        "\"descriptor_references\":\"" UINT64_FORMAT "\",\"descriptor_tracking_complete\":%s,"
        "\"synchronous_operations\":\"" UINT64_FORMAT "\",\"synchronous_io_scopes\":\"" UINT64_FORMAT
        "\",\"synchronous_tracking_complete\":%s,\"original_current\":%s,"
        "\"release_authorized\":false,\"kernel_release_proven\":false,\"chunk_bytes\":\"" UINT64_FORMAT "\"},\"context_format\":\"postgres_jsonb_out_ascii_v1\",\"original_context_sha256\":%s,\"requested_context_sha256\":%s}",
        disposition, original.phase == 0 ? (original.controlled ? "bootstrap_closed" : "none") : original.phase == 2 ? "applied" : "unconfirmed",
        original.phase == 0 ? "null" : original.request.original_json,
        request == NULL ? "null" : request->original_json,
        pg.boot_id, pg.generation, pg.issuer_floor_epoch, generation, sequence,
        limit, (uint64) lfc_max_size * MB, original.controlled ? "true" : "false",
        prewarm ? "true" : "false", descriptors.references,
        !descriptors.uncertain ? "true" : "false", accesses.operations, accesses.io_scopes,
        !accesses.uncertain ? "true" : "false", current ? "true" : "false", (uint64) lfc_blocks_per_chunk * BLCKSZ, original_context, requested_context);
    return output.data;
#else
    ereport(ERROR, (errcode(ERRCODE_FEATURE_NOT_SUPPORTED), errmsg("native LFC allocation is unavailable")));
    return NULL;
#endif
}
