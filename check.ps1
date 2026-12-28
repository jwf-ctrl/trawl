$ErrorActionPreference = 'Stop'
$manifest = "$PSScriptRoot\Cargo.toml"

cargo clippy --locked --all-targets --manifest-path $manifest -- -D warnings
if ($LASTEXITCODE) { exit $LASTEXITCODE }
cargo test --locked --manifest-path $manifest
exit $LASTEXITCODE
