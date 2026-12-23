<#
.SYNOPSIS
    Registers (or removes) the scheduled task that backs up Tabburrito sessions.

.DESCRIPTION
    Creates a per-user scheduled task running Backup-TabburritoSessions.ps1
    weekly. Re-logging in to five services is tedious, and on 2026-08-04 the
    entire session folder was destroyed with no backup of any kind.

    The task passes -SkipIfRunning: WebView2 holds its databases open while
    Tabburrito runs, so a backup taken then can be torn. Skipping is the
    correct outcome, and the run exits 0 rather than reporting a weekly
    failure the user would learn to ignore.

    Backups land in %LOCALAPPDATA%\Tabburrito\Backups and the script already
    keeps only the newest complete one, so this will not grow without bound.

    Registered via schtasks + task XML rather than Register-ScheduledTask,
    which fails with "Access is denied" on this machine even for a per-user
    task.

.PARAMETER Day
    Day of week to run. Default Sunday.

.PARAMETER At
    Time of day, HH:mm. Default 13:00.

.PARAMETER Remove
    Unregister the task instead of creating it.

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File .\install\Register-SessionBackup.ps1
#>
[CmdletBinding()]
param(
    [ValidateSet('Monday','Tuesday','Wednesday','Thursday','Friday','Saturday','Sunday')]
    [string]$Day = 'Sunday',
    [ValidatePattern('^([01]\d|2[0-3]):[0-5]\d$')]
    [string]$At = '13:00',
    [switch]$Remove
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$TaskName     = 'Tabburrito Session Backup'
$BackupScript = Join-Path $PSScriptRoot 'Backup-TabburritoSessions.ps1'

if ($Remove) {
    # 2>$null, not 2>&1: schtasks writes "cannot find the file specified" to
    # stderr when the task is already absent, and in PS 5.1 the 2>&1 form turns
    # that into a NativeCommandError which $ErrorActionPreference='Stop' makes
    # terminating - i.e. an idempotent -Remove would crash.
    & schtasks /Query /TN $TaskName 2>$null | Out-Null
    if ($LASTEXITCODE -ne 0) {
        Write-Host "There is no scheduled task '$TaskName'." -ForegroundColor Yellow
        return
    }
    & schtasks /Delete /TN $TaskName /F 2>$null | Out-Null
    if ($LASTEXITCODE -ne 0) { Write-Error "The scheduled task '$TaskName' could not be removed (schtasks exit code $LASTEXITCODE)." }
    Write-Host "Removed scheduled task '$TaskName'." -ForegroundColor Green
    return
}

if (-not (Test-Path -LiteralPath $BackupScript)) {
    Write-Error "Backup script not found: $BackupScript"
}

# A folder or user name may hold &, which has a meaning in XML.
$xmlUser   = [System.Security.SecurityElement]::Escape("$env:USERDOMAIN\$env:USERNAME")
$xmlScript = [System.Security.SecurityElement]::Escape($BackupScript)

$xml = @"
<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>Backs up Tabburrito WebView2 sessions/logins weekly. Skips the run when Tabburrito is open, to avoid a torn snapshot.</Description>
  </RegistrationInfo>
  <Triggers>
    <CalendarTrigger>
      <StartBoundary>2026-01-01T$At`:00</StartBoundary>
      <Enabled>true</Enabled>
      <ScheduleByWeek>
        <DaysOfWeek><$Day /></DaysOfWeek>
        <WeeksInterval>1</WeeksInterval>
      </ScheduleByWeek>
    </CalendarTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <UserId>$xmlUser</UserId>
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>LeastPrivilege</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <StartWhenAvailable>true</StartWhenAvailable>
    <Enabled>true</Enabled>
    <Hidden>false</Hidden>
    <ExecutionTimeLimit>PT1H</ExecutionTimeLimit>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>powershell.exe</Command>
      <Arguments>-NoProfile -NonInteractive -WindowStyle Hidden -ExecutionPolicy Bypass -File "$xmlScript" -SkipIfRunning</Arguments>
    </Exec>
  </Actions>
</Task>
"@

$xmlPath = Join-Path $env:TEMP 'TabburritoSessionBackup.xml'
# Task XML must be UTF-16 to match the declared encoding.
[System.IO.File]::WriteAllText($xmlPath, $xml, [System.Text.Encoding]::Unicode)

try {
    # Relax EAP across the native call only: with 'Stop', a single stderr line
    # becomes a terminating NativeCommandError and the $LASTEXITCODE check
    # below never runs, so the intended error message is unreachable.
    $prevEAP = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        $output = & schtasks /Create /TN $TaskName /XML $xmlPath /F 2>&1
        $schtasksExit = $LASTEXITCODE
    } finally {
        $ErrorActionPreference = $prevEAP
    }
    if ($schtasksExit -ne 0) {
        Write-Error "schtasks failed: $output"
    }
} finally {
    Remove-Item -LiteralPath $xmlPath -Force -ErrorAction SilentlyContinue
}

Write-Host ''
Write-Host "Registered scheduled task '$TaskName'." -ForegroundColor Green
Write-Host "  Runs    : $Day at $At (skipped when Tabburrito is open)"
Write-Host "  Backups : $env:LOCALAPPDATA\Tabburrito\Backups (the newest complete one is kept)"
Write-Host ''
Write-Host 'Back up now with:' -ForegroundColor DarkGray
Write-Host "  powershell -ExecutionPolicy Bypass -File `"$BackupScript`"" -ForegroundColor DarkGray
Write-Host ''
