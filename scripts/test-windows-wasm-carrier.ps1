#Requires -Version 5.1
<#
.SYNOPSIS
    End-to-end extension-carrier probe for the real rpi binary (KI-18 / KI-21 / KI-22).

.DESCRIPTION
    Loads two probe extensions through the built rpi binary in a throw-away
    agent directory and checks outward signs that each carrier initialized
    its guest:

      ki18-probe     wasm (L1): an ABI v1 guest with data segments whose init
                     registers a flag through the host. wasmtime copies data
                     segments inside the fuel-metered module startup function
                     that `instantiate` invokes on Windows (copy-on-write
                     memory initialization is unsupported there), so a host
                     that grants no fuel before instantiating traps with
                     "instantiate: wasm trap: all fuel consumed by
                     WebAssembly" (KI-18, fixed by rpi 5b821e5b).
      ki21-l0-probe  native (L0): the workspace `rpi-test-native-plugin`
                     cdylib packaged as a native extension (the `.rpix`
                     shape of the first-party plugins). Its init registers a
                     flag as well.

    Checks (each prints PASS or fails the script):
      1. `rpi list` discovers both probe packages.
      2. `rpi --help` lists the flags the probes register in their init
         (`--ki18-probe`, `--rpi-test-native-plugin`) — the init ran, not
         merely "nothing trapped".
      3. `rpi -p hi` reports no `Failed to load extension` on stderr (the
         non-interactive diagnostic path; a fresh agent directory without a
         model then only reports "No models available").
      4. On Windows, with the native fixture: `rpi --verify-extension
         <package>` — the load preflight child of `rpi update` — accepts the
         native probe (exit 0, "ok:") and rejects a package whose carrier
         is missing (exit 1, "rejected:"); KI-22.

    The native probe is skipped with a notice when the fixture cdylib is not
    found (pass -NativePlugin or build `cargo build -p rpi-test-native-plugin`).

.PARAMETER Rpi
    Path to the rpi binary. Default: target/debug/rpi(.exe) under the
    current directory.
.PARAMETER NativePlugin
    Path to the native-plugin fixture cdylib. Default: searched under
    target/debug.
.PARAMETER ProbeSource
    The ki18-probe package directory to install. Default: the copy next to
    this script.

.EXAMPLE
    pwsh -NoProfile -File scripts/test-windows-wasm-carrier.ps1
    pwsh -NoProfile -File scripts/test-windows-wasm-carrier.ps1 -Rpi target/debug/rpi -NativePlugin target/debug/librpi_test_native_plugin.so
#>
[CmdletBinding()]
param(
    [string]$Rpi,
    [string]$NativePlugin,
    [string]$ProbeSource = (Join-Path $PSScriptRoot 'windows-wasm-carrier-probe/ki18-probe')
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

# Every check runs; the exit code is 1 when any of them failed, so one CI
# log shows the whole picture (a load error and the flags it prevented).
$script:failures = 0
function Fail([string]$Message) {
    Write-Host "FAIL: $Message"
    $script:failures++
}

$isWindowsHost = ($env:OS -eq 'Windows_NT')
if (-not $Rpi) {
    $Rpi = if ($isWindowsHost) { 'target/debug/rpi.exe' } else { 'target/debug/rpi' }
}
if (-not (Test-Path -LiteralPath $Rpi -PathType Leaf)) {
    Write-Host "FAIL: rpi binary not found at '$Rpi' (build it first: cargo build -p rpi --locked, or pass -Rpi)"
    exit 1
}
$Rpi = (Resolve-Path -LiteralPath $Rpi).Path
if (-not (Test-Path -LiteralPath (Join-Path $ProbeSource 'rpi-extension.json') -PathType Leaf)) {
    Write-Host "FAIL: probe package not found at '$ProbeSource' (expected rpi-extension.json and dist/guest.wasm)"
    exit 1
}

if (-not $NativePlugin -and (Test-Path -LiteralPath 'target/debug' -PathType Container)) {
    # `cargo build` puts the cdylib at target/debug; some build-dir layouts
    # keep it under target/debug/build/<crate>/<hash>/out, hence the search.
    $names = @('rpi_test_native_plugin.dll', 'librpi_test_native_plugin.dylib', 'librpi_test_native_plugin.so')
    foreach ($name in $names) {
        $direct = Join-Path 'target/debug' $name
        if (Test-Path -LiteralPath $direct -PathType Leaf) { $NativePlugin = $direct; break }
        $found = Get-ChildItem -Path 'target/debug' -Filter $name -Recurse -File -ErrorAction SilentlyContinue |
            Sort-Object -Property LastWriteTime -Descending | Select-Object -First 1
        if ($found) { $NativePlugin = $found.FullName; break }
    }
}
if ($NativePlugin -and -not (Test-Path -LiteralPath $NativePlugin -PathType Leaf)) {
    Write-Host "FAIL: native plugin fixture not found at '$NativePlugin'"
    exit 1
}

# A throw-away agent directory: nothing in the user's ~/.rpi/agent is touched.
$agent = Join-Path ([System.IO.Path]::GetTempPath()) ('rpi-carrier-probe-' + [Guid]::NewGuid().ToString('N'))
$extensions = Join-Path $agent 'extensions'
$nativeProbeInstalled = $false

function Invoke-Rpi {
    param([string[]]$Arguments)
    $outFile = [System.IO.Path]::GetTempFileName()
    $errFile = [System.IO.Path]::GetTempFileName()
    try {
        $quoted = @($Arguments | ForEach-Object { if ($_ -match '\s') { '"' + $_ + '"' } else { $_ } })
        $process = Start-Process -FilePath $Rpi -ArgumentList $quoted -RedirectStandardOutput $outFile -RedirectStandardError $errFile -NoNewWindow -Wait -PassThru
        $stdout = ''
        $stderr = ''
        if (Test-Path -LiteralPath $outFile) { $stdout = Get-Content -LiteralPath $outFile -Raw }
        if (Test-Path -LiteralPath $errFile) { $stderr = Get-Content -LiteralPath $errFile -Raw }
        [pscustomobject]@{ ExitCode = $process.ExitCode; StdOut = $stdout; StdErr = $stderr }
    }
    finally {
        Remove-Item -LiteralPath $outFile, $errFile -ErrorAction SilentlyContinue
    }
}

try {
    New-Item -ItemType Directory -Force -Path $extensions | Out-Null
    Copy-Item -LiteralPath $ProbeSource -Destination (Join-Path $extensions 'ki18-probe') -Recurse
    Write-Host "installed ki18-probe (wasm, data segments) -> $(Join-Path $extensions 'ki18-probe')"
    $expectedFlags = @('--ki18-probe')
    $expectedPackages = @('ki18-probe')

    if ($NativePlugin) {
        $nativeDir = Join-Path $extensions 'ki21-l0-probe'
        New-Item -ItemType Directory -Force -Path $nativeDir | Out-Null
        $nativeFile = Split-Path -Leaf $NativePlugin
        Copy-Item -LiteralPath $NativePlugin -Destination (Join-Path $nativeDir $nativeFile)
        $manifest = [ordered]@{
            name = 'ki21-l0-probe'
            version = '0.0.1'
            description = 'Native (L0) carrier probe: the workspace native-plugin fixture packaged as a native extension'
            native = $nativeFile
            capabilities = @('tools', 'commands')
            rpiAbi = 1
        }
        [System.IO.File]::WriteAllText((Join-Path $nativeDir 'rpi-extension.json'), ($manifest | ConvertTo-Json -Depth 4), (New-Object System.Text.UTF8Encoding($false)))
        Write-Host "installed ki21-l0-probe (native, $nativeFile) -> $nativeDir"
        $nativeProbeInstalled = $true
        $expectedFlags += '--rpi-test-native-plugin'
        $expectedPackages += 'ki21-l0-probe'
    }
    else {
        Write-Host 'NOTICE: native plugin fixture not found; the native (L0) probe is skipped (build it: cargo build -p rpi-test-native-plugin, or pass -NativePlugin)'
    }

    # 1. Discovery.
    $list = Invoke-Rpi @('list', '--agent-dir', $agent)
    if ($list.ExitCode -ne 0) { Fail "rpi list exited with $($list.ExitCode): $($list.StdErr)" }
    foreach ($package in $expectedPackages) {
        if ($list.StdOut -notmatch [Regex]::Escape($package)) { Fail "rpi list does not mention '$package':`n$($list.StdOut)$($list.StdErr)" }
        else { Write-Host "PASS: rpi list discovers $package" }
    }

    # 2. The inits ran: the flags they register through the host are in --help.
    $help = Invoke-Rpi @('--help', '--agent-dir', $agent)
    if ($help.ExitCode -ne 0) { Fail "rpi --help exited with $($help.ExitCode): $($help.StdErr)" }
    foreach ($flag in $expectedFlags) {
        if ($help.StdOut -notmatch [Regex]::Escape($flag)) { Fail "rpi --help does not list '$flag' — the extension init did not run:`n$($help.StdErr)" }
        else { Write-Host "PASS: rpi --help lists $flag" }
    }

    # 3. No load error on the non-interactive diagnostic path.
    $run = Invoke-Rpi @('-p', 'hi', '--agent-dir', $agent)
    $diagnostics = $run.StdErr
    if ($diagnostics -match 'Failed to load extension') {
        Fail "a probe extension failed to load (exit $($run.ExitCode)):`n$($diagnostics.Trim())"
    }
    else {
        Write-Host 'PASS: rpi -p hi reports no Failed to load extension'
        if ($diagnostics.Trim()) { Write-Host "rpi -p hi stderr (exit $($run.ExitCode)):`n$($diagnostics.Trim())" }
    }
    # 4. The load preflight child of `rpi update` (Windows only): `rpi
    #    --verify-extension <package>` proves in a short-lived child that a
    #    freshly downloaded native extension loads before it is placed
    #    (ADR-0050 design, section 11.4 step 6). The lib tests inject the
    #    preflight (KI-22), so this is the end-to-end check of the real child
    #    against the built binary: the native probe passes, a package whose
    #    carrier is missing is rejected with exit 1.
    if ($isWindowsHost -and $nativeProbeInstalled) {
        $savedAgentDir = $env:RPI_CODING_AGENT_DIR
        try {
            # The child pins the directory it verifies; keep that in the
            # throw-away agent directory.
            $env:RPI_CODING_AGENT_DIR = $agent
            $verify = Invoke-Rpi @('--verify-extension', $nativeDir)
            if ($verify.ExitCode -ne 0 -or $verify.StdErr -notmatch 'ok: ') {
                Fail "rpi --verify-extension rejected the native probe (exit $($verify.ExitCode)):`n$($verify.StdErr)"
            }
            else {
                Write-Host 'PASS: rpi --verify-extension accepts the native probe'
            }
            $broken = Join-Path $agent 'broken-probe'
            New-Item -ItemType Directory -Force -Path $broken | Out-Null
            $brokenManifest = '{"name":"broken-probe","version":"0.0.1","native":"missing.dll","rpiAbi":1}'
            [System.IO.File]::WriteAllText((Join-Path $broken 'rpi-extension.json'), $brokenManifest, (New-Object System.Text.UTF8Encoding($false)))
            $verify = Invoke-Rpi @('--verify-extension', $broken)
            if ($verify.ExitCode -ne 1 -or $verify.StdErr -notmatch 'rejected: ') {
                Fail "rpi --verify-extension did not reject a package whose carrier is missing (exit $($verify.ExitCode)):`n$($verify.StdErr)"
            }
            else {
                Write-Host 'PASS: rpi --verify-extension rejects a package whose carrier is missing'
            }
        }
        finally {
            if ($null -eq $savedAgentDir) { Remove-Item Env:RPI_CODING_AGENT_DIR -ErrorAction SilentlyContinue }
            else { $env:RPI_CODING_AGENT_DIR = $savedAgentDir }
        }
    }

    if ($script:failures -gt 0) {
        Write-Host "FAILED: $($script:failures) check(s) failed"
        exit 1
    }
    Write-Host 'PASS: wasm (L1) and native (L0) extension carriers load in this rpi build'
    exit 0
}
finally {
    if (Test-Path -LiteralPath $agent) { Remove-Item -LiteralPath $agent -Recurse -Force -ErrorAction SilentlyContinue }
}
