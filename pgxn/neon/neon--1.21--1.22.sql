CREATE FUNCTION get_prewarm_task_readback(text)
RETURNS jsonb
AS 'MODULE_PATHNAME', 'get_prewarm_task_readback'
LANGUAGE C STRICT VOLATILE PARALLEL UNSAFE;

REVOKE ALL ON FUNCTION get_prewarm_task_readback(text) FROM PUBLIC;
