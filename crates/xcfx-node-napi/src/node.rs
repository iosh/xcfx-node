//! One JavaScript owner for one Rust service, with asynchronous startup and cleanup.

use std::panic::{AssertUnwindSafe, catch_unwind};

use futures_util::FutureExt;
use napi::{Env, bindgen_prelude::PromiseRaw};
use napi_derive::napi;
use xcfx_node::RpcService;

use crate::{
  error::{NativeResult, close_failed, internal_panic, into_js_error, start_failed},
  info::NativeNodeInfo,
  options::NativeNodeOptions,
};

/// Owns the Rust service. Garbage collection initiates its existing nonblocking cleanup.
#[napi]
pub struct NativeNode {
  service: RpcService,
  info: NativeNodeInfo,
}

#[napi]
impl NativeNode {
  /// Returns an independent copy of the startup snapshot, without querying the worker.
  #[napi]
  pub fn info(&self) -> NativeNodeInfo {
    self.info.clone()
  }

  /// Stops admission immediately and waits for cleanup. Repeated calls share its result.
  /// Rejects with CLOSE_FAILED if the service reports a retained or cleanup failure.
  #[napi]
  pub fn close<'env>(&self, env: &'env Env) -> napi::Result<PromiseRaw<'env, ()>> {
    catch_unwind(AssertUnwindSafe(|| {
      let closed = self.service.close();
      env.spawn_future_with_callback(
        async move {
          let result = AssertUnwindSafe(async move { closed.await.map_err(close_failed) })
            .catch_unwind()
            .await
            .unwrap_or_else(|_| Err(internal_panic()));
          Ok(result)
        },
        |env, result: NativeResult<()>| result.map_err(|error| into_js_error(env, error)),
      )
    }))
    .unwrap_or_else(|_| Err(into_js_error(env, internal_panic())))
  }
}

/// Creates a node from a plain configuration object without blocking the JS event loop.
/// A failed startup releases its resources before rejecting the returned Promise.
/// Unknown properties are ignored. Input conversion failures use INVALID_CONFIG;
/// Rust startup or startup information failures use START_FAILED.
/// JS type conversion can throw a napi error before the Promise is created.
#[napi(strict)]
pub fn create_node(
  env: &Env,
  options: Option<NativeNodeOptions>,
) -> napi::Result<PromiseRaw<'_, NativeNode>> {
  let startup = async move {
    let config = options.unwrap_or_default().into_config()?;
    let service = RpcService::start(config).await.map_err(start_failed)?;
    let info: NativeResult<NativeNodeInfo> = AssertUnwindSafe(async {
      let info = service.info().await.map_err(start_failed)?;
      Ok(NativeNodeInfo::from(info))
    })
    .catch_unwind()
    .await
    .unwrap_or_else(|_| Err(internal_panic()));
    match info {
      Ok(info) => Ok(NativeNode { service, info }),
      Err(mut error) => {
        if let Err(cleanup) = service.close().await {
          error
            .reason
            .push_str(&format!("; cleanup also failed: {cleanup}"));
        }
        Err(error)
      }
    }
  };
  catch_unwind(AssertUnwindSafe(|| {
    env.spawn_future_with_callback(
      async move {
        let result = AssertUnwindSafe(startup)
          .catch_unwind()
          .await
          .unwrap_or_else(|_| Err(internal_panic()));
        Ok(result)
      },
      |env, result: NativeResult<NativeNode>| result.map_err(|error| into_js_error(env, error)),
    )
  }))
  .unwrap_or_else(|_| Err(into_js_error(env, internal_panic())))
}
