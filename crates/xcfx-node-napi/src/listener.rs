//! The native owner and completion wait for one HTTP/WS listener group.

use std::panic::{AssertUnwindSafe, catch_unwind};

use futures_util::FutureExt;
use napi::{Env, bindgen_prelude::PromiseRaw};
use napi_derive::napi;
use xcfx_node::{EndpointUrls, Listener, ListenerUrls};

use crate::error::{NativeResult, close_failed, internal_panic, into_js_error, listener_failed};

#[napi(object, object_from_js = false)]
pub struct NativeEndpointUrls {
  pub http: String,
  pub ws: String,
}

impl From<&EndpointUrls> for NativeEndpointUrls {
  fn from(urls: &EndpointUrls) -> Self {
    Self {
      http: urls.http().into(),
      ws: urls.ws().into(),
    }
  }
}

#[napi(object, object_from_js = false)]
pub struct NativeListenerUrls {
  pub core: Option<NativeEndpointUrls>,
  pub espace: Option<NativeEndpointUrls>,
}

impl From<&ListenerUrls> for NativeListenerUrls {
  fn from(urls: &ListenerUrls) -> Self {
    Self {
      core: urls.core().map(NativeEndpointUrls::from),
      espace: urls.espace().map(NativeEndpointUrls::from),
    }
  }
}

/// One native listener group. Drop initiates its independent cleanup.
#[napi]
pub struct NativeListener {
  listener: Listener,
}

impl From<Listener> for NativeListener {
  fn from(listener: Listener) -> Self {
    Self { listener }
  }
}

#[napi]
impl NativeListener {
  /// Returns the startup URLs with the ports actually assigned by the OS.
  #[napi]
  pub fn urls(&self) -> NativeListenerUrls {
    self.listener.urls().into()
  }

  /// Waits for listener shutdown. Its completion channel keeps Node.js running.
  #[napi]
  pub fn closed<'env>(&self, env: &'env Env) -> napi::Result<PromiseRaw<'env, ()>> {
    catch_unwind(AssertUnwindSafe(|| {
      let completed = self.listener.closed();

      env.spawn_future_with_callback(
        async move {
          let outcome = AssertUnwindSafe(completed).catch_unwind().await;
          let result = match outcome {
            Ok(result) => result.map_err(listener_failed),
            Err(_) => Err(internal_panic()),
          };

          Ok(result)
        },
        |env, result: NativeResult<()>| result.map_err(|error| into_js_error(env, error)),
      )
    }))
    .unwrap_or_else(|_| Err(into_js_error(env, internal_panic())))
  }

  /// Stops this listener immediately and waits for its network resources to be released.
  #[napi]
  pub fn close<'env>(&self, env: &'env Env) -> napi::Result<PromiseRaw<'env, ()>> {
    catch_unwind(AssertUnwindSafe(|| {
      let cleanup = self.listener.close();

      env.spawn_future_with_callback(
        async move {
          let outcome = AssertUnwindSafe(cleanup).catch_unwind().await;
          let result = match outcome {
            Ok(result) => result.map_err(close_failed),
            Err(_) => Err(internal_panic()),
          };

          Ok(result)
        },
        |env, result: NativeResult<()>| result.map_err(|error| into_js_error(env, error)),
      )
    }))
    .unwrap_or_else(|_| Err(into_js_error(env, internal_panic())))
  }
}
