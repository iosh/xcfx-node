use std::future::poll_fn;

use axum::{
  extract::{
    State, WebSocketUpgrade,
    ws::{Message, WebSocket},
  },
  response::Response,
};
use futures_util::{Sink, SinkExt, Stream, StreamExt};

use crate::{Connection, ConnectionHandle};

use super::ServerContext;

pub(super) async fn handle(
  State(context): State<ServerContext>,
  upgrade: WebSocketUpgrade,
) -> Response {
  // Register before on_upgrade spawns its task, including a pending/failed handshake.
  let tracked = context.upgrades.token();

  upgrade.on_upgrade(move |socket| async move {
    let _tracked = tracked;
    run(socket, context).await;
  })
}

async fn run(socket: WebSocket, context: ServerContext) {
  let connection = tokio::select! {
    biased;
    _ = context.lifecycle.stopped() => return,
    _ = context.rpc.node.stopped() => return,
    connection = context.rpc.connect(context.space, true) => connection,
  };

  let Ok(mut connection) = connection else {
    return;
  };
  let handle = connection.handle();
  let (mut output, input) = socket.split();

  tokio::select! {
    biased;
    _ = context.lifecycle.stopped() => {}
    _ = context.rpc.node.stopped() => {}
    _ = forward_input(input, &handle) => {}
    _ = forward_output(&mut connection, &mut output) => {}
  }
}

async fn forward_input(
  mut socket: impl Stream<Item = Result<Message, axum::Error>> + Unpin,
  handle: &ConnectionHandle,
) {
  while let Some(Ok(message)) = socket.next().await {
    let payload = match message {
      Message::Text(text) => text.as_bytes().to_vec(),
      Message::Binary(data) => data.to_vec(),
      Message::Close(_) => break,
      Message::Ping(_) | Message::Pong(_) => continue,
    };

    if handle.send(payload).await.is_err() {
      break;
    }
  }
}

async fn forward_output(
  connection: &mut Connection,
  socket: &mut (impl Sink<Message, Error = axum::Error> + Unpin),
) {
  loop {
    // Keep notifications in the core queue until the previous frame is flushed.
    let flushed = poll_fn(|cx| std::pin::Pin::new(&mut *socket).poll_flush(cx)).await;
    if flushed.is_err() {
      break;
    }

    let Some(message) = connection.recv().await else {
      break;
    };

    let sent = socket.send(Message::Text(message.into())).await;
    if sent.is_err() {
      break;
    }
  }
}
