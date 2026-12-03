use std::net::{IpAddr, SocketAddr};
use std::str::FromStr;

use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::header::{HOST, HeaderMap, HeaderValue};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode, Uri};
use hyper_util::client::legacy::Client;
use hyper_util::rt::{TokioExecutor, TokioIo};
use std::error::Error;
use tokio::net::TcpListener;
use tracing::{error, info};
use tracing_subscriber::fmt;

type BoxError = Box<dyn Error + Send + Sync>;
type ProxyBody = BoxBody<Bytes, BoxError>;

const BACKEND_AUTHORITY: &str = "127.0.0.1:8000";
const MAX_BODY_SIZE: usize = 1024 * 1024;

const TRUSTED_PROXIES: &[IpAddr] = &[
    IpAddr::V4(std::net::Ipv4Addr::new(127, 0, 0, 1)),
    IpAddr::V6(std::net::Ipv6Addr::new(0, 0, 0, 0, 0, 0, 0, 1)),
];

fn build_error_response(status: StatusCode, message: &'static str) -> Response<ProxyBody> {
    Response::builder()
        .status(status)
        .body(
            Full::new(Bytes::from(message))
                .map_err(|never| match never {})
                .boxed(),
        )
        .unwrap()
}

fn extract_client_ip(remote_ip: IpAddr, headers: &HeaderMap, trusted_proxies: &[IpAddr]) -> IpAddr {
    if !trusted_proxies.contains(&remote_ip) {
        return remote_ip;
    }

    if let Some(xff_str) = headers.get("x-forwarded-for").and_then(|h| h.to_str().ok()) {
        for ip_str in xff_str.rsplit(',') {
            if let Ok(parsed_ip) = IpAddr::from_str(ip_str.trim())
                && !trusted_proxies.contains(&parsed_ip)
            {
                return parsed_ip;
            }
        }
    }
    remote_ip
}

async fn read_body_with_limit<B>(body: B, max_size: usize) -> Result<Bytes, StatusCode>
where
    B: hyper::body::Body<Data = Bytes>,
    B::Error: Into<BoxError>,
{
    let limited_body = http_body_util::Limited::new(body, max_size);

    match limited_body.collect().await {
        Ok(collected) => Ok(collected.to_bytes()),
        Err(err) => {
            if err
                .downcast_ref::<http_body_util::LengthLimitError>()
                .is_some()
            {
                error!(max_size = max_size, "Request payload exceeded size limit");
                Err(StatusCode::PAYLOAD_TOO_LARGE)
            } else {
                error!(error = ?err, "Failed to read request body");
                Err(StatusCode::BAD_REQUEST)
            }
        }
    }
}

async fn proxy_handler(
    client: Client<hyper_util::client::legacy::connect::HttpConnector, ProxyBody>,
    remote_addr: SocketAddr,
    req: Request<Incoming>,
) -> Result<Response<ProxyBody>, hyper::Error> {
    let start = std::time::Instant::now();
    let method = req.method().clone();
    let path = req.uri().path().to_string();

    let client_ip = extract_client_ip(remote_addr.ip(), req.headers(), TRUSTED_PROXIES);

    let path_and_query = req
        .uri()
        .path_and_query()
        .map(|x| x.as_str())
        .unwrap_or("/")
        .to_string();

    let (mut parts, body) = req.into_parts();

    // http://127.0.0.1:8000/api/users?id=1
    let response = match read_body_with_limit(body, MAX_BODY_SIZE).await {
        Ok(body_bytes) => {
            let proxy_req_body = Full::new(body_bytes)
                .map_err(|never| match never {})
                .boxed();

            let xff_value = client_ip.to_string();
            parts.headers.insert(
                "x-forwarded-for",
                HeaderValue::from_str(&xff_value).unwrap_or_else(|_| HeaderValue::from_static("")),
            );

            let mut req = Request::from_parts(parts, proxy_req_body);

            match format!("http://{}{}", BACKEND_AUTHORITY, path_and_query).parse::<Uri>() {
                Ok(backend_uri) => {
                    *req.uri_mut() = backend_uri;
                    req.headers_mut()
                        .insert(HOST, HeaderValue::from_static(BACKEND_AUTHORITY));

                    match client.request(req).await {
                        Ok(res) => {
                            let (parts, body) = res.into_parts();
                            let boxed_body = body.map_err(|e| Box::new(e) as BoxError).boxed();
                            Response::from_parts(parts, boxed_body)
                        }
                        Err(err) => {
                            error!(error = ?err, "Failed to connect to backend server");
                            build_error_response(StatusCode::BAD_GATEWAY, "Bad Gateway")
                        }
                    }
                }
                Err(err) => {
                    error!(error = ?err, "Invalid URI constructed");
                    build_error_response(StatusCode::BAD_REQUEST, "Bad Request")
                }
            }
        }
        Err(StatusCode::PAYLOAD_TOO_LARGE) => {
            build_error_response(StatusCode::PAYLOAD_TOO_LARGE, "Payload Too Large")
        }
        Err(_) => build_error_response(StatusCode::BAD_REQUEST, "Bad Request"),
    };

    info!(
        method = %method,
        path = %path,
        client_ip = %client_ip,
        status = response.status().as_u16(),
        latency_ms = start.elapsed().as_millis(),
        "Handled request"
    );

    Ok(response)
}

#[tokio::main]
async fn main() -> Result<(), BoxError> {
    fmt().json().init();

    let client: Client<hyper_util::client::legacy::connect::HttpConnector, ProxyBody> =
        Client::builder(TokioExecutor::new()).build_http();

    let addr = SocketAddr::from(([127, 0, 0, 1], 8080));
    let listener = TcpListener::bind(addr).await?;

    info!(address = %addr, "Reverse Proxy Listening on HTTP");

    loop {
        let (stream, remote_addr) = listener.accept().await?;
        let io = TokioIo::new(stream);

        let client = client.clone();

        tokio::spawn(async move {
            if let Err(err) = http1::Builder::new()
                .serve_connection(
                    io,
                    service_fn(move |req| {
                        let client = client.clone();
                        async move { proxy_handler(client, remote_addr, req).await }
                    }),
                )
                .await
            {
                error!(error = ?err, "Error serving connection");
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_read_body_within_limit() {
        let data = Bytes::from("1234567890");
        let body = Full::new(data.clone());

        let result = read_body_with_limit(body, 10).await;
        assert_eq!(result, Ok(data));
    }

    #[tokio::test]
    async fn test_read_body_exceeds_limit() {
        let data = Bytes::from("12345678901");
        let body = Full::new(data);

        let result = read_body_with_limit(body, 10).await;
        assert_eq!(result, Err(StatusCode::PAYLOAD_TOO_LARGE));
    }

    #[tokio::test]
    async fn test_read_body_empty() {
        let data = Bytes::from("");
        let body = Full::new(data.clone());

        let result = read_body_with_limit(body, 10).await;
        assert_eq!(result, Ok(data));
    }

    #[test]
    fn test_extract_client_ip_untrusted() {
        let remote_ip = IpAddr::from_str("192.168.1.50").unwrap();
        let trusted_list = vec![IpAddr::from_str("127.0.0.1").unwrap()];

        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", HeaderValue::from_static("203.0.113.50"));

        let extracted = extract_client_ip(remote_ip, &headers, &trusted_list);
        assert_eq!(extracted, remote_ip);
    }

    #[test]
    fn test_extract_client_ip_trusted() {
        let remote_ip = IpAddr::from_str("127.0.0.1").unwrap();
        let trusted_list = vec![IpAddr::from_str("127.0.0.1").unwrap()];

        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", HeaderValue::from_static("203.0.113.50"));

        let extracted = extract_client_ip(remote_ip, &headers, &trusted_list);
        assert_eq!(extracted, IpAddr::from_str("203.0.113.50").unwrap());
    }

    #[test]
    fn test_extract_client_ip_trusted_spoof_resistant() {
        let remote_ip = IpAddr::from_str("127.0.0.1").unwrap();
        let trusted_list = vec![
            IpAddr::from_str("127.0.0.1").unwrap(),
            IpAddr::from_str("10.0.0.1").unwrap(),
        ];

        let mut headers = HeaderMap::new();
        // 1.1.1.1 はクライアントによる偽装、203.0.113.50 が真のクライアント、10.0.0.1 は信頼済み内部プロキシ
        headers.insert(
            "x-forwarded-for",
            HeaderValue::from_static("1.1.1.1, 203.0.113.50, 10.0.0.1"),
        );

        let extracted = extract_client_ip(remote_ip, &headers, &trusted_list);
        assert_eq!(extracted, IpAddr::from_str("203.0.113.50").unwrap());
    }

    #[test]
    fn test_extract_client_ip_trusted_no_header() {
        let remote_ip = IpAddr::from_str("127.0.0.1").unwrap();
        let trusted_list = vec![IpAddr::from_str("127.0.0.1").unwrap()];

        let headers = HeaderMap::new();

        let extracted = extract_client_ip(remote_ip, &headers, &trusted_list);
        assert_eq!(extracted, remote_ip);
    }
}
