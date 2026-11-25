-- 原任务票据绑定本次 PG boot、SQL 身份和数据库；执行还须使用原 Backend。
-- 回执仅证明原预热管理器的生命周期，不授予 Guest/normal/Host 额度释放。
CREATE FUNCTION begin_prewarm_task() RETURNS text
AS 'MODULE_PATHNAME', 'begin_prewarm_task'
LANGUAGE C VOLATILE PARALLEL UNSAFE;

CREATE FUNCTION prewarm_local_cache_task(bytea, text, integer DEFAULT 1) RETURNS jsonb
AS 'MODULE_PATHNAME', 'prewarm_local_cache_task'
LANGUAGE C STRICT VOLATILE PARALLEL UNSAFE;

CREATE FUNCTION get_prewarm_task(text) RETURNS jsonb
AS 'MODULE_PATHNAME', 'get_prewarm_task'
LANGUAGE C STRICT VOLATILE PARALLEL UNSAFE;

CREATE FUNCTION abandon_prewarm_task(text) RETURNS jsonb
AS 'MODULE_PATHNAME', 'abandon_prewarm_task'
LANGUAGE C STRICT VOLATILE PARALLEL UNSAFE;

-- C 层也独立检查 superuser，避免调用者另建 SQL 别名绕过目录权限。
REVOKE ALL ON FUNCTION begin_prewarm_task() FROM PUBLIC;
REVOKE ALL ON FUNCTION prewarm_local_cache_task(bytea, text, integer) FROM PUBLIC;
REVOKE ALL ON FUNCTION get_prewarm_task(text) FROM PUBLIC;
REVOKE ALL ON FUNCTION abandon_prewarm_task(text) FROM PUBLIC;
