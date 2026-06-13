# Allow inbound TCP 8787 for asusmode, from WSL2.
# Layer 1: standard Windows Defender Firewall (covers non-Hyper-V path).
$port = 8787
if (-not (Get-NetFirewallRule -DisplayName 'asusmode 8787' -ErrorAction SilentlyContinue)) {
    New-NetFirewallRule -DisplayName 'asusmode 8787' -Direction Inbound -Action Allow `
        -Protocol TCP -LocalPort $port -Profile Any | Out-Null
    Write-Output "created standard firewall rule"
} else {
    Write-Output "standard firewall rule already exists"
}

# Layer 2: WSL Hyper-V firewall (Win11 recent builds). The WSL VM Creator ID is well-known.
$wslVmCreator = '{40E0AC32-46A5-438A-A0B2-2B479E8F2E90}'
try {
    if (Get-Command New-NetFirewallHyperVRule -ErrorAction Stop) {
        if (-not (Get-NetFirewallHyperVRule -Name 'asusmode-wsl-8787' -ErrorAction SilentlyContinue)) {
            New-NetFirewallHyperVRule -Name 'asusmode-wsl-8787' -DisplayName 'asusmode WSL 8787' `
                -Direction Inbound -VMCreatorId $wslVmCreator -Protocol TCP -LocalPorts $port -Action Allow | Out-Null
            Write-Output "created Hyper-V firewall rule"
        } else {
            Write-Output "Hyper-V firewall rule already exists"
        }
    }
} catch {
    Write-Output "Hyper-V firewall cmdlets unavailable or failed: $($_.Exception.Message)"
}
