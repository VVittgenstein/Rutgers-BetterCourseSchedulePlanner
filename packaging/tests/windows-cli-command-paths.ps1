# Exercise the offline package verifier with the CLI's checked-in describe response.
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$repo = (Resolve-Path (Join-Path $PSScriptRoot '../..')).Path
$verify = Join-Path $repo 'packaging/windows/verify.ps1'
$tokens = $null
$errors = $null
$ast = [System.Management.Automation.Language.Parser]::ParseFile($verify, [ref]$tokens, [ref]$errors)
if ($errors.Count) { throw $errors[0] }
foreach ($name in @('Assert-Condition', 'Read-CommandLineSuccess', 'Assert-CommandLineWithoutInstance')) {
    $fn = $ast.Find({ param($n) $n -is [System.Management.Automation.Language.FunctionDefinitionAst] -and $n.Name -ceq $name }, $false)
    . ([scriptblock]::Create($fn.Extent.Text))
}
$golden = (Get-Content -Raw -Encoding UTF8 -LiteralPath (Join-Path $repo 'crates/bcsp-local-runtime/tests/golden/cli/describe.json') | ConvertFrom-Json).data
$releaseInputs = @{ releaseVersion = $golden.release }
function Invoke-CandidateCommandLine($candidate, $working, $command) {
    $data = if ($command -ceq 'version') { @{ release = $golden.release } } else { @{ commands = $commands } }
    $json = @{ cliContract = 1; ok = $true; command = $command; data = $data } | ConvertTo-Json -Depth 30 -Compress
    return @{ Arguments = $command; ExitCode = 0; Stderr = ''; Stdout = $json + [char]10 }
}
function Test-Description($commands, [bool]$accepted) {
    $passed = $true
    try { Assert-CommandLineWithoutInstance $PSScriptRoot $PSScriptRoot }
    catch { if ($accepted -or $_.Exception.Message -notmatch 'command path') { throw }; $passed = $false }
    if ($passed -ne $accepted) { throw 'Wrong verdict for candidate command set.' }
}
$pathsOnly = @($golden.commands | ForEach-Object { @{ path = $_.path } })
Test-Description $pathsOnly $true
$reordered = @($pathsOnly)
[array]::Reverse($reordered)
Test-Description $reordered $true
foreach ($replacement in @('version', 'unknown path', 'Watch Resume')) {
    $changed = @($pathsOnly | ForEach-Object {
        if ($_.path -ceq 'watch resume') { @{ path = $replacement } } else { $_ }
    })
    Test-Description $changed $false
}
Test-Description @($pathsOnly | Where-Object { $_.path -cne 'watch resume' }) $false
Test-Description (@($pathsOnly) + @{ path = 'extra command' }) $false
foreach ($malformed in @(
    @{ path = @('watch', 'resume') }, @{ path = @('watch resume') }, @{ path = 42 },
    @{ Path = 'watch resume' }, @{}, @{ path = $null }
)) {
    $changed = @($pathsOnly | ForEach-Object {
        if ($_.path -ceq 'watch resume') { $malformed } else { $_ }
    })
    Test-Description $changed $false
}
Write-Host 'Windows CLI path contract: 13 cases passed'
