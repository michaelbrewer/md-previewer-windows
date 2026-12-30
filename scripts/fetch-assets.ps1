$ErrorActionPreference = "Stop"

$Root = Split-Path -Parent $PSScriptRoot
$AssetsDir = Join-Path $Root "assets"
New-Item -ItemType Directory -Force -Path $AssetsDir | Out-Null

$Assets = @(
    @{
        Name = "mermaid.min.js"
        Url  = "https://cdn.jsdelivr.net/npm/mermaid@11.17.2/dist/mermaid.min.js"
        Sha  = "581ed7d74bd9048d0e3a91363927d72ef22942d7722546b27f7cc29e35390eb8"
    },
    @{
        Name = "highlight.min.js"
        Url  = "https://cdn.jsdelivr.net/gh/highlightjs/cdn-release@11.13.0/build/highlight.min.js"
        Sha  = "06304a5de1d3fa5b5d4029e6036b083d061e9f023f27e1ee9cc03a504fa92aba"
    }
)

foreach ($Asset in $Assets) {
    $Dest = Join-Path $AssetsDir $Asset.Name
    if (Test-Path $Dest) {
        $CurrentSha = (Get-FileHash -Path $Dest -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($CurrentSha -eq $Asset.Sha) {
            continue
        }
    }

    Write-Host "Fetching $($Asset.Name)..."
    $Tmp = "$Dest.tmp.$PID"
    try {
        Invoke-WebRequest -Uri $Asset.Url -OutFile $Tmp -UseBasicParsing
        $ActualSha = (Get-FileHash -Path $Tmp -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($ActualSha -ne $Asset.Sha) {
            throw "SHA-256 mismatch for $($Asset.Name): expected $($Asset.Sha), got $ActualSha"
        }
        Move-Item -Force -Path $Tmp -Destination $Dest
    } finally {
        if (Test-Path $Tmp) {
            Remove-Item -Force -Path $Tmp
        }
    }
}
