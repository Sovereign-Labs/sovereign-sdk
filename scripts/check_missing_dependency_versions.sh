#!/usr/bin/env bash

# `cargo-publish` requires all dependencies to have a version specified (e.g. it
# can't be sourced from `git` of `path` alone). This script checks that all
# packages we intend to publish can be packaged and have their dependencies
# resolved from crates.io or from each other.
#
# All packages are passed to a single `cargo publish`, because checking them one
# by one fails for any package that depends on a not yet published one.

set -euo pipefail

yq '.[]' packages_to_publish.yml | sed 's/^/-p /' | xargs cargo publish --allow-dirty --dry-run --no-verify

echo "All crates processed successfully."
