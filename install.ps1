# openrouter-mcp installer — Windows (PowerShell)
# Usage: irm https://raw.githubusercontent.com/mohammadraufzahed/openrouter-mcp/main/install.ps1 | iex
#    or: powershell -ExecutionPolicy Bypass -File install.ps1
param(
    [string]$Version = "latest",
    [switch]$NoKey,
    [switch]$NoConfig,
    [switch]$Help
)

$ErrorActionPreference = "Stop"
$Repo       = "mohammadraufzahed/openrouter-mcp"
$BinName    = "openrouter-mcp"
$InstallDir = Join-Path $env:LOCALAPPDATA "Programs\openrouter-mcp"
$EnvFile    = Join-Path $env:USERPROFILE ".config\openrouter-mcp\env.ps1"

function Show-Help {
    @"
openrouter-mcp installer (Windows)

Usage: install.ps1 [-Version <tag>] [-NoKey] [-NoConfig]

Options:
  -Version TAG   Install a specific release tag (default: latest)
  -NoKey         Skip the API key prompt
  -NoConfig      Skip printing the MCP client config
  -Help          Show this help
"@ | Write-Host
    exit 0
}

if ($Help) { Show-Help }

function Die([string]$msg) { Write-Host "error: $msg" -ForegroundColor Red; exit 1 }
function Info([string]$msg) { Write-Host "==> $msg" -ForegroundColor Cyan }

# --- platform ----------------------------------------------------------------
$arch = $env:PROCESSOR_ARCHITECTURE
switch ($arch) {
    "AMD64" { $asset = "openrouter-mcp-windows-x86_64.exe" }
    "ARM64" { Die "no Windows ARM64 build yet; use WSL or cargo install --git" }
    default { Die "unsupported architecture: $arch" }
}

# --- release URL -------------------------------------------------------------
if ($Version -eq "latest") {
    $base = "https://github.com/$Repo/releases/latest/download"
    $tag  = "latest"
} else {
    $base = "https://github.com/$Repo/releases/download/$Version"
    $tag  = $Version
}

$work = Join-Path $env:TEMP ("openrouter-mcp-" + [guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Path $work | Out-Null
try {
    Info "Downloading $asset ($tag)"
    $binPath  = Join-Path $work $asset
    $sumPath  = Join-Path $work "checksums.sha256"
    Invoke-WebRequest -Uri "$base/$asset"         -OutFile $binPath  -UseBasicParsing
    Invoke-WebRequest -Uri "$base/checksums.sha256" -OutFile $sumPath -UseBasicParsing

    $expected = (Get-Content $sumPath | Where-Object { $_ -match "\s$([regex]::Escape($asset))\s*$" }) -split '\s+' | Select-Object -First 1
    if (-not $expected) { Die "no checksum entry for $asset" }
    $actual = (Get-FileHash $binPath -Algorithm SHA256).Hash.ToLower()
    if ($actual -ne $expected.ToLower()) { Die "checksum mismatch for $asset" }
    Info "Checksum verified"

    # --- install ---------------------------------------------------------------
    New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
    $dest = Join-Path $InstallDir "$BinName.exe"
    Copy-Item $binPath $dest -Force
    Info "Installed $dest"

    # user PATH (idempotent)
    $userPath = [Environment]::GetEnvironmentVariable("Path", "User")
    if (($userPath -split ';') -notcontains $InstallDir) {
        $newPath = if ($userPath) { "$userPath;$InstallDir" } else { $InstallDir }
        [Environment]::SetEnvironmentVariable("Path", $newPath, "User")
        Info "Added $InstallDir to your user PATH (restart your terminal to pick it up)"
    }

    # --- API key -----------------------------------------------------------------
    if (-not $NoKey) {
        $key = $env:OPENROUTER_API_KEY
        if (-not $key -and -not [Console]::IsInputRedirected) {
            $secure = Read-Host "OpenRouter API key (sk-or-...)" -AsSecureString
            $key = [Runtime.InteropServices.Marshal]::PtrToStringAuto(
                [Runtime.InteropServices.Marshal]::SecureStringToBSTR($secure))
        }
        if ($key) {
            New-Item -ItemType Directory -Force -Path (Split-Path $EnvFile) | Out-Null
            "`$env:OPENROUTER_API_KEY = '$key'" | Set-Content $EnvFile
            Info "API key saved to $EnvFile"
            Info "Load it in PowerShell: . `"$EnvFile`""
        } else {
            Info "No API key set. Set OPENROUTER_API_KEY or re-run with a key."
        }
    }

    # --- MCP client config ---------------------------------------------------------
    if (-not $NoConfig) {
        @"

Add to your MCP client config (Claude Desktop, Cursor, etc.):

{
  "mcpServers": {
    "openrouter": {
      "command": "$dest",
      "env": { "OPENROUTER_API_KEY": "sk-or-..." }
    }
  }
}
"@ | Write-Host
    }

    Info "Done. $dest --version to verify."
} finally {
    Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue
}
