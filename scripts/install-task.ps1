param(
    [string]$User = "$env:USERDOMAIN\$env:USERNAME",
    [string]$Exe  = "$env:LOCALAPPDATA\asusmode\asusmode.exe"
)

# Register a logon task that runs the HTTP control server elevated and visible.
# - RunLevel Highest  -> elevated (registry sync works; no UAC prompt at logon)
# - LogonType Interactive + AtLogOn -> runs in the desktop session so the console
#   status window is visible and can be positioned.
$action  = New-ScheduledTaskAction -Execute $Exe -Argument 'serve'
$trigger = New-ScheduledTaskTrigger -AtLogOn
$principal = New-ScheduledTaskPrincipal -UserId $User -LogonType Interactive -RunLevel Highest
$settings = New-ScheduledTaskSettingsSet `
    -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries `
    -RestartCount 3 -RestartInterval (New-TimeSpan -Minutes 1) `
    -MultipleInstances IgnoreNew
$settings.ExecutionTimeLimit = 'PT0S'   # no time limit (run indefinitely)

Register-ScheduledTask -TaskName 'asusmode' -Action $action -Trigger $trigger `
    -Principal $principal -Settings $settings -Force | Out-Null

Write-Output "registered task 'asusmode' for $User -> $Exe serve"
