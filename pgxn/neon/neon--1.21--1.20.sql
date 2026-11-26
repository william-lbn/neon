DROP FUNCTION neon_lfc_prewarm_envelope();
DROP FUNCTION neon_dsg_provider_cost();
DROP FUNCTION neon_dsg_lfc_state();
-- 目录降级不撤销本 boot 已选择的原生控制记录；重启/预算交接须另验。
DROP FUNCTION neon_dsg_lfc_allocation_status(text);
DROP FUNCTION neon_dsg_lfc_allocate(text);
