//! The guest relay has no credentials. The host reconstructs each HTTP request
//! from an exact route, a small set of headers and a bounded body.
use crate::{
    config::{disjoint, View},
    state::uid,
};
use anyhow::{ensure, Context, Result};
use bytes::Bytes;
use http_body_util::{combinators::UnsyncBoxBody, BodyExt, Full, Limited};
use hyper::{
    body::Incoming,
    header::{self, HeaderValue},
    server::conn::http1,
    service::service_fn,
    Method, Request, Response, StatusCode, Uri,
};
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::{
    client::legacy::{connect::HttpConnector, Client},
    rt::{TokioExecutor, TokioIo, TokioTimer},
};
use serde::{Deserialize, Serialize};
use std::{
    convert::Infallible,
    env, fs,
    io::Read,
    net::{Ipv4Addr, SocketAddr},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{
    net::{TcpListener, UnixListener, UnixStream},
    runtime::Runtime,
    sync::Semaphore,
    time::timeout,
};

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
enum Auth {
    #[default]
    Bearer,
    XApiKey,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Endpoint {
    pub port: u16,
    origin: String,
    paths: Vec<String>,
    #[serde(default)]
    pub key_env: Option<String>,
    #[serde(default)]
    key_file: Option<PathBuf>,
    #[serde(default)]
    auth: Auth,
    #[serde(default)]
    max_requests: Option<u64>,
}

impl Endpoint {
    pub fn validate(&self, view: &View, state: Option<&Path>, worker: bool) -> Result<()> {
        ensure!(
            !worker || self.key_env.is_none(),
            "batch jobs must use a protected key_file instead of key_env"
        );
        if let Some(file) = &self.key_file {
            ensure!(self.key_env.is_none(), "choose one of key_env and key_file");
            ensure!(
                file.is_absolute() && fs::canonicalize(file)? == *file,
                "key_file must be an absolute canonical path"
            );
            ensure!(
                state.is_none_or(|dir| disjoint(dir, file))
                    && !file.starts_with("/usr")
                    && !file.starts_with("/etc")
                    && !file.starts_with("/proc")
                    && view.all().all(|m| disjoint(&m.source, file)),
                "the API key file must stay outside every mount and state directory"
            );
            check_key(&file.symlink_metadata()?)?;
        }
        ensure!(self.port >= 1024, "choose a sandbox API port >= 1024");
        let url = self.origin.parse::<Uri>().context("invalid API origin")?;
        let authority = url.authority().context("missing API authority")?;
        ensure!(
            !authority.as_str().contains('@')
                && url.path() == "/"
                && url.query().is_none()
                && !self.origin.contains(['#', '?'])
                && !self.origin.ends_with('/'),
            "API origin must be a scheme and host[:port] only, without a trailing slash"
        );
        ensure!(
            url.scheme_str() == Some("https")
                || (url.scheme_str() == Some("http")
                    && matches!(url.host(), Some("127.0.0.1" | "[::1]"))),
            "API origin needs HTTPS or an HTTP loopback address"
        );
        ensure!(!self.paths.is_empty(), "at least one API route is required");
        for route in &self.paths {
            let (p, query) = route.split_once('?').unwrap_or((route, ""));
            ensure!(
                query
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"_-.=&".contains(&c))
                    && !route.ends_with('?'),
                "invalid literal query string"
            );
            ensure!(
                p.starts_with('/')
                    && p[1..].split('/').all(|seg| !seg.is_empty()
                        && seg != "."
                        && seg != ".."
                        && seg
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b))),
                "API routes must be exact paths without wildcards"
            );
        }
        Ok(())
    }
}

fn check_key(metadata: &fs::Metadata) -> Result<()> {
    ensure!(
        metadata.is_file()
            && metadata.uid() == uid()
            && metadata.mode() & 0o077 == 0
            && metadata.nlink() == 1
            && metadata.len() <= 16384,
        "use a regular API key file owned by you with mode 0600 or 0400 and no other links"
    );
    Ok(())
}

pub fn filename(port: u16) -> String {
    format!("api-{port}.sock")
}
pub fn socket(port: u16) -> PathBuf {
    Path::new("/run/hpcbox").join(filename(port))
}

pub fn runtime() -> Result<Runtime> {
    Ok(tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?)
}

type Body = UnsyncBoxBody<Bytes, hyper::Error>;
struct Proxy {
    ep: Endpoint,
    auth: Option<HeaderValue>,
    client: Client<HttpsConnector<HttpConnector>, Full<Bytes>>,
    requests: AtomicU64,
}

fn error(code: StatusCode) -> Response<Body> {
    let mut r = Response::new(
        Full::new(Bytes::from_static(b"hpcbox: request unavailable\n"))
            .map_err(|never| match never {})
            .boxed_unsync(),
    );
    *r.status_mut() = code;
    r
}

impl Proxy {
    fn new(ep: Endpoint) -> Result<Self> {
        let secret = if let Some(key) = &ep.key_env {
            Some(
                env::var(key)
                    .with_context(|| format!("missing API key environment variable {key}"))?,
            )
        } else if let Some(path) = &ep.key_file {
            let file = fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(path)?;
            check_key(&file.metadata()?)?;
            let mut s = String::new();
            file.take(16385).read_to_string(&mut s)?;
            ensure!(s.len() <= 16384, "invalid credential length");
            Some(s.trim_end_matches(['\r', '\n']).to_owned())
        } else {
            None
        };
        let auth = if let Some(secret) = secret {
            ensure!(!secret.trim().is_empty(), "empty API key");
            let value = match ep.auth {
                Auth::Bearer => format!("Bearer {secret}"),
                Auth::XApiKey => secret,
            };
            let mut header = HeaderValue::from_str(&value).context("invalid API credential")?;
            header.set_sensitive(true);
            Some(header)
        } else {
            None
        };
        let https = HttpsConnectorBuilder::new()
            .with_webpki_roots()
            .https_or_http()
            .enable_http1()
            .build();
        let client = Client::builder(TokioExecutor::new())
            .pool_max_idle_per_host(0)
            .retry_canceled_requests(false)
            .build(https);
        Ok(Self {
            ep,
            auth,
            client,
            requests: AtomicU64::new(0),
        })
    }

    async fn forward(&self, req: Request<Incoming>) -> Response<Body> {
        let uri = req.uri();
        let route = uri.path_and_query().map_or("", |p| p.as_str());
        if uri.authority().is_some()
            || uri.scheme().is_some()
            || !self.ep.paths.iter().any(|p| p == route)
            || !matches!(*req.method(), Method::POST | Method::GET)
        {
            return error(StatusCode::FORBIDDEN);
        }
        let mut out = Request::builder()
            .method(req.method())
            .uri(format!("{}{}", self.ep.origin, route));
        for name in [
            "content-type",
            "accept",
            "anthropic-version",
            "anthropic-beta",
            "openai-beta",
        ] {
            if let Some(value) = req.headers().get(name) {
                out = out.header(name, value);
            }
        }
        if let Some(value) = &self.auth {
            let name = match self.ep.auth {
                Auth::Bearer => "authorization",
                Auth::XApiKey => "x-api-key",
            };
            out = out.header(name, value);
        }
        let body = match Limited::new(req.into_body(), 16 * 1024 * 1024)
            .collect()
            .await
        {
            Ok(b) => Full::new(b.to_bytes()),
            Err(_) => return error(StatusCode::PAYLOAD_TOO_LARGE),
        };
        let Ok(request) = out.body(body) else {
            return error(StatusCode::BAD_REQUEST);
        };
        if self
            .ep
            .max_requests
            .is_some_and(|max| self.requests.fetch_add(1, Ordering::Relaxed) >= max)
        {
            return error(StatusCode::TOO_MANY_REQUESTS);
        }
        let Ok(res) = self.client.request(request).await else {
            return error(StatusCode::BAD_GATEWAY);
        };
        if res.status().is_redirection() || res.status().is_informational() {
            return error(StatusCode::BAD_GATEWAY);
        }
        let mut out = Response::builder().status(res.status());
        for name in [
            header::CONTENT_TYPE,
            header::CACHE_CONTROL,
            header::RETRY_AFTER,
        ] {
            if let Some(value) = res.headers().get(&name) {
                out = out.header(name, value);
            }
        }
        // Keep SSE streaming, strip trailers and avoid forwarding cookies or connection headers.
        out.body(
            res.into_body()
                .map_frame(|frame| {
                    if frame.is_data() {
                        frame
                    } else {
                        hyper::body::Frame::trailers(Default::default())
                    }
                })
                .boxed_unsync(),
        )
        .unwrap_or_else(|_| error(StatusCode::BAD_GATEWAY))
    }
}

pub fn listen(rt: &Runtime, dir: &Path, ep: Endpoint) -> Result<()> {
    let _guard = rt.enter();
    let listener = UnixListener::bind(dir.join(filename(ep.port)))?;
    let proxy = Arc::new(Proxy::new(ep)?);
    let sem = Arc::new(Semaphore::new(4));
    rt.spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let Ok(permit) = sem.clone().try_acquire_owned() else {
                continue;
            };
            let proxy = proxy.clone();
            tokio::spawn(async move {
                let _permit = permit;
                let service = service_fn(move |req| {
                    let p = proxy.clone();
                    async move { Ok::<_, Infallible>(p.forward(req).await) }
                });
                let mut server = http1::Builder::new();
                server
                    .keep_alive(false)
                    .timer(TokioTimer::new())
                    .header_read_timeout(Duration::from_secs(10));
                let _ = timeout(
                    Duration::from_secs(1800),
                    server.serve_connection(TokioIo::new(stream), service),
                )
                .await;
            });
        }
    });
    Ok(())
}

/// Bind before starting the CLI so a client's very first request can succeed.
pub fn relay(ports: Vec<u16>) -> Result<Runtime> {
    let rt = runtime()?;
    for port in ports {
        let _guard = rt.enter();
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        let listener = rt.block_on(TcpListener::bind(addr))?;
        let sem = Arc::new(Semaphore::new(8));
        rt.spawn(async move {
            while let Ok((mut tcp, _)) = listener.accept().await {
                let Ok(permit) = sem.clone().try_acquire_owned() else {
                    continue;
                };
                tokio::spawn(async move {
                    let _permit = permit;
                    if let Ok(mut stream) = UnixStream::connect(socket(port)).await {
                        let _ = tokio::io::copy_bidirectional(&mut tcp, &mut stream).await;
                    }
                });
            }
        });
    }
    Ok(rt)
}
