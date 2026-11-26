/* 原出生来源的静态预热窗口；不是任务票据或可回收额度。 */
#ifndef NEON_LFC_PREWARM_ENVELOPE_H
#define NEON_LFC_PREWARM_ENVELOPE_H

typedef struct LfcPrewarmEnvelope
{
    bool present;
    bool enabled;
    uint64 pg_private_reserve_bytes;
    uint64 compute_outside_reserve_bytes;
    uint64 metadata_decoded_max_bytes;
    uint64 metadata_encoded_max_bytes;
    uint64 decompress_window_max_bytes;
    uint32 workers_max;
    uint32 batch_pages_max;
    uint32 requests_per_second_max;
    uint32 task_pages_max;
    uint32 task_lifetime_ms_max;
    char source[4][65];
} LfcPrewarmEnvelope;

extern char *LfcPrewarmEnvelopeJson(const char *vm_uid, const char *compute_id, uint64 boot);
#endif
