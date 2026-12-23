set dotenv-load
set quiet

alias b := build
alias t := unit-test
alias ti := integration-test
alias f := fmt
alias r := run

# ******************************************************************************
# Build & Install
# ******************************************************************************

# Default: check, test, build
[group('build')]
default: fmt unit-test build

# Build all workspace packages
[group('build')]
build:
    cargo build --workspace

# Build the lib crate
[group('build')]
build-lib:
    cargo build -p kora-lib

# Build the CLI tool
[group('build')]
build-cli:
    cargo build -p kora-cli

# Build the deploy-registry program (examples/devnet-deploy-paymaster)
[group('build')]
build-deploy-registry:
    cd examples/devnet-deploy-paymaster/registry-program && cargo build-sbf --manifest-path Cargo.toml

# Build specific binary
[group('build')]
build-bin bin='kora':
    cargo build --bin {{bin}}

# Install kora binary
[group('build')]
install:
    cargo install --path crates/cli --bin kora

# Remove build artifacts
[group('build')]
[confirm('Delete all build artifacts?')]
clean:
    cargo clean

# ******************************************************************************
# Format
# ******************************************************************************

# Check formatting
[group('fmt')]
check:
    cargo fmt --all -- --check
    cargo clippy -- -D warnings
    cd sdks/ts && pnpm format:check && pnpm lint && pnpm type-check

# Format with auto-fix
[group('fmt')]
fmt:
    cargo clippy --fix --allow-dirty -- -D warnings
    cargo fmt --all
    cd sdks/ts && pnpm format

# Format TypeScript Files
fmt-ts:
    cd sdks/ts && pnpm format

# ******************************************************************************
# Testing
# ******************************************************************************

# Run unit tests
[group('test')]
[no-exit-message]
unit-test:
    cargo test --lib --workspace --exclude tests --quiet

# Run all integration tests (pass cargo test args, e.g. --test rpc)
[group('test')]
integration-test *args='--tests': build
    cargo test -p tests {{args}}

# Run TypeScript SDK unit tests
[group('test')]
[no-exit-message]
unit-test-ts: build
    cd sdks/ts && pnpm test:unit

# Run all tests (unit + TypeScript unit + integration)
[group('test')]
test: build unit-test unit-test-ts integration-test

# ******************************************************************************
# Fuzzing
# ******************************************************************************

# Run a fuzz target (requires cargo-fuzz): just fuzz parse_transaction
[group('fuzz')]
fuzz target='parse_transaction' *args='':
    cd fuzz && cargo fuzz run {{target}} -- {{args}}

# Build all fuzz targets
[group('fuzz')]
fuzz-build:
    cd fuzz && cargo fuzz build

# List available fuzz targets
[group('fuzz')]
fuzz-list:
    cd fuzz && cargo fuzz list

# Regenerate the committed fuzz seed corpus
[group('fuzz')]
fuzz-seeds:
    cd fuzz && cargo run --example gen_seed_corpus

# Build transfer hook test program
[group('test')]
build-transfer-hook:
    cd tests/src/common/transfer-hook-example && chmod +x build.sh && ./build.sh

# ******************************************************************************
# Run Services
# ******************************************************************************

# Start RPC server
[group('run')]
run config='kora.toml' rpc='http://127.0.0.1:8899':
    cargo run -p kora-cli --bin kora -- --config {{config}} --rpc-url {{rpc}} rpc start --signers-config tests/src/common/fixtures/signers.toml

# Run Kora in Docker (no metrics)
[group('run')]
run-docker:
    docker compose down
    docker compose build --no-cache kora
    docker compose up

# Run metrics stack (Prometheus + Grafana)
[group('run')]
run-metrics:
    cd crates/lib/src/metrics && docker compose -f docker-compose.metrics.yml down
    cd crates/lib/src/metrics && docker compose -f docker-compose.metrics.yml up

# ******************************************************************************
# TypeScript SDK
# ******************************************************************************

# Install TypeScript SDK dependencies
[group('sdk')]
install-ts-sdk:
    cd sdks/ts && pnpm install

# Build TypeScript SDK
[group('sdk')]
build-ts-sdk:
    cd sdks/ts && pnpm build

# Format TypeScript SDK
[group('sdk')]
format-ts-sdk:
    cd sdks/ts && pnpm format

# ******************************************************************************
# Documentation & Coverage
# ******************************************************************************

# Generate HTML coverage report
[group('docs')]
coverage: _ensure-coverage-tools
    mkdir -p coverage
    cargo llvm-cov clean --workspace
    cargo llvm-cov --lib --html --output-dir coverage/html
    @echo "Coverage report: coverage/html/index.html"

# Clean coverage artifacts
[group('docs')]
coverage-clean:
    rm -rf coverage/
    cargo llvm-cov clean --workspace

[private]
_ensure-coverage-tools:
    #!/usr/bin/env bash
    if ! command -v cargo-llvm-cov &>/dev/null; then
        echo "Installing cargo-llvm-cov..."
        cargo install cargo-llvm-cov
    fi
    if ! rustup component list --installed | grep -q llvm-tools-preview; then
        echo "Installing llvm-tools-preview..."
        rustup component add llvm-tools-preview
    fi

# ******************************************************************************
# Utilities
# ******************************************************************************

# Generate a random key (API key or HMAC secret)
[group('util')]
generate-key:
    @openssl rand -hex 32

# ******************************************************************************
# Release
# ******************************************************************************

# Show branch workflow guidance
[group('release')]
branch-info:
    @echo "Branch Workflow:"
    @echo "  main                → Integration branch (audited + unaudited commits)"
    @echo "  feat/*,fix/*,chore/* → Topic branches from main"
    @echo "  hotfix/*            → Urgent fixes from deployed stable tag"
    @echo ""
    @echo "Releasing:"
    @echo "  Merge the release PR that Release Please keeps open, then approve the publish run"
    @echo "  Force a version (e.g. 3.2.0-beta.1): add a 'Release-As: <version>' footer to a commit"
    @echo "  Hotfix: run 'just hotfix' from deployed stable tag"

# Start a hotfix branch from a deployed stable tag
[group('release')]
hotfix name='' base_tag='':
    #!/usr/bin/env bash
    set -euo pipefail

    if [ -z "{{name}}" ]; then
        read -p "Hotfix branch name (without 'hotfix/'): " name
        [ -z "$name" ] && { echo "Name required"; exit 1; }
    else
        name="{{name}}"
    fi

    name="${name#hotfix/}"
    branch_name="hotfix/$name"

    git fetch --tags origin

    latest_tag=$(git tag -l "v*" --sort=-version:refname | head -1)
    if [ -z "{{base_tag}}" ]; then
        read -p "Base deployed tag [$latest_tag]: " base_tag
        base_tag="${base_tag:-$latest_tag}"
    else
        base_tag="{{base_tag}}"
    fi

    if [ -z "$base_tag" ]; then
        echo "Error: Base tag required"
        exit 1
    fi

    if ! git rev-parse -q --verify "refs/tags/$base_tag" >/dev/null; then
        if [[ "$base_tag" != v* ]] && git rev-parse -q --verify "refs/tags/v$base_tag" >/dev/null; then
            base_tag="v$base_tag"
        else
            echo "Error: Tag '$base_tag' not found"
            exit 1
        fi
    fi

    # Check if branch already exists
    if git show-ref --verify --quiet "refs/heads/$branch_name"; then
        echo "Branch $branch_name already exists"
        read -p "Switch to it? [y/N] " switch
        if [[ "$switch" =~ ^[Yy]$ ]]; then
            git checkout "$branch_name"
        fi
    elif git show-ref --verify --quiet "refs/remotes/origin/$branch_name"; then
        echo "Remote branch origin/$branch_name already exists"
        read -p "Create local tracking branch? [y/N] " track
        if [[ "$track" =~ ^[Yy]$ ]]; then
            git checkout -b "$branch_name" --track "origin/$branch_name"
        fi
    else
        read -p "Create branch $branch_name from tag $base_tag? [y/N] " create
        if [[ "$create" =~ ^[Yy]$ ]]; then
            git checkout -b "$branch_name" "$base_tag"
            echo ""
            echo "Created $branch_name from tag $base_tag"
        else
            echo "Aborted"
            exit 0
        fi
    fi

    if ! git cat-file -e "$base_tag:release-please-config.json" 2>/dev/null; then
        echo ""
        echo "$base_tag predates Release Please. After committing the fix on $branch_name:"
        echo "  1. Bump versions with that branch's own 'just release', commit and push"
        echo "  2. Run the Rust and TypeScript publish workflows from $branch_name"
        echo "  3. Run 'Publish Docker Image' from main with the new tag"
        echo "  4. Cherry-pick only the fix to main, not the release commit"
        exit 0
    fi

    echo ""
    echo "Next steps:"
    echo "  1. Apply your hotfix commits"
    echo "  2. Push; Release Please opens a release PR against this hotfix branch"
    echo "  3. Merge the release PR, then approve the publish run"
    echo "  4. Cherry-pick only the fix to main, not the release commit"
