$ErrorActionPreference = "Stop"

& cargo fmt --all -- --check
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
& cargo clippy --workspace --all-targets -- -D warnings
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
& cargo test --workspace
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
