# The fast gate, run by windows_gate.ps1 under a temporary standard account. It refuses to run
# elevated, uses only the private homes it is given, and exits with the first failing status.
param(
    [Parameter(Mandatory = $true)][string]$Work,
    [Parameter(Mandatory = $true)][string]$CargoHome,
    [Parameter(Mandatory = $true)][string]$RustupHome,
    [Parameter(Mandatory = $true)][string]$NodeDir,
    [Parameter(Mandatory = $true)][string]$GitDir,
    [Parameter(Mandatory = $true)][string]$PrivateHome,
    [switch]$HostedCi,
    [ValidateSet('release', 'nightly')][string]$Mode = '',
    [int]$BudgetSecs = 0
)
$ErrorActionPreference = 'Stop'

$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
$principal = New-Object Security.Principal.WindowsPrincipal($identity)
if ($principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    Write-Output 'The fast gate must not run as an administrator'
    exit 1
}

# The runner account's TEMP, TMP, APPDATA and LOCALAPPDATA are not writable here. Use private ones.
$env:TEMP = Join-Path $PrivateHome 'temp'
$env:TMP = $env:TEMP
$env:APPDATA = Join-Path $PrivateHome 'appdata'
$env:LOCALAPPDATA = Join-Path $PrivateHome 'localappdata'
# The linker writes lnk*.tmp to TMP. Prove the account can create and delete a file there first.
$probe = Join-Path $env:TMP ('rdy-probe-' + [guid]::NewGuid().ToString('N') + '.tmp')
try {
    New-Item -ItemType File -Path $probe -Force | Out-Null
    Remove-Item -LiteralPath $probe -Force
} catch {
    Write-Output "The account cannot create and delete a file in TMP ($env:TMP): $_"
    exit 1
}
Write-Output "TMP is writable: $env:TMP"
$env:CARGO_HOME = $CargoHome
$env:RUSTUP_HOME = $RustupHome
$env:PATH = (Join-Path $CargoHome 'bin') + ';' + $NodeDir + ';' + $GitDir + ';' + $env:PATH
$env:CARGO_PROFILE_DEV_DEBUG = '0'
$env:CARGO_PROFILE_TEST_DEBUG = '0'
$env:CARGO_INCREMENTAL = '0'
if ($HostedCi) { $env:RDY_QA_HOSTED_CI = '1' }
# Windows PowerShell 5.1 children must not inherit the module paths of pwsh 7.
$env:PSModulePath = [Environment]::GetEnvironmentVariable('PSModulePath', 'Machine')
Write-Output "PSModulePath: $($env:PSModulePath)"
netsh int ipv4 show excludedportrange protocol=tcp
Set-Location -LiteralPath $Work

cargo fetch --locked
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

# Offline after the locked fetch: the gate builds only what Cargo.lock names.
$env:CARGO_NET_OFFLINE = 'true'
# The gate builds in a new empty target directory of its own (scripts/ci/gate_build.py), which needs
# Python. The account's PATH may hold the Store's python stub, which runs nothing: each candidate runs first.
$python = $null
foreach ($name in @('python3', 'python')) {
    $found = Get-Command $name -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($found) {
        & $found.Path -c 'import sys; sys.exit(0 if sys.version_info >= (3, 9) else 1)'
        if ($LASTEXITCODE -eq 0) { $python = $found.Path; break }
    }
}
if (-not $python) { Write-Output 'Python 3.9 or later is missing: gate_build.py needs it'; exit 1 }
$gateBuild = Join-Path $Work 'scripts\ci\gate_build.py'
$target = Join-Path $Work ('target\gate-build-' + [guid]::NewGuid().ToString('N'))
if ($Mode -eq 'release') {
    # The Windows tier of the release gate, on the gate clock.
    if ($BudgetSecs -le 0) { Write-Output 'The release tier needs -BudgetSecs'; exit 1 }
    & $python -B $gateBuild --target-dir $target cargo qa --tier release --platform-tier windows --budget-secs $BudgetSecs --require-all
} elseif ($Mode -eq 'nightly') {
    # The whole suite, each night. Perf runs on the bench only.
    & $python -B $gateBuild --target-dir $target cargo qa --tier nightly --skip-perf --require-all
} else {
    & $python -B $gateBuild --target-dir $target cargo qa --skip-perf --require-all
}
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
exit 0
