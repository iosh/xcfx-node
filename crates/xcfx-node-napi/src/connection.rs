//! Ordered input and backpressured output for one in-process connection.

use std::{panic::AssertUnwindSafe, pin::pin};

use futures_util::{
  FutureExt,
  future::{Either, select},
};
use napi::{
  Env,
  bindgen_prelude::spawn,
  tokio::{sync::mpsc, task::JoinHandle},
};
use xcfx_node::{Connection, ConnectionHandle};

use crate::callback::MessageCallback;

pub(crate) struct NativeConnection {
  input: mpsc::UnboundedSender<Vec<u8>>,
  callback: MessageCallback,
  task: JoinHandle<()>,
}

impl NativeConnection {
  pub(crate) fn open(connection: Connection, callback: MessageCallback) -> Self {
    let (input, messages) = mpsc::unbounded_channel();
    let task = spawn(run(connection, messages, callback.clone()));
    Self {
      input,
      callback,
      task,
    }
  }

  pub(crate) fn send(&self, message: String) {
    // An ended input is learned through the output's terminal notice.
    let _ = self.input.send(message.into_bytes());
  }

  pub(crate) fn set_keep_alive(&self, env: &Env, keep_alive: bool) -> napi::Result<()> {
    self.callback.set_keep_alive(env, keep_alive)
  }
}

impl Drop for NativeConnection {
  fn drop(&mut self) {
    // No JS delivery is needed after GC or environment destruction.
    self.task.abort();
  }
}

async fn run(
  mut connection: Connection,
  messages: mpsc::UnboundedReceiver<Vec<u8>>,
  callback: MessageCallback,
) {
  let handle = connection.handle();
  let _ = AssertUnwindSafe(async {
    let output = pin!(deliver_output(&mut connection, &callback));
    let input = pin!(forward(&handle, messages));
    if let Either::Right(((), output)) = select(output, input).await {
      output.await;
    }
  })
  .catch_unwind()
  .await;
  drop(connection);
  let _ = callback.deliver(None).await;
}

async fn deliver_output(connection: &mut Connection, callback: &MessageCallback) {
  while let Some(message) = connection.recv().await {
    // Wait for JS before taking another notification out of the core budget.
    if callback.deliver(Some(message)).await.is_err() {
      break;
    }
  }
}

async fn forward(handle: &ConnectionHandle, mut messages: mpsc::UnboundedReceiver<Vec<u8>>) {
  while let Some(message) = messages.recv().await {
    if handle.send(message).await.is_err() {
      break;
    }
  }
}
