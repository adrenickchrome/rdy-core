# The Windows install check of a signed release, shared by the candidate's install job and the hosted install
# proof. The caller puts SHA256SUMS, SHA256SUMS.sig and the Windows archive into -Download; this script copies
# nothing. It runs the install checker with the release key's public line: the checker verifies the
# signature, then the archive hash, then installs into a new prefix under -Work and runs the installed CLI and
# MCP paths. It exits non-zero on a failure; the checker's stderr names the stage and the check that failed.
param(
    [Parameter(Mandatory = $true)][string]$Download,
    [Parameter(Mandatory = $true)][string]$Checker,
    [Parameter(Mandatory = $true)][string]$Version,
    [Parameter(Mandatory = $true)][string]$Commit,
    [Parameter(Mandatory = $true)][string]$Work
)
$ErrorActionPreference = 'Stop'
# the release key's public line, from the signer module beside this script
$line = python -I -B -c "import sys; sys.path.insert(0, sys.argv[1]); import kms_sshsig; print(kms_sshsig.ALLOWED_SIGNERS)" $PSScriptRoot
if ($LASTEXITCODE -ne 0) { exit 1 }
& $Checker --download $Download --signer-line $line --version $Version --commit $Commit `
    --target x86_64-pc-windows-msvc --unpack (Join-Path $Work 'unpack') --prefix (Join-Path $Work "rdy-$Version")
if ($LASTEXITCODE -ne 0) { exit 1 }
