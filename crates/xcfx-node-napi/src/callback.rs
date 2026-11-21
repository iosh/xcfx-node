//! One weak JS callback with acknowledged delivery.

use std::sync::Arc;

use napi::{
  Env, Status,
  bindgen_prelude::Function,
  sys,
  threadsafe_function::{ThreadsafeFunction, ThreadsafeFunctionCallMode},
  tokio::sync::oneshot,
};

pub(crate) type OnMessage<'env> = Function<'env, Option<String>, ()>;

// Reserve an end-notice slot if unwinding cancels an in-flight delivery.
const OUTPUT_QUEUE_CAPACITY: usize = 2;

// CalleeHandled=false keeps one JS message argument; Weak=true leaves process
// liveness to set_keep_alive instead of keeping every idle connection alive.
type MessageFunction = ThreadsafeFunction<
  Option<String>,
  (),
  Option<String>,
  Status,
  false,
  true,
  OUTPUT_QUEUE_CAPACITY,
>;

#[derive(Clone)]
pub(crate) struct MessageCallback {
  function: Arc<MessageFunction>,
}

impl MessageCallback {
  pub(crate) fn new(js_callback: OnMessage<'_>) -> napi::Result<Self> {
    let function = js_callback
      .build_threadsafe_function::<Option<String>>()
      .callee_handled::<false>()
      .weak::<true>()
      .max_queue_size::<OUTPUT_QUEUE_CAPACITY>()
      .build()?;
    Ok(Self {
      function: Arc::new(function),
    })
  }

  /// Delivers one message and waits for the synchronous JS callback to return.
  pub(crate) async fn deliver(&self, message: Option<String>) -> Result<(), Status> {
    let (completion_tx, completion_rx) = oneshot::channel();
    let end_notice_function = if message.is_none() {
      Some(Arc::downgrade(&self.function))
    } else {
      None
    };

    let enqueue_status = self.function.call_with_return_value(
      message,
      ThreadsafeFunctionCallMode::NonBlocking,
      move |js_result, env| {
        // Release JS exception references on this thread; only Status crosses
        // back to the Rust task.
        let js_result = js_result.map_err(|error| error.status);

        // An end notice releases liveness even when its JS receiver throws.
        let keep_alive_result = match end_notice_function {
          Some(function) => match function.upgrade() {
            Some(function) => Self { function }.set_keep_alive(&env, false),
            None => Ok(()),
          },
          None => Ok(()),
        }
        .map_err(|error| error.status);

        let delivery_result = js_result.and(keep_alive_result);
        let _ = completion_tx.send(delivery_result);
        Ok(())
      },
    );

    if enqueue_status != Status::Ok {
      return Err(enqueue_status);
    }
    completion_rx.await.unwrap_or(Err(Status::Closing))
  }

  /// Keeps Node.js running while requests are pending. Disabling this allows
  /// natural process exit; it does not stop the Rust service.
  pub(crate) fn set_keep_alive(&self, env: &Env, keep_alive: bool) -> napi::Result<()> {
    if self.function.aborted() {
      return Ok(());
    }
    let function = self.function.raw();
    // SAFETY: the caller is on the owning JS thread, where finalization also
    // runs. This Arc retains the function through the checked ref/unref call.
    napi::check_status!(unsafe {
      if keep_alive {
        sys::napi_ref_threadsafe_function(env.raw(), function)
      } else {
        sys::napi_unref_threadsafe_function(env.raw(), function)
      }
    })
  }
}
