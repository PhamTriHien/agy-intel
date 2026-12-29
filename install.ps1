param(
    [switch]$SkipBuild,
    [string]$PluginDir = "$env:USERPROFILE\.gemini\config\plugins\agy-intel"
)

$ErrorActionPreference = "Stop"
$RepoRoot = Split-Path -Parent $MyInvocation.MyCommand.Path

if (-not $SkipBuild) {
    Push-Location $RepoRoot
    try {
        Write-Host "[1/4] Building release binary..."
        cargo build --release
        if ($LASTEXITCODE -ne 0) {
            throw "cargo build --release failed with exit code $LASTEXITCODE"
        }
    } finally {
        Pop-Location
    }
}

$SrcBin = Join-Path $RepoRoot "target\release\agy-intel.exe"
if (-not (Test-Path $SrcBin)) {
    throw "Release binary not found at $SrcBin"
}

Write-Host "[2/4] Preparing plugin bundle at $PluginDir ..."
$BinDir = Join-Path $PluginDir "bin"
$AssetsDir = Join-Path $PluginDir "assets"
$RulesDir = Join-Path $PluginDir "rules"

foreach ($d in @($PluginDir, $BinDir, $AssetsDir, $RulesDir)) {
    if (-not (Test-Path $d)) {
        New-Item -ItemType Directory -Path $d -Force | Out-Null
    }
}

$DstBin = Join-Path $BinDir "agy-intel.exe"
$Running = Get-Process -Name "agy-intel" -ErrorAction SilentlyContinue | Where-Object {
    try { $_.Path -eq $DstBin } catch { $false }
}
if ($Running) {
    Write-Host "Stopping existing agy-intel MCP worker(s) to update binary in-place..."
    $Running | Stop-Process -Force
    Start-Sleep -Milliseconds 300
}

Copy-Item -Path $SrcBin -Destination $DstBin -Force
Copy-Item -Path (Join-Path $RepoRoot "plugin\plugin.json") -Destination (Join-Path $PluginDir "plugin.json") -Force
Copy-Item -Path (Join-Path $RepoRoot "plugin\assets\logo.svg") -Destination (Join-Path $AssetsDir "logo.svg") -Force
Copy-Item -Path (Join-Path $RepoRoot "plugin\rules\AGENTS.md") -Destination (Join-Path $RulesDir "AGENTS.md") -Force
Copy-Item -Path (Join-Path $RepoRoot "README.md") -Destination (Join-Path $PluginDir "README.md") -Force

$EscapedBin = $DstBin.Replace('\', '\\')
$McpJson = @"
{
  "mcpServers": {
    "intel": {
      "command": "$EscapedBin"
    }
  }
}
"@
$Utf8NoBom = New-Object System.Text.UTF8Encoding($false)
[System.IO.File]::WriteAllText((Join-Path $PluginDir "mcp_config.json"), $McpJson, $Utf8NoBom)

Write-Host "[3/4] Verifying SHA-256 and binary metadata..."
$SrcHash = (Get-FileHash -Path $SrcBin -Algorithm SHA256).Hash
$DstHash = (Get-FileHash -Path $DstBin -Algorithm SHA256).Hash
if ($SrcHash -ne $DstHash) {
    throw "SHA-256 mismatch! src=$SrcHash dst=$DstHash"
}
$DstInfo = Get-Item $DstBin
Write-Host ("  Binary : {0} ({1:N0} bytes, {2})" -f $DstInfo.FullName, $DstInfo.Length, $DstInfo.LastWriteTime)
Write-Host ("  SHA256 : {0}" -f $DstHash)

Write-Host "[4/4] Running self-test (--status)..."
& $DstBin --status
if ($LASTEXITCODE -ne 0) {
    throw "agy-intel --status exited with code $LASTEXITCODE"
}
Write-Host "Install complete."
