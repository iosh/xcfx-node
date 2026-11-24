//! One JavaScript owner for one Rust service, with asynchronous startup and cleanup.

use std::panic::{AssertUnwindSafe, catch_unwind};

use cfx_types::Space;
use futures_util::FutureExt;
use napi::{
  Env, Status,
  bindgen_prelude::{Function, PromiseRaw},
};
use napi_derive::napi;
use xcfx_node::RpcService;

use crate::{
  callback::MessageCallback,
  connection::NativeConnection,
  error::{NativeResult, close_failed, internal_panic, into_js_error, listen_failed, start_failed},
  info::{ForkOrigins, NativeNodeInfo},
  listen_options::NativeListenOptions,
  listener::NativeListener,
  options::NativeNodeOptions,
};

/// Owns the Rust service and both in-process connections.
/// Garbage collection initiates the service's existing nonblocking cleanup.
#[napi]
pub struct NativeNode {
  service: RpcService,
  info: NativeNodeInfo,
  core: NativeConnection,
  espace: NativeConnection,
}

#[napi]
impl NativeNode {
  /// Returns an independent copy of the startup snapshot, without querying the worker.
  #[napi]
  pub fn info(&self) -> NativeNodeInfo {
    self.info.clone()
  }

  /// Starts HTTP/WS listeners on the node's own IO runtime.
  #[napi]
  pub fn listen<'env>(
    &self,
    env: &'env Env,
    options: Option<NativeListenOptions>,
  ) -> napi::Result<PromiseRaw<'env, NativeListener>> {
    catch_unwind(AssertUnwindSafe(|| {
      let options = options.unwrap_or_default();
      let config = options
        .into_config()
        .map_err(|error| into_js_error(env, error))?;
      let startup = self.service.listen(config);

      env.spawn_future_with_callback(
        async move {
          let outcome = AssertUnwindSafe(startup).catch_unwind().await;
          let result = match outcome {
            Ok(result) => result.map(NativeListener::from).map_err(listen_failed),
            Err(_) => Err(internal_panic()),
          };

          Ok(result)
        },
        |env, result: NativeResult<NativeListener>| {
          result.map_err(|error| into_js_error(env, error))
        },
      )
    }))
    .unwrap_or_else(|_| Err(into_js_error(env, internal_panic())))
  }

  /// Queues one JSON-RPC message. Its response arrives through the Space's callback.
  #[napi]
  pub fn send(
    &self,
    env: &Env,
    #[napi(ts_arg_type = "'core' | 'espace'")] space: String,
    message: String,
  ) -> napi::Result<()> {
    catch_unwind(AssertUnwindSafe(|| {
      self.connection(&space)?.send(message);
      Ok(())
    }))
    .unwrap_or_else(|_| Err(into_js_error(env, internal_panic())))
  }

  /// Keeps Node.js running while this Space has pending requests.
  /// Disabling keep-alive allows natural exit without closing the Rust service.
  #[napi]
  pub fn set_keep_alive(
    &self,
    env: &Env,
    #[napi(ts_arg_type = "'core' | 'espace'")] space: String,
    keep_alive: bool,
  ) -> napi::Result<()> {
    catch_unwind(AssertUnwindSafe(|| {
      self.connection(&space)?.set_keep_alive(env, keep_alive)
    }))
    .unwrap_or_else(|_| Err(into_js_error(env, internal_panic())))
  }

  /// Stops admission immediately and waits for cleanup. Repeated calls share its result.
  /// Rejects with CLOSE_FAILED if the service reports a retained or cleanup failure.
  #[napi]
  pub fn close<'env>(&self, env: &'env Env) -> napi::Result<PromiseRaw<'env, ()>> {
    catch_unwind(AssertUnwindSafe(|| {
      let cleanup = self.service.close();
      let wait_for_cleanup = async move { cleanup.await.map_err(close_failed) };

      env.spawn_future_with_callback(
        async move {
          let cleanup_result = AssertUnwindSafe(wait_for_cleanup)
            .catch_unwind()
            .await
            .unwrap_or_else(|_| Err(internal_panic()));
          Ok(cleanup_result)
        },
        |env, result: NativeResult<()>| result.map_err(|error| into_js_error(env, error)),
      )
    }))
    .unwrap_or_else(|_| Err(into_js_error(env, internal_panic())))
  }
}

impl NativeNode {
  /// Prepares the complete instance before exposing it to JavaScript.
  /// A failure after service startup waits for cleanup before returning.
  async fn start(
    options: Option<NativeNodeOptions>,
    core_callback: MessageCallback,
    espace_callback: MessageCallback,
    default_private_keys: Option<Vec<String>>,
  ) -> NativeResult<Self> {
    let config = options
      .unwrap_or_default()
      .into_config(default_private_keys)?;
    let initial_account_balance = config.accounts.balance;
    let fork_origins = config.fork.as_ref().map(ForkOrigins::from);
    let service = RpcService::start(config).await.map_err(start_failed)?;

    let prepare_connections = async {
      let info = NativeNodeInfo::new(
        service.info().await.map_err(start_failed)?,
        initial_account_balance,
        fork_origins,
      );
      let core = service.connect(Space::Native).await.map_err(start_failed)?;
      let espace = service
        .connect(Space::Ethereum)
        .await
        .map_err(start_failed)?;
      Ok((
        info,
        NativeConnection::open(core, core_callback),
        NativeConnection::open(espace, espace_callback),
      ))
    };
    let prepared: NativeResult<_> = AssertUnwindSafe(prepare_connections)
      .catch_unwind()
      .await
      .unwrap_or_else(|_| Err(internal_panic()));

    match prepared {
      Ok((info, core, espace)) => Ok(Self {
        service,
        info,
        core,
        espace,
      }),
      Err(mut error) => {
        if let Err(cleanup) = service.close().await {
          error
            .reason
            .push_str(&format!("; cleanup also failed: {cleanup}"));
        }
        Err(error)
      }
    }
  }

  fn connection(&self, space: &str) -> napi::Result<&NativeConnection> {
    match space {
      "core" => Ok(&self.core),
      "espace" => Ok(&self.espace),
      _ => Err(napi::Error::new(
        Status::InvalidArg,
        "space must be 'core' or 'espace'",
      )),
    }
  }
}

/// Creates a node from a plain configuration object without blocking the JS event loop.
/// A failed startup releases its resources before rejecting the returned Promise.
/// Unknown properties are ignored. Input conversion failures use INVALID_CONFIG;
/// Rust startup or startup information failures use START_FAILED.
/// JS type conversion can throw a napi error before the Promise is created.
/// Each callback receives its Space's ordered output, then `null` once at its end.
/// Optional default keys apply only when no account source or derivation settings are supplied.
#[napi(strict)]
pub fn create_node<'env>(
  env: &'env Env,
  options: Option<NativeNodeOptions>,
  #[napi(ts_arg_type = "(message: string | null) => void")] on_core_message: Function<
    '_,
    Option<String>,
    (),
  >,
  #[napi(ts_arg_type = "(message: string | null) => void")] on_espace_message: Function<
    '_,
    Option<String>,
    (),
  >,
  default_private_keys: Option<Vec<String>>,
) -> napi::Result<PromiseRaw<'env, NativeNode>> {
  catch_unwind(AssertUnwindSafe(|| {
    let core_callback = MessageCallback::new(on_core_message)?;
    let espace_callback = MessageCallback::new(on_espace_message)?;
    let startup = NativeNode::start(
      options,
      core_callback,
      espace_callback,
      default_private_keys,
    );

    env.spawn_future_with_callback(
      async move {
        let startup_result = AssertUnwindSafe(startup)
          .catch_unwind()
          .await
          .unwrap_or_else(|_| Err(internal_panic()));
        Ok(startup_result)
      },
      |env, result: NativeResult<NativeNode>| result.map_err(|error| into_js_error(env, error)),
    )
  }))
  .unwrap_or_else(|_| Err(into_js_error(env, internal_panic())))
}
