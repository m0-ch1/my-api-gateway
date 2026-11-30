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

async fn proxy_handler(
    client: Client<hyper_util::client::legacy::connect::HttpConnector, ProxyBody>,
    mut req: Request<Incoming>,
) -> Result<Response<ProxyBody>, hyper::Error> {
    let start = std::time::Instant::now();
    let method = req.method().clone();
    let path = req.uri().path().to_string();

    let path_and_query = req
        .uri()
        .path_and_query()
        .map(|x| x.as_str())
        .unwrap_or("/");

    // http://127.0.0.1:8000/api/users?id=1
    let response = match format!("http://{}{}", BACKEND_AUTHORITY, path_and_query).parse::<Uri>() {
        Ok(backend_uri) => {
            *req.uri_mut() = backend_uri;
            req.headers_mut()
                .insert(HOST, HeaderValue::from_static(BACKEND_AUTHORITY));

            let req = req.map(|b| b.map_err(|e| Box::new(e) as BoxError).boxed());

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
