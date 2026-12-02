[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$ArchivePath,

    [Parameter(Mandatory = $true)]
    [string]$SourceCommit,

    [Parameter(Mandatory = $true)]
    [long]$SourceDateEpoch,

    # The deterministic PUBLISHED + Gate-pass fixture seeder, built from this
    # repository as a test artifact and never part of the archive.
    #
    # Mandatory on purpose. Without it the restart lifetime can only prove
    # that stored intent SURVIVES, which is a strictly weaker claim than the
    # one the release gate is about -- that a real candidate puts a real
    # watch behind it again -- and an optional parameter is exactly how a gate
    # quietly stops being run.
    [Parameter(Mandatory = $true)]
    [string]$FixtureSeederPath,

    [string]$DumpBinPath,

    [string]$BrowserSmokeScript,

    [string]$PlaywrightRoot,

    [string]$NodePath
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$PackageId = 'WINDOWS_LOCAL_RELEASE_ARCHIVE'
if ($SourceCommit -cnotmatch '^(?:[0-9a-f]{40}|[0-9a-f]{64})$') {
    throw 'SourceCommit must be a full lowercase hexadecimal commit id.'
}
if ($SourceDateEpoch -lt 0) {
    throw 'SourceDateEpoch must be a non-negative integer.'
}
$RepositoryRoot = [System.IO.Path]::GetFullPath(
    (Split-Path -Parent (Split-Path -Parent $PSScriptRoot))
)
$ReleaseInputsPath = Join-Path $RepositoryRoot 'packaging\release-inputs.json'
$ArchivePath = [System.IO.Path]::GetFullPath($ArchivePath)
$releaseInputs = Get-Content -LiteralPath $ReleaseInputsPath -Raw | ConvertFrom-Json
$packageMatches = @($releaseInputs.packages | Where-Object { $_.id -eq $PackageId })
if ($packageMatches.Count -ne 1) {
    throw "release-inputs.json must define exactly one $PackageId package."
}
$package = $packageMatches[0]
$expectedFiles = @($package.allowlist | ForEach-Object { [string]$_ } | Sort-Object)

function Assert-Condition {
    param(
        [Parameter(Mandatory = $true)][bool]$Condition,
        [Parameter(Mandatory = $true)][string]$Message
    )

    if (-not $Condition) {
        throw $Message
    }
}

function Get-LowerSha256 {
    param([Parameter(Mandatory = $true)][string]$Path)

    return (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant()
}

function Get-DumpBin {
    if ($DumpBinPath) {
        $candidate = [System.IO.Path]::GetFullPath($DumpBinPath)
        Assert-Condition (Test-Path -LiteralPath $candidate -PathType Leaf) "dumpbin.exe was not found at $candidate"
        return $candidate
    }

    $command = Get-Command dumpbin.exe -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($command) {
        return $command.Source
    }

    $roots = @(
        'C:\Software\VSBuildTools\VC\Tools\MSVC',
        'C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\VC\Tools\MSVC',
        'C:\Program Files\Microsoft Visual Studio\2022\Community\VC\Tools\MSVC',
        'C:\Program Files\Microsoft Visual Studio\2022\Professional\VC\Tools\MSVC',
        'C:\Program Files\Microsoft Visual Studio\2022\Enterprise\VC\Tools\MSVC'
    )
    foreach ($root in $roots) {
        if (Test-Path -LiteralPath $root -PathType Container) {
            $candidate = Get-ChildItem -LiteralPath $root -Recurse -Filter dumpbin.exe -File |
                Where-Object { $_.FullName -match '\\bin\\Hostx64\\x64\\dumpbin\.exe$' } |
                Sort-Object FullName -Descending |
                Select-Object -First 1
            if ($candidate) {
                return $candidate.FullName
            }
        }
    }
    throw 'dumpbin.exe from a Visual Studio 2022 x64 C++ toolchain is required.'
}

function Read-Bootstrap {
    param([Parameter(Mandatory = $true)][string]$Origin)

    return Invoke-RestMethod -UseBasicParsing -Method Get -Uri ($Origin + 'api/v1/local/bootstrap') -TimeoutSec 10
}

# The exact key sets a watch policy and its duration are allowed to have.
#
# Named once and used by both the comparison and its self-check, so a policy
# growing a field is a change to this line rather than something the gate
# silently tolerates.
$PolicyKeys = @('notificationMode', 'maxAudible', 'continuousDuration')
$FiniteDurationKeys = @('kind', 'seconds')
$UnlimitedDurationKeys = @('kind')
$NotificationModes = @('ONE_SHOT', 'CONTINUOUS')

<#
.SYNOPSIS
Whether a decoded JSON value is an object with EXACTLY these keys.

.DESCRIPTION
Exactly, in both directions. A missing key is obviously wrong; an extra one is
what a candidate emitting a field this contract does not have looks like, and
a comparison that ignored it would sign off on a body nobody agreed to. The
type check matters too: a string carries PSObject properties of its own, so
without it `Length` would be read as a key of a policy.
#>
function Test-JsonObjectKeys {
    param(
        $Value,
        [Parameter(Mandatory = $true)][string[]]$Keys
    )

    if ($null -eq $Value) { return $false }
    if ($Value.GetType().FullName -cne 'System.Management.Automation.PSCustomObject') {
        return $false
    }
    $names = @($Value.PSObject.Properties | ForEach-Object { $_.Name })
    if ($names.Count -ne $Keys.Count) { return $false }
    foreach ($key in $Keys) {
        if (-not ($names -ccontains $key)) { return $false }
    }
    return $true
}

<#
.SYNOPSIS
Whether a decoded JSON value is an integer NUMBER.

.DESCRIPTION
`ConvertFrom-Json` keeps the difference the wire made: an integer literal
arrives as Int32 or Int64, `600.4` as Decimal, and `"600"` as String. Casting
straight to `[long]` erases all three, which is how a duration of 600.4
seconds and a `maxAudible` that is a quoted string pass as the numbers this
product emits. So the type is decided before any value is compared.
#>
function Test-JsonInteger {
    param($Value)

    if ($null -eq $Value) { return $false }
    $type = $Value.GetType()
    return ($type -eq [int] -or $type -eq [long])
}

<#
.SYNOPSIS
Whether a decoded value is a watch policy this product could have produced.
#>
function Test-ValidPolicy {
    param($Policy)

    if (-not (Test-JsonObjectKeys $Policy $PolicyKeys)) { return $false }
    if ($Policy.notificationMode -isnot [string]) { return $false }
    if (-not ($NotificationModes -ccontains [string]$Policy.notificationMode)) { return $false }
    if (-not (Test-JsonInteger $Policy.maxAudible)) { return $false }
    if ([long]$Policy.maxAudible -le 0) { return $false }
    $duration = $Policy.continuousDuration
    if ($null -eq $duration) { return $false }
    if (Test-JsonObjectKeys $duration $UnlimitedDurationKeys) {
        # An unlimited duration has no seconds to carry, so a body that
        # supplies some is not this contract -- and the key set is what says
        # so, rather than the value being ignored.
        return ([string]$duration.kind -ceq 'UNLIMITED')
    }
    if (-not (Test-JsonObjectKeys $duration $FiniteDurationKeys)) { return $false }
    if ([string]$duration.kind -cne 'FINITE') { return $false }
    if (-not (Test-JsonInteger $duration.seconds)) { return $false }
    return ([long]$duration.seconds -gt 0)
}

<#
.SYNOPSIS
Whether two watch policies are the same policy, in every field.

.DESCRIPTION
"The running watch is running the policy the user asked for" is one of the
four parts of the green light, and a comparison that stops at the duration's
KIND says nothing about how long the alarm actually sounds for: FINITE 600 and
FINITE 601 -- or FINITE 600 and a FINITE with no seconds at all -- would pass
as identical, and the release gate would sign off on a watch behaving
differently from the intent it is supposed to be materializing.

Both sides must first BE policies. Equality is only meaningful between two
values of the shape this contract describes: a body carrying an extra field, a
fractional duration or a quoted number is not a candidate whose other fields
are worth comparing, so it is rejected rather than coerced into something
comparable.
#>
function Test-SamePolicy {
    param(
        [Parameter(Mandatory = $true)]$Left,
        [Parameter(Mandatory = $true)]$Right
    )

    if ($null -eq $Left -or $null -eq $Right) { return $false }
    # Normalized so a literal written in this script and a body parsed off the
    # wire are compared the same way: under Set-StrictMode an absent property
    # has to be asked for through PSObject, and a Hashtable has none.
    $Left = $Left | ConvertTo-Json -Depth 8 -Compress | ConvertFrom-Json
    $Right = $Right | ConvertTo-Json -Depth 8 -Compress | ConvertFrom-Json
    if (-not (Test-ValidPolicy $Left)) { return $false }
    if (-not (Test-ValidPolicy $Right)) { return $false }
    if ([string]$Left.notificationMode -cne [string]$Right.notificationMode) { return $false }
    if ([long]$Left.maxAudible -ne [long]$Right.maxAudible) { return $false }
    $leftDuration = $Left.continuousDuration
    $rightDuration = $Right.continuousDuration
    $kind = [string]$leftDuration.kind
    if ($kind -cne [string]$rightDuration.kind) { return $false }
    if ($kind -ceq 'FINITE') {
        return ([long]$leftDuration.seconds -eq [long]$rightDuration.seconds)
    }
    return $true
}

<#
.SYNOPSIS
Proves Test-SamePolicy can still tell policies apart, before it is trusted.

.DESCRIPTION
A comparison used once, deep inside a long release rehearsal, is exactly the
kind of check that can quietly stop discriminating -- and a gate that always
answers "same" reads identically to a gate that passed. These counter-examples
run every time and fail the script here, so deleting the seconds comparison,
the key sets or the integer test breaks the rehearsal at this line rather than
silently widening what it accepts.

The bodies are written as JSON text rather than as PowerShell literals on
purpose: the values under test are what a candidate could put on the wire, and
a hashtable cannot express a quoted number or a duplicate-free extra key the
way the wire does.
#>
function Assert-PolicyComparison {
    $finite600 = ConvertFrom-Json '{"notificationMode":"ONE_SHOT","maxAudible":3,"continuousDuration":{"kind":"FINITE","seconds":600}}'
    $finite601 = ConvertFrom-Json '{"notificationMode":"ONE_SHOT","maxAudible":3,"continuousDuration":{"kind":"FINITE","seconds":601}}'
    $unlimited = ConvertFrom-Json '{"notificationMode":"ONE_SHOT","maxAudible":3,"continuousDuration":{"kind":"UNLIMITED"}}'
    $unlimitedWithSeconds = ConvertFrom-Json '{"notificationMode":"ONE_SHOT","maxAudible":3,"continuousDuration":{"kind":"UNLIMITED","seconds":600}}'
    $louder = ConvertFrom-Json '{"notificationMode":"ONE_SHOT","maxAudible":4,"continuousDuration":{"kind":"FINITE","seconds":600}}'
    $continuous = ConvertFrom-Json '{"notificationMode":"CONTINUOUS","maxAudible":3,"continuousDuration":{"kind":"FINITE","seconds":600}}'
    $extraPolicyKey = ConvertFrom-Json '{"notificationMode":"ONE_SHOT","maxAudible":3,"continuousDuration":{"kind":"FINITE","seconds":600},"volume":50}'
    $extraDurationKey = ConvertFrom-Json '{"notificationMode":"ONE_SHOT","maxAudible":3,"continuousDuration":{"kind":"FINITE","seconds":600,"grace":1}}'
    $fractionalSeconds = ConvertFrom-Json '{"notificationMode":"ONE_SHOT","maxAudible":3,"continuousDuration":{"kind":"FINITE","seconds":600.4}}'
    $quotedSeconds = ConvertFrom-Json '{"notificationMode":"ONE_SHOT","maxAudible":3,"continuousDuration":{"kind":"FINITE","seconds":"600"}}'
    $fractionalMaxAudible = ConvertFrom-Json '{"notificationMode":"ONE_SHOT","maxAudible":3.5,"continuousDuration":{"kind":"FINITE","seconds":600}}'
    $quotedMaxAudible = ConvertFrom-Json '{"notificationMode":"ONE_SHOT","maxAudible":"3","continuousDuration":{"kind":"FINITE","seconds":600}}'
    $missingSeconds = ConvertFrom-Json '{"notificationMode":"ONE_SHOT","maxAudible":3,"continuousDuration":{"kind":"FINITE"}}'
    $missingDuration = ConvertFrom-Json '{"notificationMode":"ONE_SHOT","maxAudible":3}'
    $unknownMode = ConvertFrom-Json '{"notificationMode":"SILENT","maxAudible":3,"continuousDuration":{"kind":"FINITE","seconds":600}}'
    $unknownKind = ConvertFrom-Json '{"notificationMode":"ONE_SHOT","maxAudible":3,"continuousDuration":{"kind":"FOREVER"}}'

    Assert-Condition (Test-SamePolicy $finite600 $finite600) 'Policy comparison rejected a policy identical to itself.'
    Assert-Condition (Test-SamePolicy $unlimited $unlimited) 'Policy comparison rejected an UNLIMITED policy identical to itself.'
    Assert-Condition (-not (Test-SamePolicy $finite600 $finite601)) 'Policy comparison cannot tell FINITE 600 from FINITE 601.'
    Assert-Condition (-not (Test-SamePolicy $finite600 $unlimited)) 'Policy comparison cannot tell FINITE from UNLIMITED.'
    Assert-Condition (-not (Test-SamePolicy $unlimited $unlimitedWithSeconds)) 'Policy comparison accepted an UNLIMITED duration carrying seconds.'
    Assert-Condition (-not (Test-SamePolicy $finite600 $louder)) 'Policy comparison cannot tell one maxAudible from another.'
    Assert-Condition (-not (Test-SamePolicy $finite600 $continuous)) 'Policy comparison cannot tell one notification mode from another.'
    Assert-Condition (-not (Test-SamePolicy $finite600 $extraPolicyKey)) 'Policy comparison accepted a policy carrying a field nobody agreed to.'
    Assert-Condition (-not (Test-SamePolicy $finite600 $extraDurationKey)) 'Policy comparison accepted a duration carrying a field nobody agreed to.'
    Assert-Condition (-not (Test-SamePolicy $finite600 $fractionalSeconds)) 'Policy comparison read a fractional duration as the whole number beside it.'
    Assert-Condition (-not (Test-SamePolicy $finite600 $quotedSeconds)) 'Policy comparison read a quoted duration as a number.'
    Assert-Condition (-not (Test-SamePolicy $finite600 $fractionalMaxAudible)) 'Policy comparison read a fractional maxAudible as the whole number beside it.'
    Assert-Condition (-not (Test-SamePolicy $finite600 $quotedMaxAudible)) 'Policy comparison read a quoted maxAudible as a number.'
    Assert-Condition (-not (Test-SamePolicy $finite600 $missingSeconds)) 'Policy comparison accepted a FINITE duration with no seconds.'
    Assert-Condition (-not (Test-SamePolicy $finite600 $missingDuration)) 'Policy comparison accepted a policy with no duration at all.'
    Assert-Condition (-not (Test-SamePolicy $finite600 $unknownMode)) 'Policy comparison accepted a notification mode this product does not have.'
    Assert-Condition (-not (Test-SamePolicy $unlimited $unknownKind)) 'Policy comparison accepted a duration kind this product does not have.'
    # Reflexivity is not a free pass. A candidate that emits a malformed body
    # would otherwise compare that body against itself and be told it agrees,
    # which is true and useless: the question the gate asks is whether the
    # running watch is running the policy the authority holds, and neither
    # side is a policy.
    $malformed = @(
        $extraPolicyKey, $extraDurationKey, $fractionalSeconds, $quotedSeconds,
        $fractionalMaxAudible, $quotedMaxAudible, $missingSeconds, $missingDuration,
        $unknownMode, $unknownKind, $unlimitedWithSeconds
    )
    foreach ($candidate in $malformed) {
        Assert-Condition (-not (Test-SamePolicy $candidate $candidate)) (
            'Policy comparison accepted a malformed policy compared against itself: ' +
            ($candidate | ConvertTo-Json -Depth 6 -Compress)
        )
    }
}

function Read-DesiredWatch {
    param([Parameter(Mandatory = $true)][string]$Origin)

    return Invoke-RestMethod -UseBasicParsing -Method Get `
        -Uri ($Origin + 'api/v1/local/desired-watch') -TimeoutSec 10
}

function Write-DesiredWatch {
    param(
        [Parameter(Mandatory = $true)][string]$Origin,
        [Parameter(Mandatory = $true)][hashtable]$Headers,
        [Parameter(Mandatory = $true)]$Section,
        [Parameter(Mandatory = $true)][long]$AuthorityGeneration,
        [Parameter(Mandatory = $true)][long]$BasedOnRevision,
        $Policy
    )

    $payload = [ordered]@{
        contractVersion = 1
        section = $Section
        policy = $Policy
        basedOnRevision = $BasedOnRevision
        authorityGeneration = $AuthorityGeneration
        mutationId = [guid]::NewGuid().ToString()
    }
    $body = [ordered]@{ protocolVersion = 1; payload = $payload } |
        ConvertTo-Json -Depth 8 -Compress
    return Invoke-RestMethod -UseBasicParsing -Method Put `
        -Uri ($Origin + 'api/v1/local/desired-watch') -Headers $Headers `
        -ContentType 'application/json' -Body $body -TimeoutSec 10
}

function Invoke-FixtureSeeder {
    param(
        [Parameter(Mandatory = $true)][string]$CandidateRoot,
        [Parameter(Mandatory = $true)][string]$Term
    )

    Write-Host '==> Seeding the deterministic PUBLISHED + Gate-pass fixture'
    $executable = Join-Path $CandidateRoot 'RBCSP.exe'
    $previousPreference = $ErrorActionPreference
    try {
        $ErrorActionPreference = 'Continue'
        & $FixtureSeederPath --executable $executable --term $Term 2>&1 |
            ForEach-Object { Write-Host ([string]$_) }
        $exitCode = $LASTEXITCODE
    }
    finally {
        $ErrorActionPreference = $previousPreference
    }
    Assert-Condition ($exitCode -eq 0) "The desired-watch fixture seeder failed with exit code $exitCode."
    $sidecars = @(Get-ChildItem -LiteralPath (Join-Path $CandidateRoot 'data') -File |
        Where-Object { $_.Name -match '(?i)(-wal|-shm)$' })
    foreach ($sidecar in $sidecars) {
        Remove-Item -LiteralPath $sidecar.FullName -Force
    }
    $extra = @(Get-ChildItem -LiteralPath $CandidateRoot -File | ForEach-Object { $_.Name } | Sort-Object)
    Assert-Condition (
        ($extra -join "`n") -eq ($expectedFiles -join "`n")
    ) 'The fixture seeder left a file in the package root.'
}

function Open-WatchSocket {
    param(
        [Parameter(Mandatory = $true)][string]$Origin,
        [Parameter(Mandatory = $true)][string]$SessionNonce
    )

    $trimmed = $Origin.TrimEnd('/')
    $socketUri = [Uri]($trimmed.Replace('http://', 'ws://') + '/api/v1/watch?session=' + $SessionNonce)
    $socket = New-Object System.Net.WebSockets.ClientWebSocket
    $socket.Options.AddSubProtocol('bcsp.v1')
    $socket.Options.SetRequestHeader('Origin', $trimmed)
    $cancellation = New-Object System.Threading.CancellationTokenSource
    $connect = $socket.ConnectAsync($socketUri, $cancellation.Token)
    Assert-Condition ($connect.Wait(15000)) 'The watch WebSocket did not complete its handshake within 15 seconds.'
    Assert-Condition (-not $connect.IsFaulted) "The watch WebSocket handshake failed: $($connect.Exception)"
    Assert-Condition (
        $socket.State -eq [System.Net.WebSockets.WebSocketState]::Open
    ) "The watch WebSocket is $($socket.State), not Open."
    return [pscustomobject]@{ Socket = $socket; Cancellation = $cancellation }
}

function Close-WatchSocket {
    param($Attachment)

    if (-not $Attachment) {
        return
    }
    try {
        $Attachment.Socket.Abort()
        $Attachment.Socket.Dispose()
        $Attachment.Cancellation.Dispose()
    }
    catch {
        # Preserve the original verification failure.
    }
}

function Wait-DesiredWatchMaterialized {
    param(
        [Parameter(Mandatory = $true)][string]$Origin,
        [Parameter(Mandatory = $true)]$Section
    )

    $deadline = [DateTime]::UtcNow.AddSeconds(30)
    $last = $null
    while ([DateTime]::UtcNow -lt $deadline) {
        $last = Read-DesiredWatch $Origin
        $entries = @($last.data.entries | Where-Object {
            [string]$_.section.term -ceq [string]$Section.term -and
            [string]$_.section.campus -ceq [string]$Section.campus -and
            [string]$_.section.index -ceq [string]$Section.index
        })
        if ($entries.Count -eq 1 -and $null -ne $entries[0].materialized) {
            return [pscustomobject]@{ State = $last; Entry = $entries[0] }
        }
        Start-Sleep -Milliseconds 200
    }
    throw "The restored desired watch never materialized: $($last | ConvertTo-Json -Depth 8 -Compress)"
}

function Read-ServiceStatus {
    param([Parameter(Mandatory = $true)][string]$Origin)

    return Invoke-RestMethod -UseBasicParsing -Method Get -Uri ($Origin + 'api/v1/service/status') -TimeoutSec 10
}

function Read-SharedText {
    param([Parameter(Mandatory = $true)][string]$Path)

    $stream = New-Object System.IO.FileStream(
        $Path,
        [System.IO.FileMode]::Open,
        [System.IO.FileAccess]::Read,
        [System.IO.FileShare]::ReadWrite
    )
    try {
        $reader = New-Object System.IO.StreamReader($stream, [System.Text.Encoding]::UTF8, $true)
        try {
            return $reader.ReadToEnd()
        }
        finally {
            $reader.Dispose()
        }
    }
    finally {
        $stream.Dispose()
    }
}

function Stop-TestProcessTree {
    param($Process)

    if (-not $Process) {
        return
    }
    try {
        $Process.Refresh()
        if (-not $Process.HasExited) {
            $previousPreference = $ErrorActionPreference
            try {
                $ErrorActionPreference = 'Continue'
                & taskkill.exe /PID $Process.Id /T /F *> $null
            }
            finally {
                $ErrorActionPreference = $previousPreference
            }
        }
    }
    catch {
        # Preserve the original verification failure.
    }
}

function Start-Candidate {
    param(
        [Parameter(Mandatory = $true)][string]$CandidateRoot,
        [Parameter(Mandatory = $true)][string]$WorkingDirectory,
        [Parameter(Mandatory = $true)][string]$LogLabel,
        [Parameter(Mandatory = $true)][string]$LogRoot,
        [switch]$UseLauncher
    )

    $startInfo = New-Object System.Diagnostics.ProcessStartInfo
    if ($UseLauncher) {
        $launcher = Join-Path $CandidateRoot 'Start-RBCSP.bat'
        $startInfo.FileName = $env:ComSpec
        $startInfo.Arguments = "/d /s /c `"`"$launcher`"`""
    }
    else {
        $startInfo.FileName = Join-Path $CandidateRoot 'RBCSP.exe'
        $startInfo.Arguments = ''
    }
    $startInfo.WorkingDirectory = $WorkingDirectory
    $startInfo.UseShellExecute = $false
    $startInfo.CreateNoWindow = $true
    $startInfo.WindowStyle = [System.Diagnostics.ProcessWindowStyle]::Hidden
    $startInfo.EnvironmentVariables['BCSP_CI_NO_RUTGERS'] = '1'
    $process = New-Object System.Diagnostics.Process
    $process.StartInfo = $startInfo
    Assert-Condition ($process.Start()) 'Windows could not start the RBCSP candidate process.'

    $lockPath = Join-Path $CandidateRoot 'data\rbcsp.instance.lock'
    $deadline = [DateTime]::UtcNow.AddSeconds(45)
    $origin = $null
    while ([DateTime]::UtcNow -lt $deadline) {
        $process.Refresh()
        if ($process.HasExited) {
            throw "RBCSP exited before publishing its local URL (exit $($process.ExitCode))."
        }
        if (Test-Path -LiteralPath $lockPath -PathType Leaf) {
            try {
                $lockText = Read-SharedText $lockPath
                if ($lockText -match '^http://127\.0\.0\.1:(?<port>[1-9][0-9]{0,4})/\n$') {
                    $port = [int]$Matches.port
                    if ($port -le 65535) {
                        $origin = $lockText.TrimEnd("`n")
                        $null = Read-Bootstrap $origin
                        break
                    }
                }
            }
            catch {
                # The server may publish the lock just before the first request is accepted.
            }
        }
        Start-Sleep -Milliseconds 100
    }
    if (-not $origin) {
        Stop-TestProcessTree $process
        throw 'RBCSP did not publish a healthy canonical loopback URL within 45 seconds.'
    }

    return [pscustomobject]@{
        Process = $process
        Origin = $origin
        LockPath = $lockPath
    }
}

<#
.SYNOPSIS
Runs the candidate's command line once and reads both of its output pipes to
their end.

.DESCRIPTION
This script holds the read ends of stdout and stderr. A pipe ends only when
every process holding its write end has closed it, so an instance the command
started that kept a write end would hold the output open after the command
itself exited, which a caller capturing the output sees as a command that
never returns. The exit and the end of the output are therefore waited for
separately, the second for at most 10 seconds.

The command runs under the same two variables as the rest of this rehearsal:
no Rutgers access, and no browser window.
#>
function Invoke-CandidateCommandLine {
    param(
        [Parameter(Mandatory = $true)][string]$CandidateRoot,
        [Parameter(Mandatory = $true)][string]$WorkingDirectory,
        [Parameter(Mandatory = $true)][string]$Arguments
    )

    $startInfo = New-Object System.Diagnostics.ProcessStartInfo
    $startInfo.FileName = Join-Path $CandidateRoot 'RBCSP.exe'
    $startInfo.Arguments = $Arguments
    $startInfo.WorkingDirectory = $WorkingDirectory
    $startInfo.UseShellExecute = $false
    $startInfo.CreateNoWindow = $true
    $startInfo.RedirectStandardOutput = $true
    $startInfo.RedirectStandardError = $true
    $startInfo.EnvironmentVariables['BCSP_CI_NO_RUTGERS'] = '1'
    $startInfo.EnvironmentVariables['RBCSP_SKIP_BROWSER_LAUNCH'] = '1'
    $process = New-Object System.Diagnostics.Process
    $process.StartInfo = $startInfo
    Assert-Condition ($process.Start()) "Windows could not start RBCSP.exe $Arguments."
    try {
        $stdout = $process.StandardOutput.ReadToEndAsync()
        $stderr = $process.StandardError.ReadToEndAsync()
        if (-not $process.WaitForExit(120000)) {
            Stop-TestProcessTree $process
            throw "RBCSP.exe $Arguments did not exit within 120 seconds."
        }
        $process.WaitForExit()
        $outputEnded = [System.Threading.Tasks.Task]::WaitAll(
            [System.Threading.Tasks.Task[]]@($stdout, $stderr),
            10000
        )
        Assert-Condition $outputEnded (
            "The output of RBCSP.exe $Arguments was still open 10 seconds after it exited; " +
            'a process it started holds the output pipe.'
        )
        return [pscustomobject]@{
            Arguments = $Arguments
            ExitCode = $process.ExitCode
            Stdout = $stdout.Result
            Stderr = $stderr.Result
        }
    }
    finally {
        $process.Dispose()
    }
}

<#
.SYNOPSIS
Reads a command-line result that must be a success of this command.

.DESCRIPTION
Exit code 0, nothing on stderr, and one JSON document on one line of stdout
that reports success for exactly this command: the contract an agent reads.
#>
function Read-CommandLineSuccess {
    param(
        [Parameter(Mandatory = $true)]$Call,
        [Parameter(Mandatory = $true)][string]$Command
    )

    Assert-Condition ($Call.ExitCode -eq 0) "RBCSP.exe $($Call.Arguments) exited with code $($Call.ExitCode): $($Call.Stdout)"
    Assert-Condition ($Call.Stderr.Length -eq 0) "RBCSP.exe $($Call.Arguments) wrote to stderr: $($Call.Stderr)"
    Assert-Condition (
        $Call.Stdout.EndsWith("`n") -and -not $Call.Stdout.TrimEnd("`n").Contains("`n")
    ) "RBCSP.exe $($Call.Arguments) did not write exactly one line to stdout."
    $document = $Call.Stdout | ConvertFrom-Json
    Assert-Condition (
        [int]$document.cliContract -eq 1 -and
        $document.ok -eq $true -and
        [string]$document.command -ceq $Command
    ) "RBCSP.exe $($Call.Arguments) did not report success: $($Call.Stdout)"
    return $document
}

<#
.SYNOPSIS
version and describe answer from the command table alone.

.DESCRIPTION
Neither may touch the package: no lock is written, and the data directory is
neither created nor removed. On a freshly extracted candidate this is the
check that the command line does not claim the package the way a start does,
since a claim creates the data directory before anything else.
#>
function Assert-CommandLineWithoutInstance {
    param(
        [Parameter(Mandatory = $true)][string]$CandidateRoot,
        [Parameter(Mandatory = $true)][string]$WorkingDirectory
    )

    Write-Host '==> Running the command line without an instance'
    $dataPath = Join-Path $CandidateRoot 'data'
    $lockPath = Join-Path $dataPath 'rbcsp.instance.lock'
    $dataExisted = Test-Path -LiteralPath $dataPath
    Assert-Condition (-not (Test-Path -LiteralPath $lockPath)) 'An instance lock existed before version and describe ran.'

    $version = Read-CommandLineSuccess (Invoke-CandidateCommandLine $CandidateRoot $WorkingDirectory 'version') 'version'
    Assert-Condition (
        [string]$version.data.release -ceq $releaseInputs.releaseVersion
    ) "RBCSP.exe version reports release $($version.data.release), not $($releaseInputs.releaseVersion)."
    $describe = Read-CommandLineSuccess (Invoke-CandidateCommandLine $CandidateRoot $WorkingDirectory 'describe') 'describe'
    $expected = [string[]]@(
        'help', 'describe', 'version', 'instance status', 'instance start', 'instance stop', 'serve',
        'service status', 'catalog subjects', 'catalog core-codes', 'filters options', 'courses search',
        'courses show', 'sections search', 'sections show', 'open status', 'watch list', 'watch add',
        'watch remove', 'watch wait', 'terms pull', 'history', 'filters validate', 'filters schema',
        'open target', 'watch events', 'watch ack', 'watch dismiss', 'watch resume', 'watch reset-audible',
        'settings get'
    )
    $actual = [System.Collections.Generic.HashSet[string]]::new([StringComparer]::Ordinal)
    foreach ($command in $describe.data.commands) {
        Assert-Condition ($null -ne $command) 'RBCSP.exe describe command path is missing.'
        $property = $command.PSObject.Properties['path']
        Assert-Condition (
            $null -ne $property -and $property.Name -ceq 'path' -and $property.Value -is [string]
        ) 'RBCSP.exe describe command path must be a JSON string named path.'
        $path = $property.Value
        Assert-Condition ($actual.Add($path)) "RBCSP.exe describe repeated command path '$path'."
    }
    Assert-Condition ($actual.SetEquals($expected)) 'RBCSP.exe describe returned a different set of command paths.'

    Assert-Condition (-not (Test-Path -LiteralPath $lockPath)) 'RBCSP.exe version or describe wrote an instance lock.'
    Assert-Condition (
        (Test-Path -LiteralPath $dataPath) -eq $dataExisted
    ) 'RBCSP.exe version or describe changed whether the data directory exists.'
}

<#
.SYNOPSIS
Starts a headless instance through the command line, queries it, and stops it
again, as an agent uses the candidate.

.DESCRIPTION
instance start is read through pipes, so it also proves that the instance it
starts does not hold them (Invoke-CandidateCommandLine). service status has to
be answered by THAT instance, and instance stop has to end it in order: the
process exits with code 0, the lock is removed and no SQLite sidecar remains,
as after the graceful exit of a candidate started without arguments. Whatever
fails, no instance this step started is left running.
#>
function Assert-CommandLineInstanceCycle {
    param(
        [Parameter(Mandatory = $true)][string]$CandidateRoot,
        [Parameter(Mandatory = $true)][string]$WorkingDirectory,
        [Parameter(Mandatory = $true)][string]$CurrentTerm
    )

    Write-Host '==> Starting, querying and stopping a headless instance through the command line'
    $executable = Join-Path $CandidateRoot 'RBCSP.exe'
    $lockPath = Join-Path $CandidateRoot 'data\rbcsp.instance.lock'
    Assert-Condition (-not (Test-Path -LiteralPath $lockPath)) 'An instance lock existed before the command line started an instance.'
    $instance = $null
    $stopped = $false
    try {
        $start = Read-CommandLineSuccess (Invoke-CandidateCommandLine $CandidateRoot $WorkingDirectory 'instance start') 'instance start'
        Assert-Condition (
            $start.data.running -eq $true -and
            [string]$start.data.mode -ceq 'HEADLESS' -and
            [string]$start.data.lifecycle -ceq 'RUNNING' -and
            $start.data.launchedByThisCall -eq $true
        ) "instance start did not report a headless instance it launched: $($start.data | ConvertTo-Json -Depth 8 -Compress)"
        $instance = Get-Process -Id ([int]$start.data.pid) -ErrorAction SilentlyContinue
        Assert-Condition (
            $null -ne $instance -and $instance.Path -eq $executable
        ) 'instance start reported a process that is not this candidate.'
        # Held from here on, so the exit below is read from this process and
        # not from whatever might later reuse its id.
        $null = $instance.Handle
        Assert-Condition (
            (Read-SharedText $lockPath) -ceq ([string]$start.data.origin + "/`n")
        ) 'The instance lock does not name the address instance start reported.'

        $status = Read-CommandLineSuccess (Invoke-CandidateCommandLine $CandidateRoot $WorkingDirectory 'service status') 'service status'
        Assert-Condition (
            [int]$status.meta.instance.pid -eq [int]$start.data.pid -and
            $status.meta.instance.launchedByThisCall -eq $false
        ) 'service status was not answered by the instance the command line started.'
        Assert-Condition (
            [string]$status.data.termWindow.currentTerm -ceq $CurrentTerm
        ) "service status reports current term $($status.data.termWindow.currentTerm), not $CurrentTerm."

        $list = Read-CommandLineSuccess (Invoke-CandidateCommandLine $CandidateRoot $WorkingDirectory 'watch list --no-start') 'watch list'
        Assert-Condition ($list.data.watchConnections -eq 0) 'The headless candidate unexpectedly has a watch audience.'
        $schema = Read-CommandLineSuccess (Invoke-CandidateCommandLine $CandidateRoot $WorkingDirectory 'filters schema --no-start') 'filters schema'
        Assert-Condition (@($schema.data.fields).Count -eq 18) 'The query schema must contain 18 fields.'
        $settings = Read-CommandLineSuccess (Invoke-CandidateCommandLine $CandidateRoot $WorkingDirectory 'settings get --no-start') 'settings get'
        Assert-Condition ($settings.data.openRefreshSeconds -gt 0) 'Missing Open refresh setting.'
        $history = Read-CommandLineSuccess (Invoke-CandidateCommandLine $CandidateRoot $WorkingDirectory 'history --no-start') 'history'
        Assert-Condition ($history.data.offset -eq 0 -and $history.data.limit -gt 0) 'Invalid first history page.'
        $events = Invoke-CandidateCommandLine $CandidateRoot $WorkingDirectory 'watch events --timeout 1s --no-start'
        Assert-Condition ($events.Stderr.Length -eq 0 -and $events.Stdout.EndsWith("`n")) 'Watch events must end with LF and have empty stderr.'
        $lines = @($events.Stdout.TrimEnd() -split "\r?\n")
        foreach ($line in $lines) { $null = $line | ConvertFrom-Json }
        $last = $lines[-1] | ConvertFrom-Json
        Assert-Condition ($events.ExitCode -eq 0 -and ($last.cliContract -is [int] -or $last.cliContract -is [long]) -and $last.cliContract -eq 1 -and $last.ok -and $last.command -ceq 'watch events' -and $last.data.result -ceq 'COMPLETED') 'Watch event stream did not finish.'

        $stop = Read-CommandLineSuccess (Invoke-CandidateCommandLine $CandidateRoot $WorkingDirectory 'instance stop') 'instance stop'
        Assert-Condition ($stop.data.stopped -eq $true) "instance stop did not stop the instance: $($stop.data | ConvertTo-Json -Depth 8 -Compress)"
        Assert-Condition ($instance.WaitForExit(15000)) 'The headless instance did not exit within 15 seconds after instance stop.'
        $stopped = $true
        Assert-Condition ($instance.ExitCode -eq 0) "The headless instance exited with code $($instance.ExitCode)."
        Assert-Condition (-not (Test-Path -LiteralPath $lockPath)) 'The local instance lock remained after instance stop.'
        $sidecars = @(Get-ChildItem -LiteralPath (Join-Path $CandidateRoot 'data') -File | Where-Object { $_.Name -match '(?i)(-wal|-shm)$' })
        Assert-Condition ($sidecars.Count -eq 0) 'SQLite WAL/SHM sidecars remained after instance stop.'
    }
    finally {
        if (-not $stopped) {
            $leftovers = @(Get-Process -Name RBCSP -ErrorAction SilentlyContinue | Where-Object { $_.Path -eq $executable })
            foreach ($leftover in $leftovers) {
                Stop-TestProcessTree $leftover
            }
        }
    }
}

function Stop-CandidateGracefully {
    param(
        [Parameter(Mandatory = $true)]$Run,
        [Parameter(Mandatory = $true)][string]$SessionNonce
    )

    $headers = @{
        Origin = $Run.Origin.TrimEnd('/')
        'x-bcsp-session' = $SessionNonce
    }
    $response = Invoke-WebRequest -UseBasicParsing -Method Post `
        -Uri ($Run.Origin + 'api/v1/local/exit') -Headers $headers `
        -ContentType 'application/json' -Body '' -TimeoutSec 10
    Assert-Condition ($response.StatusCode -eq 204) "Local exit returned HTTP $($response.StatusCode), not 204."
    Assert-Condition ($Run.Process.WaitForExit(15000)) 'RBCSP did not exit within 15 seconds after the local exit request.'
    $Run.Process.WaitForExit()
    $Run.Process.Refresh()
    $exitCode = $Run.Process.ExitCode
    Assert-Condition ($exitCode -eq 0) "RBCSP exited with code $exitCode."

    $deadline = [DateTime]::UtcNow.AddSeconds(5)
    while ((Test-Path -LiteralPath $Run.LockPath) -and [DateTime]::UtcNow -lt $deadline) {
        Start-Sleep -Milliseconds 50
    }
    Assert-Condition (-not (Test-Path -LiteralPath $Run.LockPath)) 'The local instance lock remained after graceful exit.'
}

function Stop-CandidateAfterFailure {
    param($Run)

    if (-not $Run) {
        return
    }
    Stop-TestProcessTree $Run.Process
}

function Assert-EmptyPersonalState {
    param(
        [Parameter(Mandatory = $true)]$Bootstrap,
        [Parameter(Mandatory = $true)][string]$Label
    )

    Assert-Condition (@($Bootstrap.data.state.savedViews).Count -eq 0) "$Label Saved views are not empty."
    Assert-Condition (@($Bootstrap.data.state.selectedSections).Count -eq 0) "$Label selected Sections are not empty."
    Assert-Condition (@($Bootstrap.data.state.desiredWatches).Count -eq 0) "$Label desired watches are not empty."
    Assert-Condition (@($Bootstrap.data.state.episodeHistory.items).Count -eq 0) "$Label local history is not empty."
    Assert-Condition ($null -eq $Bootstrap.data.state.currentFilters.value) "$Label current filters are not empty."
    Assert-Condition ([int]$Bootstrap.data.state.activeWatchCount -eq 0) "$Label active watch count is not zero."
}

function Invoke-BrowserSmoke {
    param(
        [Parameter(Mandatory = $true)][string]$BaseUrl,
        [Parameter(Mandatory = $true)][string]$Script,
        [Parameter(Mandatory = $true)][string]$Playwright,
        [Parameter(Mandatory = $true)][string]$Node,
        [Parameter(Mandatory = $true)][string]$BrowserTemp
    )

    Write-Host '==> Running the shared local candidate browser acceptance'
    $previousPreference = $ErrorActionPreference
    $previousTemp = $env:TEMP
    $previousTmp = $env:TMP
    $previousTmpDir = $env:TMPDIR
    [void][System.IO.Directory]::CreateDirectory($BrowserTemp)
    try {
        # Edge writes diagnostics alongside its temporary profile.
        $env:TEMP = $BrowserTemp
        $env:TMP = $BrowserTemp
        $env:TMPDIR = $BrowserTemp
        $ErrorActionPreference = 'Continue'
        & $Node $Script `
            --mode local `
            --base-url $BaseUrl.TrimEnd('/') `
            --playwright-root $Playwright 2>&1 |
            ForEach-Object { Write-Host ([string]$_) }
        $exitCode = $LASTEXITCODE
    }
    finally {
        $ErrorActionPreference = $previousPreference
        $env:TEMP = $previousTemp
        $env:TMP = $previousTmp
        $env:TMPDIR = $previousTmpDir
    }
    Assert-Condition ($exitCode -eq 0) "Shared local candidate browser acceptance failed with exit code $exitCode."
}

Assert-Condition (Test-Path -LiteralPath $ArchivePath -PathType Leaf) "Archive was not found: $ArchivePath"
Assert-Condition ([System.IO.Path]::GetFileName($ArchivePath) -eq $package.archiveName) "Archive name must be $($package.archiveName)."

$browserOptions = @($BrowserSmokeScript, $PlaywrightRoot, $NodePath)
$configuredBrowserOptions = @($browserOptions | Where-Object {
    -not [string]::IsNullOrWhiteSpace([string]$_)
})
Assert-Condition (
    $configuredBrowserOptions.Count -eq 0 -or $configuredBrowserOptions.Count -eq 3
) 'BrowserSmokeScript, PlaywrightRoot, and NodePath must be supplied together or omitted together.'
$runBrowserSmoke = $configuredBrowserOptions.Count -eq 3
if ($runBrowserSmoke) {
    $BrowserSmokeScript = [System.IO.Path]::GetFullPath($BrowserSmokeScript)
    $PlaywrightRoot = [System.IO.Path]::GetFullPath($PlaywrightRoot)
    $NodePath = [System.IO.Path]::GetFullPath($NodePath)
    Assert-Condition (Test-Path -LiteralPath $BrowserSmokeScript -PathType Leaf) "Browser smoke script was not found: $BrowserSmokeScript"
    Assert-Condition (Test-Path -LiteralPath $PlaywrightRoot -PathType Container) "Playwright root was not found: $PlaywrightRoot"
    Assert-Condition (Test-Path -LiteralPath $NodePath -PathType Leaf) "Node executable was not found: $NodePath"
}

$FixtureSeederPath = [System.IO.Path]::GetFullPath($FixtureSeederPath)
Assert-Condition (
    Test-Path -LiteralPath $FixtureSeederPath -PathType Leaf
) "The desired-watch fixture seeder was not found: $FixtureSeederPath"

$tempBase = [System.IO.Path]::GetFullPath([System.IO.Path]::GetTempPath()).TrimEnd('\')
$verificationRoot = Join-Path $tempBase ("rbcsp-package-verify-" + [Guid]::NewGuid().ToString('N'))
$verificationRoot = [System.IO.Path]::GetFullPath($verificationRoot)
Assert-Condition ($verificationRoot.StartsWith($tempBase + '\', [StringComparison]::OrdinalIgnoreCase)) 'Verification root escaped the system temp directory.'
Assert-Condition ([System.IO.Path]::GetFileName($verificationRoot).StartsWith('rbcsp-package-verify-', [StringComparison]::Ordinal)) 'Unexpected verification root name.'

$unicodePath = 'RBCSP verify ' + [char]0x96ea + '\candidate ' + [char]0x5305
$candidateRoot = Join-Path $verificationRoot $unicodePath
$upgradeRoot = Join-Path $verificationRoot 'upgrade files'
$outsideOne = Join-Path $verificationRoot 'outside one'
$outsideTwo = Join-Path $verificationRoot 'outside two'
$outsideThree = Join-Path $verificationRoot 'outside three'
$outsideFour = Join-Path $verificationRoot 'outside four'
$logRoot = Join-Path $verificationRoot 'logs'
$run = $null
$attachment = $null
$verificationSucceeded = $false

New-Item -ItemType Directory -Path $candidateRoot, $upgradeRoot, $outsideOne, $outsideTwo, $outsideThree, $outsideFour, $logRoot -Force | Out-Null

try {
    # Before anything is measured with it.
    Assert-PolicyComparison
    Add-Type -AssemblyName System.IO.Compression
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $zip = [System.IO.Compression.ZipFile]::OpenRead($ArchivePath)
    try {
        $entries = @($zip.Entries)
        $entryNames = @($entries | ForEach-Object { $_.FullName } | Sort-Object)
        Assert-Condition ($entryNames.Count -eq 12) "ZIP must contain exactly 12 entries; found $($entryNames.Count)."
        Assert-Condition (($entryNames | Select-Object -Unique).Count -eq $entryNames.Count) 'ZIP contains duplicate entries.'
        Assert-Condition (($entryNames -join "`n") -eq ($expectedFiles -join "`n")) 'ZIP entries do not exactly match the frozen Windows allowlist.'
        foreach ($entry in $entries) {
            Assert-Condition (-not $entry.FullName.EndsWith('/')) "ZIP contains a directory entry: $($entry.FullName)"
            Assert-Condition (-not $entry.FullName.Contains('\')) "ZIP entry uses a backslash: $($entry.FullName)"
            Assert-Condition (-not [System.IO.Path]::IsPathRooted($entry.FullName)) "ZIP entry is rooted: $($entry.FullName)"
            Assert-Condition ($entry.FullName -notmatch '(^|/)\.\.(/|$)') "ZIP entry traverses directories: $($entry.FullName)"
            [System.IO.Compression.ZipFileExtensions]::ExtractToFile(
                $entry,
                (Join-Path $candidateRoot $entry.FullName),
                $false
            )
            [System.IO.Compression.ZipFileExtensions]::ExtractToFile(
                $entry,
                (Join-Path $upgradeRoot $entry.FullName),
                $false
            )
        }
    }
    finally {
        $zip.Dispose()
    }

    $dataPath = Join-Path $candidateRoot 'data'
    Assert-Condition (-not (Test-Path -LiteralPath $dataPath)) 'The extracted package must not contain a data directory.'
    $databaseLikeBefore = @(Get-ChildItem -LiteralPath $candidateRoot -Recurse -File | Where-Object {
        $_.Name -match '(?i)(\.db|\.sqlite|\.sqlite3|-wal|-shm)$'
    })
    Assert-Condition ($databaseLikeBefore.Count -eq 0) 'The extracted package contains a database or SQLite sidecar.'

    $version = [System.IO.File]::ReadAllText((Join-Path $candidateRoot 'VERSION')).TrimEnd("`r", "`n")
    Assert-Condition ($version -eq $releaseInputs.releaseVersion) "VERSION contains $version, not $($releaseInputs.releaseVersion)."

    $sumPath = Join-Path $candidateRoot 'SHA256SUMS'
    $sumText = [System.IO.File]::ReadAllText($sumPath)
    Assert-Condition (-not $sumText.Contains("`r")) 'SHA256SUMS must use LF line endings.'
    $sumLines = @($sumText.TrimEnd("`n").Split("`n"))
    Assert-Condition ($sumLines.Count -eq 11) "SHA256SUMS must contain 11 entries; found $($sumLines.Count)."
    $sumNames = New-Object System.Collections.Generic.List[string]
    foreach ($line in $sumLines) {
        Assert-Condition ($line -cmatch '^(?<hash>[0-9a-f]{64})  (?<path>[^/\\]+)$') "Invalid SHA256SUMS line: $line"
        $sumNames.Add($Matches.path)
        $actualHash = Get-LowerSha256 (Join-Path $candidateRoot $Matches.path)
        Assert-Condition ($actualHash -ceq $Matches.hash) "SHA-256 mismatch for $($Matches.path)."
    }
    $expectedSumNames = @($expectedFiles | Where-Object { $_ -ne 'SHA256SUMS' } | Sort-Object)
    Assert-Condition ((@($sumNames) | Sort-Object) -join "`n" -eq ($expectedSumNames -join "`n")) 'SHA256SUMS coverage is not exact.'

    $manifest = Get-Content -LiteralPath (Join-Path $candidateRoot 'MANIFEST.json') -Raw | ConvertFrom-Json
    $provenance = Get-Content -LiteralPath (Join-Path $candidateRoot 'BUILD-PROVENANCE.json') -Raw | ConvertFrom-Json
    $sbom = Get-Content -LiteralPath (Join-Path $candidateRoot 'SBOM.cdx.json') -Raw | ConvertFrom-Json
    $capabilities = Get-Content -LiteralPath (Join-Path $candidateRoot 'FRONTEND-CAPABILITIES.json') -Raw | ConvertFrom-Json
    $notices = [System.IO.File]::ReadAllText((Join-Path $candidateRoot 'THIRD-PARTY-NOTICES.txt'))
    Assert-Condition ($notices.Trim().Length -gt 0) 'THIRD-PARTY-NOTICES.txt is empty.'
    Assert-Condition ([string]$sbom.bomFormat -eq 'CycloneDX' -and [string]$sbom.specVersion -eq '1.6') 'SBOM must be CycloneDX 1.6.'
    Assert-Condition (@($sbom.components).Count -gt 0 -and @($sbom.dependencies).Count -gt 0) 'SBOM must contain components and dependency relationships.'

    Assert-Condition (
        [int]$manifest.schemaVersion -eq 1 -and
        [string]$manifest.packageId -ceq $PackageId -and
        [string]$manifest.archiveName -ceq $package.archiveName -and
        [string]$manifest.version -ceq $releaseInputs.releaseVersion -and
        [string]$manifest.target -ceq $package.target -and
        [string]$manifest.sourceCommit -ceq $SourceCommit -and
        [long]$manifest.sourceDateEpoch -eq $SourceDateEpoch -and
        [int]$manifest.fileCount -eq 10
    ) 'MANIFEST.json identity is invalid.'

    Assert-Condition (
        [int]$capabilities.schemaVersion -eq 1 -and
        [string]$capabilities.kind -ceq 'TARGET_BUILD_ALLOWLIST' -and
        [string]$capabilities.target -ceq 'local' -and
        [string]$capabilities.readiness -ceq 'UI_INTEGRATION_COMPLETE'
    ) 'FRONTEND-CAPABILITIES.json identity is invalid.'
    foreach ($property in @('allowedCapabilities', 'allowedRoutes', 'allowedI18nCatalogs')) {
        $propertyMatch = @($capabilities.PSObject.Properties | Where-Object { $_.Name -ceq $property })
        Assert-Condition (
            $propertyMatch.Count -eq 1 -and
            $propertyMatch[0].Value -is [System.Array]
        ) "FRONTEND-CAPABILITIES.json $property must be an array."
        $values = [string[]]@($propertyMatch[0].Value | ForEach-Object { [string]$_ })
        Assert-Condition (
            $values.Count -gt 0 -and
            @($values | Where-Object { $_.Length -eq 0 }).Count -eq 0
        ) "FRONTEND-CAPABILITIES.json $property must contain non-empty values."
        $unique = New-Object 'System.Collections.Generic.HashSet[string]' ([System.StringComparer]::Ordinal)
        foreach ($value in $values) {
            Assert-Condition ($unique.Add($value)) "FRONTEND-CAPABILITIES.json $property contains a duplicate value: $value"
        }
    }

    $executablePath = Join-Path $candidateRoot 'RBCSP.exe'
    Assert-Condition (
        [int]$provenance.schemaVersion -eq 1 -and
        [string]$provenance.packageId -ceq $PackageId -and
        [string]$provenance.source.commit -ceq $SourceCommit -and
        [long]$provenance.source.dateEpoch -eq $SourceDateEpoch -and
        [string]$provenance.build.target -ceq $package.target -and
        [string]$provenance.artifact.path -ceq 'RBCSP.exe' -and
        [string]$provenance.artifact.sha256 -ceq (Get-LowerSha256 $executablePath)
    ) 'BUILD-PROVENANCE.json identity is invalid.'
    Assert-Condition (
        [int]$sbom.version -eq 1 -and
        [string]$sbom.metadata.component.version -ceq $releaseInputs.releaseVersion
    ) 'SBOM root identity is invalid.'

    $dumpbin = Get-DumpBin
    $imports = @(& $dumpbin /NOLOGO /DEPENDENTS $executablePath)
    Assert-Condition ($LASTEXITCODE -eq 0) "dumpbin /DEPENDENTS failed with exit code $LASTEXITCODE."
    $dlls = @($imports | ForEach-Object {
        if ($_ -match '^\s*(?<dll>[^\s]+\.dll)\s*$') { $Matches.dll }
    })
    $forbiddenImports = @($dlls | Where-Object {
        $_ -match '(?i)^(vcruntime|msvcp|msvcr|concrt).*\.dll$' -or
        $_ -match '(?i)^ucrtbase\.dll$' -or
        $_ -match '(?i)^api-ms-win-crt-.*\.dll$'
    })
    Assert-Condition ($forbiddenImports.Count -eq 0) "RBCSP.exe dynamically imports a C/C++ runtime: $($forbiddenImports -join ', ')"

    # Before the first start, so the first run below still creates the data
    # directory itself.
    Assert-CommandLineWithoutInstance $candidateRoot $outsideOne

    $run = Start-Candidate $candidateRoot $outsideOne 'first' $logRoot
    $first = Read-Bootstrap $run.Origin
    Assert-Condition ([int]$first.protocolVersion -eq 1) 'Local bootstrap protocol version is not 1.'
    Assert-Condition ([string]$first.data.mode -ceq 'LOCAL') 'Local bootstrap mode is not LOCAL.'
    $firstNonce = [string]$first.data.sessionNonce
    Assert-Condition ($firstNonce -match '^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$') 'Local bootstrap session nonce is not a UUIDv4.'
    Assert-Condition (@($first.data.state.savedViews).Count -eq 0) 'First-run Saved views are not empty.'
    Assert-Condition (@($first.data.state.selectedSections).Count -eq 0) 'First-run selected Sections are not empty.'
    Assert-Condition (@($first.data.state.desiredWatches).Count -eq 0) 'First-run desired watches are not empty.'
    Assert-Condition (@($first.data.state.episodeHistory.items).Count -eq 0) 'First-run local history is not empty.'
    Assert-Condition ($null -eq $first.data.state.currentFilters.value) 'First-run current filters are not empty.'
    Assert-Condition ([int]$first.data.state.activeWatchCount -eq 0) 'First-run active watch count is not zero.'

    $serviceStatus = Read-ServiceStatus $run.Origin
    Assert-Condition ([int]$serviceStatus.protocolVersion -eq 1) 'Service Status protocol version is not 1.'
    Assert-Condition ([int]$serviceStatus.data.contractVersion -eq 2) 'Service Status contract version is not 2.'
    $currentWatchableTerm = [string]$serviceStatus.data.termWindow.currentTerm
    Assert-Condition ($currentWatchableTerm -match '^[0179][0-9]{4}$') 'Service Status did not expose a valid current Rutgers term.'

    if ($runBrowserSmoke) {
        Invoke-BrowserSmoke $run.Origin $BrowserSmokeScript $PlaywrightRoot $NodePath (Join-Path $verificationRoot 'browser-temp')
        $postBrowser = Read-Bootstrap $run.Origin
        Assert-Condition ([string]$postBrowser.data.sessionNonce -ceq $firstNonce) 'Browser acceptance changed the local session nonce.'
        Assert-EmptyPersonalState $postBrowser 'Post-browser Reset'
        $first = $postBrowser
    }

    # The Section the fixture publishes. Not an arbitrary marker: the restart
    # lifetime below has to ARM it, and a Section the catalog does not publish
    # can only ever prove that the intent survived.
    $marker = [ordered]@{ term = $currentWatchableTerm; campus = 'NB'; index = '10001' }
    $selectionBody = [ordered]@{
        protocolVersion = 1
        payload = [ordered]@{
            expectedUserStateRevision = [long]$first.data.state.stateRevision
            sections = @($marker)
        }
    } | ConvertTo-Json -Depth 8 -Compress
    $headers = @{
        Origin = $run.Origin.TrimEnd('/')
        'x-bcsp-session' = $firstNonce
    }
    $selectionResponse = Invoke-RestMethod -UseBasicParsing -Method Put `
        -Uri ($run.Origin + 'api/v1/local/selection') -Headers $headers `
        -ContentType 'application/json' -Body $selectionBody -TimeoutSec 10
    Assert-Condition ([int]$selectionResponse.protocolVersion -eq 1) 'Selection update did not return protocol version 1.'

    # Standing watch intent, written the way a page writes it. The authority
    # deliberately does not consult the catalog, so this commits in a
    # catalog-less smoke run -- which is the point: the non-empty restore and
    # reset paths are the ones that can be wrong, and an empty-table
    # rehearsal exercises neither.
    $emptyAuthority = Read-DesiredWatch $run.Origin
    Assert-Condition ([int]$emptyAuthority.protocolVersion -eq 1) 'Desired-watch read did not return protocol version 1.'
    Assert-Condition ([int]$emptyAuthority.data.contractVersion -eq 1) 'Desired-watch read did not return contract version 1.'
    Assert-Condition (@($emptyAuthority.data.entries).Count -eq 0) 'First-run desired-watch authority is not empty.'
    $firstGeneration = [long]$emptyAuthority.data.authorityGeneration
    Assert-Condition ($firstGeneration -ge 1) 'Desired-watch authority generation is not positive.'

    $markerPolicy = [ordered]@{
        notificationMode = 'ONE_SHOT'
        maxAudible = 3
        continuousDuration = [ordered]@{ kind = 'FINITE'; seconds = 600 }
    }
    $committedIntent = Write-DesiredWatch $run.Origin $headers $marker $firstGeneration 0 $markerPolicy
    Assert-Condition ([string]$committedIntent.data.outcome -ceq 'COMMITTED') 'Desired-watch write was not committed.'
    Assert-Condition ($committedIntent.data.replayed -eq $false) 'A first desired-watch write reported itself as a replay.'
    Assert-Condition (@($committedIntent.data.state.entries).Count -eq 1) 'The desired-watch write did not return the state it produced.'

    $firstAuthority = Read-DesiredWatch $run.Origin
    Assert-Condition (@($firstAuthority.data.entries).Count -eq 1) 'Desired-watch intent was not stored.'
    Assert-Condition ($null -ne $firstAuthority.data.entries[0].policy) 'Stored desired-watch intent is a tombstone.'
    $firstBootstrap = Read-Bootstrap $run.Origin
    Assert-Condition (@($firstBootstrap.data.state.desiredWatches).Count -eq 1) 'Bootstrap did not expose the stored desired watch.'

    $databasePath = Join-Path $candidateRoot 'data\rbcsp.sqlite'
    Assert-Condition (Test-Path -LiteralPath $databasePath -PathType Leaf) 'First run did not create data/rbcsp.sqlite.'

    Stop-CandidateGracefully $run $firstNonce
    $run = $null
    $databaseHeader = [System.IO.File]::ReadAllBytes($databasePath)[0..15]
    Assert-Condition ([System.Text.Encoding]::ASCII.GetString($databaseHeader) -ceq "SQLite format 3`0") 'The runtime database does not have the SQLite 3 header.'
    $sidecars = @(Get-ChildItem -LiteralPath (Join-Path $candidateRoot 'data') -File | Where-Object { $_.Name -match '(?i)(-wal|-shm)$' })
    Assert-Condition ($sidecars.Count -eq 0) 'SQLite WAL/SHM sidecars remained after graceful exit.'
    $databaseHashBeforeUpgrade = Get-LowerSha256 $databasePath

    foreach ($name in $expectedFiles) {
        Copy-Item -LiteralPath (Join-Path $upgradeRoot $name) -Destination (Join-Path $candidateRoot $name) -Force
    }
    Assert-Condition ((Get-LowerSha256 $databasePath) -ceq $databaseHashBeforeUpgrade) 'Replacing release files changed the package-local database.'

    # Seeded here, with the candidate stopped: after the file-replacement
    # invariant has been measured on an untouched database, and before the
    # lifetime that has to materialize the stored intent.
    Invoke-FixtureSeeder $candidateRoot $currentWatchableTerm

    $run = Start-Candidate $candidateRoot $outsideTwo 'second' $logRoot -UseLauncher
    $second = Read-Bootstrap $run.Origin
    $secondNonce = [string]$second.data.sessionNonce
    Assert-Condition ($secondNonce -ne $firstNonce) 'Restart reused the previous local session nonce.'
    $selected = @($second.data.state.selectedSections)
    Assert-Condition ($selected.Count -eq 1) 'Restart did not restore exactly one selected Section.'
    Assert-Condition (
        [string]$selected[0].term -ceq $marker.term -and
        [string]$selected[0].campus -ceq $marker.campus -and
        [string]$selected[0].index -ceq $marker.index
    ) 'Restart did not restore the package-local synthetic selection marker.'
    $sqliteFiles = @(Get-ChildItem -LiteralPath $candidateRoot -Recurse -File | Where-Object { $_.Name -match '(?i)\.(db|sqlite|sqlite3)$' })
    Assert-Condition ($sqliteFiles.Count -eq 1 -and $sqliteFiles[0].FullName -eq $databasePath) 'The candidate did not use exactly one package-local database.'

    # The intent survived the restart, under the same authority generation --
    # a restart is not a reset, so nothing a page read before it has become
    # stale. Nothing is materialized, because no page has attached, and the
    # read says so plainly rather than implying a watch is running.
    $secondAuthority = Read-DesiredWatch $run.Origin
    Assert-Condition (@($secondAuthority.data.entries).Count -eq 1) 'Restart did not restore the stored desired watch.'
    $restored = $secondAuthority.data.entries[0]
    Assert-Condition (
        [string]$restored.section.term -ceq $marker.term -and
        [string]$restored.section.campus -ceq $marker.campus -and
        [string]$restored.section.index -ceq $marker.index
    ) 'Restart restored a different desired-watch Section.'
    Assert-Condition ($null -ne $restored.policy) 'Restart turned the stored intent into a tombstone.'
    Assert-Condition ($null -eq $restored.materialized) 'Nothing has attached, so nothing may be reported as materialized.'
    Assert-Condition ([long]$secondAuthority.data.authorityGeneration -eq $firstGeneration) 'A restart moved the desired-watch authority generation.'
    Assert-Condition (@((Read-Bootstrap $run.Origin).data.state.desiredWatches).Count -eq 1) 'Restart bootstrap lost the stored desired watch.'
    Assert-Condition (
        [int](Read-Bootstrap $run.Origin).data.state.activeWatchCount -eq 0
    ) 'Nothing has attached, so the candidate must hold no watch.'

    # A page attaches. THIS is the restore the milestone is about: the
    # candidate reads the stored row and puts a real watch behind it, and the
    # read reports the same generation, revision, epoch and policy the
    # authority holds. Anything less is "the row survived", which is a
    # different and much weaker claim.
    $attachment = Open-WatchSocket $run.Origin $secondNonce
    $materialization = Wait-DesiredWatchMaterialized $run.Origin $marker
    $armed = $materialization.Entry
    $armedState = $materialization.State
    Assert-Condition ($null -ne $armed.policy) 'A materialized entry must still be a watch, not a tombstone.'
    Assert-Condition ($null -eq $armed.failure) "The restored watch reported a failure: $($armed | ConvertTo-Json -Depth 8 -Compress)"
    Assert-Condition ($armed.pendingDisarm -eq $false) 'The restored watch reported itself as stopping.'
    Assert-Condition (
        [long]$armed.materialized.authorityGeneration -eq [long]$armedState.data.authorityGeneration -and
        [long]$armed.materialized.revision -eq [long]$armed.revision -and
        [long]$armed.materialized.materializationEpoch -eq [long]$armed.materializationEpoch
    ) 'The materialized stamp does not match the authority it was armed under.'
    Assert-Condition (
        Test-SamePolicy $armed.materialized.policy $armed.policy
    ) 'The running watch is not running the policy the authority holds.'
    Assert-Condition (
        Test-SamePolicy $armed.policy $markerPolicy
    ) 'The stored intent is not the policy this run wrote.'
    Assert-Condition (
        [string]$armed.materialized.activeWatchId -match '^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$'
    ) 'The running watch is not addressable.'
    Assert-Condition (
        [long]$armedState.data.authorityGeneration -eq $firstGeneration
    ) 'Materializing moved the desired-watch authority generation.'
    Assert-Condition (
        [int](Read-Bootstrap $run.Origin).data.state.activeWatchCount -eq 1
    ) 'The candidate did not report the watch it is really holding.'

    $secondHeaders = @{
        Origin = $run.Origin.TrimEnd('/')
        'x-bcsp-session' = $secondNonce
    }
    $prepareResetBody = [ordered]@{
        protocolVersion = 1
        payload = [ordered]@{
            expectedUserStateRevision = [long]$second.data.state.stateRevision
        }
    } | ConvertTo-Json -Depth 6 -Compress
    $preparedReset = Invoke-RestMethod -UseBasicParsing -Method Post `
        -Uri ($run.Origin + 'api/v1/local/user-data-reset/prepare') -Headers $secondHeaders `
        -ContentType 'application/json' -Body $prepareResetBody -TimeoutSec 10
    Assert-Condition ([int]$preparedReset.protocolVersion -eq 1) 'Full Reset preparation did not return protocol version 1.'
    $confirmationToken = [string]$preparedReset.data.confirmationToken
    Assert-Condition ($confirmationToken -match '^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$') 'Full Reset preparation did not return a UUIDv4 confirmation token.'
    Assert-Condition (
        [long]$preparedReset.data.expectedUserStateRevision -eq [long]$second.data.state.stateRevision
    ) 'Full Reset preparation returned the wrong user-state revision.'
    Assert-Condition ([long]$preparedReset.data.expiresInSeconds -gt 0) 'Full Reset confirmation token is already expired.'

    $confirmResetBody = [ordered]@{
        protocolVersion = 1
        payload = [ordered]@{ confirmationToken = $confirmationToken }
    } | ConvertTo-Json -Depth 6 -Compress
    $confirmedReset = Invoke-RestMethod -UseBasicParsing -Method Post `
        -Uri ($run.Origin + 'api/v1/local/user-data-reset/confirm') -Headers $secondHeaders `
        -ContentType 'application/json' -Body $confirmResetBody -TimeoutSec 10
    Assert-Condition ([int]$confirmedReset.protocolVersion -eq 1) 'Full Reset confirmation did not return protocol version 1.'
    Assert-Condition ([long]$confirmedReset.data.deletedSelectedSections -eq 1) 'Full Reset did not delete the synthetic selected Section.'
    # Presence plus value, not value alone: [long]$null is 0, so a field that
    # exists but is null would slip past the count check. (A field that is
    # absent entirely already throws under Set-StrictMode -Version Latest.)
    # These are the counts migration 10004 introduced, and this is the run
    # that can find them wrong: the table is NOT empty, so a deletion that
    # silently did nothing would report one here.
    Assert-Condition (
        ($null -ne $confirmedReset.data.deletedDesiredWatches) -and
        ([long]$confirmedReset.data.deletedDesiredWatches -eq 1)
    ) 'Full Reset did not delete the stored desired watch.'
    Assert-Condition (
        ($null -ne $confirmedReset.data.deletedDesiredWatchReceipts) -and
        ([long]$confirmedReset.data.deletedDesiredWatchReceipts -eq 1)
    ) 'Full Reset did not delete the desired-watch receipt.'
    $resetAuthority = Read-DesiredWatch $run.Origin
    Assert-Condition (@($resetAuthority.data.entries).Count -eq 0) 'Full Reset left desired-watch rows behind.'
    Assert-Condition (
        [long]$resetAuthority.data.authorityGeneration -gt $firstGeneration
    ) 'Full Reset did not raise the desired-watch authority generation.'
    $resetGeneration = [long]$resetAuthority.data.authorityGeneration
    Assert-Condition (
        [long]$confirmedReset.data.stateRevision -gt [long]$second.data.state.stateRevision
    ) 'Full Reset did not advance the user-state revision.'

    $afterReset = Read-Bootstrap $run.Origin
    Assert-EmptyPersonalState $afterReset 'Post-Reset'
    Assert-Condition (
        [int]$afterReset.data.state.activeWatchCount -eq 0
    ) 'Full Reset emptied the authority while the candidate kept holding a watch.'
    Close-WatchSocket $attachment
    $attachment = $null
    Assert-Condition (Test-Path -LiteralPath $databasePath -PathType Leaf) 'Full Reset deleted the package-local database.'
    $sqliteFilesAfterReset = @(Get-ChildItem -LiteralPath $candidateRoot -Recurse -File | Where-Object { $_.Name -match '(?i)\.(db|sqlite|sqlite3)$' })
    Assert-Condition ($sqliteFilesAfterReset.Count -eq 1 -and $sqliteFilesAfterReset[0].FullName -eq $databasePath) 'Full Reset changed the exactly-one package-local database boundary.'
    Stop-CandidateGracefully $run $secondNonce
    $run = $null

    $run = Start-Candidate $candidateRoot $outsideThree 'third' $logRoot -UseLauncher
    $third = Read-Bootstrap $run.Origin
    $thirdNonce = [string]$third.data.sessionNonce
    Assert-Condition ($thirdNonce -match '^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$') 'Third-launch session nonce is not a UUIDv4.'
    Assert-Condition ($thirdNonce -ne $firstNonce -and $thirdNonce -ne $secondNonce) 'Third launch reused an earlier local session nonce.'
    Assert-EmptyPersonalState $third 'Restart-after-Reset'
    $thirdAuthority = Read-DesiredWatch $run.Origin
    Assert-Condition (@($thirdAuthority.data.entries).Count -eq 0) 'Restart after full Reset restored desired-watch rows.'
    Assert-Condition (
        [long]$thirdAuthority.data.authorityGeneration -eq $resetGeneration
    ) 'Restart after full Reset did not keep the raised authority generation.'
    Assert-Condition (Test-Path -LiteralPath $databasePath -PathType Leaf) 'Restart after full Reset lost the package-local database.'
    $finalSqliteFiles = @(Get-ChildItem -LiteralPath $candidateRoot -Recurse -File | Where-Object { $_.Name -match '(?i)\.(db|sqlite|sqlite3)$' })
    Assert-Condition ($finalSqliteFiles.Count -eq 1 -and $finalSqliteFiles[0].FullName -eq $databasePath) 'Restart after full Reset did not retain exactly one package-local database.'
    Stop-CandidateGracefully $run $thirdNonce
    $run = $null

    # The command line on the candidate as a user leaves it: stopped, with
    # its package-local database in place.
    Assert-CommandLineWithoutInstance $candidateRoot $outsideFour
    Assert-CommandLineInstanceCycle $candidateRoot $outsideFour $currentWatchableTerm

    $archiveHash = Get-LowerSha256 $ArchivePath
    $verificationSucceeded = $true
    [ordered]@{
        status = 'PASS'
        archive = [System.IO.Path]::GetFileName($ArchivePath)
        sha256 = $archiveHash
        files = $expectedFiles.Count
        restarts = 2
        desiredWatchCycle = 'NON_EMPTY_MATERIALIZED'
        materializedSection = "$($marker.term)/$($marker.campus)/$($marker.index)"
        commandLine = 'HEADLESS_START_STOP'
    } | ConvertTo-Json -Compress
}
finally {
    Close-WatchSocket $attachment
    Stop-CandidateAfterFailure $run
    if ($verificationSucceeded -and (Test-Path -LiteralPath $verificationRoot)) {
        $resolved = [System.IO.Path]::GetFullPath($verificationRoot)
        if ($resolved.StartsWith($tempBase + '\', [StringComparison]::OrdinalIgnoreCase) -and
            [System.IO.Path]::GetFileName($resolved).StartsWith('rbcsp-package-verify-', [StringComparison]::Ordinal)) {
            Remove-Item -LiteralPath $resolved -Recurse -Force
        }
    }
}
