default:
    @just --list

build *ARGS:
    cargo build {{ARGS}}

# Types only, no codegen, no lints. Add `-p <crate>` to make it cheaper still.
# Note: --all-targets also builds benches.
check *ARGS:
    cargo check --workspace --all-targets {{ARGS}}

run *ARGS:
    cargo run {{ARGS}}

# In-tree build + copy: `cargo install --path .` rebuilds from scratch in an
# isolated tmp dir, ignoring the warm target/. Stripped, like `make install`;
# the unstripped binary stays in target/release.
install *ARGS:
    cargo build --release --locked --package nigiri {{ARGS}}
    install -d $(HOME)/.cargo/bin
    install -s -m 755 target/release/nigiri $(HOME)/.cargo/bin/nigiri

# Full workspace; CI runs this too. For a memory-capped, non-incremental local
# run use `make test` (CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=4), and scope to a
# crate (`just test -p <crate>`) while iterating.
test *ARGS:
    cargo nextest run --workspace {{ARGS}}

lint *ARGS:
    cargo clippy --all --all-targets {{ARGS}} -- -D warnings

# Narrow it down, e.g. `just bench -p nigiri-ui --bench input`.
bench *ARGS:
    cargo bench {{ARGS}}

# Dev profile: builds fast, to see a bench run. Its numbers mean little.
bench-quick *ARGS:
    cargo bench --profile dev {{ARGS}}

lint-fix:
    cargo clippy --all --tests --fix

fmt-check:
    cargo fmt --all -- --check
    stylua --check plugins/

fmt:
    cargo fmt --all
    stylua plugins/

# The files the Lua checks run on, from `plugins/`. Definition files are left out, since lute's lint
# parser rejects their `declare` syntax.
lua_files := "$(find . \\( -name '*.lua' -o -name '*.luau' \\) ! -name '*.d.luau')"

# CI runs the Lua checks through these recipes. lute reads `plugins/.config.luau` from the working directory.
# Not part of `ci` yet: they need the lute nightly pinned in `.github/workflows/rust.yml`.
check-lua:
    cd plugins && lute check {{lua_files}}

# lute's default rules plus nigiri's own in `plugins/lint`. Prefix a deliberately unused variable with `_`.
# `--sequential`: the default parallel mode (one `vm.create` worker per core) races in lute's
# cross-VM runtime and crashes ~10% of runs (SIGSEGV, or "Cannot resume a non-thread reference").
lint-lua:
    cd plugins && lute lint --sequential {{lua_files}}

# Luau's built-in lints, which `lute check` doesn't run. luau-analyze can't load `nigiri.d.luau`,
# so its type errors are left to `lute check`, and it exits 0 on findings.
analyze-lua:
    cd plugins && ! luau-analyze --formatter=plain {{lua_files}} | grep -vE ': \([EW][0-9]+\) TypeError:'

pylint:
    ruff check scripts/
    ty check scripts/

gen-docs:
    cargo run -p nigiri-docgen

gen-docs-check:
    cargo run -p nigiri-docgen -- --check

machete:
    cargo machete

# Rebuild the committed Wasm grammar fixtures in `nigiri-lua/tests/fixtures/wasm`. Needs node and network.
wasm-fixtures:
    nigiri-lua/tests/fixtures/grammar/build.sh

# Rebuild the built-in languages plugin's grammars. Needs node and network.
languages-wasm:
    plugins/languages/build.sh

# Full CI check
ci: fmt-check lint pylint test gen-docs-check machete
