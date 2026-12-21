# Sov-Sequencer

Simple implementation of based sequencer generic over batch builder and DA service. See [`sov-api-spec/openapi-v3.yaml`](../sov-api-spec/openapi-v3.yaml) for the documentation of its REST API.

### Submit transactions

Please see [`demo-rollup` README](../../../examples/demo-rollup/README.md#how-to-submit-transactions).

### Batch production

There is no endpoint to publish a batch manually. The sequencer assembles accepted transactions into batches and posts them to the DA layer automatically. This is controlled by `automatic_batch_production` in the `[sequencer]` section of the rollup config, which defaults to `true`:

```toml
[sequencer]
automatic_batch_production = true
```

After some time, processed transactions should appear in the logs of the running rollup.

For tests, the `test-utils` feature exposes `POST /sequencer/test-utils/force-close-batch`, which closes the current batch immediately.

### Testing

This crate uses `postgres` containers during integration testing, this requires a working and available docker setup.

These tests can be skipped by setting the `SOV_TEST_SKIP_DOCKER` env var to `1` like so:

```bash
SOV_TEST_SKIP_DOCKER=1 cargo nextest run
```
