-- 原 Owner 的 LFC 子步骤；不授予 normal/VM/Host 释放许可。
CREATE FUNCTION neon_dsg_lfc_allocate(text) RETURNS jsonb
AS 'MODULE_PATHNAME', 'neon_dsg_lfc_allocate'
LANGUAGE C STRICT VOLATILE PARALLEL UNSAFE;
CREATE FUNCTION neon_dsg_lfc_allocation_status(text) RETURNS jsonb
AS 'MODULE_PATHNAME', 'neon_dsg_lfc_allocation_status'
LANGUAGE C STRICT VOLATILE PARALLEL UNSAFE;
REVOKE ALL ON FUNCTION neon_dsg_lfc_allocate(text) FROM PUBLIC;
REVOKE ALL ON FUNCTION neon_dsg_lfc_allocation_status(text) FROM PUBLIC;

CREATE FUNCTION neon_dsg_lfc_state() RETURNS jsonb
AS 'MODULE_PATHNAME', 'neon_dsg_lfc_state'
LANGUAGE C STRICT VOLATILE PARALLEL UNSAFE;
REVOKE ALL ON FUNCTION neon_dsg_lfc_state() FROM PUBLIC;

CREATE FUNCTION neon_dsg_provider_cost() RETURNS jsonb
AS 'MODULE_PATHNAME', 'neon_dsg_provider_cost'
LANGUAGE C STRICT VOLATILE PARALLEL UNSAFE;
REVOKE ALL ON FUNCTION neon_dsg_provider_cost() FROM PUBLIC;

CREATE FUNCTION neon_lfc_prewarm_envelope() RETURNS jsonb
AS 'MODULE_PATHNAME', 'neon_lfc_prewarm_envelope'
LANGUAGE C STRICT VOLATILE PARALLEL UNSAFE;
REVOKE ALL ON FUNCTION neon_lfc_prewarm_envelope() FROM PUBLIC;
