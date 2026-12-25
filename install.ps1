<#
.SYNOPSIS
  proxyone Windows x64 安装 / 卸载脚本（仅支持 PowerShell 7+，用户级，无需管理员权限）。

.DESCRIPTION
  - 从 GitHub Releases latest 直链（或显式指定的 ghproxy 类镜像 / 自建镜像）下载
    proxyone.exe、proxyone-nmh.exe、wintun.dll 及各自 .sha256，逐个校验后安装到用户目录；
  - 默认仅直连 GitHub，不自动使用第三方镜像；使用 -Mirror / -PreferMirror /
    PROXYONE_GH_PROXY 显式启用镜像；-DownloadBase 指定完整资产基地址；
  - 写入 Chrome Native Messaging Host 注册表项（HKCU，32/64 位 Chrome 共用，无需管理员）；
  - 创建开始菜单快捷方式；
  - 可选写入开机启动项（与桌面端「设置 → 开机启动」写的是同一个 HKCU Run 值）；
  - 默认安装完成后启动 GUI（-NoLaunch 跳过）；
  - 重复运行幂等；安装前会停止从本安装目录运行的 proxyone 进程（Windows 不允许覆盖运行中的 exe），
    后台服务下次启动会自愈恢复系统代理快照；
  - 卸载时可自动读取上次记录的安装目录，也支持 -InstallDir 显式指定。

.PARAMETER InstallDir
  安装目录，默认 %LOCALAPPDATA%\Programs\proxyone。卸载时未指定则读取上次记录的安装目录。

.PARAMETER DownloadBase
  完整资产基地址（测试 / 自建镜像用），例如 https://cdn.example.com/proxyone/。
  与 -Mirror、-PreferMirror 互斥。

.PARAMETER Mirror
  ghproxy 类镜像前缀，例如 https://gh-proxy.org/。指定的镜像优先，失败后回退直连 GitHub。
  与 -DownloadBase、-PreferMirror 互斥。

.PARAMETER Proxy
  显式 HTTP/HTTPS 代理（如 http://127.0.0.1:7890）。未指定时由 PowerShell 7 读取
  HTTPS_PROXY / HTTP_PROXY 环境变量。

.PARAMETER PreferMirror
  显式启用内置公共镜像列表优先尝试（失败后回退直连 GitHub）。默认不使用内置镜像。

.PARAMETER NoMirror
  禁止使用任何第三方镜像；与 -Mirror、-PreferMirror 或 PROXYONE_GH_PROXY 同时使用时报错。

.PARAMETER NoBrowser
  跳过插件支持组件 proxyone-nmh.exe 与 Chrome Host 注册表项。

.PARAMETER Autostart
  同时写入开机启动项（默认不改；桌面端设置页也可随时开关）。

.PARAMETER NoLaunch
  安装完成后不自动启动 GUI。

.PARAMETER Uninstall
  卸载：删除安装目录、Chrome Host 注册表项、快捷方式、开机启动项与安装目录记录。

.PARAMETER Purge
  配合 -Uninstall：同时删除用户数据目录 %LOCALAPPDATA%\proxyone（配置库与日志）。

.PARAMETER Help
  显示本帮助。

.EXAMPLE
  pwsh -ExecutionPolicy Bypass -File install.ps1
  pwsh -ExecutionPolicy Bypass -File install.ps1 -InstallDir D:\Tools\proxyone
  pwsh -ExecutionPolicy Bypass -File install.ps1 -Mirror https://gh-proxy.org/
  pwsh -ExecutionPolicy Bypass -File install.ps1 -Uninstall
  pwsh -ExecutionPolicy Bypass -File install.ps1 -Uninstall -Purge
#>
[CmdletBinding()]
param(
    [string]$InstallDir = '',
    [string]$DownloadBase = '',
    [string]$Mirror = '',
    [string]$Proxy = '',
    [switch]$PreferMirror,
    [switch]$NoMirror,
    [switch]$NoBrowser,
    [switch]$Autostart,
    [switch]$NoLaunch,
    [switch]$Uninstall,
    [switch]$Purge,
    [switch]$Help
)

# 版本门禁放在最前面；在 PowerShell 5.1 下也能解析到这里并给出友好提示。
if ($PSVersionTable.PSVersion.Major -lt 7) {
    Write-Host '错误: 本安装脚本仅支持 PowerShell 7+。请先安装 PowerShell 7，并使用 pwsh 运行本脚本（例如: winget install --id Microsoft.PowerShell --source winget）。' -ForegroundColor Red
    exit 1
}

Set-StrictMode -Version 2.0
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

$Repo = 'zhuchentong/proxy-one'
$GitHubBase = "https://github.com/$Repo/releases/latest/download"
# 仅当显式传入 -PreferMirror 时才会使用；公共 ghproxy 域名可能变化，可按需修改或改用 -Mirror。
# 列表按 2026-12-25 三轮实测下载速度排序（同一 2-6MB 资产分块串行采样）：
# gh-proxy.org 三轮稳定 0.21-0.30 MB/s；gh-proxy.com / ghproxy.net / ghfast.top 已实测失效，勿再加回。
$DefaultMirrors = @(
    'https://gh-proxy.org/',
    'https://gh.acmsz.top/',
    'https://gh.monlor.com/',
    'https://cdn.akaere.online/'
)
$HostName = 'com.zhuchentong.proxyone'
$RegKey = "HKCU:\Software\Google\Chrome\NativeMessagingHosts\$HostName"
$RunKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
$RunValueName = 'proxyone'
$InstallRootKey = 'HKCU:\Software\proxyone'

function Log($msg)  { Write-Host "==> $msg" }
function Warn($msg) { Write-Host "警告: $msg" -ForegroundColor Yellow }
function Die($msg)  { Write-Host "错误: $msg" -ForegroundColor Red; exit 1 }

function Show-Help {
    if (-not $PSCommandPath) {
        Write-Host '请使用 pwsh -File install.ps1 -Help 查看帮助'
        exit 0
    }
    $lines = Get-Content -Path $PSCommandPath
    foreach ($line in $lines) {
        if ($line -match '^#>') { break }
        if ($line -match '^<#') { continue }
        Write-Host ($line -replace '^\.SYNOPSIS', '用法:' -replace '^\s*\.', '')
    }
    exit 0
}

function Get-RecordedInstallDir {
    try {
        $val = Get-ItemPropertyValue -Path $InstallRootKey -Name 'InstallDir' -ErrorAction SilentlyContinue
        if ($val) { return [string]$val }
    } catch { }
    return ''
}

function Get-DownloadUrl([string]$base, [string]$asset) {
    return ($base.TrimEnd('/') + '/' + $asset)
}

function Get-MirrorUrl([string]$prefix, [string]$asset) {
    return ($prefix.TrimEnd('/') + '/' + $GitHubBase + '/' + $asset)
}

function Get-AssetCandidates([string]$asset) {
    $list = @()
    if ($effectiveDownloadBase) {
        $list += (Get-DownloadUrl $effectiveDownloadBase $asset)
        return $list
    }
    if ($effectiveMirror) {
        $list += (Get-MirrorUrl $effectiveMirror $asset)
        $list += (Get-DownloadUrl $GitHubBase $asset)
        return $list
    }
    if ($usePreferMirror) {
        foreach ($m in $DefaultMirrors) {
            $list += (Get-MirrorUrl $m $asset)
        }
        $list += (Get-DownloadUrl $GitHubBase $asset)
        return $list
    }
    $list += (Get-DownloadUrl $GitHubBase $asset)
    return $list
}

function Try-Fetch([string]$url, [string]$out) {
    try {
        $params = @{
            Uri         = $url
            OutFile     = $out
            Headers     = @{ 'User-Agent' = 'proxyone-install' }
            TimeoutSec  = 300
            ErrorAction = 'Stop'
        }
        if ($Proxy) { $params['Proxy'] = $Proxy }
        Invoke-WebRequest @params
        return $true
    } catch {
        Warn "下载失败: $url（$($_.Exception.Message)）"
        if (Test-Path $out) { Remove-Item $out -Force -ErrorAction SilentlyContinue }
        return $false
    }
}

function Test-Sha256([string]$file, [string]$shaFile, [string]$label) {
    if (-not (Test-Path $file) -or -not (Test-Path $shaFile)) { return $false }
    $raw = Get-Content -Path $shaFile -Raw -ErrorAction SilentlyContinue
    if (-not $raw) { Warn "sha256 文件为空: $shaFile"; return $false }
    $expected = ($raw.Trim() -split '\s+')[0].ToLowerInvariant()
    if ($expected -notmatch '^[0-9a-f]{64}$') { Warn "sha256 文件格式异常: $shaFile"; return $false }
    $actual = (Get-FileHash -Path $file -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($actual -ne $expected) { Warn "sha256 校验失败：$label"; return $false }
    return $true
}

function Stop-InstalledProcesses([switch]$Uninstalling) {
    $targets = @($Exe, $Nmh)
    $procs = @(Get-Process -Name 'proxyone', 'proxyone-nmh' -ErrorAction SilentlyContinue |
        Where-Object { $_.Path -and ($targets -contains $_.Path) })
    if ($procs.Count -eq 0) { return }
    $names = ($procs | ForEach-Object { "$($_.ProcessName)#$($_.Id)" }) -join ', '
    if ($Uninstalling) {
        Warn "以下进程正在从安装目录运行，将被停止（建议先在托盘关闭「系统代理」，若卸载后系统代理仍指向 proxyone，请在 Windows 设置中关闭手动代理）: $names"
    }
    else {
        Warn "以下进程正在从安装目录运行，将被停止（后台服务下次启动会自动恢复系统代理）: $names"
    }
    foreach ($p in $procs) { Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue }
    $deadline = (Get-Date).AddSeconds(5)
    while ((Get-Date) -lt $deadline) {
        $left = @(Get-Process -Name 'proxyone', 'proxyone-nmh' -ErrorAction SilentlyContinue |
            Where-Object { $_.Path -and ($targets -contains $_.Path) })
        if ($left.Count -eq 0) { return }
        Start-Sleep -Milliseconds 200
    }
    throw '无法停止正在运行的 proxyone 进程，请先从托盘退出后重试'
}

function Get-RunAutostart {
    try {
        $val = Get-ItemPropertyValue -Path $RunKey -Name $RunValueName -ErrorAction SilentlyContinue
        if ($val) { return [string]$val }
    } catch { }
    return ''
}

function Remove-RunAutostart {
    try {
        $cur = Get-RunAutostart
        if (-not $cur) { return }
        # 只移除指向被卸载目录（或目标已不存在）的启动项；其他安装位置的启动项不动。
        $target = ($cur -replace '^\s*"([^"]+)".*$', '$1').Trim()
        $pointsHere = $cur.IndexOf($InstallDir, [StringComparison]::OrdinalIgnoreCase) -ge 0
        if ($pointsHere -or -not (Test-Path $target)) {
            Remove-ItemProperty -Path $RunKey -Name $RunValueName -ErrorAction Stop
            Log '已移除开机启动项'
        } else {
            Warn "开机启动项指向其他安装位置（$cur），未改动"
        }
    } catch { Warn "移除开机启动项失败: $_" }
}

if ($Help) { Show-Help }

# ---------------------------------------------------------------- 平台检查
if ($env:OS -ne 'Windows_NT') { Die '仅支持 Windows' }
if ([string][Runtime.InteropServices.RuntimeInformation]::OSArchitecture -ne 'X64') { Die '仅支持 x64 Windows' }
if ($Purge -and -not $Uninstall) { Die '-Purge 只能与 -Uninstall 一起使用' }

# ---------------------------------------------------------------- 安装目录
if (-not $InstallDir) {
    if ($Uninstall) {
        $recorded = Get-RecordedInstallDir
        if ($recorded) { $InstallDir = $recorded }
    }
    if (-not $InstallDir) {
        $local = $env:LOCALAPPDATA
        if (-not $local) { Die '无法确定 %LOCALAPPDATA%，请用 -InstallDir 指定安装目录' }
        $InstallDir = Join-Path $local 'Programs\proxyone'
    }
}
$InstallDir = [IO.Path]::GetFullPath($InstallDir)
$Exe = Join-Path $InstallDir 'proxyone.exe'
$Nmh = Join-Path $InstallDir 'proxyone-nmh.exe'
$ManifestPath = Join-Path $InstallDir "$HostName.json"
$ProgramsDir = [Environment]::GetFolderPath('Programs')
$ShortcutPath = if ($ProgramsDir) { Join-Path $ProgramsDir 'proxyone.lnk' } else { '' }
$DataDir = if ($env:LOCALAPPDATA) { Join-Path $env:LOCALAPPDATA 'proxyone' } else { '' }

# ---------------------------------------------------------------- 卸载
if ($Uninstall) {
    Stop-InstalledProcesses -Uninstalling
    Remove-RunAutostart
    if (Test-Path $RegKey) {
        try { Remove-Item -Path $RegKey -Recurse -Force -ErrorAction Stop; Log "已删除 Chrome Host 注册表项: $RegKey" }
        catch { Warn "删除注册表项失败: $_" }
    }
    if ($ShortcutPath -and (Test-Path $ShortcutPath)) { Remove-Item $ShortcutPath -Force -ErrorAction SilentlyContinue; Log "已删除快捷方式: $ShortcutPath" }
    if (Test-Path $InstallDir) { Remove-Item $InstallDir -Recurse -Force -ErrorAction SilentlyContinue; Log "已删除安装目录: $InstallDir" }
    if (Test-Path $InstallRootKey) { Remove-Item -Path $InstallRootKey -Recurse -Force -ErrorAction SilentlyContinue; Log '已删除安装目录记录' }
    if ($Purge) {
        if ($DataDir -and (Test-Path $DataDir)) { Remove-Item $DataDir -Recurse -Force -ErrorAction SilentlyContinue; Log "已删除用户数据目录: $DataDir" }
    } elseif ($DataDir -and (Test-Path $DataDir)) {
        Log "已保留用户数据目录（配置库与日志）: $DataDir（加 -Purge 可一并删除）"
    }
    Log '卸载完成'
    exit 0
}

# ---------------------------------------------------------------- 下载源解析
$envDownloadBase = [string]$env:PROXYONE_DOWNLOAD_BASE
$envGhProxy = [string]$env:PROXYONE_GH_PROXY

$explicitCount = 0
if ($DownloadBase) { $explicitCount++ }
if ($Mirror) { $explicitCount++ }
if ($PreferMirror) { $explicitCount++ }
if ($explicitCount -gt 1) { Die '-DownloadBase、-Mirror、-PreferMirror 只能指定一个' }

if ($NoMirror) {
    if ($Mirror -or $PreferMirror) { Die '-NoMirror 不能与 -Mirror 或 -PreferMirror 同时使用' }
    if (-not $DownloadBase -and -not $envDownloadBase -and $envGhProxy) { Die '已设置 PROXYONE_GH_PROXY，不能与 -NoMirror 同时使用' }
}

$effectiveDownloadBase = ''
$effectiveMirror = ''
$usePreferMirror = $false

if ($DownloadBase) {
    $effectiveDownloadBase = $DownloadBase
} elseif ($Mirror) {
    $effectiveMirror = $Mirror
} elseif ($PreferMirror) {
    $usePreferMirror = $true
} elseif ($envDownloadBase -and $envGhProxy) {
    Die '环境变量 PROXYONE_DOWNLOAD_BASE 与 PROXYONE_GH_PROXY 只能设置一个'
} elseif ($envDownloadBase) {
    $effectiveDownloadBase = $envDownloadBase
} elseif ($envGhProxy) {
    $effectiveMirror = $envGhProxy
}

if ($effectiveDownloadBase -and $effectiveDownloadBase -notmatch '^https?://') {
    Die '-DownloadBase / PROXYONE_DOWNLOAD_BASE 必须以 http:// 或 https:// 开头'
}
if ($effectiveMirror -and $effectiveMirror -notmatch '^https?://') {
    Die '-Mirror / PROXYONE_GH_PROXY 必须以 http:// 或 https:// 开头'
}

# ---------------------------------------------------------------- 下载与校验
$tmp = Join-Path ([IO.Path]::GetTempPath()) ("proxyone-install." + [guid]::NewGuid().ToString('N'))
$failedAsset = ''
New-Item -ItemType Directory -Path $tmp | Out-Null
try {
    $assets = @('proxyone.exe', 'wintun.dll')
    if (-not $NoBrowser) { $assets = @('proxyone.exe', 'proxyone-nmh.exe', 'wintun.dll') }

    foreach ($a in $assets) {
        $candidates = @(Get-AssetCandidates $a)
        $ok = $false
        foreach ($url in $candidates) {
            $assetOut = Join-Path $tmp $a
            $shaOut = Join-Path $tmp "$a.sha256"
            Log "下载 $a（$url）"
            if (-not (Try-Fetch $url $assetOut)) { continue }
            if (-not (Try-Fetch ($url + '.sha256') $shaOut)) {
                Remove-Item $assetOut -Force -ErrorAction SilentlyContinue
                continue
            }
            if (Test-Sha256 $assetOut $shaOut $a) { $ok = $true; break }
            Remove-Item $assetOut, $shaOut -Force -ErrorAction SilentlyContinue
        }
        if (-not $ok) { $failedAsset = $a; break }
    }

    if (-not $failedAsset) {
        Stop-InstalledProcesses
        New-Item -ItemType Directory -Path $InstallDir -Force | Out-Null
        foreach ($a in $assets) {
            Copy-Item (Join-Path $tmp $a) (Join-Path $InstallDir $a) -Force
        }
        Log "已安装: $($assets | ForEach-Object { Join-Path $InstallDir $_ })"
    }
}
finally {
    Remove-Item $tmp -Recurse -Force -ErrorAction SilentlyContinue
}
if ($failedAsset) {
    Die "无法下载并校验 $failedAsset（已尝试所有候选源）。网络受限时可设置 HTTPS_PROXY 环境变量，或使用 -Proxy / -Mirror 后重试"
}

# ---------------------------------------------------------------- 记录安装目录
try {
    New-Item -Path $InstallRootKey -Force | Out-Null
    Set-ItemProperty -Path $InstallRootKey -Name 'InstallDir' -Value $InstallDir
} catch { Warn "记录安装目录失败: $_" }

# ---------------------------------------------------------------- Chrome 插件支持组件
if ($NoBrowser) {
    Log '跳过插件支持组件与 Chrome Host 注册（-NoBrowser）'
}
elseif (-not (Test-Path $Nmh)) {
    Warn "未找到 $Nmh，跳过 Chrome Host 注册"
}
else {
    $manifestJson = ''
    $oldEncoding = $null
    try {
        $oldEncoding = [Console]::OutputEncoding
        [Console]::OutputEncoding = New-Object System.Text.UTF8Encoding($false)
        $manifestJson = (& $Nmh --print-manifest $Nmh 2>$null) -join "`n"
        if ($LASTEXITCODE -ne 0) {
            Warn "生成 Chrome Host 清单失败（proxyone-nmh --print-manifest 退出码 $LASTEXITCODE）"
            $manifestJson = ''
        }
    }
    catch {
        Warn "生成 Chrome Host 清单失败: $_"
        $manifestJson = ''
    }
    finally {
        if ($oldEncoding) {
            try { [Console]::OutputEncoding = $oldEncoding } catch { }
        }
    }
    if ($manifestJson) {
        try {
            $null = $manifestJson | ConvertFrom-Json
            [IO.File]::WriteAllText($ManifestPath, $manifestJson, (New-Object System.Text.UTF8Encoding($false)))
            New-Item -Path $RegKey -Force | Out-Null
            Set-ItemProperty -Path $RegKey -Name '(default)' -Value $ManifestPath
            Log "已写入 Chrome Host 注册表项: $RegKey -> $ManifestPath"
        }
        catch { Warn "写入 Chrome Host 清单或注册表失败: $_（桌面端本身已正常安装，可修复后重新运行 install.ps1 重试）" }
    }
}

# ---------------------------------------------------------------- 快捷方式
if ($ShortcutPath) {
    try {
        $shell = New-Object -ComObject WScript.Shell
        $lnk = $shell.CreateShortcut($ShortcutPath)
        $lnk.TargetPath = $Exe
        $lnk.WorkingDirectory = $InstallDir
        $lnk.Description = 'proxyone · 代理故障切换网关'
        $lnk.Save()
        Log "已创建开始菜单快捷方式: $ShortcutPath"
    }
    catch { Warn "创建快捷方式失败: $_" }
}

# ---------------------------------------------------------------- 开机启动（可选）
if ($Autostart) {
    try {
        New-Item -Path $RunKey -Force | Out-Null
        Set-ItemProperty -Path $RunKey -Name $RunValueName -Value "`"$Exe`" --minimized"
        Log '已写入开机启动项（HKCU Run，登录后最小化启动到托盘）'
    }
    catch { Warn "写入开机启动项失败: $_" }
}
else {
    $cur = Get-RunAutostart
    if ($cur -and $cur -notlike "*$InstallDir*") {
        Warn "检测到开机启动项指向旧路径: $cur；将在桌面端重新开启「开机启动」时自动更新"
    }
}

# ---------------------------------------------------------------- 完成
Log "安装完成: $Exe"
Write-Host "启动界面: $Exe（GUI；首次启动会自动拉起每用户后台服务 proxyone.exe --daemon）"
Write-Host "后台服务: 由 GUI 自动启动/重连；退出 GUI 不影响后台代理"
if (-not $NoBrowser) { Write-Host "插件支持组件: $Nmh（Chrome 扩展需桌面端 v0.4.0 及以上）" }
Write-Host "卸载: pwsh -ExecutionPolicy Bypass -File install.ps1 -Uninstall [-Purge]"

if ($NoLaunch) {
    Log '已跳过启动 GUI（-NoLaunch）'
}
else {
    try {
        Start-Process -FilePath $Exe | Out-Null
        Log "已启动 GUI: $Exe"
    }
    catch { Warn "启动 GUI 失败: $_（可手动从开始菜单启动 proxyone）" }
}
