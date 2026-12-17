# native wrapper catalog 模板

本目录是 macOS native runner 的 **wrapper catalog 部署物模板**——即 `crates/forge-runner/src/native/catalog.rs`
在运行时按 `[native].catalog_dir` 扫描的 `<target>.sh` 脚本。脚本本身自含 xcodebuild 命令，runner 只做
sha256 登记 + 执行时作为 `argv[0]` 传入（受 executor 白名单约束）；client 只提交具名 target，**绝不能在
wire 里覆盖任何 flag**（设计意图见 `docs/design/18-iOS远程构建实施与验证计划.md` §4.5/§4.6）。

## 为什么脚本必须入库

这些脚本承载了本仓库代码里 **不存在** 的构建知识——尤其是 arm64 模拟器路径里的 `\$(inherited)` 转义：如果
直接写 `"LIBRARY_SEARCH_PATHS=... \$(inherited)"` 里不转义，bash 会把 `$(inherited)` 当命令替换展开，
Pods 的 LIBRARY_SEARCH_PATHS 被整段覆盖，链接期报 `ld: library not found for -lCCCoreBizLib`（exit 65）。
这类修复只活在某一台 runner 的文件系统上时，下一次按 commit 范围重建机器就会静默回退——构建失败，且
不会在部署/代码审查/类型检查任何一层报错，直到有人真实提交一次构建才发现。

## target → 文件名映射（契约）

`NativeTarget::as_str()`（`crates/forge-runner/src/exec/native_plan.rs`）定义目录扫描全集。文件名必须
**逐字等于** `<as_str>.sh`：名字写错（比如 `ios.device_build.sh`）时 `NativeCatalog::load` 只是"不注册它"，
机器上文件确实在、内容也对，但 runner 永远不报这个 target——**部署错一个下划线，现象跟"还没写"一模一样**。
守卫：`cargo test -p forge-runner native::catalog` 会检查本目录每个 `*.sh` 都能对上某个 target 名。

| target（as_str） | 文件 | 说明 |
|---|---|---|
| `ios.preflight` | `ios.preflight.sh` | 只检查工具链不构建，但必须向 `$FORGE_OUTPUT_DIR` 写出一份 `preflight-report.txt`（manager 对 succeeded 终态强制要求 manifest） |
| `ios.simulator-build` | `ios.simulator-build.sh` | 无签名模拟器构建，架构跟随 `$FORGE_SIMULATOR_HOST_ARCH`（arm64/x86_64），产物 `ditto` 到 `$FORGE_OUTPUT_DIR`。§7.2 运行前断言的 helper 从 unsigned 那份 **source** 来（见下） |
| `ios.unsigned-device-build` | `ios.unsigned-device-build.sh` | 无签名真机 SDK（iphoneos/arm64）构建，产物 `.app` **不可安装**，只验证编译链路。**同时是另外两个 wrapper 的共享载体**：device 委托它、simulator source 它的断言 helper |
| `ios.device-build` | `ios.device-build.sh` | 签名真机构建（自动签名 + Team `5DUBUKB7F2`），产物可装真机。**当前无任何一台 runner 装了签名身份**，注册得上、构建必在签名阶段失败 |

`ios.device-build.sh` 里**没有 xcodebuild**：§7.2 规定它与 unsigned 版共享同一套编译参数、签名 flag
是唯一差异，所以它只设 `IOS_DEVICE_SIGNING_MODE=on` 再委托给同目录的 unsigned 脚本。委托而不是各抄一份
的理由（以及为什么"抽一个不注册的 `_common.sh`"是错的）写在两个脚本的文件头注释里。

### 三个 wrapper 之间的依赖（改任何一个之前先看这段）

```
ios.unsigned-device-build.sh   ← 载体：§7.2 断言 helper + 真机编译基线
        ▲ exec（签名开关 on）        ▲ . (source，只取函数)
        │                            │
ios.device-build.sh         ios.simulator-build.sh
```

载体靠文件末尾 `if [ "${BASH_SOURCE[0]}" = "$0" ]` 分岔：被直接执行时跑自己的构建，被 source 时只留下
`forge_*` 函数。⚠️ 因此**顶层新增语句会污染 source 方**——执行体一律放进那个函数里。

🔴 **代价是文件间耦合**：`ios.simulator-build.sh` 现在要求载体脚本同在 `catalog_dir`。缺文件时它会
当场报错并指名要放哪个，不会静默退回"没有前置断言"的旧形态。手工往机器上拷单个 wrapper 的习惯
现在会撞这个（`deploy-macos-native/init.sh` 用通配部署，正常路径不缺）。

⚠️ 为什么共享 helper 必须发生在**已注册 wrapper 之间**：catalog 修订号只覆盖被认领的 `<target>.sh`。
抽进 `_common.sh` 的话改它不动任何 digest，factsHash 不变、manager 看不出漂移——正是这类系统最难的
失效形状（错了但什么都不响）。

`ios.archive` / `ios.export-development` 尚未实现（产物是 `.ipa` + dSYM，且要先接 §7.3 的 signer/broker
链路），目录里没有对应脚本时 runner 不会注册它们（`NativeCatalog::load` 只报告存在的 target，缺失即"不支持"，见 catalog.rs 注释）。

## 部署到 runner 机器

1. 正常路径是跑部署脚本：`crates/forge-runner/deploy-macos-native/init.sh` 会把本目录**全部** `*.sh`
   拷进 `$FORGE_HOME/catalog` 并 `chmod +x`。手工拷的话：

   ```bash
   mkdir -p ~/forge-native/catalog
   cp crates/forge-runner/catalog-templates/*.sh ~/forge-native/catalog/
   chmod +x ~/forge-native/catalog/*.sh
   ```

   🔴 **`chmod +x` 不是可省的一步**：模板在库里是 644，`cp` 之后仍然是 644；而 `NativeCatalog::load`
   只用 `is_file()` 判断——**没有执行位照样注册成功、照样被派活**，直到 runner `spawn` 它时才
   `EACCES`。也就是说漏这一步的现象是"机器在线、target 支持、job 却全挂"，不是"它不在列表里"。

2. `runner.toml` 里 `[native].catalog_dir` 指向该目录：

   ```toml
   [native]
   catalog_dir = "/Users/<user>/forge-native/catalog"
   canary_execution = true
   ```

3. 重启 runner。启动日志会出现 `注册 native wrapper`（含各 target 的 digest）；manager 侧该 runner 的
   factsHash 也会带上 wrapper digest 与 catalog revision（内容一变 facts 即漂移，见 catalog.rs 的
   revision 定义）。

## 机器特定路径

`ios.simulator-build.sh` 与 `ios.unsigned-device-build.sh` 里的 `root=/Users/forge-builder/ios-build/a/b/c/d/acme-app`
是**网易 Mac 当前的源码落点**，换机器时必须改成那台机器的真实路径。模板保留这份已实测生效的值作为参考，
不是"改了也不用改"的默认值。

⚠️ **这两份的 `root` 必须一致**：`ios.device-build.sh` 委托的是 unsigned 那份，所以真机链路的源码落点
只看 unsigned；改了 simulator 的路径而忘了 unsigned，会出现"模拟器能建、真机建的是另一份代码"。

## 验收的两层结构（§7.2「各变体统一验收」）

**三个 wrapper 现在都有运行前断言**：回读 `PLATFORM_NAME` / `SDK_NAME` / `EFFECTIVE_PLATFORM_NAME` /
`ARCHS` / `BUILD_DIR` + 签名 flag，不符直接放弃构建；**运行后**才验产物（`lipo` 切片、`codesign`、
`embedded.provisionprofile`）。两层各挡一半：设置对但产物被后面步骤改坏、产物看着对但构建走错 SDK，
都只有一层能响。断言与 build 复用同一个参数数组，因此"断言测的是另一次构建"在结构上不成立。

helper 只有一份（载体脚本里的 `forge_expect_*`）：simulator source 它，因此两个 target 测的是同一套
逻辑，不会一份改过、另一份还旧。多 target 取值不一致时诊断会**连块名一起列出**（`块 <TAB> 取值` 逐行），
否则"取值有 2 种"这句话会把排查退化成"不知道被哪块卡住"。

⚠️ 这些断言目前**只被 stub 验证过**（stub 能任意伪造回读值），真实工程回读出什么形状没验过。
最可能需要放宽的是 `ARCHS`：若真机切片实际报成 `arm64 arm64e` 这类多 arch 串，应改成
"包含 arm64 且不含 x86_64"，**而不是删掉这条断言**；⚠️ 放宽时必须同时保留一条反证——伪造
`ARCHS=x86_64 arm64` 仍要失败，否则"包含 arm64"会被多架构串静默放过。

## 尚未验证的部分（写这里，不要当成已跑通）

| 项 | 状态 |
|---|---|
| `ios.simulator-build` | 🔴 **本轮被改过结构，而它是唯一在生产里真跑通过的脚本**。已证的：改造前后 `build` 调用的 argv **逐 token 相同**（stub 捕获 old/new 各两个分支对比）、两个架构正例 exit 0、ARCHS 错配时**build 没被调用**。未证的：真实工程上重跑一次。⇒ 部署它之前请当成"有回归风险的改动"，不要当"只是加了断言" |
| `ios.unsigned-device-build` | **未在真机构建过**。参数按 §7.2 与已跑通的 simulator 路径推导；本机没有 acme-app 源码工程，跑不了。首次真跑要看的三件事：Pods 是否需要真机版 `LIBRARY_SEARCH_PATHS` 覆盖、`None of the architectures in ARCHS (arm64) are valid` 是否复发、真实 `-showBuildSettings` 回读值是否落进上面那组断言 |
| `ios.device-build` | **短期必然失败**，且是预期的：两台候选 runner（runner-mac-1/5）上 `security find-identity -v -p codesigning` 是 0 个身份、无团队 Profile。证书与 Profile 的预置走 §7.3 的签名 inventory，不在 wrapper 层解决 |
| bundle id 归属 | **未断言**（只打印）。期望值属于目标工程，写死猜值会误杀正当构建。真机验收单上请明写"未断言"，不要留空 |
