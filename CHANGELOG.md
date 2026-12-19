# 更新日志

每个版本新增一节 `## v<版本号>`，标题后接正文；启动器会内嵌本文件，
在首次打开新版本时弹窗显示当前版本的段落，发布工作流也会用它生成 Release 说明。

## v1.0.4

- CurseForge 新增内置托管 API Key（默认），设置页可在内置 Key 与个人 Key 之间切换

## v1.0.3

- 启动时发现新版本自动弹窗提示
- 设置页新增「启动时发现新版本」开关，关闭后改为 toast 提醒

## v1.0.2

- 更新包下载改用多连接分段下载，并新增 Gitee 镜像源与 GitHub 备用源
- 更新校验优先使用 GitHub 资产 digest，缺失时依次尝试 Gitee 与 GitHub 的 `.sha256`
- 新增更新日志，首次打开新版本时弹窗显示当前版本更新内容
- Release 说明改为从 `CHANGELOG.md` 提取，并同步发布到 Gitee

## v1.0.1

- 修复 Fabric 下载卡住与哈希校验不一致的问题
- 解析 Fabric / Quilt 配置里的 sha1 与 size，并发探测未知文件大小
- 加载器依赖新增 BMCLAPI 备用源
- 分段文件写入后立即落盘，避免 `.part` 文件被截断导致哈希失败
- 全文件请求不带 Range，并校验 206 响应的 Content-Length
- 跳过首个数据包的慢速判定，记录分段重试日志

## v1.0.0

- 初始版本发布
- 支持 Microsoft / 离线 / 外置登录、版本安装与启动
- 支持 Fabric / Quilt / Forge / NeoForge 加载器
- 支持 Modrinth / CurseForge 资源搜索与整合包导入
- 支持自动更新与启动器自检
