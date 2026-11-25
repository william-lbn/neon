/*
 * 仅供独立 PG 组件测试，不加入发行 Makefile、不安装到产品。
 * 直接编译原 file_cache.c/hll.c/neon_utils.c，在真实 PG 后端和 VFS 中检查
 * 描述符和预热管理器生命周期。受控预取仅校验请求/回包顺序，不产生页面；本夹具不验证
 * 远端读写、Guest/normal、共享发行或生产资格。
 */
#include "postgres.h"
#include "../neon_pgversioncompat.h"
static void probe_prewarm_injection(const char *name);
#undef NEON_INJECTION_POINT
#define NEON_INJECTION_POINT(name) probe_prewarm_injection(name)
#include "../file_cache.c"
#include "catalog/pg_tablespace_d.h"
#include "lfc_task_auth_probe.c"

PG_MODULE_MAGIC;

int readahead_buffer_size = 8;
uint32 WAIT_EVENT_NEON_LFC_CV_WAIT = PG_WAIT_EXTENSION;
uint32 WAIT_EVENT_NEON_LFC_READ = PG_WAIT_EXTENSION;
uint32 WAIT_EVENT_NEON_LFC_WRITE = PG_WAIT_EXTENSION;

static shmem_request_hook_type previous_request;
static shmem_startup_hook_type previous_startup;

typedef struct ProbeGrants
{
    uint32 count;
    uint64 timestamps[1024];
    int network_mode; /* 0 拒绝，1 受控空回包，2 可取消等待。均不访问网络。 */
    uint32 network_requests;
    pid_t network_worker;
    int error_stage;
} ProbeGrants;
static ProbeGrants *probe_grants;
static BufferTag pending[8];
static uint32 sent, received;

/* 直接在产品已有故障边界抛原生 ERROR；不替换 DSM、锁或清理实现。 */
static void
probe_prewarm_injection(const char *name)
{
    const char *points[] = {"", "neon-lfc-prewarm-before-dsm-create",
                           "neon-lfc-prewarm-after-dsm-create",
                           "neon-lfc-prewarm-after-publish",
                           "neon-lfc-prewarm-after-register"};
    int stage;
    bool held = LWLockHeldByMe(lfc_lock);
    if (!held)
        LWLockAcquire(lfc_lock, LW_SHARED);
    stage = probe_grants->error_stage;
    if (!held)
        LWLockRelease(lfc_lock);
    if (stage > 0 && stage < lengthof(points) && strcmp(name, points[stage]) == 0)
        elog(ERROR, "isolated prewarm error at %s", name);
}

PG_FUNCTION_INFO_V1(lfc_test_error_stage);
Datum
lfc_test_error_stage(PG_FUNCTION_ARGS)
{
    int stage = PG_GETARG_INT32(0);
    if (stage < 0 || stage > 4)
        elog(ERROR, "invalid isolated prewarm error stage");
    LWLockAcquire(lfc_lock, LW_EXCLUSIVE);
    probe_grants->error_stage = stage;
    LWLockRelease(lfc_lock);
    PG_RETURN_VOID();
}

void
communicator_prefetch_register_bufferv(BufferTag tag, neon_request_lsns *lsns,
                                     BlockNumber nblocks, const bits8 *mask)
{
    int mode;
    LWLockAcquire(lfc_lock, LW_EXCLUSIVE);
    mode = probe_grants->network_mode;
    probe_grants->network_requests++;
    probe_grants->network_worker = MyProcPid;
    LWLockRelease(lfc_lock);
    if (mode == 0)
        elog(ERROR, "isolated LFC fixture cannot issue Pageserver prefetch");
    if (mode == 2)
        for (;;)
        {
            CHECK_FOR_INTERRUPTS();
            WaitLatch(MyLatch, WL_LATCH_SET | WL_TIMEOUT | WL_EXIT_ON_PM_DEATH,
                      10L, PG_WAIT_EXTENSION);
            ResetLatch(MyLatch);
        }
    if (nblocks != 1 || sent - received >= lengthof(pending))
        elog(ERROR, "component prefetch exceeded its original bounded queue");
    pending[sent++ % lengthof(pending)] = tag;
}

bool
communicator_prefetch_receive(BufferTag tag)
{
    if (received == sent || !BufferTagsEqual(&tag, &pending[received % lengthof(pending)]))
        elog(ERROR, "component received a different worker's page or an unissued page");
    received++;
    return false;
}

XLogRecPtr
neon_get_lwlsn(NRelFileInfo rinfo, ForkNumber forknum, BlockNumber blkno)
{
    elog(ERROR, "isolated LFC fixture cannot infer a Neon page LSN");
    return InvalidXLogRecPtr;
}

void inc_page_cache_read_wait(uint64 latency) { }
void inc_page_cache_write_wait(uint64 latency) { }

PG_FUNCTION_INFO_V1(lfc_test_network_mode);
Datum
lfc_test_network_mode(PG_FUNCTION_ARGS)
{
    int mode = PG_GETARG_INT32(0);
    if (mode < 0 || mode > 2)
        elog(ERROR, "invalid isolated prefetch mode");
    LWLockAcquire(lfc_lock, LW_EXCLUSIVE);
    probe_grants->network_mode = mode;
    probe_grants->network_requests = 0;
    probe_grants->network_worker = 0;
    LWLockRelease(lfc_lock);
    PG_RETURN_VOID();
}

PG_FUNCTION_INFO_V1(lfc_test_network_requests);
Datum
lfc_test_network_requests(PG_FUNCTION_ARGS)
{
    uint32 requests;
    LWLockAcquire(lfc_lock, LW_SHARED);
    requests = probe_grants->network_requests;
    LWLockRelease(lfc_lock);
    PG_RETURN_INT32(requests);
}

PG_FUNCTION_INFO_V1(lfc_test_network_worker);
Datum
lfc_test_network_worker(PG_FUNCTION_ARGS)
{
    pid_t worker;
    LWLockAcquire(lfc_lock, LW_SHARED);
    worker = probe_grants->network_worker;
    LWLockRelease(lfc_lock);
    PG_RETURN_INT32(worker);
}

static FileCacheState *
probe_prewarm_manifest(void)
{
    const uint32 chunks = 9, chunk_log = 2, blocks = chunks << chunk_log;
    const uint32 pages[] = {4, 7, 8, 13, 24, 31, 35};
    size_t size = sizeof(FileCacheState) + chunks*sizeof(BufferTag) + (blocks+7)/8;
    FileCacheState *state = palloc0(size);
    uint8 *bitmap;
    SET_VARSIZE(state, size);
    state->magic = FILE_CACHE_STATE_MAGIC;
    state->n_chunks = chunks;
    state->n_pages = lengthof(pages);
    state->chunk_size_log = chunk_log;
    bitmap = FILE_CACHE_STATE_BITMAP(state);
    for (uint32 i = 0; i < chunks; i++)
        InitBufferTag(&state->chunks[i], &((NRelFileInfo) {DEFAULTTABLESPACE_OID, MyDatabaseId, 900000}),
                      MAIN_FORKNUM, i << chunk_log);
    for (uint32 i = 0; i < lengthof(pages); i++)
        BITMAP_SET(bitmap, pages[i]);
    return state;
}

PG_FUNCTION_INFO_V1(lfc_test_manifest);
Datum
lfc_test_manifest(PG_FUNCTION_ARGS)
{
    PG_RETURN_BYTEA_P((bytea *) probe_prewarm_manifest());
}

PG_FUNCTION_INFO_V1(lfc_test_prewarm);
Datum
lfc_test_prewarm(PG_FUNCTION_ARGS)
{
    FileCacheState *state = probe_prewarm_manifest();
    lfc_prewarm(state, PG_GETARG_UINT32(0));
    pfree(state);
    PG_RETURN_VOID();
}

static void
request_shmem(void)
{
    if (previous_request)
        previous_request();
    LfcShmemRequest();
    RequestAddinShmemSpace(sizeof(ProbeGrants));
}

static void
startup_shmem(void)
{
    bool found;
    if (previous_startup)
        previous_startup();
    LWLockAcquire(AddinShmemInitLock, LW_EXCLUSIVE);
    LfcShmemInit();
    probe_grants = ShmemInitStruct("isolated LFC grant samples", sizeof(ProbeGrants), &found);
    if (!found)
        memset(probe_grants, 0, sizeof(ProbeGrants));
    LWLockRelease(AddinShmemInitLock);
}

void _PG_init(void);
void
_PG_init(void)
{
    lfc_init();
    previous_request = shmem_request_hook;
    shmem_request_hook = request_shmem;
    previous_startup = shmem_startup_hook;
    shmem_startup_hook = startup_shmem;
}

static NRelFileInfo
test_relation(void)
{
    NRelFileInfo rinfo = {DEFAULTTABLESPACE_OID, MyDatabaseId, 900000};
    return rinfo;
}

PG_FUNCTION_INFO_V1(lfc_test_fill);
Datum
lfc_test_fill(PG_FUNCTION_ARGS)
{
    BlockNumber block = PG_GETARG_UINT32(0);
    char data[BLCKSZ];
    memset(data, (block % 251) + 1, sizeof(data));
    lfc_write(test_relation(), MAIN_FORKNUM, block, data);
    PG_RETURN_BOOL(lfc_cache_contains(test_relation(), MAIN_FORKNUM, block));
}

PG_FUNCTION_INFO_V1(lfc_test_read);
Datum
lfc_test_read(PG_FUNCTION_ARGS)
{
    BlockNumber block = PG_GETARG_UINT32(0);
    char data[BLCKSZ];
    if (!lfc_read(test_relation(), MAIN_FORKNUM, block, data))
        PG_RETURN_BOOL(false);
    for (int i = 0; i < BLCKSZ; i++)
        if (data[i] != (char) ((block % 251) + 1))
            elog(ERROR, "real LFC returned different test page bytes");
    PG_RETURN_BOOL(true);
}

PG_FUNCTION_INFO_V1(lfc_test_close);
Datum
lfc_test_close(PG_FUNCTION_ARGS)
{
    lfc_close_file();
    PG_RETURN_VOID();
}

PG_FUNCTION_INFO_V1(lfc_test_limit);
Datum
lfc_test_limit(PG_FUNCTION_ARGS)
{
    int limit = PG_GETARG_INT32(0);
    if (limit < 0 || limit > lfc_max_size)
        elog(ERROR, "invalid component test limit");
    lfc_change_limit_hook(limit, NULL);
    PG_RETURN_VOID();
}

PG_FUNCTION_INFO_V1(lfc_test_disabled_prewarm);
Datum
lfc_test_disabled_prewarm(PG_FUNCTION_ARGS)
{
    if (LFC_ENABLED())
        elog(ERROR, "component fixture requires disabled LFC");
    lfc_prewarm(NULL, 1);
    PG_RETURN_VOID();
}

PG_FUNCTION_INFO_V1(lfc_test_open_failure);
Datum
lfc_test_open_failure(PG_FUNCTION_ARGS)
{
    bool opened;
    lfc_close_file();
    if (unlink(lfc_path) != 0)
        elog(ERROR, "cannot remove isolated test cache path");
    LWLockAcquire(lfc_lock, LW_EXCLUSIVE);
    opened = lfc_ensure_opened();
    LWLockRelease(lfc_lock);
    PG_RETURN_BOOL(opened);
}

/* 以下只驱动真实 throttle/原锁，不模拟 Pageserver 或完整预热管理器。 */
PG_FUNCTION_INFO_V1(lfc_test_gate_begin);
Datum
lfc_test_gate_begin(PG_FUNCTION_ARGS)
{
    int rate_kb = PG_GETARG_INT32(0);
    if (rate_kb < 0 || rate_kb > 1048576)
        elog(ERROR, "invalid component request rate");
    LWLockAcquire(lfc_lock, LW_EXCLUSIVE);
    probe_grants->count = 0;
    lfc_ctl->prewarm_active = true;
    lfc_ctl->prewarm_canceled = false;
    lfc_ctl->prewarm_next_request_us = 0;
    lfc_ctl->prewarm_rate_bytes = (uint64) rate_kb * 1024;
    LWLockRelease(lfc_lock);
    PG_RETURN_VOID();
}

PG_FUNCTION_INFO_V1(lfc_test_grants);
Datum
lfc_test_grants(PG_FUNCTION_ARGS)
{
    int count = PG_GETARG_INT32(0);
    int granted = 0;
    if (count < 0 || count > 128)
        elog(ERROR, "invalid component grant count");
    for (int i = 0; i < count; i++)
    {
        instr_time now;
        if (!lfc_prewarm_throttle())
            break;
        LWLockAcquire(lfc_lock, LW_EXCLUSIVE);
        if (probe_grants->count == lengthof(probe_grants->timestamps))
        {
            LWLockRelease(lfc_lock);
            elog(ERROR, "bounded component samples exhausted");
        }
        INSTR_TIME_SET_CURRENT(now);
        probe_grants->timestamps[probe_grants->count++] = (uint64) INSTR_TIME_GET_MICROSEC(now);
        LWLockRelease(lfc_lock);
        granted++;
    }
    PG_RETURN_INT32(granted);
}

PG_FUNCTION_INFO_V1(lfc_test_gate_cancel);
Datum
lfc_test_gate_cancel(PG_FUNCTION_ARGS)
{
    LWLockAcquire(lfc_lock, LW_EXCLUSIVE);
    lfc_ctl->prewarm_canceled = true;
    /* 此入口只收尾手工 limiter 夹具；产品管理器只能由原句柄证明退出。 */
    lfc_ctl->prewarm_active = false;
    LWLockRelease(lfc_lock);
    PG_RETURN_VOID();
}

PG_FUNCTION_INFO_V1(lfc_test_gate_samples);
Datum
lfc_test_gate_samples(PG_FUNCTION_ARGS)
{
    ProbeGrants samples;
    StringInfoData result;
    LWLockAcquire(lfc_lock, LW_SHARED);
    samples = *probe_grants;
    LWLockRelease(lfc_lock);
    initStringInfo(&result);
    appendStringInfoChar(&result, '[');
    for (uint32 i = 0; i < samples.count; i++)
        appendStringInfo(&result, "%s" UINT64_FORMAT, i == 0 ? "" : ",", samples.timestamps[i]);
    appendStringInfoChar(&result, ']');
    return DirectFunctionCall1(jsonb_in, CStringGetDatum(result.data));
}
