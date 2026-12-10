# sov-pq-frame-tx

**Prototype.** Post-quantum EVM transactions for the Sovereign SDK, following Ethereum's roadmap:

- type `0x06` frame transactions, a subset of [EIP-8141](https://eips.ethereum.org/EIPS/eip-8141):
  one `DEP_VERIFY` frame and one `SENDER` frame, validated natively (no new EVM opcodes);
- [leanSPHINCS](https://github.com/leanEthereum/leanVM) signatures (pinned leanVM revision, parameters not final);
- [EIP-8288](https://eips.ethereum.org/EIPS/eip-8288) aggregation: the preferred sequencer strips the signatures
  from the batches it posts to DA and attaches one leanVM proof of all of them;
- key rotation, through an EVM call to a key registry system contract predeployed at genesis
  (`key_registry::genesis_account`).

The design is described in `docs/pq-evm/PLAN.md`. Aggregate verification is native-only: zk guests panic on batches
that carry an aggregate proof.
