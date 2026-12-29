use axum::Router;
use axum::body::Body;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use std::future::Future;
use std::io;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::{Semaphore, watch};
use tokio::task::JoinSet;
use tower_service::Service;

pub const DEFAULT_SHUTDOWN_GRACE: Duration = Duration::from_secs(5);
pub const DEFAULT_HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);
pub const DEFAULT_MAX_CONNECTIONS: usize = 1024;

const TARGET_NOFILE: u64 = 4096;
const RESERVED_FDS: u64 = 64;
const MIN_CONNECTIONS: u64 = 16;
const ACCEPT_BACKOFF: Duration = Duration::from_millis(50);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServerLimits {
    pub shutdown_grace: Duration,
    pub header_read_timeout: Duration,
    pub max_connections: usize,
}

impl Default for ServerLimits {
    fn default() -> Self {
        Self {
            shutdown_grace: DEFAULT_SHUTDOWN_GRACE,
            header_read_timeout: DEFAULT_HEADER_READ_TIMEOUT,
            max_connections: DEFAULT_MAX_CONNECTIONS,
        }
    }
}

impl ServerLimits {
    pub fn for_process() -> Self {
        Self {
            max_connections: prepare_connection_limit(),
            ..Self::default()
        }
    }
}

pub fn target_nofile_soft_limit(soft: u64, hard: Option<u64>) -> Option<u64> {
    let desired = match hard {
        Some(max) => TARGET_NOFILE.min(max),
        None => TARGET_NOFILE,
    };
    (desired > soft).then_some(desired)
}

pub fn max_connections_for_nofile(soft_limit: Option<u64>) -> usize {
    match soft_limit {
        None => DEFAULT_MAX_CONNECTIONS,
        Some(limit) => {
            let with_headroom = limit.saturating_sub(RESERVED_FDS);
            let floor = (limit / 2).clamp(1, MIN_CONNECTIONS);
            let bounded = with_headroom.max(floor).min(DEFAULT_MAX_CONNECTIONS as u64);
            usize::try_from(bounded).unwrap_or(DEFAULT_MAX_CONNECTIONS)
        }
    }
}

#[cfg(unix)]
fn prepare_connection_limit() -> usize {
    use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};

    let current = getrlimit(Resource::Nofile);
    let mut effective_soft = current.current;
    if let Some(soft) = current.current
        && let Some(desired) = target_nofile_soft_limit(soft, current.maximum)
    {
        let updated = Rlimit {
            current: Some(desired),
            maximum: current.maximum,
        };
        match setrlimit(Resource::Nofile, updated) {
            Ok(()) => {
                effective_soft = getrlimit(Resource::Nofile).current;
                tracing::info!(
                    previous = soft,
                    current = ?effective_soft,
                    "raised open-file soft limit"
                );
            }
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    current = soft,
                    target = desired,
                    "could not raise open-file soft limit; keeping existing limit"
                );
            }
        }
    }
    max_connections_for_nofile(effective_soft)
}

#[cfg(not(unix))]
fn prepare_connection_limit() -> usize {
    DEFAULT_MAX_CONNECTIONS
}

pub async fn serve<F>(listener: TcpListener, router: Router, shutdown: F) -> io::Result<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    serve_with_limits(listener, router, shutdown, ServerLimits::default()).await
}

pub async fn serve_with_shutdown_grace<F>(
    listener: TcpListener,
    router: Router,
    shutdown: F,
    grace: Duration,
) -> io::Result<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    serve_with_limits(
        listener,
        router,
        shutdown,
        ServerLimits {
            shutdown_grace: grace,
            ..ServerLimits::default()
        },
    )
    .await
}

pub async fn serve_with_limits<F>(
    listener: TcpListener,
    router: Router,
    shutdown: F,
    limits: ServerLimits,
) -> io::Result<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    let permits = Arc::new(Semaphore::new(limits.max_connections.max(1)));
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let mut connections = JoinSet::new();
    let mut shutdown = std::pin::pin!(shutdown);

    loop {
        let permit = tokio::select! {
            biased;
            () = &mut shutdown => break,
            Some(res) = connections.join_next(), if !connections.is_empty() => {
                log_connection_join(res);
                continue;
            }
            permit = Arc::clone(&permits).acquire_owned() => match permit {
                Ok(permit) => permit,
                Err(_) => break,
            },
        };

        let stream = tokio::select! {
            biased;
            () = &mut shutdown => {
                drop(permit);
                break;
            }
            Some(res) = connections.join_next(), if !connections.is_empty() => {
                log_connection_join(res);
                drop(permit);
                continue;
            }
            accepted = listener.accept() => match accepted {
                Ok((stream, _peer)) => stream,
                Err(err) => {
                    drop(permit);
                    if is_connection_error(&err) {
                        continue;
                    }
                    tracing::warn!(error = %err, "accept error; backing off briefly");
                    tokio::select! {
                        () = &mut shutdown => break,
                        () = tokio::time::sleep(ACCEPT_BACKOFF) => continue,
                    }
                }
            },
        };

        let _ = stream.set_nodelay(true);
        let router = router.clone();
        let mut conn_shutdown = shutdown_rx.clone();
        let header_read_timeout = limits.header_read_timeout;
        connections.spawn(async move {
            let _permit = permit;
            let io = TokioIo::new(stream);
            let service = service_fn(move |req: hyper::Request<Incoming>| {
                let mut svc = router.clone();
                async move {
                    let req = req.map(Body::new);
                    std::future::poll_fn(|cx| {
                        <Router as Service<hyper::Request<Body>>>::poll_ready(&mut svc, cx)
                    })
                    .await?;
                    <Router as Service<hyper::Request<Body>>>::call(&mut svc, req).await
                }
            });
            let mut builder = http1::Builder::new();
            builder
                .timer(TokioTimer::new())
                .header_read_timeout(header_read_timeout);
            let mut conn = std::pin::pin!(builder.serve_connection(io, service));
            tokio::select! {
                res = conn.as_mut() => {
                    if let Err(err) = res && err.is_timeout() {
                        tracing::debug!(error = %err, "closing connection after header read timeout");
                    }
                }
                _ = async { let _ = conn_shutdown.wait_for(|&stopped| stopped).await; } => {
                    conn.as_mut().graceful_shutdown();
                    let _ = conn.await;
                }
            }
        });
    }

    drop(listener);
    let _ = shutdown_tx.send(true);

    let drain = async {
        while let Some(res) = connections.join_next().await {
            log_connection_join(res);
        }
    };
    if tokio::time::timeout(limits.shutdown_grace, drain)
        .await
        .is_err()
    {
        let remaining = connections.len();
        tracing::warn!(
            remaining,
            timeout_secs = limits.shutdown_grace.as_secs_f64(),
            "shutdown grace period elapsed; closing remaining connections"
        );
        connections.abort_all();
        while let Some(res) = connections.join_next().await {
            log_connection_join(res);
        }
    }
    Ok(())
}

fn log_connection_join(res: Result<(), tokio::task::JoinError>) {
    if let Err(err) = res
        && err.is_panic()
    {
        tracing::error!(error = %err, "connection task panicked");
    }
}

fn is_connection_error(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_nofile_respects_existing_soft_and_hard_limits() {
        assert_eq!(target_nofile_soft_limit(256, None), Some(TARGET_NOFILE));
        assert_eq!(target_nofile_soft_limit(256, Some(1024)), Some(1024));
        assert_eq!(target_nofile_soft_limit(256, Some(256)), None);
        assert_eq!(target_nofile_soft_limit(512, Some(256)), None);
        assert_eq!(target_nofile_soft_limit(TARGET_NOFILE, None), None);
        assert_eq!(target_nofile_soft_limit(65536, Some(65536)), None);
    }

    #[test]
    fn max_connections_reserves_descriptor_headroom() {
        assert_eq!(max_connections_for_nofile(None), DEFAULT_MAX_CONNECTIONS);
        assert_eq!(
            max_connections_for_nofile(Some(65536)),
            DEFAULT_MAX_CONNECTIONS
        );
        assert_eq!(
            max_connections_for_nofile(Some(4096)),
            DEFAULT_MAX_CONNECTIONS
        );
        assert_eq!(max_connections_for_nofile(Some(1024)), 960);
        assert_eq!(max_connections_for_nofile(Some(256)), 192);
        assert_eq!(max_connections_for_nofile(Some(128)), 64);
        assert_eq!(max_connections_for_nofile(Some(64)), 16);
        assert_eq!(max_connections_for_nofile(Some(20)), 10);
        assert_eq!(max_connections_for_nofile(Some(0)), 1);
    }
}
