#ifndef NEON_LFC_PREWARM_RATE_H
#define NEON_LFC_PREWARM_RATE_H

#include <stdbool.h>
#include <stdint.h>

/*
 * 共享预热任务的请求时隙，调用方在原 LFC 锁下串行保留，再到锁外等待。
 * 所有 Worker 共用 next_us，绝不各自取得完整带宽。最多允许一个页面的
 * 初始突发；向上取整间隔，禁止整数截断造成超速。单调时钟无追赶突发。
 * 这里只约束预取请求字节，不声称限制协议开销或替代 Host/Guest 硬预算。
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

#endif
