CREATE FUNCTION get_prewarm_reservation_guard()
RETURNS text
AS 'MODULE_PATHNAME', 'get_prewarm_reservation_guard'
LANGUAGE C VOLATILE PARALLEL UNSAFE;

CREATE FUNCTION observe_prewarm_reservation_exit(text)
RETURNS boolean
AS 'MODULE_PATHNAME', 'observe_prewarm_reservation_exit'
LANGUAGE C STRICT VOLATILE PARALLEL UNSAFE;

REVOKE ALL ON FUNCTION get_prewarm_reservation_guard() FROM PUBLIC;
REVOKE ALL ON FUNCTION observe_prewarm_reservation_exit(text) FROM PUBLIC;
