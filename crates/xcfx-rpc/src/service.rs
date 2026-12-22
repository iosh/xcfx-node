use std::{
  collections::HashMap,
  future::Future,
  panic::{AssertUnwindSafe, catch_unwind},
  path::PathBuf,
  sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
  },
};

use cfx_types::Space;
use tokio::{
  sync::{mpsc, oneshot, watch},
  task::{Id as TaskId, JoinError, JoinSet},
};

use xcfx_node::{
  NodeConfig, NodeError, NodeHandle, NodeInfo, NodeService, NodeStartError, RequestError,
  StateDumpError,
  host::{BatchResult, CallId, Cancellation, MessageId, MiningCause, NodeEvent, NodeEvents},
};

use super::{
  connection::{
    Connection, ConnectionHandle, ConnectionId, Connections, OutboundSender, RequestGuard,
  },
  dispatch::MessageDispatch,
  logging::{LogSettings, Logger},
  operation::{CompletionContext, PendingResponse, ResponseConversion, RpcResult},
  protocol::{Id, Request, Response, RpcError, RpcResponse},
};

const INGRESS_CAPACITY: usize = 64;

type ExecutionResult = BatchResult<ResponseConversion>;

/// Owns one node's execution and RPC services.
///
/// Dropping the owner initiates cleanup without blocking the calling thread.
/// Call [`Self::close`] to wait for cleanup and obtain its result.
///
/// # Examples
///
/// ```no_run
/// use xcfx_node::{MiningMode, NodeConfig};
/// use xcfx_rpc::RpcService;
///
/// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
/// let mut config = NodeConfig::default();
/// config.mining = MiningMode::Manual;
/// let node = RpcService::start(config).await?;
/// let info = node.info().await?;
/// println!("Core chain ID: {}", info.chain_ids().chain_id);
///
/// let closed = node.close();
/// drop(node);
/// closed.await?;
/// # Ok(())
/// # }
/// ```
pub struct RpcService {
  node: NodeService,
  handle: RpcHandle,
}

/// A connection factory without ownership of the node or its IO runtime.
#[derive(Clone)]
pub(crate) struct RpcHandle {
  pub(crate) node: NodeHandle,
  commands: mpsc::Sender<Command>,
  disconnects: mpsc::UnboundedSender<ConnectionId>,
  next_connection: Arc<AtomicU64>,
}

impl RpcService {
  /// Starts a node with its own execution thread and IO runtime.
  /// The caller does not need to keep a Tokio runtime running for the instance.
  /// Dropping the startup future initiates cleanup of resources already created.
  ///
  /// # Errors
  ///
  /// Configuration, account, genesis, fork or service failures are returned after
  /// startup cleanup completes; no partially initialized service is returned.
  pub async fn start(config: NodeConfig) -> Result<Self, NodeStartError> {
    let logging = config.logging.then(|| LogSettings {
      color: config.log_color,
      label: config.log_label.clone(),
    });
    let (commands, receiver) = mpsc::channel(INGRESS_CAPACITY);
    let (disconnects, disconnect_receiver) = mpsc::unbounded_channel();
    let node = NodeService::start_with_io(config, move |node, facts| {
      run(node, facts, receiver, disconnect_receiver, logging)
    })
    .await?;
    Ok(Self {
      handle: RpcHandle {
        node: node.handle(),
        commands,
        disconnects,
        next_connection: Arc::new(AtomicU64::new(1)),
      },
      node,
    })
  }

  /// Opens an in-process connection to one Space. Responses and subscription
  /// notifications share its single ordered output.
  ///
  /// # Errors
  ///
  /// Returns the existing request error if the instance is closing or has failed.
  pub async fn connect(&self, space: Space) -> Result<Connection, RequestError> {
    self.handle.connect(space, true).await
  }

  /// Executes a single in-process JSON-RPC message on one Space without notifications.
  ///
  /// # Errors
  ///
  /// Returns the existing request error if the instance is closing or has failed.
  pub async fn request(
    &self,
    space: Space,
    payload: Vec<u8>,
  ) -> Result<Option<String>, RequestError> {
    self.handle.request(space, payload).await
  }

  #[cfg(feature = "server")]
  pub(crate) fn handle(&self) -> RpcHandle {
    self.handle.clone()
  }

  /// Captures effective settings and chain positions in one worker operation.
  ///
  /// # Errors
  ///
  /// Returns the existing request error if the instance is closing or has failed.
  pub async fn info(&self) -> Result<NodeInfo, RequestError> {
    self.node.info().await
  }

  /// Atomically saves the current state and returns the actual output path.
  ///
  /// With no path this uses the configured dump target.
  pub fn dump_state(
    &self,
    path: Option<PathBuf>,
  ) -> impl Future<Output = Result<PathBuf, StateDumpError>> + Send + 'static + use<> {
    self.node.dump_state(path)
  }

  /// Stops admission immediately and returns an independently owned cleanup wait.
  /// Dropping the wait does not stop cleanup; repeated calls share its result.
  ///
  /// # Errors
  ///
  /// Returns a retained instance failure or an error encountered during cleanup.
  pub fn close(&self) -> impl Future<Output = Result<(), NodeError>> + Send + 'static + use<> {
    self.node.close()
  }
}

impl RpcHandle {
  pub(crate) async fn connect(
    &self,
    space: Space,
    notifications: bool,
  ) -> Result<Connection, RequestError> {
    self.node.check_ready()?;
    let id = self
      .next_connection
      .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
      .expect("connection ID space exhausted");
    Connection::new(
      ConnectionId(id),
      space,
      notifications,
      self.node.clone(),
      self.commands.clone(),
      self.disconnects.clone(),
    )
    .await
  }

  pub(crate) async fn request(
    &self,
    space: Space,
    payload: Vec<u8>,
  ) -> Result<Option<String>, RequestError> {
    let connection = self.connect(space, false).await?;
    connection.request(payload).await
  }
}

pub(super) enum Command {
  Connect {
    handle: ConnectionHandle,
    output: OutboundSender,
    notifications: bool,
  },
  Request {
    request: RequestGuard,
    payload: Vec<u8>,
    accepted: oneshot::Sender<()>,
  },
}

/// Identity, completed slots, and cancellation outlive both kinds of async task.
struct InFlightRequest {
  request: RequestGuard,
  calls: HashMap<usize, Cancellation>,
  dispatch: MessageDispatch,
  completions: usize,
}

enum CompletionTask {
  Wait(CallId),
  Observation(CallId),
}

impl CompletionTask {
  fn call(&self) -> CallId {
    match self {
      Self::Wait(call) | Self::Observation(call) => *call,
    }
  }
}

struct Dispatcher {
  logger: Option<Logger>,
  node: NodeHandle,
  connections: Connections,
  pending: HashMap<MessageId, InFlightRequest>,
  executions: JoinSet<ExecutionResult>,
  execution_messages: HashMap<TaskId, MessageId>,
  completions: JoinSet<RpcResult>,
  completion_calls: HashMap<TaskId, CompletionTask>,
  changes: watch::Sender<()>,
}

async fn run(
  node: NodeHandle,
  mut facts: NodeEvents,
  mut commands: mpsc::Receiver<Command>,
  mut disconnects: mpsc::UnboundedReceiver<ConnectionId>,
  logging: Option<LogSettings>,
) {
  let (changes, _) = watch::channel(());
  let logger = match facts.recv().await {
    Some(NodeEvent::Ready { network }) => {
      logging.and_then(|settings| Logger::new(settings, network))
    }
    None => None,
    Some(_) => unreachable!("startup metadata precedes all Runtime facts"),
  };
  let mut dispatcher = Dispatcher {
    logger,
    node: node.clone(),
    connections: Connections::default(),
    pending: HashMap::new(),
    executions: JoinSet::new(),
    execution_messages: HashMap::new(),
    completions: JoinSet::new(),
    completion_calls: HashMap::new(),
    changes,
  };
  let mut stopping = false;
  let mut facts_open = true;
  let mut commands_open = true;
  let mut disconnects_open = true;
  while facts_open
    || commands_open
    || !dispatcher.executions.is_empty()
    || !dispatcher.completions.is_empty()
  {
    tokio::select! {
      _ = node.stopped(), if !stopping => {
        stopping = true;
        dispatcher.drain_ingress(&mut commands);
        commands_open = false;
      }
      event = facts.recv(), if facts_open => {
        match event {
          Some(event) => dispatcher.consume(event),
          None => {
            facts_open = false;
            if node.check_ready().is_ok() {
              node.fail_io_service(None);
            }
            stopping = true;
            dispatcher.drain_ingress(&mut commands);
            commands_open = false;
            for active in dispatcher.pending.values_mut() {
              active.dispatch.close_observations();
            }
          }
        }
      }
      command = commands.recv(), if commands_open => {
        match command {
          Some(command) => dispatcher.accept(command, stopping),
          None => {
            commands_open = false;
            if node.check_ready().is_ok() {
              node.fail_io_service(None);
            }
          }
        }
      }
      connection = disconnects.recv(), if disconnects_open => {
        match connection {
          Some(id) => dispatcher.connections.remove(id),
          None => disconnects_open = false,
        }
      }
      result = dispatcher.executions.join_next_with_id(), if !dispatcher.executions.is_empty() => {
        dispatcher.executed(result.expect("an active execution task completes"));
      }
      result = dispatcher.completions.join_next_with_id(), if !dispatcher.completions.is_empty() => {
        dispatcher.completed(result.expect("an active response task completes"));
      }
    }
  }
  assert!(
    dispatcher.pending.is_empty(),
    "all accepted requests have completed"
  );
  // Shutdown never waits for transports to consume their retained responses.
  dispatcher.connections.close();
}

impl Dispatcher {
  fn drain_ingress(&mut self, commands: &mut mpsc::Receiver<Command>) {
    commands.close();
    // Lifecycle::admit cannot publish after stop. A suspended producer may still
    // own a reserved channel slot, so recv().await would delay shutdown forever.
    while let Ok(command) = commands.try_recv() {
      self.accept(command, true);
    }
  }

  fn consume(&mut self, event: NodeEvent) {
    if let NodeEvent::HistoryChanged { network, .. } = &event {
      if let Some(logger) = &mut self.logger {
        logger.set_network(*network);
      }
      self.connections.set_network(*network);
    }
    if let Some(logger) = &self.logger {
      logger.event(&event);
    }
    match event {
      NodeEvent::Ready { .. }
      | NodeEvent::HiddenWhitelistRead(_)
      | NodeEvent::StateSaveFailed(_)
      | NodeEvent::MiningFailed { .. } => {}
      NodeEvent::BlockAccepted { call, block } => {
        self.connections.block_accepted(&block, call.message);
      }
      NodeEvent::Committed { cause, outcome } => {
        self.changes.send_replace(());
        let message = match cause {
          MiningCause::Manual(call) => Some(call.message),
          MiningCause::Automatic(message) => Some(message),
          MiningCause::Interval => None,
        };
        self.connections.chain_changed(outcome.change(), message);
      }
      NodeEvent::HistoryChanged { call, change, .. } => {
        self.changes.send_replace(());
        self.connections.chain_changed(&change, Some(call.message));
      }
      NodeEvent::TransactionInserted { call, transaction } => {
        self
          .connections
          .transaction_inserted(&transaction, call.message);
      }
      NodeEvent::Observation { call, result } => {
        let applied = catch_unwind(AssertUnwindSafe(|| {
          let active = self
            .pending
            .get_mut(&call.message)
            .expect("an observation's request outlives its marker");
          let connection = self
            .connections
            .observation(active.request.connection().id, call.message);
          let result = result
            .map_err(|error| super::logs::query_error(active.request.connection().space, error));
          active.dispatch.observe(call.index, connection, result, || {
            self.node.fail_io_service(None)
          });
        }));
        if applied.is_err() {
          self.node.fail_io_service(None);
        }
      }
    }
  }

  fn accept(&mut self, command: Command, stopping: bool) {
    match command {
      Command::Connect {
        handle,
        output,
        notifications,
      } => {
        if stopping || self.node.check_ready().is_err() {
          handle.close();
        } else {
          self.connections.insert(handle, output, notifications);
        }
      }
      Command::Request {
        request,
        payload,
        accepted,
      } => {
        self.request(request, payload, accepted);
      }
    }
  }

  fn request(&mut self, request: RequestGuard, payload: Vec<u8>, accepted: oneshot::Sender<()>) {
    // Before parsing succeeds there is no established response identity.
    let parsed = catch_unwind(AssertUnwindSafe(|| Request::parse(&payload))).unwrap_or_else(|_| {
      self.node.fail_io_service(None);
      Err(RpcResponse::new(Id::Null, Err(RpcError::internal())))
    });
    let parsed = match parsed {
      Ok(parsed) => parsed,
      Err(error) => {
        let _ = accepted.send(());
        if let Some(logger) = &self.logger
          && let Some(failure) = error.error()
        {
          logger.rpc_error(request.connection().space, None, failure);
        }
        let response = Some(Response::Single(error));
        self.complete_response(request, None, response);
        return;
      }
    };
    let mut dispatch =
      MessageDispatch::new(parsed, request.connection().space, self.logger.clone());
    let rejection = if request.cancellation().is_cancelled() {
      Some(RequestError::Cancelled)
    } else {
      self.node.check_ready().err().map(RequestError::from)
    };
    if let Some(error) = rejection {
      dispatch.reject(&error);
      let _ = accepted.send(());
      let response = dispatch.into_response();
      self.complete_response(request, None, response);
      return;
    }
    let work = catch_unwind(AssertUnwindSafe(|| dispatch.prepare())).unwrap_or_else(|_| {
      self.node.fail_io_service(None);
      // No work was admitted. Completed protocol results and every ID survive.
      Vec::new()
    });
    if work.is_empty() {
      let _ = accepted.send(());
      let response = dispatch.into_response();
      self.complete_response(request, None, response);
      return;
    }
    let execution = self.node.request(work, request.cancellation().clone());
    let message = execution.id();
    let calls: HashMap<_, _> = execution.call_cancellations().collect();
    self.connections.begin(request.connection().id, message);
    let task = self.executions.spawn(execution.execute());
    self.execution_messages.insert(task.id(), message);
    self.pending.insert(
      message,
      InFlightRequest {
        request,
        calls,
        dispatch,
        completions: 0,
      },
    );
    let _ = accepted.send(());
  }

  fn executed(&mut self, result: Result<(TaskId, ExecutionResult), JoinError>) {
    let (id, outcome) = match result {
      Ok(result) => result,
      Err(error) => {
        let id = error.id();
        let source = Some(Arc::new(error));
        self.node.fail_io_service(source.clone());
        (id, Err(NodeError::IoServiceStopped(source).into()))
      }
    };
    let message = self
      .execution_messages
      .remove(&id)
      .expect("an execution task retains its message identity");
    let active = self
      .pending
      .get_mut(&message)
      .expect("an executing request is registered");
    let converted = catch_unwind(AssertUnwindSafe(|| match outcome {
      Ok(results) => active.dispatch.complete(results),
      Err(error) => {
        active.dispatch.reject(&error);
        Vec::new()
      }
    }));
    let waiting = converted.unwrap_or_else(|_| {
      self.node.fail_io_service(None);
      active
        .dispatch
        .reject(&NodeError::IoServiceStopped(None).into());
      Vec::new()
    });
    active.completions = waiting.len();
    if waiting.is_empty() {
      self.finish(message);
      return;
    }
    for (index, response) in waiting {
      self.start_completion(CallId { message, index }, response);
    }
  }

  fn start_completion(&mut self, call: CallId, response: PendingResponse) {
    let (task, owner) = match response {
      PendingResponse::Wait(complete) => {
        let active = self
          .pending
          .get(&call.message)
          .expect("a waiting request is registered");
        let cancellation = active.request.cancellation().clone();
        let call_cancellation = active
          .calls
          .get(&call.index)
          .expect("a waiting call has cancellation")
          .clone();
        let node = self.node.clone();
        let context = CompletionContext::new(node.clone(), self.changes.subscribe());
        let task = self.completions.spawn(async move {
          tokio::select! {
            biased;
            _ = node.stopped() => {
              let error = node.check_ready().expect_err("a stopped node is unavailable");
              Err(RpcError::from(&RequestError::Node(error)))
            }
            _ = cancellation.cancelled() => Err(RpcError::from(&RequestError::Cancelled)),
            _ = call_cancellation.cancelled() => Err(RpcError::from(&RequestError::Cancelled)),
            result = async move { complete(context).await } => result,
          }
        });
        (task, CompletionTask::Wait(call))
      }
      PendingResponse::Observation(response) => {
        // Worker success means the operation crossed its start boundary. Even
        // stop cannot skip its marker; draining facts supplies this result.
        let task = self.completions.spawn(async move {
          response
            .await
            .expect("a started observation delivers its outcome")
        });
        (task, CompletionTask::Observation(call))
      }
    };
    self.completion_calls.insert(task.id(), owner);
  }

  fn completed(&mut self, result: Result<(TaskId, RpcResult), JoinError>) {
    let id = match &result {
      Ok((id, _)) => *id,
      Err(error) => error.id(),
    };
    let owner = self
      .completion_calls
      .remove(&id)
      .expect("a completion task retains its call identity");
    let call = owner.call();
    let response = match result {
      Ok((_, response)) => response,
      Err(error) => {
        let isolated = matches!(&owner, CompletionTask::Wait(_)) && error.is_panic();
        if !isolated {
          // Observation delivery and unexpected task cancellation belong to
          // shared protocol supervision, not the request-local panic boundary.
          self.node.fail_io_service(Some(Arc::new(error)));
        }
        Err(RpcError::internal())
      }
    };
    let active = self
      .pending
      .get_mut(&call.message)
      .expect("a completing request is registered");
    active.dispatch.complete_waiting(call.index, response);
    active.completions = active
      .completions
      .checked_sub(1)
      .expect("a completion was outstanding");
    if active.completions == 0 {
      self.finish(call.message);
    }
  }

  fn finish(&mut self, message: MessageId) {
    let active = self
      .pending
      .remove(&message)
      .expect("a finished request owns its response");
    assert_eq!(active.completions, 0, "all response tasks have completed");
    let response = active.dispatch.into_response();
    self.complete_response(active.request, Some(message), response);
  }

  fn complete_response(
    &mut self,
    request: RequestGuard,
    message: Option<MessageId>,
    response: Option<Response>,
  ) {
    let text = serialize_response(response);
    self.connections.complete(request, message, text);
  }
}

fn serialize_response(response: Option<Response>) -> Option<String> {
  response.map(|response| {
    serde_json::to_string(&response).expect("RPC responses contain serializable JSON values")
  })
}

#[cfg(test)]
mod tests {
  use cfx_addr::{EncodingOptions, Network, cfx_addr_decode, cfx_addr_encode};
  use cfx_types::Space;
  use serde_json::{Value, json};

  use super::RpcService;
  use xcfx_node::{AccountSource, MnemonicAccountConfig, NodeConfig};

  async fn call(service: &RpcService, space: Space, method: &str, params: Value) -> Value {
    let payload = serde_json::to_vec(&json!({
      "jsonrpc": "2.0",
      "id": 1,
      "method": method,
      "params": params,
    }))
    .expect("request should serialize");
    let raw = service
      .request(space, payload)
      .await
      .expect("request should succeed")
      .expect("request with id should return a response");
    serde_json::from_str(&raw).expect("response should be valid JSON")
  }

  #[tokio::test(flavor = "current_thread")]
  async fn dispatches_core_dev_and_espace_requests_in_process() {
    let mut config = NodeConfig::default();
    config.accounts.source = AccountSource::Mnemonic(MnemonicAccountConfig {
      count: 1,
      ..Default::default()
    });
    let service = RpcService::start(config)
      .await
      .expect("rpc service should start");

    let accounts = call(&service, Space::Native, "cfx_accounts", json!([])).await;
    let account = accounts["result"][0]
      .as_str()
      .expect("default node should expose Core accounts")
      .to_owned();
    let decoded = cfx_addr_decode(&account).expect("Core account should be valid CIP-37");
    let wrong_network = cfx_addr_encode(
      &decoded.parsed_address_bytes,
      Network::Main,
      EncodingOptions::QrCode,
    )
    .expect("encoding mainnet address should succeed");

    let bad_core = call(
      &service,
      Space::Native,
      "cfx_getBalance",
      json!([wrong_network]),
    )
    .await;
    assert_eq!(bad_core["error"]["code"], json!(-32602));

    let bad_dev = call(
      &service,
      Space::Native,
      "xcfx_setBalance",
      json!([wrong_network, "0x1234"]),
    )
    .await;
    assert_eq!(bad_dev["error"]["code"], json!(-32602));

    let set_balance = call(
      &service,
      Space::Native,
      "xcfx_setBalance",
      json!([account, "0x1234"]),
    )
    .await;
    assert_eq!(set_balance["result"], Value::Null);

    let balance = call(&service, Space::Native, "cfx_getBalance", json!([account])).await;
    assert_eq!(balance["result"], json!("0x1234"));

    let espace_block = call(&service, Space::Ethereum, "eth_blockNumber", json!([])).await;
    assert_eq!(espace_block["result"], json!("0x1"));

    let missing_tracer = call(
      &service,
      Space::Ethereum,
      "debug_traceBlockByNumber",
      json!(["latest"]),
    )
    .await;
    assert_eq!(missing_tracer["error"]["code"], json!(-32602));

    let closed = service.close();
    drop(service);
    closed.await.expect("rpc service should close cleanly");
  }
}
