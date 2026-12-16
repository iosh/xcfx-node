use cfx_executor::machine::Machine;
use thiserror::Error;

use crate::{
  chain::EpochExecutionView,
  execution::genesis_hash_storage_entries,
  state::state_version::StateVersion,
  tracing::{
    geth::{GethTraceOutput, GethTracer},
    parity::{EspaceTraceCallResults, espace_trace_call},
  },
  transaction_request::TransactionRequest,
  virtual_execution::{
    AccessListResult, Simulation, SimulationEnv, SimulationRequest, TransactionEstimate,
    VirtualExecutionError, VirtualExecutionOverrides,
  },
};

use super::{NodeRuntime, StateSelectionError, StateSelector};

pub(super) fn simulation_env(
  machine: &Machine,
  view: &EpochExecutionView,
  version: &StateVersion,
) -> SimulationEnv {
  let record = view.record();
  let parent = record.execution_parent();
  let pos_env = view
    .pos_context()
    .env_input(&parent.pos_reference)
    .expect("a retained epoch's PoS context contains its parent reference");
  SimulationEnv {
    parent_epoch_height: parent.height,
    parent_hash: parent.hash,
    next_block_number: record.next_epoch_start_block_number(),
    author: parent.author,
    timestamp: parent.timestamp,
    gas_limit: parent.gas_limit,
    base_price: parent.base_price.unwrap_or_default(),
    pos_view: pos_env.pos_view,
    finalized_epoch: pos_env.finalized_epoch,
    genesis_hash_entries: genesis_hash_storage_entries(machine, &parent, version).collect(),
  }
}

#[derive(Debug, Error)]
pub(crate) enum RuntimeSimulationError {
  #[error(transparent)]
  Selection(#[from] StateSelectionError),
  #[error(transparent)]
  Simulation(#[from] VirtualExecutionError),
}

impl NodeRuntime {
  pub(crate) fn core_call(
    &self,
    request: TransactionRequest,
    selector: StateSelector,
  ) -> Result<Vec<u8>, RuntimeSimulationError> {
    Ok(
      self
        .simulation(request, selector, VirtualExecutionOverrides::default())?
        .call()?,
    )
  }

  pub(crate) fn core_estimate(
    &self,
    request: TransactionRequest,
    selector: StateSelector,
  ) -> Result<TransactionEstimate, RuntimeSimulationError> {
    Ok(
      self
        .simulation(request, selector, VirtualExecutionOverrides::default())?
        .estimate()?,
    )
  }

  fn simulation(
    &self,
    request: TransactionRequest,
    selector: StateSelector,
    overrides: VirtualExecutionOverrides,
  ) -> Result<Simulation<'_>, RuntimeSimulationError> {
    let request = SimulationRequest::new(request)?;
    let view = self.epoch_for_simulation(selector)?;
    let machine = self.chain_spec.machine().as_ref();
    let version = &view.state().version;
    Ok(Simulation::new(
      machine,
      version.open_database(),
      simulation_env(machine, view, version),
      request,
      overrides,
    )?)
  }

  pub(crate) fn espace_call(
    &self,
    request: TransactionRequest,
    selector: StateSelector,
    overrides: VirtualExecutionOverrides,
  ) -> Result<Vec<u8>, RuntimeSimulationError> {
    Ok(self.simulation(request, selector, overrides)?.call()?)
  }

  pub(crate) fn espace_estimate_gas(
    &self,
    request: TransactionRequest,
    selector: StateSelector,
    overrides: VirtualExecutionOverrides,
  ) -> Result<TransactionEstimate, RuntimeSimulationError> {
    Ok(self.simulation(request, selector, overrides)?.estimate()?)
  }

  pub(crate) fn espace_create_access_list(
    &self,
    request: TransactionRequest,
    selector: StateSelector,
    overrides: VirtualExecutionOverrides,
  ) -> Result<AccessListResult, RuntimeSimulationError> {
    Ok(
      self
        .simulation(request, selector, overrides)?
        .create_access_list()?,
    )
  }

  pub(crate) fn espace_debug_trace_call(
    &self,
    request: TransactionRequest,
    selector: StateSelector,
    overrides: VirtualExecutionOverrides,
    tracer: GethTracer,
  ) -> Result<GethTraceOutput, RuntimeSimulationError> {
    let simulation = self.simulation(request, selector, overrides)?;
    if matches!(tracer, GethTracer::Noop) {
      return Ok(GethTraceOutput::Noop);
    }
    let (trace, tx_gas_used) = simulation.trace_execution()?;
    Ok(GethTraceOutput::from_execution(&trace, tx_gas_used, tracer))
  }

  pub(crate) fn espace_trace_call(
    &self,
    request: TransactionRequest,
    selector: StateSelector,
    overrides: VirtualExecutionOverrides,
  ) -> Result<EspaceTraceCallResults, RuntimeSimulationError> {
    let (trace, _) = self
      .simulation(request, selector, overrides)?
      .trace_execution()?;
    Ok(espace_trace_call(&trace))
  }
}
