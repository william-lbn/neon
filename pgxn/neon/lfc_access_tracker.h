#ifndef NEON_LFC_ACCESS_TRACKER_H
#define NEON_LFC_ACCESS_TRACKER_H

#include <stdbool.h>
#include <stdint.h>

/* 原 LFC 锁保护的跨代计数；关闭清空哈希表时不能清空这些责任。
 * I/O scope 包含同步 syscall 前后的持有区间，不包含内核异步回写。
 * 未知、下溢与溢出只关闭证明，不能因为随后读到零而恢复资格。 */
typedef struct LfcAccessTracker
{
    uint64_t operations;
    uint64_t io_scopes;
    bool uncertain;
} LfcAccessTracker;

static inline void
lfc_access_count_add(uint64_t *count, bool *uncertain)
{
    if (*count == UINT64_MAX)
        *uncertain = true;
    else
        ++*count;
}

static inline void
lfc_access_count_remove(uint64_t *count, uint64_t amount, bool *uncertain)
{
    if (amount > *count)
        *uncertain = true;
    else
        *count -= amount;
}

static inline bool
lfc_accesses_drained(const LfcAccessTracker *tracker, bool disabled)
{
    return disabled && !tracker->uncertain && tracker->operations == 0 &&
        tracker->io_scopes == 0;
}

#endif
