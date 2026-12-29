use axum::Router;
use std::future::{Future, IntoFuture};
use std::io;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::oneshot;

pub const DEFAULT_SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

pub async fn serve<F>(listener: TcpListener, router: Router, shutdown: F) -> io::Result<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    serve_with_shutdown_grace(listener, router, shutdown, DEFAULT_SHUTDOWN_GRACE).await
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
    let (signal_tx, signal_rx) = oneshot::channel::<()>();
    let mut server = std::pin::pin!(
        axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                let _ = signal_rx.await;
            })
            .into_future()
    );

    tokio::select! {
        res = &mut server => return res,
        () = shutdown => {
            let _ = signal_tx.send(());
        }
    }

    match tokio::time::timeout(grace, server).await {
        Ok(res) => res,
        Err(_) => {
            tracing::warn!(
                timeout_secs = grace.as_secs_f64(),
                "shutdown grace period elapsed; closing remaining connections"
            );
            Ok(())
        }
    }
}
