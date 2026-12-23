# Tests of functions cut out of the PowerShell scripts. Nothing real is touched:
# every command that would change files, the registry or tasks is a recorder.
# Usage: powershell -NoProfile -ExecutionPolicy Bypass -File tests\scripts.test.ps1
param([string]$Root = (Split-Path -Parent $PSScriptRoot))
Set-StrictMode -Version 2
$script:failed = 0
function Check($name, $cond) {
    if ($cond) { "PASS $name" } else { "FAIL $name"; $script:failed++ }
}
function Get-Ast($file) {
    $t = $null; $e = $null
    $ast = [System.Management.Automation.Language.Parser]::ParseFile((Join-Path $Root $file), [ref]$t, [ref]$e)
    Check "$file parses" (@($e).Count -eq 0) | Out-Host
    $ast
}
function Get-FunctionText($ast, $name) {
    $f = $ast.Find({ param($n) $n -is [System.Management.Automation.Language.FunctionDefinitionAst] -and $n.Name -eq $name }, $true)
    if ($f) { $f.Extent.Text } else { '' }
}

# --- SmartTimeout: idle time
$ast = Get-Ast 'power\SmartTimeout.ps1'
$text = Get-FunctionText $ast 'ConvertTo-IdleSeconds'
Check 'idle time function exists' ($text -ne '')
if ($text) {
    . ([scriptblock]::Create($text))
    $turn = [uint64]4294967296
    Check '45 s idle after a fresh start' ((ConvertTo-IdleSeconds -TickNow 100000 -LastInputTick 55000) -eq 45)
    Check '45 s idle after 60 days' ((ConvertTo-IdleSeconds -TickNow ($turn + 100000) -LastInputTick 55000) -eq 45)
    Check '45 s idle across the turn of the counter' ((ConvertTo-IdleSeconds -TickNow ($turn + 5000) -LastInputTick 4294927296) -eq 45)
    Check 'input between the two readings is no idle time' ((ConvertTo-IdleSeconds -TickNow 100000 -LastInputTick 100015) -eq 0)
    Check 'the third turn' ((ConvertTo-IdleSeconds -TickNow ($turn * 3 + 60000) -LastInputTick 0) -eq 60)
}
# The line of the main loop itself, with a stand-in for the reading: 90 s are 1.5 minutes.
$line = $ast.Find({ param($n) $n -is [System.Management.Automation.Language.AssignmentStatementAst] -and $n.Left.Extent.Text -eq '$userIdleMinutes' }, $true)
function Get-UserIdleSeconds { 90 }
. ([scriptblock]::Create($line.Extent.Text))
Check "90 seconds count as 1.5 minutes (got $userIdleMinutes)" ($userIdleMinutes -eq 1.5)
Remove-Item Function:\Get-UserIdleSeconds

# --- No script recreates an existing policy key
foreach ($file in 'power\Fix-ClaudeDesktopUpdateLock.ps1', 'power\Disable-ClaudeCowork.ps1') {
    $ast = Get-Ast $file
    $calls = @($ast.FindAll({ param($n) $n -is [System.Management.Automation.Language.CommandAst] -and $n.GetCommandName() -eq 'New-Item' -and $n.Extent.Text -match 'PolicyPath' }, $true))
    $unguarded = @($calls | Where-Object {
        $p = $_.Parent
        while ($p -and -not ($p -is [System.Management.Automation.Language.IfStatementAst] -and $p.Clauses[0].Item1.Extent.Text -match '-not \(Test-Path')) { $p = $p.Parent }
        -not $p
    })
    Check "$file creates a policy key only when it is missing" ($calls.Count -gt 0 -and $unguarded.Count -eq 0)
}

# --- Session backup: what counts as login data, and the order of a restore
$ast = Get-Ast 'install\Backup-TabburritoSessions.ps1'
$table = $ast.Find({ param($n) $n -is [System.Management.Automation.Language.AssignmentStatementAst] -and $n.Left.Extent.Text -eq '$RequiredLoginFiles' }, $true)
$names = 'Get-MissingLoginFiles', 'Test-IsLockFile', 'Restore-SessionArchive'
$texts = @($names | ForEach-Object { Get-FunctionText $ast $_ })
Check 'backup functions exist' ($table -and -not ($texts -contains ''))
if ($table -and -not ($texts -contains '')) {
    . ([scriptblock]::Create($table.Extent.Text))
    foreach ($t in $texts) { . ([scriptblock]::Create($t)) }
    $main = 'main\EBWebView\Default\Network\Cookies', 'main\EBWebView\Default\Login Data', 'main\EBWebView\Default\IndexedDB\https_web.whatsapp.com_0.indexeddb.leveldb\CURRENT'
    Check 'a full set is complete' (@(Get-MissingLoginFiles -RelativePaths $main).Count -eq 0)
    $shell = @($main | ForEach-Object { $_ -replace '^main', 'shell' }) + 'main\EBWebView\Snapshots\150\Default\Login Data' + 'main\EBWebView\Default\Cookies-journal'
    Check 'the files of the button profile do not count' (@(Get-MissingLoginFiles -RelativePaths $shell).Count -eq 3)
    Check 'an empty archive misses all' (@(Get-MissingLoginFiles -RelativePaths @()).Count -eq 3)
    Check 'lock files may be missing' ((Test-IsLockFile 'main\EBWebView\lockfile') -and (Test-IsLockFile 'main\EBWebView\Default\IndexedDB\x\LOCK') -and -not (Test-IsLockFile $main[0]))

    $script:did = New-Object System.Collections.Generic.List[string]
    $script:unpackFails = $false; $script:content = $main; $script:swapFails = $false
    function New-Item { $script:did.Add('new') }
    function Expand-Archive { if ($script:unpackFails) { throw 'damaged' }; $script:did.Add('unpack') }
    function Get-ChildItem { $script:content | ForEach-Object { [pscustomobject]@{ FullName = "Z:\data.incoming-1\$_" } } }
    function Test-Path { $true }
    function Move-Item { param($LiteralPath, $Destination)
        if ($script:swapFails -and $LiteralPath -like '*incoming*') { throw 'in use' }
        $script:did.Add("$LiteralPath -> $Destination") }
    $aside = Restore-SessionArchive -ArchivePath 'Z:\b.zip' -TargetDir 'Z:\data' -Stamp '1'
    Check 'a good archive: unpack, set aside, swap' (($script:did -join '; ') -eq 'new; unpack; Z:\data -> Z:\data.replaced-1; Z:\data.incoming-1 -> Z:\data' -and $aside -eq 'Z:\data.replaced-1')
    $script:did.Clear(); $script:unpackFails = $true; $msg = ''
    try { Restore-SessionArchive -ArchivePath 'Z:\b.zip' -TargetDir 'Z:\data' -Stamp '1' } catch { $msg = "$_" }
    Check 'a damaged archive leaves the sessions in place' ($msg -match 'not touched' -and ($script:did -join ';') -eq 'new')
    $script:did.Clear(); $script:unpackFails = $false; $script:content = $shell; $msg = ''
    try { Restore-SessionArchive -ArchivePath 'Z:\b.zip' -TargetDir 'Z:\data' -Stamp '1' } catch { $msg = "$_" }
    Check 'an archive without logins leaves the sessions in place' ($msg -match 'no login data' -and ($script:did -join ';') -eq 'new;unpack')
    $script:did.Clear(); $script:content = $main; $script:swapFails = $true; $msg = ''
    try { Restore-SessionArchive -ArchivePath 'Z:\b.zip' -TargetDir 'Z:\data' -Stamp '1' } catch { $msg = "$_" }
    Check 'a failed swap puts the sessions back' ($msg -match 'in use' -and $script:did[$script:did.Count - 1] -eq 'Z:\data.replaced-1 -> Z:\data')
    foreach ($f in 'New-Item', 'Expand-Archive', 'Get-ChildItem', 'Test-Path', 'Move-Item') { Remove-Item "Function:\$f" }
}

# --- Weekly task: accepted times
$ast = Get-Ast 'install\Register-SessionBackup.ps1'
$at = $ast.ParamBlock.Parameters | Where-Object { $_.Name.Extent.Text -eq '$At' }
$pattern = ($at.Attributes | Where-Object { $_.TypeName.Name -eq 'ValidatePattern' }).PositionalArguments[0].Value
Check 'times of day' (('00:00' -match $pattern) -and ('23:59' -match $pattern) -and ('13:00' -match $pattern) -and ('24:00' -notmatch $pattern) -and ('99:99' -notmatch $pattern) -and ('12:60' -notmatch $pattern))

if ($script:failed) { "$($script:failed) failed"; exit 1 }
'all passed'
