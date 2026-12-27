<#
.SYNOPSIS
  proxyone Windows x64 安装 / 卸载脚本（仅支持 PowerShell 7+，用户级，无需管理员权限）。

.DESCRIPTION
  - 从 GitHub Releases latest 直链（或显式指定的 ghproxy 类镜像 / 自建镜像）下载
    proxyone.exe、proxyone-nmh.exe、wintun.dll 及各自 .sha256，逐个校验后安装到用户目录；
  - 下载过的文件缓存在 %LOCALAPPDATA%\proxyone\downloads：每次只重新取 .sha256（几十字节），
    缓存文件校验一致就不再下载；安装目录里的文件已是最新时连下载都不需要；
  - 默认仅直连 GitHub，不自动使用第三方镜像；使用 -Mirror / -PreferMirror /
    PROXYONE_GH_PROXY 显式启用镜像；-DownloadBase 指定完整资产基地址；
  - 写入 Chrome Native Messaging Host 注册表项（HKCU，32/64 位 Chrome 共用，无需管理员）；
  - 创建开始菜单快捷方式；
  - 可选写入开机启动项（与桌面端「设置 → 开机启动」写的是同一个 HKCU Run 值）；
  - 默认安装完成后启动 GUI（-NoLaunch 跳过）；
  - 重复运行幂等；只覆盖有变化的文件，并先停止占着这些文件的 proxyone 进程（Windows 不允许覆盖运行中的 exe）。
    开启 TUN 时后台服务以管理员身份运行，普通权限的本脚本结束不了它：脚本会弹出一次 UAC 请求管理员权限
    来结束它（-NoUac 不弹，改为提示并等待你手动结束，最多 120 秒）。之后启动的是普通权限的后台服务，
    需要 TUN 时在界面里重新提权。后台服务下次启动会自愈恢复系统代理快照；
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

.PARAMETER DownloadOnly
  只下载并校验到缓存目录，不停止进程、不安装（可以先下载，稍后再运行安装）。

.PARAMETER NoUac
  检测到以管理员身份运行的后台服务时不请求管理员权限（不弹 UAC），只提示手动结束并等待。

.PARAMETER Uninstall
  卸载：删除安装目录、Chrome Host 注册表项、快捷方式、开机启动项与安装目录记录。

.PARAMETER Purge
  配合 -Uninstall：同时删除用户数据目录 %LOCALAPPDATA%\proxyone（配置库、日志与下载缓存）。

.PARAMETER Help
  显示本帮助。

.EXAMPLE
  pwsh -ExecutionPolicy Bypass -File install.ps1
  pwsh -ExecutionPolicy Bypass -File install.ps1 -InstallDir D:\Tools\proxyone
  pwsh -ExecutionPolicy Bypass -File install.ps1 -DownloadOnly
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
    [switch]$DownloadOnly,
    [switch]$NoUac,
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
# 本次运行是否结束过以管理员身份运行的后台服务；结束时据此提示需要重新提权才能用 TUN
$HadElevated = $false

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

function Get-Sha256File([string]$shaFile) {
    # 读取 CI 生成的 .sha256（格式：<哈希>  文件名），返回小写哈希；读不到或格式异常返回 ''
    if (-not (Test-Path $shaFile)) { return '' }
    $raw = Get-Content -Path $shaFile -Raw -ErrorAction SilentlyContinue
    if (-not $raw) { Warn "sha256 文件为空: $shaFile"; return '' }
    $expected = ($raw.Trim() -split '\s+')[0].ToLowerInvariant()
    if ($expected -notmatch '^[0-9a-f]{64}$') { Warn "sha256 文件格式异常: $shaFile"; return '' }
    return $expected
}

function Get-FileSha256([string]$file) {
    # 文件不存在时返回 ''，方便与期望值直接比较
    if (-not (Test-Path $file -PathType Leaf)) { return '' }
    return (Get-FileHash -Path $file -Algorithm SHA256).Hash.ToLowerInvariant()
}

function Get-AssetSha256([string]$asset) {
    # 取发布件的 .sha256（每个候选源依次尝试，只有几十字节），返回期望的小写哈希；都取不到返回 ''
    foreach ($url in @(Get-AssetCandidates $asset)) {
        $shaOut = Join-Path $CacheDir "$asset.sha256"
        if (-not (Try-Fetch ($url + '.sha256') $shaOut)) { continue }
        $expected = Get-Sha256File $shaOut
        if ($expected) { return $expected }
    }
    return ''
}

function Get-Asset([string]$asset, [string]$expected) {
    # 把一个发布件取进缓存目录：缓存里已有且哈希一致就不再下载。成功返回缓存文件路径，失败返回 ''
    $cached = Join-Path $CacheDir $asset
    $part = Join-Path $CacheDir "$asset.partial"
    if ((Get-FileSha256 $cached) -eq $expected) {
        Log "已下载过 $asset（校验一致，跳过下载）"
        return $cached
    }
    $shaOut = Join-Path $CacheDir "$asset.sha256"
    foreach ($url in @(Get-AssetCandidates $asset)) {
        Log "下载 $asset（$url）"
        # 先下到 .partial，校验通过才放进缓存，中断的下载不会留下看似可用的文件
        if (-not (Try-Fetch $url $part)) { continue }
        if ((Get-FileSha256 $part) -ne $expected) {
            # 对不上时再按同一来源的校验文件核对一次：镜像站可能把两个文件缓存自不同版本
            $sameSource = (Try-Fetch ($url + '.sha256') $shaOut) -and ((Get-Sha256File $shaOut) -eq (Get-FileSha256 $part))
            if (-not $sameSource) {
                Remove-Item $part -Force -ErrorAction SilentlyContinue
                Warn "sha256 校验失败：$asset"
                continue
            }
        }
        try { Move-Item $part $cached -Force }
        catch {
            Remove-Item $part -Force -ErrorAction SilentlyContinue
            Warn "写入缓存失败: $cached（$_）"
            return ''
        }
        return $cached
    }
    return ''
}

function Get-ProcessImagePath($proc) {
    # 提权运行的进程用 Get-Process 读不到 Path；QueryFullProcessImageName 只需要
    # PROCESS_QUERY_LIMITED_INFORMATION，普通权限也能拿到映像路径。
    if ($proc.Path) { return $proc.Path }
    if (-not ('ProxyoneInstall.Native' -as [type])) {
        Add-Type -ErrorAction Stop -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
using System.Text;
namespace ProxyoneInstall {
    public static class Native {
        [DllImport("kernel32.dll", SetLastError = true)]
        static extern IntPtr OpenProcess(uint access, bool inherit, int pid);
        [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
        static extern bool QueryFullProcessImageNameW(IntPtr h, uint flags, StringBuilder name, ref uint size);
        [DllImport("kernel32.dll", SetLastError = true)]
        static extern bool CloseHandle(IntPtr h);
        // PROCESS_QUERY_LIMITED_INFORMATION = 0x1000；打不开进程或查询失败时返回 null
        public static string ImagePath(int pid) {
            IntPtr h = OpenProcess(0x1000, false, pid);
            if (h == IntPtr.Zero) { return null; }
            try {
                var sb = new StringBuilder(1024); uint n = 1024;
                return QueryFullProcessImageNameW(h, 0, sb, ref n) ? sb.ToString(0, (int)n) : null;
            } finally { CloseHandle(h); }
        }
    }
}
'@
    }
    return [ProxyoneInstall.Native]::ImagePath($proc.Id)
}

function Find-InstalledProcesses([string[]]$ReplaceAssets) {
    # 找出占着「将被覆盖的文件」的进程，按本脚本能否结束分成两组：
    #   Stoppable：普通权限，可以直接结束；
    #   Elevated：以管理员身份运行（Get-Process 读不到路径），本脚本结束不了。
    # proxyone.exe 和 TUN 开启时加载的 wintun.dll 由 proxyone 进程占着；proxyone-nmh.exe 由 Chrome
    # 按需拉起的 proxyone-nmh 进程占着。不在覆盖清单里的文件，占着它的进程就不必去动——
    # 例如只补装 proxyone-nmh.exe 时，不该让开着 TUN 的后台服务停下来。
    # 路径实在查不出来的 proxyone 进程按提权处理：宁可多等一次，也不能漏掉占着文件的进程。
    $names = @()
    if ($ReplaceAssets -contains 'proxyone.exe' -or $ReplaceAssets -contains 'wintun.dll') { $names += 'proxyone' }
    if ($ReplaceAssets -contains 'proxyone-nmh.exe') { $names += 'proxyone-nmh' }
    $stoppable = @()
    $elevated = @()
    if ($names.Count -eq 0) { return @{ Stoppable = $stoppable; Elevated = $elevated } }
    $targets = @($Exe, $Nmh)
    foreach ($p in @(Get-Process -Name $names -ErrorAction SilentlyContinue)) {
        $readable = [bool]$p.Path
        $isTarget = $false
        if ($readable) {
            $isTarget = $targets -contains $p.Path
        }
        else {
            try {
                $path = Get-ProcessImagePath $p
                # 查询本身失败（进程正在退出）说明它不占文件，按不属于本目录处理
                $isTarget = [bool]$path -and ($targets -contains $path)
            }
            catch { $isTarget = $true }
        }
        if (-not $isTarget) { $p.Dispose(); continue }
        if ($readable) { $stoppable += $p } else { $elevated += $p }
    }
    return @{ Stoppable = $stoppable; Elevated = $elevated }
}

function Test-ProcessAlive([int]$ProcessId) {
    # 进程已退出但句柄仍被别处持有时 Get-Process 还会列出它，所以以 HasExited 为准；无权查询时按仍在运行处理
    $q = Get-Process -Id $ProcessId -ErrorAction SilentlyContinue
    if (-not $q) { return $false }
    try { return -not $q.HasExited } catch { return $true } finally { $q.Dispose() }
}

function Wait-ElevatedProcesses($elevated, [int]$TimeoutSeconds = 120) {
    # 开启 TUN 时后台服务以管理员身份运行（数据面需要提升令牌）。普通权限的本脚本结束不了它，
    # 而它正占着安装目录里的 proxyone.exe / wintun.dll（v0.5.12 安装实证：只结束了同目录下的
    # 普通进程，复制随即报「正在被另一进程使用」）。所以覆盖文件之前先等它退出：
    # 这是 UAC 被取消或没结束时的兜底——说明情况，等用户用任务管理器结束它，超时即失败。
    $elevated = @($elevated | Where-Object { $_ })
    if ($elevated.Count -eq 0) { return }
    $ids = @($elevated | ForEach-Object { $_.Id })
    $names = ($elevated | ForEach-Object { "$($_.ProcessName)#$($_.Id)" }) -join ', '
    Warn "以下 proxyone 进程以管理员身份运行，本脚本无法结束它们，而它们占着安装目录里的文件: $names"
    Write-Host '    请先结束后台服务：在任务管理器的「详细信息」里结束上面列出的 proxyone.exe'
    Write-Host '    （发布版没有可关闭的窗口，托盘菜单里也没有「停止代理服务」）。'
    Write-Host "    本脚本会等待，最多 $TimeoutSeconds 秒。"
    $deadline = (Get-Date).AddSeconds($TimeoutSeconds)
    while ((Get-Date) -lt $deadline) {
        $left = @($ids | Where-Object { Test-ProcessAlive $_ })
        if ($left.Count -eq 0) { Log '进程已退出，继续'; return }
        Start-Sleep -Seconds 1
    }
    Die "等待 $TimeoutSeconds 秒后仍在运行: $names。请先停止它们，再重新运行本脚本"
}

function Get-ElevatedStopScript([int[]]$ProcessIds) {
    # 提权助手要执行的脚本。发布版 proxyone.exe 是窗口子系统程序，没有控制台窗口可关，Windows 的
    # 托盘菜单也没有「停止代理服务」，所以只能强制结束（与在任务管理器里结束进程相同；后台服务
    # 下次启动会自愈恢复系统代理等状态）。
    return "Stop-Process -Id $($ProcessIds -join ',') -Force -ErrorAction SilentlyContinue"
}

function Stop-ElevatedProcesses($elevated) {
    # 请求管理员权限结束提权运行的进程（UAC 确认一次）。结束了返回 $true；UAC 被取消、提权失败
    # 或进程仍在则返回 $false，由调用方退回到等用户手动结束。
    $ids = @($elevated | ForEach-Object { $_.Id })
    # 脚本用 -EncodedCommand 传给提权的 pwsh，免去引号转义
    $encoded = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes((Get-ElevatedStopScript $ids)))
    Write-Host '    即将请求管理员权限来结束它们：请在弹出的 UAC 窗口里点「是」（取消则按下面的办法手动结束）。'
    try {
        $helperProcess = Start-Process -FilePath (Join-Path $PSHOME 'pwsh.exe') `
            -ArgumentList "-NoProfile -NonInteractive -EncodedCommand $encoded" -Verb RunAs -WindowStyle Hidden -PassThru -ErrorAction Stop
    }
    catch {
        Warn "请求管理员权限失败或被取消：$($_.Exception.Message)"
        return $false
    }
    $null = $helperProcess.WaitForExit(120000)
    $helperProcess.Dispose()
    $deadline = (Get-Date).AddSeconds(15)
    while ((Get-Date) -lt $deadline) {
        $left = @($ids | Where-Object { Test-ProcessAlive $_ })
        if ($left.Count -eq 0) { Log '进程已结束，继续'; return $true }
        Start-Sleep -Milliseconds 500
    }
    return $false
}

function Stop-InstalledProcesses([switch]$Uninstalling, [string[]]$ReplaceAssets = @('proxyone.exe', 'proxyone-nmh.exe', 'wintun.dll')) {
    # 处理提权进程期间，界面可能自动重连并拉起新的后台服务，所以每处理完一轮都重新查一遍；最多 3 轮
    $round = 0
    while ($true) {
        $round++
        $found = Find-InstalledProcesses $ReplaceAssets
        $procs = @($found.Stoppable)
        $elevated = @($found.Elevated)
        if ($procs.Count + $elevated.Count -eq 0) { return }
        $names = (@($procs) + @($elevated) | ForEach-Object { "$($_.ProcessName)#$($_.Id)" }) -join ', '
        if ($round -gt 3) {
            throw 'proxyone 进程不断重新出现（可能有个程序在自动重启它），请先退出 proxyone 后重试'
        }
        if ($round -gt 1) {
            Warn "仍在从安装目录运行，继续停止: $names"
        }
        elseif ($Uninstalling) {
            Warn "以下进程正在从安装目录运行，将被停止（建议先在托盘关闭「系统代理」，若卸载后系统代理仍指向 proxyone，请在 Windows 设置中关闭手动代理）: $names"
        }
        else {
            Warn "以下进程正在从安装目录运行，将被停止（后台服务下次启动会自动恢复系统代理）: $names"
        }

        if ($elevated.Count -gt 0) {
            $script:HadElevated = $true
            # UAC 被取消或没结束时，退回到提示并等用户手动结束；结束后重新查一遍再处理普通进程
            if ($NoUac -or -not (Stop-ElevatedProcesses $elevated)) { Wait-ElevatedProcesses $elevated }
            continue
        }

        foreach ($p in $procs) { Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue }
        $ids = @($procs | ForEach-Object { $_.Id })
        # 读过 Path 的进程对象会一直持有句柄，进程结束后也不释放；这里不再需要它们，立即释放
        foreach ($p in $procs) { $p.Dispose() }
        $deadline = (Get-Date).AddSeconds(5)
        while ((Get-Date) -lt $deadline) {
            $left = @($ids | Where-Object { Test-ProcessAlive $_ })
            if ($left.Count -eq 0) { break }
            Start-Sleep -Milliseconds 200
        }
        $left = @($ids | Where-Object { Test-ProcessAlive $_ })
        if ($left.Count -gt 0) { throw '无法停止正在运行的 proxyone 进程，请先从托盘退出后重试' }
    }
}

function Test-FileInUse($err) {
    # PowerShell 可能把原始错误包在别的异常里，沿 InnerException 一路看下去。
    # ERROR_SHARING_VIOLATION(32) / ERROR_LOCK_VIOLATION(33) / ERROR_USER_MAPPED_FILE(1224)
    for ($e = $err; $e; $e = $e.InnerException) {
        $code = $e.HResult -band 0xFFFF
        if ($code -eq 32 -or $code -eq 33 -or $code -eq 1224) { return $true }
        if ($e.Message -match 'being used by another process|正在使用') { return $true }
    }
    return $false
}

function Copy-AssetToInstall([string]$Source, [string]$Destination) {
    # 文件被占用通常只持续一瞬间（刚结束的进程、杀毒软件扫描等）：遇到占用就稍等重试，最多 10 秒
    for ($i = 0; $i -lt 20; $i++) {
        try { Copy-Item $Source $Destination -Force; return }
        catch {
            if (-not (Test-FileInUse $_.Exception)) { throw }
            Start-Sleep -Milliseconds 500
        }
    }
    Die "无法覆盖 $Destination：文件仍被占用。请确认 proxyone 已完全退出（任务管理器中没有 proxyone.exe）后重新运行本脚本；已下载的文件保存在 $CacheDir，不会重复下载"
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
        Log "已保留用户数据目录（配置库、日志与下载缓存）: $DataDir（加 -Purge 可一并删除）"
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
# 下载过的文件留在缓存目录，按 sha256 判断还能不能用：校验文件每次重新取（只有几十字节），
# 与缓存里的文件一致就跳过下载；发布新版本后哈希对不上，自然重新下载并覆盖。
$CacheDir = if ($DataDir) { Join-Path $DataDir 'downloads' } else { Join-Path ([IO.Path]::GetTempPath()) 'proxyone-install' }
$assets = @('proxyone.exe', 'wintun.dll')
if (-not $NoBrowser) { $assets = @('proxyone.exe', 'proxyone-nmh.exe', 'wintun.dll') }

New-Item -ItemType Directory -Path $CacheDir -Force | Out-Null
$expected = @{}
$failedAsset = ''
foreach ($a in $assets) {
    $expected[$a] = Get-AssetSha256 $a
    if (-not $expected[$a]) { $failedAsset = $a; break }
}
if ($failedAsset) {
    Die "无法下载并校验 $failedAsset（已尝试所有候选源）。网络受限时可设置 HTTPS_PROXY 环境变量，或使用 -Proxy / -Mirror 后重试"
}

# 安装目录里已是最新版本的文件不动它：不下载、不覆盖，也就不必为此停止进程
$stale = @($assets | Where-Object { (Get-FileSha256 (Join-Path $InstallDir $_)) -ne $expected[$_] })
# 外面的 @() 不能省：if 的输出会被展开，空数组会变成 $null、单个元素会变成标量
$toFetch = @(if ($DownloadOnly) { $assets } else { $stale })
if ($toFetch.Count -gt 0 -and $toFetch.Count -lt $assets.Count) {
    foreach ($a in @($assets | Where-Object { $_ -notin $toFetch })) { Log "$a 已是最新（与发布件一致，无需下载）" }
}

if ($toFetch.Count -gt 0) {
    $cachedPath = @{}
    foreach ($a in $toFetch) {
        $cachedPath[$a] = Get-Asset $a $expected[$a]
        if (-not $cachedPath[$a]) { $failedAsset = $a; break }
    }
    # 中断的下载会留下 .partial，下次自然会重下；这里顺手清掉
    Get-ChildItem -Path $CacheDir -Filter '*.partial' -ErrorAction SilentlyContinue |
        Remove-Item -Force -ErrorAction SilentlyContinue
}
if ($failedAsset) {
    Die "无法下载并校验 $failedAsset（已尝试所有候选源）。网络受限时可设置 HTTPS_PROXY 环境变量，或使用 -Proxy / -Mirror 后重试"
}
if ($DownloadOnly) {
    Log "文件已下载并校验到缓存目录（未安装）: $CacheDir"
    exit 0
}

# ---------------------------------------------------------------- 停止进程并安装
if ($stale.Count -eq 0) {
    Log '安装目录中的文件已是最新，跳过覆盖'
}
else {
    # 下载完才停止进程：下载期间代理照常可用，下载失败也不会白白打断正在运行的后台服务
    Stop-InstalledProcesses -ReplaceAssets $stale
    New-Item -ItemType Directory -Path $InstallDir -Force | Out-Null
    foreach ($a in $stale) { Copy-AssetToInstall $cachedPath[$a] (Join-Path $InstallDir $a) }
    Log "已安装: $($stale | ForEach-Object { Join-Path $InstallDir $_ })"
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
if ($HadElevated) {
    Write-Host '提示: 以管理员身份运行的后台服务已被结束，本脚本重新启动的是普通权限的界面与后台服务；'
    Write-Host '      需要 TUN 时，请在「TUN 模式」页点击「以管理员启动后台服务（UAC）」。'
}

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
