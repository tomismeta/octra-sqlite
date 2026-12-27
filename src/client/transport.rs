use super::error::Result;
#[cfg(feature = "http")]
use super::error::{Error, ErrorKind};
#[cfg(feature = "http")]
use crate::crypto::sha256_hex;
#[cfg(feature = "http")]
use crate::private_file::create_new;
use serde_json::Value;
#[cfg(feature = "http")]
use serde_json::json;
#[cfg(feature = "http")]
use std::{
    io::Write,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::Path,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// Synchronous Octra JSON-RPC transport used by [`crate::Client`].
pub trait Transport {
    /// Call one JSON-RPC method and return its decoded result.
    fn call(&self, rpc: &str, method: &str, params: Value) -> Result<Value>;
}

#[cfg(feature = "http")]
const MAX_RPC_ATTEMPTS: usize = 4;

#[cfg(feature = "http")]
const SMALL_RESPONSE_MAX_BYTES: u64 = 1024 * 1024;
#[cfg(feature = "http")]
const LARGE_RESPONSE_MAX_BYTES: u64 = 8 * 1024 * 1024 + 65_536;

#[cfg(feature = "http")]
/// Destination network policy enforced by [`HttpTransport`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum DestinationPolicy {
    /// Allow `https://` to public IPs and explicit `http://`/`https://` to loopback hosts.
    #[default]
    PublicHttpsOrLoopback,
    /// Allow only `https://` to public routable IPs (no plaintext HTTP, no loopback/private IPs).
    PublicHttpsOnly,
    /// Allow explicit `http://` and private/LAN destinations (for self-hosted private nodes).
    AllowPrivateAndHttp,
}

#[cfg(feature = "http")]
/// Hardened blocking HTTP transport with hybrid PQ TLS, IP policy, and bounded read retries.
#[derive(Clone)]
pub struct HttpTransport {
    read_agent: ureq::Agent,
    submit_agent: ureq::Agent,
    policy: DestinationPolicy,
    trace: Option<Arc<Mutex<RpcTraceWriter>>>,
}

#[cfg(feature = "http")]
/// Disclosure level for JSONL RPC traces.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RpcTraceMode {
    /// Record complete request and response bodies.
    #[default]
    Full,
    /// Record method, hashes, sizes, status, and timing without bodies.
    Summary,
    /// Record the complete request but only response metadata.
    RequestOnly,
    /// Record request and response metadata without either body.
    ResponseMeta,
}

#[cfg(feature = "http")]
struct RpcTraceWriter {
    file: std::fs::File,
    sequence: u64,
    mode: RpcTraceMode,
}

#[cfg(feature = "http")]
#[derive(Debug, Clone, Copy)]
struct PolicyResolver {
    policy: DestinationPolicy,
}

#[cfg(feature = "http")]
impl ureq::unversioned::resolver::Resolver for PolicyResolver {
    fn resolve(
        &self,
        uri: &ureq::http::Uri,
        config: &ureq::config::Config,
        timeout: ureq::unversioned::transport::NextTimeout,
    ) -> std::result::Result<ureq::unversioned::resolver::ResolvedSocketAddrs, ureq::Error> {
        let host = uri.host().ok_or(ureq::Error::HostNotFound)?;
        let scheme = uri.scheme_str().unwrap_or_default();
        let resolved = ureq::unversioned::resolver::DefaultResolver::default()
            .resolve(uri, config, timeout)?;
        let mut allowed = self.empty();
        for &addr in &resolved {
            if destination_addr_allowed(self.policy, scheme, host, addr) {
                allowed.push(addr);
            }
        }
        if allowed.is_empty() {
            let safe_rpc = redact_rpc_url(&uri.to_string());
            return Err(ureq::Error::Io(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("RPC destination {safe_rpc} is blocked by transport destination policy"),
            )));
        }
        Ok(allowed)
    }
}

#[cfg(feature = "http")]
fn rustls_pq_provider() -> Arc<rustls::crypto::CryptoProvider> {
    static PROVIDER: OnceLock<Arc<rustls::crypto::CryptoProvider>> = OnceLock::new();
    Arc::clone(PROVIDER.get_or_init(|| Arc::new(rustls::crypto::aws_lc_rs::default_provider())))
}

#[cfg(feature = "http")]
fn build_agent(policy: DestinationPolicy, unpooled: bool) -> ureq::Agent {
    let tls = ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::Rustls)
        .unversioned_rustls_crypto_provider(rustls_pq_provider())
        .root_certs(ureq::tls::RootCerts::WebPki)
        .build();
    let mut builder = ureq::Agent::config_builder()
        .tls_config(tls)
        .timeout_global(Some(Duration::from_secs(30)))
        .max_redirects(0)
        .proxy(None)
        .http_status_as_error(false);
    if unpooled {
        builder = builder
            .max_idle_connections(0)
            .max_idle_connections_per_host(0);
    }
    let config = builder.build();
    ureq::Agent::with_parts(
        config,
        ureq::unversioned::transport::DefaultConnector::default(),
        PolicyResolver { policy },
    )
}

#[cfg(feature = "http")]
impl Default for HttpTransport {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(feature = "http")]
impl HttpTransport {
    /// Construct the default hardened blocking HTTP transport.
    pub fn new() -> Self {
        Self::with_destination_policy(DestinationPolicy::PublicHttpsOrLoopback)
    }

    /// Construct a hardened blocking HTTP transport with an explicit destination policy.
    pub fn with_destination_policy(policy: DestinationPolicy) -> Self {
        Self {
            read_agent: build_agent(policy, false),
            submit_agent: build_agent(policy, true),
            policy,
            trace: None,
        }
    }

    /// Construct a transport that writes full JSONL RPC traces to a new file.
    pub fn with_trace_jsonl(path: &Path) -> Result<Self> {
        Self::with_trace_jsonl_mode(path, RpcTraceMode::Full)
    }

    /// Construct a transport that writes the selected JSONL trace mode.
    pub fn with_trace_jsonl_mode(path: &Path, mode: RpcTraceMode) -> Result<Self> {
        Self::with_policy_and_trace(DestinationPolicy::PublicHttpsOrLoopback, path, mode)
    }

    /// Construct a transport with both an explicit destination policy and JSONL trace file.
    pub fn with_policy_and_trace(
        policy: DestinationPolicy,
        path: &Path,
        mode: RpcTraceMode,
    ) -> Result<Self> {
        let mut transport = Self::with_destination_policy(policy);
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            std::fs::create_dir_all(parent).map_err(|error| {
                Error::with_kind(
                    ErrorKind::Io,
                    format!("creating RPC trace directory {}: {error}", parent.display()),
                )
            })?;
        }
        let file = create_new(path).map_err(|error| {
            Error::with_kind(
                ErrorKind::Io,
                format!("opening RPC trace {}: {error}", path.display()),
            )
        })?;
        transport.trace = Some(Arc::new(Mutex::new(RpcTraceWriter {
            file,
            sequence: 0,
            mode,
        })));
        Ok(transport)
    }

    fn trace_rpc(
        &self,
        rpc: &str,
        method: &str,
        request: &Value,
        response: Option<&Value>,
        http_status: Option<u16>,
        error: Option<&str>,
    ) {
        let Some(trace) = &self.trace else {
            return;
        };
        let Ok(mut trace) = trace.lock() else {
            return;
        };
        trace.sequence += 1;
        let safe_rpc = redact_rpc_url(rpc);
        let mut event = json!({
            "schema": "octra-sqlite.rpc-trace.v1",
            "mode": trace_mode_name(trace.mode),
            "sequence": trace.sequence,
            "timestamp_ms": unix_timestamp_ms(),
            "rpc": safe_rpc,
            "method": method,
            "http_status": http_status,
            "ok": error.is_none(),
            "error": error,
        });
        match trace.mode {
            RpcTraceMode::Full => {
                event["request"] = request.clone();
                event["response"] = response.cloned().unwrap_or(Value::Null);
                event["request_meta"] = trace_value_meta(request);
                event["response_meta"] = trace_optional_value_meta(response);
            }
            RpcTraceMode::Summary => {
                let request_meta = trace_value_meta(request);
                let response_meta = trace_optional_value_meta(response);
                event["request_bytes"] = request_meta["bytes"].clone();
                event["request_sha256"] = request_meta["sha256"].clone();
                event["response_bytes"] = response_meta["bytes"].clone();
                event["response_sha256"] = response_meta["sha256"].clone();
            }
            RpcTraceMode::RequestOnly => {
                event["request"] = request.clone();
                event["response_meta"] = trace_optional_value_meta(response);
            }
            RpcTraceMode::ResponseMeta => {
                event["request_meta"] = trace_value_meta(request);
                event["response_meta"] = trace_optional_value_meta(response);
            }
        }
        if serde_json::to_writer(&mut trace.file, &event).is_err() {
            return;
        }
        let _ = trace.file.write_all(b"\n");
    }
}

#[cfg(feature = "http")]
impl Transport for HttpTransport {
    fn call(&self, rpc: &str, method: &str, params: Value) -> Result<Value> {
        validate_rpc_url(self.policy, rpc)?;
        let body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params,
        });
        let body_bytes = serde_json::to_vec(&body).map_err(|error| {
            Error::with_kind(
                ErrorKind::Decode,
                format!("encoding {method} request JSON: {error}"),
            )
        })?;
        let is_submit = method == "octra_submit";
        let retryable = is_retryable_read_method(method);
        let max_attempts = if retryable { MAX_RPC_ATTEMPTS } else { 1 };
        let agent = if is_submit {
            &self.submit_agent
        } else {
            &self.read_agent
        };
        let response_cap = max_response_bytes_for_method(method);

        for attempt in 1..=max_attempts {
            let mut request = agent
                .post(rpc)
                .header("content-type", "application/json")
                .header("accept-encoding", "identity")
                .header("accept", "application/json");
            if is_submit {
                request = request.header("connection", "close");
            }
            let mut response = match request.send(&body_bytes) {
                Ok(response) => response,
                Err(error) => {
                    let message = format!("calling {method}: {error}");
                    self.trace_rpc(rpc, method, &body, None, None, Some(&message));
                    if should_retry_transport(attempt, retryable) {
                        sleep_before_retry(attempt, None);
                        continue;
                    }
                    return Err(Error::with_kind(ErrorKind::Transport, message));
                }
            };
            let status = response.status();
            let status_code = status.as_u16();
            if (300..400).contains(&status_code) {
                let message = format!(
                    "{method} received HTTP redirect {status}; redirects are refused by transport policy"
                );
                self.trace_rpc(rpc, method, &body, None, Some(status_code), Some(&message));
                return Err(Error::with_kind(ErrorKind::Transport, message));
            }
            if let Some(encoding) = response.headers().get("content-encoding") {
                let value = encoding.to_str().unwrap_or("<non-utf8>").trim();
                if !value.is_empty() && !value.eq_ignore_ascii_case("identity") {
                    let message = format!(
                        "{method} returned unexpected Content-Encoding '{value}'; only identity is accepted"
                    );
                    self.trace_rpc(rpc, method, &body, None, Some(status_code), Some(&message));
                    return Err(Error::with_kind(ErrorKind::Transport, message));
                }
            }
            let retry_after = response
                .headers()
                .get("retry-after")
                .and_then(|value| value.to_str().ok())
                .and_then(parse_retry_after);
            let text = match response
                .body_mut()
                .with_config()
                .limit(response_cap)
                .read_to_string()
            {
                Ok(text) => text,
                Err(error) => {
                    let message = format!("reading {method} response body: {error}");
                    self.trace_rpc(rpc, method, &body, None, Some(status_code), Some(&message));
                    if should_retry_http(attempt, retryable, status_code) {
                        sleep_before_retry(attempt, retry_after);
                        continue;
                    }
                    return Err(Error::with_kind(ErrorKind::Transport, message));
                }
            };
            let payload: Value = match serde_json::from_str(&text) {
                Ok(payload) => payload,
                Err(error) => {
                    let message = format!(
                        "decoding {method} non-JSON response from HTTP {status}: {error}; body: {}",
                        preview_text(&text, 512)
                    );
                    self.trace_rpc(rpc, method, &body, None, Some(status_code), Some(&message));
                    if should_retry_http(attempt, retryable, status_code)
                        || should_retry_non_json(attempt, retryable, &text)
                    {
                        sleep_before_retry(attempt, retry_after);
                        continue;
                    }
                    let code = if status_code == 429 {
                        "rpc_rate_limited"
                    } else {
                        "rpc_non_json"
                    };
                    return Err(Error::with_code(ErrorKind::Decode, code, message));
                }
            };
            if !status.is_success() {
                let message = format!(
                    "{method} failed with HTTP {status}: {}",
                    preview_value(&payload, 1024)
                );
                self.trace_rpc(
                    rpc,
                    method,
                    &body,
                    Some(&payload),
                    Some(status_code),
                    Some(&message),
                );
                if should_retry_http(attempt, retryable, status_code) {
                    sleep_before_retry(attempt, retry_after);
                    continue;
                }
                if status_code == 429 {
                    return Err(Error::with_code(
                        ErrorKind::Transport,
                        "rpc_rate_limited",
                        message,
                    ));
                }
                return Err(Error::with_kind(ErrorKind::Transport, message));
            }
            if let Some(error) = payload.get("error") {
                let message = format!("{method} failed: {}", preview_value(error, 1024));
                self.trace_rpc(
                    rpc,
                    method,
                    &body,
                    Some(&payload),
                    Some(status_code),
                    Some(&message),
                );
                if should_retry_rpc_error(attempt, retryable, method, error) {
                    sleep_before_retry(attempt, retry_after);
                    continue;
                }
                if rpc_error_is_rate_limited(error) {
                    return Err(Error::with_code(
                        ErrorKind::Rpc,
                        "rpc_rate_limited",
                        message,
                    ));
                }
                if let Some(code) = rpc_error_source_code(error) {
                    return Err(Error::with_code(ErrorKind::Rpc, code, message));
                }
                return Err(Error::with_kind(ErrorKind::Rpc, message));
            }
            self.trace_rpc(rpc, method, &body, Some(&payload), Some(status_code), None);
            return Ok(match payload {
                Value::Object(mut obj) => obj.remove("result").unwrap_or(Value::Null),
                _ => Value::Null,
            });
        }
        Err(Error::with_kind(
            ErrorKind::Transport,
            format!("{method} failed after retry attempts"),
        ))
    }
}

#[cfg(feature = "http")]
pub(crate) fn redact_rpc_url(rpc: &str) -> String {
    let Ok(uri) = rpc.parse::<ureq::http::Uri>() else {
        return "<invalid-rpc-url>".to_string();
    };
    let scheme = uri.scheme_str().unwrap_or("unknown");
    let Some(host) = uri.host() else {
        return format!("{scheme}://<missing-host>");
    };
    match uri.port_u16() {
        Some(port) => format!("{scheme}://{host}:{port}"),
        None => format!("{scheme}://{host}"),
    }
}

#[cfg(feature = "http")]
fn validate_rpc_url(policy: DestinationPolicy, rpc: &str) -> Result<()> {
    let safe_rpc = redact_rpc_url(rpc);
    let uri: ureq::http::Uri = rpc.parse().map_err(|error| {
        Error::with_kind(
            ErrorKind::Config,
            format!("invalid RPC URL '{safe_rpc}': {error}"),
        )
    })?;
    let scheme = uri.scheme_str().unwrap_or_default();
    let host = uri.host().ok_or_else(|| {
        Error::with_kind(
            ErrorKind::Config,
            format!("RPC URL '{safe_rpc}' is missing a host"),
        )
    })?;
    if !matches!(scheme, "https" | "http") {
        return Err(Error::with_kind(
            ErrorKind::Config,
            format!("RPC URL '{safe_rpc}' must use https or http scheme"),
        ));
    }
    match policy {
        DestinationPolicy::PublicHttpsOnly => {
            if scheme != "https" {
                return Err(Error::with_kind(
                    ErrorKind::Transport,
                    format!("RPC URL '{safe_rpc}' rejected: HTTPS is required"),
                ));
            }
            if is_loopback_host_name(host) {
                return Err(Error::with_kind(
                    ErrorKind::Transport,
                    format!(
                        "RPC URL '{safe_rpc}' rejected: loopback host disallowed by PublicHttpsOnly"
                    ),
                ));
            }
        }
        DestinationPolicy::PublicHttpsOrLoopback => {
            if scheme == "http" && !is_loopback_host_name(host) {
                return Err(Error::with_kind(
                    ErrorKind::Transport,
                    format!(
                        "RPC URL '{safe_rpc}' rejected: plaintext http:// is allowed only for loopback hosts (use https://)"
                    ),
                ));
            }
        }
        DestinationPolicy::AllowPrivateAndHttp => {}
    }
    if let Ok(ip) = host.trim_matches(['[', ']']).parse::<IpAddr>() {
        let addr = SocketAddr::new(ip, uri.port_u16().unwrap_or(443));
        if !destination_addr_allowed(policy, scheme, host, addr) {
            return Err(Error::with_kind(
                ErrorKind::Transport,
                format!("RPC URL '{safe_rpc}' destination IP {ip} is blocked by transport policy"),
            ));
        }
    }
    Ok(())
}

#[cfg(feature = "http")]
fn is_loopback_host_name(host: &str) -> bool {
    let clean = host.trim_matches(['[', ']']);
    clean.eq_ignore_ascii_case("localhost")
        || clean
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

#[cfg(feature = "http")]
fn destination_addr_allowed(
    policy: DestinationPolicy,
    scheme: &str,
    host: &str,
    addr: SocketAddr,
) -> bool {
    match policy {
        DestinationPolicy::AllowPrivateAndHttp => true,
        DestinationPolicy::PublicHttpsOnly => scheme == "https" && is_public_ip(addr.ip()),
        DestinationPolicy::PublicHttpsOrLoopback => {
            if is_loopback_host_name(host) {
                addr.ip().is_loopback()
            } else {
                scheme == "https" && is_public_ip(addr.ip())
            }
        }
    }
}

#[cfg(feature = "http")]
pub(crate) fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_ipv4(v4),
        IpAddr::V6(v6) => is_public_ipv6(v6),
    }
}

#[cfg(feature = "http")]
fn is_public_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _d] = ip.octets();
    !(a == 0
        || a == 10
        || (a == 100 && (64..=127).contains(&b))
        || a == 127
        || (a == 169 && b == 254)
        || (a == 172 && (16..=31).contains(&b))
        || (a == 192 && b == 0 && (c == 0 || c == 2))
        || (a == 192 && b == 168)
        || (a == 198 && (b == 18 || b == 19))
        || (a == 198 && b == 51 && c == 100)
        || (a == 203 && b == 0 && c == 113)
        || a >= 224)
}

#[cfg(feature = "http")]
fn is_public_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_public_ipv4(v4);
    }
    let segs = ip.segments();
    if segs[0..6] == [0, 0, 0, 0, 0, 0]
        || ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || (segs[0] & 0xfe00) == 0xfc00
        || (segs[0] & 0xffc0) == 0xfe80
        || (segs[0] & 0xffc0) == 0xfec0
        || (segs[0] == 0x2001 && segs[1] == 0x0db8)
        || (segs[0] == 0x0064 && segs[1] == 0xff9b)
        || (segs[0] == 0x0100 && segs[1] == 0 && segs[2] == 0 && segs[3] == 0)
    {
        return false;
    }
    (segs[0] & 0xe000) == 0x2000
}

#[cfg(feature = "http")]
fn is_retryable_read_method(method: &str) -> bool {
    matches!(
        method,
        "octra_runtimeVersion"
            | "octra_recommendedFee"
            | "octra_balance"
            | "octra_circleInfo"
            | "octra_circleProgramInfo"
            | "octra_circleProgramInfoAuth"
            | "octra_circleProgram"
            | "octra_circleProgramAuth"
            | "octra_circleView"
            | "octra_circleViewAuth"
            | "contract_receipt"
            | "octra_transaction"
            | "octra_transactionsByAddress"
    )
}

#[cfg(feature = "http")]
fn max_response_bytes_for_method(method: &str) -> u64 {
    match method {
        "octra_circleProgram"
        | "octra_circleProgramAuth"
        | "octra_circleView"
        | "octra_circleViewAuth"
        | "octra_transactionsByAddress"
        | "octra_transaction" => LARGE_RESPONSE_MAX_BYTES,
        _ => SMALL_RESPONSE_MAX_BYTES,
    }
}

#[cfg(feature = "http")]
fn should_retry_transport(attempt: usize, retryable: bool) -> bool {
    retryable && attempt < MAX_RPC_ATTEMPTS
}

#[cfg(feature = "http")]
fn should_retry_http(attempt: usize, retryable: bool, status_code: u16) -> bool {
    should_retry_transport(attempt, retryable)
        && matches!(status_code, 408 | 425 | 429 | 500 | 502 | 503 | 504)
}

#[cfg(feature = "http")]
fn should_retry_non_json(attempt: usize, retryable: bool, text: &str) -> bool {
    let first = text.trim_start().chars().next();
    should_retry_transport(attempt, retryable) && matches!(first, Some('<' | '\u{feff}'))
}

#[cfg(feature = "http")]
fn should_retry_rpc_error(attempt: usize, retryable: bool, method: &str, error: &Value) -> bool {
    should_retry_transport(attempt, retryable)
        && (rpc_error_is_rate_limited(error) || rpc_error_is_transient_read(method, error))
}

#[cfg(feature = "http")]
fn is_circle_view_method(method: &str) -> bool {
    matches!(method, "octra_circleView" | "octra_circleViewAuth")
}

#[cfg(feature = "http")]
fn rpc_error_is_transient_read(method: &str, error: &Value) -> bool {
    let code = error.get("code").and_then(Value::as_i64);
    let raw = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let is_timeout = raw.contains("time limit") || raw.contains("timeout");
    let view_busy = code == Some(-32005)
        && is_circle_view_method(method)
        && !is_timeout
        && (raw == "program view busy"
            || raw == "circle view busy"
            || raw.starts_with("program view busy:")
            || raw.starts_with("circle view busy:"));
    code == Some(-32012)
        || code == Some(107)
        || view_busy
        || raw.contains("committed state changed during read")
        || raw.contains("reader is busy; retry")
}

#[cfg(feature = "http")]
fn rpc_error_is_rate_limited(error: &Value) -> bool {
    let code = error.get("code").and_then(Value::as_i64);
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    matches!(code, Some(429) | Some(-32029))
        || message.contains("too many requests")
        || message.contains("rate limit")
        || message.contains("temporarily unavailable")
}

#[cfg(feature = "http")]
fn rpc_error_source_code(error: &Value) -> Option<&'static str> {
    match error.get("code").and_then(Value::as_i64) {
        Some(112) => return Some("rpc_not_found"),
        Some(-32601) => return Some("rpc_method_not_found"),
        _ => {}
    }
    match error.get("code").and_then(Value::as_str) {
        Some("storage_uninitialized") => return Some("storage_uninitialized"),
        Some("auth_uninitialized") => return Some("auth_uninitialized"),
        Some("-32601" | "method_not_found" | "rpc_method_not_found") => {
            return Some("rpc_method_not_found");
        }
        _ => {}
    }
    let message = error
        .as_str()
        .or_else(|| error.get("message").and_then(Value::as_str))?
        .to_ascii_lowercase();
    if message.contains("missing storage cache") || message.contains("storage_uninitialized") {
        Some("storage_uninitialized")
    } else if message.contains("auth_uninitialized") {
        Some("auth_uninitialized")
    } else {
        None
    }
}

#[cfg(feature = "http")]
fn parse_retry_after(value: &str) -> Option<Duration> {
    let seconds = value.trim().parse::<u64>().ok()?;
    Some(Duration::from_secs(seconds.min(30)))
}

#[cfg(feature = "http")]
fn sleep_before_retry(attempt: usize, retry_after: Option<Duration>) {
    std::thread::sleep(retry_after.unwrap_or_else(|| {
        let millis = 500_u64.saturating_mul(2_u64.saturating_pow((attempt - 1) as u32));
        Duration::from_millis(millis.min(5_000))
    }));
}

#[cfg(feature = "http")]
fn preview_value(value: &Value, limit: usize) -> String {
    preview_text(
        &serde_json::to_string(value).unwrap_or_else(|_| value.to_string()),
        limit,
    )
}

#[cfg(feature = "http")]
fn preview_text(text: &str, limit: usize) -> String {
    let compact = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.len() <= limit {
        compact
    } else {
        format!(
            "{}...<truncated {} bytes>",
            truncate_to_char_boundary(&compact, limit),
            compact.len()
        )
    }
}

#[cfg(feature = "http")]
fn truncate_to_char_boundary(text: &str, limit: usize) -> &str {
    if text.len() <= limit {
        return text;
    }
    let mut end = 0usize;
    for (index, _) in text.char_indices() {
        if index > limit {
            break;
        }
        end = index;
    }
    &text[..end]
}

#[cfg(feature = "http")]
fn unix_timestamp_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

#[cfg(feature = "http")]
fn trace_mode_name(mode: RpcTraceMode) -> &'static str {
    match mode {
        RpcTraceMode::Full => "full",
        RpcTraceMode::Summary => "summary",
        RpcTraceMode::RequestOnly => "request_only",
        RpcTraceMode::ResponseMeta => "response_meta",
    }
}

#[cfg(feature = "http")]
fn trace_optional_value_meta(value: Option<&Value>) -> Value {
    match value {
        Some(value) => trace_value_meta(value),
        None => json!({
            "bytes": null,
            "sha256": null,
        }),
    }
}

#[cfg(feature = "http")]
fn trace_value_meta(value: &Value) -> Value {
    let bytes = serde_json::to_vec(value).unwrap_or_default();
    json!({
        "bytes": bytes.len(),
        "sha256": sha256_hex(&bytes),
    })
}

#[cfg(all(test, feature = "http"))]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::{BufRead, BufReader, Read};
    use std::net::TcpListener;

    fn spawn_one_shot_http_server(raw_response: String) -> (String, std::thread::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut headers = String::new();
            let mut content_len = 0usize;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" || line.is_empty() {
                    break;
                }
                if let Some((k, v)) = line.split_once(':')
                    && k.trim().eq_ignore_ascii_case("content-length")
                {
                    content_len = v.trim().parse().unwrap_or(0);
                }
                headers.push_str(&line);
            }
            let mut body = vec![0u8; content_len];
            let _ = reader.read_exact(&mut body);
            stream.write_all(raw_response.as_bytes()).unwrap();
            headers
        });
        (format!("http://{addr}/rpc"), handle)
    }

    #[test]
    fn http_transport_sends_identity_and_rejects_compressed_or_redirect_responses() {
        let ok_body = r#"{"jsonrpc":"2.0","id":1,"result":{"ok":true}}"#;
        let (url, handle) = spawn_one_shot_http_server(format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            ok_body.len(),
            ok_body
        ));
        let transport = HttpTransport::new();
        assert_eq!(
            transport.call(&url, "octra_runtimeVersion", json!([])).unwrap(),
            json!({"ok": true})
        );
        let req_headers = handle.join().unwrap().to_ascii_lowercase();
        assert!(req_headers.contains("accept-encoding: identity"));

        // Unexpected Content-Encoding: gzip must be rejected fail-closed.
        let (url, _h) = spawn_one_shot_http_server(format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            ok_body.len(),
            ok_body
        ));
        let err = transport.call(&url, "octra_submit", json!([])).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Transport);
        assert!(err.to_string().contains("Content-Encoding"));

        // Redirects must be rejected fail-closed.
        let (url, _h) = spawn_one_shot_http_server(
            "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1/other\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
        );
        let err = transport.call(&url, "octra_submit", json!([])).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Transport);
        assert!(err.to_string().contains("redirect"));
    }

    #[test]
    fn destination_policy_blocks_non_loopback_http_and_private_ssrf_ips() {
        assert!(validate_rpc_url(DestinationPolicy::PublicHttpsOrLoopback, "https://octra.network/rpc").is_ok());
        assert!(validate_rpc_url(DestinationPolicy::PublicHttpsOrLoopback, "http://127.0.0.1:8080/rpc").is_ok());
        assert!(validate_rpc_url(DestinationPolicy::PublicHttpsOrLoopback, "http://octra.network/rpc").is_err());
        assert!(validate_rpc_url(DestinationPolicy::PublicHttpsOrLoopback, "https://169.254.169.254/rpc").is_err());
        assert!(validate_rpc_url(DestinationPolicy::PublicHttpsOrLoopback, "https://10.0.0.1/rpc").is_err());
        assert!(validate_rpc_url(DestinationPolicy::PublicHttpsOnly, "http://127.0.0.1:8080/rpc").is_err());
        assert!(validate_rpc_url(DestinationPolicy::AllowPrivateAndHttp, "http://10.0.0.1:8080/rpc").is_ok());
        assert!(!destination_addr_allowed(
            DestinationPolicy::PublicHttpsOrLoopback,
            "https",
            "octra.network",
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)), 443),
        ));
        assert!(!destination_addr_allowed(
            DestinationPolicy::PublicHttpsOrLoopback,
            "https",
            "octra.network",
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 443),
        ));
    }

    #[test]
    fn positive_retry_allowlist_never_retries_submit_or_unknown_methods() {
        assert!(is_retryable_read_method("octra_circleView"));
        assert!(is_retryable_read_method("octra_circleProgramAuth"));
        assert!(is_retryable_read_method("octra_runtimeVersion"));
        assert!(is_retryable_read_method("octra_recommendedFee"));
        assert!(!is_retryable_read_method("octra_submit"));
        assert!(!is_retryable_read_method("octra_unknownWriteMethod"));
        assert!(should_retry_rpc_error(
            1,
            true,
            "octra_circleView",
            &json!({"code": -32012, "message": "committed state changed during read; retry"})
        ));
    }

    #[test]
    fn rpc_error_source_codes_are_parsed_at_the_transport_boundary() {
        assert_eq!(
            rpc_error_source_code(&json!({"message": "missing storage cache: octABC:0000"})),
            Some("storage_uninitialized")
        );
        assert_eq!(
            rpc_error_source_code(&json!("auth_uninitialized: auth_info is unavailable")),
            Some("auth_uninitialized")
        );
        assert_eq!(
            rpc_error_source_code(&json!({"code": "storage_uninitialized"})),
            Some("storage_uninitialized")
        );
        assert_eq!(rpc_error_source_code(&json!({"message": "other"})), None);
    }

    #[test]
    fn not_found_is_classified_by_upstream_code_not_incidental_text() {
        for resource in ["receipt", "transaction"] {
            assert_eq!(
                rpc_error_source_code(&json!({
                    "code": 112,
                    "message": "not found",
                    "data": format!("{resource} not found")
                })),
                Some("rpc_not_found")
            );
        }
        for error in [
            json!({"code": 111, "message": "receipt not found"}),
            json!({"message": "transaction not found"}),
            json!({"code": 401, "message": "unauthorized"}),
        ] {
            assert_eq!(rpc_error_source_code(&error), None);
        }
    }

    #[test]
    fn trace_writer_records_json_rpc_request_and_response() {
        let path = std::env::temp_dir().join(format!(
            "octra-sqlite-rpc-trace-{}.jsonl",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let transport = HttpTransport::with_trace_jsonl(&path).unwrap();
        let request = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "octra_circleViewAuth",
            "params": ["octCircle"]
        });
        let response = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": "ok"
        });

        transport.trace_rpc(
            "https://devnet.octrascan.io/rpc",
            "octra_circleViewAuth",
            &request,
            Some(&response),
            Some(200),
            None,
        );

        let text = std::fs::read_to_string(&path).unwrap();
        let event: Value = serde_json::from_str(text.trim()).unwrap();
        assert_eq!(event["schema"], "octra-sqlite.rpc-trace.v1");
        assert_eq!(event["mode"], "full");
        assert_eq!(event["sequence"], 1);
        assert_eq!(event["method"], "octra_circleViewAuth");
        assert_eq!(event["request"], request);
        assert_eq!(event["response"], response);
        assert_eq!(
            event["request_meta"]["bytes"],
            serde_json::to_vec(&request).unwrap().len()
        );
        assert_eq!(event["request_meta"]["sha256"].as_str().unwrap().len(), 64);
        assert!(event["error"].is_null());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn trace_writer_summary_omits_rpc_bodies() {
        let path = std::env::temp_dir().join(format!(
            "octra-sqlite-rpc-trace-summary-{}.jsonl",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let transport = HttpTransport::with_trace_jsonl_mode(&path, RpcTraceMode::Summary).unwrap();
        transport.trace_rpc(
            "https://devnet.octrascan.io/rpc",
            "octra_circleViewAuth",
            &json!({"params": ["select * from artist;"]}),
            Some(&json!({"result": {"rows": [[1]]}})),
            Some(200),
            None,
        );

        let text = std::fs::read_to_string(&path).unwrap();
        let event: Value = serde_json::from_str(text.trim()).unwrap();
        assert_eq!(event["mode"], "summary");
        assert!(event.get("request").is_none());
        assert!(event.get("response").is_none());
        assert!(event["request_bytes"].as_u64().unwrap() > 0);
        assert_eq!(event["request_sha256"].as_str().unwrap().len(), 64);
        assert!(event["response_bytes"].as_u64().unwrap() > 0);
        assert_eq!(event["response_sha256"].as_str().unwrap().len(), 64);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn trace_writer_is_best_effort_after_open() {
        let path = std::env::temp_dir().join(format!(
            "octra-sqlite-rpc-trace-poison-{}.jsonl",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let transport = HttpTransport::with_trace_jsonl(&path).unwrap();
        let trace = transport.trace.as_ref().unwrap().clone();
        let _ = std::thread::spawn(move || {
            let _guard = trace.lock().unwrap();
            panic!("poison trace lock");
        })
        .join();

        transport.trace_rpc(
            "https://devnet.octrascan.io/rpc",
            "octra_circleViewAuth",
            &json!({"params": []}),
            None,
            None,
            Some("real rpc error"),
        );

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn trace_writer_refuses_to_replace_an_existing_file() {
        let path = std::env::temp_dir().join(format!(
            "octra-sqlite-rpc-trace-existing-{}.jsonl",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        std::fs::write(&path, "keep\n").unwrap();
        assert!(HttpTransport::with_trace_jsonl(&path).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "keep\n");
        let _ = std::fs::remove_file(path);
    }

    #[cfg(unix)]
    #[test]
    fn trace_writer_creates_private_files() {
        use std::os::unix::fs::PermissionsExt;
        let path = std::env::temp_dir().join(format!(
            "octra-sqlite-rpc-trace-private-{}.jsonl",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let _transport = HttpTransport::with_trace_jsonl(&path).unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn retry_policy_is_mainnet_safe() {
        assert!(should_retry_http(1, true, 429));
        assert!(should_retry_http(1, true, 503));
        assert!(!should_retry_http(MAX_RPC_ATTEMPTS, true, 429));
        assert!(!should_retry_http(1, false, 429));
        assert!(should_retry_rpc_error(
            1,
            true,
            "octra_circleView",
            &json!({"code":429,"message":"Too Many Requests"})
        ));
        assert!(should_retry_rpc_error(
            1,
            true,
            "octra_circleView",
            &json!({"message":"temporarily unavailable"})
        ));
        assert!(!should_retry_rpc_error(
            1,
            true,
            "octra_circleView",
            &json!({"code":-32000,"message":"wasm export returned 1"})
        ));
        // Narrow -32005 retry: retry transient busy views ONLY on view RPCs, never timeouts,
        // compound busy+timeout diagnostics, non-view methods, or submits.
        assert!(should_retry_rpc_error(
            1,
            true,
            "octra_circleView",
            &json!({"code":-32005,"message":"Program view busy"})
        ));
        assert!(should_retry_rpc_error(
            1,
            true,
            "octra_circleViewAuth",
            &json!({"code":-32005,"message":"circle view busy"})
        ));
        assert!(!should_retry_rpc_error(
            1,
            true,
            "octra_circleView",
            &json!({"code":-32005,"message":"circle view time limit exceeded"})
        ));
        assert!(!should_retry_rpc_error(
            1,
            true,
            "octra_circleView",
            &json!({"code":-32005,"message":"Program view busy: execution time limit exceeded"})
        ));
        assert!(!should_retry_rpc_error(
            1,
            true,
            "octra_balance",
            &json!({"code":-32005,"message":"Program view busy"})
        ));
        assert!(!should_retry_rpc_error(
            1,
            false,
            "octra_circleView",
            &json!({"code":-32005,"message":"Program view busy"})
        ));
        assert!(!is_retryable_read_method("octra_submit"));
    }

    #[test]
    fn response_previews_are_compact_and_utf8_safe() {
        let text = "αβγδε ζηθικ λμνξο";
        let preview = preview_text(text, 7);
        assert!(preview.contains("<truncated"));
        assert!(preview.is_char_boundary(preview.len()));
        assert!(preview_text("<html> too many requests </html>", 512).contains("<html>"));
        assert!(should_retry_non_json(1, true, "  <html>429</html>"));
    }

    #[test]
    fn redact_rpc_url_strips_userinfo_path_and_query_tokens() {
        assert_eq!(
            redact_rpc_url("https://user:secret@rpc.octra.org:8443/v1/key-abc?api_key=xyz"),
            "https://rpc.octra.org:8443"
        );
        assert_eq!(
            redact_rpc_url("https://rpc.octra.org/secret-token-path"),
            "https://rpc.octra.org"
        );
        assert_eq!(
            redact_rpc_url("http://127.0.0.1:8080/rpc?token=123"),
            "http://127.0.0.1:8080"
        );
        let err = validate_rpc_url(
            DestinationPolicy::PublicHttpsOnly,
            "http://rpc.octra.org/secret-api-token?k=999",
        )
        .unwrap_err();
        assert!(!err.to_string().contains("secret-api-token"));
        assert!(!err.to_string().contains("999"));
    }
}
