#!/usr/bin/env bash
set -euo pipefail
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
stage="$(mktemp -d)"
trap 'rm -rf "$stage"' EXIT
cargo build --manifest-path "$root/Cargo.toml" --locked --release
cp "$root/target/release/R" "$stage/R"
cp "$root/evals/inspect/Dockerfile" "$stage/Dockerfile"
cp "$root/evals/inspect/run_r_agent.py" "$stage/run_r_agent.py"
docker build -t r-agent-inspect:local "$stage"
