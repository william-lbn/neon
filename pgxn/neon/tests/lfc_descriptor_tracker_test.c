/* Linux 组件测试：真实多进程 fd、unlink/recreate、正常/异常退出及未知结果。 */
#define _GNU_SOURCE
#include "../lfc_descriptor_tracker.h"

#include <assert.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

typedef struct Shared
{
    pthread_mutex_t lock;
    LfcDescriptorTracker descriptors;
} Shared;

static Shared *shared;
static int local_fd = -1;

static int
open_tracked(const char *path)
{
    int fd = open(path, O_RDWR);
    assert(fd >= 0);
    assert(pthread_mutex_lock(&shared->lock) == 0);
    lfc_descriptor_opened(&shared->descriptors);
    assert(pthread_mutex_unlock(&shared->lock) == 0);
    return fd;
}

static void
close_local(void)
{
    if (local_fd >= 0)
    {
        assert(pthread_mutex_lock(&shared->lock) == 0);
        lfc_descriptor_closed(&shared->descriptors, close(local_fd) == 0);
        local_fd = -1;
        assert(pthread_mutex_unlock(&shared->lock) == 0);
    }
}

static LfcDescriptorTracker
snapshot(void)
{
    LfcDescriptorTracker result;
    assert(pthread_mutex_lock(&shared->lock) == 0);
    result = shared->descriptors;
    assert(pthread_mutex_unlock(&shared->lock) == 0);
    return result;
}

static void
make_file(const char *path)
{
    const char data[] = "original generation";
    int fd = open(path, O_CREAT | O_EXCL | O_RDWR, 0600);
    assert(fd >= 0);
    assert(write(fd, data, sizeof(data)) == sizeof(data));
    assert(close(fd) == 0);
}

static void
replace_file(const char *path)
{
    int fd;
    assert(unlink(path) == 0);
    fd = open(path, O_CREAT | O_EXCL | O_RDWR, 0600);
    assert(fd >= 0);
    assert(close(fd) == 0);
}

static void
check_refs(uint64_t expected, bool disabled)
{
    LfcDescriptorTracker actual = snapshot();
    assert(!actual.uncertain && actual.references == expected);
    assert(lfc_descriptors_drained(&actual, disabled) == (disabled && expected == 0));
}

static void
real_retired_descriptors(const char *path)
{
    int ready[2], release[2][2];
    pid_t children[2];
    struct stat before, after;
    char byte;

    assert(pipe(ready) == 0);
    for (int i = 0; i < 2; i++)
        assert(pipe(release[i]) == 0);
    for (int i = 0; i < 2; i++)
    {
        children[i] = fork();
        assert(children[i] >= 0);
        if (children[i] == 0)
        {
            char data[32] = {0};
            local_fd = open_tracked(path);
            assert(atexit(close_local) == 0);
            assert(write(ready[1], "r", 1) == 1);
            assert(read(release[i][0], &byte, 1) == 1);
            /* 原 inode 已取消链接，旧 fd 仍可同步读取，不能由新路径零大小
             * 推导它已退出。两个子进程分别通过退出回调结清自己的引用。 */
            assert(fstat(local_fd, &after) == 0 && after.st_nlink == 0);
            assert(pread(local_fd, data, sizeof(data), 0) > 0);
            assert(strcmp(data, "original generation") == 0);
            exit(0);
        }
    }
    assert(read(ready[0], &byte, 1) == 1);
    assert(read(ready[0], &byte, 1) == 1);
    assert(stat(path, &before) == 0);
    replace_file(path);
    assert(stat(path, &after) == 0 && after.st_size == 0 && after.st_blocks == 0);
    assert(before.st_ino != after.st_ino);
    check_refs(2, true);

    /* 再启用的新一代也计入总数；第二次关闭不能遗忘最早一代的旧引用。 */
    local_fd = open_tracked(path);
    check_refs(3, false);
    replace_file(path);
    close_local();
    check_refs(2, true);
    for (int i = 0; i < 2; i++)
    {
        int status;
        assert(write(release[i][1], "x", 1) == 1);
        assert(waitpid(children[i], &status, 0) == children[i]);
        assert(WIFEXITED(status) && WEXITSTATUS(status) == 0);
        check_refs(1 - i, true);
        assert(close(release[i][0]) == 0 && close(release[i][1]) == 0);
    }
    check_refs(0, false);
    assert(close(ready[0]) == 0 && close(ready[1]) == 0);
}

static void
unknown_results(const char *path)
{
    LfcDescriptorTracker actual;
    pid_t child = fork();
    int status;
    assert(child >= 0);
    if (child == 0)
    {
        local_fd = open_tracked(path);
        /* 模拟未经过 PG 共享清理的退出。OS 已关闭 fd，但读者不可凭 PID
         * 消失抵扣原责任；PG 新 boot 以外始终保留保守计数。 */
        _exit(0);
    }
    assert(waitpid(child, &status, 0) == child && WIFEXITED(status));
    check_refs(1, true);

    local_fd = open_tracked(path);
    assert(close(local_fd) == 0);
    close_local(); /* EBADF 是未知结果，不能减去或假装原描述符已结清。 */
    actual = snapshot();
    assert(actual.uncertain && actual.references == 2);
    assert(!lfc_descriptors_drained(&actual, true));
    local_fd = open_tracked(path);
    close_local();
    actual = snapshot();
    assert(actual.uncertain && actual.references == 2);
}

int
main(void)
{
    char directory[] = "/tmp/lfc-descriptor-test-XXXXXX";
    char path[128];
    pthread_mutexattr_t attr;
    LfcDescriptorTracker overflow = {UINT64_MAX, false};
    LfcDescriptorTracker underflow = {0};

    shared = mmap(NULL, sizeof(*shared), PROT_READ | PROT_WRITE,
                  MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    assert(shared != MAP_FAILED);
    assert(pthread_mutexattr_init(&attr) == 0);
    assert(pthread_mutexattr_setpshared(&attr, PTHREAD_PROCESS_SHARED) == 0);
    assert(pthread_mutex_init(&shared->lock, &attr) == 0);
    assert(pthread_mutexattr_destroy(&attr) == 0);
    assert(mkdtemp(directory) != NULL);
    assert((size_t) snprintf(path, sizeof(path), "%s/cache", directory) < sizeof(path));
    make_file(path);
    real_retired_descriptors(path);
    unknown_results(path);

    lfc_descriptor_opened(&overflow);
    assert(overflow.references == UINT64_MAX && overflow.uncertain);
    lfc_descriptor_closed(&overflow, true);
    assert(!lfc_descriptors_drained(&overflow, true));
    lfc_descriptor_closed(&underflow, true);
    assert(underflow.references == 0 && underflow.uncertain);
    assert(unlink(path) == 0 && rmdir(directory) == 0);
    assert(pthread_mutex_destroy(&shared->lock) == 0);
    assert(munmap(shared, sizeof(*shared)) == 0);
    puts("PASS: retired generations, process exit, close uncertainty and overflow");
    return 0;
}
