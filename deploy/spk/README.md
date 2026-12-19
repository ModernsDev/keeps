# Synology 原生套件

Keeps 在 NAS 原生运行，这是唯一受支持的 NAS 服务部署方式。Docker 不用于部署 NAS 服务；仓库中的 Docker 流程只构建 SPK 运行时、运行隔离测试或执行明确安排的一次性 Linux worker。旧 NAS Docker Compose 方案已退役，不得重新启用。当前支持 DS1520+ 的 geminilake 架构及 DSM 7；尚未取得 Synology 官方套件审核。

## 正式发布与安装

正式 NAS 安装当前 `origin/main` 的 GitHub Actions SPK。变更通过 Draft PR 提交，由 `hechuan9` 批准最终提交，合并且 main 的 CI 通过后执行：

```sh
codex-secret run chuan-nas -- python3 deploy/spk/release.py deploy
```

发布命令复用或触发当前提交的打包，校验产物的 `source-revision` 和 SHA-256，安装前再次核对 main 和审批。CI 按 main 的 first-parent 提交数生成版本号（如 `0.1.0-0198`），PR 无需改 INFO。

套件以 DSM 专用账号运行，使用 `Nice=10` 和 best-effort I/O 优先级 7。媒体子进程的资源上限由服务配置控制。

运行时使用私有动态加载器，不全局设置 `LD_LIBRARY_PATH`。导出器针对 Debian trixie、Perl 5.40、ImageMagick 7 的布局；随包保留依赖版权资料。

## 配置

配置位于 `/var/packages/KeepsNativeProbe/var/`，由套件账号持有，权限 0600；升级保留已有配置。

- `original-root`：原片目录的绝对路径。
- `server-url`：客户端可达的服务地址，也用于签名预览链接。
- `access-token`：随机访问令牌，不提交 Git。
- `server-overrides`：启动脚本白名单内的逐行 `KEY=value`，不执行 shell 文本。启用云端登录时同时填写 `KEEPS_CLOUD_PUBLIC_KEY`（Ed25519 JWK 的 `x`）和 `KEEPS_CLOUD_LIBRARY_ID`（云端资料库 ID），重启生效。

正式资料库为 `local-library`，客户端入口及 `server-url` 使用 `https://keeps.hechuannas.synology.me`；局域网直连地址为 `http://192.168.0.50:2283`，原片 `/volume2/photo`，状态 `/volume2/@appdata/KeepsNativeProbe/production-state`。`server-url` 决定在线图片及手机离线数据库中的签名下载地址，不能配置为仅局域网可达的地址。修改后需要重启服务，并刷新手机图库副本中的旧链接；仅修改手机 API 地址不会改写已保存的图片链接。新安装的原型默认使用独立测试共享目录、`spk-probe` 和 2285，不能将其当作正式配置。

日常本地编码开启（`KEEPS_LOCAL_CACHE_ENCODING_ENABLED=1`），远端派发关闭（`KEEPS_REMOTE_WORKER_ENABLED=0`）。Linux 仅用于显式安排的[一次性批量处理](../linux-worker/README.md)。

## 升级与恢复

升级时，发布命令停服，新包的 `postupgrade` 持锁清理遗留的 `.upgrade-*.partial` 目录，备份双库和配置（不含 `maintenance`），校验通过后保留最新 3 个 `upgrade-<UTC 时间>-<旧版本>-to-<新版本>` 目录，再释放锁并执行迁移。同版本重装跳过备份，仍执行迁移。没有现存主库时跳过备份和迁移。

安装版本和源提交核对通过后，发布命令启动服务并轮询 `/healthz`，最多等待 15 分钟。健康检查通过后才更新 NAS 发布目录 `/volume2/@appdata/KeepsNativeProbe/releases`（不放个人文件夹）的 `current` 和 `previous`，只保留这两个版本。失败时保留现场，不自动回滚。首次接管旧安装时若没有既有 `current`，需等下一次成功升级后才有 `previous` 可回滚。

重试时若 DSM 已装好目标版本，发布命令核对源提交和套件运行状态，按需启动服务，再做健康检查并切换链接。发布和回滚共用 NAS 发布目录的 `.release-in-progress` 锁。若发布进程被强制终止并留下该空目录，确认没有发布或安装仍在执行后再移除。

回滚命令：

```sh
codex-secret run chuan-nas -- python3 deploy/spk/release.py rollback
```

DSM 已装版本等于 `current` 时，回滚到 `previous`，通过健康检查后交换链接。若新包已安装但发布失败，回滚到 `current`，两个链接保持原指向。缺少 `current` 时无法回滚。

回滚使用从目标版本升级到已装版本前的最新备份。当前双库的 `user_version` 和 `sqlite_master` 结构均与备份一致时保留当前数据。有差异时，先将当前状态保存到 `backups/restore-before-*`，再恢复备份。

一次性维护任务必须实现为 `keeps-server` 子命令，随 SPK 发布。禁止将临时脚本复制到 NAS 执行。

**schema 28 目录照片计数**

从 schema 27 升级时，自动迁移会在一个 SQLite 事务内从已登记媒体回填目录照片数。

长期备份使用 Hyper Backup 的应用备份，选择 `Keeps`。备份目标、计划和版本保留由 Hyper Backup 任务管理；套件通过 `scripts/backup` 导出双库、四个配置文件及存在时的 `maintenance` 状态，不包含原片或可重建预览。原片共享文件夹须单独纳入任务。备份期间需要停服以保证双库一致；停止时先通知主进程，在当前步骤完成并保存断点后退出，重启自动继续未完成的精确照片任务，导出会校验 SQLite 完整性并生成校验和；临时目录应位于数据卷，不能使用空间有限的 DSM 系统分区。

当前 NAS 使用独立的 `Keeps` Hyper Backup 任务，目标为 S3 `chuan.backup/keeps-native`，每天 NAS 时间（America/Los_Angeles）01:00 运行，智能保留最多 256 个版本。原片由原有 `Amazon S3` 任务备份；两者分开调度，避免应用状态备份排在大批照片传输之后。

从 DSM 回收站把照片恢复到原历史路径后，保持 Keeps 停服并执行 `target/bin/keeps-server register-restored "$KEEPS_LIBRARY_ID" /volume2/photo/相对目录/原文件名.jpg`。可以一次传入多个明确的原片路径。已有版本摘要和相邻 XMP 的照片身份都匹配后才登记；已经清除历史记录的照片需通过 Keeps 导入。

恢复只写 Keeps 状态和配置，保留当前 `KEEPS_ROOT`，恢复前状态保存在该目录的 `backups/restore-before-*`。恢复后须核对服务健康、资料库及整理数据。尚未完成 Hyper Backup 备份和恢复验证前，不删除旧数据库备份。

旧 Docker 部署目录 `/volume2/docker/keeps` 已在按照片身份核对后删除，旧服务 `keeps-control-plane` 已退役。NAS 服务只能通过本说明中的 SPK 流程部署。原片始终保留原位，不参与套件清理。

接口线程保持正常 CPU/I/O 优先级，照片处理、编码、导入发布、移动、回收及离线导出在线程级使用 `Nice=10` 和 best-effort I/O 优先级 7，避免整个套件降级拖慢元数据同步。
