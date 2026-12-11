# 构建

英文原文：[build.md](../../en/reference/build.md)，两者不一致时以英文版为准。

隔离的构建环境、特性怎么接入内核树，以及构建流水线。

## 隔离的构建环境

硬性要求：除了 `LUNAR_HOME` 和项目仓库本身，不写任何地方。不装系统包，不改 `~/.gitconfig` 等全局配置，不用 `/tmp`。

两种执行器，同一个接口：

**container**：本机有 podman，Actions 上有 docker。
- `assets/Containerfile`（编进 lunar）基于固定 digest 的 Debian 镜像，只放通用主机工具：git、make、bc、bison、flex、perl、python3、cpio、lz4、xz、zstd、zip、ccache、libssl-dev、libelf-dev、libdw-dev（6.12 起 gendwarfksyms 要 `dwarf.h`）、erofs-utils、e2fsprogs（debugfs）、qemu-system-arm（提供 qemu-system-aarch64）；initramfs 用的 arm64 busybox-static 不装进镜像，另取（[QEMU](validation.md#qemu)）。
- 和分支相关的工具链（clang、Rust、build-tools、kernel-build-tools）**不进镜像**，从 `cache/toolchains` 只读挂载进去，按源切换。
- 路径固定：源码工作树挂载到 `/lunar/src`，输出目录固定为 `/lunar/out`，工具链和 ccache 也挂到固定位置。每次构建的绝对路径都一样（原因见 [固定路径、前缀映射和 ccache](#固定路径前缀映射和-ccache)）。
- podman 用 `--root $LUNAR_HOME/podman/storage --runroot $LUNAR_HOME/podman/run`，镜像和容器数据都落在 `LUNAR_HOME` 里，不碰 `~/.local/share/containers`；`--userns=keep-id` 让调用者拥有产物。
- 构建阶段加 `--network=none`：联网只发生在 fetch，构建本身断网，杜绝构建脚本偷偷下载东西。
- QEMU 也在容器里跑，保证本地和 Actions 结果一致。

**host（备用）**：没有容器时用。
- `env -i` 清空环境，PATH 只包含工具链目录和 `$LUNAR_HOME/hostbin`（白名单里的主机工具的符号链接，类似 Kleaf 的 hermetic tools）。
- 主机程序（`scripts/` 下那些）用预编译 clang 加 glibc 2.17 sysroot 编译（kernel-build-tools 是 musl 布局的 6.18 除外，见下两条），减少对宿主 libc 的依赖。sysroot 里有没有 sign-file、extract-cert 需要的 openssl 头文件还未验证，没有就由 `lunar doctor` 报出缺什么。
- 路径不固定（工作树在 `work/<build-id>/src`），只能靠前缀映射去掉绝对路径；6.12 和 6.18 的 CRC 不受影响。
- 主机程序（fixdep、extract-cert、resolve_btfids 等）用 `HOSTCFLAGS` / `HOSTLDFLAGS` 指向 `host-sysroot`（glibc 2.17）和 kernel-build-tools 的头文件与库，不用宿主的 glibc。例外：kernel-build-tools 是 musl 布局时（6.18，[toolchains.toml](sources.md#toolchainstoml)）不设这两个变量，主机程序用宿主的编译默认值和宿主的 libelf/libdw/OpenSSL，和容器执行器一样。宿主 glibc 太新（下面 2.44 的例子）时 6.18 要改用容器执行器：宿主是 glibc 2.44 时，clang 17 拒绝 6.1 的 `tools/lib/bpf/libbpf.c`（新 glibc 的 `strstr` 返回 `const char *`，`-Werror` 报"discards qualifiers"）。具体参数：`--sysroot=<host-sysroot>/sysroot -I<kernel-build-tools>/include`，链接时 `--sysroot`、`-B`/`-L <host-sysroot>/lib/gcc/x86_64-linux/<ver>`、`-L <host-sysroot>/x86_64-linux/lib64`、`-L <kernel-build-tools>/lib64`、`-Wl,-rpath`（同一目录）、`-fuse-ld=lld`。容器执行器用镜像自带的 Debian glibc，不加这些参数。
- 只有 host 执行器会设 `CCACHE_IGNOREOPTIONS=-ffile-prefix-map=*` 和 `CCACHE_NAMESPACE=host-prefix-map-<N>`：host 的路径随 build-id 变化，前缀映射参数的文本会进 ccache 的哈希，不忽略的话每次构建都全部未命中。映射目标固定是 `.`，忽略它不影响输出内容。代价是命中的缓存对象可能是旧参数编出来的。所以凡是改动前缀映射的传法，必须递增 `crates/core/src/build/pipeline.rs` 的 `HOST_CCACHE_NAMESPACE`（命名空间进哈希，旧条目作废）。容器的路径固定，参数文本不变，不需要这些。
- host 执行器还会把 AutoFDO profile 换成固定路径：6.12、6.18 的源配置写 `CLANG_AUTOFDO_PROFILE = "$(srctree)/gki/aarch64/afdo/kernel.afdo"`，展开后是 `work/<build-id>/src/...`，`-fprofile-sample-use=<路径>` 的文本进 ccache 哈希，每次构建全部未命中。构建时把 profile 拷到 `LUNAR_HOME/cache/afdo/<sha256 前 16 位>.afdo`，传给 make 的是这个路径；`build.json` 的 `make_vars` 仍记源配置里的写法，基线判断不受影响。不能用 `CCACHE_IGNOREOPTIONS` 忽略这个参数：忽略后 ccache 连 profile 内容也不再哈希，换了 profile 甚至去掉参数都会命中旧对象。

两种执行器统一的环境变量：
- `TMPDIR=<work>/tmp`、`HOME=<work>/home`、`LANG=C.UTF-8`、`TZ=UTC`；
- `SOURCE_DATE_EPOCH=<源码提交时间>`、`KBUILD_BUILD_TIMESTAMP=<同上>`、`KBUILD_BUILD_USER=<name>`、`KBUILD_BUILD_HOST=<name>-build`（`<name>` 是生效的 `[release] name`，基线取 `lunar.toml` 的），让产物可复现，也不带本机信息；
- ccache 相关变量（[固定路径、前缀映射和 ccache](#固定路径前缀映射和-ccache)）；
- 不设 `BUILD_NUMBER`（否则版本串末尾会多出 `-abNNN`，[内核版本串（uname -r）](versions.md#内核版本串uname--r)）；
- `LIBCLANG_PATH=<clang 组件>/lib`（Kleaf 也这样设）：bindgen 运行时加载 libclang，不设时 clang-sys 优先挑带版本号的系统库（例如 `/usr/lib/llvm-18/lib/libclang-18.so`），而不是预编译 clang 不带版本号的 `libclang.so`。libclang 18 不认 6.18 的 `-Wno-unterminated-string-initialization`，绑定生成失败。容器里没有系统 libclang，本来就用预编译的那份，所以对容器执行器没有变化。

工具链版本一律用源码树里写的版本（clang、Rust 从常量文件读，按 prebuilts 分支下载）。旧源码树（legacy）里改过的 clang 版本、第三方构建仓库自己挑的版本都不沿用。

### 容器执行器的实现

镜像：`assets/Containerfile` 基于 `docker.io/library/debian:trixie-slim@sha256:a717a334…`（Debian 13，多架构 index 的 digest），`--no-install-recommends` 装 bash、bc、bison、ca-certificates、ccache、cpio、e2fsprogs、erofs-utils、flex、git、gzip、kmod、libc6-dev、libdw-dev、libelf-dev、libgcc-14-dev、libssl-dev、lz4、make、openssl、perl、python3、rsync、xz-utils、zstd，最后清掉 apt 列表。`e2fsprogs`（`debugfs`）和 `erofs-utils`（`fsck.erofs`）用来解 ext4 / erofs 镜像（[提取与保管真机模块](validation.md#提取与保管真机模块)）。没有 `certs/signing_key.pem` 时内核用 `openssl` 生成密钥；`libc6-dev` 和 `libgcc-14-dev` 提供预编译 clang 编译、链接主机程序要用的 libc 头文件、crt 和 libgcc。libssl-dev 的这些依赖只是 Recommends，`--no-install-recommends` 把它们排掉了。镜像里没有任何工具链。Debian 软件包没有固定快照日期，同一个 Containerfile 在不同日期构建出的包版本可能不同。

镜像引用：`localhost/<image>:<Containerfile 的 sha256 前 12 位>`，Containerfile 变了标签就变，旧镜像留在存储里（以后由 `lunar clean` 处理）。

podman 的隔离：每次调用都带这些全局参数和环境，状态全部落在 `LUNAR_HOME/podman/`：
- `--root`、`--runroot`、`--tmpdir` 指到 `podman/{storage,run,tmp}`；`--storage-driver` 取 `[container] storage_driver`；`--events-backend file`（默认的 journald 会写系统日志）；
- `--cgroup-manager cgroupfs`：默认的 systemd 管理器会在 `$XDG_RUNTIME_DIR/systemd/transient` 里留下 scope 单元文件；
- `--runtime-flag root=<run>/runc`：runc 的状态目录默认在 `$XDG_RUNTIME_DIR/runc`；
- `CONTAINERS_CONF`、`CONTAINERS_STORAGE_CONF`、`CONTAINERS_REGISTRIES_CONF` 指到 `podman/conf/` 里生成的文件（日志驱动 k8s-file、事件 file、`image_copy_tmp_dir`、不设未限定的镜像仓库搜索列表），`TMPDIR` 指到 `podman/tmp`；
- `XDG_DATA_HOME`、`XDG_CACHE_HOME`、`XDG_CONFIG_HOME` 指到 `podman/xdg/`：不设的话 containers/image 会把 blob 缓存写进 `~/.local/share/containers/cache`；
- 清掉 `CONTAINER_HOST`、`CONTAINER_CONNECTION`、`REGISTRY_AUTH_FILE`、`STORAGE_DRIVER`、`DOCKER_HOST` 等会把 podman 引到别处的环境变量。

构建镜像：`podman build --network=host --force-rm`。联网只在这一步；podman 默认的 pasta 网络需要 `/dev/net/tun`，所以构建用主机网络。

运行：`podman run --rm --pull=never --userns=keep-id --security-opt label=disable --log-driver=none --network=none|host --workdir … --volume … --env …`，`--pull=never` 保证运行时绝不联网拉镜像；环境变量全部用 `--env` 显式传入，不带宿主环境。允许联网的运行同样用 `--network=host`。`label=disable` 是因为挂载的路径是任意宿主目录，无法重新打 SELinux 标签。挂载点：`/lunar/src`（只读）、`/lunar/out`、`/lunar/toolchains/<组件>`（只读）、`/lunar/ccache`、`/lunar/home`、`/lunar/tmp`、`/lunar/hostbin`（只读）。宿主路径含 `:` 或 `,` 时拒绝运行。

`engine = "docker"` 暂不支持，直接报配置错误；`auto` 在 podman 可用时选 podman。

### 工具来源与 hostbin

两种执行器的 PATH 结构一致：工具链的 `bin/`（clang、rust-toolchain 等，按挂载顺序）在前，其次是 hostbin，最后（仅容器）是镜像自己的系统 PATH。

- build-tools 和 kernel-build-tools 的 `bin/` 不整体放进 PATH，只把挑选的几个程序链接进 hostbin：build-tools 的 `make`（GNU Make 4.3）、`m4`、`flex`，kernel-build-tools 的 `pahole`（v1.23，GKI 的 BTF 需要）。
- **build-tools 的 `bison` 不用**：它找数据目录 `common/bison/m4sugar`（在 prebuilts/build-tools 的 `common/` 下，不在我们下载的 `linux-x86/` 子目录里），一跑文法就报找不到 `/nonexistent/common/bison/m4sugar/m4sugar.m4`。bison 用主机（容器里是镜像的 bison 3.8.2）。6.1 的 kconfig 带有预生成的 `*.c_shipped`，一般用不到。
- host 执行器的 hostbin 另外链接一份主机工具白名单（`HOST_TOOLS`：sh bash awk sed grep find sort xargs tar gzip xz zstd lz4 cpio perl python3 bc bison git ccache openssl rsync depmod 以及常用的 coreutils 程序），在 `/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin` 里找，找不到的在结果里作为警告列出。容器执行器的 hostbin 只有上面几个工具链程序，其余来自镜像。
- hostbin 目录是 `LUNAR_HOME/hostbin/<链接表摘要前 12 位>/`，内容由链接表决定，相同就复用，不同工具链互不覆盖；容器里把它只读挂到 `/lunar/hostbin`，链接指向 `/lunar/toolchains/…`。
- host 执行器用清空的环境启动（`env_clear`）：只有 PATH、`TZ=UTC`、`LANG=LC_ALL=C.UTF-8`、`HOME`、`TMPDIR` 加调用方传入的变量，lunar 在 `lunar mcp` 的 job 里运行时还有 `LUNAR_MCP_JOB`（job 靠它找到构建的进程；container 执行器传同一份环境）；调用方不能设 `BUILD_NUMBER` 和 `PATH`。路径是真实宿主路径，到 `/lunar/...` 的映射由编译器前缀映射参数完成。

### `lunar runner check`

在选定的执行器里跑一段 shell 脚本，源码目录是空目录（`work/runner-check/src`），不需要内核树。报告 `id -u/-g`（必须等于宿主）、clang / ld.lld / make / perl / python3 / bc / bison / flex / m4 / pahole / ccache / openssl / git 的路径和版本、out 可写、src 写入（容器必须被拒绝）、用工具链里的 clang 编译链接一个包含 `libelf.h` 和 `openssl/evp.h` 的程序、DNS 和 HTTP（容器必须不通）、HOME / TMPDIR / PATH / 环境变量名、`BUILD_NUMBER` 未设置。

另查 chroot（arm64 手机）可能缺的东西，因为里面只有挂进去的：机器（`uname -m`）；`/proc`（没有 `/proc/self` 就失败）；`/dev`（缺 `/dev/null`、`/dev/zero`、`/dev/urandom`、`/dev/fd` 就失败）；打开文件数上限（`ulimit -n`，低于 4096 警告：上限 1024 的 chroot 里并行链接用光过文件描述符）；`/tmp` 可写（警告：构建用 TMPDIR，但不认 TMPDIR 的宿主工具会失败）；cgroup 的 `memory.peak`（只作说明：没有它构建照常，只记 `peak_rss_kb`，host 执行器从来不读）；`LUNAR_HOME` 剩余空间（低于 50 GiB 警告，和 `lunar doctor` 一样）。不是 ok 的行带提示，表后打印。带 `--toolchain system` 时报告开头是系统工具链的检查（[系统工具链（`--toolchain system`）](#系统工具链--toolchain-system)）。

### 系统工具链（`--toolchain system`）

AOSP 的内核工具链只发 linux-x86。`platform/prebuilts/clang/host/linux-arm64` 和 `platform/prebuilts/rust-toolchain/linux-arm64` 有，但只在非内核分支（`mirror-goog-main-prebuilts`、`android17-qpr2-release`）上，版本也和任何内核分支钉的不同；`kernel/prebuilts/build-tools` 和 `platform/prebuilts/clang-tools` 没有 arm64 目录。所以 arm64 宿主（手机 chroot、arm64 runner）用自己装的工具链编，全局参数 `--toolchain system` 选它（默认 `lock`，也就是钉住的预编译包）。尚未在 arm64 宿主上验证。

- 只能配 host 执行器：`auto` 变成 `host`，`container`（来自 `--runner` 或 `general.runner`）报 `toolchain.system_needs_host`。
- 每个计划里的组件都有替身。clang：PATH 里第一个 `clang`，和同一套安装里的 LLVM 程序，先找真实 clang 旁边（Debian 的 `/usr/bin/clang` 解析到 `/usr/lib/llvm-<N>/bin/clang`），再找 PATH 里那个 clang 旁边，再找 PATH；`ld.lld`、`llvm-ar`、`llvm-nm`、`llvm-objcopy`、`llvm-objdump`、`llvm-readelf`、`llvm-strip`、`llvm-dwarfdump` 必须有，`clang++`、`llvm-link`、`llvm-size`、`llvm-symbolizer` 有就链。旁边有 `<名字>.real` 的程序是编译器包装（AOSP 的 clang、clang++ 运行 `<自己所在目录>/<名字>.real`），那个程序也一起链，所以 PATH 里放 AOSP 的 linux-arm64 预编译包也能用。clang-tools：PATH 里的 `bindgen`。rust 和 rust-toolchain：`rustc --print sysroot` 那个 sysroot 里的 `rustc` 和 `rustfmt`，不用 rustup 代理（代理按 HOME 和 `RUSTUP_TOOLCHAIN` 选工具链，换成执行器的 HOME 就找不到）；sysroot 里必须有库源码（rustup 的 `rust-src`），内核当 `RUST_LIB_SRC` 读。build-tools 和 kernel-build-tools：宿主的 make、m4、flex、pahole，这些组件缺席时 hostbin 本来就会链（[工具来源与 hostbin](#工具来源与-hostbin)）。host-sysroot 去掉：宿主程序用宿主的 libc 和 libelf、libdw、OpenSSL，和容器一样。
- 查找先走 PATH，再走 host 执行器的标准目录，所以放在 PATH 最前面的工具链优先（`PATH=/usr/lib/llvm-19/bin:$PATH RUSTUP_TOOLCHAIN=1.82.0 lunar --toolchain system build ...`）。
- 版本。clang 的 LLVM 主版本必须等于钉住的 clang 的，后者是预编译包 `AndroidVersion.txt` 的第一行（r536225 是 19.0.1，r584948c 是 22.0.1）。lunar 从装好的预编译包、`cache/toolchains/system/pinned/<目录名>.txt` 或锁定提交处的 gitiles 读，读到后缓存。锁里没有这一项或读不到文件时这项检查失败（`toolchain.pinned_version_unknown`，报成失败行）。其余 LLVM 程序的 `--version` 必须报同一个 LLVM 主版本（`LLVM version X.Y.Z`、`LLD X.Y.Z`，clang++ 是 `clang version X.Y.Z`）。必需的程序主版本不同或读不出版本就失败，可选的程序就警告并且不链。rustc 必须是钉住的 Rust 发行版 `1.N`：`1.82.0.p2` 接受任何 1.82.x，因为 Rust 的主版本永远是 1。源计划了 Rust 时必须有 bindgen，并且要输出 `bindgen X.Y.Z`。它的最低版本由内核自己查。源计划了 Rust 时，libclang 必须在真实 clang 旁边的 `lib` 目录里（是文件，或解析到文件的链接）。每个宿主替身都必须能跑 `--version`。`scripts/rust_is_available.sh` 不认 rustc、bindgen 或 libclang 时，Kconfig 会一声不吭地关掉 Rust，所以计划了 Rust 的源（不论用哪种工具链）在 defconfig 设了 `CONFIG_RUST=y`、没有片段设 `CONFIG_RUST`、最终 `.config` 里却没有它时，配置完就失败。报错里写了 `make LLVM=1 rustavailable`，它会打印内核给的原因。
- 任何一项失败都在取源码、编译之前停下，报 `toolchain.system_unusable`，列出每个失败行和提示。`lunar runner check --source <id> --runner host --toolchain system` 显示同样的行，并且照样挂上找到的部分。
- 找到的程序链进 `LUNAR_HOME/cache/toolchains/system/<hash>/<组件>/bin`，`clang/lib` 链到 libclang 目录，所以执行器和构建看到的是预编译包的布局：PATH 只有这些目录和 hostbin，`LIBCLANG_PATH` 是 `<clang>/lib`，签名检查运行 `<clang>/bin/llvm-dwarfdump`。`<hash>`（12 位十六进制）覆盖每个程序和宿主替身、它的链接目标、版本和大小，以及 libclang 文件和它们的大小，所以版本串不变的原地升级也会让它变。基线目录和 ccache 目录里用它代替工具链哈希，所以系统工具链有自己的 KMI 基线（用它编）和自己的缓存，系统工具链变了就换新的（ccache 的 `compiler_check = content` 仍然哈希编译器本身）。官方 STG 照样核 CRC，编译器带来的 CRC 变化照常让 KMI 检查失败。模块组的 msm 缓存键用 `system-<hash>`，并拿 msm 树的 `CLANG_VERSION` 和钉住的版本比（系统 clang 的主版本已经和它对上）。
- `build.json` 以 `schema_version`（2）开头，字段改名或改含义时升版本；读的一方忽略不认识的字段。版本 2 用 `vendors` 记录特性仓库。
- `build.json` 记 `vendors`：构建索引里每个有特性的仓库一行，lunar 的在前，其余按 `lunar.toml` 书写条目的顺序，选中的特性一个都不来自它的仓库也有一行。每行有 `id`（`lunar.toml` 里的条目 ID）、`repo`（URL）、`commit`、`dirty`、`path`、`head`：读锁定提交的有 `commit`，锁行有 `tag` 时还有 `tag`；读工作树的有 `path`、`head` 和 `dirty = true`；其余为 `null`。不放置 vendor 的构建没有行。`features` 的每一项记 `repository`，也就是特性所在仓库的条目 ID。
- `build.json` 记 `toolchain = { origin, tools, host, pinned }`：预编译包是 `origin = "lock"`；系统工具链是 `"system"`，加 `tools`（每个链上的程序的 `name`、`component`、`path`、`version`：`--version` 那一行，LLVM 程序是 `LLVM X.Y.Z`）、`host`（宿主替身，记 `--version` 第一行）和 `pinned`（钉住的 `component`、`version`，clang 还有 `llvm` 版本）。系统工具链的构建 `toolchains` 为空，`toolchain_hash` 是系统哈希。
- `build.json` 记 `trust`：这次构建可能用到、需要信任的来源，每个一次，写成 `{ kind, url, from }`，URL 照原样：vendor、external 和机型数据仓、项目提供时这次构建自己的源、用到的工具链仓库、`[ak3] repo`、`[qemu] busybox_url`，以及暂存的每个有特性仓库的插件（写成 `{ kind = "plugin", url, from, name, permission }`，各记在自己的仓库下：`from` 是 `vendor:<条目 ID>`、URL 是这个条目的，lunar 的和别的仓库一样；是 `lunar.lock` 给这个仓库锁定的（命令读一次的那份锁），给了 `--vendor-dir` 的仓库是它工作树里 `vendor.toml` 声明的，去掉项目的插件覆盖掉的。这些插件在暂存仓库时、构建开始前读一次，只经目录读，链接或特殊文件记成警告，构建期间改工作树不影响记录。不暂存 vendor 的构建，比如基线，不记插件），各自在自己的角色里是 lunar 默认地址的除外（[来源信任](../spec/trust.md#buildjson-里的记录)）。构建只用 lunar 默认地址时为空。`build.json` 还记 `stock`：原厂模块检查跑没跑、对着哪个锁定的模块集（[机型数据仓](../spec/devices.md#原厂模块检查的状态)）。基线构建没有这一项。
- 没有特性的 vendor 的插件只有真正参与了这次构建才算构建输入：它的钩子跑了，或者 profile 的某一层写了它的键（SoC、OEM、board 各层和 profile 链上的每个 profile）。这时 `trust` 列出这些插件，也列出那个 vendor 的 vendor 行，和有特性的 vendor 一样。没有参与的插件不列。什么特性都没选的构建也照记跑了 `plan` 钩子或某个文件写了它的键的插件。用 `--vendor-dir` 时，没有特性的 vendor 的插件取 `lunar.lock` 锁定的那些。
- `build.json` 在 `warnings` 旁记 `suppressed`：`--allow`、`LUNAR_ALLOW` 或 `[lints]` 隐藏的发现，每个码对应它的数量（对象；没有隐藏时为空）。`warnings` 里每条是一行文字（`<码> <级别> ...`），不是对象。
- `build.json` 在 `features` 的每一项记 `active`：特性最终的 `enable` 是否开着（没有 `enable` 的特性算生效）。`lunar plugin run` 只用生效的特性满足插件的 `feature` 条目；没有 `active` 的记录来自旧版 lunar（[Requires](plugins.md#requires)）。`plugins.<名>` 下，在各钩子阶段的记录旁，`requires` 记这次构建运行了钩子、又有条目的插件判定后的 `requires`。
- `build.json` 把每个来自 vendor 的构建的扫描记在 `plugins.<插件>.scan`（`runtime`、`units`、`outside`、`gates`、插件的 `origin` 和 `revision`、所复制输入的摘要和按码统计的发现，见 [scan 阶段](plugins.md#scan-阶段)）。vendor 没有 Rust 运行时提供者时记为 `plugins.lunar.scan`，`runtime` 为 null。没有暂存 vendor 的构建（空 profile，或计划钩子什么都没选）不写扫描记录。来自 vendor 却没有它的构建，`lunar verify` 和 `lunar package` 拒绝。Rust 运行时的提供者在 `capabilities` 里记为 `rust_runtime`。
- 扫描过特性的构建，`build.json` 还在 `plugins.<插件>.inspect` 记录 inspect 阶段（`gates`、带 `image` 的 `units`、`contributors`、按单元的 `counts` 和 `pass`，以及插件的 `origin` 和 `revision`，[inspect 阶段](plugins.md#inspect-阶段)）。用 `until` 提前停止的构建没有它。scan 记录有单元而没有它的构建，`lunar verify` 和 `lunar package` 拒绝；`gates` 只有早先四个、没有 `export-records` 的构建也拒绝（重新构建）。
- 离开维护者的构建（`external = true` 的 channel、release 或 beta 的 `--version`）拒绝系统工具链，报 `toolchain.system_external`，`--plan` 也一样：发布一律用钉住的预编译包编。

## 特性接入（内建）

特性源码放在内核树之外（`lunarkernel_vendor_oss`），所有内核版本共用一份，版本差异用 `#ifdef`（差异太大时才按版本拆文件）。构建时在**宿主上、执行器挂载工作树之前**完成：

1. **取得特性源码**：默认 `git -C <本地克隆> archive --format=tar <锁定的 commit> -- <profile 里的特性目录…>` 解到 `work/<build-id>/vendor/<id>/`，每个有特性的仓库一个目录（`<id>` 是它在 `lunar.toml` 里的条目 ID，lunar 的仓库是 `lunar`）：特性、头文件目标、`include/` 和 `allow/` 目录按根命名空间各归其仓。`--vendor-dir [<id>=]<目录>` 就从这个仓库的工作树复制，`build.json` 里它在 `vendors` 的那行记 `dirty = true` 和路径，其他仓库照旧读锁定提交。锁定路径记 commit，锁行有 `tag` 时也记这个仓库的 `tag`（[vendor.md](../spec/vendor.md#lunarlock-里的-vendor-列表)）。`--bless` 在构建结束时把每个仓库的内核类型金样一次写进给它的那个工作树：要么全写，要么在没有工作树的仓库有金样要改时一个都不写（[commands.md](../spec/commands.md#lunar-build---bless)）。两种方式都**复制**，源里出现符号链接就报错。
2. **补丁**（在原版树上，先于下面的复制，所以不会和接入改动冲突）：先按构建里特性的顺序（profile 的特性、构建加入的提供方，最后是 profile 的 unsafe 键选中的特性，[Unsafe 键](plugins.md#unsafe-键)），每个特性按源 id、再按 KMI 分支查 `[patches]`。然后是 profile 的 `patches`，所以 unsafe 键选中的特性的补丁在它们之前。用 `git apply` 逐个打。任何一个失败，构建立即终止并报告补丁名。每个补丁的来源、路径和 sha256 记进 `build.json` 的 `patches`。
3. **复制**：每个内建特性的目录（不含 `manifest.toml`、`config.toml`、`build.toml`、`patches/`、`abi/` 里的 KMI 金样和说明文档 `README.md`）复制到**树根**的 `lunar/<暂存目录>/`，再把每个 Rust 根 `main.rs` 改名为 `<对象>_main.rs`（`build/manifest/objects.rs` 的 `staged_root`）：Kbuild 按根的文件名定 crate 名，两个都叫 `main.rs` 的根会撞名（`build/feature.rs` 的 `tree_dir`：暂存目录就是特性 ID，例如 `lunar/core/info/`；`lunar/Makefile` 的 `obj-y += core/info/` 一次下降多级目录，内核自己的 `drivers/Makefile` 也这样写，例如 `obj-y += char/ipmi/`，所以不生成中间目录的 Kbuild）。把计划中所有特性声明的头文件复制到内核树里。未选中的 `optional` 和 `after` 目标的 `[integrate] headers` 也装进树里，使用方可以按 vendor 仓的 `STYLE.md` 无条件包含这些头文件。未选中目标的头文件路径已有头文件装入时跳过。vendor 仓顶层有 `include/` 时（所有品牌的特性共用的头文件）装进内核树的 `include/`，源码写 `#include <lunar/<名字>.h>`（目标已存在就失败，不覆盖）。模块形态特性的 `.ko` 名是对象名（`core/info` 编出 `lunar_info.ko`），预期不加载的模块按它查冲突。树里已有 `lunar/` 也失败。
4. **生成** `lunar/Kconfig`：`menu "<根 vendor.toml 的 name>"` + lunar 仓库每个内建特性一行 `source "lunar/<暂存目录>/Kconfig"` + `endmenu`；其他有特性的仓库只要有这样的行，就在这个菜单里、lunar 的行之后按 `lunar.toml` 的顺序各得一个子菜单：`menu "<它根 vendor.toml 的 name>"`、它的行、`endmenu`，只构建 lunar 仓库时没有子菜单；`lunar/Makefile`：

   ```make
   subdir-ccflags-y += -DLUNAR_ANDROID_VERSION=14 -DLUNAR_KMI_GENERATION=11 -DLUNAR_OGKI=0 -DLUNAR_SOURCE_ID=\"android14-6.1\"
   obj-y += lunar_hooks/
   obj-y += lunar_info/
   ```

   字符串宏写成 `\"…\"`，Kbuild 经 shell 传给编译器后 C 里看到的是字符串字面量。`LUNAR_ANDROID_VERSION` 取源 `[kmi] branch` 的 `androidNN`。`LUNAR_KMI_GENERATION` 取源的 KMI 代（`"tree"` 时取缓存的树里的值）。`LUNAR_OGKI` 由 flavor 决定。`LUNAR_SOURCE_ID` 是源 ID。`LUNAR_PRODUCT_VERSION` 是本次构建的版本，频道构建取渲染后的频道模板（[内核版本串（uname -r）](versions.md#内核版本串uname--r)），`--version` 构建取产品版本。源 ID 和产品版本只允许 ASCII 字母、数字和 `. - _ +`。

   `LUNAR_PRODUCT_VERSION` 只传给暂存文件写到这个宏的特性，其他特性可以继续命中 ccache。内建特性在自己的 `Kbuild`（没有就是 `Makefile`）末尾追加 `subdir-ccflags-y += -DLUNAR_PRODUCT_VERSION=\"…\"`，模块形态就加到生成的 Kbuild 的 `ccflags-y` 里。内核主次版本用 `LINUX_VERSION_CODE`，特性对缺失的宏用 `#ifndef` 给缺省值。
5. **接入顶层构建**（按分支，已用 6 个 ACK 分支头的真实文件测试，`tests/fixtures/<源 id>/top/`）：
   - 根 `Kconfig` 末尾追加 `source "lunar/Kconfig"`（所有分支，`Kconfig.ext` 之后）；
   - 顶层 `Kbuild` 里有 `obj-y += kernel/` 的（6.1、6.6、6.12、6.18）：在 `Kbuild` 末尾追加 `obj-y += lunar/`；
   - 5.10、5.15 的 `Kbuild` 没有目录清单，目录清单在顶层 `Makefile` 的 `core-y += kernel/ certs/ …` 里：在这条语句（含续行）之后加一行 `core-y += lunar/`；
   - 两种布局都认不出来就报错，不猜。
6. **配置**：`make gki_defconfig` → `scripts/kconfig/merge_config.sh` 叠加片段（版本串、内建特性的 `config`、profile 的 `config`）→ `make olddefconfig` → **断言**：每个要求的选项在最终 `.config` 里都是要求的值。旧源码树（legacy）的 defconfig 里曾有 18 个早就不存在的符号，Kconfig 默默忽略了它们，这个断言就是防这个的。断言失败时，消息按片段记下的精度写出要求的值写在哪：profile `config` 里片段文件的一行给出这个文件和行号（`fragments/x.config:2`）；profile 的 `[defconfig]` 键和板级文件的 `defconfig` 值给出文件和行号，行号不知道时只给文件；profile `config = [...]` 里的 `CONFIG_` 行只给 profile 文件；features 片段的行给出 `feature <ID>`，层的 `features` 项或插件的 configure 钩子给这个特性 `config` 写的值也是这样；版本串给出 `fragment lunar-version`。

- 特性的 Kbuild 一律写 `obj-$(CONFIG_X) += x.o`，Kconfig 写 `tristate`（只能内建的特性写 `bool`）。以后改成模块只需要换构建方式，源码不动。
- 模块形态见 [模块形态](#模块形态)。
- 已知的坑（以后加特性时注意）：有的设备在 `/proc/config.gz` 里看到某些选项（例如 `IP6_NF_NAT`）时，系统的 VINTF 检查会弹"设备内部出现了问题"。第三方的绕法是改 `kernel/Makefile` 里生成 `config_data` 的规则。遇到时再评估，不预先处理。
- 没有移植 `lunar_tcp`：`tcp_brutal` 的上游 HyNetworks/tcp-brutal 是 GPL-3.0，和 GPL-2.0-only 的内核一起分发有许可证冲突；`tcp_pixie` 的出处不明。首个特性改为原创的 `lunar_info`。
- lunar 从 vendor 仓读取特性定义和源码。特性清单接受的字段见[特性定义](features.md)。

### 模块形态

profile 写 `{ name = "core/info", mode = "module" }`（特性的 `modes` 要含 `module`）。和内建共用同一份源码和定义文件：

1. **补丁和头文件**：和内建一样，先于一切应用到树上；特性自己**不**复制进树根 `lunar/`，不进 `lunar/Kconfig`、`lunar/Makefile`，也不进配置断言（`.config` 里没有它的 `CONFIG_*`）。
   - 例外：支持 module 模式的特性可在 `build.toml` 写 `[flags] module_kconfig = true`。集成时把它生成的 `Kconfig` 暂存进树，由 `lunar/Kconfig` 引入，profile 便能在 `olddefconfig` 之前设它的 `CONFIG_*`（连同前置选项）。树外模块本身照旧用自己的 Kbuild 和 preset 参数编译。
2. **Image 之后，同一个会话、同一个执行器**里：
   - 把特性目录（不含 `manifest.toml`、`config.toml`、`build.toml`、`patches/`、`abi/`、`README.md`，Rust 根同内建一样改名）复制到 `work/<build-id>/mod/<暂存目录>/`（同内建的 `tree_dir`），容器里挂载为 `/lunar/mod`（读写；宿主执行器直接用真实路径）。生成 `Kbuild` 时先把共用宏和特性用到的宏（[特性接入（内建）](#特性接入内建)）写进 `ccflags-y`，再写 `include $(src)/Makefile`（Kbuild 的优先级高于 Makefile；特性自带 `Kbuild` 时改名为 `Kbuild.feature` 再 include）。所以特性的 `Makefile` 照旧写 `obj-$(CONFIG_X) += x.o`。
   - `Module.symvers`：只编 Image 后输出目录里只有 `vmlinux.symvers`，而树外 modpost 读 `$(objtree)/Module.symvers`；没有就从 `vmlinux.symvers` 复制一份。再运行 `make … modules_prepare`（生成 `scripts/module.lds` 等；也保证 `scripts/mod/modpost`、`scripts/sign-file`、`certs/signing_key.{pem,x509}` 存在，缺了就报错）。
   - 对每个模块特性：`make -C <src> O=<out> ARCH=arm64 <make_vars> CC=<和内核构建相同> M=/lunar/mod/<暂存目录> CONFIG_X=m… KCFLAGS="<同样的前缀映射> -ffile-prefix-map=/lunar/mod/<暂存目录>=." [KBUILD_EXTRA_SYMBOLS=<前面模块的 Module.symvers>] -j<N> modules`，环境和内核构建同一份（时间戳、`SOURCE_DATE_EPOCH`、ccache 变量）。传特性生成的模块参数（`CONFIG_X=m` 之类，[特性的生成（`build/manifest/render.rs`）](features.md#特性的生成buildmanifestrenderrs)）。5.10 到 6.12 的外部模块对象文件都写在 `M=` 目录里。
   - 模块特性和它的贡献方可以提供 `abi/external-imports.symvers`。这个文件按内核 `Module.symvers` 格式记录运行时依赖的原厂模块导出。工具在构建对应的外部模块时把文件加入 `KBUILD_EXTRA_SYMBOLS`，并保存为 `modules/<module>.ko.imports.symvers` 供 KMI 检查使用。检查按消费模块声明的依赖匹配提供者，并核对导入 CRC。
   - 先 `llvm-strip --strip-debug`（工具链 clang 的 `bin/llvm-strip`），**再**用 `<out>/scripts/sign-file sha256 <out>/certs/signing_key.pem <out>/certs/signing_key.x509 <ko>` 签名（签名附在文件尾，顺序反了签名会失效）。签完核对文件尾有 `~Module signature appended~\n`。签名密钥就是这次内核构建用的那把（[构建流水线](#构建流水线) 的密钥复用保证每次相同）。
3. **收集**：已签名的 `.ko` 放进 `dist/<build-id>/modules/<模块文件名>.ko`；`build.json` 的 `modules` 数组记 `feature`、`name`、`path`、`sha256`、`size`、`vermagic`、`signed`；阶段名 `module-build`。日志：`logs/modules-prepare.log`、`module-<特性 ID>.log`（ID 里的 `/` 换成 `-`）、`module-strip-…`、`module-sign-…`。
4. **模块静态检查**（`kmi::check_dir` 里自动运行，所以 `lunar build` 和 `lunar kmi check` 都会做，结果写进 `kmi.json` 的 `modules`，见 [KMI 关卡](kmi.md#kmi-关卡)）。

   构建时在剥离调试信息之前，用固定版本的 clang 工具链中的`llvm-dwarfdump --debug-info` 检查 C/Rust 桥接签名。lunar 在特性的 `.o` 成员对象文件的副本上运行它（内建和模块形态，从不读 vmlinux 或 `.ko`），把文本交给 Rust 运行时插件的 `signature` 关卡（[inspect 阶段](plugins.md#inspect-阶段)）。下面的配对和比较由插件做，并报告每处按值传递的聚合类型，由 lunar 判定。检查时把`lunar_rust_vh_probe_<id>` 与 `lunar_rust_vh_<id>` 配对，并把 C 导出封装（包括 `_AS`别名，由本地 `lunar_rust_export_pair_<id>` 标记记录，它的 typedef `lunar_rust_export_type_<name>` 标识公开封装）与`lunar_rust_export_<id>` 配对。参数个数、返回类型、标量位宽、符号性和布尔类型、指针所指的具名结构体以及递归检查的函数指针签名都必须一致。直接调用中，C 枚举可以与位宽和符号性相同的 Rust 整数匹配，Rust 具名类型仍要求名称一致。Rust `c_void` 所指类型只在直接调用的签名中作通配，并输出提示。递归检查函数指针时按间接调用处理。DWARF 无法验证按值传递的 C 枚举的 kCFI 编码，即使 Rust 封装或枚举同名且大小相同也会拒绝，应使用 C 封装或指针。间接调用也拒绝所指类型通配，指针所指类型的种类和名称必须匹配。直接调用和嵌套回调的签名都拒绝按值传递结构体、联合体和数组，因为不支持按值传递这类聚合类型。唯一的例外是直接调用中按值传递的结构体：C 和 Rust 类型标签相同，大小正好等于 `cpumask`（8 字节）或这个特性 `by-value-aggregate` 条目给出的字节数（[allow.md](../spec/allow.md)）。特性贡献者的对象按宿主特性的条目检查。插件把这样的用法作为事实报告，lunar 按这条规则放行，或以 `kmi.signature_mismatch` 让构建失败。指向具名结构体的指针仍受支持。C 枚举封装是具名类型的明确例外，仅适用于直接调用。桥接分类依据 DIE 种类和编译单元语言，也会查看 C 变量别名的导入声明目标，所以以 `var_` 或 `pair_` 开头的导出 ID 也能正常配对。DWARF 缺失或无法映射时，构建失败并报告桥接名称。签名不匹配时，指出返回类型或从 1 开始的参数序号，包括嵌套回调的参数。回调表使用 bindgen 生成的函数原型和通用 Rust 跳板，不适用直接调用的枚举例外。无需新增 cargo 依赖。modversions/CRC 检查只描述公开的 C 封装，桥接签名检查补足这一点。日志写入`logs/signature-<feature>-<object-index>.log`。检查要求原生 ELF 对象文件带有完整的 DWARF 信息。

   参数和导出变量的存储类型在链接时单独检查。C 声明宏定义不导出的字节标记`lunar_rust_param.<id>.<type>` 或`lunar_rust_export_var.<symbol>.<type>`，其中 `<type>` 是 C 存储类型记号（`bool`、`int`、`uint`、`long`、`ulong`，参数另有 `charp`）。`lunar::export_var!` 条目的 C 存储是构建写进它的对象生成的原生导出单元里的那一行 `LUNAR_RUST_EXPORT_VAR*(type, symbol, init)`。Rust 用 `#[used]` 保留对相应标记的引用，对应它封闭的标量类型或只读 `charp` 参数访问器。由配套声明宏定义存储时，即使访问器未使用，类型不匹配也会导致 modpost/vmlinux 链接失败。带点的 asm 标号让标记处于 C 标识符命名空间之外，因此普通声明无法提供其他 ID 的标记。这些标号由宏保留。检查不追溯手写 asm 标号的来源。

不实现（以后）：刷机模块包（Magisk）、模块之间的依赖排序（现在按 profile 顺序编，前面模块的 `Module.symvers` 通过 `KBUILD_EXTRA_SYMBOLS` 给后面的）。

### 内核侧模块黑名单

加载名单里的模块时，`init_module` / `finit_module` **返回 0，但不加载模块**。名单会屏蔽已内建的同名原厂模块，以免重复导出和加载失败，也会屏蔽未使用的原厂调试和日志模块。内核补丁按构建生成的名单检查模块。

**名单由谁算**：vendor 的模块黑名单插件，不是 lunar。lunar 自己没有黑名单的键、列表和能力；插件经构建钩子（[构建钩子](plugins.md#构建钩子)）登记键、读列表、设选项。我们 vendor 的这个插件：

- 登记 `[modules]` 表：`modules.block`（模块名，只在 profile 里写）和 `modules.block_lists`（公共列表名，profile 和 soc、oem 板级文件都可写），两者都按 `append` 合并；
- 从范围内各 vendor 的数据目录 `blocklists/` 读公共列表（`blocklists/<名>.toml`，`description` 和 `modules` 都非空）；
- `plan` 时，`modules.block` 或 `modules.block_lists` 非空，或计划里有内建特性带 `[stock] replaces`（[特性（manifest.toml）的检查](features.md#特性manifesttoml的检查)）时，选上 `core/blocklist`；编成模块的特性不替换任何模块；
- `configure` 时，把 `core/blocklist` 的选项 `names` 设成排好序、`-` 写成 `_`、用 `,` 连起来的名字，并把它们连同每个名字的来源（`feature:<特性>`、`profile`、`list:<列表>`）和屏蔽模块时的内核日志行报为 `expect.modules_not_loaded`。

**lunar 检查什么**：用本次构建预期不加载的模块（所有 configure 钩子所报的并集；名字比较时 `-` 与 `_` 等同）检查：名字正好是本次构建产出的模块时报错（特性以模块形态启用时在计划阶段查，编译后再对照 `modules/*.ko` 查，失败就构建失败）；boot-only 交付的 `E-BOOT-BLOCKLIST`；关系里的原厂模块（`E-REL`）；保留字段的预检（`E-SLOT-STOCK`）；模块替换检查 N2。选项行 `CONFIG_LUNAR_CORE_BLOCKLIST_NAMES="a,b,..."` 和其他选项值一样是特性片段里的一行，并对最终配置做断言检查。profile 或板级层设了插件所设的选项时报 `config.invalid`。

**内核补丁**（`core/blocklist/patches/android14-6.1/`，按 `2025-06_r17` 生成，只改 `kernel/module/main.c`）：加一个 `#include <lunar/module_blocklist.h>`，并在 `load_module()` 里上游 `blacklisted()` 检查之后：

```c
	/* Blocked by the lunar blocklist: not an error, but nothing is loaded. */
	if (lunar_module_blocked(info->name)) {
		pr_info("lunar: module %s is blocked by the kernel blocklist\n",
			info->name);
		err = 0;
		goto free_copy;
	}
```

- 上游的 `module_blacklist=` 启动参数**保持原样**（命中仍 `-EPERM`），两边都命中时先走上游，返回 `-EPERM`。放在上游检查之后也让补丁最小、不改上游逻辑。
- `lunar_module_blocked()` 在特性的 `module_blocklist.c` 里，不导出；头文件经 `[headers]` 装进内核树，没开特性时给返回 false 的 `static inline`，所以补丁不依赖特性是否启用。
- `free_copy` 在 `err == 0` 时安全：此时已做完签名、ELF、modinfo 检查，但还没有 `struct module`，没有分配模块内存，没挂 `modules` 链表、sysfs 和通知链。`free_copy()` 只释放临时镜像（压缩模块调 `module_decompress_cleanup`，否则 `vfree(info->hdr)`）。调用者（`init_module`、`finit_module`）直接返回 `load_module()` 的结果，没有后续操作。
- KMI：只改一个文件里的静态函数和 include，不碰结构体、导出符号、vendor hook。
- 其他分支：`patches/android15-6.6/`（按 `2025-06_r39`）和 `patches/android16-6.12/` 把检查放在 `early_mod_check()` 里（那两个分支的 `load_module()` 把检查拆出去了），私有返回值 `LUNAR_MODULE_BLOCKED`，`load_module()` 遇到它把 `err` 改成 0 再 `goto free_copy`。语义和上面一致。
- 与强制加载补丁（[强制加载（unsafe 键 force_module_load）](kmi.md#强制加载unsafe-键-force_module_load)）：两个补丁都改 `load_module()`，但位置相距 30 多行，上下文不重叠。对 `2025-06_r17` 的原文件，先打哪个都能干净打上，结果文件相同。特性 `core/force_module_load` 声明了 `after = ["core/blocklist"]`，所以构建先打黑名单补丁。

**可见性**：`build.json` 在 `expect.modules_not_loaded` 下记录本次构建预期不加载的模块（`names`；`sources`，每个来源带上报它的插件；`logs`，按模块名列出预期它的插件的内核日志行，QEMU 检查读它们），并在 `plugins.<名>` 下记录每个钩子自己的记录。特性可通过 `[test].expect` 的 `modules_not_loaded` 选择器在任意路径公开这些模块名。目前 vendor 仓库的 `build_info` 提供方使用 `/sys/kernel/lunar/module_blocklist`。

vendor 的 `core/blocklist/` 提供 `android14-6.1`、`android15-6.6`、`android16-6.12` 和 `android17-6.18` 的补丁。6.12 的 `blacklisted()` 在 `early_mod_check()` 里（返回 0 表示继续加载），所以补丁给被屏蔽的情况用私有返回值 `LUNAR_MODULE_BLOCKED`，由 `load_module()` 转成 0 再走 `free_copy`。检查紧跟上游 `module_blacklist=` 之后，语义与 6.1 相同。

- 运行时行为未验证（加载调用返回 0、dmesg 里的日志、`/sys/kernel/lunar/module_blocklist` 的内容），静态检查和构建都看不到。

### 模块替换（android14-6.1）

模块替换用内嵌在内核里的替换件顶替白名单中的原厂镜像。替换件是 lunar 从源码构建的模块组的成员（[厂商模块组（`module_groups`）](#厂商模块组module_groups)）。lunar 构建并签名它们，写出压缩后的镜像。消费特性点名的 embed 插件检查它们，并写出内嵌它们的表和汇编（[embed 阶段](plugins.md#embed-阶段)）。当前的消费者是内建特性 `core/module_swap`，它的插件 `module-swap` 属于 lunar vendor。

**输入**：没有命令行入口。组来自板级层的 `module_groups`（[板级分层](boards.md)）。白名单模块集是 profile 的设备的模块集：它的 stock 对应的集（`<机型>-<stock>`），profile 没写 stock 时是设备每个 stock 文件对应的集。模块集从 `LUNAR_HOME/modules/<集>/{vendor_boot,vendor_dlkm,system_dlkm}/` 读。最多取几个集由 embed 插件限定。组支持的分支由它的 `group.toml` 指定。unsafe 键仍与模块替换冲突：有 lunar 构建的模块组时，lunar 拒绝开着 unsafe 键的 profile，因为 `force_module_load` 的 IGNORE 标志会跳过替换。

**解析**（`lunar build`、`build --plan`、`profile show`）：有 lunar 构建的模块组时，需要恰好一个选中的、在 `generated` 里声明了 blob 目录的内建特性（消费者），以及它点名的 embed 插件，且项目插件没有遮蔽它。设备要写出模块集，每个写一次。有消费者却没有这类组是错误。这些都不需要已安装的模块集或源码克隆，所以 `build --plan` 在两者都没有时也能跑。

**流程**（`build/embed.rs` 签名和记录，`build/pipeline.rs` 跑工具和插件轮次）：
1. 特性暂存之后、内核配置之前，第 1 轮：embed 插件写占位文件（空表、不含模块的汇编），lunar 创建空的 blob 目录。
2. 第一遍照常编 Image（和模块形态特性）。
3. 构建组（[厂商模块组（`module_groups`）](#厂商模块组module_groups)）。lunar 对 DDK 构建的每个产物只读一次、不跟随链接，之后一直用这些字节。
4. 签名：缺 `scripts/sign-file` 或 `certs/signing_key.{pem,x509}` 时跑 `make modules_prepare`。每个成员：去签名尾（同 6.1 `module_sig_check()` + `mod_check_sig()`：魔数、12 字节 `struct module_signature`、`sig_len` 大端，格式坏报错）→ 只写一次到 `out/lunar-embed/<名>.ko` → `llvm-strip --strip-debug` → 用本次构建的密钥和 `CONFIG_MODULE_SIG_HASH` 的哈希跑 `sign-file` → 核对签名在。所有成员都检查，问题一次列全（「N module checks failed」）：**N1** 模块 `.gnu.linkonce.this_module` 里的名字 = modinfo `name` = 成员名；**N7** vermagic 第一个空格后的部分 = 按 6.1 `include/linux/vermagic.h` 从 `.config` 算的结果（`SMP preempt mod_unload modversions aarch64`），`CONFIG_RANDSTRUCT` 开着报错。然后对每个模块 `zstd -19 --no-check -q`。
5. 第 2 轮：lunar 写 `facts.json`（[facts.json](plugins.md#factsjson)），带着签名后的模块运行消费者点名的 embed 插件。插件检查组和模块集（CRC、导入、导出、参数、原厂镜像、名字与本次构建预期不加载的模块，具体查什么是 vendor 自己的事），把每个问题报成 `errors`，并写表和汇编。之后 lunar 为插件要求的每个模块写 `<blob 目录>/<名>.ko.zst`。`core/module_swap` 的插件按名字排序渲染组和成员，`.S` 用 `.incbin __stringify(LUNAR_SWAP_BLOBS/<名>.ko.zst)`；fixdep 不跟踪 `.incbin`，特性 Makefile 另有 `blobs/*.ko.zst` 依赖。
6. 只在选了组时，第二遍 `make Image`（增量，参数同第一遍，日志 `logs/build-pass2.log`）。`certs/signing_key.x509` 的哈希在这一遍前后必须相同。每个 blob 的完整 zstd 帧都必须出现在最终的原始 `Image` 里，否则构建失败。之后的收集、KMI 检查、打包、QEMU 都用第二遍的产物。

**记录**：`build.json` 的 `embedded` 列出每个内嵌的 blob，`plugins` 记插件的记录和日志摘要（[模块组的构建记录](../spec/commands.md#模块组的构建记录)）。阶段 `embed-1`、`module-groups`、`sign`、`embed`、`build-pass2` 记进 `phases`。

### 厂商模块组（`module_groups`）

目的：让 [模块替换（android14-6.1）](#模块替换android14-61) 的替换件从开源树编出来。只在 profile 写了 `device`、板级层 `[kernel."<分支>"] module_groups` 选了 lunar 编的组时生效（[板级分层](boards.md)；脚本编的组，也就是 `built_by = scripts`，这里从不准备）。没有设备的 profile 构建不准备任何组、不拉 external（`build/mod.rs` 的 `vendor_group_jobs` 不调用 `modgroup::prepare`，单测计数）。vendor 索引照常扫到 `group.toml`，只用来认出这是组目录、不是特性。

lunar 编的组在两种地方。vendor 仓的目录（`location.vendor_dir`）和特性一样，从锁定的 vendor 提交或 `--vendor-dir` 读。`group.toml` 有 `[msm]` 的源码仓 vendor 组（`groups/demo/wifi`；`location` 写明 vendor、KMI 分支、目录和提交，见 [group.md](../spec/group.md)）从这个 vendor 的本地克隆、按 `lunar.lock` 为这个分支记下的提交读：克隆不在时报 `vendor.directory_invalid`，提交不在时报 `vendor.commit_missing`，锁里这个 vendor 的行与 url 或 ref 对不上时报 `vendor.lock_mismatch`，都点名这个 vendor。组的文件是组目录下除 `group.toml` 和 `[trees]` 目录里的文件之外的文件；`include/` 和 `crc.hwid_stub` 和 vendor 仓的组一样按这些文件解析。

**输入**：
- `lunar.toml` 的 `external`（`id`、`url`、`ref`，可选 `path`）和 `lunar.lock` 的同名表（加全长 `commit`；带注释的 tag 锁解引用后的提交）。`lunar external lock [<id>…]` 解析 ref 写锁（同一 url 和 ref 只解析一次，锁到同一个提交），`lunar external show`，`lunar external fetch [<id>…]` 浅拉锁定的 commit 到 `LUNAR_HOME/cache/external/<id>/`（裸仓库），commit 对不上时报错，不自动改锁。
- `path` 是仓库里的一个目录（多组件仓库里的一个组件）：展开时只取这个目录，作为展开目录的顶层（`git archive <commit> -- <path>` 再去掉前缀，文件时间仍是提交时间），所以组清单里的 `tree`、`externals` 不用因为源码换仓而改。带 `path` 的 external 按 url 共用一个裸仓库 `LUNAR_HOME/cache/external/@<url>/`（`@` 加去掉 `https://` 和 `.git`、小写、非 `[a-z0-9._-]` 换成 `_` 的 url；id 不能以 `@` 开头，不会撞名），同一个提交只拉一次。目录不存在或不是目录时展开报错。
- vendor 仓库的组目录（`group.toml`，`lunar vendor check` 认它。有 `group.toml` 的目录不是特性）：`id`、`description`、`branches`、`externals`、`[sources]`（树名到 external ID，可省略）、`[trees]`（树名到相对组目录的目录，从组自己的仓库在锁定提交上读取。只用于源码仓库 vendor 的组，见 [vendor.md](../spec/vendor.md#源码仓库-vendor)。一个树名只能在 `[sources]` 或 `[trees]` 之一，`[trees]` 的目录必须存在，且不能包含 `include/` 或 `crc.hwid_stub`，成员的 `tree` 和 `extra_includes.tree` 指向两者之一的树）、`[msm]`（msm 树的 external、defconfig、fragments、target、kcflags）、`member`（platform 成员用 `sources` 和 `include_dirs`）、`replaces`（必须恰好等于成员名）、`stock_providers`（组外、保持原厂、CRC 要从模块集抄的模块，现在是 `ipam`、`hwid`）、`[crc]`（ipam 的编译单元、hwid 桩）。规则见 vendor 仓库组目录的 README。源码仓的组用另一种 `group.toml` 格式，见 `docs/zh-CN/spec/group.md`，那里也对照了两种格式。
- 板级层两个组的 `id` 相同、两个组替换同名模块，或组的 `branches` 不含本次分支，都报错。在任何 msm 或 DDK 工作之前，lunar 还检查设备的每个模块集都已安装（`lunar modules extract`）、发布线与源码一致（`E-FLAVOR`）、能读出来；第一个错误就停止构建。

**流程**（`build/modgroup/`）：构建开头规划时（`modgroup::prepare`）就按锁拉好 external、读组清单，并把每个组的树合成一张表（树名到树）：`[sources]` 的树是它的 external，`[trees]` 的树是组自己仓库在锁定提交上的那个目录（和带 `path` 的 external 一样导出、缓存）。成员取树都查这张表，所以只有 `[trees]` 的组也能编；下面的编译接在 [模块替换（android14-6.1）](#模块替换android14-61) 第一遍 Image 之后、签名之前：
1. msm 树：展开锁定的 msm external，`CLANG_VERSION` 必须等于本次源的 clang；`defconfig` → `merge_config.sh` 合 fragments → `olddefconfig` → `make modules`。缓存在 `LUNAR_HOME/cache/msm/<键>/`，键 = sha256(msm commit（external 带 `path` 时加上目录）、clang 锁的 commit、执行器种类（host / container）和容器镜像（host 为空）、make 参数、`.config`)；命中就跳过。
2. 成员构建（`ddk.py` 的重写）：每个成员一个构建目录。Kconfig 用 msm `.config` + 成员 defconfig 跑 `olddefconfig syncconfig`，**成员 Kconfig 不能改内核符号**：内核 `auto.conf` 的行在成员的 `auto.conf` 里必须原样存在，msm `.config` 里 `# CONFIG_X is not set` 的符号成员也不能设成 y/m/值，否则报错。只把成员新增的 `#define CONFIG_*` 写进 `.ddk/autoconf.h`。cld 的源文件列表从 bzl 读：只认八个名字的顶层 `NAME = <字面量>`，值里有变量、调用、运算符、推导式，字典键重复，或这八个名字出现在别的顶层语句里（`+=`、`NAME[...] =`、`.extend(` 等）都报错并给行号。按依赖顺序 `make M=<pkg> modules`，直接依赖的 `Module.symvers` 和 `stock_providers` 的符号表（取第一个白名单模块集的原厂文件）进 `KBUILD_EXTRA_SYMBOLS`。ipam、hwid 的 CRC 另外从源码重算。
3. 结果写进 `logs/module-groups.json` 和 `build.json` 的 `module_groups`（每条记录有组的 `dir`，也就是组 ID；源码仓 vendor 的组另有 `vendor`、`branch` 和 `commit`）。组构建本身不拿模块去对原厂模块集检查。那些检查（成员每条导入按提供者比 CRC、没有提供者的导入、新导出名、参数、原厂 `__versions` 回放）属于消费者点名的 embed 插件，它在第 2 轮根据本次构建的 facts 和模块集运行它们，vendor 随插件说明它们。
4. 原始成员拷进 `dist/<id>/module-groups/<组>/`（给 `verify static --swap`），再签名并运行 [模块替换（android14-6.1）](#模块替换android14-61) 的 embed 阶段。

**`verify static --swap [<目录>]`**：先照常模拟一遍，再用替换件顶替同名模块模拟一遍。不给目录时用构建留下的组目录。替换件里有任何一个名字不在模块集里就报错（否则会什么都没换就通过）。判定：组内成员 0 失败、组外每个模块两遍结论相同，否则退出码 3。

## lunar 钩子

当特性在原版 GKI 的导出符号和 vendor hook 里找不到需要的挂点时，在我们自己的内核里加钩子。骨架有零个钩子，`LUNAR_HOOKS_API = 1`。

- 机制直接复用 Android vendor hook：`DECLARE_HOOK`（可挂多个处理函数）/ `DECLARE_RESTRICTED_HOOK`（只能挂一个、不能卸载），基于 tracepoint，没挂处理函数时几乎没有开销。6.18 里这套机制仍在（在 `include/trace/hooks/vendor_hooks.h` 里）。
- 命名：`lunar_vh_<子系统>_<事件>`、`lunar_rvh_<子系统>_<事件>`。
- 组成：钩子本身是特性 `lunarkernel_vendor_oss/core/hooks/`（只能内建，`config = { LUNAR_CORE_HOOKS = "y" }`，`config LUNAR_CORE_HOOKS` 是 `bool`、依赖 `ANDROID_VENDOR_HOOKS`）：
  - `include/lunar.h`：全部钩子的声明，**所有分支、所有源同一份**；`manifest.toml` 的 `[integrate] headers` 把它装进内核树的 `include/trace/hooks/lunar.h`（`TRACE_SYSTEM lunar`，`TRACE_INCLUDE_PATH trace/hooks`，和 Android 自己的钩子头一样没有整体的 include 保护）；
  - `hooks.c`：`CREATE_TRACE_POINTS` 加 `EXPORT_TRACEPOINT_SYMBOL_GPL`；
  - `patches/<源 id>/`、`patches/<分支>/`：插入调用点的补丁，按文件名顺序打，只有这部分按源码树不同。
  - 怎么追加一个钩子见 vendor 仓库的 `core/hooks/README.md`。
- 约定：钩子的名字和原型一旦发布就不改，只追加（相当于我们自己的小 KMI）；头文件里有 `LUNAR_HOOKS_API` 版本号，每次追加加一。特性用 `IS_ENABLED(CONFIG_LUNAR_CORE_HOOKS)` 和版本号做降级。
- 对 GKI KMI 的影响：只新增导出的 tracepoint 符号，调用点补丁只改 `.c`，不碰公共结构体。KMI 关卡里应该只看到"新增"，看到 CRC 变化就说明补丁越界了。
- 特性因此分两档，静态检查能自动判断（看 `.ko` 引用了哪些符号）：
  - **GKI 兼容**：只用原版导出和 vendor hook，以后做成模块能直接加载到原版内核上；
  - **需要 LunarKernel**：用了 `lunar_*` 符号，在原版内核上加载会因找不到符号而失败。

## 构建细节

### 后端：make，不用 Kleaf

- make（Kbuild）在 5.10 到 6.18 上用法一致；Kleaf 在不同分支差异大，接入树外的内建特性也麻烦。
- lunar 用 make 构建，源配置可为启用 Rust 的内核传入 make 变量。
- 冷构建在 4～8 核上约 20～25 分钟。内存峰值：6.1 约 3 GB（ThinLTO 链接单进程约 1.8 GB），6.6、6.12、6.18 约 5～6 GB。`LUNAR_HOME` 里每套工具链约 3 GB，一个源的 ccache 约 1 GB，一次构建的工作树和输出约 4 GB，用完删除。
- 构建命令（在执行器里）：`make -C /lunar/src O=/lunar/out ARCH=arm64 <make_vars> LOCALVERSION=<[内核版本串（uname -r）](versions.md#内核版本串uname--r) 后缀的后半> -j<jobs> <targets>`，外加 [固定路径、前缀映射和 ccache](#固定路径前缀映射和-ccache) 的前缀映射参数。
- LTO 按 defconfig（6.1 是 ThinLTO），不为提速改 defconfig。
- 调试信息不能为了省空间关掉：6.12 起 CRC 由 gendwarfksyms 从 DWARF 计算，关掉会改变 CRC。

### 默认只编 Image

- AK3 只需要 `Image`。KMI 关卡和模块静态检查用链接 vmlinux 时生成的 `vmlinux.symvers`（5.10、6.1 的 `scripts/Makefile.modpost` 都会生成）。
- profile 里有编成模块的特性时，不编整个内核的 `modules` 目标，只对每个模块特性做树外构建（[模块形态](#模块形态)）；profile 的 `targets` 里写了 `modules` 才编全部模块。
- 不编 GKI 自带模块（system_dlkm）：设备继续用固件里 Google 签名的那一份。

### 固定路径、前缀映射和 ccache

- 固定路径：容器里源码在 `/lunar/src`、输出在 `/lunar/out`（[隔离的构建环境](#隔离的构建环境)），再用 `-fdebug-prefix-map`、`-fmacro-prefix-map`、`-ffile-prefix-map` 把这两个前缀映射成 `.`（通过 `KCFLAGS` / `KAFLAGS` 传入；Rust 代码对应的 `--remap-path-prefix` 怎么传尚未验证）。
  - 原因：6.12 起 CRC 由 gendwarfksyms 从调试信息计算。第三方的实践经验是调试信息里的绝对路径会让 CRC 大面积对不上，厂商模块就加载不了。
  - 上面的前缀映射加固定路径，6.12 构建的 CRC 与官方 STG 全部一致。需要 `KBUILD_GENDWARFKSYMS_STABLE=1`（官方 Kleaf 构建带 gendwarfksyms 的 `--stable`，屏蔽 `ANDROID_KABI_RESERVE` 槽被占用造成的差异）。不带它时 task_struct、inode、`RUST_BINDER_LAYOUT` 等类型的 CRC 会不同。6.12 和 6.18 的源配置在 `build.make_vars` 里设置这个变量。
  - **Rust 的 crate 哈希**：官方 Kleaf 的 `kleaf/impl/kernel_env.bzl` 里有 `export RUSTC_FORCE_RUSTC_VERSION=rustc-android`（注释：让 Rust 符号名不随 rustc 版本串变化，版本串里有构建日期和提交号）。不设它时 rustc 把版本串算进 StableCrateId；设了之后 crate 哈希与原厂内核一致，原厂的 `rust_binder.ko` 才能解析 `_RNv…6kernel…` 符号。已写进 6.12 和 6.18 的源配置 `make_vars`（make 命令行变量会导出给配方）。Kleaf 还给 Rust 传 `--remap-path-prefix`（映射到 `/proc/self/cwd`），我们没传也能对上官方 CRC，不影响符号名。
  - **AutoFDO**：官方 `BUILD.bazel` 的 `kernel_aarch64` 带 `clang_autofdo_profile`（android16-6.12 是 `gki/aarch64/afdo/kernel.afdo`，android15-6.6 是 `android/gki/aarch64/afdo/kernel.afdo`，android14-6.1 没有）。gki_defconfig 本来就开着 `CONFIG_AUTOFDO_CLANG`，但不传 `CLANG_AUTOFDO_PROFILE` 时只加 `-fdebug-info-for-profiling` 等，不用剖析数据，代码和官方不同。6.12 的源配置 `make_vars` 写 `CLANG_AUTOFDO_PROFILE = "$(srctree)/gki/aarch64/afdo/kernel.afdo"`：执行器不经 shell 直接传参，`$(srctree)` 由 make 展开成源码视图路径，容器和本机执行器都适用。只影响代码生成，不影响 DWARF 类型，所以 CRC 不变。
  - 同时提高可复现性和 ccache 命中率，也让产物里不出现本机路径。`KCFLAGS` 和 `KAFLAGS` 都带 `-ffile-prefix-map=<源码视图路径>=. -ffile-prefix-map=<输出视图路径>=.`。arm64 的 32 位兼容 vDSO（`arch/arm64/kernel/vdso32/Makefile`）不用全局的 `KCFLAGS`，用自己的 `CC_COMPAT` 和 `VDSO_CFLAGS`，调试信息里的 `DW_AT_comp_dir` 会带上输出目录的绝对路径，进而改变 vDSO 的 GNU build-id（20 字节，在 Image 里）。所以环境里同时设 `CC_COMPAT="[ccache ]clang <同样两个前缀映射>"`（`CC_COMPAT ?= $(CC)` 会采用环境里的值，Makefile 再追加 `--target=arm-linux-gnueabi`）；64 位 vDSO 用 `KBUILD_CFLAGS`，已经干净。设置 `CC_COMPAT` 后 host 与容器的 Image 是否相同尚未验证。
- ccache：
  - 缓存放在 `LUNAR_HOME/cache/ccache/<源 id>/<工具链哈希前 12 位>/`（工具链哈希：这个源各组件在 `lunar.lock` 里的条目的哈希），不同源、不同工具链互不干扰，所以可以放心放宽 ccache 对编译器的检查（`CCACHE_COMPILERCHECK=content`）；
  - 编译器用 `CC="ccache clang"`（主机程序不走 ccache）。设置 `CCACHE_DIR`、`CCACHE_BASEDIR`（`/lunar`，host 是 `work/<build-id>`）、`CCACHE_NOHASHDIR=true`、`CCACHE_COMPRESS=true`，上限取 `[ccache] max_size`。`[ccache] enabled = false` 时 `CC` 不加 ccache；
  - 时间统一用 `SOURCE_DATE_EPOCH` / `KBUILD_BUILD_TIMESTAMP`，不用 `LD_PRELOAD` 伪造时间；
  - CI 里用 actions/cache 按（源，工具链）保存。
  - `[ccache] enabled = false` 时完全不用。

### 外部输入全部固定

- 补丁失败就终止，不允许 `patch ... || true` 式的静默跳过。
- 不用 `curl | bash` 运行别人的安装脚本，也不引入外部来源的特性代码；特性源码只来自 `lunarkernel_vendor_oss` 的锁定 commit（[特性接入（内建）](#特性接入内建)）。
- AK3 模板、工具链、各仓库都固定 commit 并记进锁文件（AK3 另外记内容哈希，用的时候重新校验）。

### 构建流水线

`lunar baseline <源> --tag <tag>` 和 `lunar build <profile>` 共用同一条流水线，区别只在 configure 和收尾：

1. **就绪检查**：工具链按 `lunar.lock` 找（没装就报错并提示 `lunar toolchain fetch`）；源码 tag 没拉就自动拉；基线没有就先建一份（打印提示）。
2. **prepare**：建工作树 `work/<build-id>/src`（detached，锁定的 commit）。特性的顺序是：先给 vendor 树建索引（锁定的 commit 或 `--vendor-dir`）→ 解析 profile 里的名字（ID 或别名）→ 加上它的 unsafe 键选中的特性 → 选中特性有错误就停（索引的问题加特性定义检查）→ 导出解析出的 ID，顶层 `include/` 存在时一并导出，豁免条目（根 vendor 的 `allow/` 和每个成员的 `<dir>/allow/`）存在时也导出 → 读特性说明 → 计划（插件的构建钩子从 vendor 源读各自的数据目录）。profile 构建在挂载前于宿主上删除 `[layout] protected_exports` 列出的文件（`[policy] remove_protected_exports`），记录删了什么；然后打补丁、复制特性、生成 `lunar/`、接入顶层构建（[特性接入（内建）](#特性接入内建)，阶段名 `features`），`build.json` 记录 `vendor`、`features`、`patches` 和 `integration`（接入点）。基线构建不改树。`<build-id>` 是 `<profile>-<版本>-<UTC yyyymmddThhmmss>`，基线是 `baseline-<tag>-<时间>`。
3. **configure**：`make -C <src> O=<out> ARCH=arm64 <make_vars> gki_defconfig`。profile 构建再写片段（`CONFIG_LOCALVERSION="<[内核版本串（uname -r）](versions.md#内核版本串uname--r) 后缀的前半>"`、`CONFIG_LOCALVERSION_AUTO=n`，加 profile 的 `config`：每项要么是 `CONFIG_X=y` 之类的行，要么是相对项目根的片段文件路径），用 `scripts/kconfig/merge_config.sh -m -O <out> <out>/.config <片段…>` 合并，再 `make olddefconfig`，最后**断言**每个要求的选项在最终 `.config` 里是要求的值（`=n` 等价于 `# CONFIG_X is not set`），不一致就列出清单并失败。
4. **build**：`make … -j<N> LOCALVERSION=<[内核版本串（uname -r）](versions.md#内核版本串uname--r) 后缀的后半> Image`（profile 的 `targets` 或源的 `[build] targets`；基线不设 `LOCALVERSION`）。环境变量：`KBUILD_BUILD_USER=<name>`、`KBUILD_BUILD_HOST=<name>-build`、`KBUILD_BUILD_TIMESTAMP` 和 `SOURCE_DATE_EPOCH` 取锁定 commit 的提交时间（UTC，`date` 的默认格式）、`KCFLAGS`/`KAFLAGS` 的前缀映射、ccache 变量（[固定路径、前缀映射和 ccache](#固定路径前缀映射和-ccache)）；不设 `BUILD_NUMBER`。构建前后各记一次 `ccache -s` 和 `ccache --print-stats`，命中数取差值。
5. **内存**：make 由一个小的 python3 包装器启动，记录子进程里最大的单个进程的峰值 RSS（`getrusage(RUSAGE_CHILDREN).ru_maxrss`）；容器里再读 `/sys/fs/cgroup/memory.peak`（整个容器的峰值）。没有用 GNU `time`：宿主上没有它，用 python3 就不用改镜像。make 被杀（日志里有 `Killed` / `Error 137`）且 `-j` 大于 2 时，用一半的 `-j` 重试一次并记入 `build.json` 的 `retries`。
6. **symvers**：`make Image` 之后检查 `<out>/vmlinux.symvers`；没有就再 `make modules` 改用 `Module.symvers`，`build.json` 的 `symvers_fallback` 记录发生了哪种。6.1 的 `make Image` 会生成 `vmlinux.symvers`。6a. **模块**：profile 有模块形态的特性时，在 symvers 检查之后、收集之前做树外构建、strip、签名（[模块形态](#模块形态)）。6b. **模块组**：设备选了 lunar 构建的模块组时，在模块之后：构建组、给成员签名并压缩、运行消费者的 embed 插件（第 2 轮），再增量编一遍 Image 并检查其中的 blob（[模块替换（android14-6.1）](#模块替换android14-61)）。embed 插件的第 1 轮在第 2 步末尾、特性暂存之后运行。
7. **收集**到 `dist/<build-id>/`（基线是 `cache/baselines/…`，先写暂存目录再改名）：`Image`（基线不收）、`modules/*.ko`、`System.map`、`.config`、`kernel.release`、symvers、`modules.builtin` 和 `modules.builtin.modinfo`（`make Image` 生成的就拷，名字记入 `build.json` 的 `extra_files`，供 [静态检查（主关卡）](validation.md#静态检查主关卡) 的内建重名检查用）、日志、树里的 `[kmi] stg` 文件和 `symbol_lists` 文件（目录整个复制）（放在 `kmi/tree/` 下，之后重做检查不需要源码树）、`build.json`、`kmi.json`。`build.json` 记录源 / tag / commit、工具链锁条目和哈希、profile、版本、执行器、`-j`、各阶段耗时、峰值内存、ccache 统计、Image 的 sha256、删除的文件、配置断言、签名密钥的状态、构建所用本仓库的提交。成功后删除工作树和输出目录，`--keep-work` 保留；失败时保留，用 `lunar clean --work` 清理。
8. **KMI 检查**（[KMI 关卡](kmi.md#kmi-关卡)）自动运行；失败时退出码 2。
9. **QEMU 启动检查**（只有 `lunar build` 有，基线没有；[QEMU](validation.md#qemu)）：KMI 检查和打包之后，在执行器里用 QEMU 启动新的 Image，结果写进 `build.json` 的 `qemu_boot` 并在结束摘要里打印。`--no-qemu` 或 `[qemu] boot_after_build = false` 关掉；失败时退出码 3，KMI 失败（2）优先。

**模块签名密钥**（每个密钥名一份；Kbuild 生成密钥的命令里带着 `CONFIG_MODULE_SIG_HASH`，6.1 是 `-sha1`，6.12 默认不同，命令对不上就会重新生成，所以 android16-6.12 用 `module_signing-android16-6.12`）：`certs/signing_key.pem` 是 Image 里系统证书的一部分，每次构建随机生成就无法复现 Image。第一次构建时由内核自己的规则（`openssl req … -config certs/x509.genkey`，配置取自树里的 `certs/default_x509.genkey`）在执行器里生成，构建成功后把 `signing_key.pem`、`x509.genkey` 和 Kbuild 的 `.signing_key.pem.cmd` 存进 `LUNAR_HOME/keys/<源配置 build.signing_key，缺省 module_signing>/`（权限 0600，从不放进源码树）。之后每次构建（基线也一样）在 configure 之前把三个文件放回 `<out>/certs/`，并把 `x509.genkey` 的修改时间调到比 pem 早一分钟：Kbuild 的 `if_changed` 在 pem 比 `x509.genkey` 旧、或 `.cmd` 里的命令和当前不同时会重新生成密钥，所以只复制 pem 不够。构建结束后核对 pem 的哈希没变，变了写进 `warnings`。`lunar clean` 不删密钥。
