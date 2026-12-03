# NyaTerm 优化 ticket

按顺序推进。来源为本机《nyaterm优化.md》最新版，第 2 和第 11 项合并进 002。

| Ticket | 状态 |
| --- | --- |
| [001 支持自定义应用图标](001-custom-app-icon.md) | 已实现，待端到端验证 |
| [002 精简功能并移除 NVIDIA GPU 与昇腾 NPU 相关界面](002-trim-features.md) | 已下线入口，桌面专项回归通过 |
| [003 通过 GitHub Gist 同步已保存的连接和认证](003-gist-sync.md) | 已接入，待真实 Gist 往返验证 |
| [004 拖放上传时显示远程目标目录](004-drop-upload-target.md) | 已实现，待 Windows 拖放验证 |
| [005 在上传传输列表中显示目标目录](005-transfer-target.md) | 已实现，待界面验证 |
| [006 将多文件和目录打包后上传并在远程解包](006-archive-upload.md) | 已实现，待实际 SSH 服务验收 |
| [007 修复长时间上传掉线并支持重试](007-upload-retry.md) | 已修复重试，待复现现场断线 |
| [008 为远程文件浏览器侧栏增加快捷键](008-file-sidebar-shortcut.md) | 已实现 |
| [009 快捷键设置支持清空绑定](009-clear-shortcut.md) | 已实现 |
| [010 移除百度、阿里及有道翻译服务配置](010-trim-translators.md) | 已实现 |
| [011 将安装包标识改为 com.mzlalal.nyaterm](011-package-identity.md) | 已实现，待实际安装升级测试 |
| [012 改善 Windows 安装器高 DPI 清晰度](012-installer-dpi.md) | 已实现 |
| [013 调整默认快捷键](013-shortcut-defaults.md) | 已实现 |
| [014 首次启动默认使用简体中文](014-default-chinese.md) | 已实现 |
| [015 同步与备份左右工具栏布局](015-toolbar-layout.md) | 已实现，待真实 Gist 验收 |
| [016 更换默认应用图标](016-default-logo.md) | 已实现 |
| [017 排查 SFTP 上传中途停滞](017-sftp-upload-stall.md) | 首次失败诊断已修复，待原会话复测 |
| [018 延长 SFTP 上传写入确认时限](018-sftp-upload-timeout.md) | 已在原会话复现，待新版复测 |
| [019 支持设置 SFTP 上传请求超时](019-sftp-upload-timeout-setting.md) | 已接入传输高级设置 |
| [020 选择图标后等待应用](020-apply-app-icon.md) | 已实现 |
| [021 恢复默认应用图标](021-reset-app-icon.md) | 已实现 |
| [022 修复发布前的桌面测试](022-desktop-release-tests.md) | 本地验证中 |
