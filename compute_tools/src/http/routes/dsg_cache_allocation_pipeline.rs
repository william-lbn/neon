//! 显式手工组件入口：两条真实 PG 连接和生产 Router，不替换授权/SDK/native。
use anyhow::{Context, Result, ensure};
use base64::Engine;
use compute_api::dsg_client::DsgSqlClient;
use compute_api::dsg_control::DsgUint64;
use compute_api::responses::{ComputeConfig, ComputeCtlConfig, ComputeStatus};
use ring::signature::KeyPair;
use std::{future::IntoFuture, path::PathBuf, sync::Arc, time::Duration};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the exact isolated PG and explicit NEON_DSG_LFC_PIPELINE config"]
async fn native_go_http_sql_pipeline_server() -> Result<()> {
    let path = PathBuf::from(std::env::var("NEON_DSG_LFC_PIPELINE")?);
    let config: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    let field = |name: &str| -> Result<&str> {
        config
            .get(name)
            .and_then(|v| v.as_str())
            .with_context(|| format!("pipeline config missing {name}"))
    };
    let mut pg = tokio_postgres::Config::new();
    pg.host(field("socket")?)
        .port(
            config["port"]
                .as_u64()
                .context("port missing")?
                .try_into()?,
        )
        .user("dsga_unit")
        .dbname("postgres");
    let (execution, driver) = pg.connect(tokio_postgres::NoTls).await?;
    tokio::spawn(async move {
        let _ = driver.await;
    });
    let (observer, driver) = pg.connect(tokio_postgres::NoTls).await?;
    tokio::spawn(async move {
        let _ = driver.await;
    });
    let sdk = DsgSqlClient::bind_owned(
        execution,
        observer,
        "lfc-allocation-vm",
        "lfc-allocation-compute",
        Duration::from_secs(20),
    )
    .await?;
    let private =
        ring::signature::Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new())?;
    let pair = ring::signature::Ed25519KeyPair::from_pkcs8(private.as_ref())?;
    let jwks: jsonwebtoken::jwk::JwkSet = serde_json::from_value(serde_json::json!({"keys":[{
        "kty":"OKP","crv":"Ed25519","alg":"EdDSA","use":"sig","kid":"lfc-pipeline-ephemeral",
        "x":base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(pair.public_key().as_ref())
    }]}))?;
    let mut spec = crate::dsg_roles::tests::fixture();
    let dynamic = spec
        .dynamic_shared_buffers
        .as_mut()
        .context("test fixture missing dynamic spec")?;
    dynamic.vm_uid = "lfc-allocation-vm".into();
    dynamic.compute_instance_id = "lfc-allocation-compute".into();
    dynamic.bootstrap_buffer_bytes = 8 << 20;
    let mut params = crate::dsg_roles::tests::parameters();
    params.compute_id = "lfc-production-pipeline".into();
    params.pgversion = field("major")?.into();
    let node = Arc::new(crate::compute::ComputeNode::new(
        params,
        ComputeConfig {
            spec: Some(spec),
            compute_ctl_config: ComputeCtlConfig {
                jwks: jwks.clone(),
                tls: None,
            },
        },
    )?);
    ensure!(node.dsg_client.set(sdk).is_ok(), "test SDK already set");
    node.state.lock().unwrap().status = ComputeStatus::Running;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    let epoch = 9_007_199_254_740_993u64;
    let claims = compute_api::dsg_auth::DsgHttpClaims {
        aud: compute_api::dsg_auth::DSG_HTTP_AUDIENCE.into(),
        scope: compute_api::dsg_auth::DSG_HTTP_SCOPE.into(),
        compute_id: node.params.compute_id.clone(),
        vm_uid: "lfc-allocation-vm".into(),
        compute_instance_id: "lfc-allocation-compute".into(),
        issuer_epoch: DsgUint64::new(epoch),
        exp: now + 240,
        nbf: now - 1,
        request: None,
    };
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::EdDSA);
    header.kid = Some("lfc-pipeline-ephemeral".into());
    let token = jsonwebtoken::encode(
        &header,
        &claims,
        &jsonwebtoken::EncodingKey::from_ed_der(private.as_ref()),
    )?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let ready = PathBuf::from(field("ready")?);
    let done = PathBuf::from(field("done")?);
    let content = serde_json::to_vec(
        &serde_json::json!({"url":format!("http://{address}"),"token":token,"epoch":epoch.to_string()}),
    )?;
    // 仅本组件产生的短期测试凭据，写私有文件，不写日志/仓库。
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&ready)?;
    file.write_all(&content)?;
    file.sync_all()?;
    let app = super::router(node.params.compute_id.clone(), jwks).with_state(node);
    tokio::time::timeout(
        Duration::from_secs(250),
        axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                while !done.exists() {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            })
            .into_future(),
    )
    .await??;
    Ok(())
}
