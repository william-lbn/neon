# LFC 独立验证

这些测试不修改 CI、发行锁或 Chart，也不替代最终 Guest/normal/Host 与业务端到端资格。

## 无 PostgreSQL 的边界与 Linux 组件测试

从 `pgxn/neon` 执行，输出放独立构建目录：

```sh
cc -std=gnu99 -g -Wall -Wextra -Werror -fsanitize=address,undefined \
  -fno-omit-frame-pointer tests/lfc_prewarm_rate_test.c -o /tmp/lfc-rate-test
/tmp/lfc-rate-test
cc -std=gnu99 -g -Wall -Wextra -Werror -fsanitize=address,undefined \
  -fno-omit-frame-pointer -pthread tests/lfc_descriptor_tracker_test.c -o /tmp/lfc-fd-test
/tmp/lfc-fd-test
cc -std=gnu99 -g -Wall -Wextra -Werror -fsanitize=address,undefined \
  -fno-omit-frame-pointer tests/lfc_prewarm_task_test.c -o /tmp/lfc-task-test
/tmp/lfc-task-test
cc -std=gnu99 -g -Wall -Wextra -Werror -fsanitize=address,undefined \
  -fno-omit-frame-pointer tests/lfc_access_tracker_test.c -o /tmp/lfc-access-test
/tmp/lfc-access-test
```

描述符测试使用真实多进程和 VFS，覆盖 unlink/recreate 后旧 fd 继续存在、多个退役代次、正常/未清理退出、关闭失败与计数溢出。它只证明描述符记账边界，不证明内核异步 writeback 或物理预算释放。

## 真实 PG17/18 后端组件

`lfc_pg_probe.c` 直接包含本仓 `file_cache.c`；驱动还编译本仓的 `hll.c` 和 `neon_utils.c`。预取默认报错；受控网络接口只校验原请求/空回包的标签及顺序，或等待取消。VFS 用例另外为夹具自身的固定 relation 提供合成页面和固定 LSN，调用原读/写/预取路径，不推测真实 Neon 数据历史、不访问网络。编译时仅将 worker 库路径指向本夹具，产品默认仍为 `neon`。不使用旧业务镜像，测试模块不进入发行 Makefile。

在独立 Linux 构建根准备从准确 Neon gitlink 构建安装的 `headers-pg17/`、`headers-pg18/`，并建立 `evidence/`。需要 `cc`、libcurl 开发库、Python3、runuser、nobody 用户，以及创建专用非特权 PG 测试实例的权限。指定一个尚不存在的测试根：

```sh
python3 -B pgxn/neon/tests/lfc_pg_component.py /path/to/build-root /tmp/new-lfc-fixture
```

驱动从实际 `pg_config` 取得编译参数，复制指定 PG 安装到新测试根，以 nobody 启动 Unix socket 专用实例；不使用 TCP 端口监听。覆盖真实写读、非零缩小、关闭后的旧 inode 与跨后端 fd、显式/退出清理、重开、禁止关闭后预热重开，以及原排他锁内 open 失败。这里通过测试入口调用原 assign hook，不声称验证完整配置传播或 Pageserver/Guest 链。

测试输出包含准确范围。`descriptor_drain.status=drained` 只说明本 boot 内计数覆盖的 LFC 描述符均退出；顶层 `release_proven` 和 `release_authorized` 仍为 false。父 normal/Host 预算必须等独立完整结算证明。

`lfc_access_component.py` 验证原跨代同步作用域：空闲 Backend 自动关闭、中断链保持、原读/写/预取关闭重叠、递归换代不覆盖外层 fd、真实 PENDING/CV 等待取消、原 ResourceOwner 的 ERROR/FATAL 清理、有限槽复用、已 unlink 旧文件上的实际写入字节、真实 syscall 失败与 errno，以及 generation 耗尽后不回绕/重启用。预取仅在原代实际发布页面时返回成功。`synchronous_drain` 结合全部描述符及预热状态，不将信号或当前空文件当作退出证明；它仍不证明内核异步 writeback、normal 或 Host 释放。

同一组件驱动还用四个真实 PG 后端共同调用原限速函数，覆盖聚合许可速率、SIGSTOP/SIGCONT 后不集中兑现旧时隙、取消后迅速退出及后继请求，不把请求许可速率写成网络层绝对带宽。

真实管理器通过原生动态 worker 验证稀疏 chunk 分区、同一 bitmap 字节的缓存命中清位、Worker 异常、部分注册失败、SQL 取消保留原 SQLSTATE、后继任务以及父进程 FATAL 清理。一个被 SIGSTOP 的原 Worker 使退出无法确认；父任务必须继续 active、拒绝覆盖，并在新 postmaster boot 后恢复。驱动核实该 PID 的父进程与二进制，finally 恢复 SIGCONT，关闭自己的数据库。受控预取不验证 Pageserver、远端 I/O、Guest/normal 或 Host 释放。

`lfc_prewarm_task_test.c` 验证原任务状态机、零资源预约的退出/过期、原 Actor、序号耗尽、未知保留和错序号。PG 组件还调用原 C 管理入口，验证真实 Backend/user/database、HMAC/新 boot、重复执行、取消和旧回执不借后继计数。`lfc_task_component.py` 仅使用显式空 1.19 目录夹具来执行本仓 1.19↔1.20 的原升级/降级脚本及 ACL，不能把它写成完整 Neon 扩展安装验证。

新维护 SQL 的原票据仅观察预热管理器；所有回执都保持 `release_authorized=false`。Compute_ctl 严格解码单元位于 `compute_tools/src/compute_prewarm/task.rs`，须在实际库目标执行，不能用二进制目标的零测试输出代替：

```sh
cargo test --locked --offline -p compute_tools --lib compute_prewarm:: -- --test-threads=1
```
