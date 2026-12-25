use super::*;
use object::write::Object as WritableObject;
use object::{Architecture, BinaryFormat, Endianness, SectionKind};
fn config_record() -> ChainConfig {
    ChainConfig {
        chain_id: 4321,
        chain_name: "old-chain".to_owned(),
        chain_hash_overrides: Vec::new(),
        hyperlane_bridge_domain: None,
        accept_legacy_v0_txs_until_height: 0,
    }
}

fn template() -> ChainHashTemplate {
    ChainHashTemplate::new([3; 32], vec![0, 1, 2, 3], [4; 32])
}

fn chain_data_section_bytes(config: &ChainConfig) -> Vec<u8> {
    let mut section = vec![9; 37];
    section.extend_from_slice(&encode_chain_config_record(config).unwrap());
    section.extend_from_slice(&[8; 29]);
    section
}

fn elf_with_sections(chain_data: &[u8], template_bytes: &[u8]) -> Vec<u8> {
    let mut elf = WritableObject::new(BinaryFormat::Elf, Architecture::X86_64, Endianness::Little);
    let chain_data_id = elf.add_section(
        Vec::new(),
        CHAIN_DATA_ELF_SECTION_NAME.as_bytes().to_vec(),
        SectionKind::ReadOnlyData,
    );
    elf.append_section_data(chain_data_id, chain_data, 8);
    let template_id = elf.add_section(
        Vec::new(),
        CHAIN_HASH_TEMPLATE_ELF_SECTION_NAME.as_bytes().to_vec(),
        SectionKind::ReadOnlyData,
    );
    elf.append_section_data(template_id, template_bytes, 1);
    elf.write().unwrap()
}

fn synthetic_elf(config: &ChainConfig) -> Vec<u8> {
    elf_with_sections(
        &chain_data_section_bytes(config),
        &template().borsh_bytes().unwrap(),
    )
}

#[test]
fn patch_changes_only_the_fixed_record() {
    let old = config_record();
    let input = synthetic_elf(&old);
    let (offset, _) = find_chain_config_record(&input).unwrap();
    let mut replacement = old;
    replacement.chain_id = 54321;
    replacement.chain_name = "new-chain".to_owned();
    let (output, patched_offset) = patch_chain_config_record(&input, &replacement).unwrap();

    assert_eq!(patched_offset, offset);
    assert_eq!(&output[..offset], &input[..offset]);
    assert_eq!(
        &output[offset + CHAIN_CONFIG_RECORD_SIZE..],
        &input[offset + CHAIN_CONFIG_RECORD_SIZE..]
    );
    assert_eq!(find_chain_config_record(&output).unwrap().1, replacement);

    let (idempotent_output, idempotent_offset) =
        patch_chain_config_record(&output, &replacement).unwrap();
    assert_eq!(idempotent_offset, offset);
    assert_eq!(idempotent_output, output);
}

#[test]
fn duplicate_valid_records_are_rejected() {
    let mut section = chain_data_section_bytes(&config_record());
    section.extend_from_slice(&encode_chain_config_record(&config_record()).unwrap());
    let input = elf_with_sections(&section, &template().borsh_bytes().unwrap());
    assert!(find_chain_config_record(&input)
        .unwrap_err()
        .to_string()
        .contains("2 valid"));
}

#[test]
fn valid_record_outside_chain_data_section_is_ignored() {
    let mut input = synthetic_elf(&config_record());
    input.extend_from_slice(&encode_chain_config_record(&config_record()).unwrap());
    assert_eq!(find_chain_config_record(&input).unwrap().1, config_record());
}

#[test]
fn malformed_template_is_rejected() {
    let mut template_bytes = template().borsh_bytes().unwrap();
    template_bytes.pop();
    let input = elf_with_sections(&chain_data_section_bytes(&config_record()), &template_bytes);
    assert!(find_chain_hash_template(&input).is_err());
}

#[test]
fn constants_toml_supplies_all_patchable_values() {
    let chain_hash: [u8; 32] = std::array::from_fn(|index| 0xab_u8.wrapping_add(index as u8));
    let hash = chain_hash
        .iter()
        .fold("0x".to_owned(), |hex, byte| format!("{hex}{byte:02x}"));
    let constants = format!(
        r#"
[constants]
CHAIN_ID = 54321
CHAIN_NAME = "new-chain"
CHAIN_HASH_OVERRIDES = [{{ start_height = 0, end_height = 1200, chain_hash = "{hash}", grace_period = 300 }}]
HYPERLANE_BRIDGE_DOMAIN = 5556
ACCEPT_LEGACY_V0_TXS_UNTIL_HEIGHT = 430_000
UNRELATED_CONSTANT = 7

[gas]
another_unrelated_value = 1
"#
    );
    let parsed = parse_constants_toml(constants.as_bytes()).unwrap();
    assert_eq!(
        parsed,
        ChainConfig {
            chain_id: 54321,
            chain_name: "new-chain".to_owned(),
            chain_hash_overrides: vec![sov_chain_config::ChainHashOverride {
                start_height: 0,
                end_height: 1200,
                chain_hash,
                grace_period: 300,
            }],
            hyperlane_bridge_domain: Some(5556),
            accept_legacy_v0_txs_until_height: 430_000,
        }
    );
}

#[test]
fn native_only_bundle_supports_mock_zkvm() {
    let temp = tempfile::tempdir().unwrap();
    let input_path = temp.path().join("rollup");
    fs::write(&input_path, synthetic_elf(&config_record())).unwrap();
    let constants_path = temp.path().join("constants.toml");
    fs::write(
        &constants_path,
        "[constants]\nCHAIN_ID = 54321\nCHAIN_NAME = \"mock-chain\"\nCHAIN_HASH_OVERRIDES = []\n",
    )
    .unwrap();
    let output_dir = temp.path().join("output");

    let manifest = build_bundle(&PatchOptions {
        native_binaries: vec![input_path],
        sp1_inner_elf: None,
        sp1_outer_elf: None,
        constants_toml: constants_path,
        output_dir: output_dir.clone(),
    })
    .unwrap();

    assert!(manifest.sp1.is_none());
    assert_eq!(manifest.artifacts.len(), 1);
    let output = fs::read(output_dir.join("native/rollup")).unwrap();
    let patched = find_chain_config_record(&output).unwrap().1;
    assert_eq!(patched.chain_id, 54321);
    assert_eq!(patched.chain_name, "mock-chain");
}
