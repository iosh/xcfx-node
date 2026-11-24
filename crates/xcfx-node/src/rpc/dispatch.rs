use std::{
  collections::HashMap,
  panic::{AssertUnwindSafe, catch_unwind},
};

use cfx_rpc_cfx_types::RpcAddress;
use cfx_types::{Address, Space};
use serde_json::{Value, value::RawValue};
use tokio::sync::oneshot;

use crate::node::{NodeTask, Observation as NodeObservation, RequestError};

use super::{
  connection::ConnectionCall,
  core::CoreRequest,
  dev::{DevRequest, EspaceDevRequest},
  espace::EspaceRequest,
  logging::Logger,
  operation::{
    ConnectionTask, Operation, PendingResponse, ResponseCompletion, ResponseConversion, RpcResult,
  },
  protocol::{Call, Id, Request, Response, RpcError, RpcResponse, deserialize_request},
};

// Every input position has a slot, including notifications. Identity stays
// outside state transitions so preparation or conversion panics cannot lose it.
// The method label follows the same slot, including notification failures.
struct CallSlot {
  id: Option<Id>,
  method: Option<String>,
  state: CallState,
}

enum CallState {
  Unprepared { params: Option<Box<RawValue>> },
  Pending,
  Converting,
  Waiting,
  Ready(Result<Value, RpcError>),
  NotificationComplete,
}

impl CallSlot {
  fn complete(&mut self, result: RpcResult, space: Space, logger: Option<&Logger>) {
    if let Some(logger) = logger
      && let Err(error) = &result
    {
      logger.rpc_error(space, self.method.as_deref(), error);
    }
    // Notifications still complete and validate their outcomes, but retain no
    // response body while other calls in the message are being processed.
    self.state = if self.id.is_some() {
      CallState::Ready(result)
    } else {
      CallState::NotificationComplete
    };
  }

  fn is_complete(&self) -> bool {
    matches!(
      &self.state,
      CallState::Ready(_) | CallState::NotificationComplete
    )
  }
}

/// Retains call identities and results throughout dispatch of one JSON-RPC message.
pub(super) struct MessageDispatch {
  batch: bool,
  space: Space,
  logger: Option<Logger>,
  calls: Vec<CallSlot>,
  observations: HashMap<usize, Observation>,
}

struct Observation {
  apply: ConnectionTask,
  reply: oneshot::Sender<RpcResult>,
}

impl MessageDispatch {
  pub(super) fn new(request: Request, space: Space, logger: Option<Logger>) -> Self {
    let (batch, calls) = match request {
      Request::Single(call) => (false, vec![call]),
      Request::Batch(calls) => (true, calls),
    };
    let calls = calls
      .into_iter()
      .map(|call| match call {
        Call::Invalid { id } => {
          let error = RpcError::invalid_request();
          if let Some(logger) = &logger {
            logger.rpc_error(space, None, &error);
          }
          CallSlot {
            id: Some(id),
            method: None,
            state: CallState::Ready(Err(error)),
          }
        }
        Call::Method(call) => {
          if let Some(logger) = &logger {
            logger.rpc_request(space, &call.method);
          }
          CallSlot {
            id: call.id,
            method: Some(call.method),
            state: CallState::Unprepared {
              params: call.params,
            },
          }
        }
      })
      .collect();
    Self {
      batch,
      space,
      logger,
      calls,
      observations: HashMap::new(),
    }
  }

  pub(super) fn prepare(&mut self) -> Vec<(usize, NodeTask<ResponseConversion>)> {
    let mut tasks = Vec::new();
    for (index, call) in self.calls.iter_mut().enumerate() {
      let CallState::Unprepared { params } = &mut call.state else {
        continue;
      };
      let method = call
        .method
        .as_deref()
        .expect("an unprepared method call retains its method label");
      match prepare_method(self.space, method, params.as_deref()) {
        Ok(Operation::OnNode(task)) => {
          tasks.push((index, task));
          call.state = CallState::Pending;
        }
        Ok(Operation::OnConnection { request, apply }) => {
          let (reply, response) = oneshot::channel();
          self
            .observations
            .insert(index, Observation { apply, reply });
          let task: NodeTask<ResponseConversion> = Box::new(move |node| {
            node.observation_boundary(request);
            Box::new(move || ResponseCompletion::Pending(PendingResponse::Observation(response)))
          });
          tasks.push((index, task));
          call.state = CallState::Pending;
        }
        Ok(Operation::Immediate(result)) => call.complete(result, self.space, self.logger.as_ref()),
        Err(error) => call.complete(Err(error), self.space, self.logger.as_ref()),
      }
      // After preparation the label serves only diagnostics, not execution.
      if self.logger.is_none() {
        call.method = None;
      }
    }
    tasks
  }

  /// Runs conversions after the entire execution batch, including automatic
  /// mining. Only unfinished responses leave this function as asynchronous work.
  pub(super) fn complete(
    &mut self,
    results: Vec<Result<ResponseConversion, RequestError>>,
    mut on_panic: impl FnMut(usize),
  ) -> Vec<(usize, PendingResponse)> {
    let mut results = results.into_iter();
    let mut pending = Vec::new();
    for (index, call) in self.calls.iter_mut().enumerate() {
      if call.is_complete() {
        continue;
      }
      assert!(
        matches!(&call.state, CallState::Pending),
        "all RPC calls were prepared before submitting the message"
      );
      // Preparation and execution both preserve the order of pending slots.
      // A panic while consuming the converter leaves an unfinished slot, rather
      // than a placeholder error that could be logged as a completed outcome.
      call.state = CallState::Converting;
      let result = results
        .next()
        .expect("every pending RPC call has a task result");
      let conversion = match result {
        Ok(conversion) => conversion,
        Err(error) => {
          // A skipped observation has no marker in the fact stream.
          self.observations.remove(&index);
          call.complete(
            Err(RpcError::from(&error)),
            self.space,
            self.logger.as_ref(),
          );
          continue;
        }
      };
      match catch_unwind(AssertUnwindSafe(conversion)) {
        Ok(ResponseCompletion::Ready(result)) => {
          call.complete(result, self.space, self.logger.as_ref())
        }
        Ok(ResponseCompletion::Pending(response)) => {
          call.state = CallState::Waiting;
          pending.push((index, response));
        }
        Err(_) => {
          call.complete(Err(RpcError::internal()), self.space, self.logger.as_ref());
          on_panic(index);
        }
      }
    }
    assert!(
      results.next().is_none(),
      "every task result has an RPC call slot"
    );
    pending
  }

  pub(super) fn complete_waiting(&mut self, index: usize, result: RpcResult) {
    let call = &mut self.calls[index];
    assert!(
      matches!(&call.state, CallState::Waiting),
      "a completion task owns one waiting RPC slot"
    );
    call.complete(result, self.space, self.logger.as_ref());
  }

  /// Called in fact-stream order, independently of when the batch reply arrives.
  /// Retain the sender across the shared-state panic boundary so its waiter ends.
  pub(super) fn observe(
    &mut self,
    index: usize,
    connection: ConnectionCall<'_>,
    observation: Result<NodeObservation, RpcError>,
    on_panic: impl FnOnce(),
  ) {
    let Observation { apply, reply } = self
      .observations
      .remove(&index)
      .expect("an observation marker identifies its registered operation");
    let result = catch_unwind(AssertUnwindSafe(|| {
      observation.and_then(|observation| apply(connection, observation))
    }))
    .unwrap_or_else(|_| {
      on_panic();
      Err(RpcError::internal())
    });
    let _ = reply.send(result);
  }

  /// No further marker can arrive after the worker's fact stream is drained.
  pub(super) fn close_observations(&mut self) {
    self.observations.clear();
  }

  pub(super) fn into_response(self) -> Option<Response> {
    let Self {
      batch,
      space,
      logger,
      calls,
      ..
    } = self;
    let mut responses: Vec<_> = calls
      .into_iter()
      .filter_map(|mut call| {
        // Preparation may have panicked before a slot could complete. Report
        // its fallback only now, after preserving any already completed slots.
        if !call.is_complete() {
          call.complete(Err(RpcError::internal()), space, logger.as_ref());
        }
        let id = call.id?;
        let result = match call.state {
          CallState::Ready(result) => result,
          _ => unreachable!("a completed call with an ID retains its response"),
        };
        Some(RpcResponse::new(id, result))
      })
      .collect();
    if responses.is_empty() {
      None
    } else if batch {
      Some(Response::Batch(responses))
    } else {
      Some(Response::Single(
        responses.pop().expect("one response to a single call"),
      ))
    }
  }

  pub(super) fn reject(&mut self, error: &RequestError) {
    self.observations.clear();
    for call in &mut self.calls {
      if !call.is_complete() {
        call.complete(Err(RpcError::from(error)), self.space, self.logger.as_ref());
      }
    }
  }
}

fn prepare_method(space: Space, name: &str, raw: Option<&RawValue>) -> Result<Operation, RpcError> {
  match space {
    Space::Native => {
      if let Some(request) = deserialize_request::<
        DevRequest<RpcAddress, super::core::CoreTransactionRequest>,
      >(name, raw)?
      {
        return Ok(request.into_operation(space));
      }
      let request =
        deserialize_request::<CoreRequest>(name, raw)?.ok_or_else(RpcError::method_not_found)?;
      Ok(request.into_operation())
    }
    Space::Ethereum => {
      if let Some(request) = deserialize_request::<
        DevRequest<Address, super::espace::EspaceTransactionRequest>,
      >(name, raw)?
      {
        return Ok(request.into_operation(space));
      }
      if let Some(request) = deserialize_request::<EspaceDevRequest>(name, raw)? {
        return Ok(request.into_operation());
      }
      let request =
        deserialize_request::<EspaceRequest>(name, raw)?.ok_or_else(RpcError::method_not_found)?;
      Ok(request.into_operation())
    }
  }
}
