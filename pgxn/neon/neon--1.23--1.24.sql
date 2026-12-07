CREATE FUNCTION prewarm_local_cache_provider_task(bytea, text, integer, bytea) RETURNS jsonb
AS 'MODULE_PATHNAME', 'prewarm_local_cache_provider_task'
LANGUAGE C STRICT VOLATILE PARALLEL UNSAFE;

REVOKE ALL ON FUNCTION prewarm_local_cache_provider_task(bytea, text, integer, bytea) FROM PUBLIC;
