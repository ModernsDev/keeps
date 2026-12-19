# Keeps Rust 服务

NAS 常驻服务使用 Rust、Axum 和 SQLite，负责资产查询、评分/标签/软回收站、目录追踪、EXIF、HEIC 预览及持久化任务。macOS/iOS 只调用业务 API。旧事件表保留为内部审计和历史迁移来源；客户端事件上传、心跳和预览上传路由已关闭。

```bash
cargo test --manifest-path server/Cargo.toml
cargo clippy --manifest-path server/Cargo.toml --all-targets -- -D warnings
docker build -f server/Dockerfile -t keeps-server:spk .
python3 deploy/spk/export_runtime.py --image keeps-server:spk --output /tmp/keeps-native-payload
python3 deploy/spk/pack.py --payload /tmp/keeps-native-payload --output /tmp/KeepsNativeProbe.spk --version 0.1.0-0000
```

配置：

- `KEEPS_ROOT`：服务状态目录；`db/control_plane.sqlite` 保存资产，`db/jobs.sqlite` 保存文件操作和照片任务。
- `ORIGINAL_ROOT`：NAS 上已存在的原片根目录，与服务状态目录分离；显式导入需要目标目录可写，原片字节不可变。
- `CONTROL_PLANE_PUBLIC_BASE_URL`：客户端可达的服务地址。
- `KEEPS_ACCESS_TOKEN`：至少 32 字节的共享访问凭据。
- `KEEPS_CLOUD_PUBLIC_KEY`（Ed25519 公钥的无填充 base64url，即 JWK 的 `x`）与 `KEEPS_CLOUD_LIBRARY_ID`（云端资料库 ID）成对设置，启用 JWT 离线验签。共享令牌仍必需。
- `CONTROL_PLANE_AUTO_CREATE_SCHEMA=1`：新空库初始化；现有库设 `0`，升级前备份并执行 `keeps-server migrate`。
- `KEEPS_LIBRARY_ID`：可选，首次启动时为该资料库追踪原片根目录；已停用目录不会因重启重新启用。
- `TZ`：无时区 EXIF 的解释时区，迁移时与旧客户端保持一致。
- `KEEPS_LISTEN_ADDR`：默认 `0.0.0.0:2283`。

业务 API 使用 Bearer token，预览下载 URL 有效期 15 分钟。共享令牌适用于受信任家庭资料库，不提供独立用户权限体系。

`GET /libraries/{library}/assets/{asset}/versions/{hash}/playback` 返回 `{playbackURL,expiresAt}`（Unix 秒）；签名播放地址有效 24 小时，支持 GET/HEAD、单段 HTTP Range 和版本 hash ETag。每次读取重新核对版本所属资产、追踪状态和原文件身份，直接按请求范围流式读取原片，不生成完整下载副本。

`GET /libraries/{library}/tags` 返回 `{tags:[String]}` 标签库；`POST` 同路径接收 `{tags:[String]}` 添加并返回完整标签库，每次 1–100 个非空标签，每个不超过 128 字节。标签去除首尾空格并去重。schema 17 迁移回填已有照片标签，后续照片标签写入自动收录；从照片移除标签不删除库条目。沿用 Bearer 鉴权与已有备份、`keeps-server migrate` 升级流程。

SQLite 使用 WAL。在线导航和离线包从 catalog 读取同一目录树和追踪根。导入、移动和回收只处理明确授权的目录、文件与照片组。重试沿用原任务清单，媒体处理失败保留完整错误。日常编码在 NAS 套件运行；Linux worker 由 `KEEPS_REMOTE_WORKER_ENABLED=1` 显式启用。

SIGTERM 停止领取任务并等待当前处理阶段结束。未完成的运行任务在下次启动恢复；停止追踪仅修改数据库。数据库和文件 I/O 在阻塞线程执行，查询接口不会承担媒体解码。元数据读取使用独立 WAL 快照；交互短事务优先于排队的后台事务，照片身份写入不占数据库锁。NAS 接口保持正常 CPU/I/O 优先级；照片处理、编码、导入发布、移动、回收与离线导出使用独立低优先级线程，避免把优先级带入 HTTP 线程池。

NAS 唯一受支持的部署方式是原生 SPK；部署、升级、恢复和现场验收见 [套件说明](../deploy/spk/README.md)。旧 Docker Compose 部署已退役，不得用于启动 NAS 服务。同一资料库只能有一个服务进程管理。

目录表升级流程及成对备份要求见 [套件说明](../deploy/spk/README.md#schema-27-目录迁移)。

离线逐文件夹精确重复整理使用 [批量整理脚本](../docs/folder-merge.md)。镜像包含只读 NDJSON 媒体检查命令 `keeps-inspect`；新文件归组仅匹配同一直接父目录内的原片证据，已有路径关联保留。

## 显式删除 NAS 文件夹

`POST /libraries/{library}/directories/trash` 接收 `{path,confirmationName,requestID}`，`requestID` 必须为客户端持久化的 UUID，必须输入与目录名完全相同的确认文字。仅允许当前资料库追踪范围内的子目录；原片根、NAS 共享根、系统目录、符号链接和与其他资料库重叠的目录均拒绝。

服务读取 DSM `/etc/samba/smb.share.conf`，按最长匹配的共享路径确认 `enable recycle bin=yes`，随后通过参数数组调用 NAS 原生 `/usr/syno/bin/synorecycle --rmdir share=<共享名> rpath=<相对目录>`。回收位置、重名处理和删除时间记录由 DSM 管理；Keeps 不手工移动到 `#recycle`、不生成恢复记录，也不以 `rm` 或文件系统删除兜底。配置不可读、回收站未启用或原生程序不可用时明确失败。立即返回 `202` 任务对象 `{id,path,status,phase,error,createdAt,updatedAt,finishedAt}`（时间为 Unix 秒），不等待文件回收。`GET /libraries/{library}/directories/trash/{requestID}` 查询任务；未提交为 404。相同 ID 与参数重复提交返回原任务，参数不同或同一资料库已有其他删除任务为 409；缺少 ID 的旧客户端收到 422 升级提示。任务存于 `jobs.sqlite`，由进程级独立 worker 执行；状态查询使用独立连接，不等待目录执行锁或照片处理事务。`status` 为 `pending/running/completed/failed`，真实阶段 `phase` 为 `waiting/recycling/reconciling/completed/failed`，没有推测百分比。客户端断连不取消操作。重启后未完成任务标记失败，waiting 等待用户明确重试，reconciling 仅协调已发生结果；recycling 中断只检查原路径是否消失，已消失则继续对账，仍存在则对账并明确失败、提醒检查部分回收，绝不盲目重放原生回收。恢复使用 File Station 的标准回收站操作，保留期限由 NAS 设置决定。

身份核对与导入发布同目录移动互斥，原生删除后核对并移除已消失的原路径索引、更新修订并停用被移动的追踪根；没有其他可用原片路径的资产从普通列表和计数排除，按 ID 的资产历史保留，不加入 Keeps 软件回收站；仍有其他路径的资产保留。通过 File Station 恢复的文件须停服核对并登记。原生程序失败也会核对已消失的路径，避免部分完成后索引不一致；错误提醒检查 NAS 回收站，不能将错误理解为文件均仍在原目录。此接口只支持可读取真实 DSM 共享配置的 NAS 原生部署；配置不可读时会明确失败。

## 显式回收所有弃用照片

`POST /libraries/{library}/rejected-trash/preview` 保存全库待删除的弃用照片清单，包括隐藏目录；`POST /libraries/{library}/rejected-trash/{id}` 接收 `{confirmationCount}`，数量须与非零预览相同。NAS 持久任务只将照片移入 Keeps 回收站，原片及关联文件保持原位。单张 `assets/{id}/trash` 与恢复使用相同的入站计时。

`POST /libraries/{library}/trash/preview` 预览 Keeps 回收站全量清单，`POST /libraries/{library}/trash/{id}` 以相同数量确认协议提交清空；`GET` 同路径查询。实际清空通过 DSM 原生 `/usr/syno/bin/synorecycle --unlink` 将所有有效原片版本和关联 XMP 移入 NAS 回收站，不永久删除、不使用文件操作兜底。提交和执行均复核照片状态、文件身份、追踪范围及共享文件归属；未进入 Keeps 回收站的照片共用文件会阻止回收。

`GET` / `PUT /libraries/{library}/trash/settings` 读取或保存 `{enabled,retentionDays}`。默认关闭，用户启用后保留 30 天，可设为 1–3650 天或关闭；从进入 Keeps 回收站起计时，恢复即取消计时，再入站重新计时。schema 16 迁移时已有回收站照片从迁移当天起计时。NAS 后台每小时检查到期清单，客户端关闭不影响执行；任务开始前再次检查当前保留期限和启用状态。

任务与逐文件断点保存在 `jobs.sqlite`，API 返回 `{id,count,status,phase,completedFiles,totalFiles,error,createdAt,updatedAt,finishedAt}`。回收与扫描、目录移动、照片状态修改及曝光提交互斥。中断原生调用不盲目重放；原文件消失则继续剩余清单。失败对账消失路径，未回收文件和照片资料保留；失败任务不重试，需核实 NAS 回收站后重新预览。全部文件确认回收后，清除照片图库资料及编辑记录，专属生成缓存进入现有安全 GC 队列；NAS 回收站恢复后须停服核对并登记。

## 按版本归并与回收

`POST /libraries/{library}/version-recycle/preview` 接收 `[{assetId,keepPath,recyclePath}]`，只创建待确认清单。版本面板可打开这张照片所属的批量预览。预览锁定图库路径、保留版、专属 XMP、归位目标及默认展示、编辑底片的变更。`POST /libraries/{library}/version-recycle/{id}` 接收与预览照片数完全一致的 `{confirmationCount}`，`GET` 同路径查询进度。

NAS 再次检查索引归属、文件 SHA-256、XMP 照片 ID 和共享关系，再通过 DSM 原生回收核对回收凭证。保留文件已在图库目录则留在原位，符合原名归位条件时执行无覆盖移动并同步索引。有编辑引用的落选版本、文件变化或归位冲突会停止任务。整张照片的回收继续使用原有入口。

## Mac 显式导入

`POST /libraries/{library}/directories` 接收 `{parentPath,name}`，在当前资料库已追踪的父目录中创建单层子目录，返回 `201 {path}`。名称不能是隐藏或系统目录、多层路径或包含控制字符；重名返回 409，不覆盖现有文件或目录。

`POST /libraries/{library}/imports` 登记 `{id,targetPath,deduplicate,preserveStructure,workerID?,files:[{id,relativePath,size,sha256?}]}`。批次及文件 ID 为 UUID，可选 SHA-256 为小写十六进制。目标必须是活跃追踪范围内的已有目录。默认平铺，开启 `preserveStructure` 后保留来源子目录。每批最多 10,000 项，单文件 1 字节至 8 GiB，支持 RAW、JPEG、HEIF/HEIC/HIF、MP4/MOV/M4V/AVI/MKV/MTS/M2TS 及关联 XMP。同一清单重试时跳过 `uploaded:true` 的文件。

第一阶段，Mac 最多并发三个 `PUT /libraries/{library}/imports/{batch}/files/{file}`。NAS 边写入边计算 SHA-256，校验长度，并与请求、清单或批次记录中的已有摘要核对。文件和目录同步落盘后登记隐藏暂存链接并响应 `{uploaded:true}`。若暂存路径已存在，读取该文件核对大小和摘要，内容一致才复用。整批暂存完成后，Mac 提示可以断开来源设备。

第二阶段，`POST /libraries/{library}/imports/{batch}/finish?async=true` 提交持久任务。NAS 按来源父目录和不区分大小写的文件主干归组，确定整组名称。开启 `deduplicate`（API 默认关闭）时，按上传摘要和暂存 XMP 身份查重。跨目录重复整组跳过并记录 `duplicatePath`。目标目录内同内容文件可复用，缺少的配套文件按组补齐，配套文件冲突时整组另名。NAS 以无覆盖硬链接先发布 XMP 再发布原片，保存发布检查点后清理本批次暂存链接，再提交索引。重试沿用已匹配名称和已发布结果。

`GET /libraries/{library}/imports/{batch}/finish` 查询进度。上传期间为 `uploading`，查重和发布期间为 `publishing`，分别以 `plannedFiles`、`completedFiles` 报告已规划、已发布或跳过的文件数。随后 `indexing` 和 `thumbnails` 按照片组计数，索引和两级缩略图就绪后为 `finished`。任务失败或服务重启中断后可重新提交同一批次。省略 `async=true` 时，POST 等待文件发布并返回索引任务 `job`，整批跨目录跳过时为 `null`。

提供 `workerID` 时，`POST /libraries/{library}/imports/{batch}/heartbeat` 用 `{workerID}` 续期一小时计算租约。finish 按最终文件名绑定租约，Mac 通过 `POST /libraries/{library}/worker/claim` 提交 `{workerID,importID}` 领取本批次照片任务，上传两级缩略图及必要的标准图。有效租约期间 NAS 跳过关联照片的本地编码，视频缩略图由 NAS 生成。

批次及完成上传的暂存文件跨服务重启保留，首版没有自动过期或取消清理；未完成导入需要通过原批次继续。服务端必须运行在支持硬链接的本地 NAS 文件系统，部署及真实照片整理效果仍需 NAS 验收。

导入计算租约与既有编辑状态统一使用 catalog schema 15；该版本为跨目录 HEIF/3FR 匹配添加原始拍摄时间索引。升级旧 schema 前停止服务、备份 SQLite，再执行现有 `keeps-server migrate`；迁移保留既有编辑状态、配方、决定和展示对象，不改照片文件。


已发布调色历史通过 `GET /libraries/{library}/assets/{asset}/edit/versions` 查询；每项包含独立 `versionID`、`previousVersionID`、`sourceContentHash`、`available` 和带签名 URL 的可用媒体。`GET .../edit` 返回稳定 `rootID` 与 `currentVersionID`。照片 UUID 与文件摘要分离，替换或重置当前调色保留已发布历史，旧版本已丢失的媒体不会标为可用。

## 视频时长裁剪

`POST /libraries/{library}/assets/{asset}/video-trims` 接收 `{id,contentHash,startSeconds,endSeconds}`，返回 `202` 持久任务；同一 UUID 和参数幂等，参数冲突返回 409。同一原资产同时只能有一个活动裁剪。`GET .../video-trims/{id}` 查询 `{id,assetID,contentHash,startSeconds,endSeconds,status,error?,newAssetID?,outputPath?}`，状态依次为 `pending`、`processing`、`indexing`、`completed`，操作失败为 `failed`。客户端关闭不取消任务，NAS 重启后继续。

NAS 先用 ffprobe 校验实际时长，再以单线程 FFmpeg 重编码 H.264/AAC MP4，保留音频、应用视频旋转及可传递的容器元数据。同目录的新文件使用独立身份和 UUID 文件名，无覆盖发布并复用索引队列。新视频确认作为独立资产入库后才把原资产标为 Keeps 回收站；原文件不移动、不删除、不覆盖。失败保留原资产；若发布后索引失败，已生成的新文件保留并在任务中返回路径。SPK 运行时必须包含 ffmpeg、ffprobe 和现有 exiftool。

一次性任务使用 Statig 管理状态，失败停止且保留步骤和错误；重启后的未完成任务等待人工重试，不自动恢复或全库补漏。schema 18 增加生成缓存的照片归属，旧对象清理属于对应照片操作。部署前停服备份双库并显式 migrate，旧版服务器不能直接打开升级后的库。
