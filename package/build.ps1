param([string]$Zip = "$PSScriptRoot\..\target\Trawl.zip")
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot
$Zip = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Zip)
$build = "$root\target\package"
$folder = "$build\Trawl"

# Overrides the flags in .cargo\config.toml, so crt-static is repeated here.
$flags = '-Ctarget-feature=+crt-static', "--remap-path-prefix=$env:USERPROFILE=home", "--remap-path-prefix=$root=trawl"
$before = $env:CARGO_ENCODED_RUSTFLAGS
$env:CARGO_ENCODED_RUSTFLAGS = $flags -join [char]0x1f
try { cargo build --release --locked --manifest-path "$root\Cargo.toml" --target-dir $build }
finally { $env:CARGO_ENCODED_RUSTFLAGS = $before }
if ($LASTEXITCODE) { throw 'the build failed' }

if (Test-Path $folder) { Remove-Item $folder -Recurse -Force }
New-Item -ItemType Directory "$folder\skills" | Out-Null
Copy-Item "$build\release\trawl.exe", "$build\release\trawl-gui.exe", "$root\LICENSE.md" $folder
Copy-Item "$PSScriptRoot\*.cmd", "$PSScriptRoot\README.txt" $folder
Copy-Item "$root\skills\trawl" "$folder\skills" -Recurse

foreach ($exe in Get-ChildItem "$folder\*.exe") {
    $bytes = [IO.File]::ReadAllBytes($exe.FullName)
    foreach ($encoding in [Text.Encoding]::UTF8, [Text.Encoding]::Unicode) {
        if ($encoding.GetString($bytes).IndexOf($env:USERPROFILE, [StringComparison]::OrdinalIgnoreCase) -ge 0) {
            throw "$($exe.Name) contains $env:USERPROFILE"
        }
    }
}

# Compress-Archive of Windows PowerShell writes backslashes into the zip.
if (Test-Path $Zip) { Remove-Item $Zip }
& "$env:SystemRoot\System32\tar.exe" -a -c -f $Zip -C $build Trawl
if ($LASTEXITCODE) { throw 'cannot write the zip' }
Write-Output $Zip
