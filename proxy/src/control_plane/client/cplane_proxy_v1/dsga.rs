//! Password-gated cold resume. A negotiated ticket never enters a cache,
//! RequestContext, telemetry, startup parameters or a cancellation record.
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::ensure;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use bytes::Bytes;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderValue};
use reqwest::{Method, StatusCode};
use serde::{Deserialize, Deserializer, Serialize};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::time::{Instant, sleep, timeout_at};
use uuid::Uuid;
use zeroize::Zeroizing;

use super::{NeonControlPlaneClient, X_REQUEST_ID};
use crate::auth::backend::{ComputeCredentials, ComputeUserInfo};
use crate::auth::{self, IpPattern};
use crate::cache::common::Cache;
use crate::context::RequestContext;
use crate::control_plane::errors::GetAuthInfoError;
use crate::control_plane::messages::GetEndpointAccessControl;
use crate::control_plane::{
    AccessBlockerFlags, AuthSecret, EndpointAccessControl, RoleAccessControl,
};
use crate::metrics::Protocol;
use crate::stream::PqStream;
use crate::types::{EndpointId, RoleName};
use crate::url::ApiUrl;
use crate::{http, scram};

const PROTOCOL: &str = "x-neon-dsga-wake";
const MAX_TICKET: usize = 4096;
const MAX_ACCESS: usize = 64 * 1024;

fn origin(input: &str) -> anyhow::Result<ApiUrl> {
    let mut url: ApiUrl = input.parse()?;
    ensure!(
        url.scheme() == "https"
            && url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && matches!(url.path(), "/cplane/" | "/cplane"),
        "DSGA SQL wake requires a dedicated HTTPS /cplane/ origin"
    );
    url.path_segments_mut().pop_if_empty();
    Ok(url)
}

fn valid_proxy_token(token: &[u8]) -> bool {
    (32..=4096).contains(&token.len()) && token.iter().all(u8::is_ascii_graphic)
}

pub(crate) fn trusted_endpoint(
    input: &str,
    ca: &Path,
    token: &str,
    seconds: Option<&str>,
) -> anyhow::Result<(http::Endpoint, Duration)> {
    let url = origin(input)?;
    ensure!(
        valid_proxy_token(token.as_bytes()),
        "missing or invalid proxy service credential"
    );
    let seconds = seconds
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|v| (5..=150).contains(v))
        .ok_or_else(|| {
            anyhow::anyhow!("configure NEON_SQL_CONNECT_TIMEOUT_SECONDS for the SQL client")
        })?;
    let timeout = Duration::from_secs(seconds);
    let roots = reqwest::Certificate::from_pem_bundle(&std::fs::read(ca)?)?;
    ensure!(!roots.is_empty(), "DSGA SQL wake CA bundle is empty");
    // No system proxy, redirects, tracing middleware or retry middleware. This
    // client is used only for paths under this proxy's control-plane origin.
    let mut builder = reqwest::Client::builder()
        .https_only(true)
        .use_rustls_tls()
        .tls_built_in_root_certs(false)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout);
    for root in roots {
        builder = builder.add_root_certificate(root);
    }
    Ok((http::Endpoint::new(url, builder.build()?), timeout))
}

// Intentionally neither Debug nor Clone. Missing is a normal warm login.
// Explicit null, blank, padded, noncanonical and oversize values are invalid.
pub(crate) struct Ticket(Zeroizing<String>);

pub(crate) fn read_ticket<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Ticket>, D::Error> {
    let value = Zeroizing::new(String::deserialize(d)?);
    let mut check = Zeroizing::new([0_u8; MAX_TICKET]);
    if value.is_empty()
        || value.len() > MAX_TICKET
        || URL_SAFE_NO_PAD
            .decode_slice(value.as_bytes(), &mut check[..])
            .is_err()
    {
        return Err(serde::de::Error::custom("invalid resume ticket"));
    }
    Ok(Some(Ticket(value)))
}

pub(crate) struct Login<'a> {
    pub(crate) endpoint: EndpointAccessControl,
    pub(crate) role: RoleAccessControl,
    pub(crate) pending: Option<PendingWake<'a>>,
}

pub(crate) struct PendingWake<'a> {
    api: &'a NeonControlPlaneClient,
    session: Uuid,
    endpoint: EndpointId,
    role: RoleName,
    ticket: Ticket,
    deadline: Instant,
}

fn refused() -> GetAuthInfoError {
    std::io::Error::other("SQL connection admission unavailable").into()
}

fn login_eligible(protocol: Protocol, role: &str, ephemeral: bool) -> bool {
    matches!(protocol, Protocol::Tcp) && role == "app_owner" && !ephemeral
}

pub(crate) fn direct_ip_enforced(check_ip: bool, private_proxy: bool, forwarded: bool) -> bool {
    check_ip && !private_proxy && !forwarded
}

enum Stage {
    Login,
    Resume,
}

impl Stage {
    // A pending lookup may only repeat the same request at the same stage.
    fn pending(self, status: StatusCode) -> Result<bool, GetAuthInfoError> {
        match (self, status) {
            (_, StatusCode::ACCEPTED) => Ok(true),
            (Self::Login, StatusCode::OK) | (Self::Resume, StatusCode::NO_CONTENT) => Ok(false),
            _ => Err(refused()),
        }
    }
}

impl NeonControlPlaneClient {
    fn login_request(
        &self,
        method: Method,
        path: &'static str,
        session: Uuid,
    ) -> Result<reqwest_middleware::RequestBuilder, GetAuthInfoError> {
        if self.dsga_timeout.is_none()
            || self.endpoint.url().scheme() != "https"
            || session.is_nil()
        {
            return Err(refused());
        }
        let mut auth =
            HeaderValue::from_str(&format!("Bearer {}", self.jwt)).map_err(|_| refused())?;
        auth.set_sensitive(true);
        Ok(self
            .endpoint
            .request_with_url(method, |u| {
                u.path_segments_mut().push(path);
            })
            .header(AUTHORIZATION, auth)
            .header(X_REQUEST_ID, session.to_string())
            .header(PROTOCOL, "v1"))
    }

    // A 202 GET means a different connection already triggered the same
    // generation. Re-read only this login until the service can authenticate
    // against the current route. Never poll with a POST before authentication.
    async fn login_reply(
        &self,
        original: &reqwest::Request,
        deadline: Instant,
    ) -> Result<GetEndpointAccessControl, GetAuthInfoError> {
        while Instant::now() < deadline {
            let request = original.try_clone().ok_or_else(refused)?;
            let mut response = self
                .endpoint
                .execute(request)
                .await
                .map_err(|_| refused())?;
            if Stage::Login.pending(response.status())? {
                drop(response);
                sleep(Duration::from_secs(1)).await;
                continue;
            }
            let mut bytes = Zeroizing::new(Vec::new());
            while let Some(chunk) = response.chunk().await.map_err(|_| refused())? {
                if chunk.len() > MAX_ACCESS - bytes.len() {
                    return Err(refused());
                }
                bytes.extend_from_slice(&chunk);
            }
            return serde_json::from_slice(&bytes).map_err(|_| refused());
        }
        Err(refused())
    }

    pub(crate) async fn fresh_login(
        &self,
        ctx: &RequestContext,
        info: &ComputeUserInfo,
    ) -> Result<Option<Login<'_>>, GetAuthInfoError> {
        let Some(timeout) = self.dsga_timeout else {
            return Ok(None);
        };
        if !login_eligible(
            ctx.protocol(),
            info.user.as_str(),
            info.options.is_ephemeral(),
        ) {
            return Ok(None);
        }
        let deadline = Instant::now() + timeout;
        let session = ctx.session_id();
        let request = self
            .login_request(Method::GET, "get_endpoint_access_control", session)?
            .query(&[("session_id", session)])
            .query(&[
                ("application_name", ctx.console_application_name().as_str()),
                ("endpointish", info.endpoint.as_str()),
                ("role", info.user.as_str()),
            ])
            .build()
            .map_err(|_| refused())?;
        let body = timeout_at(deadline, self.login_reply(&request, deadline))
            .await
            .map_err(|_| refused())??;
        let secret = scram::ServerSecret::parse(&body.role_secret).ok_or_else(refused)?;
        let ips = body.allowed_ips.unwrap_or_default();
        if body.dsga_wake_ticket.is_some()
            && (!info.endpoint.starts_with("ep-")
                || ips.is_empty()
                || ips.iter().any(|ip| match ip {
                    IpPattern::None => true,
                    IpPattern::Range(first, last) => {
                        first.is_ipv4() != last.is_ipv4() || first > last
                    }
                    _ => false,
                }))
        {
            return Err(refused());
        }
        if let Some(project) = body.project_id {
            ctx.set_project_id(project);
        }
        Ok(Some(Login {
            endpoint: EndpointAccessControl {
                allowed_ips: Arc::new(ips),
                allowed_vpce: Arc::new(body.allowed_vpc_endpoint_ids.unwrap_or_default()),
                flags: AccessBlockerFlags {
                    public_access_blocked: body.block_public_connections.unwrap_or_default(),
                    vpc_access_blocked: body.block_vpc_connections.unwrap_or_default(),
                },
                rate_limits: body.rate_limits,
            },
            role: RoleAccessControl {
                secret: Some(AuthSecret::Scram(secret)),
            },
            pending: body.dsga_wake_ticket.map(|ticket| PendingWake {
                api: self,
                session,
                endpoint: info.endpoint.clone(),
                role: info.user.clone(),
                ticket,
                deadline,
            }),
        }))
    }
}

#[derive(Serialize)]
struct Resume<'a> {
    endpointish: &'a str,
    session_id: Uuid,
    role: &'a str,
    ticket: &'a str,
}

impl PendingWake<'_> {
    pub(crate) async fn after_password<S: AsyncRead + AsyncWrite + Unpin>(
        self,
        ctx: &RequestContext,
        credentials: &ComputeCredentials,
        client: &mut PqStream<S>,
    ) -> auth::Result<()> {
        let info = &credentials.info;
        if ctx.session_id() != self.session
            || info.user != self.role
            || info.endpoint != self.endpoint
        {
            return Err(refused().into());
        }
        // Observe a client that has already closed before sending the first
        // POST. Once accepted, disconnect stops waiting, never the operation.
        tokio::select! {
            biased;
            err = client.startup_interrupted() => return Err(err.into()),
            result = timeout_at(self.deadline, self.wait_ready()) => result.map_err(|_| refused())??,
        }
        self.api
            .caches
            .node_info
            .invalidate(&info.endpoint_cache_key());
        Ok(())
    }

    async fn wait_ready(&self) -> Result<(), GetAuthInfoError> {
        let message = Resume {
            endpointish: self.endpoint.as_str(),
            session_id: self.session,
            role: self.role.as_str(),
            ticket: self.ticket.0.as_str(),
        };
        let body = Bytes::from_owner(Zeroizing::new(
            serde_json::to_vec(&message).map_err(|_| refused())?,
        ));
        loop {
            if Instant::now() >= self.deadline {
                return Err(refused());
            }
            let request = self
                .api
                .login_request(Method::POST, "dsga_resume", self.session)?
                .header(CONTENT_TYPE, "application/json")
                .body(body.clone())
                .build()
                .map_err(|_| refused())?;
            // Only a definite 202 permits another identical status lookup.
            // Neither error nor success bodies are parsed, logged or forwarded.
            let status = self
                .api
                .endpoint
                .execute(request)
                .await
                .map_err(|_| refused())?
                .status();
            if !Stage::Resume.pending(status)? {
                return Ok(());
            }
            sleep(Duration::from_secs(1)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dsga_proxy_token_bytes() {
        assert!(!valid_proxy_token(&[b'!'; 31]));
        assert!(valid_proxy_token(&[b'!'; 32]));
        assert!(valid_proxy_token(&[b'~'; 4096]));
        assert!(!valid_proxy_token(&[b'~'; 4097]));
        for byte in 0..=u8::MAX {
            for position in [0, 16, 32] {
                let mut token = [b'!'; 33];
                token[position] = byte;
                assert_eq!(valid_proxy_token(&token), (33..=126).contains(&byte));
            }
        }
    }

    #[test]
    fn dsga_login_scope() {
        assert!(login_eligible(Protocol::Tcp, "app_owner", false));
        for protocol in [Protocol::Http, Protocol::Ws, Protocol::SniRouter] {
            assert!(!login_eligible(protocol, "app_owner", false));
        }
        for role in [
            "",
            "control_probe",
            "cloud_admin",
            "APP_OWNER",
            "app_owner ",
        ] {
            assert!(!login_eligible(Protocol::Tcp, role, false));
        }
        assert!(!login_eligible(Protocol::Tcp, "app_owner", true));
    }

    #[test]
    fn dsga_direct_ip_required() {
        assert!(direct_ip_enforced(true, false, false));
        for (private, forwarded) in [(false, false), (true, false), (false, true), (true, true)] {
            assert!(!direct_ip_enforced(false, private, forwarded));
            if private || forwarded {
                assert!(!direct_ip_enforced(true, private, forwarded));
            }
        }
    }

    #[test]
    fn dsga_login_status_boundary() -> anyhow::Result<()> {
        for code in 100..=599 {
            let result = Stage::Login.pending(StatusCode::from_u16(code)?);
            match code {
                200 => assert!(matches!(result, Ok(false))),
                202 => assert!(matches!(result, Ok(true))),
                _ => assert!(result.is_err()),
            }
        }
        Ok(())
    }

    #[test]
    fn dsga_resume_status_boundary() -> anyhow::Result<()> {
        for code in 100..=599 {
            let result = Stage::Resume.pending(StatusCode::from_u16(code)?);
            match code {
                204 => assert!(matches!(result, Ok(false))),
                202 => assert!(matches!(result, Ok(true))),
                _ => assert!(result.is_err()),
            }
        }
        Ok(())
    }

    #[test]
    fn dsga_only_trusted_origin() -> anyhow::Result<()> {
        for bad in [
            "http://adapter.invalid/cplane/",
            "https://user@adapter.invalid/cplane/",
            "https://adapter.invalid/other/",
            "https://adapter.invalid/cplane/?param=1",
            "https://adapter.invalid/cplane/#fragment",
        ] {
            assert!(origin(bad).is_err());
        }
        let mut url = origin("https://adapter.invalid:8443/cplane/")?;
        url.path_segments_mut().push("dsga_resume");
        assert_eq!(
            url.as_str(),
            "https://adapter.invalid:8443/cplane/dsga_resume"
        );
        Ok(())
    }

    #[test]
    fn dsga_ticket_is_optional_and_strict() -> anyhow::Result<()> {
        let warm: GetEndpointAccessControl = serde_json::from_str(r#"{"role_secret":""}"#)?;
        assert!(warm.dsga_wake_ticket.is_none());
        for value in [
            serde_json::Value::Null,
            serde_json::json!(""),
            serde_json::json!("YQ=="),
            serde_json::json!("a+b/"),
            serde_json::json!("A"),
            serde_json::json!("A".repeat(MAX_TICKET + 1)),
        ] {
            let msg = serde_json::json!({"role_secret":"","dsga_wake_ticket":value});
            assert!(serde_json::from_value::<GetEndpointAccessControl>(msg).is_err());
        }
        Ok(())
    }
}
