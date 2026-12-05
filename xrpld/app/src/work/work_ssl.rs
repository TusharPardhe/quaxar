//! WorkSSL: async HTTPS GET over TLS.
//!

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use tokio::runtime::Handle;

use super::work::{HttpResponse, Work, WorkCallback, WorkError};

/// Async HTTPS client over TLS.
pub struct WorkSSL {
    host: String,
    path: String,
    port: String,
    callback: Arc<Mutex<Option<WorkCallback>>>,
    cancel_token: tokio_util::sync::CancellationToken,
    handle: Handle,
    /// True once `run()` was called. Only a started Work reports through its
    /// drop (rippled 836b437c70 `WorkBase::started_`).
    started: AtomicBool,
}

impl WorkSSL {
    pub fn new(
        host: String,
        path: String,
        port: String,
        handle: Handle,
        cb: WorkCallback,
    ) -> Arc<Self> {
        Arc::new(Self {
            host,
            path,
            port,
            callback: Arc::new(Mutex::new(Some(cb))),
            cancel_token: tokio_util::sync::CancellationToken::new(),
            handle,
            started: AtomicBool::new(false),
        })
    }

    fn fire_callback(&self, result: Result<(SocketAddr, HttpResponse), WorkError>) {
        if let Some(cb) = self.callback.lock().unwrap().take() {
            cb(result);
        }
    }
}

impl Work for WorkSSL {
    fn run(&self) {
        self.started.store(true, Ordering::Release);
        let host = self.host.clone();
        let path = self.path.clone();
        let port = self.port.clone();
        let callback = self.callback.clone();
        let token = self.cancel_token.clone();

        self.handle.spawn(async move {
            let url = format!("https://{}:{}{}", host, port, if path.is_empty() { "/" } else { &path });

            let result = tokio::select! {
                _ = token.cancelled() => Err(WorkError::Cancelled),
                res = async {
                    let client = crate::work::apply_outbound_tls(reqwest::Client::builder())
                        .min_tls_version(reqwest::tls::Version::TLS_1_2)
                        .build()
                        .map_err(|e| WorkError::Tls(e.to_string()))?;

                    let resp = client
                        .get(&url)
                        .header("Host", format!("{}:{}", host, port))
                        .header("User-Agent", protocol::get_full_version_string())
                        .send()
                        .await
                        .map_err(|e| WorkError::Http(e.to_string()))?;

                    let addr = resp.remote_addr().unwrap_or_else(|| SocketAddr::from(([0, 0, 0, 0], 0)));
                    let status = resp.status().as_u16();
                    let headers: Vec<(String, String)> = resp.headers().iter()
                        .map(|(k, v)| (k.to_string(), v.to_str().unwrap_or("").to_string()))
                        .collect();
                    let body = resp.text().await.map_err(|e| WorkError::Http(e.to_string()))?;

                    Ok((addr, HttpResponse { status, headers, body }))
                } => res,
            };

            if let Some(cb) = callback.lock().unwrap().take() {
                cb(result);
            }
        });
    }

    fn cancel(&self) {
        self.cancel_token.cancel();
    }
}

/// Report a started Work that is dropped before it completed. A Work that
/// was never run is not reported: its creator handles that case, and may
/// hold a lock the callback would take.
impl Drop for WorkSSL {
    fn drop(&mut self) {
        if self.started.load(Ordering::Acquire) {
            self.fire_callback(Err(WorkError::Dropped));
        }
    }
}

#[cfg(test)]
mod started_tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::WorkSSL;
    use crate::work::work::Work;

    fn work(called: Arc<AtomicBool>) -> Arc<WorkSSL> {
        WorkSSL::new(
            "127.0.0.1".to_owned(),
            "/".to_owned(),
            "1".to_owned(),
            tokio::runtime::Handle::current(),
            Box::new(move |_result| called.store(true, Ordering::SeqCst)),
        )
    }

    #[tokio::test]
    async fn a_work_that_never_ran_does_not_call_back_when_dropped() {
        let called = Arc::new(AtomicBool::new(false));
        drop(work(Arc::clone(&called)));
        assert!(!called.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn a_started_work_dropped_before_it_completed_calls_back() {
        let called = Arc::new(AtomicBool::new(false));
        let work = work(Arc::clone(&called));
        work.cancel();
        work.run();
        drop(work);
        // Either the drop or the cancelled task reports it.
        for _ in 0..100 {
            if called.load(Ordering::SeqCst) {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(called.load(Ordering::SeqCst));
    }
}
