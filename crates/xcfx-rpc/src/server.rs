//! HTTP/WS transport and listener ownership over the shared RPC protocol.

mod http;
mod listener;
mod options;
mod ws;

use std::{future::Future, panic::AssertUnwindSafe, sync::Arc, time::Duration};

use axum::{
  Router,
  extract::DefaultBodyLimit,
  http::{HeaderValue, Method, header},
  routing::post,
};
use cfx_types::Space;
use futures_util::FutureExt;
use hyper_util::{rt::TokioIo, service::TowerToHyperService};
use tokio::{
  net::{TcpListener, TcpStream},
  sync::oneshot,
  task::JoinSet,
};
use tokio_util::task::TaskTracker;
use tower_http::cors::{Any, CorsLayer};

use xcfx_node::NodeError;

use crate::{RpcHandle, RpcService};

pub use listener::{EndpointUrls, Listener, ListenerUrls};
use listener::{ListenerCompletion, ListenerLifecycle};
pub use options::{Cors, ListenError, ListenOptions};

#[derive(Clone)]
struct ServerContext {
  rpc: RpcHandle,
  space: Space,
  lifecycle: Arc<ListenerLifecycle>,
  upgrades: TaskTracker,
}

struct Endpoint {
  tcp_listener: TcpListener,
  router: Router,
}

struct BoundListeners {
  core: Option<Endpoint>,
  espace: Option<Endpoint>,
  urls: ListenerUrls,
}

impl RpcService {
  /// Starts the selected HTTP/WS endpoints on the instance's IO runtime.
  /// No network listener is created by `start`. Dropping startup cancels binding
  /// and cleanup continues independently. Node close shuts down every listener group.
  ///
  /// # Errors
  /// Returns CORS header, binding, instance or listener supervision failures after
  /// releasing resources acquired by this startup. All-disabled endpoints are allowed.
  pub fn listen(
    &self,
    options: ListenOptions,
  ) -> impl Future<Output = Result<Listener, ListenError>> + Send + 'static + use<> {
    let rpc = self.handle();

    async move {
      let (mut listener, completion) = Listener::new();
      let (ready, started) = oneshot::channel();

      rpc
        .node
        .spawn_io(run(options, rpc.clone(), ready, completion))?;

      let result = started.await.unwrap_or_else(|_| {
        Err(ListenError::Node(
          rpc
            .node
            .check_ready()
            .err()
            .unwrap_or(NodeError::IoServiceStopped(None)),
        ))
      });

      match result {
        Ok(urls) => {
          listener.urls = urls;
          // A successful receipt may wait while the node stops.
          if let Err(error) = rpc.node.check_ready() {
            let _ = listener.close().await;
            return Err(error.into());
          }

          Ok(listener)
        }
        Err(error) => {
          let _ = listener.close().await;
          Err(error)
        }
      }
    }
  }
}

async fn run(
  options: ListenOptions,
  rpc: RpcHandle,
  ready: oneshot::Sender<Result<ListenerUrls, ListenError>>,
  completion: ListenerCompletion,
) {
  let lifecycle = completion.lifecycle();
  let upgrades = TaskTracker::new();
  let mut sockets = JoinSet::new();

  let prepared = tokio::select! {
    biased;
    _ = rpc.node.stopped() => {
      let error = rpc.node.check_ready().expect_err("a stopped node is unavailable");
      Err(ListenError::Node(error))
    }
    _ = lifecycle.stopped() => Err(ListenError::Node(NodeError::Closed)),
    prepared = AssertUnwindSafe(prepare(options, &rpc, &lifecycle, &upgrades)).catch_unwind() => {
      prepared.unwrap_or(Err(ListenError::Panicked))
    }
  };

  let BoundListeners { core, espace, urls } = match prepared {
    Ok(prepared) => prepared,
    Err(error) => {
      completion.complete(Err(error.clone()));
      let _ = ready.send(Err(error));
      return;
    }
  };

  if ready.send(Ok(urls)).is_err() {
    lifecycle.stop();
  }

  let result = if core.is_none() && espace.is_none() {
    Ok(())
  } else {
    AssertUnwindSafe(serve(&core, &espace, &rpc, &lifecycle, &mut sockets))
      .catch_unwind()
      .await
      .map_err(|_| ListenError::Panicked)
  };

  lifecycle.stop();
  drop(core);
  drop(espace);

  sockets.abort_all();
  while sockets.join_next().await.is_some() {}

  // No HTTP handler can register another upgrade after its connection task exits.
  upgrades.close();
  upgrades.wait().await;

  completion.complete(result);
}

async fn prepare(
  options: ListenOptions,
  rpc: &RpcHandle,
  lifecycle: &Arc<ListenerLifecycle>,
  upgrades: &TaskTracker,
) -> Result<BoundListeners, ListenError> {
  if options.core.is_none() && options.espace.is_none() {
    return Ok(BoundListeners {
      core: None,
      espace: None,
      urls: ListenerUrls::default(),
    });
  }

  let cors = cors_layer(options.cors)?;
  let make_context = |space| ServerContext {
    rpc: rpc.clone(),
    space,
    lifecycle: Arc::clone(lifecycle),
    upgrades: upgrades.clone(),
  };

  let core_router = router(
    make_context(Space::Native),
    cors.clone(),
    options.no_request_size_limit,
  );
  let core = bind(&options.host, options.core, "Core", core_router).await?;

  let espace_router = router(
    make_context(Space::Ethereum),
    cors,
    options.no_request_size_limit,
  );
  let espace = bind(&options.host, options.espace, "eSpace", espace_router).await?;

  let urls = ListenerUrls {
    core: address(&core, "Core")?,
    espace: address(&espace, "eSpace")?,
  };

  Ok(BoundListeners { core, espace, urls })
}

fn cors_layer(cors: Cors) -> Result<Option<CorsLayer>, ListenError> {
  let allow_origin = match cors {
    Cors::Disabled => return Ok(None),
    Cors::Any => tower_http::cors::AllowOrigin::from(Any),
    Cors::Origins(origins) if origins.iter().any(|origin| origin == "*") => Any.into(),
    Cors::Origins(origins) => {
      let origins = origins
        .into_iter()
        .map(|origin| origin.parse::<HeaderValue>())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| ListenError::Cors(Arc::new(error)))?;

      tower_http::cors::AllowOrigin::list(origins)
    }
  };

  let layer = CorsLayer::new()
    .allow_origin(allow_origin)
    .allow_headers([header::CONTENT_TYPE])
    .allow_methods([Method::GET, Method::POST]);

  Ok(Some(layer))
}

fn router(context: ServerContext, cors: Option<CorsLayer>, no_request_size_limit: bool) -> Router {
  let mut router = Router::new()
    .route("/", post(http::handle).get(ws::handle))
    .with_state(context);

  if let Some(cors) = cors {
    router = router.layer(cors);
  }
  if no_request_size_limit {
    router = router.layer(DefaultBodyLimit::disable());
  }

  router
}

async fn bind(
  host: &str,
  port: Option<u16>,
  space: &'static str,
  router: Router,
) -> Result<Option<Endpoint>, ListenError> {
  let Some(port) = port else {
    return Ok(None);
  };

  let tcp_listener = TcpListener::bind((host, port))
    .await
    .map_err(|source| ListenError::Bind {
      space,
      source: Arc::new(source),
    })?;

  Ok(Some(Endpoint {
    tcp_listener,
    router,
  }))
}

fn address(
  endpoint: &Option<Endpoint>,
  space: &'static str,
) -> Result<Option<EndpointUrls>, ListenError> {
  let Some(endpoint) = endpoint else {
    return Ok(None);
  };

  let address = endpoint
    .tcp_listener
    .local_addr()
    .map_err(|source| ListenError::Bind {
      space,
      source: Arc::new(source),
    })?;

  Ok(Some(EndpointUrls::new(address)))
}

async fn accept(endpoint: &Option<Endpoint>) -> (TcpStream, Router) {
  let Some(endpoint) = endpoint else {
    return std::future::pending().await;
  };

  loop {
    match endpoint.tcp_listener.accept().await {
      Ok((socket, _)) => return (socket, endpoint.router.clone()),
      // Axum's TCP listener likewise retries accept errors after a delay.
      Err(_) => tokio::time::sleep(Duration::from_secs(1)).await,
    }
  }
}

async fn serve(
  core: &Option<Endpoint>,
  espace: &Option<Endpoint>,
  rpc: &RpcHandle,
  lifecycle: &Arc<ListenerLifecycle>,
  sockets: &mut JoinSet<()>,
) {
  loop {
    let accepted = tokio::select! {
      _ = rpc.node.stopped() => break,
      _ = lifecycle.stopped() => break,
      accepted = accept(core) => Some(accepted),
      accepted = accept(espace) => Some(accepted),
      _ = sockets.join_next(), if !sockets.is_empty() => None,
    };

    if let Some((socket, router)) = accepted {
      sockets.spawn(async move {
        let _ = hyper::server::conn::http1::Builder::new()
          .serve_connection(TokioIo::new(socket), TowerToHyperService::new(router))
          .with_upgrades()
          .await;
      });
    }
  }
}
