# 4.0.3 SLO 配对测量合同

原 `dsga_release.py verify-slo` 调用入口保持不变。标为 CALIBRATED 的生产验收必须提供 `measurement_schema_version: 2`。旧的纯摘要不能证明双版、多个独立 boot 和观察窗口，因此拒绝作为新的生产放行输入。工作流、发行锁和 Chart 不在本补丁中修改，集成时由统一发行会话接入此合同。

## 策略输入

除既有精确 release/profile/workload、六项指标、required_samples 和 hard_assertions，还须提供 measurement_requirements：

```json
{
  "measurement_schema_version": 2,
  "measurement_requirements": {
    "postgres_majors": [17, 18],
    "minimum_independent_boots": null,
    "minimum_window_seconds": null,
    "minimum_sql_attempts_per_window": null
  }
}
```

null 表示尚未标定，验证器拒绝。独立 boot 至少为 2；窗口、每窗 SQL 数量、六项指标及对应样本门槛由真实标定和支持承诺决定。验证器不填生产常数。只开放某一 PG major 的 profile 可以明确选择 [17] 或 [18]，报告只授予其已列出的测量覆盖，不推导另一版合格。

## 每个配对的原始窗口

evidence.measurement_pairs 为有界列表。每项保存唯一 pair_id、postgres_major 和三个窗口 observer_off、baseline、treatment。三个窗口必须是同一原 VM UID、Compute 实例、PG boot，以及相同 initial_conditions_sha256。该摘要由可信采集链固定数据集、工作负载、拓扑、初始资源、冷热/复位方法和采样口径；观察开关与是否执行伸缩由窗口的独立字段表达。

每个窗口必须记录：

- instance：vm_uid、compute_instance_id、pg_boot_id。
- started_at_unix_micros / finished_at_unix_micros：正整数，完整覆盖策略窗口，三个窗口不能重叠。
- observer_enabled / resize_enabled：严格布尔。observer_off 两项为 false；baseline 观察开启且伸缩关闭；treatment 两项开启。baseline 完成后才执行 treatment。
- sql_attempts / sql_successes、sql_p99_ms、sql_cpu_micros：实际尝试、成功数、该窗 P99 和 SQL CPU 时间。对照分母必须为正；成功不能大于尝试。
- grow_durations_ms / shrink_durations_ms：对照窗为空，treatment 两类都有真实动作样本；未完成、拒绝和未知另附原始事实，不能从 SQL 尝试/失败中删除。

每个已声明 PG major 都须达到独立 boot 数。同一 boot 不可重复计算为不同配对；配对中更换 boot、初始条件、开关或时间窗均拒绝。整体 JSON 上限 2 MiB，最多 128 个配对，每窗每类动作最多 4096 个。

## 摘要由窗口重算

SQL 成功率采用各 treatment 窗中的最低值；SQL P99、动作时延和相对退化取最差窗口，不能以平均值隐藏坏 boot。两个 ratio 均为相对增量：

```text
sql_p99_regression_ratio = treatment.p99 / baseline.p99 - 1
observer_cpu_overhead_ratio = baseline.每成功SQL的CPU / observer_off.每成功SQL的CPU - 1
```

SQL 成功率/P99 的 samples 是 treatment SQL 尝试总数；两个 ratio 的 samples 是独立配对数；grow/shrink 的 samples 是对应动作总数。外层 metrics / samples 必须与重算结果一致。既有硬断言和精确 distribution 原文字节 SHA 仍须通过。

此验证器核对测量合同及摘要一致性，不认证人为输入的真实性。最终验收仍须保留可信采集来源、原始分布、置信分析、失败分类、实际 normal/VM/Host 与数据/WAL 事实。单元夹具的 CALIBRATED 和数字仅用于测试，不能授予任何生产资格。

## 独立性和临界值

独立性按原 vm_uid、compute_instance_id、pg_boot_id 三元组跨版本核对。同一三元组只能贡献一个配对。不同实例可以使用相同的局部 boot 名。调用方上报摘要与窗口重算值都必须满足门槛，近似比较仅用于核对报告精度。策略与原始测量 JSON 小数必须能按十进制数值往返现有浮点接口，无法保留数值时拒绝，发行清单原始字节校验不变。对比率按已解析数值的十进制表示做分数运算，避免除法和相减的中间舍入把达标边界判错。输出保留原有 JSON 结构，以实际重算值报告指标。不替代来源证明、真实双版测量或门槛标定。
