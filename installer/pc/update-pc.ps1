# Starlight Streams - updates the power agent on the gaming pc to the latest release.
# Runs as the scheduled task "Starlight Power Agent Auto Update": at start and every 5 minutes, and from the
# Update button in Starlight Streams. Only updates when there is a newer release (version.txt is written by the agent).
# -RegisterAutoUpdate only sets up that task (the agent does this when it starts)
param([switch]$RegisterAutoUpdate)
$ErrorActionPreference = "Stop"

$repository = "petrusbering3-ship-it/Starlight-streams"
$dir = Join-Path $env:ProgramFiles "Starlight Power Agent"
$agentTask = "Starlight Power Agent"
$displaysTask = "Starlight Display Info"

if ($RegisterAutoUpdate) {
    $action = New-ScheduledTaskAction -Execute "powershell.exe" -Argument "-NoProfile -ExecutionPolicy Bypass -File `"$(Join-Path $dir "update-pc.ps1")`""
    $trigger = @(
        (New-ScheduledTaskTrigger -AtStartup),
        (New-ScheduledTaskTrigger -Once -At (Get-Date) -RepetitionInterval (New-TimeSpan -Minutes 5))
    )
    $principal = New-ScheduledTaskPrincipal -UserId "SYSTEM" -LogonType ServiceAccount -RunLevel Highest
    $settings = New-ScheduledTaskSettingsSet -StartWhenAvailable -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries
    Register-ScheduledTask -TaskName "Starlight Power Agent Auto Update" -Action $action -Trigger $trigger -Principal $principal -Settings $settings -Force | Out-Null
    exit
}


# Starlight Mic: the microphone end of VB-Audio Virtual Cable ("CABLE Output") is shown as "Starlight Mic".
# Starlight plays the browser's microphone into the cable. Only once: afterwards it's called Starlight Mic.
try {
    $renamed = $false
    $captures = "HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\MMDevices\Audio\Capture"
    Get-ChildItem $captures -ErrorAction SilentlyContinue | ForEach-Object {
        $properties = Join-Path $_.PSPath "Properties"
        $values = Get-ItemProperty $properties -ErrorAction SilentlyContinue
        $interface = $values."{b3f8fa53-0004-438e-9003-51a46e139bfc},6"
        $name = $values."{a45c254e-df1c-4efd-8020-67d146a850e0},2"
        if ($interface -like "*VB-Audio*" -and $name -eq "CABLE Output") {
            Set-ItemProperty $properties -Name "{a45c254e-df1c-4efd-8020-67d146a850e0},2" -Value "Starlight Mic" -ErrorAction Stop
            $renamed = $true
        }
    }
    if ($renamed) {
        Restart-Service audiosrv -Force -ErrorAction SilentlyContinue
    }
} catch {
    # not important enough to stop for (it can be renamed by hand in the sound settings)
}

Start-Transcript -Path (Join-Path $env:TEMP "starlight-update-pc.log") -Force | Out-Null

try {
    [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
    $ProgressPreference = "SilentlyContinue"

    $latest = (Invoke-RestMethod "https://api.github.com/repos/$repository/releases/latest" -UseBasicParsing).tag_name
    $installed = Get-Content (Join-Path $dir "version.txt") -ErrorAction SilentlyContinue
    if (-not $latest -or $latest -eq $installed) {
        Write-Host "Sluk-programmet er allerede opdateret ($installed)."
        Stop-Transcript | Out-Null
        exit
    }
    Write-Host "Ny version: $latest (installeret: $installed)"

    # Download first, so the agent keeps running if the download fails
    $tmp = Join-Path $env:TEMP "starlight-update-pc"
    Remove-Item $tmp -Recurse -Force -ErrorAction SilentlyContinue
    New-Item -ItemType Directory -Path $tmp | Out-Null
    $zip = Join-Path $tmp "pc.zip"
    Invoke-WebRequest "https://github.com/$repository/releases/latest/download/Starlight-Streams-PC.zip" -OutFile $zip -UseBasicParsing
    Expand-Archive $zip -DestinationPath $tmp -Force
    $new = Join-Path $tmp "Starlight-Streams-PC"
    Get-ChildItem $new -Recurse | Unblock-File

    Stop-ScheduledTask -TaskName $agentTask -ErrorAction SilentlyContinue
    Stop-ScheduledTask -TaskName $displaysTask -ErrorAction SilentlyContinue
    Get-Process starlight-power-agent -ErrorAction SilentlyContinue | Stop-Process -Force
    Start-Sleep -Seconds 2

    try {
        Copy-Item (Join-Path $new "starlight-power-agent.exe") $dir -Force
        Copy-Item (Join-Path $new "update-pc.ps1") $dir -Force
        Copy-Item (Join-Path $new "autologon.ps1") $dir -Force
    } finally {
        # Always start the agent again, also when the update failed
        Start-ScheduledTask -TaskName $agentTask -ErrorAction SilentlyContinue
        Start-ScheduledTask -TaskName $displaysTask -ErrorAction SilentlyContinue
        Remove-Item $tmp -Recurse -Force -ErrorAction SilentlyContinue
    }
    Write-Host "Opdateret til $latest."
} catch {
    Write-Host "Opdateringen fejlede: $_"
}

Stop-Transcript | Out-Null
