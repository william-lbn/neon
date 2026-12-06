/*
 * 测试专用 Page API：执行原 communicator、请求/响应验证和真实 LFC VFS。
 * 固定 relation/LSN/合成页，拒绝其他数据；不连接真实 Pageserver。
 * 未覆盖的外部 Provider 入口显式 ERROR，不以返回假成功掩盖依赖。
 */
#include "../communicator.c"

neon_per_backend_counters *neon_per_backend_counters_shared;
int flush_every_n_requests;
int neon_protocol_version = 3;
char *neon_tenant = "00000000000000000000000000000001";
char *neon_timeline = "00000000000000000000000000000002";
uint32 WAIT_EVENT_NEON_PS_READ = PG_WAIT_EXTENSION;

static NeonGetPageRequest probe_requests[8];
static uint32 probe_sent, probe_received;
static NeonRequestId probe_request_id;

void inc_getpage_wait(uint64 latency) { }

shardno_t
get_shard_number(BufferTag *tag)
{
    if (BufTagGetRelNumber(tag) != 900000 || tag->forkNum != MAIN_FORKNUM ||
        tag->blockNum >= 256)
        elog(ERROR, "isolated communicator cannot select a real storage shard");
    return 0;
}

void
neon_get_request_lsns(NRelFileInfo rinfo, ForkNumber forknum, BlockNumber blkno,
                      neon_request_lsns *output, BlockNumber nblocks)
{
    if (NInfoGetRelNumber(rinfo) != 900000 || forknum != MAIN_FORKNUM ||
        nblocks != 1 || blkno >= 256)
        elog(ERROR, "isolated communicator cannot infer real request LSNs");
    *output = (neon_request_lsns) {.request_lsn = 512, .effective_request_lsn = 512,
                                  .not_modified_since = 256};
}

static bool
probe_send(shardno_t shard, NeonRequest *request)
{
    int mode;
    if (shard != 0 || request->tag != T_NeonGetPageRequest)
        elog(ERROR, "isolated Page API only permits fixture getpage requests");
    LWLockAcquire(lfc_lock, LW_EXCLUSIVE);
    mode = probe_grants->network_mode;
    probe_grants->network_requests++;
    probe_grants->network_worker = MyProcPid;
    LWLockRelease(lfc_lock);
    if (mode == 0)
        elog(ERROR, "isolated Page API cannot access real Pageserver");
    if (mode == 2)
        for (;;)
        {
            CHECK_FOR_INTERRUPTS();
            WaitLatch(MyLatch, WL_LATCH_SET | WL_TIMEOUT | WL_EXIT_ON_PM_DEATH,
                      10L, PG_WAIT_EXTENSION);
            ResetLatch(MyLatch);
        }
    if (mode == 5)
    {
        prefetch_on_ps_disconnect();
        return false;
    }
    if (probe_sent - probe_received >= lengthof(probe_requests))
        elog(ERROR, "isolated Page API exceeded bounded original requests");
    request->reqid = ((uint64) MyProcPid << 32) | ++probe_request_id;
    probe_requests[probe_sent++ % lengthof(probe_requests)] = *(NeonGetPageRequest *) request;
    return true;
}

static NeonResponse *
probe_receive(shardno_t shard)
{
    NeonGetPageRequest request;
    StringInfoData wire;
    NeonResponse *response;
    int mode;
    if (shard != 0 || probe_received == probe_sent)
        elog(ERROR, "isolated Page API received an unissued request");
    request = probe_requests[probe_received++ % lengthof(probe_requests)];
    LWLockAcquire(lfc_lock, LW_SHARED);
    mode = probe_grants->network_mode;
    LWLockRelease(lfc_lock);
    if (mode == 4)
    {
        prefetch_on_ps_disconnect();
        return NULL;
    }
    if (mode != 1 && mode != 3)
        elog(ERROR, "isolated Page API cannot produce this response mode");
    /* 构造受控协议字节，响应大小和柔性数组由产品原解包器负责。 */
    initStringInfo(&wire);
    pq_sendbyte(&wire, mode == 1 ? T_NeonErrorResponse : T_NeonGetPageResponse);
    if (neon_protocol_version >= 3)
    {
        pq_sendint64(&wire, request.hdr.reqid);
        pq_sendint64(&wire, request.hdr.lsn);
        pq_sendint64(&wire, request.hdr.not_modified_since);
    }
    if (mode == 3)
    {
        char page[BLCKSZ];
        if (neon_protocol_version >= 3)
        {
            pq_sendint32(&wire, NInfoGetSpcOid(request.rinfo));
            pq_sendint32(&wire, NInfoGetDbOid(request.rinfo));
            pq_sendint32(&wire, NInfoGetRelNumber(request.rinfo));
            pq_sendbyte(&wire, request.forknum);
            pq_sendint32(&wire, request.blkno);
        }
        memset(page, (request.blkno % 251) + 1, sizeof(page));
        pq_sendbytes(&wire, page, sizeof(page));
    }
    else
        pq_sendstring(&wire, "isolated unavailable page");
    response = nm_unpack_response(&wire);
    pfree(wire.data);
    return response;
}

static NeonResponse *probe_try_receive(shardno_t shard) { return NULL; }
static bool probe_flush(shardno_t shard) { return true; }
static void
probe_disconnect(shardno_t shard)
{
    if (shard != 0)
        elog(ERROR, "isolated Page API cannot disconnect this shard");
    /* 底层连接关闭清理自己的收发队列。失联入口只通知 communicator 一次。 */
    probe_received = probe_sent;
}
static page_server_api probe_api = {probe_send, probe_receive, probe_try_receive,
                                   probe_flush, probe_disconnect};

static void
probe_comm_init(void)
{
    /* 新受管fixture才注册准确生产GUC/assign路径；旧8槽夹具保留。 */
    if (getenv("NEON_DSGA_PREWARM_ENVELOPE_V1") != NULL)
        DefineCustomIntVariable("neon.readahead_buffer_size", "isolated managed original slots", NULL,
            &readahead_buffer_size, 128, 16, 1024, PGC_USERSET, 0, NULL,
            (GucIntAssignHook) readahead_buffer_resize, NULL);

    page_server = &probe_api;
    readahead_getpage_pull_timeout_ms = 0;
    pg_init_communicator();
}

static void
probe_comm_injection(const char *name)
{
    int fault;
    if (strcmp(name, "neon-prewarm-before-consume") != 0)
        return;
    LWLockAcquire(lfc_lock, LW_EXCLUSIVE);
    fault = probe_grants->comm_fault;
    probe_grants->comm_fault = 0;
    LWLockRelease(lfc_lock);
    if (fault == 1)
    {
        int size = readahead_buffer_size == 8 ? 16 : 8;
        readahead_buffer_resize(size, NULL);
        readahead_buffer_size = size;
    }
    else if (fault == 2)
    {
        BufferTag tag = GetPrfSlot(MyPState->ring_last)->buftag;
        prefetch_set_unused(MyPState->ring_last);
        /* 让同一物理槽位被后继请求占用；原接收者不得替它消费/清理。 */
        for (int i = 0; i < readahead_buffer_size; i++)
        {
            uint64 index;
            tag.blockNum++;
            index = prefetch_register_bufferv(tag, NULL, 1, NULL, true);
            if (!prefetch_wait_for(index))
                elog(ERROR, "isolated successor request was not received");
            if (i + 1 != readahead_buffer_size)
                prefetch_set_unused(index);
        }
    }
}

PG_FUNCTION_INFO_V1(lfc_test_comm_fault);
Datum
lfc_test_comm_fault(PG_FUNCTION_ARGS)
{
    LWLockAcquire(lfc_lock, LW_EXCLUSIVE);
    probe_grants->comm_fault = PG_GETARG_INT32(0);
    LWLockRelease(lfc_lock);
    PG_RETURN_VOID();
}

PG_FUNCTION_INFO_V1(lfc_test_comm_register);
Datum
lfc_test_comm_register(PG_FUNCTION_ARGS)
{
    BufferTag tag;
    BlockNumber block = PG_GETARG_UINT32(0);
    communicator_init();
    InitBufferTag(&tag, &((NRelFileInfo) {DEFAULTTABLESPACE_OID, MyDatabaseId, 900000}),
                  MAIN_FORKNUM, block);
    lfc_store_prefetch_result = true;
    communicator_prefetch_register_bufferv(tag, NULL, 1, NULL);
    PG_RETURN_VOID();
}

PG_FUNCTION_INFO_V1(lfc_test_comm_receive);
Datum
lfc_test_comm_receive(PG_FUNCTION_ARGS)
{
    BufferTag tag;
    bool stored;
    communicator_init();
    InitBufferTag(&tag, &((NRelFileInfo) {DEFAULTTABLESPACE_OID, MyDatabaseId, 900000}),
                  MAIN_FORKNUM, PG_GETARG_UINT32(0));
    readpage_reentrant_guard = true;
    stored = communicator_prefetch_receive(tag);
    readpage_reentrant_guard = false;
    PG_RETURN_BOOL(stored);
}

PG_FUNCTION_INFO_V1(lfc_test_comm_state);
Datum
lfc_test_comm_state(PG_FUNCTION_ARGS)
{
    StringInfoData output;
    communicator_init();
    initStringInfo(&output);
    appendStringInfo(&output, "{\"inflight\":%d,\"buffered\":%d,\"unused\":%d,\"slots\":%d}",
                     MyPState->n_requests_inflight, MyPState->n_responses_buffered,
                     MyPState->n_unused, readahead_buffer_size);
    return DirectFunctionCall1(jsonb_in, CStringGetDatum(output.data));
}
