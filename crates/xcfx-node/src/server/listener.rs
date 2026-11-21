use std::{future::Future, net::SocketAddr, sync::Arc};

use tokio::sync::watch;

use super::ListenError;

/// Local HTTP and WS URLs derived from one bound socket address.
#[derive(Clone, Debug)]
pub struct EndpointUrls {
  http: String,
  ws: String,
}

impl EndpointUrls {
  pub(super) fn new(mut address: SocketAddr) -> Self {
    // Wildcard binding is advertised through a local address callers can connect to.
    if address.ip().is_unspecified() {
      address.set_ip(if address.is_ipv4() {
        std::net::Ipv4Addr::LOCALHOST.into()
      } else {
        std::net::Ipv6Addr::LOCALHOST.into()
      });
    }
    Self {
      http: format!("http://{address}"),
      ws: format!("ws://{address}"),
    }
  }

  pub fn http(&self) -> &str {
    &self.http
  }

  pub fn ws(&self) -> &str {
    &self.ws
  }
}

/// URLs for the enabled endpoints of one listener group.
#[derive(Clone, Debug, Default)]
pub struct ListenerUrls {
  pub(super) core: Option<EndpointUrls>,
  pub(super) espace: Option<EndpointUrls>,
}

impl ListenerUrls {
  pub fn core(&self) -> Option<&EndpointUrls> {
    self.core.as_ref()
  }

  pub fn espace(&self) -> Option<&EndpointUrls> {
    self.espace.as_ref()
  }
}

/// Owns one group of HTTP/WS listeners, independently of the node owner.
/// Drop initiates shutdown; close waits for its network tasks to release resources.
pub struct Listener {
  pub(super) urls: ListenerUrls,
  pub(super) lifecycle: Arc<ListenerLifecycle>,
}

impl Listener {
  pub(super) fn new() -> (Self, ListenerCompletion) {
    let lifecycle = Arc::new(ListenerLifecycle::new());
    let listener = Self {
      urls: ListenerUrls::default(),
      lifecycle: Arc::clone(&lifecycle),
    };
    let completion = ListenerCompletion {
      lifecycle,
      result: Ok(()),
    };

    (listener, completion)
  }

  pub fn urls(&self) -> &ListenerUrls {
    &self.urls
  }

  /// Waits for normal shutdown or a listener failure without initiating stop.
  /// The wait owns no node or network resource and can outlive this handle.
  pub fn closed(&self) -> impl Future<Output = Result<(), ListenError>> + Send + 'static + use<> {
    let lifecycle = Arc::clone(&self.lifecycle);
    async move { lifecycle.closed().await }
  }

  /// Stops this group's network connections immediately and waits for cleanup.
  /// The node and other listener groups remain usable. Repeated calls share the result.
  /// A dropped wait does not cancel cleanup. Retained listener failures are returned.
  pub fn close(&self) -> impl Future<Output = Result<(), ListenError>> + Send + 'static + use<> {
    self.lifecycle.stop();
    self.closed()
  }
}

impl Drop for Listener {
  fn drop(&mut self) {
    self.lifecycle.stop();
  }
}

#[derive(Clone)]
enum Status {
  Open,
  Stopping,
  Closed(Result<(), ListenError>),
}

pub(super) struct ListenerLifecycle {
  status: watch::Sender<Status>,
}

impl ListenerLifecycle {
  fn new() -> Self {
    Self {
      status: watch::channel(Status::Open).0,
    }
  }

  pub(super) fn stop(&self) {
    self.status.send_if_modified(|status| {
      if matches!(status, Status::Open) {
        *status = Status::Stopping;
        true
      } else {
        false
      }
    });
  }

  fn finish(&self, result: Result<(), ListenError>) {
    self.status.send_replace(Status::Closed(result));
  }

  pub(super) async fn stopped(&self) {
    let mut status = self.status.subscribe();
    loop {
      if !matches!(*status.borrow_and_update(), Status::Open) {
        return;
      }
      status
        .changed()
        .await
        .expect("the listener retains its status sender");
    }
  }

  async fn closed(&self) -> Result<(), ListenError> {
    let mut status = self.status.subscribe();
    loop {
      if let Status::Closed(result) = &*status.borrow_and_update() {
        return result.clone();
      }
      status
        .changed()
        .await
        .expect("the listener retains its status sender");
    }
  }
}

/// The unique completion writer. Dropping an unpolled startup completes cleanup.
pub(super) struct ListenerCompletion {
  lifecycle: Arc<ListenerLifecycle>,
  result: Result<(), ListenError>,
}

impl ListenerCompletion {
  pub(super) fn lifecycle(&self) -> Arc<ListenerLifecycle> {
    Arc::clone(&self.lifecycle)
  }

  pub(super) fn complete(mut self, result: Result<(), ListenError>) {
    self.result = result;
  }
}

impl Drop for ListenerCompletion {
  fn drop(&mut self) {
    let result = std::mem::replace(&mut self.result, Ok(()));
    self.lifecycle.finish(result);
  }
}
