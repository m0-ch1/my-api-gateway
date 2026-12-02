use std::net::SocketAddr;

use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::header::{HOST, HeaderValue};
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
    req: Request<Incoming>,
) -> Result<Response<ProxyBody>, hyper::Error> {
    let start = std::time::Instant::now();
    let method = req.method().clone();
    let path = req.uri().path().to_string();

    let path_and_query = req
        .uri()
        .path_and_query()
        .map(|x| x.as_str())
        .unwrap_or("/")
        .to_string();

    let (parts, body) = req.into_parts();

    // http://127.0.0.1:8000/api/users?id=1
    let response = match read_body_with_limit(body, MAX_BODY_SIZE).await {
        Ok(body_bytes) => {
            let proxy_req_body = Full::new(body_bytes)
                .map_err(|never| match never {})
                .boxed();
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
        let (stream, _) = listener.accept().await?;
        let io = TokioIo::new(stream);

        let client = client.clone();

        tokio::spawn(async move {
            if let Err(err) = http1::Builder::new()
                .serve_connection(
                    io,
                    service_fn(move |req| {
                        let client = client.clone();
                        async move { proxy_handler(client, req).await }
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
}
