/* 原 Owner 的 LFC 子步骤；不提供 normal/VM/Host 释放许可。 */
#ifndef NEON_LFC_ALLOCATION_H
#define NEON_LFC_ALLOCATION_H

#define LFC_ALLOCATION_JSON_BYTES 4096

typedef struct LfcAllocationRequest
{
    uint64 boot_id;
    uint64 issuer_epoch;
    uint64 revision;
    uint64 operation_id_high;
    uint64 operation_id_low;
    uint64 step_ordinal;
    uint64 capacity_generation;
    uint64 cache_generation;
    uint64 cache_sequence;
    uint64 from_limit_bytes;
    uint64 to_limit_bytes;
    uint64 deadline_unix_ms;
    unsigned char context_hash[32];
    char original_json[LFC_ALLOCATION_JSON_BYTES];
} LfcAllocationRequest;

/* 每 boot 只有一个有界原记录。Unknown 不会由超时、重放或新 Owner 清除。 */
typedef struct LfcAllocationState
{
    bool controlled;
    uint8 phase; /* 0=none, 1=unconfirmed, 2=applied */
    LfcAllocationRequest request;
    uint64 result_generation;
    uint64 result_sequence;
} LfcAllocationState;

extern char *LfcControlAllocation(const LfcAllocationRequest *request, bool execute);
#endif
