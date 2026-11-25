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
```

描述符测试使用真实多进程和 VFS，覆盖 unlink/recreate 后旧 fd 继续存在、多个退役代次、正常/未清理退出、关闭失败与计数溢出。它只证明描述符记账边界，不证明内核异步 writeback 或物理预算释放。

## 真实 PG17/18 后端组件

`lfc_pg_probe.c` 直接包含本仓 `file_cache.c`；驱动还编译本仓的 `hll.c` 和 `neon_utils.c`。`communicator` 和页面 LSN 接口在此夹具中不可达，误调用立即报错；不使用旧业务镜像。测试模块不进入发行 Makefile。

在独立 Linux 构建根准备从准确 Neon gitlink 构建安装的 `headers-pg17/`、`headers-pg18/`，并建立 `evidence/`。需要 `cc`、libcurl 开发库、Python3、runuser、nobody 用户，以及创建专用非特权 PG 测试实例的权限。指定一个尚不存在的测试根：

```sh
python3 -B pgxn/neon/tests/lfc_pg_component.py /path/to/build-root /tmp/new-lfc-fixture
```

驱动从实际 `pg_config` 取得编译参数，复制指定 PG 安装到新测试根，以 nobody 启动 Unix socket 专用实例；不使用 TCP 端口监听。覆盖真实写读、非零缩小、关闭后的旧 inode 与跨后端 fd、显式/退出清理、重开、禁止关闭后预热重开，以及原排他锁内 open 失败。这里通过测试入口调用原 assign hook，不声称验证完整配置传播或 Pageserver/Guest 链。

测试输出包含准确范围。`descriptor_drain.status=drained` 只说明本 boot 内计数覆盖的 LFC 描述符均退出；顶层 `release_proven` 和 `release_authorized` 仍为 false。父 normal/Host 预算必须等独立完整结算证明。

同一组件驱动还用四个真实 PG 后端共同调用原限速函数，覆盖聚合许可速率、SIGSTOP/SIGCONT 后不集中兑现旧时隙、取消后迅速退出及后继请求。该部分不运行 Pageserver 或完整预热管理器，不把请求许可速率写成网络层绝对带宽。
