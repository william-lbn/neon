#ifndef NEON_LFC_PREWARM_RATE_H
#define NEON_LFC_PREWARM_RATE_H

#include <stdbool.h>
#include <stdint.h>

/*
 * 共享预热任务的请求许可，调用方在原 LFC 锁下串行发放，再到锁外请求。
 * 所有 Worker 共用 next_us，绝不各自取得完整带宽。向上取整间隔，不让
 * 等待者提前占有未来许可；调度延迟后重新竞争，不能集中兑现过期时隙。
 * 这里只约束请求字节的许可发放，不声称限制协议开销、网络调度抖动或
 * 代替 Host/Guest 硬预算。
 */
static inline bool
lfc_prewarm_reserve_slot(uint64_t now_us, uint64_t rate_bytes,
                         uint64_t page_bytes, uint64_t *next_us,
                         uint64_t *dispatch_us)
{
    uint64_t interval, start, numerator;

    if (page_bytes == 0 || page_bytes > UINT64_MAX / 1000000)
        return false;
    if (rate_bytes == 0)
    {
        *dispatch_us = now_us;
        return true;
    }
    numerator = page_bytes * 1000000;
    interval = numerator / rate_bytes + (numerator % rate_bytes != 0);
    start = now_us > *next_us ? now_us : *next_us;
    if (start > UINT64_MAX - interval)
        return false;
    *dispatch_us = start;
    *next_us = start + interval;
    return true;
}

typedef enum LfcPrewarmSlotResult
{
    LFC_PREWARM_SLOT_INVALID,
    LFC_PREWARM_SLOT_WAIT,
    LFC_PREWARM_SLOT_READY
} LfcPrewarmSlotResult;

static inline LfcPrewarmSlotResult
lfc_prewarm_try_slot(uint64_t now_us, uint64_t rate_bytes,
                    uint64_t page_bytes, uint64_t *next_us,
                    uint64_t *wake_us)
{
    if (page_bytes == 0 || page_bytes > UINT64_MAX / 1000000)
        return LFC_PREWARM_SLOT_INVALID;
    if (rate_bytes != 0 && now_us < *next_us)
    {
        *wake_us = *next_us;
        return LFC_PREWARM_SLOT_WAIT;
    }
    return lfc_prewarm_reserve_slot(now_us, rate_bytes, page_bytes, next_us, wake_us)
        ? LFC_PREWARM_SLOT_READY : LFC_PREWARM_SLOT_INVALID;
}

#endif
