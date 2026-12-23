# Chrome Web Store 发布材料与流程

本文档提供 ProxyOne Chrome 插件 v0.5.1 首次提交 Chrome Web Store 所需的文案、隐私声明、审核说明与操作步骤。

## 1. 发布产物

- 扩展包：`extension/.output/proxyone-extension-0.5.1-chrome.zip`
- GitHub Release 资产：`proxyone-chrome-extension-0.5.1.zip`（与本地 zip 内容相同）
- 扩展版本：`0.5.1`
- 扩展 ID：`hjdlajoblilabnkgmlfhddnnifnkknfa`
- Manifest：Manifest V3
- 权限：`nativeMessaging`、`activeTab`
- 商店素材：
  - 图标：`extension/store-assets/icon-128.png`（128×128）
  - 截图 1：`extension/store-assets/screenshot-1280x800.png`（1280×800，规则页）
  - 截图 2：`extension/store-assets/screenshot-settings-1280x800.png`（1280×800，设置页 / 自动分流）

## 2. Store listing（商店详情）

### 名称

```text
ProxyOne
```

### 简短说明（不超过 132 字符）

```text
查看并编辑本机 ProxyOne 代理规则、运行状态与自动分流；仅与本机桌面端通信，不收集或上传数据。
```

### 详细说明

```text
ProxyOne 是 ProxyOne 桌面端的 Chrome 控制面板，用于在浏览器中快速查看本机代理状态、管理转发规则并切换当前站点的线路。插件通过 Chrome 原生消息与本机已安装的 proxyone-nmh 通信，所有数据仅在本机处理，不访问网页内容、不收集或上传用户数据。

主要功能：
- 当前站点：点击工具栏图标时自动读取当前标签页域名，显示命中的转发规则、实际执行线路与命中来源（手动规则、gfwlist、GeoSite、GeoIP 等）；支持一键切换「直连 / 代理 / CF 优选」。
- 转发规则管理：在弹窗或完整控制面板中添加、编辑、删除、启停、排序和测试规则，支持上游、CF 策略、候选 IP 与探活路径。
- 自动分流：可在「设置」中启用 gfwlist + GeoData 自动分流（手动规则优先；gfwlist 例外优先直连；GeoSite CN / GeoIP CN 直连，其余走代理），并查看数据加载状态与更新时间。
- 运行状态与日志：查看后台服务版本、监听地址、引擎阶段、系统代理与 TUN 状态、上游健康与延迟，执行启动/停止引擎、测试全部上游、清空日志等操作。
- 四标签面板：状态 / 规则 / 日志 / 设置分区展示，支持深浅色主题；完整控制面板提供规则筛选、查询与设置管理。

使用前提：
- 需要 Linux 或 Windows 桌面端 ProxyOne v0.4.0 及以上，并安装插件支持组件 proxyone-nmh（由 install.sh / install.ps1 注册本机消息宿主）。
- 自动分流需要桌面端与支持组件 v0.5.0 及以上。
- 未安装桌面端或支持组件时，插件会显示明确的安装引导或未连接状态，不会影响浏览器正常使用。

权限说明：
- nativeMessaging：与本机 ProxyOne 后台服务通信。
- activeTab：仅在点击插件图标时读取当前标签页域名，用于查询规则。

插件不控制浏览器代理、不申请 tabs / history / proxy 或全站访问权限，不含远程代码。
```

### 其他商店信息

- 类别：`Productivity`（生产力工具）
- 语言：中文（简体）
- 首页 URL：`https://github.com/zhuchentong/proxy-one`
- 支持 URL：`https://github.com/zhuchentong/proxy-one/issues`
- 隐私政策 URL：`https://github.com/zhuchentong/proxy-one/blob/main/docs/privacy-policy.md`
- 内容分级：无成熟内容
- 分发：免费、公开、所有地区（可按需要收窄地区）
- 官方 URL：如账号已验证 GitHub 站点可填写 `https://github.com/zhuchentong/proxy-one`，否则留空

## 3. Privacy practices（隐私权做法）

### 单一用途说明（Single purpose）

```text
ProxyOne 扩展的单一用途是作为本机 ProxyOne 代理桌面端的浏览器控制面板：通过 Chrome 本机消息与本机已安装的 proxyone-nmh 通信，查看代理运行状态与日志、管理本机转发规则、执行用户主动发起的代理开关操作，并可在设置中配置本机自动分流。扩展不控制浏览器代理，不修改网页内容。
```

### 权限用途说明（Permission justification）

`nativeMessaging`：

```text
与本机安装的 ProxyOne 插件支持组件 proxyone-nmh（本机消息宿主 com.zhuchentong.proxyone）通信，用于读取本机代理状态、日志与规则，以及执行用户在面板中主动点击的开关、测试和规则编辑操作。通信仅发生在本机，不连接远程服务器，不下载或执行远程代码。
```

`activeTab`：

```text
仅在用户点击扩展工具栏图标打开面板时，临时读取当前标签页的域名（不读取路径、查询参数、页面内容或 Cookie），用于查询该域名命中的转发规则并预填规则表单；读取失败或非 http(s) 页面时回退为手动输入。不申请 tabs、history、proxy 或主机权限。
```

### 远程代码

选择：

```text
No, I am not using remote code
```

所有脚本与资源均打包在扩展 zip 内，没有远程脚本、`eval` 或动态加载代码。

### 数据使用（Data usage）

- 数据收集类别：不勾选任何类别；如果后台提供「I do not collect any user data」选项，勾选该项。
- 说明依据：扩展不向开发者或第三方服务器收集、上传或共享任何数据。用户点击图标时读取的当前标签页域名仅通过本机消息发送给本机 ProxyOne 后台服务，用于规则查询，不保存、不上传、不用于广告或无关用途。该本机处理行为已在隐私政策中披露。
- 有限使用认证：按后台要求勾选全部适用认证项（不出售数据、不用于与单一用途无关的目的、不用于信用评估等）。

### 隐私政策

```text
https://github.com/zhuchentong/proxy-one/blob/main/docs/privacy-policy.md
```

确认该页面可公开访问，并已包含 `Chrome Web Store 有限使用声明` 一节。

## 4. Test instructions（审核测试说明）

无需测试账号或登录。扩展没有后台服务器，依赖用户本机安装的 ProxyOne 桌面端与原生消息宿主。

```text
ProxyOne 扩展是本机 ProxyOne 代理桌面端的控制面板，依赖用户本机安装的 proxyone-nmh 原生消息宿主。无需登录账号或测试凭据。

1. 仅验证界面（无需安装桌面端）：
安装扩展后点击工具栏中的 ProxyOne 图标，可看到状态 / 规则 / 日志 / 设置四个标签。未检测到本机宿主或后台服务时，界面会显示安装引导或未连接提示，这是预期状态。规则页仍可手动输入域名；设置页显示连接设置。

2. 完整功能验证（Linux 或 Windows）：
从 https://github.com/zhuchentong/proxy-one/releases/latest 下载对应平台的 ProxyOne 桌面端，并运行 install.sh（Linux）或 install.ps1（Windows）。安装脚本会安装桌面端与原生消息宿主 proxyone-nmh，并注册 Chrome Host 清单（Linux：~/.config/google-chrome/NativeMessagingHosts/com.zhuchentong.proxyone.json；Windows：HKCU\Software\Google\Chrome\NativeMessagingHosts\com.zhuchentong.proxyone）。
启动 ProxyOne 后台服务后重新打开扩展，状态页应显示运行状态、监听地址与上游健康状态。打开「设置」标签，确认「启用自动分流」处于开启状态且 gfwlist / GeoSite / GeoIP 显示已加载（如未加载可点击「立即更新数据」；需要桌面端 v0.5.0+）。随后在「规则」标签查询 www.google.com（命中来源 gfwlist，代理）与 www.baidu.com（命中来源 GeoSite CN，直连），可看到对应来源与快捷按钮选中态。

扩展只通过 Chrome 原生消息与本机程序通信，不访问网页内容、不向远程服务器发送数据，也不含远程代码。
```

## 5. 图形素材

| 素材 | 文件 | 规格 |
| --- | --- | --- |
| 商店图标 | `extension/store-assets/icon-128.png` | 128×128 PNG |
| 截图 1（规则页） | `extension/store-assets/screenshot-1280x800.png` | 1280×800 PNG |
| 截图 2（设置页） | `extension/store-assets/screenshot-settings-1280x800.png` | 1280×800 PNG |

截图基于当前 v0.5.1 构建的真实弹窗界面生成，已移除旧版 v0.4.0 截图。

## 6. 提交前检查清单

- [ ] `extension/package.json` 与 `Cargo.toml` 版本一致（当前 `0.5.1`）
- [ ] 已执行 `pnpm compile`、`pnpm test`、`pnpm build`、`pnpm zip` 且全部通过
- [ ] 上传 zip 内的 `manifest.json` 版本为 `0.5.1`，扩展 ID 为 `hjdlajoblilabnkgmlfhddnnifnkknfa`
- [ ] 开发者后台 Package 页的公钥与 `extension/wxt.config.ts` 中 `EXTENSION_PUBLIC_KEY` 一致
- [ ] 隐私政策 URL 可在未登录浏览器中打开
- [ ] 商店图标与两张截图已上传
- [ ] Store listing、Privacy practices、Distribution、Test instructions 均已填写
- [ ] 权限用途说明与隐私政策、实际行为一致

## 7. 发布流程

### 7.1 首次发布（已有开发者账号与草稿条目）

1. 打开 Chrome Web Store Developer Dashboard：<https://chrome.google.com/webstore/devconsole>，登录已注册的开发者账号。
2. 如果后台已有使用同一扩展 ID 的草稿条目，直接打开该条目；如果没有，点击 **Add new item**，上传 `extension/.output/proxyone-extension-0.5.1-chrome.zip`。上传后核对 Package 页显示版本 `0.5.1`、扩展 ID 与 `extension/wxt.config.ts` 中公钥一致。
3. 打开 **Store listing** 标签，粘贴本文档第 2 节的名称、简短说明、详细说明；选择类别与语言；填写首页、支持与隐私政策 URL；上传图标和两张截图。
4. 打开 **Privacy practices** 标签，粘贴第 3 节的单一用途、`nativeMessaging` 与 `activeTab` 权限说明；远程代码选择「No」；数据使用按第 3 节填写；保存。
5. 打开 **Distribution** 标签，确认可见性、免费/付费与地区设置（建议公开、免费、所有地区）。
6. 打开 **Test instructions** 标签，粘贴第 4 节审核测试说明（若后台显示为可选字段，也建议填写）。
7. 返回条目概览，检查所有必填项完成且无红色提示；点击 **Submit for review**。
8. 在确认对话框中确认提交。可选择审核通过后自动发布，或选择暂缓发布（Defer publish，审核通过后 30 天内手动发布）；准备立即上架时保持自动发布即可。
9. 等待审核结果邮件，或在后台查看状态。审核通过后商店页面会显示扩展；首次发布后核对商店链接、扩展 ID 与安装后的界面。
10. 上架后更新 `README.md` / `README.en.md` 中的「Chrome 应用商店」说明，填入商店链接（当前文档仍写「上架后可直接搜索」）。

### 7.2 后续版本更新

1. 修改 `Cargo.toml` workspace 版本与 `extension/package.json` 版本，保持二者一致。
2. 在 `extension/` 下执行 `pnpm compile && pnpm test && pnpm build && pnpm zip`，确认产物版本递增。
3. 打开开发者后台中的 ProxyOne 条目，在 **Package** 页上传新 zip，确认版本号大于线上版本。
4. 如有文案、截图或隐私声明变化，同步更新 Store listing / Privacy practices；未变化时核对无误即可。
5. 点击 **Submit for review**；审核通过后新版本自动发布到商店。

## 8. 常见审核风险与处理

- **依赖本机桌面端，审核员无法完整测试**：已在 Test instructions 中说明无桌面端时的预期引导界面，并给出安装脚本与验证步骤；如果审核员仍要求，可补充一段操作录屏或说明链接。
- **`activeTab` 读取当前标签页域名**：已在权限说明与隐私政策中明确仅在点击图标时读取域名、仅本机处理、不读取页面内容、不保存不上传。若审核反馈要求按 `Web history` 声明数据类别，按反馈勾选该类别并保持说明为「仅本机处理、不存储不上传」。
- **`nativeMessaging` 权限用途**：已明确指向本机 `com.zhuchentong.proxyone` 宿主与 `proxyone-nmh`，不含远程通信。
- **商店页面语言**：当前扩展未包含 `_locales`，商店 listing 先选择中文（简体）；若后台因缺少 locale 无法保存，需要补充 `_locales/zh_CN/messages.json` 并重新构建上传。
- **关键词堆砌 / 夸大宣传**：详细说明只描述现有功能；截图必须使用当前版本真实界面，不要使用旧版 v0.4.0 截图。

## 9. 官方参考

- 发布流程：<https://developer.chrome.com/docs/webstore/publish>
- 商店详情字段：<https://developer.chrome.com/docs/webstore/cws-dashboard-listing>
- 隐私字段与权限说明：<https://developer.chrome.com/docs/webstore/cws-dashboard-privacy>
- 用户数据政策 FAQ：<https://developer.chrome.com/docs/webstore/program-policies/user-data-faq>
- 2026 年 12 月隐私字段更新说明：<https://developer.chrome.com/blog/cws-updates-dec-2026>
