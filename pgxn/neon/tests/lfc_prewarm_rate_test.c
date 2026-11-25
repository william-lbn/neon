#include <assert.h>
#include <stdint.h>
#include "../lfc_prewarm_rate.h"

int main(void)
{
    uint64_t next = 0, dispatch = 0;

    /* 八个 Worker 以相同采样时刻竞争，仍共用一份 1 MiB/s 的额度。 */
    for (unsigned i = 0; i < 1024; i++)
    {
        assert(lfc_prewarm_reserve_slot(1000, 1024 * 1024, 8192, &next, &dispatch));
        assert(dispatch == 1000 + (uint64_t) i * 7813);
    }
    /* 空闲不积累无限突发，过期时隙也不会追赶发送。 */
    assert(lfc_prewarm_reserve_slot(20000000, 1024 * 1024, 8192, &next, &dispatch));
    assert(dispatch == 20000000);
    assert(lfc_prewarm_reserve_slot(20000000, 1024 * 1024, 8192, &next, &dispatch));
    assert(dispatch == 20007813);
    /* 非整除速率保守向上取整；零保留历史不限速语义。 */
    next = 0;
    assert(lfc_prewarm_reserve_slot(1, 3000000, 8192, &next, &dispatch));
    assert(next == 2732);
    assert(lfc_prewarm_reserve_slot(2, 0, 8192, &next, &dispatch));
    assert(dispatch == 2 && next == 2732);
    /* 畸形参数和溢出不改变原时隙，不通过回绕产生额外额度。 */
    next = UINT64_MAX - 1;
    dispatch = 42;
    assert(!lfc_prewarm_reserve_slot(0, 1, 8192, &next, &dispatch));
    assert(next == UINT64_MAX - 1 && dispatch == 42);
    assert(!lfc_prewarm_reserve_slot(0, 1, UINT64_MAX, &next, &dispatch));
    assert(!lfc_prewarm_reserve_slot(0, 1, 0, &next, &dispatch));
    next = 0;
    assert(lfc_prewarm_reserve_slot(1, UINT64_MAX, 8192, &next, &dispatch));
    assert(next == 2);
    return 0;
}
