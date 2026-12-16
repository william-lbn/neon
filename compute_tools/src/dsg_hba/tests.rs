use super::*;
use crate::compute::ComputeNode;
use crate::dsg_roles::tests::{fixture, parameters};
use compute_api::responses::{ComputeConfig, ComputeCtlConfig};
use compute_api::spec::{JwksSettings, LocalProxySpec, Role};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::sync::Arc;

use crate::dsg_roles::tests::cluster;

fn node(spec: ComputeSpec, data: &Path, pgbin: Option<&Path>) -> Arc<ComputeNode> {
    node_configured(
        spec,
        data,
        pgbin,
        jsonwebtoken::jwk::JwkSet { keys: vec![] },
    )
}

fn node_configured(
    spec: ComputeSpec,
    data: &Path,
    pgbin: Option<&Path>,
    jwks: jsonwebtoken::jwk::JwkSet,
) -> Arc<ComputeNode> {
    let mut params = parameters();
    params.pgdata = data.to_str().unwrap().into();
    params.connstr =
        "postgres://wrong:stale@unreachable.invalid:55432/tenant?options=-c%20role=postgres"
            .parse()
            .unwrap();
    if let Some(bin) = pgbin {
        params.pgbin = bin.join("postgres").to_str().unwrap().into();
    }
    Arc::new(
        ComputeNode::new(
            params,
            ComputeConfig {
                spec: Some(spec),
                compute_ctl_config: ComputeCtlConfig { jwks, tls: None },
            },
        )
        .unwrap(),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires exact PG17 and installed full Neon/test libraries"]
async fn native_initialization_observes_original_boot_roles_and_loaded_policy() -> Result<()> {
    use base64::Engine;
    use http_body_util::BodyExt;
    use ring::signature::KeyPair;
    use tower::ServiceExt;
    let private =
        ring::signature::Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new())?;
    let pair = ring::signature::Ed25519KeyPair::from_pkcs8(private.as_ref())?;
    let jwks = serde_json::from_value(serde_json::json!({"keys":[{
        "kty":"OKP","crv":"Ed25519","alg":"EdDSA","use":"sig","kid":"init-native",
        "x":base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(pair.public_key().as_ref())
    }]}))?;
    let pg = cluster::Cluster::new()?;
    let old = pg.connect().await?;
    old.batch_execute("CREATE ROLE cloud_admin SUPERUSER LOGIN; CREATE ROLE neon_superuser NOLOGIN IN ROLE pg_read_all_data,pg_write_all_data;").await?;
    let mut spec = fixture();
    spec.operation_uuid = Some("04f1f1cd-e7d3-4f0b-a177-baba188d3c45".into());
    spec.cluster.roles[1].options = Some(vec![compute_api::spec::GenericOption {
        name: "NOBYPASSRLS".into(),
        value: None,
        vartype: "enum".into(),
    }]);
    let n = node_configured(spec.clone(), &pg.data, Some(&pg.bin), jwks);
    let parsed = crate::compute::ParsedSpec::try_from(spec.clone())?;
    let mut configuration = fs::read_to_string(pg.data.join("postgresql.conf"))?;
    configuration.push_str(&format!(
        "\nneon.tenant_id='{}'\nneon.timeline_id='{}'\n",
        parsed.tenant_id, parsed.timeline_id
    ));
    fs::write(pg.data.join("postgresql.conf"), configuration)?;
    prepare(&pg.data, 55432, &spec, false)?;
    let stopped = std::process::Command::new(pg.bin.join("pg_ctl"))
        .args(["-D", pg.data.to_str().unwrap(), "-w", "-m", "fast", "stop"])
        .output()?;
    ensure!(stopped.status.success(), "owned original PG did not stop");
    drop(old);
    let starting = n.clone();
    let (pg, mut postmaster) = tokio::task::spawn_blocking(move || -> Result<_> {
        let handle = starting.start_hba_fixture(&pg)?;
        let guard = scopeguard::guard(handle, |child| child.abort_hba_fixture());
        Ok((pg, guard))
    })
    .await??;
    let config = n.get_tokio_conn_conf(None);
    let admin = sql_config(&config).await?;
    crate::dsg_roles::apply(&admin, &spec, "neon_superuser").await?;
    n.state.lock().unwrap().status = compute_api::responses::ComputeStatus::Running;
    // Running本身不能证明业务认证已发布。GET不能帮自己补发HBA或修改角色。
    assert!(n.dsg_initialization().await.is_err());
    let publish = n.clone();
    let source = spec.clone();
    tokio::task::spawn_blocking(move || publish.refresh_dsg_hba(&source, true)).await??;
    let policy_before = fs::read(pg.data.join(HBA))?;
    let good = n.dsg_initialization().await?;
    assert!(!good.vm_shrink_permit && !good.observed.admission_open);
    good.validate_for(
        spec.dynamic_shared_buffers.as_ref().unwrap(),
        spec.operation_uuid.as_deref().unwrap(),
        &parsed.tenant_id.to_string(),
        &parsed.timeline_id.to_string(),
    )?;
    let encoded = serde_json::to_string(&good)?;
    assert!(!encoded.contains("SCRAM") && !encoded.contains("dsg_hba.conf"));
    assert_eq!(policy_before, fs::read(pg.data.join(HBA))?);
    // 官方存储位置通知会产生新的configure operation_uuid。它不是新建Compute；
    // 初始化GET应核验当前角色/策略和同一PG，却继续回报原创建来源，供原计划对账。
    n.state
        .lock()
        .unwrap()
        .pspec
        .as_mut()
        .unwrap()
        .spec
        .operation_uuid = Some("b409ef88-0e20-4f27-97b9-510d8217541d".into());
    let after_notification = n.dsg_initialization().await?;
    assert_eq!(after_notification.operation_uuid, good.operation_uuid);
    assert_eq!(after_notification.observed.instance, good.observed.instance);
    // 再走真实生产Router→专用验签→Compute→正式SDK→原生PG，证明成功不是
    // 手填HTTP事实。只读创建scope不带执行权，返回仍明确保持普通SQL准入关闭。
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    let claims = compute_api::dsg_auth::DsgHttpClaims {
        aud: compute_api::dsg_auth::DSG_HTTP_AUDIENCE.into(),
        scope: compute_api::dsg_auth::DSG_HTTP_INITIALIZATION_SCOPE.into(),
        request: None,
        compute_id: n.params.compute_id.clone(),
        vm_uid: cluster::VM.into(),
        compute_instance_id: cluster::COMPUTE.into(),
        issuer_epoch: compute_api::dsg_control::DsgUint64::new(1),
        nbf: now - 1,
        exp: now + 60,
    };
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::EdDSA);
    header.kid = Some("init-native".into());
    let token = jsonwebtoken::encode(
        &header,
        &claims,
        &jsonwebtoken::EncodingKey::from_ed_der(private.as_ref()),
    )?;
    let app = axum::Router::from(&crate::http::server::Server::External {
        port: 0,
        config: n.compute_ctl_config.clone(),
        compute_id: n.params.compute_id.clone(),
        instance_id: None,
    })
    .with_state(n.clone());
    let response = app
        .oneshot(
            http::Request::builder()
                .uri("/dsg/v1/initialization")
                .header("authorization", format!("Bearer {token}"))
                .body(axum::body::Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), http::StatusCode::OK);
    assert_eq!(response.headers()[http::header::CACHE_CONTROL], "no-store");
    let body = response.into_body().collect().await?.to_bytes();
    let http_fact: compute_api::dsg_initialization::DsgInitializationResponse =
        serde_json::from_slice(&body)?;
    http_fact.validate_for(
        &good.startup,
        &good.operation_uuid,
        &good.tenant_id,
        &good.timeline_id,
    )?;
    assert_eq!(http_fact.observed.instance, good.observed.instance);
    assert!(!http_fact.observed.admission_open);
    admin.batch_execute("ALTER ROLE dsg_app BYPASSRLS").await?;
    assert!(n.dsg_initialization().await.is_err());
    admin
        .batch_execute("ALTER ROLE dsg_app NOBYPASSRLS")
        .await?;
    // 除显式属性，还须核验成员图中的内部管理身份路径。
    admin.batch_execute("GRANT cloud_admin TO dsg_app").await?;
    assert!(n.dsg_initialization().await.is_err());
    admin
        .batch_execute("REVOKE cloud_admin FROM dsg_app")
        .await?;
    n.dsg_initialization().await?;
    fs::write(
        pg.data.join(HBA),
        format!(
            "{}\nhost all all all trust\n",
            String::from_utf8(policy_before.clone())?
        ),
    )?;
    assert!(n.dsg_initialization().await.is_err());
    fs::write(pg.data.join(HBA), policy_before)?;
    n.dsg_initialization().await?;
    // 真实Postmaster重启改变boot；长期SDK连接必须拒绝拼接旧初始化回执。
    let mut pg = postmaster.finish_hba_fixture(pg).await?;
    drop(scopeguard::ScopeGuard::into_inner(postmaster));
    pg.start()?;
    assert!(n.dsg_initialization().await.is_err());
    pg.stop()?;
    pg.passed = true;
    Ok(())
}

#[tokio::test]
async fn initialization_reports_pending_for_original_init() -> Result<()> {
    use base64::Engine;
    use compute_api::responses::ComputeStatus;
    use ring::signature::KeyPair;
    use tower::ServiceExt;

    let private =
        ring::signature::Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new())?;
    let pair = ring::signature::Ed25519KeyPair::from_pkcs8(private.as_ref())?;
    let jwks = serde_json::from_value(serde_json::json!({"keys":[{
        "kty":"OKP","crv":"Ed25519","alg":"EdDSA","use":"sig","kid":"init-native",
        "x":base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(pair.public_key().as_ref())
    }]}))?;
    let data = tempfile::tempdir()?;
    let compute = node_configured(fixture(), data.path(), None, jwks);
    let app = axum::Router::from(&crate::http::server::Server::External {
        port: 0,
        config: compute.compute_ctl_config.clone(),
        compute_id: compute.params.compute_id.clone(),
        instance_id: None,
    })
    .with_state(compute.clone());
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::EdDSA);
    header.kid = Some("init-native".into());
    for (status, vm_uid, expected) in [
        (
            ComputeStatus::Init,
            cluster::VM,
            http::StatusCode::SERVICE_UNAVAILABLE,
        ),
        (
            ComputeStatus::Init,
            "8ea1c967-72b9-4e2c-ba3f-907cf37d2085",
            http::StatusCode::FORBIDDEN,
        ),
        (
            ComputeStatus::Terminated,
            cluster::VM,
            http::StatusCode::PRECONDITION_FAILED,
        ),
    ] {
        compute.state.lock().unwrap().status = status;
        let claims = compute_api::dsg_auth::DsgHttpClaims {
            aud: compute_api::dsg_auth::DSG_HTTP_AUDIENCE.into(),
            scope: compute_api::dsg_auth::DSG_HTTP_INITIALIZATION_SCOPE.into(),
            request: None,
            compute_id: compute.params.compute_id.clone(),
            vm_uid: vm_uid.into(),
            compute_instance_id: cluster::COMPUTE.into(),
            issuer_epoch: compute_api::dsg_control::DsgUint64::new(1),
            nbf: now - 1,
            exp: now + 60,
        };
        let token = jsonwebtoken::encode(
            &header,
            &claims,
            &jsonwebtoken::EncodingKey::from_ed_der(private.as_ref()),
        )?;
        let response = app
            .clone()
            .oneshot(
                http::Request::builder()
                    .uri("/dsg/v1/initialization")
                    .header("authorization", format!("Bearer {token}"))
                    .body(axum::body::Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), expected);
        assert_eq!(response.headers()["cache-control"], "no-store");
    }
    Ok(())
}

#[test]
fn private_endpoint_port_respects_query_and_rejects_ambiguous_targets() -> Result<()> {
    assert_eq!(
        port(&"postgres://cloud_admin@localhost/postgres?host=/tmp/owned&port=55432".parse()?)?,
        55432
    );
    assert_eq!(
        port(&"postgres://cloud_admin@localhost/postgres".parse()?)?,
        5432
    );
    for raw in [
        "postgres://localhost:5432/postgres?port=55432",
        "postgres://localhost/postgres?port=5432&port=5432",
        "postgres://localhost/postgres?port=5432,55432",
        "postgres://localhost/postgres?port=0",
        "postgres://localhost/postgres?port=70000",
        "postgres://localhost/postgres?port=%2B5432",
    ] {
        assert!(port(&raw.parse()?).is_err());
    }
    Ok(())
}

#[test]
fn bootstrap_socket_cleanup_requires_fresh_data_and_preserves_unknown_entries() -> Result<()> {
    let root = tempfile::Builder::new()
        .prefix("db-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in("/tmp")?;
    initialize_socket(root.path(), 5432)?;
    let lock = socket(root.path()).join(".s.PGSQL.5432.lock");
    fs::write(&lock, "copied source PID may still be alive")?;
    fs::write(root.path().join("postmaster.pid"), "must refuse live data")?;
    assert!(initialize_socket(root.path(), 5432).is_err());
    assert!(lock.exists());
    fs::remove_file(root.path().join("postmaster.pid"))?;
    let unknown = socket(root.path()).join("business-data");
    fs::write(&unknown, "preserve")?;
    assert!(initialize_socket(root.path(), 5432).is_err());
    assert!(lock.exists() && unknown.exists());
    fs::remove_file(unknown)?;
    let target = root.path().join("outside");
    fs::write(&target, "keep target")?;
    symlink(&target, socket(root.path()).join(".s.PGSQL.5433.lock"))?;
    assert!(initialize_socket(root.path(), 5432).is_err());
    assert_eq!(fs::read_to_string(&target)?, "keep target");
    fs::remove_file(socket(root.path()).join(".s.PGSQL.5433.lock"))?;
    initialize_socket(root.path(), 5432)?;
    assert!(!lock.exists());
    Ok(())
}

#[test]
fn management_configs_have_one_private_host_and_no_legacy_credentials() {
    let data = Path::new("/tmp/dsg-private-config");
    let node = node(fixture(), data, None);
    let config = node.get_tokio_conn_conf(Some("new-hba-test"));
    assert_eq!(config.get_user(), Some("cloud_admin"));
    assert_eq!(config.get_dbname(), Some("postgres"));
    assert!(config.get_password().is_none());
    assert_eq!(config.get_ports(), &[55432]);
    assert!(
        matches!(config.get_hosts(), [tokio_postgres::config::Host::Unix(p)] if p == &data.join(SOCKET))
    );
    let sync = node.get_conn_conf(None);
    assert_eq!(sync.get_user(), Some("cloud_admin"));
    assert!(sync.get_password().is_none());
    let parsed: Config = private_dsn(data, 55432).parse().unwrap();
    assert_eq!(parsed.get_hosts(), config.get_hosts());
    assert_eq!(parsed.get_ports(), config.get_ports());
    assert_eq!(parsed.get_user(), config.get_user());
    assert_eq!(parsed.get_options(), config.get_options());
    assert!(parsed.get_password().is_none());
}

#[test]
fn live_mode_changes_are_rejected_before_files_or_network_and_legacy_getters_stay_legacy() {
    let data = Path::new("/tmp/dsg-mode-guard-unused");
    let managed = node(fixture(), data, None);
    managed
        .state
        .lock()
        .unwrap()
        .pspec
        .as_mut()
        .unwrap()
        .spec
        .dynamic_shared_buffers = None;
    assert!(
        managed
            .reconfigure()
            .unwrap_err()
            .to_string()
            .contains("cannot change")
    );
    let mut old = fixture();
    old.dynamic_shared_buffers = None;
    let legacy = node(old, data, None);
    let config = legacy.get_tokio_conn_conf(None);
    assert_eq!(config.get_user(), Some("wrong"));
    assert!(config.get_password().is_some());
    legacy
        .state
        .lock()
        .unwrap()
        .pspec
        .as_mut()
        .unwrap()
        .spec
        .dynamic_shared_buffers = fixture().dynamic_shared_buffers;
    assert!(
        legacy
            .reconfigure()
            .unwrap_err()
            .to_string()
            .contains("cannot change")
    );
    for field in 0..7 {
        let changed = node(fixture(), data, None);
        {
            let mut state = changed.state.lock().unwrap();
            let startup = state
                .pspec
                .as_mut()
                .unwrap()
                .spec
                .dynamic_shared_buffers
                .as_mut()
                .unwrap();
            match field {
                0 => startup.vm_uid = "recreated-vm".into(),
                1 => startup.compute_instance_id = "restarted-compute".into(),
                2 => startup.bootstrap_buffer_bytes += 8192,
                3 => startup.maximum_buffer_bytes += 8192,
                4 => startup.minimum_guest_memory_bytes += 8192,
                5 => startup.non_buffer_reserve_bytes += 8192,
                _ => startup.protocol_version += 1,
            }
        }
        assert!(
            changed
                .reconfigure()
                .unwrap_err()
                .to_string()
                .contains("cannot change")
        );
        changed.state.lock().unwrap().status = compute_api::responses::ComputeStatus::Running;
        assert_eq!(
            changed.dsg_spec().unwrap(),
            fixture().dynamic_shared_buffers.unwrap()
        );
        assert!(changed.verify_dsg_running().is_err());
    }
}

#[test]
fn owned_auth_files_replace_links_without_touching_targets_and_reject_unsafe_roots() -> Result<()> {
    let root = tempfile::Builder::new()
        .prefix("dh-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in("/tmp")?;
    let target = root.path().join("outside");
    fs::write(&target, "must remain untouched")?;
    symlink(&target, root.path().join(HBA))?;
    let first = prepare(root.path(), 5432, &fixture(), false)?;
    assert_eq!(fs::read_to_string(&target)?, "must remain untouched");
    assert!(
        !fs::symlink_metadata(root.path().join(HBA))?
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::metadata(root.path().join(HBA))?.mode() & 0o777, 0o600);
    assert_eq!(fs::metadata(root.path().join(IDENT))?.mode() & 0o777, 0o600);
    let second = prepare(root.path(), 5432, &fixture(), true)?;
    assert_ne!(first.nonce_database, second.nonce_database);
    let before = fs::read(root.path().join(HBA))?;
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o755))?;
    assert!(prepare(root.path(), 5432, &fixture(), false).is_err());
    assert_eq!(fs::read(root.path().join(HBA))?, before);
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700))?;
    fs::remove_dir(root.path().join(SOCKET))?;
    symlink(root.path(), root.path().join(SOCKET))?;
    assert!(prepare(root.path(), 5432, &fixture(), false).is_err());
    assert_eq!(fs::read(root.path().join(HBA))?, before);
    assert!(startup_settings(Path::new("relative"), 5432).is_err());
    assert!(startup_settings(Path::new("/tmp").join("x".repeat(200)).as_path(), 5432).is_err());
    Ok(())
}

async fn sql_config(config: &Config) -> Result<Client> {
    connect(config).await
}

async fn denied(config: &Config, code: &str) -> Result<()> {
    match config.connect(NoTls).await {
        Err(e) => ensure!(
            e.code().is_some_and(|s| s.code() == code),
            "unexpected authentication refusal"
        ),
        Ok(_) => bail!("forbidden authentication unexpectedly succeeded"),
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires exact PG17 and installed full Neon/test libraries"]
async fn native_hba_peer_hold_scram_jwt_reload_proof_and_startup_overrides() -> Result<()> {
    let pg = cluster::Cluster::new()?;
    let old = pg.connect().await?;
    old.batch_execute("SET password_encryption='scram-sha-256'; CREATE ROLE cloud_admin SUPERUSER LOGIN; CREATE ROLE neon_superuser NOLOGIN IN ROLE pg_read_all_data,pg_write_all_data; CREATE ROLE seed LOGIN PASSWORD 'Hba-fixture-only-2026';").await?;
    let verifier: Option<String> = old
        .query_one(
            "SELECT rolpassword FROM pg_catalog.pg_authid WHERE rolname='seed'",
            &[],
        )
        .await?
        .get(0);
    let mut spec = fixture();
    spec.cluster.roles[1].encrypted_password = verifier.clone();
    spec.branch_id = Some("br_0123456789abcdef".into());
    spec.project_id = Some("prj_0123456789abcdef".into());
    let quoted = "a,\"\\role";
    spec.cluster.roles.push(Role {
        name: quoted.into(),
        encrypted_password: verifier,
        options: None,
    });
    spec.cluster.roles.push(Role {
        name: "jwt_reader".into(),
        encrypted_password: None,
        options: None,
    });
    spec.local_proxy_config = Some(LocalProxySpec {
        tls: None,
        jwks: Some(vec![JwksSettings {
            id: "hba-fixture".into(),
            role_names: vec!["jwt_reader".into()],
            jwks_url: "https://auth.example.test/jwks".into(),
            provider_name: "fixture".into(),
            jwt_audience: None,
        }]),
    });
    let node = node(spec.clone(), &pg.data, Some(&pg.bin));
    let config = node.get_tokio_conn_conf(None);
    // 先生成 hold。备份内故意放旧策略和外部 socket，使用同源真实 PG
    // 和生产命令行参数验证 -c 覆盖。Linux 上另验生产入口拒绝临时路径。
    prepare(&pg.data, 55432, &spec, false)?;
    fs::write(
        pg.data.join("poison_hba"),
        "local all all trust\nhost all all all trust\n",
    )?;
    fs::write(
        pg.data.join("postgresql.auto.conf"),
        format!(
            "hba_file='{}'\nunix_socket_directories='{}'\n",
            pg.data.join("poison_hba").display(),
            pg.socket.display()
        ),
    )?;
    let mut conf = fs::read_to_string(pg.data.join("postgresql.conf"))?;
    conf.push_str("\nlisten_addresses='127.0.0.1'\n");
    fs::write(pg.data.join("postgresql.conf"), conf)?;
    let stopped = std::process::Command::new(pg.bin.join("pg_ctl"))
        .args(["-D", pg.data.to_str().unwrap(), "-w", "-m", "fast", "stop"])
        .output()?;
    ensure!(
        stopped.status.success(),
        "test-owned original PG did not stop"
    );
    drop(old);
    let starting = node.clone();
    let (pg, mut postmaster) = tokio::task::spawn_blocking(move || -> Result<_> {
        let handle = starting.start_hba_fixture(&pg)?;
        let guard = scopeguard::guard(handle, |child| child.abort_hba_fixture());
        Ok((pg, guard))
    })
    .await??;
    let admin = sql_config(&config).await?;
    // Linux LFC消费的是URI而非Config；在Mac真实PG上验证同一URI的peer登录
    // 与GUC options，防止form的+编码令监控路径只在Linux启动后才暴露错误。
    let lfc: Config = private_dsn(&pg.data, 55432).parse()?;
    assert_eq!(
        sql_config(&lfc)
            .await?
            .query_one("SELECT current_user::text", &[])
            .await?
            .get::<_, String>(0),
        "cloud_admin"
    );
    assert_eq!(
        admin
            .query_one("SELECT current_user::text", &[])
            .await?
            .get::<_, String>(0),
        "cloud_admin"
    );
    assert!(
        !admin
            .query_one("SELECT pg_catalog.pg_is_in_recovery()", &[])
            .await?
            .get::<_, bool>(0)
    );
    // 仅操作本次独立夹具。先从私有管理会话核对实际 PG，再以同一 boot 的
    // 原生快照核对 SQL 准入、连接门请求和 Postmaster 的实际确认。
    async fn gate(admin: &Client, boot: i64, revision: i64, open: bool) -> Result<()> {
        tokio::time::timeout(Duration::from_secs(5), async {
            if revision != 0 {
                let applied = admin
                    .query_one(
                        "SELECT public.hba_admit($1,$2,1::bigint,$3)",
                        &[&boot, &revision, &open],
                    )
                    .await?;
                ensure!(applied.get::<_, bool>(0), "fixture admission not applied");
            }
            let serial = revision + 1;
            let identity = (boot as u64).to_string();
            loop {
                let row = admin.query_one("SELECT public.hba_snapshot()", &[]).await?;
                let state: serde_json::Value = serde_json::from_str(row.get(0))?;
                ensure!(
                    state["pg_boot_id"].as_str() == Some(identity.as_str())
                        && state["enabled"].as_bool() == Some(true)
                        && state["private_management_ready"].as_bool() == Some(true)
                        && state["admission_open"].as_bool() == Some(open)
                        && state["requested_serial"].as_i64() == Some(serial)
                        && state["requested_open"].as_bool() == Some(open),
                    "private PG gate request or boot differs"
                );
                if state["acknowledged"].as_bool() == Some(true) {
                    ensure!(
                        state["applied_serial"].as_i64() == Some(serial)
                            && state["applied_open"].as_bool() == Some(open)
                            && state["public_connections_blocked"].as_bool() == Some(!open),
                        "postmaster gate acknowledgment differs"
                    );
                    return Ok::<(), anyhow::Error>(());
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?
    }

    // 连接门在 fork 和读取启动包前关闭连接。必须先成功连到回环监听，
    // 再见到无任何响应字节的 EOF 或复位。拒绝连接、超时和其他错误均不算。
    async fn closed_before_startup() -> Result<()> {
        tokio::time::timeout(Duration::from_secs(2), async {
            let socket =
                tokio::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, 55432)).await?;
            loop {
                socket.readable().await?;
                match socket.try_read(&mut [0u8; 1]) {
                    Ok(0) => return Ok(()),
                    Ok(_) => bail!("closed gate unexpectedly sent a protocol response"),
                    Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => {
                        return Ok(());
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => continue,
                    Err(error) => return Err(error.into()),
                }
            }
        })
        .await?
    }

    let boot = tokio::time::timeout(Duration::from_secs(5), async {
        let row = admin
            .query_one(
                "SELECT current_setting('data_directory'),
                 current_setting('listen_addresses')='127.0.0.1'
                 AND current_setting('port')='55432'
                 AND current_setting('server_version_num')::int/10000=17
                 AND current_setting('dynamic_shared_buffers_require_admission')='on'
                 AND current_setting('dynamic_shared_buffers_require_connection_gate')='on'
                 AND inet_server_addr() IS NULL",
                &[],
            )
            .await?;
        ensure!(
            Path::new(row.get::<_, &str>(0)) == pg.data && row.get::<_, bool>(1),
            "the private socket does not own the expected test cluster"
        );
        admin
            .batch_execute(
                "CREATE FUNCTION public.hba_boot() RETURNS bigint AS '$libdir/test_dsg_region','test_dsg_boot_id' LANGUAGE C;
                 CREATE FUNCTION public.hba_admit(bigint,bigint,bigint,bool) RETURNS bool AS '$libdir/test_dsg_region','test_dsg_admission' LANGUAGE C STRICT;
                 CREATE FUNCTION public.hba_snapshot() RETURNS text AS '$libdir/test_dsg_region','test_dsg_connection_snapshot' LANGUAGE C;
                 REVOKE ALL ON FUNCTION public.hba_boot(), public.hba_admit(bigint,bigint,bigint,bool), public.hba_snapshot() FROM PUBLIC;",
            )
            .await?;
        let row = admin.query_one("SELECT public.hba_boot()", &[]).await?;
        Ok::<i64, anyhow::Error>(row.get(0))
    })
    .await??;
    ensure!(boot != 0, "missing PG boot identity");
    gate(&admin, boot, 0, false).await?;
    closed_before_startup().await?;

    // 只为本夹具打开连接门。HBA 仍处于 hold，两个拒绝都必须来自实际认证。
    gate(&admin, boot, 1, true).await?;
    let mut tcp = Config::new();
    tcp.host("127.0.0.1")
        .port(55432)
        .user("cloud_admin")
        .dbname("postgres");
    tokio::time::timeout(Duration::from_secs(5), denied(&tcp, "28000")).await??;
    tcp.user("dsg_app").password("Hba-fixture-only-2026");
    tokio::time::timeout(Duration::from_secs(5), denied(&tcp, "28000")).await??;
    crate::dsg_roles::apply(&admin, &spec, "neon_superuser").await?;
    let publish = node.clone();
    let source = spec.clone();
    tokio::task::spawn_blocking(move || publish.refresh_dsg_hba(&source, true)).await??;
    let app = sql_config(&tcp).await?;
    // 以管理端实际可见的后端 PID 和源端口交叉确认 TCP 登录落在同一私有 PG。
    tokio::time::timeout(Duration::from_secs(5), async {
        let peer = app
            .query_one(
                "SELECT pg_backend_pid(), inet_client_port(),
                 inet_server_port()=55432 AND inet_server_addr()='127.0.0.1'::inet",
                &[],
            )
            .await?;
        ensure!(peer.get::<_, bool>(2), "business endpoint differs");
        let pid: i32 = peer.get(0);
        let port: i32 = peer.get(1);
        let found = admin
            .query_one(
                "SELECT EXISTS (SELECT FROM pg_catalog.pg_stat_activity
                 WHERE pid=$1 AND client_port=$2 AND client_addr='127.0.0.1'::inet
                 AND usename='dsg_app' AND datname='postgres')",
                &[&pid, &port],
            )
            .await?;
        ensure!(
            found.get::<_, bool>(0),
            "business session is not on the original PG"
        );
        Ok::<(), anyhow::Error>(())
    })
    .await??;
    // 重新关门只拒绝新连接。原业务连接仍在，实际 SQL 必须单独收到 55000。
    gate(&admin, boot, 2, false).await?;
    closed_before_startup().await?;
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), app.query_one("SELECT 1", &[]))
            .await?
            .unwrap_err()
            .code()
            .map(|c| c.code()),
        Some("55000")
    );
    gate(&admin, boot, 3, true).await?;
    assert_eq!(
        app.query_one("SELECT current_user::text", &[])
            .await?
            .get::<_, String>(0),
        "dsg_app"
    );
    let mut wrong = tcp.clone();
    wrong.password("wrong-password");
    denied(&wrong, "28P01").await?;
    let mut unusual = tcp.clone();
    unusual.user(quoted);
    assert_eq!(
        sql_config(&unusual)
            .await?
            .query_one("SELECT current_user::text", &[])
            .await?
            .get::<_, String>(0),
        quoted
    );
    let mut jwt = Config::new();
    jwt.host("127.0.0.1")
        .port(55432)
        .user("jwt_reader")
        .dbname("postgres");
    assert_eq!(
        sql_config(&jwt)
            .await?
            .query_one("SELECT current_user::text", &[])
            .await?
            .get::<_, String>(0),
        "jwt_reader"
    );
    let mut unknown = tcp.clone();
    unknown.user("seed");
    denied(&unknown, "28000").await?;
    let mut su = tcp.clone();
    su.user("cloud_admin");
    denied(&su, "28000").await?;
    let registered = "control_auth_0123456789abcdef";
    let mut service = tcp.clone();
    service.user(registered);
    admin
        .batch_execute(
            "CREATE ROLE control_auth_0123456789abcdef LOGIN NOINHERIT PASSWORD 'Hba-fixture-only-2026';
             CREATE ROLE fn_0123456789abcdef LOGIN NOINHERIT PASSWORD 'Hba-fixture-only-2026';
             COMMENT ON ROLE control_auth_0123456789abcdef IS 'neon-control:managed-auth:prj_0123456789abcdef:br_0123456789abcdef';
             DO $setup$ DECLARE marker text; database_oid oid; login_oid oid;
             BEGIN
                 SELECT 'dsga_service_login_0123456789abcdef_' || oid::text
                   INTO STRICT marker FROM pg_catalog.pg_database WHERE datname='postgres';
                 SELECT oid INTO STRICT database_oid FROM pg_catalog.pg_database WHERE datname='postgres';
                 SELECT oid INTO STRICT login_oid FROM pg_catalog.pg_roles WHERE rolname='control_auth_0123456789abcdef';
                 EXECUTE pg_catalog.format('CREATE ROLE %I NOLOGIN NOINHERIT',marker);
                 EXECUTE pg_catalog.format(
                     'COMMENT ON ROLE %I IS %L',marker,
                     'neon-control:managed-auth:prj_0123456789abcdef:br_0123456789abcdef:' ||
                     database_oid::text || ':v1:' || login_oid::text || ':1:enabled');
             END $setup$;",
        )
        .await?;
    let receipt = refresh(&config, &pg.data, 55432, &spec, true).await?;
    verify_loaded(&config, &receipt).await?;
    assert_eq!(
        sql_config(&service)
            .await?
            .query_one("SELECT current_user::text", &[])
            .await?
            .get::<_, String>(0),
        registered
    );
    let mut foreign_db = service.clone();
    foreign_db.dbname("template1");
    denied(&foreign_db, "28000").await?;
    let mut unregistered = service.clone();
    unregistered.user("fn_0123456789abcdef");
    denied(&unregistered, "28000").await?;
    let mut child = spec.clone();
    child.branch_id = Some("br_abcdef0123456789".into());
    refresh(&config, &pg.data, 55432, &child, true).await?;
    denied(&service, "28000").await?;
    refresh(&config, &pg.data, 55432, &spec, true).await?;
    admin
        .batch_execute("GRANT pg_read_all_data TO control_auth_0123456789abcdef")
        .await?;
    refresh(&config, &pg.data, 55432, &spec, true).await?;
    denied(&service, "28000").await?;
    // 故意构造语法错误：SIGHUP返回true但PG保留旧HBA。新nonce必须识别失败，
    // 不把磁盘pg_hba_file_rules或信号发送当作实际生效回执。
    let stale = prepare(&pg.data, 55432, &spec, false)?;
    let mut bytes = fs::read_to_string(pg.data.join(HBA))?;
    bytes.push_str("invalid_hba_entry\n");
    fs::write(pg.data.join(HBA), bytes)?;
    assert!(reload_and_verify(&config, &stale).await.is_err());
    let held = prepare(&pg.data, 55432, &spec, false)?;
    reload_and_verify(&config, &held).await?;
    denied(&tcp, "28000").await?;
    assert_eq!(app.query_one("SELECT 1", &[]).await?.get::<_, i32>(0), 1); // HBA不撤销既有业务连接；完整quiesce另验。
    let mut pg = postmaster.finish_hba_fixture(pg).await?;
    drop(scopeguard::ScopeGuard::into_inner(postmaster));
    pg.passed = true;
    Ok(())
}

#[tokio::test]
#[ignore = "requires locked PostgreSQL binaries and installed Neon test libraries"]
async fn native_backend_hba_is_bound_to_database_role_and_branch() -> Result<()> {
    let mut pg = cluster::Cluster::new()?;
    let initial = pg.connect().await?;
    initial.batch_execute(
        "SET password_encryption='scram-sha-256';
         CREATE ROLE cloud_admin SUPERUSER LOGIN;
         CREATE ROLE data_api_fixture_seed LOGIN PASSWORD 'DataApi-fixture-only-2026';"
    ).await?;
    let mut spec = fixture();
    spec.branch_id = Some("br_0123456789abcdef".into());
    spec.project_id = Some("prj_0123456789abcdef".into());
    let mut child = spec.clone();
    child.branch_id = Some("br_abcdef0123456789".into());

    // The private Cluster owns this isolated postmaster. The production
    // Guest launcher and its fixed binary path are covered separately.
    prepare(&pg.data, 55432, &spec, false)?;
    let current = fs::read_to_string(pg.data.join("postgresql.conf"))?;
    let mut configuration = current
        + "\nlisten_addresses='127.0.0.1'\n\
           neon.project_id='prj_0123456789abcdef'\n\
           neon.branch_id='br_0123456789abcdef'\n\
           neon.tenant_id='11111111111111111111111111111111'\n\
           neon.timeline_id='22222222222222222222222222222222'\n";
    for (name, value) in startup_settings(&pg.data, 55432)? {
        let setting = if name == "unix_socket_directories" {
            value.trim_matches('"')
        } else {
            &value
        };
        configuration.push_str(&format!("{name}='{}'\n", setting.replace('\'', "''")));
    }
    fs::write(pg.data.join("postgresql.conf"), configuration)?;
    drop(initial);
    pg.restart()?;
    let config = private_config(&pg.data, 55432, None);
    let admin = sql_config(&config).await?;
    admin.batch_execute(
        "CREATE FUNCTION public.hba_boot() RETURNS bigint AS '$libdir/test_dsg_region','test_dsg_boot_id' LANGUAGE C;
         CREATE FUNCTION public.hba_admit(bigint,bigint,bigint,bool) RETURNS bool AS '$libdir/test_dsg_region','test_dsg_admission' LANGUAGE C STRICT;
         SELECT public.hba_admit(public.hba_boot(),1,1,true);"
    ).await?;
    let mut tcp = Config::new();
    tcp.host("127.0.0.1").port(55432).dbname("postgres").password("DataApi-fixture-only-2026");
    // Exercise the same SQL used by the signed service driver, then prove that
    // the loaded policy authenticates only its exact login and database.
    admin.batch_execute(
        "CREATE ROLE control_probe NOLOGIN NOCREATEROLE;
         GRANT CREATE ON DATABASE postgres TO control_probe;
         GRANT CONNECT ON DATABASE postgres TO control_probe WITH GRANT OPTION;"
    ).await?;
    admin.batch_execute("CREATE DATABASE hba_other").await?;
    admin.batch_execute(include_str!("../dsg_data_api_login.sql")).await?;
    admin.batch_execute(
        "SELECT pg_temp.dsga_apply_data_api_login(
             'prj_0123456789abcdef','br_0123456789abcdef',
             repeat('1',32),repeat('2',32),1,
             (SELECT rolpassword FROM pg_authid WHERE rolname='data_api_fixture_seed'));"
    ).await?;
    let data_login = "control_da_0123456789abcdef";
    let data_role = "app_da_0123456789abcdef";
    let mut data = tcp.clone();
    data.user(data_login);
    refresh(&config, &pg.data, 55432, &spec, true).await?;
    let conn = sql_config(&data).await?;
    assert_eq!(
        conn.query_one("SELECT current_user::text", &[]).await?.get::<_, String>(0),
        data_login
    );
    assert!(!conn.query_one(
        "SELECT pg_has_role(current_user,'app_da_0123456789abcdef','USAGE')", &[]
    ).await?.get::<_, bool>(0));
    conn.batch_execute("SET ROLE app_da_0123456789abcdef").await?;
    assert_eq!(
        conn.query_one("SELECT current_user::text", &[]).await?.get::<_, String>(0),
        data_role
    );
    drop(conn);
    let mut wrong_database = data.clone();
    wrong_database.dbname("hba_other");
    denied(&wrong_database, "28000").await?;
    let mut no_login = data.clone();
    no_login.user(data_role);
    denied(&no_login, "28000").await?;
    refresh(&config, &pg.data, 55432, &child, true).await?;
    denied(&data, "28000").await?;
    refresh(&config, &pg.data, 55432, &spec, true).await?;
    admin.batch_execute("GRANT pg_read_all_data TO app_da_0123456789abcdef").await?;
    refresh(&config, &pg.data, 55432, &spec, true).await?;
    denied(&data, "28000").await?;
    admin.batch_execute(
        "REVOKE pg_read_all_data FROM app_da_0123456789abcdef;
         SELECT pg_temp.dsga_apply_data_api_login(
             'prj_0123456789abcdef','br_0123456789abcdef',
             repeat('1',32),repeat('2',32),2,NULL);"
    ).await?;
    refresh(&config, &pg.data, 55432, &spec, true).await?;
    denied(&data, "28000").await?;
    admin.batch_execute(
        "CREATE SCHEMA function_app;
         GRANT USAGE ON SCHEMA function_app TO control_probe WITH GRANT OPTION;"
    ).await?;
    admin.batch_execute(include_str!("../dsg_function_login.sql")).await?;
    admin.batch_execute(
        "SELECT pg_temp.dsga_apply_function_login(
             'prj_0123456789abcdef','br_0123456789abcdef',
             repeat('1',32),repeat('2',32),1,
             (SELECT rolpassword FROM pg_authid WHERE rolname='data_api_fixture_seed'),
             'fnc_0123456789abcdef','function_app');"
    ).await?;
    let mut function = tcp.clone();
    function.user("fn_0123456789abcdef");
    refresh(&config, &pg.data, 55432, &spec, true).await?;
    let conn = sql_config(&function).await?;
    let row = conn.query_one("SELECT current_user::text,current_setting('search_path'),current_setting('statement_timeout')", &[]).await?;
    assert_eq!(row.get::<_, String>(0), "fn_0123456789abcdef");
    assert_eq!(row.get::<_, String>(1), "function_app, pg_catalog");
    assert_eq!(row.get::<_, String>(2), "30s");
    drop(conn);
    let mut wrong_database = function.clone();
    wrong_database.dbname("hba_other");
    denied(&wrong_database, "28000").await?;
    refresh(&config, &pg.data, 55432, &child, true).await?;
    denied(&function, "28000").await?;
    refresh(&config, &pg.data, 55432, &spec, true).await?;
    admin.batch_execute(
        "SELECT pg_temp.dsga_apply_function_login(
             'prj_0123456789abcdef','br_0123456789abcdef',
             repeat('1',32),repeat('2',32),2,NULL,'fnc_0123456789abcdef','function_app');"
    ).await?;
    refresh(&config, &pg.data, 55432, &spec, true).await?;
    denied(&function, "28000").await?;
    admin
        .batch_execute(
            "CREATE TABLE function_app.realtime_events(id int PRIMARY KEY);
         INSERT INTO function_app.realtime_events VALUES (7);
         CREATE TABLE function_app.unpublished(id int PRIMARY KEY);
         GRANT SELECT ON function_app.realtime_events TO control_probe WITH GRANT OPTION;",
        )
        .await?;
    admin
        .batch_execute(include_str!("../dsg_realtime_login.sql"))
        .await?;
    admin.batch_execute(
        "SELECT pg_temp.dsga_apply_realtime_login(
             'prj_0123456789abcdef','br_0123456789abcdef',
             repeat('1',32),repeat('2',32),1,
             (SELECT rolpassword FROM pg_authid WHERE rolname='data_api_fixture_seed'),
             'rts_1234567890abcdef12345678','[]');
         SELECT pg_temp.dsga_apply_realtime_login(
             'prj_0123456789abcdef','br_0123456789abcdef',
             repeat('1',32),repeat('2',32),1,
             (SELECT rolpassword FROM pg_authid WHERE rolname='data_api_fixture_seed'),
             'rtq_1234567890abcdef12345678','[{\"schema\":\"function_app\",\"name\":\"realtime_events\"}]');"
    ).await?;
    let mut source = tcp.clone();
    source.user("rtp_1234567890abcdef12345678");
    let mut snapshot = tcp.clone();
    snapshot.user("rtr_1234567890abcdef12345678");
    refresh(&config, &pg.data, 55432, &spec, true).await?;
    let stream_login = sql_config(&source).await?;
    let snapshot_login = sql_config(&snapshot).await?;
    for (conn, expected) in [(&stream_login, true), (&snapshot_login, false)] {
        assert_eq!(
            conn.query_one(
                "SELECT rolreplication FROM pg_roles WHERE rolname=current_user",
                &[]
            )
            .await?
            .get::<_, bool>(0),
            expected
        );
    }
    assert_eq!(
        snapshot_login
            .query_one("SELECT id FROM function_app.realtime_events", &[])
            .await?
            .get::<_, i32>(0),
        7
    );
    assert!(
        snapshot_login
            .query_one("SELECT id FROM function_app.unpublished", &[])
            .await
            .is_err()
    );
    assert!(
        snapshot_login
            .execute("INSERT INTO function_app.realtime_events VALUES(8)", &[])
            .await
            .is_err()
    );
    assert!(
        stream_login
            .query_one("SELECT id FROM function_app.realtime_events", &[])
            .await
            .is_err()
    );
    let mut wrong_database = source.clone();
    wrong_database.dbname("hba_other");
    denied(&wrong_database, "28000").await?;
    refresh(&config, &pg.data, 55432, &child, true).await?;
    denied(&source, "28000").await?;
    denied(&snapshot, "28000").await?;
    refresh(&config, &pg.data, 55432, &spec, true).await?;
    admin.batch_execute(
        "SELECT pg_temp.dsga_apply_realtime_login(
             'prj_0123456789abcdef','br_0123456789abcdef',
             repeat('1',32),repeat('2',32),2,NULL,'rts_1234567890abcdef12345678','[]');
         SELECT pg_temp.dsga_apply_realtime_login(
             'prj_0123456789abcdef','br_0123456789abcdef',
             repeat('1',32),repeat('2',32),2,NULL,
             'rtq_1234567890abcdef12345678','[{\"schema\":\"function_app\",\"name\":\"realtime_events\"}]');"
    ).await?;
    refresh(&config, &pg.data, 55432, &spec, true).await?;
    denied(&source, "28000").await?;
    denied(&snapshot, "28000").await?;
    pg.passed = true;
    Ok(())
}

/// 仅使用独占小规格物理主备；真实 recovery/WAL、原生产角色 SQL、实际 SCRAM
/// 连接及只读 SQL 共同取证，不能用 HBA 文件字符串替代业务登录结果。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires locked PG17/18 binaries and installed full Neon/test libraries"]
async fn native_reader_catalog_refresh_requires_replayed_original_role() -> Result<()> {
    let mut primary = cluster::Cluster::new_catalog()?;
    let configuration = fs::read_to_string(primary.data.join("postgresql.conf"))?
        + "\nneon.project_id='prj_0123456789abcdef'\n\
           neon.branch_id='br_0123456789abcdef'\n\
           neon.tenant_id='11111111111111111111111111111111'\n\
           neon.timeline_id='22222222222222222222222222222222'\n";
    fs::write(primary.data.join("postgresql.conf"), configuration)?;
    primary.restart()?;
    let setup = primary.connect().await?;
    setup
        .batch_execute(
            "SET password_encryption='scram-sha-256';
         CREATE ROLE cloud_admin SUPERUSER LOGIN;
         CREATE ROLE control_probe NOLOGIN NOCREATEROLE;
         CREATE ROLE reader_seed LOGIN PASSWORD 'Reader-fixture-first-2026';
         CREATE ROLE reader_seed_next LOGIN PASSWORD 'Reader-fixture-next-2026';
         CREATE TABLE reader_payload(value integer); INSERT INTO reader_payload VALUES(42);
         GRANT SELECT ON reader_payload TO PUBLIC;",
        )
        .await?;
    // 两版只调用各自原测试模块的显式管理员门禁，不改名借用另一版 ABI。
    if primary.catalog_pg18 {
        setup.batch_execute("CREATE FUNCTION public.reader_admit(bool) RETURNS void AS '$libdir/test_dsg_region18','test_dsg_work18_admission' LANGUAGE C STRICT;").await?;
    } else {
        setup.batch_execute("CREATE FUNCTION public.reader_boot() RETURNS bigint AS '$libdir/test_dsg_region','test_dsg_boot_id' LANGUAGE C;
            CREATE FUNCTION public.reader_admit(bigint,bigint,bigint,bool) RETURNS bool AS '$libdir/test_dsg_region','test_dsg_admission' LANGUAGE C STRICT;").await?;
    }
    let password: String = setup
        .query_one(
            "SELECT rolpassword FROM pg_catalog.pg_authid WHERE rolname='reader_seed'",
            &[],
        )
        .await?
        .get(0);
    let next_password: String = setup
        .query_one(
            "SELECT rolpassword FROM pg_catalog.pg_authid WHERE rolname='reader_seed_next'",
            &[],
        )
        .await?
        .get(0);
    let writer = connect(&private_config(&primary.data, 55432, None)).await?;
    writer
        .batch_execute(include_str!("../dsg_catalog_role.sql"))
        .await?;
    // 首次 Reader 的物理副本已经包含旧提交：当前换密角色应由冷启动所用
    // 的原 HBA 发布函数恢复，撤销 tombstone 及旧密码均不能因此复活。
    let cold_oid: u32 = writer.query_one(
        "SELECT pg_temp.dsga_apply_catalog_role('prj_0123456789abcdef','br_0123456789abcdef',
         repeat('1',32),repeat('2',32),1,'op_000000000000000000000011','create','cold_reader_customer',0,$1)",
        &[&password],
    ).await?.get(0);
    writer.query_one(
        "SELECT pg_temp.dsga_apply_catalog_role('prj_0123456789abcdef','br_0123456789abcdef',
         repeat('1',32),repeat('2',32),2,'op_000000000000000000000012','rotate','cold_reader_customer',$1,$2)",
        &[&cold_oid, &next_password],
    ).await?;
    let revoked_oid: u32 = writer.query_one(
        "SELECT pg_temp.dsga_apply_catalog_role('prj_0123456789abcdef','br_0123456789abcdef',
         repeat('1',32),repeat('2',32),1,'op_000000000000000000000021','create','cold_revoked_customer',0,$1)",
        &[&password],
    ).await?.get(0);
    writer.query_one(
        "SELECT pg_temp.dsga_apply_catalog_role('prj_0123456789abcdef','br_0123456789abcdef',
         repeat('1',32),repeat('2',32),2,'op_000000000000000000000022','delete','cold_revoked_customer',$1,NULL)",
        &[&revoked_oid],
    ).await?;
    let mut spec = fixture();
    spec.project_id = Some("prj_0123456789abcdef".into());
    spec.branch_id = Some("br_0123456789abcdef".into());
    spec.mode = ComputeMode::Replica;
    let mut standby = primary.standby(|data| {
        initialize_socket(data, 55432)?;
        prepare(data, 55432, &spec, false)?;
        let mut text =
            fs::read_to_string(data.join("postgresql.conf"))? + "\nlisten_addresses='127.0.0.1'\n";
        for (name, value) in startup_settings(data, 55432)? {
            let value = if name == "unix_socket_directories" {
                value.trim_matches('"')
            } else {
                &value
            };
            text.push_str(&format!("{name}='{}'\n", value.replace('\'', "''")));
        }
        fs::write(data.join("postgresql.conf"), text)?;
        Ok(())
    })?;
    let config = private_config(&standby.data, 55432, None);
    let reader = connect(&config).await?;
    reader
        .batch_execute(if primary.catalog_pg18 {
            "SELECT public.reader_admit(true)"
        } else {
            "SELECT public.reader_admit(public.reader_boot(),1,1,true)"
        })
        .await?;
    let cold_compute = node(spec.clone(), &standby.data, None);
    let cold_source = spec.clone();
    let cold_target = cold_compute.clone();
    tokio::task::spawn_blocking(move || {
        let _guard = cold_target.dsg_configuration_lock.lock().unwrap();
        cold_target.refresh_dsg_hba(&cold_source, true)
    })
    .await??;
    let cold_names = catalog_logins(&config, &spec).await?;
    assert!(cold_names.contains(&"cold_reader_customer".into()));
    assert!(!cold_names.contains(&"cold_revoked_customer".into()));
    let mut cold_login = Config::new();
    cold_login
        .host("127.0.0.1")
        .port(55432)
        .dbname("postgres")
        .user("cold_reader_customer")
        .password("Reader-fixture-next-2026");
    let cold_connection = connect(&cold_login).await?;
    let cold_fact = cold_connection
        .query_one(
            "SELECT session_user::text,pg_catalog.pg_is_in_recovery(),value FROM reader_payload",
            &[],
        )
        .await?;
    assert_eq!(cold_fact.get::<_, String>(0), "cold_reader_customer");
    assert!(cold_fact.get::<_, bool>(1));
    assert_eq!(cold_fact.get::<_, i32>(2), 42);
    drop(cold_connection);
    cold_login.password("Reader-fixture-first-2026");
    denied(&cold_login, "28P01").await?;
    cold_login.user("cold_revoked_customer");
    denied(&cold_login, "28000").await?;
    reader
        .batch_execute("SELECT pg_catalog.pg_wal_replay_pause()")
        .await?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while reader
        .query_one(
            "SELECT pg_catalog.pg_get_wal_replay_pause_state()='paused'",
            &[],
        )
        .await?
        .get::<_, bool>(0)
        == false
    {
        ensure!(
            tokio::time::Instant::now() < deadline,
            "fixture replay pause deadline"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let oid: u32 = writer.query_one(
        "SELECT pg_temp.dsga_apply_catalog_role('prj_0123456789abcdef','br_0123456789abcdef',
         repeat('1',32),repeat('2',32),1,'op_000000000000000000000001','create','reader_customer',0,$1)",
        &[&password],
    ).await?.get(0);
    let mut source = ReaderCatalogRole {
        project: "prj_0123456789abcdef",
        branch: "br_0123456789abcdef",
        tenant: "11111111111111111111111111111111",
        timeline: "22222222222222222222222222222222",
        generation: 1,
        operation: "op_000000000000000000000001",
        action: "create",
        name: "reader_customer",
        oid,
        verifier: Some(&password),
    };
    let before = fs::read(standby.data.join(HBA))?;
    let retained = cold_compute
        .dsg_authentication_receipt
        .read()
        .unwrap()
        .clone()
        .unwrap();
    assert!(
        reader_catalog_create_refresh(cold_compute.clone(), spec.clone(), oid, password.clone())
            .await
            .is_err()
    );
    assert!(
        cold_compute
            .dsg_authentication_receipt
            .read()
            .unwrap()
            .as_ref()
            .is_some_and(|now| Arc::ptr_eq(now, &retained))
    );
    assert_eq!(before, fs::read(standby.data.join(HBA))?);
    cold_login
        .user("cold_reader_customer")
        .password("Reader-fixture-next-2026");
    assert_eq!(
        connect(&cold_login)
            .await?
            .query_one("SELECT value FROM reader_payload", &[])
            .await?
            .get::<_, i32>(0),
        42
    );
    reader
        .batch_execute("SELECT pg_catalog.pg_wal_replay_resume()")
        .await?;
    reader_catalog_replay(&writer, &reader).await?;
    // 来源已通过后，模拟首次认证文件替换失败。已经尝试发布的请求不能
    // 沿用旧成功回执；恢复夹具文件也不补回回执，后续须重新完整发布。
    let old_hba = fs::read(standby.data.join(HBA))?;
    let old_ident = fs::read(standby.data.join(IDENT))?;
    fs::remove_file(standby.data.join(HBA))?;
    fs::create_dir(standby.data.join(HBA))?;
    let failed_publish =
        reader_catalog_create_refresh(cold_compute.clone(), spec.clone(), oid, password.clone())
            .await;
    fs::remove_dir(standby.data.join(HBA))?;
    fs::write(standby.data.join(HBA), old_hba)?;
    fs::write(standby.data.join(IDENT), old_ident)?;
    assert!(failed_publish.is_err());
    assert!(
        cold_compute
            .dsg_authentication_receipt
            .read()
            .unwrap()
            .is_none()
    );
    let original: String = reader
        .query_one(
            "SELECT xmin::text FROM pg_catalog.pg_authid WHERE oid=$1",
            &[&oid],
        )
        .await?
        .get(0);
    // 配置锁下走真实 Compute 包装器：成功才缓存原 HBA 回执。
    let compute = node(spec.clone(), &standby.data, None);
    reader_catalog_create_refresh(compute.clone(), spec.clone(), oid, password.clone()).await?;
    assert!(compute.dsg_authentication_receipt.read().unwrap().is_some());
    let after: String = reader
        .query_one(
            "SELECT xmin::text FROM pg_catalog.pg_authid WHERE oid=$1",
            &[&oid],
        )
        .await?
        .get(0);
    assert_eq!(original, after, "Reader refresh changed the role catalog");
    let mut ordinary = Config::new();
    ordinary
        .host("127.0.0.1")
        .port(55432)
        .user("reader_customer")
        .dbname("postgres")
        .password("Reader-fixture-first-2026");
    let connection = connect(&ordinary).await?;
    let row = connection.query_one(
        "SELECT session_user::text,pg_catalog.pg_is_in_recovery(),current_setting('transaction_read_only'),value FROM reader_payload", &[]
    ).await?;
    assert_eq!(row.get::<_, String>(0), "reader_customer");
    assert!(row.get::<_, bool>(1));
    assert_eq!(row.get::<_, String>(2), "on");
    assert_eq!(row.get::<_, i32>(3), 42);
    let error = connection
        .batch_execute("CREATE TEMP TABLE reader_forbidden(value int)")
        .await
        .unwrap_err();
    assert_eq!(error.code().map(|c| c.code()), Some("25006"));
    drop(connection);
    // 同名不同 OID、旧/未来世代、错误动作、错误凭据和跨 Timeline 均不得刷新。
    for bad in 0..7 {
        let mut changed = ReaderCatalogRole { ..source };
        match bad {
            0 => changed.oid += 1,
            1 => changed.generation += 1,
            2 => changed.operation = "op_000000000000000000000099",
            3 => changed.action = "rotate",
            4 => changed.verifier = Some(&next_password),
            5 => changed.timeline = "33333333333333333333333333333333",
            _ => changed.tenant = "44444444444444444444444444444444",
        }
        let before = fs::read(standby.data.join(HBA))?;
        assert!(
            refresh_reader_catalog(&config, &standby.data, 55432, &spec, &changed, || Ok(()))
                .await
                .is_err(),
            "accepted source mutation {bad}"
        );
        assert_eq!(before, fs::read(standby.data.join(HBA))?);
    }
    assert!(
        verify_reader_catalog(&private_config(&primary.data, 55432, None), &spec, &source)
            .await
            .is_err()
    );
    let mut child = spec.clone();
    child.branch_id = Some("br_abcdef0123456789".into());
    let historical = ReaderCatalogRole {
        branch: "br_abcdef0123456789",
        ..source
    };
    assert!(
        verify_reader_catalog(&config, &child, &historical)
            .await
            .is_err()
    );
    writer.query_one(
        "SELECT pg_temp.dsga_apply_catalog_role('prj_0123456789abcdef','br_0123456789abcdef',
         repeat('1',32),repeat('2',32),2,'op_000000000000000000000002','rotate','reader_customer',$1,$2)",
        &[&oid,&next_password],
    ).await?;
    reader_catalog_replay(&writer, &reader).await?;
    assert!(
        verify_reader_catalog(&config, &spec, &source)
            .await
            .is_err()
    );
    source.generation = 2;
    source.operation = "op_000000000000000000000002";
    source.action = "rotate";
    source.verifier = Some(&next_password);
    refresh_reader_catalog(&config, &standby.data, 55432, &spec, &source, || Ok(())).await?;
    denied(&ordinary, "28P01").await?;
    ordinary.password("Reader-fixture-next-2026");
    assert_eq!(
        connect(&ordinary)
            .await?
            .query_one("SELECT value FROM reader_payload", &[])
            .await?
            .get::<_, i32>(0),
        42
    );
    writer.query_one(
        "SELECT pg_temp.dsga_apply_catalog_role('prj_0123456789abcdef','br_0123456789abcdef',
         repeat('1',32),repeat('2',32),3,'op_000000000000000000000003','delete','reader_customer',$1,NULL)",
        &[&oid],
    ).await?;
    reader_catalog_replay(&writer, &reader).await?;
    source.generation = 3;
    source.operation = "op_000000000000000000000003";
    source.action = "delete";
    source.verifier = None;
    refresh_reader_catalog(&config, &standby.data, 55432, &spec, &source, || Ok(())).await?;
    denied(&ordinary, "28000").await?;
    writer
        .batch_execute("CREATE ROLE reader_customer LOGIN")
        .await?;
    reader_catalog_replay(&writer, &reader).await?;
    assert!(
        verify_reader_catalog(&config, &spec, &source)
            .await
            .is_err()
    );
    assert!(
        !catalog_logins(&config, &spec)
            .await?
            .contains(&"reader_customer".into())
    );
    primary.passed = true;
    standby.passed = true;
    Ok(())
}

async fn reader_catalog_create_refresh(
    compute: Arc<ComputeNode>,
    spec: ComputeSpec,
    oid: u32,
    password: String,
) -> Result<()> {
    tokio::task::spawn_blocking(move || {
        let _guard = compute.dsg_configuration_lock.lock().unwrap();
        compute.refresh_dsg_reader_catalog(
            &spec,
            &ReaderCatalogRole {
                project: "prj_0123456789abcdef",
                branch: "br_0123456789abcdef",
                tenant: "11111111111111111111111111111111",
                timeline: "22222222222222222222222222222222",
                generation: 1,
                operation: "op_000000000000000000000001",
                action: "create",
                name: "reader_customer",
                oid,
                verifier: Some(&password),
            },
        )
    })
    .await?
}

async fn reader_catalog_replay(writer: &Client, reader: &Client) -> Result<()> {
    let lsn: String = writer
        .query_one("SELECT pg_catalog.pg_current_wal_lsn()::text", &[])
        .await?
        .get(0);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if reader
            .query_one(
                "SELECT pg_catalog.pg_last_wal_replay_lsn()>=$1::text::pg_lsn",
                &[&lsn],
            )
            .await?
            .get::<_, bool>(0)
        {
            return Ok(());
        }
        ensure!(
            tokio::time::Instant::now() < deadline,
            "fixture WAL replay deadline"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[test]
fn reader_catalog_refresh_rejects_legacy_before_files_or_network() {
    let mut spec = fixture();
    spec.dynamic_shared_buffers = None;
    spec.mode = ComputeMode::Replica;
    let directory = tempfile::tempdir().unwrap();
    let compute = node(spec.clone(), directory.path(), None);
    let error = compute
        .refresh_dsg_reader_catalog(
            &spec,
            &ReaderCatalogRole {
                project: "prj_0123456789abcdef",
                branch: "br_0123456789abcdef",
                tenant: "11111111111111111111111111111111",
                timeline: "22222222222222222222222222222222",
                generation: 1,
                operation: "op_000000000000000000000001",
                action: "delete",
                name: "reader_customer",
                oid: 16395,
                verifier: None,
            },
        )
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Reader catalog refresh requires managed Compute"
    );
    assert!(fs::read_dir(directory.path()).unwrap().next().is_none());
    assert!(compute.dsg_authentication_receipt.read().unwrap().is_none());
}
