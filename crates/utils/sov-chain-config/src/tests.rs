use super::*;

/// A chain hash whose bytes all differ, so byte-order mistakes are visible.
fn chain_hash(first_byte: u8) -> [u8; 32] {
    std::array::from_fn(|index| first_byte.wrapping_add(index as u8))
}

fn hash_override(start_height: u64, end_height: u64, first_byte: u8) -> ChainHashOverride {
    ChainHashOverride {
        start_height,
        end_height,
        chain_hash: chain_hash(first_byte),
        grace_period: 10,
    }
}

fn record() -> ChainConfig {
    ChainConfig {
        chain_id: 4321,
        chain_name: "A variable length chain name".to_owned(),
        chain_hash_overrides: vec![hash_override(0, 100, 1), hash_override(100, 200, 2)],
        hyperlane_bridge_domain: Some(5555),
        accept_legacy_v0_txs_until_height: 430_000,
    }
}

#[test]
fn fixed_record_roundtrip() {
    let expected = record();
    let encoded = encode_chain_config_record(&expected).unwrap();
    assert_eq!(encoded.len(), CHAIN_CONFIG_RECORD_SIZE);
    assert_eq!(decode_chain_config_record(&encoded).unwrap(), expected);
}

#[test]
fn rejects_body_corruption() {
    let mut encoded = encode_chain_config_record(&record()).unwrap();
    encoded[BINARY_SECTION_HEADER_LEN + 8] ^= 1;
    let error = decode_chain_config_record(&encoded).unwrap_err();
    let ChainConfigError::BinarySection(inner) = error else {
        panic!("expected a binary-section error, got: {error}");
    };
    assert_eq!(inner, BinarySectionError::DigestMismatch);
}

#[test]
fn rejects_nonzero_padding_with_a_valid_digest() {
    let payload = [1, 2, 3];
    let mut encoded = encode_binary_section(CHAIN_CONFIG_SPEC, &payload).unwrap();
    *encoded.last_mut().unwrap() = 1;
    let digest = binary_section_digest(CHAIN_CONFIG_SPEC, payload.len(), &payload);
    encoded[RECORD_DIGEST_OFFSET..BINARY_SECTION_HEADER_LEN].copy_from_slice(&digest);

    assert_eq!(
        decode_binary_section(CHAIN_CONFIG_SPEC, &encoded).unwrap_err(),
        BinarySectionError::NonZeroPadding
    );
}

#[test]
fn rejects_non_contiguous_override_ranges() {
    let mut record = record();
    record.chain_hash_overrides[1].start_height = 101;
    let error = encode_chain_config_record(&record).unwrap_err();
    let ChainConfigError::NonContiguousOverrides {
        previous_end,
        next_start,
    } = error
    else {
        panic!("expected a non-contiguous overrides error, got: {error}");
    };
    assert_eq!((previous_end, next_start), (100, 101));
}

#[test]
fn rejects_reversed_override_range() {
    let mut record = record();
    record.chain_hash_overrides = vec![hash_override(0, 300, 1), hash_override(300, 200, 2)];
    let error = encode_chain_config_record(&record).unwrap_err();
    let ChainConfigError::InvalidOverrideRange {
        index,
        start_height,
        end_height,
    } = error
    else {
        panic!("expected an invalid override range error, got: {error}");
    };
    assert_eq!((index, start_height, end_height), (1, 300, 200));
}

#[test]
fn accepts_empty_override_range_with_grace_period() {
    let mut expected = record();
    expected.chain_hash_overrides = vec![hash_override(0, 0, 1)];
    let encoded = encode_chain_config_record(&expected).unwrap();
    assert_eq!(
        decode_chain_config_record(&encoded).unwrap(),
        expected,
        "a grace-period-only override (empty primary range) must be a valid schedule"
    );
}

#[cfg(feature = "toml")]
#[test]
fn toml_parser_rejects_missing_chain_hash_overrides() {
    let error =
        parse_chain_config_toml("[constants]\nCHAIN_ID = 4321\nCHAIN_NAME = \"TestChain\"\n")
            .unwrap_err();
    assert!(
        error.contains("CHAIN_HASH_OVERRIDES"),
        "missing CHAIN_HASH_OVERRIDES must be a parse error naming the key, got: {error}"
    );
}

#[cfg(feature = "toml")]
#[test]
fn toml_parser_accepts_const_value_form() {
    let config = parse_chain_config_toml(
        "[constants]\nCHAIN_ID = { const = 4321 }\nCHAIN_NAME = { const = \"TestChain\" }\nCHAIN_HASH_OVERRIDES = []\n",
    )
    .unwrap();
    assert_eq!(config.chain_id, 4321);
    assert_eq!(config.chain_name, "TestChain");
    assert_eq!(config.hyperlane_bridge_domain, None);
    assert_eq!(config.accept_legacy_v0_txs_until_height, 0);
}

#[cfg(feature = "toml")]
#[test]
fn toml_parser_reads_optional_hyperlane_and_legacy_cutoff() {
    let config = parse_chain_config_toml(
        r#"
[constants]
CHAIN_ID = 4322
CHAIN_NAME = "TestChain"
CHAIN_HASH_OVERRIDES = []
HYPERLANE_BRIDGE_DOMAIN = 5556
ACCEPT_LEGACY_V0_TXS_UNTIL_HEIGHT = { const = 430_000 }
"#,
    )
    .unwrap();
    assert_eq!(config.hyperlane_bridge_domain, Some(5556));
    assert_eq!(config.accept_legacy_v0_txs_until_height, 430_000);
}

#[cfg(feature = "toml")]
#[test]
fn bare_override_array_parser_matches_embedded_rules() {
    let hash = "0x".to_owned() + &hex::encode(chain_hash(0x12));
    let overrides = parse_chain_hash_overrides_toml(&format!(
        "[{{ start_height = 0, end_height = 1000, chain_hash = \"{hash}\", grace_period = 500 }}]"
    ))
    .unwrap();
    assert_eq!(
        overrides,
        vec![ChainHashOverride {
            start_height: 0,
            end_height: 1000,
            chain_hash: chain_hash(0x12),
            grace_period: 500,
        }]
    );
}

#[cfg(feature = "toml")]
#[test]
fn bare_override_array_parser_validates_the_schedule() {
    let hash = "0x".to_owned() + &hex::encode(chain_hash(0x12));
    let error = parse_chain_hash_overrides_toml(&format!(
        "[{{ start_height = 5, end_height = 10, chain_hash = \"{hash}\" }}]"
    ))
    .unwrap_err();
    assert!(
        error.contains("start at height 0"),
        "schedules not starting at zero must be rejected, got: {error}"
    );
}
