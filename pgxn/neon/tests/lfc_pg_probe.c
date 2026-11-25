/*
 * 仅供独立 PG 组件测试，不加入发行 Makefile、不安装到产品。
 * 直接编译原 file_cache.c/hll.c/neon_utils.c，在真实 PG 后端和 VFS 中检查
 * 描述符生命周期。Pageserver/预取不可达，调用立即失败；本夹具不验证
 * 远端读写、Guest/normal、共享发行或生产资格。
 */
#include "../file_cache.c"
#include "catalog/pg_tablespace_d.h"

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
} ProbeGrants;
static ProbeGrants *probe_grants;

void
communicator_prefetch_register_bufferv(BufferTag tag, neon_request_lsns *lsns,
                                     BlockNumber nblocks, const bits8 *mask)
{
    elog(ERROR, "isolated LFC fixture cannot issue Pageserver prefetch");
}

bool
communicator_prefetch_receive(BufferTag tag)
{
    elog(ERROR, "isolated LFC fixture cannot receive Pageserver prefetch");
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
