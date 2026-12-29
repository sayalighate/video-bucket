# Build and test on the server (this PC's rustc is unusable). Usage: scripts/remote-test.ps1 [cargo args...]
# Packs sources, copies them to the server, and runs cargo at low priority with one job.
param([Parameter(ValueFromRemainingArguments = $true)][string[]]$CargoArgs)
$ErrorActionPreference = 'Stop'
if (-not $CargoArgs) { $CargoArgs = @('test') }
$key  = "$env:USERPROFILE\.ssh\easycall_ed25519"
$host_ = 'vinay@129.203.159.77'
$root = Split-Path -Parent $PSScriptRoot
$tar  = Join-Path $env:TEMP 'video-bucket-src.tar'
$sshOpts = @('-i', $key, '-o', 'IdentitiesOnly=yes')

Push-Location $root
try {
    if (Test-Path $tar) { Remove-Item $tar }
    tar --exclude=./target --exclude=./data --exclude=./.git -cf $tar .
    scp @sshOpts $tar "${host_}:/tmp/video-bucket-src.tar"
    $cmd = 'mkdir -p ~/video-bucket-build && cd ~/video-bucket-build && tar xf /tmp/video-bucket-src.tar && ' +
           'export PATH=$HOME/.cargo/bin:$HOME/bin:$PATH && nice -n 19 cargo ' + ($CargoArgs -join ' ') + ' -j 1'
    ssh @sshOpts $host_ $cmd
    exit $LASTEXITCODE
} finally { Pop-Location }
