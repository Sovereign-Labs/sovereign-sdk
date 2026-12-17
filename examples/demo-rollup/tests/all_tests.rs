mod bank;
// `sov-chain-config-patcher` only patches ELF artifacts (Linux native binaries and SP1 guests),
// and the test strips the node binary with `objcopy`; Mach-O patching is not supported.
#[cfg(target_os = "linux")]
mod binary_patching;
mod evm;
mod external_mock_da;
mod forced_sequencer_registration;
mod metrics;
mod migrations;
mod prover;
mod replica;
mod rest_api;
mod restart;
mod resync;
mod test_helpers;
mod wallet;
mod zk_proving;
