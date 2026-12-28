//! Read-only Sovereign precompile support for the EVM module.

pub use alloy_primitives::Address;
use alloy_primitives::Bytes;
use revm::context_interface::{ContextTr, JournalTr, LocalContextTr};
use revm::database::State as RevmState;
use revm::handler::{EthPrecompiles, PrecompileProvider};
use revm::interpreter::{CallInputs, Gas, InstructionResult, InterpreterResult};
use sov_modules_api::{Context as SovContext, Spec, TxState};
use std::collections::BTreeSet;

mod bank_balance;
mod sequencing_timestamp;
mod traits;

pub use bank_balance::{BankBalancePrecompile, BANK_BALANCE_PRECOMPILE_ADDRESS};
pub use sequencing_timestamp::{
    SequencingTimestampPrecompile, SEQUENCING_TIMESTAMP_PRECOMPILE_ADDRESS,
};
pub use traits::{EvmPrecompile, EvmPrecompileSet, NoCustomPrecompiles};

/// Result type for Sovereign precompile execution.
pub type PrecompileResult = Result<PrecompileOutput, PrecompileError>;

/// Output from a successful Sovereign precompile execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrecompileOutput {
    /// EVM gas consumed by the precompile.
    pub gas_used: u64,
    /// Bytes returned to the EVM caller.
    pub bytes: Bytes,
}

/// Error from a Sovereign precompile.
///
/// Every variant except [`PrecompileError::Revert`] halts the call frame: all forwarded gas is
/// consumed and the caller receives empty return data.
#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
pub enum PrecompileError {
    /// The precompile ran out of EVM gas.
    #[error("precompile out of gas")]
    OutOfGas,
    /// The precompile input was invalid.
    #[error("invalid precompile input: {0}")]
    InvalidInput(String),
    /// The precompile failed while reading Sovereign state.
    #[error("precompile state error: {0}")]
    State(String),
    /// The precompile reverted, like a Solidity `revert`: unspent gas is refunded and `output` is
    /// returned to the caller.
    ///
    /// Contracts can observe both fields, so they must be identical in native execution, DA replay
    /// and zk execution. For a precompile that is already live, replacing another error with this
    /// one is state-breaking and must be gated by an activation height.
    #[error("precompile reverted with output {output}")]
    Revert {
        /// EVM gas consumed by the precompile. The call runs out of gas if this exceeds its limit.
        gas_used: u64,
        /// Revert data returned to the EVM caller, conventionally an ABI-encoded Solidity error.
        output: Bytes,
    },
}

/// Execution environment passed to Sovereign precompiles.
///
/// This API is intended for read-only precompiles. The underlying state is mutable because metered
/// state reads in the SDK require `&mut` access. Writes from precompiles are unsupported because
/// they do not participate in revm's call-frame journal and would have incorrect revert semantics.
pub struct EvmPrecompileEnv<'a, S: Spec, ST: TxState<S>> {
    /// The Sovereign state accessor for this EVM execution.
    pub state: &'a mut ST,
    /// The Sovereign transaction context, when execution is happening inside an SDK transaction.
    pub sov_context: Option<&'a SovContext<S>>,
}

/// Internal adapter for revm database wrappers that can expose Sovereign transaction state.
pub(crate) trait PrecompileDb<S: Spec> {
    type State: TxState<S>;

    fn precompile_state_mut(&mut self) -> &mut Self::State;
}

impl<S: Spec, T: PrecompileDb<S>> PrecompileDb<S> for &mut T {
    type State = T::State;

    fn precompile_state_mut(&mut self) -> &mut Self::State {
        (*self).precompile_state_mut()
    }
}

impl<S: Spec, DB: PrecompileDb<S>> PrecompileDb<S> for RevmState<DB> {
    type State = DB::State;

    fn precompile_state_mut(&mut self) -> &mut Self::State {
        self.database.precompile_state_mut()
    }
}

/// revm precompile provider that combines Ethereum precompiles with Sovereign precompiles.
#[derive(Clone)]
pub(crate) struct SovPrecompileProvider<'a, S: Spec, P: EvmPrecompileSet<S>> {
    eth: EthPrecompiles,
    custom: P,
    sov_context: Option<&'a SovContext<S>>,
    enabled_custom_precompiles: BTreeSet<Address>,
}

impl<'a, S: Spec, P: EvmPrecompileSet<S>> SovPrecompileProvider<'a, S, P> {
    pub(crate) fn new(
        custom: P,
        sov_context: Option<&'a SovContext<S>>,
        enabled_custom_precompiles: BTreeSet<Address>,
    ) -> Self {
        let () = P::CHECK_ADDRESSES;
        let eth = EthPrecompiles::default();

        Self {
            eth,
            custom,
            sov_context,
            enabled_custom_precompiles,
        }
    }

    fn custom_precompile_enabled(&self, address: &Address) -> bool {
        self.enabled_custom_precompiles.contains(address) && P::ADDRESSES.contains(address)
    }
}

impl<'a, S, P, CTX> PrecompileProvider<CTX> for SovPrecompileProvider<'a, S, P>
where
    S: Spec,
    P: EvmPrecompileSet<S>,
    CTX: ContextTr,
    CTX::Db: PrecompileDb<S>,
{
    type Output = InterpreterResult;

    fn set_spec(
        &mut self,
        spec: <<CTX as ContextTr>::Cfg as revm::context_interface::Cfg>::Spec,
    ) -> bool {
        <EthPrecompiles as PrecompileProvider<CTX>>::set_spec(&mut self.eth, spec)
    }

    fn run(&mut self, ctx: &mut CTX, inputs: &CallInputs) -> Result<Option<Self::Output>, String> {
        let address = inputs.target_address;

        if self.eth.contains(&address) {
            return self.eth.run(ctx, inputs);
        }

        if !self.custom_precompile_enabled(&address) {
            return Ok(None);
        }

        let result = {
            let input = inputs.input.bytes(ctx);
            let state = ctx.db_mut().precompile_state_mut();
            let mut env = EvmPrecompileEnv {
                state,
                sov_context: self.sov_context,
            };

            self.custom
                .execute(address, &input, inputs.gas_limit, &mut env)
        };

        if let Err(error) = &result {
            // The error context only describes halts. Out-of-gas has its own halt reason, and
            // reverts carry their own output.
            let needs_error_context = !matches!(
                error,
                PrecompileError::OutOfGas | PrecompileError::Revert { .. }
            );
            if needs_error_context && ctx.journal().depth() == 1 {
                ctx.local_mut()
                    .set_precompile_error_context(error.to_string());
            }
        }

        Ok(Some(convert_to_interpreter_result(
            result,
            inputs.gas_limit,
        )))
    }

    fn warm_addresses(&self) -> Box<impl Iterator<Item = Address>> {
        Box::new(
            self.eth.warm_addresses().chain(
                self.enabled_custom_precompiles
                    .iter()
                    .copied()
                    .filter(|address| P::ADDRESSES.contains(address)),
            ),
        )
    }

    fn contains(&self, address: &Address) -> bool {
        self.eth.contains(address) || self.custom_precompile_enabled(address)
    }
}

fn convert_to_interpreter_result(result: PrecompileResult, gas_limit: u64) -> InterpreterResult {
    let (result, gas_used, output) = match result {
        Ok(output) => (InstructionResult::Return, output.gas_used, output.bytes),
        Err(PrecompileError::Revert { gas_used, output }) => {
            (InstructionResult::Revert, gas_used, output)
        }
        Err(PrecompileError::OutOfGas) => (InstructionResult::PrecompileOOG, 0, Bytes::new()),
        Err(PrecompileError::InvalidInput(_) | PrecompileError::State(_)) => {
            (InstructionResult::PrecompileError, 0, Bytes::new())
        }
    };

    let mut gas = Gas::new(gas_limit);
    if !gas.record_cost(gas_used) {
        return InterpreterResult {
            result: InstructionResult::PrecompileOOG,
            gas: Gas::new(gas_limit),
            output: Bytes::new(),
        };
    }
    InterpreterResult {
        result,
        gas,
        output,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interpreter_result_reports_oog_when_output_cost_exceeds_limit() {
        let result = convert_to_interpreter_result(
            Ok(PrecompileOutput {
                gas_used: 10,
                bytes: Bytes::from_static(b"unused"),
            }),
            9,
        );
        assert_eq!(result.result, InstructionResult::PrecompileOOG);
    }

    // Halts must keep `Gas::new(gas_limit)` and empty output: changing either is state-breaking.
    #[test]
    fn interpreter_result_halts_with_unchanged_gas_and_empty_output() {
        let gas_limit = 1_000;
        for (error, expected_result) in [
            (PrecompileError::OutOfGas, InstructionResult::PrecompileOOG),
            (
                PrecompileError::InvalidInput("bad input".to_string()),
                InstructionResult::PrecompileError,
            ),
            (
                PrecompileError::State("bad state".to_string()),
                InstructionResult::PrecompileError,
            ),
        ] {
            let result = convert_to_interpreter_result(Err(error), gas_limit);
            assert_eq!(result.result, expected_result);
            assert_eq!(result.gas, Gas::new(gas_limit));
            assert_eq!(result.output, Bytes::new());
        }
    }

    #[test]
    fn interpreter_result_reports_revert_with_output_and_unspent_gas() {
        let output = Bytes::from_static(b"revert data");
        let result = convert_to_interpreter_result(
            Err(PrecompileError::Revert {
                gas_used: 300,
                output: output.clone(),
            }),
            1_000,
        );
        assert_eq!(result.result, InstructionResult::Revert);
        assert_eq!(result.gas.remaining(), 700);
        assert_eq!(result.output, output);
    }

    #[test]
    fn interpreter_result_reports_oog_when_revert_cost_exceeds_limit() {
        let result = convert_to_interpreter_result(
            Err(PrecompileError::Revert {
                gas_used: 10,
                output: Bytes::from_static(b"unused"),
            }),
            9,
        );
        assert_eq!(result.result, InstructionResult::PrecompileOOG);
        assert_eq!(result.output, Bytes::new());
    }
}
