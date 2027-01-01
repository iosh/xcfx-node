//! Asynchronous admission and the owner of an instance's execution and IO threads.

use std::{
  future::Future,
  mem,
  panic::{AssertUnwindSafe, catch_unwind},
  path::PathBuf,
  pin::Pin,
  sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
  },
  thread,
  time::Duration,
};

use tokio::{
  runtime::{Builder, Runtime},
  sync::{Mutex, OwnedMutexGuard, mpsc, oneshot, watch},
  task::{JoinError, JoinHandle, JoinSet},
};
use tokio_util::task::TaskTracker;

use crate::{
  config::{MiningMode, NodeConfig},
  state_file::{StateDump, StateDumpError, StateFileConfig},
};

use super::{
  Node, NodeError, NodeEvent, NodeInfo, NodeStartError,
  lifecycle::{Lifecycle, NodeStatus},
  mining::{interval_deadline, run_timer},
  request::{BatchResult, Call, Cancellation, Message, MessageId, NodeTask, RequestError, Work},
  worker::{self, NodeCall},
};

// Saturation delays admission without limiting the number of accepted operations.
const COMMAND_QUEUE_CAPACITY: usize = 64;

/// The instance-internal fact stream. Its consumer must drain it promptly;
/// bounded per-subscription buffering belongs downstream.
pub type NodeEvents = mpsc::UnboundedReceiver<NodeEvent>;

type IoTask = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;

pub(super) struct StateWriter {
  default_path: Option<PathBuf>,
  preserve_historical_states: bool,
  // Admission may be held by a suspended caller. Only the worker can start a write.
  gate: Arc<Mutex<()>>,
  writes: TaskTracker,
}

impl StateWriter {
  fn new(config: Option<&StateFileConfig>) -> Self {
    Self {
      default_path: config.and_then(|file| file.dump_path.clone()),
      preserve_historical_states: config.is_some_and(|file| file.preserve_historical_states),
      gate: Arc::default(),
      writes: TaskTracker::new(),
    }
  }

  pub(super) fn spawn(
    &self,
    node: &Node,
    path: PathBuf,
    guard: OwnedMutexGuard<()>,
  ) -> impl Future<Output = Result<PathBuf, StateDumpError>> + Send + 'static + use<> {
    let preserve = self.preserve_historical_states;
    // Register the write before it enters the blocking queue. The caller only
    // owns the wait, so dropping it cannot cancel a captured save.
    let task = StateDump::capture(node.runtime()).map(|dump| {
      self.writes.spawn_blocking_on(
        move || {
          let _guard = guard;
          dump.write(&path, preserve)
        },
        &node.io,
      )
    });
    async move { task?.await.map_err(StateDumpError::WriterStopped)? }
  }

  pub(super) async fn finish(&self, node: &Node) -> Result<(), StateDumpError> {
    // The command loop has exited. No new capture can race the final write,
    // even if a caller still has a reservation on the admission gate.
    self.writes.close();
    self.writes.wait().await;
    if let Some(path) = self.default_path.clone() {
      let dump = StateDump::capture(node.runtime())?;
      let preserve = self.preserve_historical_states;
      node
        .io
        .spawn_blocking(move || dump.write(&path, preserve))
        .await
        .map_err(StateDumpError::WriterStopped)??;
    }
    Ok(())
  }
}

/// The unique instance owner. Dropping it starts the same cleanup as `close`.
/// Cloned handles and background tasks do not keep this owner alive.
pub struct NodeService {
  handle: NodeHandle,
}

impl NodeService {
  /// Starts an embedded node instance with its own execution thread and IO runtime.
  ///
  /// The caller does not need to keep a Tokio runtime running for the instance.
  /// Dropping the startup future initiates cleanup of resources already created.
  ///
  /// # Errors
  ///
  /// Configuration, account, genesis, fork or service failures are returned after
  /// startup cleanup completes; no partially initialized instance is returned.
  pub async fn start(config: NodeConfig) -> Result<Self, NodeStartError> {
    Self::start_with_io(config, |node, mut events| async move {
      loop {
        tokio::select! {
          biased;
          _ = node.stopped() => break,
          event = events.recv() => {
            if event.is_none() {
              node.stopped().await;
              break;
            }
          }
        }
      }
    })
    .await
  }

  /// Starts an instance with a caller-supplied IO service consuming node events.
  /// Startup failure awaits resource cleanup; dropping this future also initiates
  /// cleanup, which continues independently of the caller.
  pub async fn start_with_io<F, Fut>(
    mut config: NodeConfig,
    io_service: F,
  ) -> Result<Self, NodeStartError>
  where
    F: FnOnce(NodeHandle, NodeEvents) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
  {
    config.validate()?;
    if let MiningMode::Interval(period) = config.mining {
      // Initialization must not consume the first scheduling interval.
      interval_deadline(period)?;
    }
    if let Some(state) = &mut config.state_file {
      state
        .make_paths_absolute()
        .map_err(NodeStartError::state_file_path)?;
    }
    let lifecycle = Arc::new(Lifecycle::new());
    let (requests, receiver) = mpsc::channel(COMMAND_QUEUE_CAPACITY);
    let (events, event_receiver) = mpsc::unbounded_channel();
    let (io_tasks, task_receiver) = mpsc::unbounded_channel();
    let (ready, started) = oneshot::channel();
    let service = Self {
      handle: NodeHandle {
        requests,
        lifecycle: Arc::clone(&lifecycle),
        next_message: Arc::new(AtomicU64::new(1)),
        io_tasks,
        state_writer: Arc::new(StateWriter::new(config.state_file.as_ref())),
      },
    };

    let io_handle = service.handle();
    let io_node = io_handle.clone();
    if let Err(source) = thread::Builder::new()
      .name("xcfx-io".into())
      .spawn(move || {
        run_io(
          config,
          io_node,
          receiver,
          events,
          task_receiver,
          ready,
          move || io_service(io_handle, event_receiver),
        )
      })
    {
      lifecycle.stop();
      lifecycle.finish(Ok(()));
      return Err(NodeStartError::thread("IO", source));
    }

    let result = started
      .await
      .unwrap_or_else(|_| Err(NodeStartError::service(lifecycle.unavailable())))
      // The service can fail while its successful receipt waits to be polled.
      .and_then(|()| lifecycle.check_ready().map_err(NodeStartError::from));
    match result {
      Ok(()) => Ok(service),
      Err(error) => {
        // Finish cleanup before reporting failure, retaining the final service
        // diagnostic alongside a stage-specific startup error.
        match service.close().await {
          Ok(()) => Err(error),
          Err(service_error) => Err(error.with_service_failure(service_error)),
        }
      }
    }
  }

  /// Returns a cloneable handle without shutdown ownership.
  pub fn handle(&self) -> NodeHandle {
    self.handle.clone()
  }

  /// Captures effective settings and chain positions in one worker operation.
  pub async fn info(&self) -> Result<NodeInfo, RequestError> {
    self.handle.info().await
  }

  /// Atomically saves the current state and returns the actual output path.
  ///
  /// With no path this uses the configured dump target. The execution thread
  /// captures the state when it processes the request. Dropping the future
  /// after capture leaves the write running.
  pub fn dump_state(
    &self,
    path: Option<PathBuf>,
  ) -> impl Future<Output = Result<PathBuf, StateDumpError>> + Send + 'static + use<> {
    let node = self.handle();
    async move { node.dump_state(path).await }
  }

  /// Synchronously closes admission. The current indivisible operation may finish.
  pub fn stop(&self) {
    self.handle.lifecycle.stop();
  }

  /// Waits for the execution thread and IO runtime to be reclaimed.
  /// Normal shutdown waits for captured state writes, then performs any
  /// configured final save. Requests still waiting for capture are rejected.
  ///
  /// Calling this closes admission even if the returned future is never polled.
  /// The returned future owns the lifecycle and can outlive the service owner.
  /// Cancelling the wait does not cancel cleanup; all waiters receive the same result.
  pub fn close(&self) -> impl Future<Output = Result<(), NodeError>> + Send + 'static + use<> {
    self.stop();
    let lifecycle = Arc::clone(&self.handle.lifecycle);
    async move { lifecycle.closed().await }
  }
}

impl Drop for NodeService {
  fn drop(&mut self) {
    self.stop();
  }
}

/// A cloneable command producer with no access to the Runtime or shutdown ownership.
#[derive(Clone)]
pub struct NodeHandle {
  requests: mpsc::Sender<Work>,
  lifecycle: Arc<Lifecycle>,
  next_message: Arc<AtomicU64>,
  io_tasks: mpsc::UnboundedSender<IoTask>,
  state_writer: Arc<StateWriter>,
}

impl NodeHandle {
  pub fn status(&self) -> NodeStatus {
    self.lifecycle.status()
  }

  /// Captures effective settings and chain positions in one worker operation.
  pub async fn info(&self) -> Result<NodeInfo, RequestError> {
    self.call(|node| node.info()).await
  }

  /// Saves the current state with the same semantics as [`NodeService::dump_state`].
  pub async fn dump_state(&self, path: Option<PathBuf>) -> Result<PathBuf, StateDumpError> {
    self.check_ready().map_err(RequestError::from)?;
    let path = path
      .or_else(|| self.state_writer.default_path.clone())
      .ok_or(StateDumpError::NotConfigured)?;
    if path.as_os_str().is_empty() {
      return Err(StateDumpError::EmptyPath);
    }
    let guard = tokio::select! {
      biased;
      _ = self.stopped() => return Err(RequestError::from(self.lifecycle.unavailable()).into()),
      guard = Arc::clone(&self.state_writer.gate).lock_owned() => guard,
    };
    self.write_state(path, guard).await
  }

  async fn write_state(
    &self,
    path: PathBuf,
    guard: OwnedMutexGuard<()>,
  ) -> Result<PathBuf, StateDumpError> {
    self
      .call(move |call| call.spawn_state_save(path, guard))
      .await?
      .await
  }

  /// Executes one typed operation through the same queue as batched messages.
  /// Dropping the future cancels work that has not started; a started operation
  /// still reaches its normal completion boundary.
  ///
  /// # Errors
  /// Returns admission, cancellation, or instance failures. Domain failures
  /// remain part of the operation's return type.
  pub async fn call<T: Send + 'static>(
    &self,
    task: impl FnOnce(&mut NodeCall<'_, '_>) -> T + Send + 'static,
  ) -> Result<T, RequestError> {
    let results = self
      .request(vec![(0, Box::new(task))], Cancellation::default())
      .execute()
      .await?;
    match <[_; 1]>::try_from(results) {
      Ok([result]) => result,
      Err(_) => panic!("a single node operation must receive exactly one result"),
    }
  }

  /// Creates a grouped request and its cancellation signals before admission.
  pub fn request<T: Send + 'static>(
    &self,
    tasks: Vec<(usize, NodeTask<T>)>,
    cancellation: Cancellation,
  ) -> NodeRequest<T> {
    let sequence = self
      .next_message
      .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
        current.checked_add(1)
      })
      .expect("node message ID space exhausted");
    NodeRequest {
      handle: self.clone(),
      id: MessageId(sequence),
      calls: tasks
        .into_iter()
        .map(|(index, task)| Call {
          index,
          task,
          cancellation: Cancellation::default(),
        })
        .collect(),
      cancellation,
      cancel_on_drop: true,
    }
  }

  /// Completes once the node begins stopping, fails, or closes.
  pub async fn stopped(&self) {
    self.lifecycle.stopped().await;
  }

  /// Checks whether the node is currently ready to accept new operations.
  pub fn check_ready(&self) -> Result<(), NodeError> {
    self.lifecycle.check_ready()
  }

  /// Publishes already reserved work under the same boundary as instance stop.
  pub fn admit<T>(
    &self,
    permit: mpsc::Permit<'_, T>,
    value: T,
    cancellation: Option<&Cancellation>,
  ) -> Result<(), RequestError> {
    self.lifecycle.admit(permit, value, cancellation)
  }

  pub fn fail_io_service(&self, source: Option<Arc<JoinError>>) {
    self.lifecycle.fail(NodeError::IoServiceStopped(source));
  }

  /// Runs an instance task on its IO runtime and includes it in cleanup.
  /// The task must react to `stopped()` and must not retain a service owner.
  pub fn spawn_io(&self, task: impl Future<Output = ()> + Send + 'static) -> Result<(), NodeError> {
    self.lifecycle.admit_io(&self.io_tasks, Box::pin(task))
  }
}

/// Owns one batch's admission and execution. Dropping an unfinished request
/// signals cancellation; a returned result disarms that guard.
pub struct NodeRequest<T> {
  handle: NodeHandle,
  id: MessageId,
  calls: Vec<Call<T>>,
  cancellation: Cancellation,
  cancel_on_drop: bool,
}

impl<T: Send + 'static> NodeRequest<T> {
  pub fn id(&self) -> MessageId {
    self.id
  }

  pub fn call_cancellations(&self) -> impl Iterator<Item = (usize, Cancellation)> + '_ {
    self
      .calls
      .iter()
      .map(|call| (call.index, call.cancellation.clone()))
  }

  /// Waits for queue capacity, all task results, and the message's automatic mining.
  /// After admission, cancellation is resolved by the worker so partial mining
  /// results survive in the batch reply. Notifications also await completion.
  pub async fn execute(mut self) -> BatchResult<T> {
    let result = self.admit_and_wait().await;
    self.cancel_on_drop = false;
    result
  }

  async fn admit_and_wait(&mut self) -> BatchResult<T> {
    let permit = tokio::select! {
      biased;
      _ = self.handle.lifecycle.stopped() => return Err(self.handle.lifecycle.unavailable().into()),
      _ = self.cancellation.cancelled() => return Err(RequestError::Cancelled),
      permit = self.handle.requests.reserve() => {
        permit.map_err(|_| self.handle.lifecycle.unavailable())?
      }
    };
    let (reply, response) = oneshot::channel();
    let message = Message {
      id: self.id,
      calls: mem::take(&mut self.calls),
      cancellation: self.cancellation.clone(),
      reply,
    };
    self.handle.admit(
      permit,
      Work::Message(Box::new(message)),
      Some(&self.cancellation),
    )?;
    response
      .await
      .unwrap_or_else(|_| Err(self.handle.lifecycle.unavailable().into()))
  }
}

impl<T> Drop for NodeRequest<T> {
  fn drop(&mut self) {
    if self.cancel_on_drop {
      self.cancellation.cancel();
    }
  }
}

struct IoProgress {
  ready: Option<oneshot::Sender<Result<(), NodeStartError>>>,
  started: Option<oneshot::Receiver<Result<(), NodeStartError>>>,
  finished: Option<oneshot::Receiver<()>>,
  timer: Option<JoinHandle<()>>,
  service: Option<JoinHandle<()>>,
  task_receiver: Option<mpsc::UnboundedReceiver<IoTask>>,
  tasks: JoinSet<()>,
}

impl IoProgress {
  fn report_start(&mut self, result: Result<(), NodeStartError>, lifecycle: &Lifecycle) {
    if let Some(ready) = self.ready.take() {
      let result = result.and_then(|()| lifecycle.check_ready().map_err(NodeStartError::from));
      let _ = ready.send(result);
    }
  }

  fn timer_finished(lifecycle: &Lifecycle, result: Result<(), JoinError>) {
    match result {
      Err(error) => lifecycle.fail(NodeError::SchedulerStopped(Some(Arc::new(error)))),
      Ok(()) => {
        // Failed initialization can drop the timer's inputs before the worker
        // signals stop. Its startup result reports that failure.
        if lifecycle.status() == NodeStatus::Ready {
          lifecycle.fail(NodeError::SchedulerStopped(None));
        }
      }
    }
  }

  fn service_finished(lifecycle: &Lifecycle, result: Result<(), JoinError>) {
    match result {
      Err(error) => lifecycle.fail(NodeError::IoServiceStopped(Some(Arc::new(error)))),
      Ok(()) if matches!(lifecycle.status(), NodeStatus::Starting | NodeStatus::Ready) => {
        lifecycle.fail(NodeError::IoServiceStopped(None));
      }
      Ok(()) => {}
    }
  }

  async fn supervise(&mut self, lifecycle: &Lifecycle) {
    while self.finished.is_some() {
      tokio::select! {
        biased;

        result = async {
          self.started.as_mut().expect("enabled startup receiver").await
        }, if self.started.is_some() => {
          self.started = None;
          let result = result.unwrap_or_else(|_| {
            Err(NodeStartError::service(lifecycle.unavailable()))
          });
          self.report_start(result, lifecycle);
        }

        result = async {
          self.timer.as_mut().expect("enabled timer handle").await
        }, if self.timer.is_some() => {
          self.timer = None;
          Self::timer_finished(lifecycle, result);
        }

        result = async {
          self.service.as_mut().expect("enabled IO service handle").await
        }, if self.service.is_some() => {
          self.service = None;
          Self::service_finished(lifecycle, result);
        }

        _ = async {
          self.finished.as_mut().expect("a running worker has a completion receiver").await
        } => {
          self.finished = None;
          lifecycle.stop();
        }

        task = async {
          self.task_receiver.as_mut().expect("enabled IO task receiver").recv().await
        }, if self.task_receiver.is_some() => {
          match task {
            Some(task) => {
              self.tasks.spawn(task);
            }
            None => self.task_receiver = None,
          }
        }

        result = self.tasks.join_next(), if !self.tasks.is_empty() => {
          let result = result.expect("an instance IO task completes");
          if let Err(error) = result {
            lifecycle.fail(NodeError::IoServiceStopped(Some(Arc::new(error))));
          }
        }
      }
    }

    // No task can be admitted after stop. Drop queued tasks and their startup guards.
    self.task_receiver = None;

    if let Some(started) = self.started.as_mut() {
      let result = started
        .await
        .unwrap_or_else(|_| Err(NodeStartError::service(lifecycle.unavailable())));
      self.started = None;
      self.report_start(result, lifecycle);
    }
    if let Some(timer) = self.timer.as_mut() {
      let result = timer.await;
      self.timer = None;
      Self::timer_finished(lifecycle, result);
    }
    if let Some(service) = self.service.as_mut() {
      let result = service.await;
      self.service = None;
      Self::service_finished(lifecycle, result);
    }
    while let Some(result) = self.tasks.join_next().await {
      if let Err(error) = result {
        lifecycle.fail(NodeError::IoServiceStopped(Some(Arc::new(error))));
      }
    }
  }
}

fn run_io<F, Fut>(
  config: NodeConfig,
  node: NodeHandle,
  receiver: mpsc::Receiver<Work>,
  events: mpsc::UnboundedSender<NodeEvent>,
  task_receiver: mpsc::UnboundedReceiver<IoTask>,
  ready: oneshot::Sender<Result<(), NodeStartError>>,
  io_service: F,
) where
  F: FnOnce() -> Fut,
  Fut: Future<Output = ()> + Send + 'static,
{
  let lifecycle = Arc::clone(&node.lifecycle);
  let periodic = config
    .state_file
    .as_ref()
    .and_then(|config| config.periodic_interval())
    .map(|period| (period, events.clone()));
  // Keep resource ownership outside the unwind boundary so an IO panic cannot
  // detach a worker that is still waiting on Fork reads.
  let mut runtime = None;
  let mut execution = None;
  let mut progress = IoProgress {
    ready: Some(ready),
    started: None,
    finished: None,
    timer: None,
    service: None,
    task_receiver: Some(task_receiver),
    tasks: JoinSet::new(),
  };
  let result = catch_unwind(AssertUnwindSafe(|| -> Result<(), NodeStartError> {
    runtime = Some(
      Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(NodeStartError::io_runtime)?,
    );
    let io = runtime
      .as_ref()
      .expect("IO runtime was just constructed")
      .handle()
      .clone();
    let (schedule, schedules) = watch::channel(None);
    let (started, starting) = oneshot::channel();
    let (finished, finishing) = oneshot::channel();
    let worker_io = io.clone();
    let worker_lifecycle = Arc::clone(&lifecycle);
    let writer = Arc::clone(&node.state_writer);
    execution = Some(
      thread::Builder::new()
        .name("xcfx-execution".into())
        .spawn(move || {
          let result = catch_unwind(AssertUnwindSafe(|| {
            worker::run(
              worker_io,
              config,
              worker::WorkerChannels {
                requests: receiver,
                events,
                schedule,
                started,
              },
              Arc::clone(&worker_lifecycle),
              writer,
            )
          }))
          .unwrap_or_else(|_| {
            worker_lifecycle.fail(NodeError::ExecutionPanicked);
            Err(NodeError::ExecutionPanicked)
          });
          worker_lifecycle.stop();
          let _ = finished.send(());
          result
        })
        .map_err(|source| NodeStartError::thread("execution", source))?,
    );
    progress.started = Some(starting);
    progress.finished = Some(finishing);
    progress.timer = Some(io.spawn(run_timer(
      node.requests.clone(),
      schedules,
      Arc::clone(&lifecycle),
    )));
    progress.service = Some(io.spawn(io_service()));
    if let Some((period, periodic_events)) = periodic {
      progress
        .tasks
        .spawn_on(run_state_timer(node, periodic_events, period), &io);
    }
    runtime
      .as_ref()
      .expect("the IO owner retains its runtime")
      .block_on(progress.supervise(&lifecycle));
    Ok(())
  }));

  match result {
    Ok(Ok(())) => {}
    Ok(Err(error)) => progress.report_start(Err(error), &lifecycle),
    Err(_) => lifecycle.fail(NodeError::IoPanicked),
  }
  lifecycle.stop();

  // A cancelled startup or supervisor panic must still drive the worker's last
  // read and close. Progress is retained across this second unwind boundary.
  if let Some(runtime) = &runtime
    && (progress.finished.is_some()
      || progress.started.is_some()
      || progress.timer.is_some()
      || progress.service.is_some()
      || !progress.tasks.is_empty())
    && catch_unwind(AssertUnwindSafe(|| {
      runtime.block_on(progress.supervise(&lifecycle))
    }))
    .is_err()
  {
    lifecycle.fail(NodeError::IoPanicked);
  }

  if progress.finished.is_some() {
    // The IO driver itself is unusable. Cancelling its tasks releases blocked
    // Fork callers before joining the execution thread on this failure path.
    dispose_io(&mut runtime, &lifecycle);
  }
  if let Some(execution) = execution {
    match execution.join() {
      Ok(Ok(())) => {}
      Ok(Err(error)) => lifecycle.fail(error),
      Err(_) => lifecycle.fail(NodeError::ExecutionPanicked),
    }
  }
  dispose_io(&mut runtime, &lifecycle);
  progress.report_start(
    Err(NodeStartError::service(lifecycle.unavailable())),
    &lifecycle,
  );
  lifecycle.finish(Ok(()));
}

async fn run_state_timer(
  node: NodeHandle,
  events: mpsc::UnboundedSender<NodeEvent>,
  period: Duration,
) {
  let Some(path) = node.state_writer.default_path.clone() else {
    return;
  };
  if !node.lifecycle.wait_for_start().await {
    return;
  }
  let mut ticker = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
  ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
  let mut active: Option<JoinHandle<Result<PathBuf, StateDumpError>>> = None;
  loop {
    tokio::select! {
      biased;
      _ = node.stopped() => break,
      result = async { active.as_mut().expect("the periodic write is active").await }, if active.is_some() => {
        active = None;
        if let Err(error) = result.map_err(StateDumpError::WriterStopped).and_then(|result| result)
          && node.status() == NodeStatus::Ready
        {
          let _ = events.send(NodeEvent::StateSaveFailed(error));
        }
      }
      _ = ticker.tick() => {
        if active.is_none() && let Ok(guard) = Arc::clone(&node.state_writer.gate).try_lock_owned() {
          let node = node.clone();
          let path = path.clone();
          active = Some(tokio::spawn(async move { node.write_state(path, guard).await }));
        }
      }
    }
  }
  if let Some(active) = active {
    let _ = active.await;
  }
}

fn dispose_io(runtime: &mut Option<Runtime>, lifecycle: &Lifecycle) {
  if catch_unwind(AssertUnwindSafe(|| drop(runtime.take()))).is_err() {
    lifecycle.fail(NodeError::CleanupPanicked);
  }
}

#[cfg(test)]
mod tests {
  use std::{
    task::{Context, Waker},
    time::Duration,
  };

  use cfx_types::{Address, AddressSpaceUtil, U256};

  use super::{Node, StateWriter};
  use crate::{
    EpochSelector, NodeConfig, NodeError, NodeService, RequestError, StateDumpError,
    StateFileConfig, StateSelector,
  };

  #[tokio::test(flavor = "current_thread")]
  async fn start_runs_node_calls_and_closes_cleanly() {
    let node = NodeService::start(NodeConfig::default())
      .await
      .expect("embedded node starts");
    let handle = node.handle();
    let account = Address::from([0x11; 20]);
    let target_balance = U256::from(123_456u64);

    handle
      .call(move |node| node.set_balance(account.with_native_space(), target_balance))
      .await
      .expect("set_balance call")
      .expect("set_balance succeeds");

    let (epoch_height, balance) = handle
      .call(move |node| {
        let epoch_height = node.core_status().epoch_height();
        let balance = node
          .core_balance_at(account, StateSelector::Epoch(EpochSelector::LatestState))
          .expect("balance read");
        (epoch_height, balance)
      })
      .await
      .expect("atomic state read");
    assert!(epoch_height > 0);
    assert_eq!(balance, target_balance);

    node.close().await.expect("embedded node closes");
    assert!(matches!(
      handle.info().await,
      Err(RequestError::Node(NodeError::Closed))
    ));
  }

  #[test]
  fn shutdown_waits_for_a_queued_dump_after_the_caller_leaves() {
    let io = tokio::runtime::Builder::new_current_thread()
      .max_blocking_threads(1)
      .build()
      .expect("IO runtime");
    let (events, _) = tokio::sync::mpsc::unbounded_channel();
    let node = Node::start(io.handle().clone(), NodeConfig::default(), &events).expect("start");
    let writer = StateWriter::new(None);
    let dir = tempfile::tempdir().expect("temporary directory");
    let path = dir.path().join("state.json");

    // Keep the captured dump queued behind the only blocking thread.
    let (release, blocked) = tokio::sync::oneshot::channel();
    io.spawn_blocking(move || blocked.blocking_recv());
    let guard = writer.gate.clone().try_lock_owned().expect("first save");
    drop(writer.spawn(&node, path.clone(), guard));

    let mut finish = Box::pin(writer.finish(&node));
    let mut cx = Context::from_waker(Waker::noop());
    assert!(finish.as_mut().poll(&mut cx).is_pending());
    release.send(()).expect("release blocking thread");
    io.block_on(finish).expect("finish queued write");
    assert!(path.is_file());
    node.close().expect("close");
  }

  #[tokio::test(flavor = "current_thread")]
  async fn final_save_bypasses_suspended_dump_requests() {
    let dir = tempfile::tempdir().expect("temporary directory");
    let path = dir.path().join("final.json");
    let node = NodeService::start(NodeConfig {
      state_file: Some(StateFileConfig {
        dump_path: Some(path.clone()),
        dump_interval: Some(Duration::ZERO),
        ..Default::default()
      }),
      ..Default::default()
    })
    .await
    .expect("start");

    // A suspended caller can hold the gate before reaching the worker.
    let _reservation = node.handle.state_writer.gate.lock().await;
    let (pending, closed) = tokio::time::timeout(Duration::from_secs(5), async {
      tokio::join!(biased; node.dump_state(None), async { node.close().await })
    })
    .await
    .expect("neither shutdown nor a waiting dump should need the gate");
    closed.expect("final save");
    assert!(path.is_file());
    assert!(matches!(
      pending,
      Err(StateDumpError::Node(RequestError::Node(NodeError::Closed)))
    ));
  }

  #[tokio::test(flavor = "current_thread")]
  async fn host_boundaries_guard_invalid_inputs_and_preserve_errors() {
    use cfx_types::{H256, Space};
    use primitives::filter::{LogFilter, LogFilterParams};
    use reqwest::Url;

    use crate::{
      ForkEpoch, NodeStatus, ResetError, ResetForkRequest, StateControlError,
      logs::{LogFilterInput, LogQueryError},
    };

    let config = NodeConfig {
      max_state_controls: 0,
      ..NodeConfig::default()
    };
    let node = NodeService::start(config)
      .await
      .expect("embedded node starts");
    let handle = node.handle();

    let empty_hash_filter = LogFilter::BlockHashLogFilter {
      block_hashes: Vec::new(),
      params: LogFilterParams {
        space: Space::Ethereum,
        ..Default::default()
      },
    };
    let multi_hash_filter = LogFilter::BlockHashLogFilter {
      block_hashes: vec![H256::from_low_u64_be(1), H256::from_low_u64_be(2)],
      params: LogFilterParams {
        space: Space::Ethereum,
        ..Default::default()
      },
    };

    let (empty_err, multi_err, fork_err, control_err, stale_revert) = handle
      .call(move |node| {
        let empty_err = node
          .logs(LogFilterInput::from(empty_hash_filter))
          .expect_err("empty eSpace blockHash filter must fail cleanly");
        let multi_err = node
          .logs(LogFilterInput::from(multi_hash_filter))
          .expect_err("multi-hash eSpace blockHash filter must fail cleanly");
        let fork_err = node
          .reset_to_fork(ResetForkRequest {
            endpoints: Some((
              Url::parse("ws://127.0.0.1:12537").expect("valid URL syntax"),
              Url::parse("http://127.0.0.1:8545").expect("valid URL syntax"),
            )),
            epoch: ForkEpoch::LatestState,
          })
          .expect_err("non-HTTP fork endpoint must be rejected before connecting");
        let control_err = node
          .set_balance(Address::from([0x11; 20]).with_native_space(), U256::from(1))
          .expect_err("zero capacity rejects state control");
        let checkpoint = node.create_checkpoint();
        assert!(node.revert_to_checkpoint(checkpoint));
        let stale_revert = node.revert_to_checkpoint(checkpoint);
        (empty_err, multi_err, fork_err, control_err, stale_revert)
      })
      .await
      .expect("worker stays healthy after invalid inputs");

    assert_eq!(handle.status(), NodeStatus::Ready);
    assert!(matches!(empty_err, LogQueryError::Filter(_)));
    assert!(matches!(multi_err, LogQueryError::Filter(_)));
    assert!(matches!(
      fork_err,
      ResetError::InvalidForkEndpoint { field: "core_url" }
    ));
    assert!(matches!(control_err, StateControlError::Preparation(_)));
    assert!(
      control_err.to_string().contains("limit"),
      "preparation error should surface its underlying cause: {control_err}"
    );
    assert!(!stale_revert);

    node.close().await.expect("embedded node closes");
  }
}
