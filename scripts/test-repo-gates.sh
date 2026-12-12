#!/usr/bin/env bash
# STD-04 §R10: exercise each repository gate against a valid scratch tree,
# then require it to fail and name each seeded violation.
set -euo pipefail
cd "$(dirname "$0")/.."
ROOT=$PWD

# Managed runs keep gate scratch in their run-scoped workspace directory.
scratch=$(mktemp -d "${ORBIT_SCRATCH_DIR:-${TMPDIR:-/tmp}}/orbit-graph-gates.XXXXXX")
trap 'rm -rf "$scratch"' EXIT

passed=0
failed=0
case_dir=""

# fresh_copy: a scratch copy of the files the gates read.
fresh_copy() {
  case_dir="$scratch/case$((passed + failed))"
  mkdir -p "$case_dir/scripts" "$case_dir/crates" "$case_dir/docs"
  cp "$ROOT"/scripts/check-*.sh "$ROOT/scripts/check-module-cycles.py" "$case_dir/scripts/"
  cp "$ROOT/ARCHITECTURE.md" "$case_dir/"
  cp "$ROOT/docs/usage.md" "$case_dir/docs/"
  local crate
  for crate in "$ROOT"/crates/*/; do
    crate=$(basename "$crate")
    mkdir -p "$case_dir/crates/$crate"
    cp "$ROOT/crates/$crate/Cargo.toml" "$case_dir/crates/$crate/"
    cp -R "$ROOT/crates/$crate/src" "$case_dir/crates/$crate/"
  done
}

# expect <pass|fail> <gate script> <description> [<regex the output must match>]
expect() {
  local want="$1" gate="$2" what="$3" pattern="${4:-}" out status
  set +e
  out=$(bash "$case_dir/scripts/$gate" 2>&1)
  status=$?
  set -e
  local ok=1
  if [[ "$want" == "pass" && "$status" -ne 0 ]]; then ok=0; fi
  if [[ "$want" == "fail" && "$status" -eq 0 ]]; then ok=0; fi
  if [[ "$ok" -eq 1 && -n "$pattern" ]] && ! grep -qE -- "$pattern" <<<"$out"; then ok=0; fi
  if [[ "$ok" -eq 1 ]]; then
    passed=$((passed + 1))
    echo "ok   $gate: $what"
  else
    failed=$((failed + 1))
    echo "FAIL $gate: $what (expected $want${pattern:+ matching /$pattern/}, exit $status)" >&2
    sed 's/^/     | /' <<<"$out" >&2
  fi
}

# append <file> <text>: add a line to a copied file.
append() { printf '%s\n' "$2" >>"$case_dir/$1"; }

# add_dep <crate dir> <dependency line>: put a line at the top of [dependencies].
add_dep() {
  local manifest="$case_dir/crates/$1/Cargo.toml"
  LINE="$2" awk '{ print } $0 == "[dependencies]" { print ENVIRON["LINE"] }' "$manifest" >"$manifest.new"
  mv "$manifest.new" "$manifest"
}

# edit <file> <sed expression>: portable in-place sed on a copied file.
edit() { sed -i.bak "$2" "$case_dir/$1"; rm -f "$case_dir/$1.bak"; }

# allow <entry>: seed an ALLOW entry into the copied terminal guard.
allow() {
  local guard="$case_dir/scripts/check-terminal-guard.sh"
  # The marker comes in through ENVIRON: BSD awk (macOS) has no \x escapes.
  MARKER="read -r -d '' ALLOW <<'EOF' || true" ENTRY="$1" \
    awk '{ print } $0 == ENVIRON["MARKER"] { print ENVIRON["ENTRY"] }' "$guard" >"$guard.new"
  mv "$guard.new" "$guard"
  grep -qF -- "$1" "$guard" || { echo "allow: could not seed $1" >&2; exit 1; }
}

# prepend <file> <text>: add a line at the top of a copied file.
prepend() {
  { printf '%s\n' "$2"; cat "$case_dir/$1"; } >"$case_dir/$1.new"
  mv "$case_dir/$1.new" "$case_dir/$1"
}

# --- dependency direction (STD-02 §R1–§R7, §R9) ------------------------------
G=check-dependency-direction.sh
fresh_copy; expect pass $G "the current tree"
fresh_copy
append crates/orbit-graph/src/clean.rs 'use crate::lock::FileLockGuard as SeedCycle;'
append crates/orbit-graph/src/lock.rs 'use crate::clean::clean as SeedCycle;'
expect fail $G "a cycle between top-level modules" 'module cycle:.*clean.*lock.*clean'
fresh_copy
append crates/orbit-graph/src/lock.rs 'use super::{clean, state_dir};'
expect fail $G "a cycle through a relative grouped import" 'module cycle:.*clean.*lock.*clean'

fresh_copy; add_dep orbit-graph 'clap = "4.5"'
expect fail $G "clap in the domain library" 'orbit-graph must not depend on clap'
fresh_copy; add_dep orbit-graph 'tracing-subscriber = "0.3"'
expect fail $G "tracing-subscriber in the domain library" 'orbit-graph must not depend on tracing-subscriber'
fresh_copy; add_dep orbit-graph 'tiny_http = "0.12"'
expect fail $G "tiny_http in the domain library" 'orbit-graph must not depend on tiny_http'
fresh_copy; add_dep orbit-graph 'orbit-graph-cli = { path = "../orbit-graph-cli" }'
expect fail $G "the library depending on the CLI" 'orbit-graph must not depend on internal crate orbit-graph-cli'
fresh_copy; add_dep orbit-graph-extract 'orbit-graph = { path = "../orbit-graph" }'
expect fail $G "the extraction leaf depending on the domain library" 'orbit-graph-extract must not depend on internal crate orbit-graph'
fresh_copy; add_dep orbit-graph-extract 'clap = "4.5"'
expect fail $G "clap in the extraction leaf" 'orbit-graph-extract must not depend on clap'
fresh_copy; add_dep orbit-graph-cli 'orbit-graph-extract = { path = "../orbit-graph-extract" }'
expect fail $G "a surface depending on the extraction leaf directly" 'orbit-graph-cli must not depend on internal crate orbit-graph-extract'
fresh_copy; add_dep orbit-graph-changes 'orbit-graph-cli = { path = "../orbit-graph-cli" }'
expect fail $G "the change library depending on the CLI that surfaces it" 'orbit-graph-changes must not depend on internal crate orbit-graph-cli'
fresh_copy; mkdir -p "$case_dir/crates/orbit-graph-new"
printf '[package]\nname = "orbit-graph-new"\n\n[dependencies]\n' >"$case_dir/crates/orbit-graph-new/Cargo.toml"
expect fail $G "a crate with no policy" "crate 'orbit-graph-new' .* has no policy"
fresh_copy; sed -i.bak 's/^| `orbit-graph` | library | `orbit-graph-extract` | .*$/| `orbit-graph` | library | — | `clap` |/' "$case_dir/ARCHITECTURE.md"
expect fail $G "ARCHITECTURE.md disagreeing with the policy" 'ARCHITECTURE.md has no crate row matching'
fresh_copy; rm "$case_dir/ARCHITECTURE.md"
expect fail $G "a missing ARCHITECTURE.md" 'ARCHITECTURE.md is missing'
fresh_copy; add_dep orbit-graph 'itoa = "1"'; add_dep orbit-graph-changes 'itoa = "1"'
expect fail $G "a third-party dependency declared by two members" 'itoa is used by 2 members but declared locally by'
fresh_copy; printf '\n[dev-dependencies]\nclap = { workspace = true }\n' >>"$case_dir/crates/orbit-graph/Cargo.toml"
edit crates/orbit-graph-cli/Cargo.toml 's/^clap = .*$/clap.workspace = true/'
expect pass $G "a banned crate as a dev-dependency only"
# The parser fails closed on every form it does not read (reviewer's seeds).
fresh_copy; printf '\n[dependencies.clap]\nversion = "4"\n' >>"$case_dir/crates/orbit-graph/Cargo.toml"
expect fail $G "a [dependencies.<name>] table header" 'table-form dependency header \[dependencies\.clap\]'
fresh_copy; printf '\n[target.'"'"'cfg(unix)'"'"'.dependencies.clap]\nversion = "4"\n' >>"$case_dir/crates/orbit-graph/Cargo.toml"
expect fail $G "a target-specific table-form dependency header" 'table-form dependency header'
fresh_copy; printf '\n[ dependencies ]\norbit-graph-changes = { path = "../orbit-graph-changes" }\n' >>"$case_dir/crates/orbit-graph/Cargo.toml"
expect fail $G "whitespace inside the header brackets ([ dependencies ])" 'orbit-graph must not depend on internal crate orbit-graph-changes'
fresh_copy; printf '\n[ dependencies . clap ]\nversion = "4"\n' >>"$case_dir/crates/orbit-graph/Cargo.toml"
expect fail $G "whitespace around the dots of a table-form header" 'table-form dependency header \[dependencies\.clap\]'
fresh_copy; printf '\n["dependencies"]\nclap = "4"\n' >>"$case_dir/crates/orbit-graph/Cargo.toml"
expect fail $G "a quoted dependency header" 'unrecognized dependency header'
fresh_copy; prepend crates/orbit-graph/Cargo.toml 'dependencies . clap = "4"'
expect fail $G "whitespace around the dot of a dotted dependencies key" 'dotted-key dependency dependencies.clap'
fresh_copy; add_dep orbit-graph 'cli = { package = "clap", version = "4" }'
expect fail $G "a banned crate under another name (package =)" 'renamed dependency cli'
fresh_copy; add_dep orbit-graph-cli 'graph-changes = { package = "orbit-graph-changes", path = "../orbit-graph-changes" }'
expect fail $G "an internal edge under another name (package =)" 'renamed dependency graph-changes'
fresh_copy; add_dep orbit-graph '"clap" = "4"'
expect fail $G "a quoted dependency key" 'quoted dependency key "clap"'
fresh_copy; add_dep orbit-graph 'clap.version = "4"'
expect fail $G "a dotted dependency key" 'dotted dependency key clap.version'
fresh_copy; prepend crates/orbit-graph/Cargo.toml 'dependencies.clap = "4"'
expect fail $G "a dotted dependencies.<name> key outside a table" 'dotted-key dependency dependencies.clap'
fresh_copy; add_dep orbit-graph '    clap = "4.5"'
expect fail $G "an indented dependency line" 'orbit-graph must not depend on clap'
fresh_copy; add_dep orbit-graph 'clap = "4.5"'; edit crates/orbit-graph/Cargo.toml 's/^\[dependencies\]$/[dependencies] # runtime/'
expect fail $G "a dependency header with a trailing comment" 'orbit-graph must not depend on clap'
fresh_copy; m="$case_dir/crates/orbit-graph-changes/Cargo.toml"
awk '!done && $0 == "tempfile.workspace = true" { print "tempfile = \"3.1\""; done = 1; next } { print }' "$m" >"$m.new" && mv "$m.new" "$m"
expect fail $G "one member declaring a shared dependency locally (§R9)" 'tempfile is used by 4 members but declared locally by orbit-graph-changes'
fresh_copy; rm -rf "$case_dir"/crates/*
expect fail $G "an empty tree" 'nothing was checked'

# --- unit map (STD-02 §R43) --------------------------------------------------
# Use a real, dependency-free Cargo workspace to exercise metadata discovery.
G=check-unit-map.sh
case_dir="$scratch/unit-map"
mkdir -p "$case_dir/scripts" "$case_dir/crates/index/src"
cp "$ROOT/scripts/$G" "$case_dir/scripts/"
cat >"$case_dir/Cargo.toml" <<'EOF'
[workspace]
members = ["crates/*"]
resolver = "2"
EOF
cat >"$case_dir/crates/index/Cargo.toml" <<'EOF'
[package]
name = "index"
version = "0.1.0"
edition = "2021"
EOF
printf '//! Index.\npub mod query;\n' >"$case_dir/crates/index/src/lib.rs"
printf '//! Query.\n' >"$case_dir/crates/index/src/query.rs"
cat >"$case_dir/ARCHITECTURE.md" <<'EOF'
## `index`

| Unit | Owns |
| --- | --- |
| `lib.rs` | Index. |
| `query.rs` | Query. |
EOF
expect pass "$G" "the mapped fixture" 'ok \(1 crate'
mkdir -p "$case_dir/crates/new-index/src"
sed 's/^name = "index"$/name = "new-index"/' "$case_dir/crates/index/Cargo.toml" >"$case_dir/crates/new-index/Cargo.toml"
printf '//! Additional index.\n' >"$case_dir/crates/new-index/src/lib.rs"
expect fail "$G" "a new workspace crate without a section" 'crate `new-index` .* has no section'
append ARCHITECTURE.md '## `new-index`'
append ARCHITECTURE.md '| `lib.rs` | Additional index. |'
cp "$case_dir/ARCHITECTURE.md" "$case_dir/complete-map.md"
edit ARCHITECTURE.md '/^| `query.rs` |/d'
expect fail "$G" "a module absent from its crate row" 'index.*does not name module `query`'
append ARCHITECTURE.md '| `query.rs` | Misplaced row. |'
expect fail "$G" "a module named only in another crate section" 'index.*does not name module `query`'
cp "$case_dir/complete-map.md" "$case_dir/ARCHITECTURE.md"
append ARCHITECTURE.md '`src/missing.rs`'
expect fail "$G" "a stale documented path" 'src/missing.rs.*does not exist'
edit ARCHITECTURE.md '/missing.rs/d'
prepend crates/index/src/lib.rs '// no crate doc'
expect fail "$G" "a crate root missing an opening doc comment" 'src/lib.rs.*does not begin with'
edit crates/index/src/lib.rs '1d'
prepend crates/index/src/query.rs '// no module doc'
expect fail "$G" "a module missing an opening doc comment" 'src/query.rs.*does not begin with'
edit crates/index/src/query.rs '1d'
expect pass "$G" "both crates after repairing the map" 'ok \(2 crate'

# --- terminal guard (STD-02 §R15) --------------------------------------------
G=check-terminal-guard.sh
fresh_copy; expect pass $G "the current tree"
fresh_copy; append crates/orbit-graph/src/evaluation.rs 'fn seeded() { println!("x"); }'
expect fail $G "println! in the domain library" 'crates/orbit-graph/src/evaluation.rs:[0-9]+:'
fresh_copy; append crates/orbit-graph-extract/src/history.rs 'fn seeded() { eprintln!("x"); }'
expect fail $G "eprintln! in the extraction leaf" 'crates/orbit-graph-extract/src/history.rs:[0-9]+:'
fresh_copy; append crates/orbit-graph-changes/src/cache.rs 'fn seeded() { let _ = std::io::stderr(); }'
expect fail $G "io::stderr in the change library" 'crates/orbit-graph-changes/src/cache.rs:[0-9]+:'
fresh_copy; append crates/orbit-graph-cli/src/command/search.rs 'fn seeded() -> bool { std::io::IsTerminal::is_terminal(&std::io::stdout()) }'
expect fail $G "a TTY check in a CLI command module" 'crates/orbit-graph-cli/src/command/search.rs:[0-9]+:'
fresh_copy; append crates/orbit-graph-cli/src/command/search.rs 'fn seeded() { dbg!(1); }'
expect fail $G "dbg! outside the output layer" 'crates/orbit-graph-cli/src/command/search.rs:[0-9]+:'
fresh_copy; append crates/orbit-graph/src/evaluation.rs '// println!("only a comment")'
expect pass $G "a comment that mentions println!"
fresh_copy; append crates/orbit-graph-cli/src/output/render.rs 'fn seeded() { let _ = std::io::stdout(); }'
expect pass $G "io::stdout inside the CLI output layer"
SEEDED_ENTRY='crates/orbit-graph-cli/src/command/search.rs|1|seeded_stderr|A seeded self-test entry.'
SEEDED_WRITE='fn seeded_stderr() { let _ = std::io::stderr(); }'
fresh_copy; allow "$SEEDED_ENTRY"; append crates/orbit-graph-cli/src/command/search.rs "$SEEDED_WRITE"
expect pass $G "a write its allow-list entry covers" 'ok \(1 allow-list entries\)'
fresh_copy; allow "$SEEDED_ENTRY"
expect fail $G "an allow-list entry whose write site is gone" 'seeded_stderr expects 1 hit\(s\) and matched 0'
fresh_copy; allow "$SEEDED_ENTRY"; append crates/orbit-graph-cli/src/command/search.rs "$SEEDED_WRITE"
append crates/orbit-graph-cli/src/command/search.rs 'fn seeded() { let _ = std::io::stdout(); }'
expect fail $G "a new write beside an allow-listed one" 'crates/orbit-graph-cli/src/command/search.rs:[0-9]+:fn seeded\(\)'
fresh_copy; allow "$SEEDED_ENTRY"; append crates/orbit-graph-cli/src/command/search.rs "$SEEDED_WRITE"
append crates/orbit-graph-cli/src/command/search.rs "$SEEDED_WRITE"
expect fail $G "a second site of an entry that allows one" 'seeded_stderr expects 1 hit\(s\) and matched 2'
fresh_copy; append crates/orbit-graph-cli/src/main.rs 'fn seeded() { let _ = std::io::stdout(); }'
expect fail $G "a stream write in main.rs, which has no allow-list entry" 'crates/orbit-graph-cli/src/main.rs:[0-9]+:fn seeded'
if [[ "$(id -u)" -ne 0 ]]; then
  fresh_copy; chmod 000 "$case_dir/crates/orbit-graph/src/evaluation.rs"
  expect fail $G "grep failing on an unreadable source (exit 2, not 'no hits')" 'grep failed \(exit 2\)'
  chmod 644 "$case_dir/crates/orbit-graph/src/evaluation.rs"
else
  echo "skip check-terminal-guard.sh: unreadable source (running as root, which can read it)"
fi
fresh_copy; rm -rf "$case_dir"/crates/*
expect fail $G "an empty tree" 'nothing was checked'

# --- orphan modules (STD-02 §R19) --------------------------------------------
G=check-orphan-modules.sh
fresh_copy; expect pass $G "the current tree"
fresh_copy; printf '#[test]\nfn seeded() {}\n' >"$case_dir/crates/orbit-graph-cli/src/tests/seeded.rs"
expect fail $G "an undeclared test file" 'src/tests/seeded.rs is not declared'
fresh_copy; sed -i.bak '/^mod rust;$/d' "$case_dir/crates/orbit-graph-extract/src/languages/tests/mod.rs"
expect fail $G "a test file whose mod line was removed" 'languages/tests/rust.rs is not declared'
fresh_copy; sed -i.bak '/^#\[path = "tests\/java.rs"\]$/d' "$case_dir/crates/orbit-graph-extract/src/languages/java.rs"
expect fail $G "a #[path] test file whose attribute was removed" 'languages/tests/java.rs is not declared'
fresh_copy; sed -i.bak '/^mod tests;$/d' "$case_dir/crates/orbit-graph-cli/src/main.rs"
expect fail $G "a tests/ directory its crate root does not declare" 'orbit-graph-cli/src/tests is not declared by its parent'
fresh_copy; mkdir -p "$case_dir/crates/orbit-graph/src/store/history/tests/nested"
expect fail $G "a nested directory inside tests/" 'store/history/tests/nested is a directory inside'
fresh_copy; rm "$case_dir/crates/orbit-graph-cli/src/output/tests/mod.rs"
expect fail $G "a tests/ directory without mod.rs" 'output/tests has no mod.rs'
fresh_copy; rm -rf "$case_dir"/crates/*
expect fail $G "an empty tree" 'nothing was checked'

# --- environment variables (STD-01@4 §R25) ----------------------------------
G=check-env-vars.sh
fresh_copy; expect pass $G "the current tree"
fresh_copy; append crates/orbit-graph-cli/src/main.rs 'fn seeded() { let _ = std::env::var("SEEDED_ENV"); }'
expect fail $G "a literal env::var call" 'crates/orbit-graph-cli/src/main.rs:[0-9]+:'
fresh_copy; append crates/orbit-graph-cli/src/output/sink.rs 'fn seeded() { let _ = read_var("SEEDED_ENV"); }'
expect fail $G "a literal read_var call" 'crates/orbit-graph-cli/src/output/sink.rs:[0-9]+:'
fresh_copy; append crates/orbit-graph-cli/src/output/log.rs 'fn seeded() { let _ = EnvFilter::try_from_default_env(); }'
expect fail $G "an implicit try_from_default_env call" 'try_from_default_env\(\) reads RUST_LOG implicitly'
fresh_copy; append crates/orbit-graph-cli/src/main.rs 'fn seeded() { const LOCAL: &str = "LOCAL"; let _ = std::env::var(LOCAL); }'
expect fail $G "an env::var call with an undocumented constant" 'must pass a documented constant'
fresh_copy; edit docs/usage.md 's/`ORBIT_GRAPH_FORMAT`/`DRIFTED_FORMAT`/'
expect fail $G "a usage.md table disagreeing with environment.rs" 'environment table disagrees'
fresh_copy; edit crates/orbit-graph-cli/src/environment.rs 's/Default: `auto`/Default: `json`/'
expect fail $G "a constant doc disagreeing with usage.md" 'environment table disagrees'
fresh_copy; append crates/orbit-graph-cli/src/environment.rs 'pub const UNDOCUMENTED_ENV: &str = "UNDOC";'
expect fail $G "an undocumented env constant" 'is missing a meaning doc comment'
fresh_copy; append crates/orbit-graph-cli/src/main.rs '// std::env::var("COMMENT_ONLY")'
expect pass $G "a comment that mentions env::var"
fresh_copy; rm -rf "$case_dir"/crates/*
expect fail $G "an empty tree" 'nothing was checked'

total=$((passed + failed))
if [[ "$failed" -ne 0 ]]; then
  echo "repo-gates self-test: $failed of $total cases failed" >&2
  exit 1
fi
echo "repo-gates self-test: ok ($total cases)"
