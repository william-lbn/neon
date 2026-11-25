-- 只卸载入口。已开始的原任务仍由 C 管理器/退出回调收尾，不清除未知任务。
DROP FUNCTION prewarm_local_cache_task(bytea, text, integer);
DROP FUNCTION get_prewarm_task(text);
DROP FUNCTION abandon_prewarm_task(text);
DROP FUNCTION begin_prewarm_task();
