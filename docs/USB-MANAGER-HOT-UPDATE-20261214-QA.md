# U 盘管理器 2026121403 发布记录

本次交付 32G 双端版 USB 安装目录 usb-model-defaults-1214。管理器更新通道已发布构建 2026121403，前一构建为 2026121402。产品版本号和本次管理器构建号分开维护。

## 使用方法

- 已支持管理器更新的盘，点击「检查更新」→「更新管理器」。有正在使用的桌面时先保存工作，退出双端后重开管理器生效。普通启动不联网检查管理器更新。
- 已签的 1202 本地版、1202 邮件版和 1214 模型版，保留盘上原目录和文件名。退出管理器和双端后，在电脑上运行配套的「开启管理器更新-模型版-1214.exe」，核对盘符并确认。不需要重新签盘。以后双击盘根的「启动 AGENT.exe」，原来的入口仍会打开出厂版。
- 新制盘复制完整目录到盘根，使用原配套工具签盘后运行目录中的 CodexDesktopSetup.exe。制盘工具单独保管。
- 请保留原发行目录和盘根的 AGENT-Updates。两个管理器版本都确认成功后，更新页才有可恢复的上一版。

## 变更和验收范围

- Codex 默认目录新增 GPT-6.3 Astra，保留主动选择和手动加入的模型。仓库包含随包目录，维护时可用 [生成工具](../tools/build-usb-astra-seed.py) 从两份隔离的原厂离线目录重建。详情见工具头部。Claude 新装或恢复默认时优先选择 Sonnet 5.5，保留显式首选项。
- 更新件只含管理器和签名清单。两套固定入口与五个适用基版均通过兼容性核对。更新入口核对所选版本，原有许可证签名和 U 盘绑定方式不变。
- Windows 隔离回归验证了实际模型目录、显式首选、重开、更新中断恢复以及回滚。随包 Codex 的 model/list 返回 12 个可见模型，Astra 6.3 只出现一次。没有发起付费模型调用。
- 在实体 NTFS 可移动盘的独立测试目录，用离线测试许可证验证迁移和原文件保留。使用管理器读取更新源的代码和更新库从主站与 GitHub 分别取回 31,061,504 字节，验签并从 2026121402 切换至 2026121403，再回退。试启动就绪由测试程序模拟。仍待生产签盘上的桌面启动和第二台电脑首次使用实测。
- [主站清单](https://update.404token.xyz/__usb_manager_update__/stable/windows-x64/latest.json)与[备用 Release](https://github.com/meta-xucong/codex-desktop-usb-installer/releases/tag/usb-manager-stable)提供同一版管理器。双端源码在当前仓库维护，备用 Release 仅提供更新附件。

## 后续发布

1. 更新 crates/usb-manager-update/sequence.txt 后编译。保持正式公钥配置。配套资源发生变化时发布新的完整包。只发管理器时，保留每个受支持的原始基版及其固定入口。
2. 从仓库根目录执行 cargo build --manifest-path crates/usb-manager-update/Cargo.toml --example publish。使用 PowerShell 7 运行 tools/publish-usb-manager.ps1，传入 Manager、Launcher、Base、Output 和 Notes。Launcher 必须包含已部署的固定入口，不能只列刚编译的最新入口。签名器读取当前发行账户的 DPAPI 保护密钥，勿重新初始化、提交或分发私钥。
3. 验证 release.json、CodexAppManager.exe 并先发布版本目录，最后发布原样的 release.json 为 latest.json。更新站目录为 /__usb_manager_update__/stable/windows-x64/，程序位于其下的 构建号/CodexAppManager.exe。GitHub 备用 Release 使用 usb-manager-stable 标签、latest.json 与 manager-构建号.exe。
4. 隔离离线验收可将同一版 release.json 和 CodexAppManager.exe 放在盘根的 AGENT-Updates\inbox，手动检查更新。已经应用的离线版本不会屏蔽更新的在线版本。
