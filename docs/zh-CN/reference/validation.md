# 验证

英文原文：[validation.md](../../en/reference/validation.md)，两者不一致时以英文版为准。

真机原厂模块集、静态模块检查、QEMU 检查和读取内核镜像。

## 提取与保管真机模块

`lunar modules extract <输入…> --name <模块集> [--device <机型代号>] [--firmware <固件版本>] [--flavor gki|ogki] [--system-dlkm-release <版本目录名>] [--force]`，从固件里取出原厂模块集，写到 `LUNAR_HOME/modules/<模块集>/`。

**输入**：可以给多个，镜像按魔数识别，不看扩展名。
- `boot.img`：头 v3 / v4（`ANDROID!`）。取内核，gzip 或 lz4 legacy 压缩的先解压，在里面找 `Linux version <版本串> `，得到原厂内核版本串和 KMI（`6.1.138-android14-11-g…-mi` → 分支 `android14-6.1`、代 11，写成 `android14-6.1:11`）。v0~v2 头报"header version N is not supported"。
- `vendor_boot.img`：头 v3 / v4（`VNDRBOOT`）。v4 读 vendor ramdisk 表，每一项分别解压（lz4 legacy、gzip，未压缩的也接受，lz4 legacy 自己实现，gzip 用 flate2，lz4 frame / zstd / xz / bzip2 / lzma 明确报"not supported"），解 cpio newc（含 `TRAILER!!!`、4 字节对齐、拼接的多个归档），取 `lib/modules/` 下的 `.ko` 和 `modules.*`（不含 `.bin` 索引）。各项按完整路径叠成一棵树（引导程序把它们拼在一起，同一路径后一项覆盖前一项），再照第一阶段 init 挑目录（`system/core` `init/first_stage_init.cpp` 的 `LoadKernelModules`，main `a3b721a3` 核过）：成员路径先去掉空段和 `.` 段再叠。`lib/modules/` 下有名为「boot 内核 `uname -r` + 页大小后缀」的目录（空目录也算）就只认它，它没有 `.ko` 时用 `lib/modules/` 本身；否则在主次版本号和 boot 内核相同、且没有页大小后缀（`_16k`、`_64k`）或后缀和内核一致的版本目录里，按名字排序取第一个有 `.ko` 的。都没有就用 `lib/modules/` 本身（不含版本目录）。页大小看 boot 内核内嵌配置的 `CONFIG_ARM64_16K_PAGES` / `CONFIG_ARM64_64K_PAGES`，没有内嵌配置时看版本串是否以 `-16k` / `-64k` 结尾。选出的文件平铺到 `vendor_boot/`，同名但内容不同报错（不再静默覆盖）。有版本目录却没给 boot.img 时报错。选中的版本目录和没选的记在 `meta.toml` 的 `release` / `other_releases`（与 system_dlkm 同一对字段）。例：madrid 的第三项「16K」把 16K 页模块放在 `lib/modules/6.18.21-android17-5-gacf29465d193-mi-16k_16k/`，4K 内核跳过它，取第一项平铺的 4K 模块。这些是第一阶段加载的模块，开机后用 adb 拿不到，所以首选固件包。
- `vendor_dlkm.img`、`system_dlkm.img`：erofs（超级块魔数在偏移 1024）或 ext4（偏移 1080 处 `0xEF53`）。在执行器里解开：erofs 用 `fsck.erofs --extract=<输出目录> <镜像>`，ext4 用 `debugfs -R "rdump / <输出目录>" <镜像>`。镜像所在目录只读挂成 `src`，临时输出目录读写挂成 `out`（沿用现有的挂载结构，不加新类型），容器里 `--network=none`。容器镜像里装了 `erofs-utils` 和 `e2fsprogs`；宿主执行器要求宿主 PATH 里有 `fsck.erofs` / `debugfs`，没有就报错并提示改用 `--runner container`。sparse 镜像报错，提示先 `simg2img`。解开后与 vendor_boot 一样取 `.ko` 和 `modules.*`（不含 `.bin` 索引），另外保留 `system_dlkm.modules.blocklist`（高通把它放在 vendor_dlkm 里，见 [静态检查（主关卡）](#静态检查主关卡) 的 `list` 模式）。
- `dtbo.img`（可选）：AOSP dtbo 镜像（`dt_table_header`，魔数 `0xd7b7ab1e`），拆成其中的各个 overlay（版本 1 里标为 zlib 或 gzip 的项先解压，数据必须确是这种格式）。它不含模块，只用来填下面的 `[dt]`。
- 目录：含 `vendor_boot/`、`vendor_dlkm/`、`system_dlkm/` 子目录的整套结构（也就是模块集本身的布局），或单个分区的根目录（里面有 `lib/modules`，或直接平铺 `.ko`）。单个目录的分区由目录名判断。
- 判断不了分区（文件名不以 `vendor_dlkm` / `system_dlkm` 开头的 erofs / ext4 镜像，不叫这三个名字的目录）时报错，用 `<分区>=<路径>` 显式指定，分区取 `boot`、`vendor_boot`、`vendor_dlkm`、`system_dlkm`、`dtbo`，例如 `vendor_dlkm=./dump`。同一个分区给两次、没有任何模块来源（只有 boot 和 dtbo 不算）、分区里找不到 `.ko`，都报错。
- 完整 OTA 包不能直接当输入，但可以用 `--ota <URL>` 在线取（见下面的“在线解析完整 OTA”）。不支持：本地的 `payload.bin` / 卡刷包文件（先用 `lunar ota fetch` 之类取出镜像）、增量 OTA、`lunar modules pull --adb`。

**在线解析完整 OTA（已实现，`ota` 模块）**：给官方完整 OTA zip 的 URL，用 HTTP Range 只下载需要的分区并还原成镜像，再走上面的提取流程。服务器必须支持 Range（`bytes=0-0` 的探测请求必须回 206 并带 `Content-Range` 总长；回 200 说明忽略了 Range，直接报错，不会把整个包下载下来）。

命令（都支持 `--json`）：
- `lunar ota list <URL> [--refresh]`：读 zip 目录、`META-INF/com/android/metadata`、payload 头和 manifest（几百 KB，十来个请求），列出机型、版本、每个分区的大小、操作数和各类操作的计数、需要下载的字节数（相邻范围合并后的量）、缓存里是否已有；用了增量操作的分区标出 `incremental`。不下载任何分区数据。
- `lunar ota fetch <URL> [<分区>…] [--output <目录>] [--refresh]`：下载并还原指定分区，缺省为 boot、vendor_boot、vendor_dlkm、system_dlkm（OTA 里没有的跳过）；镜像留在缓存里，`--output` 再复制一份到目录（`<分区>.img`）。
- `lunar modules extract --ota <URL> --name <模块集> [--refresh] [--device …] [--firmware …] [--flavor …] [--system-dlkm-release …] [--force]`：自动取上面四个分区和 `dtbo`（没有的跳过并说明，至少要有 vendor_boot、vendor_dlkm、system_dlkm 之一），`--device` 和 `--firmware` 不给时按固定顺序取默认值：device 取解开后的 dlkm 分区 `etc/build.prop` 的 `ro.product.<分区>_dlkm.device`，没有再取 metadata 的 `pre-device`（逗号分隔取第一个）；firmware 取 OTA 文件名里的版本（小米的 `<机型>-ota_full-<版本>-user-<android>-<md5>.zip`），文件名不符合就取 dlkm 的 `ro.<分区>_dlkm.build.version.incremental`，再没有取 metadata 的 `post-build-incremental`（没有就从 `post-build` 的第 5 段取）。**不把 build.prop 放在文件名前面，也不直接用 metadata**：metadata 的 `post-build-incremental` 在 aurora 300.3 里被截断成 `OS3.0.300.3.W`，在 popsicle 和 aurora 305 里是 `17OS4.0.260923.154254873.QCPECN.S`、`16OS3.1.260528.215411974.QCPECN.S` 这种内部构建号，和固件版本无关。dlkm 的 build.prop 对 aurora 两个版本等于文件名版本，但 popsicle 的 OTA（OS4.0.0.44.XPBCNXM）里 dlkm 分区没有重打，build.prop 是 `OS4.0.0.43.XPBCN`，用它会把 44 的包标成 43。两者不一致时进度里会提示。`meta.toml` 的 `device_source`、`firmware_source` 记录自动值的来源（`build.prop`、`ota-filename`、`ota-metadata`），命令行给的值不写来源。`--ota` 和位置参数互斥。模块集名已存在且没有 `--force` 时在下载之前就报错。`meta.toml` 多一张 `[ota]` 表：`url`（去掉 `?` 和 `#` 之后的部分，免得把带签名的 URL 写进文件）和 `file`（OTA 文件名）。每个镜像的 sha256 照旧在 `sources` 里（等于 manifest 里的分区哈希）。没用 `--ota` 的模块集没有这张表，旧的 `meta.toml` 照常读取。

**zip**：读 EOCD（从文件尾向前找签名，且要求注释长度刚好到文件尾）。有字段饱和（`0xFFFF` / `0xFFFFFFFF`）时用 ZIP64 locator 找 ZIP64 EOCD 记录取条目数、目录大小和偏移。中央目录逐条解析，大小或本地头偏移饱和时从 ZIP64 extra（id 1，按“原始大小、压缩后大小、本地头偏移”的顺序，只含饱和的字段）里取。数据起点必须读**本地头**：`本地头偏移 + 30 + 本地文件名长度 + 本地 extra 长度`（本地和中央目录的 extra 长度可以不同，Android 的包会用 extra 做对齐）。`payload.bin` 必须是 STORED，否则报错。元数据文件可以是 deflate。不支持多盘、加密。

**payload**：`CrAU`、`u64` 版本（必须是 2）、`u64` manifest 大小、`u32` metadata 签名大小（都是大端），然后 manifest、签名、数据区；操作的 `data_offset` 相对数据区起点，绝对偏移是 `payload 起点 + 24 + manifest 大小 + 签名大小 + data_offset`。manifest 是手写的最小 protobuf 解码（varint、定长、length-delimited，未知字段跳过，不加 protobuf 依赖），字段号按 AOSP 的 `update_metadata.proto`：`block_size`=3、`minor_version`=12、`partitions`=13，分区的 `partition_name`=1、`new_partition_info`=7（`size`=1、`hash`=2）、`operations`=8，操作的 `type`=1、`data_offset`=2、`data_length`=3、`dst_extents`=6、`data_sha256_hash`=8。`minor_version` 不为 0（增量）整包拒绝。支持的操作：REPLACE=0、REPLACE_BZ=1、ZERO=6、DISCARD=7、REPLACE_XZ=8、REPLACE_ZSTD=14；其他（SOURCE_COPY、BSDIFF、PUFFDIFF 等）报“incremental OTA”，列出操作名，并且在下载之前就拒绝。

**还原**：按 `dst_extents × block_size` 写进预先 `set_len` 的稀疏文件（ZERO、DISCARD 不写，留空洞）。每个有数据的操作先校验 `data_sha256_hash`（有的话），再解压，输出不得超过目标块的容量。全部完成后对整个文件算 sha256，和 `new_partition_info.hash` 比，不符就删掉文件并报错。读数据时把每个分区的操作按偏移合并成范围（间隙不超过 256 KiB 就并成一个请求，中间的间隙读掉丢弃），合并后的范围再切成不超过 4 MiB 的块，每块一个流式请求，最多 4 个块同时下载（窗口限制了预取量，内存占用不超过几十 MB），解压、校验和写盘仍在主线程按顺序做，任何一块出错就停掉其余的。流断了或服务器 5xx / 429 时按原位置重连续传（指数退避，最多 5 次连续失败，404 和 Content-Range 对不上这类错误不重试）。每个响应都核对 `Content-Range` 的起止和总长（总长变了说明服务器上的文件换了）。重定向由 ureq 处理（Range 头会保留）。

**缓存**：`LUNAR_HOME/cache/ota/<URL 的 sha256 前 16 位>/`（`lunar clean --cache` 会删），里面有 `ota.json`（URL、文件名、zip 大小、payload 偏移和大小、metadata、manifest 的 sha256）、`manifest.bin`（原始 manifest）、`<分区>.img`。`<分区>.img` 只在整体校验通过后才由 `.img.part` 改名得到；再次运行时先用缓存的 `ota.json` 和 manifest，**不联网**（`--refresh` 才重读），已有镜像重新算 sha256，对得上就直接用，对不上（损坏或者改过）就重新下载。中断后可以续，做完的分区不重做。做了一半的分区，每完成一个操作就把它的 `data_offset` 追加进 `<分区>.img.progress`，再次运行时如果 `.img.part` 大小对得上，就跳过日志里的操作，只下载剩下的（整体 sha256 不符时自动删掉从头重来一次）。URL 里有签名参数时缓存键包含它们，换了签名就是一份新缓存。

**解压库**（都是纯 Rust，没有 C 依赖）：xz 用 `lzma-rust2` 0.23（Apache-2.0，MSRV 1.85），bzip2 用 `bzip2-rs` 0.1.2（MIT 或 Apache-2.0，只有解码器），zstd 用 `ruzstd` 0.9.1（MIT，MSRV 1.87，钉死 `=0.9.1`；0.9.1 以前不限制单个块解压后的大小，很小的输入就能在输出上限生效前耗尽内存）。xz 的 `xz` 特性会带上 sha2 0.11 做校验和（不重复实现）。解码都有输出上限，防止解压炸弹。

**system_dlkm 的版本目录**：aurora 的 system_dlkm 里 `lib/modules/` 下有两套版本目录（Google 官方 GKI 和小米自编的 `-mi`），另有一个 `flatten/lib/modules/`（模块平铺，与 `-mi` 那套一致）。选择顺序是：`--system-dlkm-release` 指定的。只有一套就用它。否则选与 `boot.img` 内核版本串**完全一致**的。没有 boot.img 或都不一致就报错并提示用 `--system-dlkm-release`。没选中的版本目录记在 `meta.toml` 的 `other_releases`，`flatten/` 里的模块数记在 `flatten_modules`，里面的内容不取。选中那套的 `kernel/…` 下的 `.ko` 平铺进 `system_dlkm/`，`modules.load` 里的路径（`kernel/net/x.ko`）原样保留，之后一律按文件名匹配。

**输出**：`LUNAR_HOME/modules/<模块集>/{vendor_boot,vendor_dlkm,system_dlkm}/`（只建有来源的分区）和 `meta.toml`，目录结构与测试数据仓库相同。先写到 `.<名>.partial-<pid>` 再改名；同名已存在时拒绝，`--force` 覆盖。模块集名只允许字母、数字、`.`、`_`、`-`。`meta.toml`（serde + toml，字段和表按固定顺序输出）记录：名字、机型代号、固件版本、flavor、原厂内核版本串、KMI、提取时间（UTC）、工具版本、每个输入（角色、类型（`boot-image`、`vendor-boot-image`、`dtbo-image`、`erofs`、`ext4`、`directory`）、文件名、sha256；目录没有 sha256），每个分区的模块数、`modules.load` 有效行数、每个 `.ko` 和每个 `modules.*` 的 sha256，vendor_boot 和 system_dlkm 的选中版本目录、其余版本目录、system_dlkm 的 flatten 模块数，以及原厂启动快照（`fingerprint`、`[boot]`、`[dt]`，见下）。同样的输入再提取一次，除提取时间外 `meta.toml` 和所有文件都相同。flavor 不能从内核版本串判断（ogki 只是 f2fs 不同），由 `--flavor` 给，默认 `gki`。

**原厂启动快照**：`meta.toml` 还记下原厂固件用什么启动，供以后的检查对照。这些字段都是可选的：加字段之前提取的模块集照常读取，缺一项表示「没有数据」（检查报 `unchecked`），不是「为空」。只增加了字段，格式本身不设版本号。
- `fingerprint`（顶层）：system_dlkm 的 `etc/build.prop` 里的 `ro.system_dlkm.build.fingerprint`，如果没有这个属性，再读取 vendor_dlkm 的 `ro.vendor_dlkm.build.fingerprint`。两个分区都没给、或都没有这个属性时不写。来源里只有 dlkm 分区带 build.prop。system_dlkm 随 system 镜像一起编，vendor_dlkm 可能比 OTA 版本旧（popsicle OS4.0.0.44 的 vendor_dlkm 还是 OS4.0.0.43），所以它不一定等于手机上的 `ro.build.fingerprint`，要和手机上同名的 `ro.<分区>.build.fingerprint` 比；`fingerprint_source` 记下是哪个属性（`ro.system_dlkm.build.fingerprint` 或 `ro.vendor_dlkm.build.fingerprint`）。
- `[boot]`：`cmdline` 是 vendor_boot 头的命令行、再接 boot 头的命令行，中间一个空格（bootloader 传给内核的顺序，各自保留原文，空的不拼）。只有 boot.img 和 vendor_boot.img 都给了才写，因为只有一半会被当成完整命令行。`bootconfig` 是 vendor_boot 的 bootconfig 段按行拆开，去掉空行、每行去掉首尾空白。给了 vendor_boot.img 就写，v3 的 vendor_boot（没有 bootconfig）或段为空时为 `[]`。两个键都没有就没有 `[boot]`。
- `[dt]` 每棵设备树一条记录，因为 vendor_boot 通常带好几个 SoC 变体的树（popsicle 有 12 棵、两颗 SoC），bootloader 只选其中一棵。机型用哪一棵留给检查去匹配，这里不合并。`trees` 先列 vendor_boot 的 DTB（多棵树首尾相接，或是 dtbo 镜像格式），再列 `dtbo.img` 的 overlay。每条记录有 `source`（`vendor_boot` 或 `dtbo`）、`index`（在这个镜像里的位置：DTB 段里的先后、dtbo 表里的项号）、`model`（根节点 `model`，没有就不写）和 `compatible`（这棵树所有节点的所有 `compatible` 字符串，排序去重）。`sources` 列出树已全部列出的分区：总有 `vendor_boot`；读了 `dtbo.img`、或 OTA 包里没有 dtbo 分区时还有 `dtbo`；本地提取不给 `dtbo.img` 时只有 `vendor_boot`。`[dt]` 要有 vendor_boot 的 DTB（overlay 叠加的基础）：没给 vendor_boot.img，或 DTB 段为空（树放在别处）时没有 `[dt]`。

  ```toml
  [dt]
  sources = [
    "vendor_boot",
    "dtbo",
  ]

  trees = [
    {
      compatible = [
        "qcom,pineapple",
        "qcom,pineapple-mtp",
      ],
      index = 0,
      model = "Qualcomm Technologies, Inc. Pineapple SoC",
      source = "vendor_boot",
    },
  ]
  ```
- 解析器读取 FDT 的 header、structure block 和 strings block。一次读一棵树，每棵只留根节点 `model` 和去重后的 `compatible` 字符串。dtbo 里区间相同的项只读一次，解析器拒绝部分重叠的项。
  压缩的 overlay 每项最多展开到 16 MiB，每个镜像合计 64 MiB。
  一次提取最多读 4096 棵树、1,048,576 个 `compatible` 字符串（重复的也算），留下的字符串（每棵树各自去重）最多 16 MiB。DTB 段或 `dtbo.img` 读不了（魔数不对、树被截断、偏移超出所在块、不认识的格式，或超过上面的上限）时，提取继续，不写 `[dt]`，并报警告 `moduleset.dt_unreadable`（带 hint：DTB 段坏时请报告镜像布局；本地 dtbo 坏时说明不给 dtbo 只能得到 model；OTA 的 dtbo 坏时请报告布局），在进度输出里，`--json` 时也在文档的 `warnings` 里。
- 完整的 DTB 和命令行原文不存进模块集，`meta.toml` 只放这份摘要。

`lunar modules list` 列出本地的模块集，`lunar modules show <模块集>` 打印 `meta.toml` 的摘要（都支持 `--json`）。`lunar clean` 不删 `modules/`。

`modcheck` 读取绝对符号和相对节的 CRC 符号。6.1 `.ko` 里 `__ksymtab_<符号>` 和 `__crc_<符号>` 都是 LOCAL 符号，`__crc_*` 指向 `__kcrctab` / `__kcrctab_gpl` 节，CRC 是节数据里这个符号地址处的 32 位小端值。

**打包与导入**：模块集本体几十到上百 MB，长期保存时放在机型数据仓库的 **Release 附件**里。仓库里是从原厂固件提取的模块集，应保持私有。这样不用 Git LFS（省存储和流量额度，CI 每次拉取不会耗尽免费额度）。git 里只放 `meta.toml` 和 `release.toml`。
- `lunar modules pack <模块集> [--output <文件>]`：默认输出 `./<模块集>.tar.gz`。先按 `meta.toml` 逐个核对模块集里的文件（多、少、内容不同都拒绝），再写**可复现**的 ustar + gzip：条目按路径排序、`meta.toml` 在最前、mode 0644、uid / gid / mtime 全 0、无用户名，gzip 头的 mtime 为 0、OS 字节 255，压缩级别 9。tar 自己实现（文件名都不超过 100 字节），不加依赖，gzip 用 flate2，没有 C 库依赖。输出归档的 sha256、大小、文件数。同一个工具版本下同样的内容字节相同；换 flate2 / zlib-rs 版本后字节可能不同，所以归档的 sha256 以实际上传的那个文件为准，不靠重新打包去复现。
- `lunar modules import <归档> [--sha256 <期望值>] [--force]`：给了 sha256 先核对归档；解到暂存目录，再按 `meta.toml` 逐个核对每个文件，不符（含多出来的文件）就报错并清理，通过才改名到 `LUNAR_HOME/modules/<模块集>/`。只接受 `meta.toml` 和 `<分区>/<平铺文件名>` 两种条目，且必须是普通文件：`..`、绝对路径、嵌套目录、反斜杠、未知分区、软链接、硬链接、目录项、pax 头、重名条目一律拒绝；单个文件上限 1 GiB、总量上限 4 GiB。
- 约定（详见测试数据仓库的 README）：tag 是 `modules-<模块集名>`，附件只有 `<模块集名>.tar.gz`，上传后不替换；模块集有变化就用新名字和新 Release；`<flavor>/<模块集名>/release.toml` 记 tag、文件名、sha256、大小。上传由仓库管理员做，不是工具的功能。
- 项目在 `lunar.toml` 的 `devices` 里写上测试数据仓，`lunar.lock` 锁定它，`lunar devices fetch` 下载、核对并导入项目机型要用的模块集；构建在 `build.json` 的 `stock` 里记下原厂模块检查是不是对着锁定的模块集做的（docs/zh-CN/spec/devices.md）。
- 厂商模块大多闭源，**永不公开**。Actions 上用只读凭据从测试数据仓库拉取 Release 附件，没有凭据时自动跳过模块验证，只做启动验证。

## 静态检查（主关卡）

`lunar verify static --modules <模块集> <对照来源>`，不启动 QEMU，结果确定。对照来源四选一：

- `<BUILD>`：`LUNAR_HOME/dist/` 里的一次构建，参数是 build id，或者 profile 名（取这个 profile 里 `built_at` 最新的一次）。用它的 `vmlinux.symvers`（只取模块列为 `vmlinux` 的行）、`build.json`（源、`kernel_release`、`unsafe`、`deleted_files`）、`Image`（读构建的 vermagic，见下）、`modules.builtin`（内建模块名）、`kmi/tree/<[kmi] stg>`（KMI 符号表）。
- `--stg <源 id>@<tag>`：官方 STG。通过 gitiles 下载这一个文件（`<repo.url>/+/refs/tags/<tag>/<kernel_dir>/<[kmi] stg>?format=TEXT`，仓库地址取自源配置，不写死），缓存到 `LUNAR_HOME/cache/stg/<源 id>/<tag>/`，旁边记 sha256，缓存的 sha256 对不上就重新下载。目前只支持 git 类型的源。不用编译，用来挑一份固件兼容哪些 ACK 版本。
- `--stock <boot.img|Image>`：设备的**原厂内核**，导出符号和 CRC 直接读自镜像（`lunar kernel inspect` 的 ksymtab/kcrctab，[从内核镜像读信息（`lunar kernel inspect`）](#从内核镜像读信息lunar-kernel-inspect)）。原厂内核加原厂模块本来就应该全部通过，所以这是校准加载规则的基准：aurora 的 300.3 和 305、popsicle 都全部通过（见下）。KMI 取自内核版本串，flavor 不检查，vermagic 取自镜像，内建重名检查跳过。
- `--symvers <文件> [--kmi <分支:代>] [--flavor gki|ogki]`：任意 `vmlinux.symvers` 或 `Module.symvers`。模块列不是 `vmlinux` 的行是那份构建里 `=m` 模块的导出，设备上不会有那些模块（提供这些符号的是原厂模块），所以不算内核导出，只在报告里记数量。`--kmi` / `--flavor` 不给就跳过对应的匹配检查，并在 `notes` 里说明。

**匹配检查**：模块集的 flavor 必须等于对照来源的 flavor；KMI 的分支和代必须相等（构建的 KMI 取自 `kernel.release`，STG 的取自源配置，代为 `tree` 时跳过代的比较）。不一致就拒绝，在读模块之前退出，退出码 4；`--ignore-kmi` 强制检查，并在 `matches` 里标 `mismatch (ignored)`。

**模拟加载**：
- **加载模型**（与高通 `vendor_modprobe.sh` 一致；按数据在两种模式里自动选一种，报告的 `system_dlkm_load` 和 `notes` 写明用了哪种）。公共部分：先是 vendor_boot 的 `modules.load`（一阶段 init），再是第二阶段的列表。第二阶段第一个模块之后，真机是并行加载的（顺序不定），静态检查按 `modules.load` 顺序模拟，两个会加载的模块导出同名符号时报告为导出冲突（`export_conflicts`，后加载的那个计失败；两个都在并行段时标 `order_dependent`，真机上哪个失败取决于并行顺序）。第二阶段第一个模块失败时 `vendor_modprobe.sh` 会放弃整个目录，报告里加一条 note。
  - **`dependencies`（system_dlkm 按依赖加载）**：依据是高通的 `/vendor/bin/vendor_modprobe.sh`（参考 `cupid-development/android_device_xiaomi_sm8450-common` 的 `rootdir/bin/vendor_modprobe.sh`）：只遍历 `/vendor_dlkm/lib/modules`（不存在才用 `/vendor/lib/modules`）的 `modules.load`，用这个目录的 `modules.blocklist` 过滤后 `modprobe -b -s -d <目录> -a <模块>`，第一个成功后其余并行。**system_dlkm 自己的 `modules.load` 不会加载**，system_dlkm 的模块只在 vendor 模块依赖它们时，经 vendor_dlkm 的 `modules.dep`（里面有 `/system/lib/modules/*.ko` 条目）由 modprobe 顺带加载。模拟：vendor_dlkm 的列表去掉 `modules.blocklist` 里的名字（被依赖的黑名单模块 modprobe 照样加载），每个模块先加载 softdep pre，再按 vendor_dlkm 的 `modules.dep` 递归加载依赖。system_dlkm 没被依赖的模块角色为 `not-loaded`（报告里"not loaded (no vendor dependent)"，终端摘要有 NOT LOADED 列和 note），不计失败、不提供符号、不进静态视图。真我 GT 7 Pro（`RMX5010-16.0.9.400`）的 GKI `zsmalloc.ko`/`zram.ko` 预期不加载（oplus 用自家 `oplus_bsp_zsmalloc` + `oplus_bsp_hybridswap_zram`），这台设备的 vendor_dlkm `modules.dep` 里没有 vendor 模块依赖它们。真机上未验证。
  - **`list`（system_dlkm 按列表加载）**：vendor_dlkm 的 `modules.dep` 里没有任何 system_dlkm 独有模块时使用（aurora、popsicle 就是这样）。高通另有 `/vendor/bin/system_dlkm_modprobe.sh`（参考 `MakeMeCool/device_xiaomi_onyx` 的 `rootdir/bin/system_dlkm_modprobe.sh`），`init.qti.kernel.rc` 先 `exec_start` 它（同步跑完）再启动 `vendor_modprobe.sh`。它加载 `/system_dlkm/lib/modules/<版本>/modules.load`，先用 `grep -w -v` 去掉 `/vendor_dlkm/lib/modules/system_dlkm.modules.blocklist` 里的名字（`-` 和 `_` 等价），第一个模块单独加载，失败就放弃这个目录，其余并行。模拟：vendor_boot → system_dlkm 的列表（减 `system_dlkm.modules.blocklist`）→ vendor_dlkm 的列表（减这个目录的 `modules.blocklist`，与 `dependencies` 模式相同；aurora、popsicle 因此各过滤掉 2 个测试模块）。过滤掉的模块角色是 `unlisted`，note 里按分区列出。名字按模块名比较，脚本是对整行 `grep -w`，两者只在黑名单的名字恰好是某个目录名时有差别（代码里有 `shortcut:` 注释）。旁证：aurora 的 vendor_dlkm `modules.dep` 不列它依赖的 GKI 模块（`cfg80211.ko:` 后面是空的，但它需要 `rfkill.ko`、`libarc4.ko` 的符号），`dependencies` 模式下这些符号永远没有提供者。小米真机上的脚本未直接核实。可在真机上用 `ls /vendor/bin/*modprobe*` 检查。判别函数是 `Sim::detect_system_load`，目前没有命令行开关强制某一种。
- **同名的 vendor 副本和 GKI 副本**（没有专门规则）：popsicle 的小米 `zsmalloc.ko`、`zram.ko`（vendor_boot 和 vendor_dlkm 各一份）导出的 `zs_malloc` CRC（0x1804f5bc）和 system_dlkm 里 GKI 同名模块（0x36f39fe1）不同，小米的 `zram.ko`、`node_cache.ko` 要的是前者。真机上小米那份胜出，是因为 popsicle 的 vendor_dlkm 带 `system_dlkm.modules.blocklist`（`zram`、`zsmalloc`，高通平台的默认文件），GKI 那两个根本不加载。没有这个文件时（aurora、300.3 和 305 都没有）GKI 副本照常加载，后来的同名 vendor 副本按下面的同名规则标 shadowed。
- 每个模块先加载 `modules.softdep` 的 `pre` 模块，再加载 `modules.dep` 的依赖（按文件名跨分区匹配，优先同分区），然后才是自己，`post` 之后加载。依赖没有 `modules.dep` 条目时用 `.modinfo` 的 `depends=`。
- 已有符号 = 内核导出 + 已成功加载的模块的导出；加载失败的模块不提供导出，依赖它的模块报 `dependency-failed`。
- 同名模块（`-` 与 `_` 视为相同）已经加载时，后一份标 `shadowed_by`，仍照常检查，但不进失败统计和静态视图（vendor_dlkm 里和 vendor_boot 相同的副本就是这样标的，aurora 里有 230 个；modprobe 对已加载的同名模块也是跳过）。
- 加载模型没有加载的模块（recovery 用的 `modules.load.recovery`、不在列表也没人依赖的、被 `modules.blocklist` 过滤掉的，`unlisted`；`dependencies` 模式下 system_dlkm 里没人依赖的，`not-loaded`）在所有列表之后单独检查，假设它们的依赖都已加载，不影响其他模块和退出码。`unlisted` 的失败仍出现在失败列表里，`not-loaded` 的不计失败。`modules.blocklist` 里的模块标 `blocklisted`。

**每个模块的结论**是 `pass`、`fail`、`forced-pass` 或 `blocked`（内核侧黑名单，见下），可以带多条原因：
- `missing-symbols`：符号既不是内核导出，也不是模块集里任何模块导出的。
- `provider-not-loaded`：符号是模块集里某个模块导出的，但它此刻没加载（失败或排在后面）。用来把连锁失败和真缺符号分开。
- `provider-blocked`：符号只有被内核侧黑名单屏蔽的模块导出，内核里也没有（STG 模式下仍按"无法判定"处理）。
- `crc-mismatch`：列出符号、模块 `__versions` 里要的值（`expected`）、内核或提供者实际的值（`actual`）、提供者。
- `missing-deps`：`modules.dep` 里的依赖在模块集里找不到文件。
- `dependency-failed`：依赖本身加载失败。
- `duplicate-exports`：模块导出的符号，内核或先加载的模块已经导出过了（内核会以 `exports duplicate symbol` 拒绝）。
- `vermagic-mismatch`：模块有 `__versions` 时只比第一个空格之后的部分，没有时比整串（内核 `same_magic` 的规则）。构建的 vermagic 直接从 `Image` 里读（形如 `6.1.138-android14-11-lunar-2026.10.1 SMP preempt mod_unload modversions aarch64`，比按 `.config` 重算更准）。
- `builtin-name`：模块的 modinfo `name`（`-` 与 `_` 视为相同）已经是本次构建的内建模块（`modules.builtin`），内建模块带参数时 `/sys/module/<名字>` 已存在，加载会得到 EEXIST。

**内核侧黑名单**（构建模式自动读取，`--kernel-blocklist <名字>[,<名字>…]` 追加，可重复，三种对照来源都能用）：有的内核在 `load_module()` 里按模块名屏蔽一批模块，例如 legacy 树的 `kernel/module/main.c`：`custom_module_blacklist`（多数项带 `IS_BUILTIN(CONFIG_…)` 条件，对应功能编进内核时才生效）加启动参数 `module_blacklist`。命中时内核打印 `Module <名> is blacklisted` 就跳出，但 `err = -EPERM` 这一句注释掉了，错误码是 0，所以加载调用**成功返回，什么都没加载**，依赖它的模块用的是内核里内建版本导出的符号。模拟照这个行为做：
- 用模块 modinfo 的 `name` 比较（`-` 与 `_` 视为相同）。
- 命中的模块结论为 `blocked`：不算通过也不算失败，单独计数（终端的 BLOCKED 列、JSON 里每个模块的 `blocked` 和每个分区的 `blocked`）；不检查，不加载，不提供导出，不做重复导出检查。
- 依赖它的模块照常往下走（它的"加载"返回了成功），需要的符号只能来自内核或其他已加载的模块。符号只有被屏蔽的模块导出、内核里没有时，报 `provider-blocked`（失败，注明提供者）。静态视图同样排除被屏蔽模块的导出。
- 名单记在报告的 `reference.kernel_blocklist`，每个名字的来源在 `reference.kernel_blocklist_sources`；名单里没有对应模块的名字写进 `notes`。
- **构建模式自动读取**：对照来源是 `dist/` 里的构建时，名单取自这个构建的 `build.json` 的 `expect.modules_not_loaded`（[内核侧模块黑名单](build.md#内核侧模块黑名单)），也就是插件构建钩子预期不加载的模块，不用再传参数。来源是插件所报的，每个后跟 `(plugin <名>)`（用我们 vendor 的模块黑名单插件时是 `feature:<名>`、`profile`、`list:<名>`）。`--kernel-blocklist` 在这个名单上追加，手动传入的名字来源标 `cli`（同一个名字可以有多个来源）。旧的 `build.json` 没有这个字段时按空处理。`--stg`、`--symvers` 模式没有构建记录，只用 `--kernel-blocklist`。终端摘要的 `kernel blocklist` 行把来源写在每个名字后面。

**STG 模式和 symvers 模式的限制**：STG 只有 KMI 符号：不在 STG 里的符号标"KMI 之外，无法判定"（`undetermined`），不算缺符号，不影响结论；vermagic 和内建重名检查跳过；"与内核重复导出"也跳过，因为 STG 里也列了 GKI 模块（zsmalloc、libarc4 等）导出的符号，不跳过会误报，只检查模块与模块之间的重复导出。`--symvers` 模式同样跳过 vermagic 和内建重名。报告的 `notes` 里写明每一项跳过的原因。

**提示信息**（不影响结论）：
- 用了 KMI 符号表之外的内核符号：列出符号和使用它的模块。这类符号的 CRC 不受 KMI 冻结保护，ACK 升级时最容易断。构建模式用构建所用源码树的 STG，STG 模式就是那份 STG。
- 签名：带签名和不带签名的模块数。外来签名的模块在我们的内核里等于未签名。构建默认删除受保护导出列表（`deleted_files` 里有 `abi_gki_protected_exports_*`），不会因此被拒，报告会这样说明。列表保留了，或对照来源没有这个信息时，标"未检查"：未签名模块导出受保护符号，或者使用不在 unprotected 列表里的受保护导出，内核会拒绝，但这一条精确的规则没有实现，也未验证。
- 验证先检查构建的 scan 记录（[scan 阶段](plugins.md#scan-阶段)）。凡是来自 vendor 的构建，`build.json` 里都必须有 `plugins.<插件>.scan`（vendor 没有 `rust_runtime` 提供者时是 `plugins.lunar.scan`，`runtime` 为 null）。记录要和构建的 vendor 记录一致（`locked` 带 vendor 提交，或 vendor 是 dirty 时 `working-tree`），构建计划了或选了运行时提供者时，它的 units 里要有这个提供者，构建计划了它所记的提供者时，这个提供者必须就是构建的 `capabilities.rust_runtime`，它的 units 和 outside 要合起来等于计划特性，计数要由它们推出。锁定的构建还会在每个有特性仓库的本地克隆上、按 `vendors` 里这个仓库那一行记录的提交，像构建那样组合起来，重新算出运行时提供者、单元和关卡，所以记录不能声称比这些提交所给的更少。任一仓库读的是工作树的构建，记录只要自身一致、和 `build.json` 一致就信。没有这条记录、或记录通不过这些检查的构建，以 `config.invalid` 拒绝，提示重新构建 profile。本地克隆里没有锁定的提交是 `vendor.commit_missing`。不论有没有 vendor，`features` 都必须是每项带 `name` 的对象列表，名字不能重复。没有 vendor 记录的构建，只在它没计划特性、没选提供者（`capabilities.rust_runtime`）、也没有这条记录时接受。vendor 记录要么是锁定状态（有提交、不 dirty、没有 path、没有 head），要么是工作树状态（dirty、有 path、没有提交）。记录里每个关卡只列一次，`inputs` 是 sha256（工作树的 `revision` 也是），只数 lunar 认识的码。锁定的构建的 `findings` 必须正好数提交上各关卡的码。scan 记录有单元的构建还必须有 `plugins.<插件>.inspect`（[inspect 阶段](plugins.md#inspect-阶段)）：每个扫描过的单元和 `image` 各有一项 counts，列出插件的 inspect 关卡，`pass` 为 1。锁定的构建会从锁定提交上的插件和特性重新算出关卡和贡献者。提前停止（`until`）的构建不需要 inspect 记录也没有。如果它记了镜像、镜像大小或模块，就拒绝。
- 验证按构建的 unsafe 键的效果判断（`build.json` 的 `unsafe_effects`，[Unsafe 键](plugins.md#unsafe-键)），从不看键名。有 `module_versions_ignored` 效果时，CRC 不符和 vermagic 不符的模块标 `forced-pass`（缺符号、重复导出、依赖问题仍然失败）。这种构建的 `Image` 里可能没有 vermagic 字符串（这项检查被忽略了），报告里说明。有 `module_signatures_invalid` 效果时，报告提示内核把所有模块签名都当作无效，模块在设备上一律视为未签名。`build.json` 列了 unsafe 键却缺 `unsafe_effects`、含这个 lunar 不认识的效果、为空，或不是 `unsafe_keys` 各键效果的并集时，`lunar verify` 拒绝它，`lunar package` 也拒绝。
- **静态视图**（`symbol_view`）：假设加载模型会加载的模块（不含 `not-loaded` 和 shadowed 副本）的导出都可用，不管加载顺序和失败，只统计 CRC 不符和缺符号的模块数。口径与探测脚本相同，用来对照；加载模拟的结论更严格。

**输出和退出码**：终端摘要含每个分区的模块数、通过、失败（按原因分）、强制加载放行、被内核侧黑名单屏蔽、shadowed 数、not loaded 数（`dependencies` 模式下没被依赖的 system_dlkm 模块），失败的模块（前 40 个），导出冲突（两个会加载的模块导出同名符号），最常见的缺符号和 CRC 不符符号，KMI 之外的符号，签名统计和 `notes`。`--json` 输出完整报告（每个模块的全部原因）。构建模式下同时写 `dist/<build-id>/verify/static-<模块集>.json`。退出码：任何在 `modules.load` 里的模块 `fail`（`forced-pass` 不算）为 3（验证失败）；flavor 或 KMI 不匹配、参数错误（含 clap 检出的缺参数）为 4；下载 STG 失败等运行时错误为 1。

**内建模块元数据**。`lunar build` 收集 `modules.builtin` 和 `modules.builtin.modinfo`（`make Image` 就会生成，是 `vmlinux_o` 的产物），名字记在 `build.json` 的 `extra_files`。构建缺这两个文件时，内建重名检查跳过并说明原因。

- 扩展 modversions 格式（`__version_ext_names`、`__version_ext_crcs`，为 Rust 长符号名引入）：`__version_ext_crcs` 是每个符号一个 u32，`__version_ext_names` 是同序的、以 NUL 结尾的名字。和内核 `kernel/module/version.c` 的 `check_version()` 一致：两个扩展节都在时**只**按扩展节比对 CRC，忽略 `__versions`；只有其中一个节就视为模块损坏。popsicle 6.12 的模块带这两个节，aurora 6.1 没有扩展节。6.18 未验证。
- 对我们自己的特性模块判定"GKI 兼容"还是"需要 LunarKernel"（[lunar 钩子](build.md#lunar-钩子)）不在这里，由 `lunar kmi check` 做（[KMI 关卡](kmi.md#kmi-关卡)）。
- 思路与 Pzqqt 的 `kernel-workshop/tools/abi_test/simulate_load_kernel_modules.py` 一致。我们用 Rust 自己实现。

### 替换件比对

`lunar modules compare --ours <PATH>… --stock <DIR>… [--replace <NAME,…>] [--symvers <Module.symvers>] [--vendor-base 0x1440] [--json]`读小端 arm64 的 ET_REL `.ko` 和 ET_EXEC 或 ET_DYN（GKI 可重定位内核）`vmlinux`，不调外部工具、不加载模块；目录不递归。不同目录里的同名原厂模块（boot/dlkm 双份）各算一个消费者。替换名按 `.modinfo` 的 `name`，`-` 和 `_` 等价；默认取我们 `.ko` 的名字。`--ours` 里有 vmlinux（内建替换）时必须给 `--replace`，且每个名字都要在原厂输入里存在。不需要项目配置。

三份报告共用一个结构化结果（`schema_version = 1`）：

- CRC：被替换模块的导出（含 GPL 类别变化）对我们的导出；其余原厂消费者从被替换模块导入的每个符号，记录的 CRC 对我们的；我们模块的导入。导入的提供者按顺序找：没被替换的原厂模块、我们的对象、`--symvers`（接受给定文件中任意模块的行）。读取 vmlinux 的导出时，仅用其中 vmlinux 行补缺失的 CRC。基本和扩展 modversions 都复用模块检查器（有扩展节时以扩展节为准）。缺导出、拿不到 CRC 算失败。我们模块未解析的导入和多出的导出只报告。“loads on ours”只看消费者从被替换模块的带版本导入。
- kCFI：函数前缀哈希、带检查的间接调用点、每个函数的哈希集合、每个模块的哈希多重集，以及可能的消费者回调目标。前缀按名字找，保留全部同名定义（局部和全局）。多重集拿每份原厂副本对我们同名的模块；内建或合并的替换件按原厂函数名在我们的对象里找。认 `MOVZ`/`MOVK` 和厂商 clang 的 `MOVK`/`MOVK` 两种写法。原厂检查过、某个消费者的函数前缀带着、而我们一处都不检查的哈希，也算失败（消费者注册进来的回调会陷入）。
- 布局（启发式）：导出数据对象的大小，以及每个消费者对它的全部重定位加数；task vendor data 的访问偏移、宽度和读写，按函数和按模块列。寄存器追踪在分支目标处清空，认不出的写入会清掉这个寄存器，函数调用后清掉调用者保存寄存器。`vendor_data_pad` 通过 ADRP/ADD 重定位或链接后的虚拟地址识别。加数大于等于对应替换对象大小的标出来；负加数照列。函数和模块层面的访问差异只报告。

文本输出第一行是 `crc: N mismatches, kcfi: N mismatches, layout: N differences (heuristic)`，每份报告一张表。计数按比对记录算，一个哈希变了可能同时影响一个函数比对、一个模块多重集和一条回调检查。**退出码**：0 = CRC 和 kCFI 都没有不一致；3 = 有不一致（和 `verify static` 一样，表示验证失败）；参数解析错误按 CLI 的统一约定；输入错误为 1；布局差异不影响退出码。这些是接口的静态检查，不保证在真机上能跑通。

原生 Rust 特性会经过源码扫描和对象检查。编译已启用的 Rust 特性前，源码扫描器（Rust 运行时提供者点名的 vendor 插件的 `scan` 阶段，[scan 阶段](plugins.md#scan-阶段)；预算和判定仍由 lunar 负责）统计 unsafe 关键字、绕过 unsafe 代码 lint 检查的写法和 no_mangle/export_name/link_section 属性，忽略注释和字面量内容。预算是各 vendor `allow/unsafe.toml` 里 `check = "unsafe"` 的 `budget` 条目（docs/zh-CN/spec/allow.md）：`items` 给每个列出的 `.rs` 文件一个上限，没列的文件预算为 0，没有条目的特性处处预算为 0。构建把各 vendor 的 `allow/` 目录和特性一起暂存，`lunar check --all` 在 vendor 节对每个特性跑同一套扫描。计数和预算不一致时（高于低于都算）按文件名失败（`E-BUDGET`），这是错误，任何调整都不能降级。计数由 `lunar vendor bless` 写，改动在 diff 里审。列了不存在的文件算未用。特性的 FFI 边界由目录推导，不再登记：任何深度上名为 `ffi/` 且含 `mod.rs` 的目录都是边界（模块的 `<模块>/ffi/`、共用的 `common/ffi/`），套在另一个边界里的属于外层。没有 `mod.rs` 的 `ffi/` 是普通目录。有边界的特性的条目逐个列出边界内的 `.rs` 文件（包括计数为 0 的文件），不列别的。`build.toml` 显式写入 `[rust] ffi` 键会解析失败，`build.toml` 写了就解析失败。边界之外出现 unsafe 用法会导致检查失败，crate 根也在检查范围内。条目里列了没有 `mod.rs` 的 `ffi/` 目录下的文件也失败，所以删掉 `mod.rs` 不能退回普通预算。其他特性列出有 unsafe 的文件。夹具目录没有隐式例外。直接调用 `include!`、`core::include!` 和 `std::include!`（包括 core/std 的绝对路径）时，必须用一个字符串字面量作参数，从当前源文件出发按相对路径解析到特性内已扫描的 `.rs` 文件。使用别名、其他 include 路径或非字面量参数会导致检查失败。注释和字面量内容不参与识别。每个 `#[path]` 目标受同样的文件范围限制。有 FFI 边界的特性禁止绝对路径和指向上级目录的路径，因为内联模块可能改变路径解析的起点。唯一的例外是模块根 `<模块>/main.rs`，它可以往上一级指向特性的 `common/mod.rs` 或 `common/ffi/` 下的文件。根 `ffi/` 不给模块共用。支持普通、带转义和原始路径字符串。启用 `rust.bindgen` 时，bindgen 头文件所在 FFI 边界（头文件不在任何边界里时是根 `ffi/`）的直属文件可以用 `include!("ffi_bindings.rs")` 引入 Kbuild 根据 C 头文件生成的产物。这个文件不能作为源码提供，也不计入预算。暂存时它写成一行 include，引入同一目录的 `ffi_bindings_generated.rs`。这个文件由 Kbuild 的 bindgen 规则写进目标文件目录，从不写进源码树（容器执行器把源码树挂成只读）：内建形式经 `OBJTREE` 从 `lunar/<暂存目录>/` 引入，模块形式在自己的暂存目录里编译，按相对路径引入。递归扫描时，每个文件只计一次，即使引入了多次。仍允许 `include_bytes!`。`rust/lunar` 是 rust/Makefile 在内核 crate 旁边编译的 lunar crate，和其他特性一样按文件计数。只有它还可以用 `include!(concat!(env!("OBJTREE"), "/rust/lunar/<name>_generated.rs"))` 引入构建树中生成的 bindgen 产物，其他路径一律拒绝。这是它的构建方式决定的，不是豁免条目。

同一次扫描也检查 SAFETY 注释。每个 `unsafe { … }` 块和 `unsafe impl` 都要在含 `unsafe` 的行正上方写一条 `// SAFETY:` 行注释，中间只允许 `//` 注释行和仅含一个 `#[…]` 属性的行。此处不检查 `unsafe fn`、`unsafe extern` 和 `unsafe trait`。`macro_rules!` 匹配器中的花括号组（`macro_rules!` 宏体中后接 `=>` 的分支组）按语法结构处理。`unsafe { $crate::f() }` 这类展开模板里的块仍要检查，`r#unsafe` 按标识符处理。缺注释的位置没有预算：每一处都失败（`E-RUST`）并列出行号。

`lunar vendor check` 和 `lunar check --all` 还把每个特性源码创建的接口节点（proc、sysctl、debugfs、sysfs、dev、cgroup、param、netlink、genl 和 ioctl）和它的金样 `abi/surface.txt` 对比（`E-ABI`）；金样由 `lunar vendor bless` 写，改动在 diff 里审。手写的 `[abi]` 键只留扫描看不见的节点作短清单，每条的叶名或 ioctl 值必须在源码或补丁新增行里以字面量写出（`E-ABI`）。参数的 ABI 对照 `param` 行检查（`E-ABI`）。金样和短清单都没声明的 sysfs、proc、debugfs 和 ioctl 接口代码仍报 `W-ABI`。扫描规则和短清单见[特性（manifest.toml）的检查](features.md#特性manifesttoml的检查)。

第一次构建完 Image 后和每个模块构建完后，剥离符号前，用 lunar crate 的特性的对象文件要走 `inspect` 阶段（[inspect 阶段](plugins.md#inspect-阶段)）：Rust 运行时的插件读它们的副本，lunar 判定它的报告，下面几段按这个分工写。在这个阶段里，lunar 自己读对象文件只是为了看格式和运行时 ABI 的标记（见下）。它的 C 数据定义检查（连同标记）、CRC 钉和 `[abi] kcfi_typeid` 检查仍然读对象文件。inspect 阶段有五个关卡（built 单元的 `signature`、`hooks`、`slot-records`、`export-records`，和 image 单元的 `legacy-list`）。导出关卡（`export-records`）读 Rust 根的导出记录、生成的 C 单元里的导出标记和生成的胶水的 kCFI，并检查特性的胶水对象。lunar 把记录和声明的导出比对，检查标记和最终的 symvers，并把胶水 kCFI 和 `abi/expected-glue.kcfi` 对照。kCFI 关卡（`hooks`）读取原生钩子和参数宏生成的 `.rodata..lunar_kcfi` 记录。每条 arm64 记录占 16 字节，包含一个回调指针和一个指向以 NUL 结尾的 C 调用方名称的指针。通过 ELF 重定位识别回调，不依赖符号名前缀。每个有记录的函数都必须接受检查，且命名为 `lunar_hook.<hook>.*` 或 `lunar_param.{set,get}.*`。每个已定义的 `lunar_hook.*`/`lunar_param.*` 符号都必须有记录。记录的调用方必须和符号对应，钩子用 `__traceiter_<hook>`，set 用 `param_attr_store`，get 用 `param_attr_show`。原生 arm64 入口哈希必须与 vmlinux 中实际的 `__traceiter_<hook>` 或 `param_attr_store`/`param_attr_show` 里的恰好一处带检查的间接调用匹配。调用方缺失或无法唯一确定、哈希缺失或错误、记录格式错误、覆盖不全都会导致构建失败。对象文件目录缺失也会导致构建失败，除非特性声明没有 Rust 对象文件或子目录。即使没有钩子，Rust 特性也必须产出对象文件。编译器生成的冷代码片段不算迭代器定义。检查覆盖内建特性的对象文件、模块的成员对象文件和最终对象文件。每个检查过的定义输出一行 PASS。本地清单记录保留在成员对象文件和链接后的模块中。`.rodata..lunar_kcfi` 这个名字匹配 vmlinux 的 `.rodata.*` 通配模式，可避免 GKI 的孤立节错误。模块链接脚本的 rodata 匹配范围更窄，因此会保留这个专用节。这个节没有运行时 API 或导出声明，也无需改链接脚本或编译器选项。内建检查读取成员对象文件。最终链接可能把记录合入 rodata，也可能回收未使用的记录。现有导出名和 CRC 不受影响。这个关卡补充现有的 C/Rust DWARF 签名检查。迁移后的钩子已去掉 C 桥接，旧的参数和导出检查照常执行。

kCFI 关卡之后，槽关卡（`slot-records`）读同一批对象文件（内建特性的对象文件、模块的成员对象文件和最终对象文件）：插件报告每个对象文件的记录，由 lunar 判定。`lunar::oem_slot!` 把它绑定的每个保留字段写成以 NUL 结尾的 `<struct>.<field>[<index>]` 字符串，放进使用它的对象文件的 `.rodata.lunar_slots`。记录之间的空串是填充。每条记录都必须列在这个特性自己的 `[kmi] slots` 里，计划检查（`E-KMI`）和 `lunar device gaps`（G-KMI-SLOT、G-SLOT）才看得到这个占用。否则构建以 `E-SLOT-UNDECLARED` 失败，并列出对象文件。不是 `<struct>.<field>[<index>]` 的记录同样失败。插件读不了的槽节以 `runtime.failed` 失败，附插件给的原因。占用属于特性，所以同一特性的两个对象文件可以共用一个条目记录同一个槽。列了而没有对象文件记录的槽不算错。最终链接可能把这个节合进 `.rodata`，成员对象文件里还保留着。每个特性输出一行 `slot gate PASS (<n> slots)`。

lunar 还检查构建里每个对象文件的格式：每个内建特性的每个 `.o` 和 `.ko`（不论在不在运行时作用范围内）都必须是小端 64 位 arm64 ELF 文件，有没有 Rust 运行时都一样，否则构建失败（"requires little-endian arm64"）。lunar 读 `vmlinux` 时（插件运行时，或扫描标记时）同样检查它。没有加载 Rust 运行时时 lunar 不读它。运行时作用范围外的特性的对象文件带运行时 ABI 的标记是 `E-VENDOR`，宿主在范围内、自己在范围外的贡献者也是。没有计划内特性在运行时作用范围内、插件因此不运行时，对象文件或 `vmlinux` 带标记是 `E-PROV`（`vmlinux` 里孤立的标记段也算）。标记来自插件的 `[inspect]` 表（[`[inspect]` 表](plugins.md#inspect-表)）。记录里只有早先四个关卡的构建，`lunar verify` 和 `lunar package` 会拒绝：重新构建。

make 编完 Image 后、每次模块 make 后，内核类型关卡派生每个跑 bindgen 的特性（有 Rust 源码和 `ffi/bindings.h` 的特性）在这个分支上需要的内核私有 C 类型，和特性的金样 `abi/kernel-types.txt` 比较。不同时构建以 `E-BINDGEN` 失败；`lunar build --bless --vendor-dir <dir>` 就把派生的行写进 vendor 工作树。make 失败时，关卡尽量派生，把不同作为 note 加在 make 的错误之后（[内核类型](features.md#内核类型abikernel-typestxt)）。

### 逐函数比对（`lunar modules compare-functions`）

`lunar modules compare-functions --ours <ko> --stock <ko> [--all]`：两个 arm64 ET_REL 模块按函数名配对（去掉 `.llvm.<n>` 后缀，同名局部函数按节内顺序配对），逐条比指令。用于同一版编译器编出的替换件（popsicle 原厂 sched-walt.ko 和我们 6.12 r73 都是 clang r536225）：没改过的函数应当逐条相同。归一化：有重定位的指令屏蔽重定位填写的立即数，改比「重定位类型 + 目标」（具名符号用名字；节符号用节名，字符串节换成字符串内容，代码节换成所在函数名和偏移）。没有重定位、跳出本函数的 PC 相对跳转屏蔽位移、改比目标函数名。其余比原字。报告每个原厂函数的状态（same / differs / missing / extra）、两边大小、最长公共子序列之外的指令数和第一处不同的偏移，汇总按原厂字节算逐条相同的比例。只是证据：相同说明指令一致（符号地址除外），不同不等于行为不同（内联、基本块顺序、寄存器分配）。只读输入，退出码总是 0。

## QEMU

`lunar verify qemu <BUILD> [--timeout <秒>] [--jobs <N|auto|half|all>] [--json]`以只启动模式运行。`--modules <模块集> [--all] [--ignore-kmi]` 选择模块集模式（见本节后面的"模块集模式"）。`<BUILD>` 是 build id 或 profile 名（和 `verify static` 同一套解析，取这个 profile 最新的构建），不编内核，只读 `dist/<id>/`。

**运行环境**：容器执行器里跑（镜像加了 `qemu-system-arm`，它提供 `qemu-system-aarch64`，Debian trixie 是 10.0.13），`--network=none`；宿主执行器要求宿主 PATH 里有 `qemu-system-aarch64`（没有就报错并提示改用容器）。QEMU 外面套 `timeout -k 10 <秒>`，超时就杀掉并判失败，默认 120 秒。

**busybox**：Debian `busybox-static` 的 arm64 包，版本 `1:1.37.0-6+b9`（trixie 现行版本，与容器基础镜像同一发行版；`https://deb.debian.org/debian/dists/trixie/main/binary-arm64/Packages.xz` 里的 SHA256 与下面一致）。地址用 snapshot.debian.org 的永久地址：`https://snapshot.debian.org/mr/binary/busybox-static/1:1.37.0-6+b9/binfiles?fileinfo=1` 给出文件的 sha1（arm64 是 `6d31276d…`），再用 `https://snapshot.debian.org/file/<sha1>` 下载。`lunar.toml` 的 `[qemu] busybox_url / busybox_sha256` 固定它（`deny_unknown_fields`，sha256 必须是 64 位小写十六进制）。`lunar.lock` 不记录它：sha256 已经写在 `lunar.toml` 里，下载后必须匹配，等于锁定，再在锁里复制一份只会多一个要同步的地方。
- 下载到 `cache/qemu/busybox-<前 12 位>.deb`，校验 sha256（不符就报错并丢弃）；工具自己解析 ar，取出 `data.tar.xz`，在执行器里用 `tar -xf` 取出 `./usr/bin/busybox`（宿主是 Arch，没有 `dpkg-deb`，容器和宿主都有 tar 和 xz，所以不用 `dpkg-deb`）；缓存取出的文件和它的 sha256，下次直接用。
- 取出后检查是 aarch64（`EM_AARCH64`）、64 位小端、静态链接（没有 `PT_INTERP`）的 ELF。
- **许可证**：busybox 是 GPL-2.0。现在只在本地验证时用，不进发布包。发布前要处理对应源码的提供（Debian 源码包 `busybox_1.37.0-6.dsc` 在同一 snapshot 里）。

**initramfs**：`image/cpio.rs` 写不压缩的 newc，内容只取决于输入：条目按路径排序、inode 编号 1 起、uid / gid / mtime 为 0、目录 nlink 2；支持普通文件、目录、软链接、字符设备（`mknod`）；写入前检查路径合法、没有重复、父目录条目在前（内核的解包器不会自动建父目录）。内容：`/init`（`#!/bin/busybox sh`）、`/bin/busybox` 和常用 applet 的软链接、`/dev/console`（5,1）、`/dev/null`（1,3）、`/dev/ttyAMA0`（204,64）、`/proc`、`/sys`、`/lib/modules/<模块形态特性>.ko`（取自 `dist/<id>/modules/`，核对 `build.json` 的 sha256）。容器和宿主两种执行器、多次运行产出的 initramfs 字节完全一致（sha256 记在报告里）。

**启动参数**：`qemu-system-aarch64 -M virt,gic-version=3 -cpu max,pauth-impdef=on -accel tcg,thread=multi -smp <N> -m 3072 -nographic -monitor none -serial stdio -nic none -no-reboot -kernel Image -initrd initramfs.cpio -append "console=ttyAMA0 earlycon panic=-1"`。`N` 用 `general.jobs`（`--jobs` 可改，本地默认一半核心，CI 全部）。
- `pauth-impdef=on`：`-cpu max` 默认用 QARMA5 软件算法做指针认证，TCG 下很慢；换成实现自定义算法，对验证没有影响；
- `-monitor none -serial stdio`：串口只输出，不受 QEMU 监视器的转义序列干扰；`-nic none`：没有用不到的网卡；
- `earlycon`：不带参数时从设备树 `stdout-path` 找到 PL011，启动最早期的崩溃也能看到；
- `panic=-1`：崩溃后立即重启，配合 `-no-reboot` QEMU 直接退出，不用等超时。GKI 内置了 PL011 串口控制台和通用 PCI 主机驱动。


- `/dev/console` **不**落到 ttynull。`CMDLINE_EXTEND=y` 是内置命令行在前、启动参数追加在后（`/proc/cmdline` 是 `console=ttynull stack_depot_disable=on … console=ttyAMA0 earlycon panic=-1`），最后一个 `console=` 胜出，所以 `/dev/console` 走 ttyAMA0（`/proc/consoles` 里 ttyAMA0 带 `C` 标志，ttynull0 排在后面）。`/init` 仍然把输出重定向到 `/dev/ttyAMA0`，不依赖这一点，并且启动时向 `/dev/console` 写一行探针（`LUNAR-PROBE console`），报告的 `console_probe_on_serial` 记录它有没有出现在串口上；没出现时 `notes` 会说明。真机上 bootloader 的参数同样追加在内置参数之后，传 `console=` 的机型结论相同，但这个没有在真机上验证。
- 我们编出的 6.1 内核**没有** `CONFIG_DEVTMPFS`（`# CONFIG_DEVTMPFS is not set`，ACK 的 `gki_defconfig` 不开；legacy 的开），所以不能 `mount -t devtmpfs`，`/dev` 里需要的节点全靠 cpio 里的设备节点。

**init 脚本**：挂 proc、sysfs → 向 `/dev/console` 写探针 → `exec` 重定向到 `/dev/ttyAMA0` → 输出机器可读的行 → 关机。每行都以 `LUNAR-` 开头，宿主只认这些行：
- `LUNAR-BOOT uname=<uname -r>`、`LUNAR-BOOT cmdline=<…>`、`LUNAR-BOOT consoles=<…;>`；
- `LUNAR-RESULT seq=N file=<名>.ko rc=<insmod 退出码>`：按 `build.json` 的 `modules` 顺序逐个 `insmod`，但每个模块排在这个列表里它的 `depends=` 列出的模块之后（insmod 不加载依赖），依赖成环的模块排在最后；
- `LUNAR-SYSFS <path>=<value>` 读取 `runtime_checks` 中未跳过的 `equals` 和 `expect` 路径，先对路径去重并排序，值里的换行换成逗号。`LUNAR-EXISTS <path>=0|1` 报告对 `exists` 和 `absent` 路径执行 `[ -e ]` 的结果。不用通配符扫描目录。
- `LUNAR-DONE`，然后 `sync; sleep 1; poweroff -f`（`sleep 1` 让串口缓冲排空）。

**判定**（报告写入 `dist/<id>/verify/qemu-boot.json`，任一检查失败时退出码为 3）通用检查仍是 `kernel_started`、`no_panic`、`init_started`、`finished_in_time`、`boot_done`、`uname` 和 `insmod.<file>`。特性断言命名为 `test.<feature>.<kind>.<path>`，使用已保存的字面值或选择器。没有 `sysfs.version` 或其他固定的构建身份检查名。数组为空时添加说明“the build selected no feature with runtime checks”。缺少 `build_info` 提供者时另行添加“the build has no build_info provider: build identity was not checked”。模块消息包含与 `expect.modules_not_loaded.logs` 中某个模块名下的日志行、按这个模块名匹配上的行（插件的日志行只对它自己预期的名字算数）。加载器是否失败仍按结果码判定。

旧记录缺少 `runtime_checks` 时，生成 `test.legacy_record` 并标为跳过，原因为“build record predates runtime_checks; rebuild”。字段存在但数组为空时，不生成旧记录条目。缺少 `capabilities` 时，生成 `capabilities.legacy_record` 并标为跳过，原因为“build record predates capabilities; rebuild”。在模块集模式下，这类记录只按结果码给加载结果分类，模块名和日志不作为判定 Blocked 的依据。`blocklist.enforced` 跳过，违反黑名单规则不计为失败，静态检查判为拦截的条目或黑名单中有记录的条目的对照结果都是 NotCompared，原因相同。`capabilities` 字段存在但映射为空时，不走旧记录的兼容逻辑。QEMU 启动失败仍是运行时错误（退出码 1）。参数无效或缺少构建记录仍是配置错误（退出码 4）。

内核黑名单拦截模块时的 `blocked by the kernel blocklist` 日志未验证。
**模块集模式**：`lunar verify qemu <BUILD> --modules <模块集> [--all] [--ignore-kmi] [--timeout …] [--jobs …]`。先用 `verify static` 的库函数对同一个构建、同一个模块集做一次静态检查（flavor / KMI 不匹配的处理同 `verify static`），再在 QEMU 里把原厂模块真的 insmod 一遍。
- **加载顺序**：直接取静态模拟的结果：`load_order` 有值的模块（`modules.load` 的条目和它们的依赖，按 [静态检查（主关卡）](#静态检查主关卡) 的加载模型：`dependencies` 模式下 vendor_boot → vendor_dlkm，system_dlkm 只作为依赖出现，没人依赖的不加载；`list` 模式下 vendor_boot → system_dlkm（减 `system_dlkm.modules.blocklist`）→ vendor_dlkm（减 `modules.blocklist`），softdep pre 和 `modules.dep` 依赖在前，跨分区按文件名匹配，同名的 shadowed 副本不加载）按 `load_order` 排序，从 1 起编号（`seq`）。`--all` 在后面追加加载模型不加载的模块（包括 `not-loaded` 的 system_dlkm 模块）。构建预期不加载的模块（`build.json` 的 `expect.modules_not_loaded`）**照样 insmod**，用来验证加载调用返回 0；判定 Blocked 时，按插件在那里记录的日志行（`logs`，按模块名：只有预期这个名字的插件的日志行）匹配。
- **initramfs**：只放要加载的模块，`/lib/modules/<分区>/<文件>`，加上 `/lunar/order`（每行 `seq 分区 文件`）；基础归档只生成一次。
- **init 脚本**：每个模块前输出 `LUNAR-BEGIN seq=N part=P file=F`，用 busybox `timeout -s KILL 30 insmod`（单个模块最多 30 秒，防止 init 函数卡死），之后 `LUNAR-INSMOD seq=N msg=<insmod 的错误文字>`（有的话）和 `LUNAR-RESULT seq=N part=P file=F rc=R`。起始序号从 `/proc/cmdline` 的 `lunar.start=N` 读。`LUNAR-MEM stage=start|end` 记录 guest 的 `MemTotal` / `MemFree`。特性模块仍然先加载（它们的结果行没有 `part=`）。所有模块加载完后，再读取 `runtime_checks` 声明的路径。
- **超时规则**：每次启动的看门狗是 `--timeout`（默认 120 秒）加上这次启动要 insmod 的模块数（含重放）乘 2 秒。510 个模块约 1140 秒，这个上限只在有模块卡死时才会用到。
- **结论**：每个模块一个结论：
  - `loaded`：rc 0；
  - `blocked`：rc 0 且内核日志里有这个模块名的一行 `expect.modules_not_loaded.logs.<名>` 日志，也就是预期这个名字的插件的日志行；别的插件的日志行不算；
  - `rejected`：加载器拒绝，原因按内核日志判断（日志行以 `<模块名>: ` 开头，只算本模块的窗口），符号取自日志：`crc-mismatch`（`disagrees about version of symbol`，以及 `Unknown symbol X (err -22)`：**6.1 把 CRC 不符同时打印成这两行，真缺符号是 `err -2`**）、`unknown-symbol`、`duplicate-export`（`exports duplicate symbol`）、`vermagic-mismatch`（`version magic`）、`protected-export`、`signature`（`ENOKEY` / `EKEYREJECTED`）、`already-loaded`（`EEXIST`）、`invalid-format`（`ENOEXEC` 没有别的日志）、`provider-unavailable`（见下）；
  - `init-failed`：加载器放行，模块的 init 函数返回错误，原因记 errno（busybox 的 insmod 只给文字，工具按文字还原：`ENODEV`、`ENXIO`、`EPROBE_DEFER`（`Unknown error 517`）、`EINVAL`、`ENOMEM`、`EIO` 等）；没有硬件时多半如此，**不算失败**；
  - `crashed`：内核崩溃，或模块的 init 在 guest 里卡死被杀（rc 124 / 137 / 143，原因 `hung`）；
  - `skipped`：在模块集的 `qemu_skip` 里；`not-run`：没轮到（重启次数用完）。
- **`provider-unavailable`**：一个模块 insmod 报 `Unknown symbol`，而缺的符号全部由本次运行里崩溃、init 失败、被跳过、没运行、重放失败的模块导出，就记为 `rejected`，原因 `provider-unavailable`。这是没有硬件的直接后果（例如 `net_utils.ko` 的 init 返回 `ENODEV`，模块被卸掉，依赖它的 `net0.ko` 就缺符号），静态检查看不到。这类不计入失败，也不和静态检查对照。
- **崩溃后继续**：一次启动没有到 `LUNAR-DONE`（panic、oops、`Unable to handle kernel`、看门狗超时）就判为崩溃。责任模块按这个顺序找：Oops 里 `pc :`、`lr :` 行末的 `[模块名]`，再是 `Call trace:` 里第一个带 `[模块名]` 的行（模块的内核线程可能在 insmod 返回之后才崩，`mi_cam` 就是这样，此时最后一个 `LUNAR-BEGIN` 的模块是无辜的）；都没有就是最后一个 `LUNAR-BEGIN` 的模块。责任模块记为 `crashed`，从下一个序号重启（责任模块不是最后一个 BEGIN 且最后那个还没有 RESULT 时，从最后那个重新开始）。重启次数上限 10，用完后剩下的记 `not-run`。同一个 initramfs 复用（基础归档不变，每次只在后面拼一个只含 `/lunar/replay` 的小 cpio；内核支持拼接的 newc）。
- **依赖重放**：重启后之前加载过的模块不在了，后面依赖它们的模块会缺符号。办法：每次启动开头，把前面各次启动里结论是 `loaded` 的模块（不含已崩溃的）按原顺序静默 insmod 一遍（`/lunar/replay`，输出丢弃，不计入结果）；重放失败的模块打印 `LUNAR-REPLAY-FAIL seq=N`，从重放清单里去掉，它导出的符号算"不可用"，依赖它的模块同样归为 `provider-unavailable`。已知近似：重放不会复现模块加载时的全部状态（例如依赖于启动时序的探测），崩溃模块自己的副作用也没有了。
- **模块集自带的跳过列表（`qemu_skip`）**：`meta.toml` 里可选的 `qemu_skip`，字段 `module`（模块名，不带 `.ko`，`-` 和 `_` 等价）、`reason`（必填）和 `reviewed`（可选，`YYYY-MM-DD`，最近一次对着 QEMU 运行核对这一条的日期；别的写法在任何读这份 `meta.toml` 的地方都报错），不能重复，未知字段报错。旧的 `meta.toml` 没有它照常读取。它跟着模块集走（`modules pack` / `import` 原样带上，不属于需要核对哈希的文件）。已取到的机型数据仓提供这个模块集时，用数据仓 `meta.toml` 里的 `qemu_skip` 替换本机副本里的（docs/zh-CN/spec/devices.md）。`verify qemu --modules` 开始时按模块名把它展开成各分区里同名模块（不含被同名模块遮蔽的那份）的跳过条目：不 insmod，结论 `skipped`，依赖它的模块归为 `provider-unavailable`，不计入崩溃、失败和退出码，不参与与静态检查的对照。报告多一个 `skipped` 列表（分区、文件、原因），终端也列出，找不到对应模块的条目写进 notes。静态检查不受影响。崩溃的模块在报告和终端里给出可以直接粘贴的 `qemu_skip` 建议条目，`reviewed` 为运行当天，**工具不会自动写入**。用来记录模拟器本身的限制（例如 `oplus_bsp_close_loop` 读 AMU 寄存器，QEMU 不实现 AMU），所以放在模块集里，按模块集、不按构建：严格构建下加载器会拒绝的模块，跳过它会失去那条证据，所以旧固件 `aurora-OS3.0.300.3.WNACNXM` 没有条目。没有数据仓提供的模块集用 `lunar modules qemu-skip <模块集> list`、`add <模块> --reason <原因>`、`remove <模块>` 编辑（直接改本地 `LUNAR_HOME/modules/<模块集>/meta.toml`，也可以手工编辑 `qemu_skip`）。数据仓里的模块集 `add`、`remove` 以 `moduleset.data_repo` 报错，改数据仓里的 `<flavor>/<模块集>/meta.toml`，不需要新归档。
- **和静态检查对照**：每个模块一个 `agreement`：静态 pass / forced-pass ↔ 运行时 `loaded` / `init-failed` / `blocked` 一致；静态 blocked ↔ `blocked`；静态 fail ↔ `rejected` 且原因对得上（静态的 missing-symbols / provider-not-loaded / provider-blocked / missing-deps / dependency-failed 对应 `unknown-symbol`，crc-mismatch 对应 `crc-mismatch`，`invalid-format` 对 crc / vermagic / duplicate 都算对得上）一致；其余都是 `inconsistent`，列出两边的原因。`crashed`、`skipped`、`not-run`、`provider-unavailable` 无法比较，单独计数（`not-compared`）。
- **判定和报告**：退出码 3：`modules.load` 里有模块 `rejected`（不含 `provider-unavailable`）或 `crashed`；内核黑名单里的模块没有被拦截（返回非 0，或没有日志）；最后一次启动的基础检查失败（和只启动模式同一套：`uname`、`/sys/kernel/lunar/*`、特性模块的 insmod、没有 panic、到了 `LUNAR-DONE`）。`init-failed` 不算失败。报告写 `dist/<id>/verify/qemu-<模块集>.json`：每次启动一项（起始序号、重放个数、超时、用时、结束方式、guest 内存）、每个分区各结论的数量、拒绝原因和符号的排行、崩溃列表（含建议的 skips 条目）、对照结果、每个模块的详情。串口日志每次启动一个文件 `qemu-<模块集>-boot<N>.log`，`qemu-<模块集>.log` 是它们的拼接。
- `vendor_boot/gunyah_qcom.ko` 的 init 执行 SMC；QEMU virt 没有 EL3 固件，会报未定义指令 Oops。`vendor_dlkm/mi_cam.ko` 的 `CAM_SCHED` 内核线程读取 PMU 数据，可能在 insmod 返回后崩溃。强制加载绕过 CRC 拒绝，但用旧 `kmalloc_caches` 布局编译的模块仍需在真机上验证。




**zram 检查（插件 `zram-stress`）**：给内建 zram 的特性（如小米 profile 的 `oems/xiaomi/mm/zram/extm`）用的压力检查，zram 专用代码在 Rust 插件 `zram-stress` 里，`cargo` 入口由 lunar 构建（[构建链插件](plugins.md)）。这个插件是维护者自用的，不公开。用法 `lunar plugin run zram-stress <BUILD> -- --mode swap|writeback|zgroup|vm [--engine] [--compare <运行目录>] [--timeout <秒>]`。插件经服务命令 `lunar qemu run` 启动（`--extra-timeout 300`，writeback 和 zgroup 模式另加 `--cmdline "brd.rd_nr=1 brd.rd_size=262144"`），插件的 init 段 `section.sh` 执行以下步骤：`zram0` 设 256 MB 做交换；挂 cgroup v1 memory 控制器（6.12 要 `MEMCG_V1=y`，GKI 默认开），新建限额 64 MB 的组把自己移进去，往 tmpfs 写 busybox 本体重复 40 遍的文本、48 MB 随机数据、32 MB 零页，迫使页面换进 zram；读回比对 md5（压力下一次、`swapoff` 之后一次），最后 `reset`。writeback 模式把 `/dev/ram0`（256 MB）设成 `backing_dev`，`idle all` 后 `writeback idle`。

`zgroup` 模式检查 zram 的内存 cgroup 写回（zgroup）到后备设备，需要带这项扩展的 zram 特性，公开特性里没有。它在 `disksize` 之前经 `/dev/zram-control` 把 `/dev/ram0`（128 MB）设成 zgroup 后备设备。辅助程序（插件的 `guest/zgctl.c`，运行时在宿主上编译）在一个内存 cgroup 里填页、换出，等测试通知再校验；每个场景用自己的内存 cgroup。每种构建都跑一次往返：同步写回、读回、校验数据。特性的调试构建能让写回和读回路径停在闸门上直到测试放行，还能一次性注入故障；有闸门时另跑八个竞争和 I/O 出错场景，每个场景只在闸门显示有线程停住之后才动作，没有一步靠定时 sleep。产品构建没有闸门，这八项检查记为跳过。宿主需要带 aarch64 目标的 clang（`LUNAR_ZRAM_STRESS_CC`，默认 `clang`）和 `ld.lld`，缺了插件拒绝运行（退出码 4）。检查项是各设置步骤的 `zram.zgroup.<步骤>`、每个场景一项 `zram.zgroup.<场景>`、`zram.zgroup.gate_timeout`（停住的线程等满 60 秒放弃）、`zram.zgroup.alive`，以及下面的内核问题与完成检查。

`vm` 模式检查任何 zram 后端都要守住的换出行为，不需要扩展。它把 `zram0` 设成 256 MB 交换，用 zgroup 模式的辅助程序（宿主要求相同）跑七个场景，每个 1024 页：

- `fingerprint`：一组固定的页（零页、同值页、不可压页、可压页）换出后一直持有，测试趁这时读 `mm_stat`。`same_pages`、`huge_pages`、`orig_data_size` 要等于这组页算出来的数。6.12 起交换核心不把全零页写进设备，两种计数都认。`compr_data_size` 要装得下不可压页，且小于 `orig_data_size`。
- `fork`：两个子进程共享交换项，一个改写一半页，另一个子进程和父进程读到的必须还是原样。
- `free`：对已换出的页做 `MADV_FREE`，页要丢掉（既不在内存也不在交换里），读出来是零。
- `zap`：解除一半页的映射，zram 收到的槽释放通知（`notify_free`）要等于这个数，误差不超过一个 CPU 的交换槽缓存（64）。
- `held_swapoff`：进程把所有页都放在交换里时 swapoff，再 swapon，页要完好地回来。
- `mthp`：64 KiB 匿名大页换出、读回、再换出，再跨大页边界释放一段。只有没有任何失败、而内核没有 64 KiB 这一档、一个这样的大页都没分配、或换出时全部拆成小页时，才记为跳过。
- `churn`：每个 CPU 两个绑核的工作进程同时换出、fork 读进程、释放、解除映射、退出。每页都要进交换并读对，`notify_free` 和换出页数相差不超过每 CPU 128。

`--compare <运行目录>` 另外要求 fingerprint 的 `orig_data_size`、`compr_data_size`、`same_pages`、`huge_pages` 和之前一次 vm 运行相同，用来比两个构建或两个 zram 后端。检查项是各设置步骤的 `zram.vm.<步骤>`、每个场景一项 `zram.vm.<场景>`、`zram.vm.alive`、带 `--compare` 时的 `zram.compare.<计数>`，以及下面的内核问题与完成检查。

`--engine`（swap、writeback、vm 模式）给提供原版 memcomp 节点的 zram 后端加检查。`/sys/kernel/mm/memcompress` 和 `/sys/kernel/mm/memcomp` 各自只能有 `compressor`、`events`、`stat` 三个文件，权限都是 0444，格式照原版。`events` 要按原顺序列出 71 个原版键，每个键的数字符合它的 printf 类型；键表在插件的 `memcomp-events.txt` 里。两个目录的 `stat` 和 `compressor` 要相同，`compressor` 要是 zram0 当前选的算法。静止时两个 `stat` 都要等于 `mm_stat` 前三列，`samefill_pages`、`raw_pages` 要等于它的 `same_pages`、`huge_pages`。`debug_stat` 最后一行的第二个数（`miss_free`）必须保持 0。vm 模式下，最后一次 swapoff 之后 `orig_data_size`、`compr_data_size`、`same_pages`、`huge_pages` 要回到 swapon 之后的值（`zram.vm.empty`）。检查项是 `zram.engine.<目录>.files|stat|compressor|events`、`zram.engine.same_values`、`zram.engine.rest`、`zram.engine.miss_free`。zgroup 模式不接受 `--engine`，`--compare` 只用于 vm 模式。
- **判定**（插件结果的检查项 = 标准启动检查 + 以 `zram.` 开头的检查，任何一项失败退出码 3）：zram0 存在（不存在说明 zram 不是内建，模块形态不加载）；每一步返回 0；交换用量至少 16 MB、`mm_stat` 的 `orig_data_size` 至少 8 MB；writeback 模式下 `bd_stat` 第一项（后备设备上的页数）大于 0；加载时每个可读的 sysfs 属性都能读（reset 后只记下读不了的名字，不算失败：设备没初始化时有的属性按设计返回错误，ExtM 的 `idle_stat`、`new_stat`、`pages_life`、`time_list` 就是这样）；6 次 md5 比对全部一致（空值不算一致）；从 `lunar-zram-begin` 标记到结束，串口和 `dmesg` 里都没有 `BUG:`、`WARNING:`、`Oops`、`Call trace:`、RCU 卡顿、hung task、`Decompression failed`；脚本走到 `LUNAR-ZRAM end`。

- **报告**：插件运行目录 `dist/<id>/plugins/zram-stress/<时间>/` 里有 `section.sh`、`qemu.json`、`qemu.log`、`result.json`（`metrics`：`swap_used`、`orig_data_size`、`compr_data_size`、`mem_used_total`、writeback 模式的 `bd_count`、读到时的 `miss_free` 和 `notify_free`（来自 `debug_stat`、`io_stat`）、`qemu_seconds`，zgroup 和 vm 模式另有场景报出的每个数 `<模式>.<场景>.<字段>`，vm 模式另有 `stored_after_swapoff`（最后一次 swapoff 后的 `orig_data_size` 减去 swapon 后的值）；`notes`：`mm_stat` / `bd_stat` 原文、内核告警行）和 `run.json`。`verify/qemu-boot.json` 不再有 `zram` 对象，插件也不会覆盖它。`lunar build` 结束时的启动检查不跑它（profile 不能悄悄改变启动检查的内容），要在构建后单独执行。

**`lunar build` 接入**：`lunar build` 在构建、KMI 检查和打包都完成之后，默认用同一个执行器、同一套并发策略再做一次只启动模式的检查（和 `lunar verify qemu <构建>` 相同的代码，默认 120 秒超时）。
- **记录**：结果写进 `build.json` 的 `qemu_boot`：`status`（`passed` / `failed` / `skipped` / `error`）、`reason`（跳过或出错的原因）、`seconds`、`runner`、`qemu`（版本）、`smp`、`failed_checks`、`report` / `log`（相对构建目录，`verify/qemu-boot.json` 和 `.log`）。`lunar build --json` 的输出里也有 `qemu_boot`。结束摘要多一行 `qemu boot`；失败时再加一句"构建和 AK3 包已经生成，但启动检查失败"，并给出报告路径和退出码。之后的 `lunar package` 不会丢掉这个字段。
- **开关**：命令行 `--no-qemu` 关掉这一次；`lunar.toml` 的 `[qemu] boot_after_build`（默认 `true`，可省略）关掉全部。没有 profile 级的开关：启动检查对所有 6.1 profile 的意义一样，允许 profile 自己关掉就等于允许它悄悄绕过验证。需要关就改配置或在命令行上写出来。`--require-qemu`（和 `--no-qemu` 互斥）：启动检查跑不起来时让构建失败。它也盖过配置里的 `false`。
- **退出码**：KMI 检查失败是 2，优先于启动检查（KMI 失败时仍然跑启动检查，结果有参考价值，但不改变退出码；这种情况下没有 AK3 包）。KMI 通过时：启动检查判定失败（panic、超时、版本串或 `/sys/kernel/lunar/*` 与构建记录不符）是 3，沿用"验证失败"的约定；启动检查没能跑起来（QEMU 起不来、busybox 下载失败）是 1。其余是 0。两种非 0 的情况下构建目录和 AK3 包都已经生成，输出会写明。
- **宿主执行器没有 QEMU**：宿主 PATH 里没有 `qemu-system-aarch64` 时不让构建失败，记 `skipped`，原因写明并提示 `--require-qemu`；加了 `--require-qemu` 才是 `error`（退出码 1）。容器执行器用镜像里的 QEMU，没有这个问题。
- 第一次运行下载 busybox，之后使用缓存。

## 从内核镜像读信息（`lunar kernel inspect`）

`lunar kernel inspect <boot.img|Image> [--json] [--compare <BUILD|目录>]`，输入是 boot 镜像（头 v3 / v4，内核按 [提取与保管真机模块](#提取与保管真机模块) 的办法解压）或裸 arm64 Image（明文、gzip、lz4 legacy）。读出：

- **版本横幅**（`Linux version …` 整行）、内核版本串和 KMI。
- **内嵌配置**：`IKCFG_ST` 到 `IKCFG_ED` 之间是 gzip，解出完整 `.config`（popsicle 2372 个已设置项里能找到 6 个小米项）。
- **kallsyms 全部符号**（地址、类型、名字）。裸 Image 没有节表，定位办法：先找 `kallsyms_token_table`（256 个 NUL 结尾的 token，其中 `0`…`9` 是单字符，用这 11 字节的锚点搜索，起点向前推 48 项，再用后面的 `kallsyms_token_index`（256 个 u16）逐项校验），再在它前面按 8 字节对齐向前找 `kallsyms_num_syms`（u32，后面 4 字节补零），顺着 `kallsyms_names`（`scripts/kallsyms.c` 的格式：长度用 1 或 2 字节的 ULEB128，后面是 token 编号，展开后第一个字符是类型）解析，用 `kallsyms_markers`（每 256 个符号一个偏移）逐项校验，再按 `markers` 之后到 token 表之间有没有 `kallsyms_seqs_of_names`（每符号 3 字节）判断布局。`kallsyms_offsets`（i32）和 `kallsyms_relative_base`（u64）有两种位置：6.1 在 `num_syms` 之前（offsets、relative_base、num_syms、names、markers、seqs_of_names、token_table、token_index），6.12 在 token_index 之后；两种都读，选偏移序列更接近单调的那种。地址 = relative_base + 偏移（偏移为负是绝对 percpu 符号：relative_base − 1 − 偏移）。`_text` 的地址就是 Image 文件偏移 0。
- **导出符号和 CRC**：从 kallsyms 里查 `__start___ksymtab`、`__stop___ksymtab`、`__start___ksymtab_gpl`、`__stop___ksymtab_gpl`、`__start___kcrctab`、`__start___kcrctab_gpl`。arm64 的 `kernel_symbol` 是 12 字节的 PREL32：value、name、namespace 各 4 字节，都是相对这个字段自己地址的偏移。名字是 `__ksymtab_strings` 里的 C 字符串。**CRC 在这些内核里是明文 u32**（不是相对偏移），第 i 个条目对应 `__kcrctab[i]`。
- **Rust crate 哈希**：从 kallsyms 和导出名里按 v0 修饰（`_RNv…Cs<哈希>_<长度><crate 名>…`）取出各 crate 的哈希（`CsdfZWD8DztAw` 之类）。

`--json` 给全部内容（配置映射、全部符号、全部导出）；终端只打印摘要。

`--compare` 和我们的一次构建（`dist/` 里的 build id、profile 名，或含 `Image`、`vmlinux.symvers`、`System.map` 的目录；配置取构建目录的 `.config`，没有就用它 `Image` 里的内嵌配置）对比：配置项只在原厂（"我们的配置完全没有这个选项"标为厂商新增的线索，是启发式；另分"我们里关着"）、值不同、只在我们；原厂多导出的符号；两边都导出但 CRC 不同的符号；两边导出集合里只在我们这边的数量；原厂 kallsyms 里有、我们 System.map 里没有的函数。比较时 Rust 符号名里的 crate 哈希先去掉（否则哈希不同会让所有 Rust 符号都对不上），函数名去掉 `.llvm.N`、`.cold`、`.part.N`、`.constprop.N`、`.isra.N` 后缀，忽略 `.cfi_jt` 和 `__CortexA53843419_*`。

aurora 300.3 修改了内核结构体，所以它的模块和官方 ACK 不兼容。popsicle 原厂开了 `TRIM_UNUSED_KSYMS`，只导出 ABI 列表里的符号。对照我们的 6.12 构建，Rust 哈希归一化后，原厂没有多导出符号，也没有 CRC 差异。原厂配置含 `XIAOMI_*`、`MI_SCHED_EXT`、`MI_SCX_PERFETTO_TRACK`、`F2FS_VIP_FILE`、`F2FS_FS_HYBRID_UFS`、`BLOCK_HYBRID_UFS`、`SCSI_DISCARD`、`SCSI_FASTDISCARD`、`MODULE_SIG_PROTECT`、`MODULE_SCMVERSION`，我们的 `.config` 没有这些项。原厂还开了 `TRIM_UNUSED_KSYMS`、`LOCALVERSION_AUTO`，我们的构建关着。内联策略和编译选项的差异会让 kallsyms 对比噪声过大，无法据此判断小米新增的函数。




`lunar modules extract` 有 boot 输入时顺便把原厂配置存成 `stock.config`，在 `meta.toml` 里记 `[stock_kernel]`（横幅、配置项数、`config_sha256`）；`modules pack` / `import` 把它当作归档的一个条目（没有它的旧模块集归档不变）。

## android15-6.6 与真我 GT 7 Pro 原厂固件（`RMX5010-16.0.9.400`，ogki）

- 原厂内核 `6.6.89-android15-8-g7e1f3c083cc6-abogki467167594-4k`（KMI `android15-6.6:8`，clang 11368308，也就是 r510928 基础加 PGO/BOLT/LTO，2025-12-08 构建），1066 个模块（system_dlkm 96、vendor_boot 513、vendor_dlkm 457），原厂配置 6174 项，导出 8831 个。我们用 `android15-6.6-2025-06_r39`（6.6.89，SUBLEVEL 和原厂相同；r39 是 ACK 里 6.6.89 的最后一个 tag）。
- 构建：源配置新增 `signing_key = "module_signing-android15-6.6"`（和 6.1 的密钥分开，理由见 [构建流水线](build.md#构建流水线) 的模块签名密钥）、符号表加 `abi_gki_aarch64_xiaomi2`；6.6 用 genksyms，不需要 6.12 的 `KBUILD_GENDWARFKSYMS_STABLE`、`RUSTC_FORCE_RUSTC_VERSION`，也没有 Rust。构建导出的 CRC 与官方 STG（`android/abi_gki_aarch64.stg`）一致。构建删除 `android/abi_gki_protected_exports_aarch64`，并应用黑名单补丁。
- 原厂相比 ACK r39 没有多导出符号，也没有导出 CRC 差异。原厂开了 `TRIM_UNUSED_KSYMS`，配置增加了 `CONFIG_HMBIRD_SCHED=y` 和 `MODULE_SCMVERSION`、`UAPI_HEADER_TEST`、`UNUSED_KSYMS_WHITELIST`、`CC_CAN_LINK*` 等构建环境项。原厂 kallsyms 里有我们的 System.map 没有的 hmbird 调度函数（含 slim_walt），没有 f2fs、erofs、mm 方面的新增函数；这只比较函数名，看不出函数体的改动。真我公开的 AndroidB 树在 f2fs 上没有 OEM 私有改动。
- vendor 的 `oplus_bsp_zsmalloc.ko` 把 zs_* 符号改名成 `*_oplus`，唯独 `zs_lookup_class_index` 和 GKI `zsmalloc.ko` 同名导出。两个都加载时内核（`verify_exported_symbols()`）拒绝后加载的那个，导致 `oplus_bsp_hybridswap_zram`、`oplus_bsp_zram_opt`、`oplus_bsp_fg_protect`、`oplus_exit_mm_optimize` 连锁失败。高通 `vendor_modprobe.sh` 在没有 vendor 依赖者时不加载 GKI 的 `zsmalloc`/`zram`，所以冲突不存在（见 [静态检查（主关卡）](#静态检查主关卡)）。真机行为未验证；可检查 `dmesg | grep "duplicate symbol"` 和 `lsmod | grep -E "zsmalloc|zram"`（预期没有 GKI 模块）。

- `oplus_bsp_close_loop.ko` 读取 AMU 活动监视器寄存器 `AMEVCNTR01_EL0`。QEMU 没实现 AMU，会报 Undefined instruction。模块集 `RMX5010-16.0.9.400` 的 `meta.toml` 里带一条 `qemu_skip` 跳过它（见 [QEMU](#qemu) 的模块集跳过列表）。

- ogki 的导出 CRC 和 ACK 一致，所以 ogki 树本身不需要为 KMI 单独对齐。oplus 私有代码包括 hmbird 调度类和 oplus 的 `CONFIG_*`。

## 局限

QEMU 通过不等于真机能开机：设备树、真实硬件驱动都验证不到；CFI 的类型检查只在代码真正执行时才触发。真机测试仍然不可替代。
