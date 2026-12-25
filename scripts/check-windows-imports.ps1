<#
.SYNOPSIS
  检查 Windows 可执行文件不依赖 VCRUNTIME140.dll（release 应使用静态 CRT）。

.EXAMPLE
  pwsh -File scripts/check-windows-imports.ps1 target/release/proxyone.exe target/release/proxyone-nmh.exe
#>
param(
    [Parameter(Mandatory = $true, Position = 0, ValueFromRemainingArguments = $true)]
    [string[]]$Paths
)

$ErrorActionPreference = 'Stop'

$pfx86 = [Environment]::GetEnvironmentVariable('ProgramFiles(x86)')
if (-not $pfx86) { throw '无法定位 Program Files (x86)' }
$vswhere = Join-Path $pfx86 'Microsoft Visual Studio\Installer\vswhere.exe'
if (-not (Test-Path $vswhere)) { throw "未找到 vswhere.exe: $vswhere" }

$vsPath = & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
if (-not $vsPath) { throw '未找到带 MSVC C++ 工具链的 Visual Studio / Build Tools' }

$dumpbin = Get-ChildItem -Path (Join-Path $vsPath 'VC\Tools\MSVC\*\bin\Hostx64\x64\dumpbin.exe') -ErrorAction SilentlyContinue |
    Sort-Object FullName -Descending |
    Select-Object -First 1 -ExpandProperty FullName
if (-not $dumpbin) { throw '未找到 dumpbin.exe' }

foreach ($p in $Paths) {
    if (-not (Test-Path $p)) { throw "文件不存在: $p" }
    $deps = (& $dumpbin /nologo /dependents $p 2>&1 | Out-String)
    if ($LASTEXITCODE -ne 0) { throw "dumpbin 失败: $p`n$deps" }
    if ($deps -match 'VCRUNTIME140(?:_1)?\.dll') {
        throw "$p 仍依赖 $($Matches[0])，请确认已启用 -C target-feature=+crt-static"
    }
}

Write-Host "OK: 未发现 VCRUNTIME140 依赖: $($Paths -join ', ')"
