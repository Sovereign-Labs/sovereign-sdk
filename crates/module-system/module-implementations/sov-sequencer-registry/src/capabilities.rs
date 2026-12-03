use std::convert::Infallible;

use sov_bank::derived_holder::DerivedHolder;
use sov_bank::error::TransferTokenError;
use sov_bank::{config_gas_token_id, Coins, IntoPayable, Payable};
use sov_modules_api::prelude::UnwrapInfallible;
use sov_modules_api::{Amount, DaSpec, InfallibleStateAccessor, Spec, StateReader, StateWriter};
use sov_state::{Kernel, User};

use crate::{BalanceState, KnownSequencer, RetiredDaAddress, SequencerRegistry};

impl<S: Spec> SequencerRegistry<S> {
    /// Returns the preferred sequencer, or [`None`] it wasn't set.
    pub fn preferred_sequencer(
        &self,
        scratchpad: &mut impl InfallibleStateAccessor,
    ) -> Option<<S::Da as DaSpec>::Address> {
        self.preferred_sequencer.get(scratchpad).unwrap_infallible()
    }

    /// Returns whether the preferred sequencer rotated its DA address since the last call.
    /// Preferred blobs stored before the rotation were posted by the retired address and must
    /// be dropped by the caller.
    pub fn take_preferred_da_address_rotated<
        Accessor: StateReader<User, Error = Infallible> + StateWriter<User, Error = Infallible>,
    >(
        &mut self,
        state: &mut Accessor,
    ) -> bool {
        let rotated = self
            .preferred_da_address_rotated
            .get(state)
            .unwrap_infallible()
            .is_some();
        if rotated {
            self.preferred_da_address_rotated
                .delete(state)
                .unwrap_infallible();
        }
        rotated
    }

    /// Transfers a portion of the sequencer's stake to the beneficiary and decreases the staked balance.
    pub fn remove_part_of_the_stake<
        Accessor: StateWriter<Kernel, Error = Infallible>
            + StateWriter<User, Error = Infallible>
            + StateReader<Kernel, Error = Infallible>
            + StateReader<User, Error = Infallible>,
    >(
        &mut self,
        sequencer: &<S::Da as DaSpec>::Address,
        beneficiary: impl Payable<S>,
        amount: Amount,
        state: &mut Accessor,
    ) -> Result<(), anyhow::Error> {
        let updated_sequencer = self.checked_sub_stake(sequencer, amount, state)?;

        let coins = Coins {
            amount,
            token_id: config_gas_token_id(),
        };
        self.bank
            .transfer_from(self.id.clone().to_payable(), beneficiary, coins, state)?;

        self.known_sequencers
            .set(sequencer, &updated_sequencer, state)
            .unwrap_infallible();
        Ok(())
    }

    /// Moves a portion of the sequencer's stake into the escrow entry for `holder`.
    /// The tokens stay in the registry's bank account, so user space is not modified.
    pub fn reserve_part_of_the_stake<
        Accessor: StateWriter<Kernel, Error = Infallible> + StateReader<Kernel, Error = Infallible>,
    >(
        &mut self,
        sequencer: &<S::Da as DaSpec>::Address,
        holder: &DerivedHolder,
        amount: Amount,
        state: &mut Accessor,
    ) -> Result<(), anyhow::Error> {
        let updated_sequencer = self.checked_sub_stake(sequencer, amount, state)?;

        assert!(
            self.escrow.get(holder, state).unwrap_infallible().is_none(),
            "Duplicate writes to a single derived holder {holder}. This is a bug, please report it."
        );
        self.escrow.set(holder, &amount, state).unwrap_infallible();

        self.known_sequencers
            .set(sequencer, &updated_sequencer, state)
            .unwrap_infallible();
        Ok(())
    }

    /// Returns the entry of the given sequencer with `amount` subtracted from its stake, or an
    /// error if the sequencer is not registered, not active, or its stake is too low.
    /// Nothing is written: the caller stores the entry once the subtracted amount is accounted for.
    fn checked_sub_stake<Accessor: StateReader<Kernel, Error = Infallible>>(
        &self,
        sequencer: &<S::Da as DaSpec>::Address,
        amount: Amount,
        state: &mut Accessor,
    ) -> Result<KnownSequencer<S>, anyhow::Error> {
        let Some(mut known_sequencer) = self
            .known_sequencers
            .get(sequencer, state)
            .unwrap_infallible()
        else {
            anyhow::bail!("Sequencer {} is not registered", sequencer)
        };
        // The sequencer has to be active in order to use their stake for blob submission.
        if known_sequencer.balance_state != BalanceState::Active {
            anyhow::bail!("Sequencer {} is not active", sequencer);
        }
        known_sequencer.balance = known_sequencer.balance.checked_sub(amount).ok_or_else(|| {
            anyhow::anyhow!(
                "Sequencer's: {} stake is too low. Current stake: {}, amount to deduct: {}",
                sequencer,
                known_sequencer.balance,
                amount
            )
        })?;
        Ok(known_sequencer)
    }

    /// Increases the staked balance of the sequencer by transferring the given amount from the sender to the SequencerRegistry module.
    pub fn add_to_stake<
        Accessor: StateWriter<Kernel, Error = Infallible>
            + StateWriter<User, Error = Infallible>
            + StateReader<Kernel, Error = Infallible>
            + StateReader<User, Error = Infallible>,
    >(
        &mut self,
        sender: impl Payable<S>,
        sequencer: &<S::Da as DaSpec>::Address,
        amount: Amount,
        state: &mut Accessor,
    ) -> Result<(), AddToStakeError<S>> {
        // Funds addressed to a DA address retired by a rotation go to the sequencer's current
        // DA address. A retired address is never registered (registering it deletes the retired
        // entry), so the retired lookup is only needed when the address is unknown.
        let registered = match self
            .known_sequencers
            .get(sequencer, state)
            .unwrap_infallible()
        {
            Some(known) => Some((*sequencer, known)),
            None => self.retired_successor(sequencer, state),
        };
        if let Some((
            sequencer,
            KnownSequencer {
                address,
                balance,
                balance_state,
            },
        )) = registered
        {
            // Note that we don't check if the sequencer is active here, because the sequencer can get
            // refunded from escrow while their withdrawal is pending. In fact, that's the whole point of the
            // withdrawal period - to wait until all possible escrows involving the sequencer are resolved.
            let new_balance =
                balance
                    .checked_add(amount)
                    .ok_or_else(|| AddToStakeError::BalanceOverflow {
                        sequencer,
                        original_balance: balance,
                        amount_to_add: amount,
                    })?;

            let coins = Coins {
                amount,
                token_id: config_gas_token_id(),
            };
            self.bank
                .transfer_from(sender, self.id.to_payable(), coins, state)?;

            self.known_sequencers
                .set(
                    &sequencer,
                    &KnownSequencer {
                        address,
                        balance: new_balance,
                        balance_state,
                    },
                    state,
                )
                .unwrap_infallible();

            Ok(())
        } else {
            Err(AddToStakeError::SequencerNotRegistered {
                sequencer: *sequencer,
            })
        }
    }

    /// Returns the registration that `da_address` was rotated into, if `da_address` is retired
    /// and that registration is still active.
    fn retired_successor<
        Accessor: StateReader<Kernel, Error = Infallible> + StateReader<User, Error = Infallible>,
    >(
        &self,
        da_address: &<S::Da as DaSpec>::Address,
        state: &mut Accessor,
    ) -> Option<(<S::Da as DaSpec>::Address, KnownSequencer<S>)> {
        let retired = self
            .retired_da_addresses
            .get(da_address, state)
            .unwrap_infallible()?;
        let successor = self.active_successor(&retired, state).unwrap_infallible()?;
        let known = self
            .known_sequencers
            .get(&successor, state)
            .unwrap_infallible()?;
        Some((successor, known))
    }

    /// Returns the registered DA address that `retired` was rotated into, or [`None`] if that
    /// registration has since been withdrawn or slashed.
    pub(crate) fn active_successor<E>(
        &self,
        retired: &RetiredDaAddress<S>,
        state: &mut impl StateReader<Kernel, Error = E>,
    ) -> Result<Option<<S::Da as DaSpec>::Address>, E> {
        let Some(current) = self
            .current_da_address_by_sequencer
            .get(&retired.sequencer, state)?
        else {
            return Ok(None);
        };
        if current.registration_id != retired.registration_id {
            return Ok(None);
        }

        Ok(self
            .known_sequencers
            .get(&current.current_da_address, state)?
            .is_some_and(|known| known.address == retired.sequencer)
            .then_some(current.current_da_address))
    }
}

/// Errors that can arise when incrementing a sequencer's stake
#[derive(thiserror::Error, Debug)]
pub enum AddToStakeError<S: Spec> {
    /// The bank transfer failed
    #[error(transparent)]
    Bank(#[from] TransferTokenError),
    /// The sequencer is not in the registry, e.g. because it was slashed after one of its blobs was queued.
    #[error("Sequencer {sequencer} is not registered")]
    SequencerNotRegistered {
        /// DA address of the sequencer.
        sequencer: <S::Da as DaSpec>::Address,
    },
    /// The sequencer balance would overflow if rewarded in this way
    #[error("Balance overflow for {sequencer} while trying to add to their stake. original_balance: {original_balance}. amount_to_add: {amount_to_add}")]
    BalanceOverflow {
        /// DA address of the sequencer.
        sequencer: <S::Da as DaSpec>::Address,
        /// The sequencer's previous balance
        original_balance: Amount,
        /// the amount to add
        amount_to_add: Amount,
    },
}
