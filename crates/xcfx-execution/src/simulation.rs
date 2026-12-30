//! Isolated call, gas estimation, access-list, and trace simulation over one fixed view.

mod access_list;
mod estimation;
mod observer;
mod overrides;
mod prepare;
#[cfg(test)]
mod tests;
mod validation;

pub use overrides::{
  AccountOverride, EnvironmentOverrides, SimulationOverrides, StateOverrides, StorageOverride,
};
pub use prepare::{SimulationEnv, SimulationRequest};

use cfx_executor::{
  executive::{
    ChargeCollateral, Executed, ExecutionError, ExecutionOutcome, ExecutiveContext, ToRepackError,
    TransactOptions, TransactSettings, TxDropError,
  },
  machine::Machine,
  observer::ExecutiveObserver,
};
use cfx_types::{Address, Space, U256};
use cfx_vm_types::{Env, Spec};
use primitives::{
  AccessList, SignedTransaction, block::BlockHeight, transaction::TransactionError,
};
use thiserror::Error;
use xcfx_state::{State, balance::BalanceChangeError};

use crate::trace::TransactionTracer;

use estimation::{EvaluatedExecution, EvaluationOutcome};
use observer::{AccessListObserver, ExecutionObserver, ObservedExecution};
use prepare::SimulationOptions;

/// Outcome-level failure reported when a simulated transaction cannot complete.
#[derive(Debug, Error)]
pub enum SimulationFailure {
  #[error("transaction was not executed: {0:?}")]
  Drop(TxDropError),
  #[error("transaction was not executed: {0:?}")]
  Repack(ToRepackError),
  #[error("execution failed: {error:?}")]
  Execution {
    error: ExecutionError,
    output: Vec<u8>,
    // Present for Core, whose estimate RPC formats the observed unwind chain.
    errors: Option<Vec<(Address, String)>>,
  },
}

/// Errors produced while preparing, validating, or executing a [`Simulation`].
#[derive(Debug, Error)]
pub enum SimulationError {
  #[error("{0}")]
  InvalidInput(String),
  #[error(transparent)]
  Transaction(#[from] TransactionError),
  #[error("simulation state access failed")]
  State(#[from] cfx_statedb::Error),
  #[error(transparent)]
  Execution(Box<SimulationFailure>),
  #[error("{0}")]
  Limit(String),
}

impl From<SimulationFailure> for SimulationError {
  fn from(error: SimulationFailure) -> Self {
    Self::Execution(Box::new(error))
  }
}

impl From<BalanceChangeError> for SimulationError {
  fn from(error: BalanceChangeError) -> Self {
    match error {
      BalanceChangeError::State(error) => Self::State(error),
      other => Self::Limit(other.to_string()),
    }
  }
}

/// Gas and Core storage-collateral limits estimated by a simulation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TransactionEstimate {
  pub gas_limit: U256,
  pub storage_limit: u64,
}

/// Result returned by [`Simulation::create_access_list`].
#[derive(Debug)]
pub struct AccessListResult {
  pub access_list: AccessList,
  pub gas_used: U256,
  pub error: Option<SimulationFailure>,
}

enum ObservedOutcome {
  NotExecuted(SimulationFailure),
  Failed(ExecutionError, ObservedExecution),
  Finished(ObservedExecution),
}

/// Owns one private state for the entire operation; no outcome publishes it.
/// Multi-pass execution restores this state's prepared baseline between rounds.
pub struct Simulation<'a> {
  context: SimulationContext<'a>,
  transaction: SignedTransaction,
}

struct SimulationContext<'a> {
  state: State<'static>,
  env: Env,
  spec: Spec,
  validation_height: BlockHeight,
  machine: &'a Machine,
  options: SimulationOptions,
}

impl Simulation<'_> {
  /// Executes the call and returns raw EVM return data.
  /// For eSpace calls with a sender, gas limit and price, the executor already
  /// checks the supplied budget. Estimation headroom is not part of that budget.
  pub fn call(self) -> Result<Vec<u8>, SimulationError> {
    if self.transaction.space() == Space::Ethereum && self.context.options.charge_gas() {
      let (executed, error) = self.execute_without_estimation(())?;
      return match error {
        None => Ok(executed.output),
        Some(error) => Err(SimulationError::from(SimulationFailure::Execution {
          error,
          output: executed.output,
          errors: None,
        })),
      };
    }
    Ok(self.execute_with_estimation()?.output)
  }

  /// Estimates required gas limit and Core storage collateral limit.
  pub fn estimate(self) -> Result<TransactionEstimate, SimulationError> {
    Ok(self.execute_with_estimation()?.estimate)
  }

  /// Traces one execution using the prepared transaction and its effective environment.
  pub fn trace_execution<Tracer: TransactionTracer>(
    self,
    tracer: Tracer,
  ) -> Result<Tracer::Trace, SimulationError> {
    let observer = tracer
      .observer(&self.transaction.unsigned, &self.context.env)
      .map_err(SimulationError::InvalidInput)?;
    let (mut executed, _) = self.execute_without_estimation(observer)?;
    Ok(Tracer::take_trace(&mut executed))
  }

  fn execute_with_estimation(mut self) -> Result<EvaluatedExecution, SimulationError> {
    match self.context.evaluate(&self.transaction)? {
      EvaluationOutcome::Finished(result) => Ok(result),
      EvaluationOutcome::NotExecuted(failure) | EvaluationOutcome::Failed { failure, .. } => {
        Err(failure.into())
      }
    }
  }

  fn execute_without_estimation(
    mut self,
    observer: impl ExecutiveObserver,
  ) -> Result<(Executed, Option<ExecutionError>), SimulationError> {
    let outcome = self.context.execute_with_observer(
      &self.transaction,
      ChargeCollateral::EstimateSender,
      observer,
    )?;

    match outcome {
      ExecutionOutcome::NotExecutedDrop(error) => Err(SimulationFailure::Drop(error).into()),
      ExecutionOutcome::NotExecutedToReconsiderPacking(error) => {
        Err(SimulationFailure::Repack(error).into())
      }
      ExecutionOutcome::Finished(executed) => Ok((executed, None)),
      ExecutionOutcome::ExecutionErrorBumpNonce(error, executed) => Ok((executed, Some(error))),
    }
  }
}

impl SimulationContext<'_> {
  fn execute_with_observer<O: ExecutiveObserver>(
    &mut self,
    transaction: &SignedTransaction,
    collateral: ChargeCollateral,
    observer: O,
  ) -> cfx_statedb::Result<ExecutionOutcome> {
    // Saving finalizes overrides and clears warmth from reads after the previous restore.
    let saved = self.state.save();
    let mut env = self.env.clone();
    env.transaction_hash = transaction.hash();
    let outcome = ExecutiveContext::new(&mut self.state, &env, self.machine, &self.spec).transact(
      transaction,
      TransactOptions {
        observer,
        settings: TransactSettings {
          charge_collateral: collateral,
          charge_gas: self.options.charge_gas(),
          check_base_price: self.options.has_price(),
          check_epoch_bound: false,
          forbid_eoa_with_code: false,
        },
      },
    )?;
    // Restore is only for further rounds. A database failure returns above;
    // the caller then drops the whole private State, including checkpoints.
    self.state.update_state_post_tx_execution(false);
    self.state.restore(saved);
    Ok(outcome)
  }

  fn transact(
    &mut self,
    transaction: &SignedTransaction,
    collateral: ChargeCollateral,
    access_list: Option<AccessListObserver>,
  ) -> Result<ObservedOutcome, SimulationError> {
    let outcome = self.execute_with_observer(
      transaction,
      collateral,
      ExecutionObserver::new(transaction.space(), access_list),
    )?;
    Ok(match outcome {
      ExecutionOutcome::NotExecutedDrop(error) => {
        ObservedOutcome::NotExecuted(SimulationFailure::Drop(error))
      }
      ExecutionOutcome::NotExecutedToReconsiderPacking(error) => {
        ObservedOutcome::NotExecuted(SimulationFailure::Repack(error))
      }
      ExecutionOutcome::ExecutionErrorBumpNonce(error, executed) => {
        ObservedOutcome::Failed(error, ObservedExecution::new(executed, &self.state)?)
      }
      ExecutionOutcome::Finished(executed) => {
        ObservedOutcome::Finished(ObservedExecution::new(executed, &self.state)?)
      }
    })
  }
}
