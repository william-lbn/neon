#ifndef NEON_LFC_DESCRIPTOR_TRACKER_H
#define NEON_LFC_DESCRIPTOR_TRACKER_H

#include <stdbool.h>
#include <stdint.h>

/*
 * 原 LFC 锁下更新。计数包含本 boot 的所有代次，不依赖 PID 复用或只读者
 * 当前持有的一个 fd。只证明同步 LFC 描述符退出；不证明内核 writeback、
 * page cache/normal 或 Host 容量释放。失败与溢出永久保留未知，直到新 boot。
 */
typedef struct LfcDescriptorTracker
{
    uint64_t references;
    bool uncertain;
} LfcDescriptorTracker;

static inline void
lfc_descriptor_opened(LfcDescriptorTracker *tracker)
{
    if (tracker->references == UINT64_MAX)
        tracker->uncertain = true;
    else
        tracker->references++;
}

static inline void
lfc_descriptor_closed(LfcDescriptorTracker *tracker, bool close_succeeded)
{
    if (!close_succeeded || tracker->references == 0)
        tracker->uncertain = true;
    else
        tracker->references--;
}

static inline bool
lfc_descriptors_drained(const LfcDescriptorTracker *tracker, bool disabled)
{
    return disabled && !tracker->uncertain && tracker->references == 0;
}

#endif
