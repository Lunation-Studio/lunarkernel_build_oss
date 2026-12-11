# 来源信任（`trust.toml`）

状态：已开始；1.0 之前。英文原文：[trust.md](../../en/spec/trust.md)，两者不一致时以英文版为准。

项目在根目录的 `trust.toml` 里列出它信任的仓库。`lunar.toml`、`lunar.lock` 和项目自己的文件写到的
每个仓库 URL 都必须在里面，lunar 的默认地址在它自己的角色里除外。加载项目的命令先核这一条再做别的
事；写 `lunar.lock` 的命令在加入或改动来源之前先问。

`lunar vendor add --global` 给用户装的插件不属于任何项目，也不在 `trust.toml` 里：由用户在终端里确认，
`global.toml` 记下确认了什么（[全局插件](../reference/plugins.md#全局插件)）。

信任决定项目点名哪些仓库。从这些仓库构建出什么，由 `lunar.lock` 里的提交钉住，所以已信任仓库换了
提交，就是一处要审查的 lock diff。vendor 的本地克隆（`vendor.local`，每个 vendor 都一样，包括按 KMI 分支锁定的）只提供锁定提交的对象：没有什么
把这个克隆和 vendor URL 绑在一起。

## 格式

```toml
# The repositories this project trusts.
schema = 1

trusted = [
  {
    features = true,
    plugins = "host",
    url = "github.com/Lunation-Studio/lunarkernel_vendor_oss",
  },

  {
    url = "git.codelinaro.org/clo/la/kernel/qcom",
  },
]
```

- `schema`：必填，`1`。
- `trusted`：每个仓库一条。`url` 必填，写成规整后的形式 `host[:port]/path`（见下文）；写完整 URL，
  例如 `https://github.com/Org/Repo.git`，是错误，消息会给出应该写成的形式。`plugins` 是这个仓库带来的
  插件最多能做的事：`none`（默认，lunar 不写出来）、`sandbox`、`network` 或 `host`，依次递增。它是
  `lunar.lock` 从这个仓库锁定的每个插件权限的上限（见[插件级别](#插件级别)）。`features = true` 允许这个
  仓库往内核构建里放代码，有特性的仓库需要它（见[有特性的仓库](#有特性的仓库)）；默认的 `false` 不写出来，
  所以没有 `features` 的文件写回去和原来一样。
- 未知键是错误。`schema` 不是 1、`url` 不是规整后的形式、档位不认识、`features` 不是 `true` 或 `false`、两条 URL 相同，同样是错误。都报
  `trust.invalid`，`at` 给出文件和行号。
- 没有 `trust.toml` 的项目什么都不信任。

lunar 写这个文件的方式和写 `lunar.lock` 一样：按 URL 排序，用 `lunar-style` 排版，开头一段简短注释。
lunar 写文件时不保留你自己加的注释。它经由 `trust.toml.new` 写入，先删掉再新建这个文件，所以不会跟着
别人放在那里的链接写。

## 接受的 URL

每个要信任的仓库 URL 必须是下面之一：

- `https://host[:port]/path`
- `ssh://[user@]host[:port]/path`
- `user@host:path`（scp 写法；路径是相对的）

带 `?`、`#`、`\`、空白、控制字符或非 ASCII 字符的 URL，`https://` 上带用户名的，路径里有空段、`.` 或 `..` 的，以及
`http://`、`git://`、`file://` 和本地路径，都在写它的地方被拒绝：`lunar.toml`、`sources/<id>.toml`
和 `toolchains.toml` 加载失败，`lunar.lock` 报 `lock.invalid`。`[ak3] repo`、`[qemu] busybox_url`、
`lunar.toml` 里 `external` 的 URL 和工具链组件仓库必须是 `https://`。git 和 curl 在 `?` 或 `#` 处
结束主机名，这样的 URL 可能看着是一个主机，实际连另一个。

URL 规整后再比较，所以 `git@github.com:Org/Repo.git`、`ssh://git@github.com/Org/Repo` 和
`https://GitHub.com/Org/Repo/` 是同一个仓库：去掉协议和用户名，host 转小写，去掉末尾的 `/` 和一个
`.git`。路径保留大小写。结果是 `host[:port]/path`，例如 `github.com/Org/Repo` 或
`example.org:2222/a/b`，也就是 `trust.toml` 里存的形式。lunar 照原样读存的形式，所以端口永远不会被
当成 scp 路径。

## 什么要信任

| 来源 | URL 写在哪 | `kind` |
| --- | --- | --- |
| vendor（有特性的仓库，或没有特性的 vendor） | `lunar.toml` 和 `lunar.lock` 的 `vendor` | `vendor` |
| 外部输入 | `lunar.toml` 和 `lunar.lock` 的 `external` | `external` |
| 机型数据仓 | `lunar.toml` 和 `lunar.lock` 的 `devices`（[devices.md](devices.md)） | `devices` |
| 项目自己的源 | `sources/<id>.toml` 里的每个 URL：`repo.url`、每个 `repo.projects.url`、`toolchain.manifest.url` | `source` |
| 工具链组件 | 项目自己的 `toolchains.toml` 里的 `component.<name>.repo`，以及 `lunar.lock` 每条 `toolchain` 的 `repo` | `toolchain` |
| AnyKernel3 | `lunar.toml` 的 `[ak3] repo` 和 `lunar.lock` 里 `[ak3]` 的 `repo` | `ak3` |
| QEMU 用的 BusyBox | `lunar.toml` 的 `[qemu] busybox_url` | `busybox` |
| vendor 的插件 | `lunar.lock` 的每条 `plugin`，URL 取 `from`（`vendor:<id>`，没有特性的 vendor 也一样）指向的 vendor 的 URL | `plugin` |
| lunar 的 build 仓 | `lunar.toml` 的 `[tool] url` 和 `lunar.lock` 里 `[lunar]` 的 `url`，不是 lunar 自己的仓时 | `tool`（`id` 为 `lunar`） |
| 索引仓库 | `lunar.toml` 的 `index`（[index.md](index.md#读取索引)） | `index`（`id` 为索引的 `name`） |

lunar 的默认地址在它自己的角色里不用信任：源模板（build 仓 `templates/project/sources/`）的 URL 用作
项目的源，模板 `templates/project/toolchains.toml` 里的工具链组件用作工具链，默认 AnyKernel3 仓库用作
`[ak3]`，默认 BusyBox URL 用作 `[qemu]`，官方索引用作索引（`lunar.toml` 不能列它）。它们跟着 `lunar.lock [lunar]` 钉住的 lunar 一起来。项目的
`sources/<id>.toml` 和 `toolchains.toml` 是它自己的文件（`lunar init` 用模板写出），里面不是这些地址的
URL 要信任。vendor、external 和机型数据仓总要信任，
哪怕用的是某个默认地址；默认地址用在别的角色里（比如拿 AnyKernel3 的 URL 当工具链仓库）也要信任。

`lunar trust list` 列出每个要信任的来源、写在哪、`trust.toml` 里有没有、它的 `plugins` 级别（条目有
`features = true` 时后面跟 `, features`），插件还列出它的 `permission`。JSON 里 `trust.toml` 的每个条目带
`features`。

lunar 的 build 仓是 `lunar tool install` 编出钉住的 lunar 所用的仓库：lock 的 `[lunar] url`（钉里没有时是 lunar 自己的），没有钉时是 `[tool] url`（fork）。lunar 自己的 build 仓不用条目。别的仓库要 `plugins = "host"`：`host` 级别也涵盖在宿主上编译和运行 lunar 的 build 仓，`lunar tool install` 和交接做的就是这件事。没有它，`lunar tool install` 以 `trust.unconfirmed` 停下，下一步是 `lunar trust add '<规整后的 url>' --plugins host`。交接每次都在启动任何东西之前重新核这个条目：条目删掉或降到 `host` 以下的 fork 不再启动，工具钉检查用 `lock.tool_mismatch` 停下命令。它也只启动记录里写的仓库就是 lock 现在钉的仓库的 lunar。

## 插件级别

vendor 在 `vendor.toml` 里列出的插件会锁进 `lunar.lock`，每个带着自己的权限（[vendor.md](vendor.md)）。
只带插件的没有特性的 vendor 也一样（[插件](../reference/plugins.md)）。vendor 必须在 `trust.toml` 里（`kind` 为 `vendor`），
它的 URL 条目的 `plugins` 级别就是这种插件最多能做的事：`sandbox` 插件要 `sandbox` 或更高，
`network` 插件要 `network` 或 `host`，`host` 插件要 `host`。默认的 `none` 不允许这个仓库的任何插件。项目的
插件（`[plugins] paths`）不需要级别：它们跟着项目本身来。`lunar plugin run --no-sandbox`
在 bubblewrap 起不来时让 `sandbox` 或 `network` 插件在宿主上跑，vendor 的插件不管权限是什么，都要它的仓级别是
`host`，且它锁定的提交在 vendor 的 `url` 的 `main` 分支上才行（此刻再核一次，见[插件来源](#插件来源)；[插件](../reference/plugins.md)）。

授予级别的地方（`lunar trust add --plugins`、`lunar trust init` 和锁变化的确认）以及 `lunar trust list` 把 `host`
显示成 `host (not isolated)`。授予 `network` 或 `host` 时还打出它意味着什么：`note: a network plugin shares the
host's network: it reaches services on the host's loopback and its abstract Unix sockets, such as an X11 display
that admits local clients`（往这样的显示发按键就等于以用户身份操作），以及 `note: a host plugin runs on the host,
not isolated`。

## 有特性的仓库

有特性的仓库往内核构建里放代码。这里指按单个提交锁定的 vendor（`lunar.toml` 里不写 `ref` 的条目）：
`lunar` vendor（有没有 `vendor.toml` 都算），或读到的那个提交里根目录 `vendor.toml` 设了 `namespace` 的
vendor。读不出种类的提交也算（`vendor.toml` 在但解析不了，或者没有克隆、克隆里没有这个提交）。
它的 C 源码和补丁进内核树，补丁能改内核的 Makefile，而 Makefile 在构建机上执行。所以它的 URL 条目除了在
`trust.toml` 里，还要有 `features = true`。没有特性的 vendor（没有 `namespace`）只带插件，不需要这个标记。
种类按仓库判断，所以下面的规则对每个有特性的仓库都成立，不只是 `lunar`。

源码仓库 vendor（写了 `ref`、按 KMI 分支锁定的条目）也不需要这个标记，虽然它的模块组会编进内核：它的种类是在
`lunar.toml` 里手写的（`ref`），不会随 `lunar vendor lock` 拿到的某个提交改变。加这样一个条目是改 `lunar.toml`，
和它信任的 URL 一起审。这个标记防的是提交能带来的变化：只带插件的仓库变成有特性的，或有特性的仓库换了 URL。

- 读 vendor。读有特性的仓库的命令，在它 `lunar.toml` 条目的 URL 没有 `features = true` 时以
  `trust.unconfirmed` 停下：为构建暂存 vendor、`lunar vendor list` 和 `lunar vendor check`（读本地克隆或
  `--vendor-dir`，后者当作 vendor `lunar` 读），为它的插件或 vendor 图读锁定的提交（`lunar vendor add`、`vendor update` 和 `vendor remove` 在取数和确认之前在那里读的声明和 `requires` 也算，`lunar` 的也算；这几处核的是 `lunar.lock` 锁定该提交时所用的 URL，`lunar.toml` 现在写的是另一个 URL 时 `at` 是 `lunar.lock: vendor <id>`。没有克隆或没有锁定提交时先报各自的错误，不要这个标记。已列的 vendor 在现有的提交上读不出种类时当作有特性的仓库。`vendor update` 不读它要挪的 vendor 的旧提交，除非那是 `lunar.toml` 仍写着该 URL 的有特性仓库（`lunar` 的只在 `lunar.lock` 有带 `scope` 的插件行时读）；`lunar.lock` 里还留着某个 vendor 的行、而 `vendor add` 或 `vendor update` 要添加这个 vendor 时，那一行的提交什么都不读。`vendor remove` 删掉的那个 vendor，被拒只是一行 `note:`），以及为核对构建的扫描记录和 inspect 记录读
  `lunar` 的克隆（`lunar package`、`lunar device verify`）。`at` 是
  `lunar.toml: vendor <id>`，消息写 `<url> puts code into the kernel build, but trust.toml has no features = true for it`，
  `next` 是 `lunar trust add '<url>' --features`。加载项目时不核这一条，因为仓库的种类写在它的文件里。
  `lunar vendor show` 仍然显示这种仓库的锁和克隆状态，但不读它的 `vendor.toml`：状态里写明 `trust.toml`
  没有这个 URL 的 `features = true`，并给出上面那条命令。
- 写 `lunar.lock`。URL 没有 `features = true` 的有特性仓库的行要确认（[什么时候写 `lunar.lock`](#什么时候写-lunarlock)），
  行有变化或 URL 缺这个标记时，它的提交要核在 URL 的 `main` 分支上（[插件来源](#插件来源)）。
- `lunar trust add <url> --features` 写这个标记。写之前，它把 `lunar.lock` 为这个 URL 上的有特性仓库锁定的
  每个提交（按单个提交锁定的 vendor；读不了 `vendor.toml` 的提交也算）按[插件来源](#插件来源)的办法核在这个
  URL 的 `main` 分支上，因为 URL 有这个标记之前写的 lock 从没核过。提交不在那里或查不了，命令以
  `trust.unconfirmed` 停下，什么都不写。核过的每个提交打一行 `note:`（"commit <c> of vendor <id> is on <url> main"）。
  lock 里没有这样的行就没什么要核。写 `trust.toml` 之前它再读一次 `lunar.lock`：这个 URL 上的行已经不是它核过的
  那些（期间别的命令写了 lock）时，以 `trust.unconfirmed` 停下，什么都不写。
- `lunar trust init` 为 `lunar.lock` 锁定的提交里是有特性仓库的写 `features = true`，前提是这些提交都核过在各自
  URL 的 `main` 分支上（[`lunar trust init`](#lunar-trust-init)）。

授予这个标记的地方，lunar 打出 `note: <url> puts code into the kernel build`。

## 什么时候核

每个加载项目的命令在核完 `lunar.lock [lunar]` 的工具钉之后，核上表每个来源都在 `trust.toml` 里。
`lunar.lock` 存在但解析不了（比如版本不支持）时，命令先以 `lock.invalid` 停下，所以不会漏掉检查。
有来源不在就以 `trust.unconfirmed` 停下：`at` 指第一个写在哪（`lunar.toml: vendor lunar`、
`lunar.lock: external qcom-msm-6.1`、`sources/<id>.toml: repo.url`），消息列出全部，`next` 给出每个的
`lunar trust add '<url>'` 命令，URL 按 shell 加了引号。锁定插件的权限超过它的仓库条目的 `plugins` 级别时，
命令同样停下（`at` 是 `lunar.lock: plugin <名>`，消息写 `permission network (from vendor:lunar) is over
plugins = "sandbox" of <url> in trust.toml`），`next` 里的命令末尾带 `--plugins <级别>`，也就是这个仓库锁定插件里
最高的权限。项目的同名插件覆盖掉的锁定插件从不运行，所以它这一行不让命令停下，下一次
`lunar vendor lock` 会删掉它（读不了 vendor 的插件时，这一行照样算）。没有跳过检查的选项，CI 里也一样核。因为
`lunar.toml` 也核，`lunar external lock` 这样的命令会在连上没人信任过的 URL 之前停下。

`lunar lock --tool` 核信任，不核工具钉（它就是写工具钉的）。`lunar trust list` 和 `lunar trust init`
核工具钉，不核信任；`lunar trust add` 两样都不核（带 `--features` 时它读 `lunar.toml`、`lunar.lock` 和本地克隆来核锁定的
提交，照样两样都不核）。它们就是用来改这个文件的。

## 什么时候写 `lunar.lock`

写 `lunar.lock` 之前，lunar 把新 lock 和磁盘上的比较（没有或解析不了的旧 lock 当空的）。比较的是
URL 在其角色里不是 lunar 默认地址的条目：`vendor` 按 ID（按 KMI 分支锁定的 vendor 按 ID 和分支，显示为
`qcom@android14-6.1`，所以新分支是一条新增），`external` 按 ID，`devices` 按规整后的 URL，项目自己的源（有
`sources/<id>.toml` 的）的 `source` 钉按 ID 和 `ref`，`toolchain` 按组件、`ref`、`subdir` 和仓库，
`[ak3]`，按名字比较的 `plugin`，以及指向 lunar 自己以外的 build 仓的 `[lunar]`。每处变化是这几种之一：新增、换提交、换 ref（`external`、`devices`、
`[ak3]` 或按分支锁定的 `vendor` 锁的 `ref` 变了，提交相同也算）、换 URL（写法不同就算；插件指换了 vendor 或仓库，或它们的 URL）、换目录
（插件从别的目录读）、换权限（插件以别的权限锁定）、删除。`[lunar]` 改指这样的仓库时有一行（种类 `tool`）：新增、换 URL、换提交，或没变但仓库的条目低于 `plugins = "host"`；它和插件一样要确认和信任，级别是 `host`。插件的权限超过它的仓库条目的 `plugins` 级别，或仓库
没有条目时，这一行也要确认。新 lock 里的每个插件都这样核：没变的插件条目超过它的仓库级别（级别后来调低了）时
也列一行，标 `!`，提交写成 `= <提交>`，所以写 lock 时不会不经确认就把它带过去。锁里的 `ref` 带控制字符是 `lock.invalid`；
列变化时 ID、ref 和 `from` 跟 URL 一样，可打印 ASCII 以外的字符转义。

插件行在另外两种情形下也要确认，这一行同时有什么别的变化（换提交、换权限，或没有变化）都一样：

- 它的提交不在它 vendor 的 URL 的 `main` 分支上，或查不了（[插件来源](#插件来源)）。
- 它的作用范围变宽：这一行的 `scope`（插件作用在其上的、别的仓库的 vendor ID，[插件的作用范围](#插件的作用范围)）里有同一个插件的上一行（来自同一个条目 `from`、同一个 vendor URL）没有批准的 vendor。上一行来源不同时当作没有 `scope`，所以批准绑在「哪个来源作用到哪个 vendor」上，换来源不继承。上一行的 `scope` 里，只有在上一个锁的提交和新锁的提交上都属于同一个 URL 的仓库的 vendor 才仍算批准过：`lunar vendor lock` 在本地克隆里按两个锁各自的提交读每个有特性仓库声明的全部 vendor（根 `vendor.toml` 和成员）以及每个没有特性的 vendor。vendor 挪到别的仓库（哪怕两个仓库都还列着）、仓库换了 URL、上一个提交读不到（或条目在那里种类读不出），都不算批准。不读提交就写的锁（比如 `lunar lock --tool`）只有在两个锁所有锁在一个提交上的 vendor 行（ID、URL、提交）都相同时才保留上一行的 `scope`，否则整个范围都算变宽。范围变小只打一行 `note:`（"no longer acts on <ids>"）；变宽的列为 "now acts on <ids>"。

有特性仓库的 `vendor` 行（种类按新 lock 记录的提交读）只要它 URL 的条目没有 `features = true` 就要确认，这一行
同时有什么别的变化都一样：新 vendor、没有特性的 vendor 变成有特性的、换 URL，或条目缺这个标记。没变的行也列一行，
标 `!`。这些行由 `lunar vendor lock`、`vendor add`、`vendor update` 和 `vendor remove` 找出，所以这几个命令写
lock 时不会不带这个标记就把有特性的仓库带过去。别的写 lock 的命令（`lunar external lock`、`lunar toolchain fetch`、
`lunar lock --tool`、写源钉的构建）不改 vendor 行，原样带过去。这四个命令让 lock 保持不变、但这样的行缺标记时，
这一行照样要过这道确认：先把它的提交核在 URL 的 `main` 分支上，再在终端里问，答 `y` 只写 `trust.toml`；没有终端
时以 `trust.unconfirmed` 停下。

`features = true` 只给这次运行核过（提交在这一行所锁的 URL 的 `main` 分支上）的行。别的行不问就拒绝
（`trust.unconfirmed`："was not checked on the main branch of its URL in this run"，重跑命令即可）。新来源和插件
级别在 `lunar.lock` 之前写进 `trust.toml`，但终端询问期间 `trust.toml` 变了时不覆盖它：命令什么都不写，以
`trust.unconfirmed` 停下（"trust.toml changed while lunar asked"，重跑命令即可），所以期间被删的条目不会回来。
`features = true` 要等 `lunar.lock` 换好之后，按那时盘上的 `trust.toml` 写（期间被删的条目不恢复，打一行
`note:` 给出加它的命令），而且只在写之前重读的 `lunar.lock` 在这个 URL 下锁的仍是核过的那些行时才写；否则不写
这个标记（"lunar.lock changed while lunar checked the commits it locks from <url> or asked about them"，重跑命令
即可）。所以 lock 写失败时，绝不会给旧 lock 的提交留下这个标记。lock 写好后标记写不进去时，命令把其余文件照写，以 `vendor.incomplete` 停下：`lunar.lock` 已写，
`trust.toml (features = true)` 没写，`next` 是 `lunar trust add '<url>' --features`，它会再核一遍锁定的提交；在那之前，
读这个 vendor 的命令都会停下。

- 没有变化：照写 lock。构建为 URL 是模板地址的源钉一个新 tag 时不问。
- 在终端里（stdin 和 stderr 都是终端，且没给 `--json`）：lunar 把变化打到 stderr，每处一行，列出
  种类、来源及其规整后的 URL、原样的 URL（可打印 ASCII 以外的字符转义）、新旧提交（7 位）、`from`、
  插件的权限（`network (upgrade from sandbox)`、`host (not isolated)`；插件的来源还写出它的目录），URL 不在
  `trust.toml` 里的标 `new source`，插件超过它的仓库级别的标 `needs plugins = "<级别>" in trust.toml`，条目缺
  `features = true` 的有特性仓库标 `puts code into the kernel build: needs features = true in trust.toml`，
  并在后面为每个这样的 URL 打一行 `<url> puts code into the kernel build`，然后问一次 `[y/N]`（例如
  `Write lunar.lock and add features = true to trust.toml? [y/N]`）。答 `y` 就写 lock，把新来源以
  `plugins = "none"`（或它锁定的插件需要的级别）加进 `trust.toml`，把已有条目的级别提到它的插件需要的级别，
  并给每个这样的有特性仓库的条目加上 `features = true`。答别的就什么都不写，以 `trust.declined` 停下。
- 没有终端（CI、云端会话、`--json`）：新增或改动的条目里有 URL 不在 `trust.toml` 的，或插件权限超过它的
  仓库级别的、或插件需要上面两种确认之一时，或有特性的仓库没有 `features = true` 时，lunar 什么都不写，以
  `trust.unconfirmed` 停下，并给出每个来源的 `lunar trust add '<url>'` 命令（插件需要时带
  `--plugins <级别>`，有特性的仓库带 `--features`）。改动的 URL
  都已信任时（比如只是某个已信任 vendor 的提交变了），lunar 每处变化往 stderr 打一行 `note:`，然后
  写 lock。lock 的 diff 在 PR 里看。

一次锁定多条的命令（`lunar toolchain fetch` 抓多个组件）只在最后写一次 lock，所以这些变化一起确认或
一起拒绝。

没有 `--yes`。没有终端时，显式的 `lunar trust` 命令本身就是确认：跑 `lunar trust add <url>`，把
`trust.toml` 的改动和 `lunar.lock` 的改动一起提交。

## `lunar trust init`

`lunar trust init` 按 `lunar trust list` 列出的来源写一个新的 `trust.toml`，文件已存在时拒绝
（`trust.exists`）。在终端里它先列出这些来源，问一次 `[y/N]`。不答 `y` 就什么都不写
（`trust.declined`）。`lunar.lock` 锁定了某仓库的插件时，这个仓库的 `plugins` 取这些插件里最高的权限；
清单的 `PLUGINS` 列写出这个级别（host 写成 `host (not isolated)`，并附上[插件级别](#插件级别)里的说明）。
在 `lunar.lock` 锁定的提交里是有特性仓库的（`lunar`，或那个提交里 `vendor.toml` 设了 `namespace` 的 vendor），
在它这个 URL 的每个这样的提交都按[插件来源](#插件来源)核过在 URL 的 `main` 分支上之后，得到 `features = true`，
并打出 `note: <url> puts code into the kernel build`（没有 `trust.toml` 的项目，它的 lock 从没过过信任检查）。
这一步要联网。提交不在那个 `main` 上、查不了（比如断网），或在锁定提交里读不出 vendor 的种类时，这个 URL 的条目
不写这个标记，并打出 `note: <url> gets no features = true: <原因>; check the repository, then run
`lunar trust add '<url>' --features``；`init` 照样写文件。写文件之前重读的 `lunar.lock` 在要得到标记的某个 URL 下
锁的已不是核过的那些行时，`init` 什么都不写，以 `trust.unconfirmed` 停下（重跑即可）。没有 lock 时没有条目得到它。没有终端或给了 `--json` 时，
跑这个命令本身就是确认：它写文件，并打印清单。

## `lunar.lock` 里的 `from`

`lunar.lock` 给每条 `vendor`、`external` 和 `devices` 加了必填的 `from`：谁声明的。取值有 `project`
（`lunar.toml`）、`vendor:<id>`（某个 vendor）和 `addon:<url>`（某个 addon，带它规整后的 URL）。
目前这几种条目 lunar 只写 `project`。每条 `plugin` 的 `from` 是 `vendor:<id>`。Lunar 只读写第 4 版：别的 `version` 在解码其他内容之前就是 `lock.invalid`，第 3 版的提示列出手改的步骤（见 [errors.md](errors.md)）。缺少必填 `from`，
以及别的取值都报 `lock.invalid`。lunar 默认地址的
条目（`source`、`toolchain`、`[ak3]`）没有 `from`。

## `build.json` 里的记录

`build.json` 记下 `trust`：这次构建可能用到、需要信任的来源，写成 `{ kind, url, from }`。用到的 vendor 的锁定插件写成
`{ kind = "plugin", url, from, name, permission }`。它们是
`lunar.toml` 列出的 vendor、external 和机型数据仓（还留在 `lunar.lock` 里、`lunar.toml` 已经删掉的
条目，以及 `lunar.toml` 已把同一 ID 改指别的仓库的 vendor、external 锁条目，都不算用到）、项目提供时这次构建自己的源、用到的工具链仓库、`[ak3] repo` 和 `[qemu] busybox_url`，
各自在其角色里是 lunar 默认地址的除外。同一种类、规整后相同的 URL（插件还要名字相同）只列一次，URL 取 `lunar.toml` 的写法
（只有 lock 写了的来源取 lock 的）。构建只用 lunar 默认地址时这个列表为空。插件取这次构建暂存的每个有特性仓库的（lunar 的和别的），
各记在自己的仓库下：`from` 是 `vendor:<条目 ID>`，URL 是这个条目的。读锁定提交的仓库是 `lunar.lock` 给它锁定的插件（命令读一次的那份锁）；
给了 `--vendor-dir` 的仓库是它工作树里 `vendor.toml` 声明的插件，权限取各自
`plugin.toml` 的（读不了的声明，或 `vendor.toml`、`plugin.toml` 要经链接才到、不是普通文件的，不列，并给出警告）。被项目插件覆盖的插件不列。
插件在暂存 vendor 时、构建开始前读一次，所以长构建期间改工作树不影响它们。不暂存 vendor 的构建（比如基线）不列插件。
索引仓库不列：构建不读它们。
没有特性的 vendor 的插件只有参与了这次构建才列：它的钩子跑了，或 profile 的某一层写了它的键（SoC、OEM、board 各层和 profile 链上的每个 profile），什么特性都没选、也不暂存 vendor 的构建也一样。这时那个 vendor 的 vendor 行也列。带 `--vendor-dir` 时取 `lunar.lock` 锁定的那些。

## 插件来源

信任一个 URL，说明不了只有本地克隆有的提交。`lunar vendor lock` 写入权限为 `network` 或 `host` 的插件行、而旧锁里没有同名、同 vendor URL、同提交、权限不低于它的行时，核对锁定的提交在 `lunar.toml` 里那个 URL 的 `main` 分支上：远端 `refs/heads/main` 等于它，或它是远端 `main` 的祖先（在新建的 bare 仓里判，git 环境是干净的，克隆里的东西伪造不了历史；git 用 `insteadOf` 改写的 URL 查不了）。在 `main` 上的只打一行 `note:`（"on <url> main"）。不在 `main` 上或查不了（比如断网）的提交要在终端确认，没有终端就以 `trust.unconfirmed` 拒绝（"commit X is not on the main branch of <url> (or could not be checked); its network or host plugins would run code that the trusted URL does not have"）。`lunar trust add` 确认不了它，只能在终端确认，或先让这个提交进入那个 `main`。`lunar plugin run --no-sandbox` 在把 vendor 的插件放到宿主上之前再核一次，核不上就拒绝，不问。

每次核对都拒绝 HTTP 重定向，不管用户的 git 配置对这个 URL 怎么写。所以会重定向的 URL（比如改过名的仓库的旧
URL）核不了，哪怕 `git clone` 能跟过去：原因写的是仓库 "could not be reached, or it redirects to another
URL"。把它重定向到的 URL 写进 `lunar.toml`，并信任那个 URL。

有特性仓库的 `vendor` 行的提交也这样核，由 `lunar vendor lock`、`vendor add`、`vendor update` 和 `vendor remove`
来做（只锁部分 vendor 时也一样）：这一行和这个 vendor 的上一行不同（新行、换提交，或同一提交换 URL），或
`trust.toml` 里它的 URL 没有 `features = true`（确认时会加上；lock 变不变都一样）时。所以 `lunar` 的提交变了，
或它的 URL 还缺这个标记时，这几个命令要联网。在 `main` 上的打那行 `note:`。不在或查不了的，即使在终端里也拒绝，报
`trust.unconfirmed`（"commit X of vendor <id> is not on the main branch of <url> (or could not be checked); a repository with features puts code into the kernel build only at a commit that its trusted URL has"），
提示先把提交推到那个 `main`。URL 已经有 `features = true` 时，提示还给出用 `--vendor-dir` 从工作树构建；没有这个
标记时工作树也会被拒，提示改为在终端里用 `lunar vendor lock` 锁一个在那个 `main` 上的提交，它会问这个标记。没变、
且 URL 有这个标记的行不再核，也不连网络。

## 插件的作用范围

vendor 插件作用在依赖它的 vendor 的 vendor 上，并选它的 vendor 所依赖的 vendor 的特性。两者都可能在别的仓库里（[插件](../reference/plugins.md#作用范围)）。`lunar.lock` 在它的 `plugin` 行的 `scope` 数组里记下这一点：插件作用在其上的、不在自己仓库里的有特性的 vendor 的 ID（它的钩子为它们运行，或它的键选它们的特性）。没有特性的 vendor 没有自己的有特性仓库，所以它的插件作用到的每个有特性的 vendor 都算；lunar 仓库或别的有特性仓库的插件算其余每个仓库的 vendor。没有 `scope` 的插件不作用在别的仓库上。只有 lunar 仓库、也没有无特性 vendor 的项目里，哪一行都没有 `scope`。锁是批准记录：改 `lunar.lock` 里的 `scope` 要像改 `trust.toml` 一样评审。`lunar vendor lock` 用锁定的提交算 `scope`，变宽时要上面说的确认；`lunar vendor check` 和 `lunar check --all` 的 `lock` 节用 `lunar.lock` 和锁定的提交（从本地克隆读，不用工作树）重新算，`scope` 不同的行，变宽变窄都报 `vendor.lock_mismatch`。锁定的提交读不到时，`lunar vendor check` 给 `N-UNCHECKED` 提示，`lock` 节标为 `unavailable`（[commands.md](commands.md#lunar-check---all)）。只有 lunar 的仓库时，不是没有特性的 vendor 的行不对照声明检查，只需 `scope` 为空。构建和 `lunar plugin list`、`show` 要求插件守它的锁行，不论插件是锁定的还是从 `--vendor-dir` 树就地读的：将作用在别的仓库的 vendor 上的插件，只有当 `lunar.lock` 有它这个名字、来自它自己条目（`from`）且在该条目 URL 下的锁行，这一行记了每个这样的 vendor，并且每个都和在 `lunar.lock` 锁定提交上一样属于同一个仓库（照上面的读法，每个命令只读一次，且只在有插件作用到别的仓库时读）时才可用。只有 lunar 的仓库时（它的 vendor 和没有特性的 vendor，没有哪个种类读不出），一个提交都不读：每个这样的 vendor 所在仓库在 `lunar.lock` 里的行，URL 必须是 `lunar.toml` 现在给它条目的 URL。`lunar.toml` 里某个仓库换了 URL 之后，这种插件一直不可用，直到 `lunar vendor lock` 把这个仓库锁到新 URL、作用范围重新确认。否则不可用（`plugin.not_locked`；钩子不运行，键不注册，所以 profile 写了它的键就以 `config.invalid` 失败，说明里带 `plugin.not_locked` 的文字）。工作树里的插件绝不沿用别的仓库同名插件的锁行。范围变小在这里没关系。和它作用的 vendor 在同一个仓库里的插件不需要确认：能改一个 vendor 的 `requires` 的人也能改它的插件代码。

## 已知局限

- 信任一个 vendor 仓库，就等于信任它的 Makefile 和脚本：它们在构建里执行。容器执行器把构建和宿主
  隔开，host 执行器不隔离。
- 信任按仓库，不按提交。已信任仓库换提交在没有终端时照样放行，所以审查时要看 `lunar.lock` 的 diff。lunar 为有特性
  的仓库写进 `lunar.lock` 的提交都核过在它 URL 的 `main` 分支上，但 URL 有了 `features = true` 之后，手改的锁行不再核
  （构建读 lock 不联网），所以这些行也要看 `lunar.lock` 的 diff。
- 源码仓库 vendor（写了 `ref` 的条目）的模块组只凭 URL 的信任进构建：它不需要 `features = true`，按分支锁定的提交
  取自本地克隆，不核在远端的任何分支上。
- 核对提交在 URL 的 `main` 分支上没有时限：远端卡住时，`lunar vendor lock`、`vendor add`、`vendor update`、
  `vendor remove`、`lunar trust add --features`、`lunar trust init` 和 `lunar plugin run --no-sandbox` 会一直等它。
- 对所核 URL 拒绝 HTTP 重定向要 git 2.31 或更新（`GIT_CONFIG_COUNT`）：更早的 git 会忽略它，这时用户配置里的
  `http.<url>.followRedirects` 照样生效。
- 40 位十六进制的 `ref` 当作提交用。GitHub 通过每个仓库的 URL 提供整个 fork 网络的提交，所以已信任
  GitHub URL 上的这种 ref 可能解析到只有某个 fork 才有的提交。
- vendor 的本地克隆提供锁定提交的对象，lunar 不核这个克隆是不是从 vendor URL 抓来的。
- `scripts/module-layer/fetch.py` 和 `scripts/check-pins.py`（只留给 build 仓自己的模块层来源，即 `scripts/module-layer/sources.toml`）单独运行，读这些来源，不核 `trust.toml`。`lunar check --all` 在信任检查之后自己核 `lunar.lock` 的钉。
- `plugins` 级别按仓库，不按插件：为一个插件提级，就允许这个仓库的每个插件做到这一级。`host` 插件不隔离地
  运行，和 host 执行器上的构建一样。
- 给 vendor 某一级信任，也就在这一级信任它的 Rust 插件的编译：`lunar plugin run` 会编译它们，构建脚本和
  过程宏按插件的隔离运行（`host` 在宿主上）。它们的 Cargo 依赖来自插件自己的 `Cargo.lock` 写的 URL。
  `lunar plugin fetch` 在网络沙箱里取。没有特性的 vendor 里有 `host` 的 Rust 插件时在宿主上取（`lunar` 的插件看它自己是不是 `host`）。信任覆盖 vendor 本身，
  不覆盖这些 URL。
- 交给钉住的 lunar 只运行 `lunar tool install` 记在项目之外、SHA-256 相符的二进制（[commands.md](commands.md#交给钉住的-lunar)）。有人不经安装放进项目 `.lunar/tool/` 的二进制从不运行。
- `lunar.lock [lunar] url` 里过时的 fork URL 会挡住 `lunar lock --tool`，它写之前先核信任。恢复办法：`lunar trust add '<url>' --plugins host`，或手工改 `lunar.lock` 里的 `[lunar] url`。
- 改 `trust.toml` 就是改安全语义，按安全改动审查。
