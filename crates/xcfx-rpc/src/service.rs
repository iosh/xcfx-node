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
    CancelOnDrop, Connection, ConnectionHandle, ConnectionId, Connections, OutboundSender,
    RequestGuard,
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
    self.handle.connect(space).await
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
  pub(crate) async fn connect(&self, space: Space) -> Result<Connection, RequestError> {
    self.node.check_ready()?;
    let id = self
      .next_connection
      .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
      .expect("connection ID space exhausted");
    Connection::new(
      ConnectionId(id),
      space,
      self.node.clone(),
      self.commands.clone(),
      self.disconnects.clone(),
    )
    .await
  }

  /// Submits one connectionless JSON-RPC message directly on ingress, avoiding
  /// per-request connection registration, outbound queue allocation, and disconnect cleanup.
  pub(crate) async fn request(
    &self,
    space: Space,
    payload: Vec<u8>,
  ) -> Result<Option<String>, RequestError> {
    let permit = tokio::select! {
      biased;
      _ = self.node.stopped() => {
        return Err(
          self
            .node
            .check_ready()
            .expect_err("a stopped node is unavailable")
            .into(),
        );
      }
      permit = self.commands.reserve() => permit.map_err(|_| self.service_error())?,
    };
    let cancellation = Cancellation::default();
    let mut pending = CancelOnDrop::new(cancellation.clone());
    let (reply, response) = oneshot::channel();
    let request = RequestGuard::once(space, cancellation.clone(), reply);
    self.node.admit(
      permit,
      Command::Request {
        request,
        payload,
        accepted: None,
      },
      Some(&cancellation),
    )?;
    let outcome = response.await.map_err(|_| self.service_error())?;
    pending.disarm();
    Ok(outcome)
  }

  fn service_error(&self) -> RequestError {
    self
      .node
      .check_ready()
      .err()
      .unwrap_or(NodeError::IoServiceStopped(None))
      .into()
  }
}

pub(super) enum Command {
  Connect {
    handle: ConnectionHandle,
    output: OutboundSender,
  },
  Request {
    request: RequestGuard,
    payload: Vec<u8>,
    accepted: Option<oneshot::Sender<()>>,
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
          let Some(active) = self.pending.get_mut(&call.message) else {
            return;
          };
          let connection = self
            .connections
            .observation(active.request.connection_id(), call.message);
          let result =
            result.map_err(|error| super::logs::query_error(active.request.space(), error));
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
      Command::Connect { handle, output } => {
        if stopping || self.node.check_ready().is_err() {
          handle.close();
        } else {
          self.connections.insert(handle, output);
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

  fn request(
    &mut self,
    request: RequestGuard,
    payload: Vec<u8>,
    accepted: Option<oneshot::Sender<()>>,
  ) {
    let space = request.space();
    // Before parsing succeeds there is no established response identity.
    let parsed = catch_unwind(AssertUnwindSafe(|| Request::parse(&payload))).unwrap_or_else(|_| {
      self.node.fail_io_service(None);
      Err(RpcResponse::new(Id::Null, Err(RpcError::internal())))
    });
    let parsed = match parsed {
      Ok(parsed) => parsed,
      Err(error) => {
        acknowledge(accepted);
        if let Some(logger) = &self.logger
          && let Some(failure) = error.error()
        {
          logger.rpc_error(space, None, failure);
        }
        let response = Some(Response::Single(error));
        self.complete_response(request, None, response);
        return;
      }
    };
    let mut dispatch = MessageDispatch::new(parsed, space, self.logger.clone());
    let rejection = if request.cancellation().is_cancelled() {
      Some(RequestError::Cancelled)
    } else {
      self.node.check_ready().err().map(RequestError::from)
    };
    if let Some(error) = rejection {
      dispatch.reject(&error);
      acknowledge(accepted);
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
      acknowledge(accepted);
      let response = dispatch.into_response();
      self.complete_response(request, None, response);
      return;
    }
    let execution = self.node.request(work, request.cancellation().clone());
    let message = execution.id();
    let calls: HashMap<_, _> = execution.call_cancellations().collect();
    self.connections.begin(request.connection_id(), message);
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
    acknowledge(accepted);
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
        let node = self.node.clone();
        // Worker success means the operation crossed its start boundary. Even
        // stop cannot skip its marker; draining facts supplies this result.
        // If the fact stream ended prematurely due to a service failure, map it
        // cleanly instead of panicking inside the completion task.
        let task = self.completions.spawn(async move {
          match response.await {
            Ok(result) => result,
            Err(_) => {
              let error = node
                .check_ready()
                .err()
                .unwrap_or(NodeError::IoServiceStopped(None));
              Err(RpcError::from(&RequestError::Node(error)))
            }
          }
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

fn acknowledge(accepted: Option<oneshot::Sender<()>>) {
  if let Some(accepted) = accepted {
    let _ = accepted.send(());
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
  use cfx_types::{Space, U256};
  use serde_json::{Value, json};

  use super::RpcService;
  use xcfx_node::{AccountSource, MiningMode, MnemonicAccountConfig, NodeConfig};

  async fn start_service(mining: MiningMode) -> RpcService {
    let mut config = NodeConfig {
      mining,
      ..Default::default()
    };
    config.accounts.source = AccountSource::Mnemonic(MnemonicAccountConfig {
      count: 1,
      ..Default::default()
    });
    RpcService::start(config)
      .await
      .expect("rpc service should start")
  }

  async fn close_service(service: RpcService) {
    let closed = service.close();
    drop(service);
    closed.await.expect("rpc service should close cleanly");
  }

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

  fn assert_invalid_params_contains(response: &Value, expected: &str) {
    assert_eq!(response["error"]["code"], json!(-32602));
    let message = response["error"]["message"]
      .as_str()
      .expect("error message");
    assert!(
      message.contains(expected),
      "expected {message:?} to contain {expected:?}"
    );
    assert!(
      !message.contains("at line"),
      "unexpected params-slice offset in {message:?}"
    );
  }

  #[tokio::test(flavor = "current_thread")]
  async fn dispatches_core_dev_and_espace_requests_in_process() {
    let service = start_service(MiningMode::Auto).await;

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

    close_service(service).await;
  }

  #[tokio::test(flavor = "current_thread")]
  async fn core_trace_keeps_gas_transfers_when_creation_reverts() {
    let service = start_service(MiningMode::Auto).await;
    let core = |method, params| call(&service, Space::Native, method, params);
    let tx = core(
      "cfx_sendTransaction",
      json!([{ "data": "0x60006000fd", "gas": "0x186a0", "storageLimit": "0x0" }]),
    )
    .await;
    let hash = tx["result"].as_str().expect("Core transaction hash");

    let response = core("trace_transaction", json!([hash])).await;
    let traces = response["result"].as_array().expect("Core trace");
    let [charge, create, result, refund] = traces.as_slice() else {
      panic!("unexpected creation trace: {traces:?}");
    };
    assert_eq!(charge["action"]["toPocket"], "gas_payment");
    assert_eq!(charge["valid"], true);
    assert_eq!(create["type"], "create");
    assert_eq!(create["valid"], false);
    assert_eq!(result["action"]["outcome"], "reverted");
    assert_eq!(result["valid"], false);
    assert_eq!(refund["action"]["fromPocket"], "gas_payment");
    assert_eq!(refund["valid"], true);

    let receipt = core("cfx_getTransactionReceipt", json!([hash])).await;
    let amount =
      |value: &Value| serde_json::from_value::<U256>(value.clone()).expect("drip amount");
    assert_eq!(
      amount(&charge["action"]["value"]) - amount(&refund["action"]["value"]),
      amount(&receipt["result"]["gasFee"])
    );
    close_service(service).await;
  }

  #[tokio::test(flavor = "current_thread")]
  async fn core_block_trace_preserves_skipped_positions_in_a_mixed_block() {
    let service = start_service(MiningMode::Manual).await;
    let core = |method, params| call(&service, Space::Native, method, params);
    core("xcfx_mine", json!([4])).await;
    let parent = &core("cfx_getBestBlockHash", json!([])).await["result"];
    let account = &core("cfx_accounts", json!([])).await["result"][0];
    let transfer = |nonce| json!({ "to": account, "nonce": nonce });
    let espace = call(
      &service,
      Space::Ethereum,
      "eth_signTransaction",
      json!([{ "to": "0x1111111111111111111111111111111111111111" }]),
    )
    .await;
    let side = &core(
      "xcfx_createBlock",
      json!([{
        "parent": parent,
        "transactions": [espace["result"], transfer("0x1"), transfer("0x0")]
      }]),
    )
    .await["result"];
    let pivot = &core(
      "xcfx_createBlock",
      json!([{ "parent": parent, "referees": [side], "transactions": [transfer("0x1")] }]),
    )
    .await["result"];
    core("xcfx_setPivot", json!([pivot])).await;

    let block = core("cfx_getBlockByHash", json!([side, false])).await;
    let hashes = &block["result"]["transactions"];
    let trace = &core("trace_block", json!([side])).await["result"];
    assert_eq!(&trace["epochHash"], pivot);
    assert_eq!(trace["epochNumber"], "0x5");
    assert_eq!(&trace["blockHash"], side);
    let groups = trace["transactionTraces"].as_array().expect("Core groups");
    assert_eq!(groups.len(), 2);
    assert_eq!(
      groups[0],
      json!({ "transactionHash": hashes[0], "transactionPosition": "0x0", "traces": [] })
    );
    assert_eq!(groups[1]["transactionHash"], hashes[1]);
    assert_eq!(groups[1]["transactionPosition"], "0x1");
    assert_eq!(groups[1]["traces"][1]["type"], "call");

    let by_hash = core("trace_transaction", json!([hashes[0]])).await;
    assert_eq!(&by_hash["result"][0]["blockHash"], pivot);
    close_service(service).await;
  }

  #[tokio::test(flavor = "current_thread")]
  async fn core_traces_distinguish_genesis_from_empty_and_future_epochs() {
    let service = start_service(MiningMode::Manual).await;
    let core = |method, params| call(&service, Space::Native, method, params);

    let genesis = &core("cfx_getBlockByEpochNumber", json!(["0x0", false])).await["result"];
    let hash = genesis["hash"].as_str().expect("genesis block hash");
    let transaction = core("trace_transaction", json!([genesis["transactions"][0]])).await;
    assert_eq!(transaction.get("result"), Some(&Value::Null));
    let block = core("trace_block", json!([hash])).await;
    assert_eq!(block.get("result"), Some(&Value::Null));
    let epoch = core("trace_epoch", json!(["earliest"])).await;
    assert_eq!(
      epoch["error"],
      json!({
        "code": -32016,
        "message": format!("Error processing request: Filter error: Unable to identify block {hash}")
      })
    );

    let future = core("trace_epoch", json!(["0x1"])).await;
    assert_eq!(future.get("result"), Some(&Value::Null));

    core("xcfx_mine", json!([1])).await;
    let empty = core("trace_epoch", json!(["0x1"])).await;
    assert_eq!(
      empty["result"],
      json!({ "cfxTraces": [], "ethTraces": [], "mirrorAddressMap": {} })
    );
    close_service(service).await;
  }

  #[tokio::test(flavor = "current_thread")]
  async fn core_epoch_trace_preserves_block_local_and_projected_positions() {
    const CROSS_SPACE_CALL: &str = "net201029:aaejuaaaaaaaaaaaaaaaaaaaaaaaaaaaa2513we8at";
    const TRANSFER_EVM_SELECTOR: &str = "0xda8d5daf";

    let service = start_service(MiningMode::Manual).await;
    let core = |method, params| call(&service, Space::Native, method, params);
    let espace = |method, params| call(&service, Space::Ethereum, method, params);
    core("xcfx_mine", json!([4])).await;
    let parent = &core("cfx_getBestBlockHash", json!([])).await["result"];
    let recipient = "0x1111111111111111111111111111111111111111";
    let transfer_evm = |nonce| {
      json!({
        "to": CROSS_SPACE_CALL, "nonce": nonce,
        "data": format!("{TRANSFER_EVM_SELECTOR}{:0<64}", &recipient[2..]),
        "value": "0x1", "gas": "0xf4240", "storageLimit": "0x0"
      })
    };
    let reverted_creation = espace(
      "eth_signTransaction",
      json!([{ "data": "0x602a6000526001601ffd", "gas": "0x186a0" }]),
    )
    .await;
    let side = &core(
      "xcfx_createBlock",
      json!([{ "parent": parent, "transactions": [transfer_evm("0x0"), reverted_creation["result"]] }]),
    )
    .await["result"];
    let pivot = &core(
      "xcfx_createBlock",
      json!([{ "parent": parent, "referees": [side], "transactions": [transfer_evm("0x1")] }]),
    )
    .await["result"];
    core("xcfx_setPivot", json!([pivot])).await;

    let block = espace("eth_getBlockByHash", json!([pivot, false])).await;
    let hashes = block["result"]["transactions"]
      .as_array()
      .expect("eSpace transaction hashes");
    let response = espace("trace_block", json!([pivot])).await;
    let traces = response["result"].as_array().expect("eSpace block traces");
    let [
      side_funding,
      side_transfer,
      creation,
      pivot_funding,
      pivot_transfer,
    ] = traces.as_slice()
    else {
      panic!("expected a creation between two pairs of phantom calls: {traces:?}");
    };
    assert_eq!(creation["error"], "Reverted");
    assert_eq!(creation["result"]["code"], "0x2a");
    for (index, trace) in traces.iter().enumerate() {
      assert_eq!(trace["transactionPosition"], index);
      assert_eq!(trace["transactionHash"], hashes[index]);
      let single = espace("trace_transaction", json!([hashes[index]])).await;
      assert_eq!(single["result"], json!([trace]));
    }

    let epoch = &core("trace_epoch", json!(["latest_mined"])).await["result"];
    assert_eq!(epoch["ethTraces"], response["result"]);
    let mut core_traces = Vec::new();
    for (block_hash, funding, transfer) in [
      (side, side_funding, side_transfer),
      (pivot, pivot_funding, pivot_transfer),
    ] {
      assert_eq!(funding["action"]["from"], json!(cfx_types::Address::zero()));
      assert_eq!(transfer["action"]["to"], recipient);
      let mirror = transfer["action"]["from"].as_str().expect("mapped caller");
      let block = core("cfx_getBlockByHash", json!([block_hash, false])).await;
      let hash = &block["result"]["transactions"][0];
      let source = core("trace_transaction", json!([hash])).await;
      let actions = source["result"].as_array().expect("Core transaction trace");
      let call = actions
        .iter()
        .find(|trace| trace["type"] == "call")
        .expect("Core cross-space call");
      assert_eq!(&call["epochHash"], pivot);
      assert_eq!(&call["blockHash"], block_hash);
      assert_eq!(&call["transactionHash"], hash);
      assert_eq!(call["transactionPosition"], "0x0");
      assert_eq!(
        epoch["mirrorAddressMap"],
        json!({ (mirror): call["action"]["from"] })
      );
      core_traces.extend_from_slice(actions);
    }
    assert_eq!(epoch["cfxTraces"], Value::Array(core_traces));
    close_service(service).await;
  }

  #[tokio::test(flavor = "current_thread")]
  async fn espace_traces_at_the_deferred_state_boundary() {
    let service = start_service(MiningMode::Manual).await;
    let espace = |method, params| call(&service, Space::Ethereum, method, params);
    let recipient = "0x1111111111111111111111111111111111111111";
    let tx = espace(
      "eth_sendTransaction",
      json!([{ "to": recipient, "value": "0x1" }]),
    )
    .await;
    let hash = tx["result"].as_str().expect("eSpace transaction hash");
    let geth_transaction = || {
      espace(
        "debug_traceTransaction",
        json!([hash, { "tracer": "callTracer" }]),
      )
    };
    let geth_block = || {
      espace(
        "debug_traceBlockByNumber",
        json!(["0x5", { "tracer": "noopTracer" }]),
      )
    };

    espace("xcfx_mine", json!([8])).await;
    let parity = espace("trace_transaction", json!([hash])).await;
    assert_eq!(parity["result"][0]["transactionHash"], hash);
    assert_eq!(parity["result"][0]["blockNumber"], 5);

    let not_visible = json!({
      "code": -32016,
      "message": "Error processing request: Msg error detail: Specified epoch 5 is not executed, \
                  the latest state epoch is 4"
    });
    assert_eq!(geth_transaction().await["error"], not_visible);
    assert_eq!(geth_block().await["error"], not_visible);

    espace("xcfx_mine", json!([1])).await;
    assert_eq!(geth_transaction().await["result"]["to"], recipient);
    assert_eq!(
      geth_block().await["result"],
      json!([{ "txHash": hash, "result": {} }])
    );

    close_service(service).await;
  }

  #[tokio::test(flavor = "current_thread")]
  async fn protocol_envelopes_and_param_validation() {
    let service = start_service(MiningMode::Manual).await;

    // Raw numeric IDs survive serialization verbatim; empty batches are invalid requests;
    // pure notifications return no body; mixed batches preserve order and drop notifications.
    let big_id_raw = service
      .request(
        Space::Ethereum,
        br#"{"jsonrpc":"2.0","id":9007199254740993,"method":"eth_syncing"}"#.to_vec(),
      )
      .await
      .expect("request should succeed")
      .expect("request with id should reply");
    assert!(big_id_raw.contains(r#""id":9007199254740993"#));

    let empty_batch: Value = serde_json::from_str(
      &service
        .request(Space::Ethereum, b"[]".to_vec())
        .await
        .expect("request should succeed")
        .expect("empty batch returns invalid request"),
    )
    .expect("valid json");
    assert_eq!(empty_batch["error"]["code"], json!(-32600));

    let notification = service
      .request(
        Space::Ethereum,
        br#"{"jsonrpc":"2.0","method":"eth_syncing"}"#.to_vec(),
      )
      .await
      .expect("notification should succeed");
    assert!(notification.is_none());

    let batch: Value = serde_json::from_str(
      &service
        .request(
          Space::Ethereum,
          br#"[
            {"jsonrpc":"2.0","id":1,"method":"eth_syncing"},
            {"jsonrpc":"2.0","method":"eth_blockNumber"},
            {"jsonrpc":"2.0","id":"u","method":"unknown_method","params":"not-an-array"}
          ]"#
            .to_vec(),
        )
        .await
        .expect("batch should succeed")
        .expect("batch with ids should reply"),
    )
    .expect("valid json");
    let batch = batch.as_array().expect("batch response should be an array");
    assert_eq!(batch.len(), 2);
    assert_eq!(batch[0]["id"], json!(1));
    assert_eq!(batch[0]["result"], json!(false));
    assert_eq!(batch[1]["id"], json!("u"));
    assert_eq!(batch[1]["error"]["code"], json!(-32601));

    // Connectionless requests reject subscriptions without taking down the node.
    let no_sub = call(
      &service,
      Space::Ethereum,
      "eth_subscribe",
      json!(["newHeads"]),
    )
    .await;
    assert_eq!(no_sub["error"]["code"], json!(-32601));
    let no_unsub = call(&service, Space::Ethereum, "eth_unsubscribe", json!(["0x1"])).await;
    assert_eq!(no_unsub["result"], json!(false));

    // debug_traceBlockByNumber must reject block hashes as -32602 without panicking.
    let sample_hash = "0x1111111111111111111111111111111111111111111111111111111111111111";
    for bad_block in [json!(sample_hash), json!({ "blockHash": sample_hash })] {
      let response = call(
        &service,
        Space::Ethereum,
        "debug_traceBlockByNumber",
        json!([bad_block, { "tracer": "callTracer" }]),
      )
      .await;
      assert_eq!(response["error"]["code"], json!(-32602));
    }

    // Parameter decode failures preserve actionable detail without bogus slice offsets.
    let empty_tracer_opts = call(
      &service,
      Space::Ethereum,
      "debug_traceTransaction",
      json!([sample_hash, {}]),
    )
    .await;
    assert_invalid_params_contains(&empty_tracer_opts, "callTracer");

    let noop = call(
      &service,
      Space::Ethereum,
      "debug_traceTransaction",
      json!([sample_hash, { "tracer": "noopTracer" }]),
    )
    .await;
    assert_eq!(noop["result"], json!({}));

    let bad_reset = call(
      &service,
      Space::Ethereum,
      "xcfx_reset",
      json!([{ "forking": { "coreUrl": "ftp://example.com", "espaceUrl": "http://example.com" } }]),
    )
    .await;
    assert_invalid_params_contains(&bad_reset, "coreUrl");

    let bad_block_override = call(
      &service,
      Space::Ethereum,
      "eth_call",
      json!([{}, "latest", {}, { "blockHash": { "0x1": sample_hash } }]),
    )
    .await;
    assert_invalid_params_contains(&bad_block_override, "not supported");

    let modules = call(&service, Space::Ethereum, "rpc_modules", json!([])).await;
    assert_eq!(modules["result"]["debug"], json!("1.0"));
    assert_eq!(modules["result"]["trace"], json!("1.0"));

    close_service(service).await;
  }

  #[tokio::test(flavor = "current_thread")]
  async fn subscriptions_gate_responses_and_project_log_retractions() {
    let service = start_service(MiningMode::Manual).await;

    let mut espace_conn = service
      .connect(Space::Ethereum)
      .await
      .expect("espace connection");
    let espace_handle = espace_conn.handle();
    let mut core_conn = service
      .connect(Space::Native)
      .await
      .expect("core connection");
    let core_handle = core_conn.handle();

    async fn send_json(handle: &crate::ConnectionHandle, body: Value) {
      handle
        .send(serde_json::to_vec(&body).expect("serialize"))
        .await
        .expect("send should succeed");
    }
    async fn recv_json(conn: &mut crate::Connection) -> Value {
      let raw = tokio::time::timeout(std::time::Duration::from_secs(5), conn.recv())
        .await
        .expect("timed out waiting for connection output")
        .expect("expected message");
      serde_json::from_str::<Value>(&raw).expect("valid json")
    }

    send_json(
      &espace_handle,
      json!({"jsonrpc":"2.0","id":10,"method":"eth_subscribe","params":["logs"]}),
    )
    .await;
    let espace_log_sub = recv_json(&mut espace_conn).await;
    let espace_log_sub_id = espace_log_sub["result"]
      .as_str()
      .expect("subscription id")
      .to_owned();

    send_json(
      &core_handle,
      json!({"jsonrpc":"2.0","id":11,"method":"cfx_subscribe","params":["logs"]}),
    )
    .await;
    let core_log_sub = recv_json(&mut core_conn).await;
    let core_log_sub_id = core_log_sub["result"]
      .as_str()
      .expect("core subscription id")
      .to_owned();

    // Deploy a 6-byte initcode (PUSH1 0 PUSH1 0 LOG0 STOP) on eSpace, then mine
    // past the eSpace 5-epoch packing slot and deferred state boundary (epoch 5 -> 9).
    let tx = call(
      &service,
      Space::Ethereum,
      "eth_sendTransaction",
      json!([{ "data": "0x60006000a000" }]),
    )
    .await;
    assert!(tx["result"].is_string(), "expected tx hash, got {tx}");

    send_json(
      &espace_handle,
      json!({"jsonrpc":"2.0","id":12,"method":"xcfx_mine","params":[9]}),
    )
    .await;
    // The triggering response must arrive before its resulting subscription notification.
    let mine_reply = recv_json(&mut espace_conn).await;
    assert_eq!(mine_reply["id"], json!(12));
    assert_eq!(mine_reply["result"], Value::Null);

    let added_log = recv_json(&mut espace_conn).await;
    assert_eq!(added_log["method"], json!("eth_subscription"));
    assert_eq!(
      added_log["params"]["subscription"],
      json!(espace_log_sub_id)
    );
    assert_eq!(added_log["params"]["result"]["removed"], json!(false));

    // Roll back past epoch 5; eSpace emits removed:true, Core emits revertTo.
    send_json(
      &espace_handle,
      json!({"jsonrpc":"2.0","id":13,"method":"xcfx_rollback","params":[5]}),
    )
    .await;
    let rollback_reply = recv_json(&mut espace_conn).await;
    assert_eq!(rollback_reply["id"], json!(13));
    assert_eq!(rollback_reply["result"], Value::Null);

    let removed_log = recv_json(&mut espace_conn).await;
    assert_eq!(
      removed_log["params"]["subscription"],
      json!(espace_log_sub_id)
    );
    assert_eq!(removed_log["params"]["result"]["removed"], json!(true));

    // Core logs subscription reported through epoch 5; rolling back epochs 5..=9
    // emits revertTo pointing to the common ancestor (epoch 4).
    let core_revert = recv_json(&mut core_conn).await;
    assert_eq!(core_revert["method"], json!("cfx_subscription"));
    assert_eq!(
      core_revert["params"]["subscription"],
      json!(core_log_sub_id)
    );
    assert_eq!(core_revert["params"]["result"]["revertTo"], json!("0x4"));

    drop(espace_conn);
    drop(core_conn);
    close_service(service).await;
  }
}
