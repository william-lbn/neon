//! 固定root资源通道的透明转发。资源生命周期独立于PG boot/SQL连接；这里不生成
//! 预算/执行回执，不重试未知写，不向无认证neonvmd端口降级。

use std::{sync::Arc, time::Duration};

use axum::{
    Extension,
    body::{Body, Bytes},
    extract::State,
    response::Response,
};
use compute_api::dsg_auth::DsgHttpClaims;
use http::{
    Request, StatusCode,
    header::{AUTHORIZATION, CONTENT_TYPE},
};
use http_body_util::{BodyExt, Full, Limited};
use hyper_util::rt::TokioIo;

use crate::{compute::ComputeNode, http::JsonResponse};

const SOCKET: &str = "/run/neon-dsga/resource.sock";

// 与Root的MaxNormalQuotaEnvelopeBytes相同；只让原normal信封承载完整
// PG/LFC/Provider向量，不改变其他资源入口的16KiB上限或重编码签名原文。
fn request_body_limit(path: &str) -> usize {
    match path {
        "/dsg/v1/resource/normal-apply"
        | "/dsg/v1/resource/normal-observe"
        | "/dsg/v1/resource/normal-replay-original"
        | "/dsg/v1/resource/normal-recover" => 64 * 1024,
        _ => 16 * 1024,
    }
}

// 只传递两种资源读取的剩余时间。头不能提供身份、签发许可或延长原操作。
// 绝对上限扣除传输时间，单调时钟防止时间回拨延长已收到的预算。
const READ_BUDGET: &str = "x-neon-dsga-read-budget-ms";
const READ_DEADLINE: &str = "x-neon-dsga-read-deadline-ms";

#[derive(Clone, Copy, Debug)]
struct ReadWindow {
    end: tokio::time::Instant,
    wall_end: u64,
}

fn read_wall_ms() -> Option<u64> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?;
    u64::try_from(now.as_millis()).ok()
}

// 老 Root 可能忽略时间头。即便一次 poll 跨过子截止，也不采信迟到的成功。
fn check_root_reply(
    reply: Response,
    end: tokio::time::Instant,
    now: tokio::time::Instant,
) -> Response {
    if reply.status().is_success() && now >= end {
        JsonResponse::error(StatusCode::GATEWAY_TIMEOUT, "resource_unconfirmed")
    } else {
        reply
    }
}

#[derive(Clone, Copy)]
struct RootTimeoutBody;

fn received_root_reply(
    reply: Response,
    end: tokio::time::Instant,
    receive_end: tokio::time::Instant,
    now: tokio::time::Instant,
) -> Response {
    if now >= receive_end && reply.status() == StatusCode::GATEWAY_TIMEOUT {
        return JsonResponse::error(StatusCode::GATEWAY_TIMEOUT, "resource_unconfirmed");
    }
    check_root_reply(reply, end, now)
}

async fn bounded_root_reply(
    end: tokio::time::Instant,
    receive_end: tokio::time::Instant,
    call: impl std::future::Future<Output = anyhow::Result<Response>>,
) -> anyhow::Result<Response> {
    let timeout = || JsonResponse::error(StatusCode::GATEWAY_TIMEOUT, "resource_unconfirmed");
    if tokio::time::Instant::now() >= end {
        return Ok(timeout());
    }
    match tokio::time::timeout_at(receive_end, call).await {
        Ok(result) => Ok(received_root_reply(
            result?,
            end,
            receive_end,
            tokio::time::Instant::now(),
        )),
        Err(_) => Ok(timeout()),
    }
}

fn read_millis(headers: &http::HeaderMap, name: &'static str) -> Result<Option<u64>, StatusCode> {
    let all = headers.get_all(name);
    let mut values = all.iter();
    let Some(raw) = values.next() else {
        return Ok(None);
    };
    let bytes = raw.as_bytes();
    if values.next().is_some()
        || bytes.is_empty()
        || bytes.len() > 19
        || bytes[0] == b'0'
        || !bytes.iter().all(u8::is_ascii_digit)
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    let value = raw
        .to_str()
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|n| *n <= i64::MAX as u64)
        .ok_or(StatusCode::BAD_REQUEST)?;
    Ok(Some(value))
}

impl ReadWindow {
    fn parse(
        method: &http::Method,
        path: &str,
        headers: &http::HeaderMap,
        start: tokio::time::Instant,
        wall: Option<u64>,
    ) -> Result<Option<Self>, StatusCode> {
        if method != http::Method::GET
            || !matches!(path, "/dsg/v1/resource/state" | "/dsg/v1/resource/process")
        {
            return Ok(None);
        }
        let pair = (
            read_millis(headers, READ_BUDGET)?,
            read_millis(headers, READ_DEADLINE)?,
        );
        let (budget, wall_end) = match pair {
            (None, None) => return Ok(None),
            (Some(n), Some(end)) if n <= 120_000 => (n, end),
            _ => return Err(StatusCode::BAD_REQUEST),
        };
        let remaining = budget
            .min(20_000)
            .min(wall_end.saturating_sub(wall.ok_or(StatusCode::SERVICE_UNAVAILABLE)?));
        if remaining <= 1 {
            return Err(StatusCode::GATEWAY_TIMEOUT);
        }
        Ok(Some(Self {
            end: start + Duration::from_millis(remaining),
            wall_end,
        }))
    }

    // 建连和握手仍花费同一窗口。只把扣除返回时间后的值交给 Root。
    fn child(self, now: tokio::time::Instant, wall: u64) -> Option<(u64, u64)> {
        let n = (self.end.saturating_duration_since(now).as_millis() as u64)
            .min(self.wall_end.saturating_sub(wall));
        if n <= 1 {
            return None;
        }
        let budget = n - (n / 10).clamp(1, 50);
        Some((budget, wall + budget))
    }

    // Root 耗尽锁等待预算后才能发出 504。最多用既有回程余量的一半接收响应，
    // 另一半留给 Guest 回传。双时钟都要满足，毫秒余量不足时不追加等待。
    fn receive_end(
        self,
        root_end: tokio::time::Instant,
        wall_deadline: u64,
    ) -> tokio::time::Instant {
        let spare = self.end.saturating_duration_since(root_end).as_millis() as u64;
        let spare = spare.min(self.wall_end.saturating_sub(wall_deadline));
        root_end + Duration::from_millis((spare / 2).min(25))
    }
}

// 只在两个受限 GET 中记录本次 UDS 调用。Drop 负责区分未结束的取消和到期。
// 只记录固定枚举、上游状态及单调时长，禁止输出请求地址、凭据、响应或原始错误。
struct GuestRead {
    window: Option<ReadWindow>,
    start: tokio::time::Instant,
    resource: &'static str,
    phase: &'static str,
    class: Option<&'static str>,
    status: u16,
}

impl GuestRead {
    fn new(window: Option<ReadWindow>, path: &str) -> Self {
        Self {
            window,
            start: tokio::time::Instant::now(),
            resource: if path == "/dsg/v1/resource/process" {
                "process"
            } else {
                "state"
            },
            phase: "connect",
            class: None,
            status: 0,
        }
    }
    fn invalid(&mut self) -> anyhow::Result<Response> {
        anyhow::ensure!(self.window.is_some(), "resource response unconfirmed");
        self.class = Some("invalid_response");
        Ok(JsonResponse::error(
            StatusCode::CONFLICT,
            "resource_unconfirmed",
        ))
    }
    fn finish(&mut self, result: &anyhow::Result<Response>) {
        if self.class.is_some() {
            return;
        }
        self.class = Some(match result {
            Err(_) => "transport",
            // 仅有 Root 响应头时，正文超时仍然是 Guest 本地超时。
            Ok(r) if r.status() == StatusCode::GATEWAY_TIMEOUT => "deadline_exceeded",
            Ok(r) if !r.status().is_success() => "upstream_status",
            Ok(_) => {
                self.phase = "completion";
                "ok"
            }
        });
    }
    fn outcome(&self, now: tokio::time::Instant) -> &'static str {
        self.class.unwrap_or_else(|| {
            if self.window.is_some_and(|w| now >= w.end) {
                "deadline_exceeded"
            } else {
                "canceled"
            }
        })
    }
}

impl Drop for GuestRead {
    fn drop(&mut self) {
        if self.window.is_none() {
            return;
        }
        let now = tokio::time::Instant::now();
        let class = self.outcome(now);
        let elapsed_ms = now.saturating_duration_since(self.start).as_millis() as u64;
        if class == "ok" {
            tracing::debug!(
                resource = self.resource,
                phase = self.phase,
                class = class,
                upstream_status = self.status,
                elapsed_ms = elapsed_ms,
                "DSGA Guest resource read"
            );
        } else {
            tracing::warn!(
                resource = self.resource,
                phase = self.phase,
                class = class,
                upstream_status = self.status,
                elapsed_ms = elapsed_ms,
                "DSGA Guest resource read"
            );
        }
    }
}

fn root_headers_valid(
    status: StatusCode,
    headers: &http::HeaderMap,
    migration_idle: bool,
    paired: bool,
) -> bool {
    let known = [200, 400, 401, 403, 404, 409].contains(&status.as_u16())
        || (paired && status == StatusCode::GATEWAY_TIMEOUT)
        || (migration_idle && status == StatusCode::NOT_IMPLEMENTED);
    known
        && headers
            .get(CONTENT_TYPE)
            .is_some_and(|v| v == "application/json")
        && headers
            .get(http::header::CACHE_CONTROL)
            .is_some_and(|v| v == "no-store")
        && (!paired
            || (headers.get_all(CONTENT_TYPE).iter().count() == 1
                && headers.get_all(http::header::CACHE_CONTROL).iter().count() == 1
                && !headers.contains_key(http::header::CONTENT_ENCODING)))
}

pub(super) async fn proxy(
    State(compute): State<Arc<ComputeNode>>,
    Extension(claims): Extension<DsgHttpClaims>,
    request: Request<Body>,
) -> Response {
    let start = tokio::time::Instant::now();
    let wall = read_wall_ms();
    let deny = |status| JsonResponse::error(status, "resource_unconfirmed");
    let Ok(spec) = compute.dsg_resource_spec() else {
        return deny(StatusCode::PRECONDITION_FAILED);
    };
    if claims.vm_uid != spec.vm_uid || claims.compute_instance_id != spec.compute_instance_id {
        return deny(StatusCode::FORBIDDEN);
    }
    // 不调用dsg_management_client/verify_dsg_running：PG断连不能阻止旧Guest约束
    // 的原查询及资源floor接管。原签名直接交root重新验签，不信任自报claims头。
    if request.uri().query().is_some()
        || request
            .headers()
            .contains_key(http::header::CONTENT_ENCODING)
    {
        return deny(StatusCode::BAD_REQUEST);
    }
    let (parts, body) = request.into_parts();
    let Some(bearer) = parts.headers.get(AUTHORIZATION).cloned() else {
        return deny(StatusCode::UNAUTHORIZED);
    };
    let window =
        match ReadWindow::parse(&parts.method, parts.uri.path(), &parts.headers, start, wall) {
            Ok(window) => window,
            Err(status) => return deny(status),
        };
    let read_body = axum::body::to_bytes(body, request_body_limit(parts.uri.path()));
    let bytes = match window {
        Some(read) => match tokio::time::timeout_at(read.end, read_body).await {
            Ok(result) => result,
            Err(_) => return deny(StatusCode::GATEWAY_TIMEOUT),
        },
        None => read_body.await,
    };
    let Ok(body) = bytes else {
        return deny(StatusCode::BAD_REQUEST);
    };
    if compute_api::dsg_auth::is_array_authority_path(parts.uri.path()) {
        if parts.headers.get_all(CONTENT_TYPE).iter().count() != 1
            || parts
                .headers
                .get(CONTENT_TYPE)
                .is_none_or(|v| v != "application/json")
            || claims
                .authorize_array_request(parts.method.as_str(), parts.uri.path(), &body)
                .is_err()
        {
            return deny(StatusCode::FORBIDDEN);
        }
    }
    if parts.uri.path() == "/dsg/v1/resource/migration-idle"
        && (parts.method != http::Method::GET || !body.is_empty())
    {
        return deny(StatusCode::BAD_REQUEST);
    }
    if let Some(read) = window {
        if tokio::time::Instant::now() >= read.end {
            return deny(StatusCode::GATEWAY_TIMEOUT);
        }
        let call = forward_window(
            SOCKET,
            parts.method,
            parts.uri.path(),
            bearer,
            body,
            Some(read),
        );
        return match tokio::time::timeout_at(read.end, call).await {
            Ok(Ok(reply))
                if reply.status().is_success() && tokio::time::Instant::now() >= read.end =>
            {
                deny(StatusCode::GATEWAY_TIMEOUT)
            }
            Ok(Ok(reply)) => reply,
            Ok(Err(_)) => deny(StatusCode::SERVICE_UNAVAILABLE),
            Err(_) => deny(StatusCode::GATEWAY_TIMEOUT),
        };
    }
    let result = tokio::time::timeout(
        Duration::from_secs(20),
        forward(SOCKET, parts.method, parts.uri.path(), bearer, body),
    )
    .await;
    match result {
        Ok(Ok(response)) => response,
        _ => deny(StatusCode::SERVICE_UNAVAILABLE),
    }
}

async fn forward(
    socket: &str,
    method: http::Method,
    path: &str,
    bearer: http::HeaderValue,
    body: Bytes,
) -> anyhow::Result<Response> {
    forward_window(socket, method, path, bearer, body, None).await
}

async fn forward_window(
    socket: &str,
    method: http::Method,
    path: &str,
    bearer: http::HeaderValue,
    body: Bytes,
    window: Option<ReadWindow>,
) -> anyhow::Result<Response> {
    if window.is_some() {
        anyhow::ensure!(
            method == http::Method::GET
                && matches!(path, "/dsg/v1/resource/state" | "/dsg/v1/resource/process"),
            "unexpected read scope"
        );
    }
    let mut audit = GuestRead::new(window, path);
    let result = forward_recorded(socket, method, path, bearer, body, &mut audit).await;
    audit.finish(&result);
    result
}

async fn forward_recorded(
    socket: &str,
    method: http::Method,
    path: &str,
    bearer: http::HeaderValue,
    body: Bytes,
    audit: &mut GuestRead,
) -> anyhow::Result<Response> {
    let window = audit.window;
    let stream = tokio::net::UnixStream::connect(socket).await?;
    audit.phase = "handshake";
    let (mut sender, connection) =
        hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;
    // 连接任务与本次调用同生共死；超时/取消会drop guard并abort驱动，绝不把
    // 后台HTTP请求遗留为下一次请求的隐式重试。root正在执行的同步内核写仍由其
    // 自己的文件锁/原意图保护，连接关闭不表示NoEffect。
    let task = tokio::spawn(connection);
    struct Abort(tokio::task::JoinHandle<Result<(), hyper::Error>>);
    impl Drop for Abort {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    let _abort = Abort(task);
    let migration_idle = method == http::Method::GET && path == "/dsg/v1/resource/migration-idle";
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header(http::header::HOST, "dsga-resource")
        .header(AUTHORIZATION, bearer)
        .header(CONTENT_TYPE, "application/json")
        .header(http::header::CONNECTION, "close");
    let mut cutoffs = None;
    if let Some(read) = window {
        let now = tokio::time::Instant::now();
        let clock = read_wall_ms().ok_or_else(|| anyhow::anyhow!("read clock unavailable"))?;
        let Some((budget, deadline)) = read.child(now, clock) else {
            return Ok(JsonResponse::error(
                StatusCode::GATEWAY_TIMEOUT,
                "resource_unconfirmed",
            ));
        };
        let end = now + Duration::from_millis(budget);
        cutoffs = Some((end, read.receive_end(end, deadline)));
        request = request
            .header(READ_BUDGET, budget.to_string())
            .header(READ_DEADLINE, deadline.to_string());
    }
    let request = request.body(Full::new(body))?;
    let call = async {
        audit.phase = "round_trip";
        let response = sender.send_request(request).await?;
        audit.phase = "headers";
        audit.status = response.status().as_u16();
        // 只接受root服务约定的状态和限长JSON；不转发Location/cookies/任意header，
        // 不追踪重定向，不让来自root故障页的敏感内容流入外部日志。
        let status = response.status();
        if !root_headers_valid(status, response.headers(), migration_idle, window.is_some()) {
            return audit.invalid();
        }
        const LIMIT: usize = 32 * 1024;
        if window.is_some() {
            // forward_window 已限于成对的 state/process GET。合法的 Root 拒绝头
            // 足以停止读取，不能因正文中断或迟到把已知拒绝变成暂时不可用。
            if status.is_client_error() {
                return Ok(Response::builder()
                    .status(status)
                    .header(CONTENT_TYPE, "application/json")
                    .header(http::header::CACHE_CONTROL, "no-store")
                    .body(Body::from(
                        r#"{"error":"resource_unconfirmed","vm_shrink_permit":false}"#,
                    ))?);
            }
            // 成功和 504 仍须完整收取。已知超长时立即拒绝，未知长度仍由 Limited 约束。
            if response
                .headers()
                .get_all(http::header::CONTENT_LENGTH)
                .iter()
                .any(|v| {
                    v.to_str()
                        .ok()
                        .and_then(|n| n.parse::<u64>().ok())
                        .is_none_or(|n| n > LIMIT as u64)
                })
            {
                return audit.invalid();
            }
        }
        audit.phase = "body";
        let body = match Limited::new(response.into_body(), LIMIT).collect().await {
            Ok(result) => result.to_bytes(),
            Err(error) if window.is_some() && error.is::<http_body_util::LengthLimitError>() => {
                return audit.invalid();
            }
            Err(_) => anyhow::bail!("resource body unconfirmed"),
        };
        if window.is_some() && serde_json::from_slice::<serde_json::Value>(&body).is_err() {
            return audit.invalid();
        }
        let mut reply = Response::builder()
            .status(status)
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from(body))?;
        if window.is_some() && status == StatusCode::GATEWAY_TIMEOUT {
            reply.extensions_mut().insert(RootTimeoutBody);
        }
        Ok(reply)
    };
    match cutoffs {
        Some((end, receive_end)) => {
            let mut reply = bounded_root_reply(end, receive_end, call).await?;
            // 只有收齐并验证的 Root 504 带有这个内部标记。不得按头部推断来源。
            if reply.extensions_mut().remove::<RootTimeoutBody>().is_some() {
                audit.class = Some("upstream_status");
            }
            Ok(reply)
        }
        None => call.await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn migration_idle_preserves_the_original_get_and_unsupported_status() {
        for (route, status, accepted) in [
            ("/dsg/v1/resource/migration-idle", 200, true),
            ("/dsg/v1/resource/migration-idle", 409, true),
            ("/dsg/v1/resource/migration-idle", 501, true),
            ("/dsg/v1/resource/state", 501, false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("guard.sock");
            let listener = tokio::net::UnixListener::bind(&socket).unwrap();
            let server = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                hyper::server::conn::http1::Builder::new()
                    .serve_connection(
                        TokioIo::new(stream),
                        hyper::service::service_fn(move |r: Request<hyper::body::Incoming>| async move {
                            assert_eq!(r.uri(), route);
                            assert_eq!(r.method(), http::Method::GET);
                            assert_eq!(r.headers()[AUTHORIZATION], "Bearer original-signature");
                            assert!(r.into_body().collect().await.unwrap().to_bytes().is_empty());
                            Ok::<_, std::convert::Infallible>(
                                http::Response::builder().status(status)
                                    .header(CONTENT_TYPE, "application/json")
                                    .header(http::header::CACHE_CONTROL, "no-store")
                                    .body(Full::new(Bytes::from_static(br#"{"guest_services_idle":false}"#))).unwrap()
                            )
                        }),
                    )
                    .await.unwrap();
            });
            let response = forward(
                socket.to_str().unwrap(), http::Method::GET, route,
                http::HeaderValue::from_static("Bearer original-signature"), Bytes::new(),
            ).await;
            if accepted {
                let response = response.unwrap();
                assert_eq!(response.status().as_u16(), status);
                assert_eq!(response.into_body().collect().await.unwrap().to_bytes(), r#"{"guest_services_idle":false}"#);
            } else {
                assert!(response.is_err());
            }
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn fixed_resource_proxy_preserves_original_and_closes_connection() {
        check_fixed_forward("/dsg/v1/resource/observe").await;
        check_fixed_forward("/dsg/v1/resource/repair-held").await;
        check_fixed_forward("/dsg/v1/resource/cancel-original").await;
        check_fixed_forward("/dsg/v1/resource/array-authorize").await;
        check_fixed_forward("/dsg/v1/resource/array-observe").await;
        check_fixed_forward("/dsg/v1/resource/array-replay-original").await;
        check_fixed_forward("/dsg/v1/resource/normal-apply").await;
        check_fixed_forward("/dsg/v1/resource/normal-observe").await;
        check_fixed_forward("/dsg/v1/resource/normal-replay-original").await;
        check_fixed_forward("/dsg/v1/resource/normal-recover").await;
    }

    // 转发保持原字节/原签名，不在Rust根据JSON重新生成恢复选择。
    // 此处UDS peer为夹具；完整Root请求及鉴权由Go生产handler另验。
    async fn check_fixed_forward(route: &'static str) {
        check_original_forward(
            route,
            Bytes::from_static(br#"{"issuer_epoch":"9007199254740993"}"#),
        )
        .await;
    }

    #[tokio::test]
    async fn pan_proxy_bounds_and_preserves_complete_large_original() {
        let route = "/dsg/v1/resource/normal-apply";
        let mut original = br#"{"issuer_epoch":"9007199254740993","original":""#.to_vec();
        original.extend(std::iter::repeat_n(b'a', 48 * 1024));
        original.extend_from_slice(br#""}"#);
        let body = Bytes::from(original);
        let read = axum::body::to_bytes(Body::from(body.clone()), request_body_limit(route))
            .await
            .unwrap();
        assert_eq!(read, body);
        assert!(
            axum::body::to_bytes(
                Body::from(body.clone()),
                request_body_limit("/dsg/v1/resource/apply")
            )
            .await
            .is_err()
        );
        assert!(
            axum::body::to_bytes(
                Body::from(vec![b'x'; 64 * 1024 + 1]),
                request_body_limit(route)
            )
            .await
            .is_err()
        );
        assert_eq!(
            request_body_limit("/dsg/v1/resource/normal-apply-extra"),
            16 * 1024
        );
        check_original_forward(route, read).await;
    }

    async fn check_original_forward(route: &'static str, original: Bytes) {
        let expected = original.clone();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("guard.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            hyper::server::conn::http1::Builder::new()
                .serve_connection(
                    TokioIo::new(stream),
                    hyper::service::service_fn(move |r: Request<hyper::body::Incoming>| {
                        let expected = expected.clone();
                        async move {
                            assert_eq!(r.uri(), route);
                            assert_eq!(r.headers()[AUTHORIZATION], "Bearer original-signature");
                            assert!(!r.headers().contains_key("x-issuer-epoch"));
                            assert_eq!(r.into_body().collect().await.unwrap().to_bytes(), expected);
                            Ok::<_, std::convert::Infallible>(
                                http::Response::builder()
                                    .header(CONTENT_TYPE, "application/json")
                                    .header(http::header::CACHE_CONTROL, "no-store")
                                    .header("set-cookie", "must-not-forward")
                                    .body(Full::new(Bytes::from_static(b"{}")))
                                    .unwrap(),
                            )
                        }
                    }),
                )
                .await
                .unwrap();
        });
        let response = forward(
            path.to_str().unwrap(),
            http::Method::POST,
            route,
            http::HeaderValue::from_static("Bearer original-signature"),
            original,
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(!response.headers().contains_key("set-cookie"));
        assert_eq!(
            response.into_body().collect().await.unwrap().to_bytes(),
            "{}"
        );
        server.await.unwrap();
    }
}

#[cfg(test)]
mod read_budget_tests {
    use super::*;
    use tokio::time::Instant;

    fn headers(n: &'static str, end: &'static str) -> http::HeaderMap {
        let mut h = http::HeaderMap::new();
        h.insert(READ_BUDGET, http::HeaderValue::from_static(n));
        h.insert(READ_DEADLINE, http::HeaderValue::from_static(end));
        h
    }

    #[test]
    fn child_cutoff_is_strict_and_preserves_denial() {
        let end = Instant::now() + Duration::from_secs(1);
        let old = || Response::new(Body::empty());
        assert_eq!(
            check_root_reply(old(), end, end - Duration::from_millis(1)).status(),
            StatusCode::OK
        );
        assert_eq!(
            check_root_reply(old(), end, end).status(),
            StatusCode::GATEWAY_TIMEOUT
        );
        let late = end + Duration::from_millis(1);
        assert_eq!(
            check_root_reply(old(), end, late).status(),
            StatusCode::GATEWAY_TIMEOUT
        );
        let mut conflict = old();
        *conflict.status_mut() = StatusCode::CONFLICT;
        assert_eq!(
            check_root_reply(conflict, end, late).status(),
            StatusCode::CONFLICT
        );
    }

    #[test]
    fn return_time_is_inside_both_original_limits() {
        let start = Instant::now();
        let ms = Duration::from_millis;
        for (mono, wall, extra) in [
            (5000, 5000, 25),
            (5000, 400, 20),
            (400, 5000, 20),
            (2, 2, 0),
        ] {
            let read = ReadWindow {
                end: start + ms(mono),
                wall_end: 10000 + wall,
            };
            let (budget, deadline) = read.child(start, 10000).unwrap();
            let work = start + ms(budget);
            let receive = read.receive_end(work, deadline);
            assert_eq!(receive, work + ms(extra));
            assert!(receive < read.end && deadline + extra < read.wall_end);
        }
    }

    #[tokio::test]
    async fn root_deadline_only_allows_a_bounded_rejection_to_return() {
        let end = Instant::now();
        let reply_end = end + Duration::from_millis(25);
        let body = r#"{"error":"resource_unconfirmed","vm_shrink_permit":false}"#;
        let upstream = || {
            let mut r = Response::new(Body::from(body));
            *r.status_mut() = StatusCode::GATEWAY_TIMEOUT;
            r.extensions_mut().insert(RootTimeoutBody);
            r
        };
        let during = end + Duration::from_millis(1);
        let real = received_root_reply(upstream(), end, reply_end, during);
        assert!(real.extensions().get::<RootTimeoutBody>().is_some());
        assert_eq!(real.into_body().collect().await.unwrap().to_bytes(), body);
        let late = received_root_reply(upstream(), end, reply_end, reply_end);
        assert!(late.extensions().get::<RootTimeoutBody>().is_none());
        let ok = Response::new(Body::empty());
        let rejected = received_root_reply(ok, end, reply_end, during);
        assert_eq!(rejected.status(), StatusCode::GATEWAY_TIMEOUT);
        let mut denial = Response::new(Body::empty());
        *denial.status_mut() = StatusCode::CONFLICT;
        let retained = received_root_reply(denial, end, reply_end, during);
        assert_eq!(retained.status(), StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn root_timeout_headers_alone_do_not_confirm_a_body() {
        let mut audit = GuestRead::new(None, "/dsg/v1/resource/state");
        audit.status = 504;
        audit.phase = "body";
        let end = Instant::now() + Duration::from_millis(50);
        let until = end + Duration::from_millis(25);
        let result = bounded_root_reply(end, until, std::future::pending()).await;
        assert!(Instant::now() >= until, "lost Root response margin");
        audit.finish(&result);
        assert_eq!(result.unwrap().status(), StatusCode::GATEWAY_TIMEOUT);
        assert_eq!(audit.class, Some("deadline_exceeded"));
    }

    #[tokio::test]
    async fn expired_root_is_not_polled_and_stalled_body_is_bounded() {
        let end = Instant::now();
        let reply = bounded_root_reply(end, end + Duration::from_secs(1), async {
            panic!("expired call reached Root")
        })
        .await
        .unwrap();
        assert_eq!(reply.status(), StatusCode::GATEWAY_TIMEOUT);
        let end = Instant::now() + Duration::from_millis(5);
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            bounded_root_reply(end, end, std::future::pending()),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(result.status(), StatusCode::GATEWAY_TIMEOUT);
    }

    #[test]
    fn original_scope_and_invalid_pairs() {
        let start = Instant::now();
        let wall = Some(10000);
        let path = "/dsg/v1/resource/state";
        let get = http::Method::GET;
        let parse = |h: &http::HeaderMap| ReadWindow::parse(&get, path, h, start, wall);
        assert!(parse(&http::HeaderMap::new()).unwrap().is_none());
        let mut missing = headers("700", "10700");
        missing.remove(READ_BUDGET);
        assert_eq!(parse(&missing).unwrap_err(), StatusCode::BAD_REQUEST);
        assert!(
            ReadWindow::parse(&http::Method::POST, path, &missing, start, wall)
                .unwrap()
                .is_none()
        );
        assert!(
            ReadWindow::parse(&get, "/dsg/v1/resource/identity", &missing, start, wall)
                .unwrap()
                .is_none()
        );
        for invalid in [
            "",
            "0",
            "01",
            "-6",
            "+9",
            "3.5",
            "1,2",
            "120001",
            "18446744073709551615",
        ] {
            assert_eq!(
                parse(&headers(invalid, "10700")).unwrap_err(),
                StatusCode::BAD_REQUEST
            );
        }
        for name in [READ_BUDGET, READ_DEADLINE] {
            let mut duplicate = headers("10", "10700");
            duplicate.append(name, http::HeaderValue::from_static("10"));
            assert_eq!(parse(&duplicate).unwrap_err(), StatusCode::BAD_REQUEST);
        }
        assert_eq!(
            parse(&headers("30", "9223372036854775808")).unwrap_err(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            parse(&headers("30", "10000")).unwrap_err(),
            StatusCode::GATEWAY_TIMEOUT
        );
    }

    #[test]
    fn monotonic_transit_and_return_time() {
        let start = Instant::now();
        for route in ["/dsg/v1/resource/process", "/dsg/v1/resource/state"] {
            let win = ReadWindow::parse(
                &http::Method::GET,
                route,
                &headers("6000", "15400"),
                start,
                Some(10000),
            )
            .unwrap()
            .unwrap();
            let later = |ms| start + Duration::from_millis(ms);
            assert_eq!(win.child(later(400), 10400), Some((4950, 15350)));
            assert_eq!(win.child(later(400), 15000), Some((360, 15360)));
            assert_eq!(win.child(later(400), 9800), Some((4950, 14750)));
            assert_eq!(win.child(later(5398), 15398), Some((1, 15399)));
            assert_eq!(win.child(later(5399), 15399), None);
            assert_eq!(win.child(later(5400), 10000), None);
        }
    }

    #[tokio::test]
    async fn original_socket_receives_reduced_window_and_deadline_status() {
        for route in ["/dsg/v1/resource/state", "/dsg/v1/resource/process"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("guard.sock");
            let listener = tokio::net::UnixListener::bind(&path).unwrap();
            let wall_end = read_wall_ms().unwrap() + 8000;
            let read = ReadWindow {
                end: Instant::now() + Duration::from_secs(5),
                wall_end,
            };
            let task = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                hyper::server::conn::http1::Builder::new()
                    .serve_connection(
                        TokioIo::new(stream),
                        hyper::service::service_fn(
                            move |r: Request<hyper::body::Incoming>| async move {
                                assert_eq!(r.uri(), route);
                                assert_eq!(r.method(), http::Method::GET);
                                assert_eq!(r.headers()[AUTHORIZATION], "Bearer original-signature");
                                let ms = read_millis(r.headers(), READ_BUDGET).unwrap().unwrap();
                                let end = read_millis(r.headers(), READ_DEADLINE).unwrap().unwrap();
                                assert!((1..=4950).contains(&ms));
                                assert!(end < wall_end);
                                assert!(
                                    r.into_body().collect().await.unwrap().to_bytes().is_empty()
                                );
                                Ok::<_, std::convert::Infallible>(
                                    http::Response::builder()
                                        .status(504)
                                        .header(CONTENT_TYPE, "application/json")
                                        .header(http::header::CACHE_CONTROL, "no-store")
                                        .body(Full::new(Bytes::from_static(
                                            br#"{"error":"resource_unconfirmed"}"#,
                                        )))
                                        .unwrap(),
                                )
                            },
                        ),
                    )
                    .await
                    .unwrap();
            });
            let response = tokio::time::timeout_at(
                read.end,
                forward_window(
                    path.to_str().unwrap(),
                    http::Method::GET,
                    route,
                    http::HeaderValue::from_static("Bearer original-signature"),
                    Bytes::new(),
                    Some(read),
                ),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);
            task.await.unwrap();
        }
    }

    // 分段写入真实 HTTP 头。None 保持连接并等待客户端返回，Some 允许截断后关闭。
    // 双方受同一个测试上限约束，不依赖 sleep 猜测客户端是否已经解析了头。
    async fn root_fixture(
        route: &str,
        paired: bool,
        status: u16,
        declared: usize,
        extra: &str,
        body: Option<&str>,
    ) -> (Response, GuestRead) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("guard.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let (finished, release) = tokio::sync::oneshot::channel();
        let server = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buf = [0; 512];
            while !request.ends_with(b"\r\n\r\n") {
                let n = stream.read(&mut buf).await.unwrap();
                assert!(n > 0 && request.len() + n <= 4096);
                request.extend_from_slice(&buf[..n]);
            }
            let request = std::str::from_utf8(&request).unwrap();
            assert!(request.starts_with(&format!("GET {route} HTTP/1.1\r\n")));
            let lower = request.to_ascii_lowercase();
            assert_eq!(lower.contains(READ_BUDGET), paired);
            assert_eq!(lower.contains(READ_DEADLINE), paired);
            let head = format!("HTTP/1.1 {status} fixture\r\nContent-Type: application/json\r\n");
            stream.write_all(head.as_bytes()).await.unwrap();
            tokio::task::yield_now().await;
            let tail = format!(
                "Cache-Control: no-store\r\nContent-Length: {declared}\r\nX-Root-Detail: omitted\r\n{extra}\r\n{}",
                body.unwrap_or_default()
            );
            stream.write_all(tail.as_bytes()).await.unwrap();
            if body.is_none() {
                release.await.unwrap();
            }
        };
        let client = async {
            let window = paired.then(|| ReadWindow {
                end: Instant::now() + Duration::from_secs(15),
                wall_end: read_wall_ms().unwrap() + 20_000,
            });
            let mut audit = GuestRead::new(window, route);
            let result = forward_recorded(
                path.to_str().unwrap(),
                http::Method::GET,
                route,
                http::HeaderValue::from_static("Bearer fixture"),
                Bytes::new(),
                &mut audit,
            )
            .await;
            audit.finish(&result);
            let _ = finished.send(());
            let reply = result.unwrap();
            assert_eq!(audit.status, status);
            assert!(!reply.headers().contains_key("x-root-detail"));
            (reply, audit)
        };
        let ((), outcome) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(server, client)
        })
        .await
        .expect("Root header decision stalled");
        outcome
    }

    async fn assert_denial(reply: Response, audit: GuestRead) {
        assert_eq!(reply.status().as_u16(), audit.status);
        assert_eq!(audit.phase, "headers");
        assert_eq!(audit.class, Some("upstream_status"));
        assert_eq!(reply.headers()[CONTENT_TYPE], "application/json");
        assert_eq!(reply.headers()[http::header::CACHE_CONTROL], "no-store");
        assert_eq!(
            reply.into_body().collect().await.unwrap().to_bytes(),
            r#"{"error":"resource_unconfirmed","vm_shrink_permit":false}"#
        );
    }

    #[tokio::test]
    async fn paired_denials_do_not_wait_for_root_body() {
        for route in ["/dsg/v1/resource/state", "/dsg/v1/resource/process"] {
            for status in [400, 401, 403, 404, 409] {
                let (reply, audit) = root_fixture(route, true, status, 128, "", None).await;
                assert_denial(reply, audit).await;
            }
        }
    }

    #[tokio::test]
    async fn paired_denial_keeps_header_precedence_and_redacts_body() {
        for route in ["/dsg/v1/resource/state", "/dsg/v1/resource/process"] {
            let text = r#"{"detail":"omitted"}"#;
            for declared in [text.len(), text.len() + 1, 32769] {
                let (reply, audit) = root_fixture(route, true, 403, declared, "", Some(text)).await;
                assert_denial(reply, audit).await;
            }
            let (reply, audit) = root_fixture(
                route,
                true,
                401,
                128,
                "Content-Type: application/json\r\n",
                None,
            )
            .await;
            assert_eq!(reply.status(), StatusCode::CONFLICT);
            assert_eq!(audit.phase, "headers");
            assert_eq!(audit.class, Some("invalid_response"));
        }
    }

    #[tokio::test]
    async fn paired_known_oversize_fails_before_body() {
        for route in ["/dsg/v1/resource/state", "/dsg/v1/resource/process"] {
            for status in [200, 504] {
                for body in [None, Some("{}")] {
                    let (reply, audit) = root_fixture(route, true, status, 32769, "", body).await;
                    assert_eq!(reply.status(), StatusCode::CONFLICT);
                    assert_eq!(audit.phase, "headers");
                    assert_eq!(audit.class, Some("invalid_response"));
                }
            }
        }
    }

    #[tokio::test]
    async fn complete_success_deadline_and_legacy_still_read_body() {
        let exact = format!("\"{}\"", "x".repeat(32766));
        for route in ["/dsg/v1/resource/state", "/dsg/v1/resource/process"] {
            for (paired, status, text, phase, class) in [
                (true, 200, exact.as_str(), "completion", "ok"),
                (
                    true,
                    504,
                    r#"{"error":"resource_unconfirmed"}"#,
                    "body",
                    "upstream_status",
                ),
                (
                    false,
                    403,
                    r#"{"error":"legacy"}"#,
                    "body",
                    "upstream_status",
                ),
            ] {
                let (reply, audit) =
                    root_fixture(route, paired, status, text.len(), "", Some(text)).await;
                assert_eq!(reply.status().as_u16(), status);
                assert_eq!(audit.phase, phase);
                assert_eq!(audit.class, Some(class));
                assert_eq!(reply.into_body().collect().await.unwrap().to_bytes(), text);
            }
        }
    }

    #[test]
    fn canceled_and_invalid_are_not_transient_statuses() {
        let end = Instant::now() + Duration::from_secs(3);
        let mut audit = GuestRead::new(
            Some(ReadWindow {
                end,
                wall_end: 10_000,
            }),
            "/dsg/v1/resource/process",
        );
        assert_eq!(audit.resource, "process");
        assert_eq!(audit.outcome(end - Duration::from_millis(1)), "canceled");
        assert_eq!(audit.outcome(end), "deadline_exceeded");
        assert_eq!(audit.invalid().unwrap().status(), StatusCode::CONFLICT);
        assert_eq!(audit.outcome(end), "invalid_response");
        assert!(GuestRead::new(None, "/other").invalid().is_err());
        let mut headers = http::HeaderMap::new();
        headers.insert(
            CONTENT_TYPE,
            http::HeaderValue::from_static("application/json"),
        );
        headers.insert(
            http::header::CACHE_CONTROL,
            http::HeaderValue::from_static("no-store"),
        );
        assert!(!root_headers_valid(
            StatusCode::GATEWAY_TIMEOUT,
            &headers,
            false,
            false
        ));
        assert!(root_headers_valid(
            StatusCode::GATEWAY_TIMEOUT,
            &headers,
            false,
            true
        ));
        assert!(root_headers_valid(
            StatusCode::CONFLICT,
            &headers,
            false,
            true
        ));
        assert!(!root_headers_valid(
            StatusCode::FOUND,
            &headers,
            false,
            true
        ));
        headers.append(
            CONTENT_TYPE,
            http::HeaderValue::from_static("application/json"),
        );
        assert!(!root_headers_valid(StatusCode::OK, &headers, false, true));
        assert!(root_headers_valid(StatusCode::OK, &headers, false, false));
    }
}
