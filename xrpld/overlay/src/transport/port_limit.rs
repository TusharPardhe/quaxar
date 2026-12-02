//! Per-port connection limit: rippled `ServerHandler::onAccept`/`onClose`.
//!
//! rippled counts every accepted connection on a port while it is an HTTP
//! session (`++count_[port]` in `onAccept`, `--count_[port]` when the
//! `BaseHTTPPeer` is destroyed). A connection that upgrades to WebSocket or
//! is handed to the overlay as a peer stops counting at that point. When
//! `limit` is non-zero and the new count reaches it, the connection is
//! closed straight away.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The connection counter for one configured port.
#[derive(Debug, Clone, Default)]
pub struct PortConnectionLimit {
    count: Arc<AtomicUsize>,
    limit: usize,
}

impl PortConnectionLimit {
    /// `limit` is the port's `limit` setting; 0 means no limit.
    pub fn new(limit: u32) -> Self {
        Self {
            count: Arc::new(AtomicUsize::new(0)),
            limit: usize::try_from(limit).unwrap_or(usize::MAX),
        }
    }

    pub fn limit(&self) -> usize {
        self.limit
    }

    /// Connections currently counted on this port.
    pub fn count(&self) -> usize {
        self.count.load(Ordering::Acquire)
    }

    /// rippled `onAccept`: count the connection, and refuse it when
    /// `limit != 0 && count >= limit`. The returned slot keeps the
    /// connection counted until it is dropped.
    pub fn accept(&self) -> Option<PortConnection> {
        let count = self.count.fetch_add(1, Ordering::AcqRel) + 1;
        let slot = PortConnection {
            count: Arc::clone(&self.count),
        };
        if self.limit != 0 && count >= self.limit {
            return None;
        }
        Some(slot)
    }
}

/// One counted connection; dropping it is rippled `onClose`.
#[derive(Debug)]
pub struct PortConnection {
    count: Arc<AtomicUsize>,
}

impl Drop for PortConnection {
    fn drop(&mut self) {
        self.count.fetch_sub(1, Ordering::AcqRel);
    }
}

#[cfg(test)]
mod tests {
    use super::PortConnectionLimit;

    #[test]
    fn port_limit_refuses_when_the_count_reaches_the_limit() {
        // rippled: `++count_[port]`, then refuse when `c >= port.limit`.
        // A limit of 3 therefore admits two connections at a time.
        let port = PortConnectionLimit::new(3);
        let first = port.accept().expect("first connection");
        let second = port.accept().expect("second connection");
        assert!(port.accept().is_none(), "third reaches the limit");
        assert_eq!(port.count(), 2, "a refused connection is not kept");
        drop(first);
        let third = port.accept().expect("a closed connection frees its slot");
        drop((second, third));
        assert_eq!(port.count(), 0);
    }

    #[test]
    fn port_limit_zero_is_unlimited() {
        let port = PortConnectionLimit::new(0);
        let slots: Vec<_> = (0..1000).map(|_| port.accept().expect("slot")).collect();
        assert_eq!(port.count(), 1000);
        drop(slots);
        assert_eq!(port.count(), 0);
    }
}
