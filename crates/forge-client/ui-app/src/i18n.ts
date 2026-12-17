/**
 * 本机构建观察台的语言契约。
 *
 * 语言状态只在这里保存；桌面和移动外壳都从同一个状态读取。DOM 翻译器只处理
 * 页面自己的短 UI 文案，日志、原始事件和命令输出所在节点会明确跳过，避免把
 * 外部诊断内容假翻译成另一种语言。
 */
export type Locale = 'zh-CN' | 'en-US'

export const LOCALE_STORAGE_KEY = 'forge.ui.locale'
export const LOCALE_EVENT = 'forge:locale-change'

const translations = {
  'list.unreachableHint': 'This is expected while daemon is unavailable; records appear automatically once it is ready.',
  'forge 构建观察台': 'forge Build Observatory',
  'forge 构建': 'forge Build',
  '最后一条事件 —': 'Last event —',
  '本机': 'Local',
  'daemon 运行中': 'daemon running',
  '· daemon 运行中': '· daemon running',
  '使用说明': 'Help',
  '看日志': 'Reading logs',
  '构建像是卡住了': 'Build appears stuck',
  '取消与清理': 'Cancel and cleanup',
  '收起使用说明': 'Close help',
  '日志默认跟着最新输出走。往上翻超过一点点就会自动暂停跟随（免得你正在看的时候被顶走），翻回底部又会自动恢复。': 'Logs follow the latest output by default. Scrolling up pauses following; returning to the bottom resumes it.',
  '全屏看日志后，按 Esc 退出全屏；如果当时有对话框开着，Esc 先关对话框，再按一次才退出全屏。': 'In fullscreen logs, press Esc to exit. If a dialog is open, Esc closes it first; press again to exit fullscreen.',
  '超过 10 分钟没有任何新事件，这条构建会被标成「疑似中断」——多半是构建进程被强杀了（这种情况连错误事件都发不出来，所以界面不会给你报错）。': 'After 10 minutes without an event, a build is marked possibly interrupted; the process may have been killed before it could report an error.',
  '这种情况不用担心记录丢了：在终端里对同一个目录跑 forge attach，就能重新接上它，继续看后续输出。': 'The record is still safe: run forge attach in the same workspace to reconnect and keep watching output.',
  '点了取消之后，徽标不会立刻变——要等 manager 确认。中间不会先显示成「已取消」再改回去。': 'After canceling, the badge changes only after the manager confirms; it will not briefly show canceled and then revert.',
  '清理只删 build.log 的正文（占地方的是它），构建记录仍然留在左栏，随时可以点开看。': 'Cleanup removes only build.log bodies; build records remain in the sidebar and can still be opened.',
  '完成通知': 'Build notifications',
  '发起构建': 'Start build',
  '本机 forge 未连接，暂时不能发起': 'Local forge is disconnected; cannot start a build right now',
  '↻ 上次命令': '↻ Last command',
  '进行中': 'In progress',
  '今日构建': "Today's builds",
  '今日成功率': "Today's success rate",
  '平均耗时': 'Average duration',
  '历史占用': 'History usage',
  '历史': 'History',
  '条': 'records',
  '清理': 'Clean up',
  '现在不能清理': 'Cannot clean up right now',
  '只删 build.log 正文，记录仍在左栏': 'Only build.log bodies are removed; records remain in the sidebar',
  '尚未开放': 'Not available yet',
  '这个目录还没有带命令的构建记录': 'This workspace has no build with a command yet',
  '上次命令': 'Last command',
  '在这个目录发起构建': 'Start a build in this workspace',
  '新构建': 'New build',
  '这台机器': 'This machine',
  'daemon 没就绪时会这样；它起来之后本页会自动出现记录，不用刷新。': 'This is expected while daemon is unavailable; records appear automatically once it is ready.',
  '观察台只读取本机': 'The observatory only reads this machine',
  '。第一次构建要在工程目录里用命令行发起，之后就能在这里重跑、发起、查看日志。': '. Start the first build from the project directory using the command line; afterward you can rerun, start, and inspect logs here.',
  '进入工程目录': 'Enter the project directory',
  '确认工程带有': 'Confirm the project has',
  '（含 project token，随仓库提交）': '(including the project token committed with the repository)',
  '发起第一次构建': 'Start the first build',
  '本页会自动出现新记录，不用刷新。': 'A new record appears here automatically; no refresh needed.',
  '发起远程构建': 'Start remote build',
  '确认发起': 'Confirm start',
  '已拉起 ✓ 等列表刷新': 'Started ✓ waiting for list refresh',
  '现在不能发起构建': 'Cannot start a build right now',
  '发起失败': 'Start failed',
  '发起失败（daemon 不可达？）': 'Start failed (daemon unreachable?)',
  '重跑失败': 'Rerun failed',
  '重跑构建': 'Rerun build',
  '用原命令在原目录重跑这次构建？': 'Rerun this build in its original workspace with the original command?',
  '已提交，新记录会出现在左栏并自动选中': 'Submitted; the new record appears selected in the sidebar',
  '已拉起重跑，新的构建会出现在左侧列表': 'Rerun started; the new build will appear in the sidebar',
  '已发起重新接上，后续输出会继续写到这条记录里': 'Reattach started; subsequent output will continue in this record',
  '已重新连上本机 forge，列表已同步': 'Reconnected to local forge; list synchronized',
  '发起': 'Start',
  '总览': 'Overview',
  '日志': 'Logs',
  '构建日志': 'Build logs',
  '实时接收中…': 'Receiving live output…',
  '过滤日志': 'Filter logs',
  'build.log 路径': 'build.log path',
  '复制本机完整 build.log 路径': 'Copy local full build.log path',
  '退出全屏（Esc 也可退出）': 'Exit fullscreen (Esc also exits)',
  '页面内全屏（Esc 退出）': 'Fullscreen in page (Esc exits)',
  '这条错误行被当前过滤条件挡住了，清空过滤后再跳。': 'This error line is hidden by the current filter; clear the filter and try again.',
  '诊断': 'Diagnostics',
  '概览': 'Overview',
  '返回': 'Back',
  '返回详情': 'Back to details',
  '原始事件流': 'Raw event stream',
  '打开时加载全量原始事件流': 'The full raw event stream loads when opened',
  '（打开时加载全量原始事件流）': '(The full raw event stream loads when opened)',
  '类型': 'Type',
  '内容': 'Content',
  '过滤内容 / 类型': 'Filter content / type',
  '过滤原始事件': 'Filter raw events',
  '统计中…': 'Counting…',
  '知道了': 'Dismiss',
  '收起': 'Collapse',
  '展开': 'Expand',
  '取消': 'Cancel',
  '确认': 'Confirm',
  '确定': 'Confirm',
  '还没有任何构建记录': 'No build records yet',
  '无记录': 'No records',
  '已复制错误摘要': 'Error summary copied',
  '已拉起，等列表刷新': 'Started; waiting for list refresh',
  'manager 未确认，可重试': 'Manager has not confirmed; retrying is possible',
  '这个浏览器不支持通知': 'This browser does not support notifications',
  '通知权限被拒绝，开关已回到关闭': 'Notification permission was denied; the switch is off again',
  '确认重跑': 'Confirm rerun',
  '确认清理': 'Confirm cleanup',
  '清理历史记录': 'Clean up history',
  '清理失败': 'Cleanup failed',
  '清理中…': 'Cleaning…',
  '释放': 'Free',
  '可释放': 'Reclaimable',
  '正在读历史占用…': 'Reading history usage…',
  '只删 build.log 正文，保留 meta 与事件——左栏不会少一行，只是那条构建看不到日志了。': 'Only build.log bodies are removed; metadata and events remain, so no sidebar record disappears.',
  '看起来还在跑的构建会被跳过': 'Builds that appear active are skipped',
  '继续等': 'Keep waiting',
  '确认操作': 'Confirm action',
  '主题': 'Theme',
  '点击切到': 'click to switch to',
  '浅色': 'Light',
  '深色': 'Dark',
  '跟随系统': 'System',
  '本机 forge 未连接，暂时不可用': 'Local forge is disconnected and temporarily unavailable',
  '还没有已知的工作目录': 'No known workspaces yet',
  '还没有已知的工作目录——先在终端里对某个工程跑一次': 'No known workspaces yet; run forge run in a project from the terminal first.',
  '正在读配置': 'Reading configuration for',
  '这个工程的': 'This project',
  '没有定义 task。命令方式仍然可用。': 'does not define any tasks. Command mode is still available.',
  '未选择构建': 'No build selected',
  '← 从左侧选择一次构建': '← Select a build from the sidebar',
  '无状态': 'No status',
  '阶段时间线': 'Stage timeline',
  '还没有阶段事件': 'No stage events yet',
  '日志尾部': 'Log tail',
  '记录被截断（truncated）': 'Record truncated',
  '产物': 'Artifacts',
  '（暂无）': '(none yet)',
  '正在进行': 'In progress',
  '最近构建': 'Recent builds',
  '状态': 'Status',
  '时间': 'Time',
  '命令 · 目录': 'Command · workspace',
  '时长': 'Duration',
  '已用': 'Elapsed',
  '查看进度': 'View progress',
  '复制': 'Copy',
  '复制路径': 'Copy path',
  '复制此页链接': 'Copy this page link',
  '已复制链接': 'Link copied',
  '已复制此页链接': 'Page link copied',
  '链接': 'Link',
  '复制完整命令': 'Copy full command',
  '点击复制绝对路径': 'Click to copy absolute path',
  '已复制路径': 'Path copied',
  '已复制': 'Copied',
  '已复制命令': 'Command copied',
  '已复制产物路径': 'Artifact path copied',
  '复制失败，请检查浏览器权限': 'Copy failed; check browser permissions',
  '点击复制完整 SHA-256': 'Click to copy full SHA-256',
  '已复制 SHA': 'SHA copied',
  '已复制完整 SHA-256': 'Full SHA-256 copied',
  '复制 SHA-256 失败，请检查浏览器权限': 'Failed to copy SHA-256; check browser permissions',
  '下载': 'Download',
  '下载产物': 'Download artifact',
  '打开目录': 'Open folder',
  '复制摘要': 'Copy summary',
  '跳到错误行': 'Jump to error',
  '查看原始输出': 'View raw output',
  '原始输出': 'Raw output',
  '原始诊断': 'Raw diagnostic',
  '没有进行中的构建': 'No builds in progress',
  '在手机终端进入项目目录后运行下面的命令，这个页面会在几秒内出现进度；': 'Run the command below after entering the project directory in a mobile terminal; progress appears here within seconds.',
  '会直接把浏览器拉到那条构建。': 'The browser will open that build directly.',
  '正在运行的构建会被要求停止；已产生的产物会被丢弃。请求发给 manager，不可撤销。': 'The running build will be asked to stop; produced artifacts will be discarded. The request is sent to the manager and cannot be undone.',
  '没有匹配过滤条件的日志行': 'No log lines match the filter',
  '这个构建还没有事件记录': 'This build has no event records',
  '没有匹配过滤条件的事件': 'No events match the filter',
  '正在加载全量原始事件流…': 'Loading the full raw event stream…',
  '加载失败': 'Load failed',
  '（无法解析的行）': '(unparseable row)',
  '重复': 'Duplicate',
  'Esc 返回': 'Esc to go back',
  '工作目录': 'Workspace',
  '项目 · 工作目录': 'Projects · Workspaces',
  '最近': 'Recent',
  '项目': 'Projects',
  '目录': 'Workspace',
  '只看': 'Showing only',
  '回到全部项目': 'Back to all projects',
  '回到总览': 'Back to overview',
  '在某个工作目录发起一次构建': 'Start a build in a workspace',
  '构建到终态时发浏览器通知（首次打开会请求权限；被拒会自动回到关闭）': 'Notify when a build finishes (permission is requested when enabled; a denial turns it back off)',
  '调整侧栏宽度': 'Adjust sidebar width',
  '方式': 'Mode',
  '命令': 'Command',
  '历史命令': 'Command history',
  '这个目录还没有跑过的命令': 'No commands have run in this workspace',
  '正在提交…': 'Submitting…',
  '发起中…': 'Starting…',
  '取消中…': 'Canceling…',
  '重跑': 'Rerun',
  '取消构建': 'Cancel build',
  '在终端重跑': 'Rerun in terminal',
  '改命令重跑': 'Rerun with edited command',
  '重跑（原命令原目录）': 'Rerun (original command and workspace)',
  '复制命令': 'Copy command',
  '先选一条命令': 'Select a command first',
  '从这里直接发起': 'Start here',
  '在终端发起构建': 'Start a build in the terminal',
  '复制到手机终端': 'Copy to mobile terminal',
  '复制到手机终端（Termux / iSH / SSH 到你的电脑）运行。构建一提交，这页几秒内出现记录并进入进度；': 'Run this in a mobile terminal (Termux / iSH / SSH to your computer). Once submitted, the build appears here within seconds.',
  '会自动打开进度链接。': 'The progress link opens automatically.',
  '取消这次构建？': 'Cancel this build?',
  '不可撤销': 'This cannot be undone',
  '全屏': 'Fullscreen',
  '退出全屏': 'Exit fullscreen',
  '跟随': 'Follow',
  '换行': 'Wrap',
  '过滤（高亮匹配）': 'Filter (highlight matches)',
  '跳到底部': 'Jump to bottom',
  '预设': 'Presets',
  '准备': 'Prepare',
  '主步骤': 'Main step',
  '步骤与产物规则由 config.toml 定义，这里不能改；要改请编辑工程里的文件。': 'Step and artifact rules come from config.toml and cannot be changed here; edit the project file instead.',
  '搜索项目 / 目录 / 命令': 'Search projects / workspaces / commands',
  '按状态筛选': 'Filter by status',
  '全部': 'All',
  '失败': 'Failed',
  '失败在': 'Failed at',
  '排队': 'Queued',
  '成功': 'Succeeded',
  '构建中': 'Building',
  '排队中': 'Queued',
  '同步中': 'Syncing',
  '提交中': 'Submitting',
  '已取消': 'Canceled',
  '疑似中断': 'Possibly interrupted',
  '结果未知': 'Unknown result',
  '未知状态': 'Unknown status',
  '已过期': 'Expired',
  '提交失败': 'Submission failed',
  '等待 manager 返回 jobId': 'Waiting for manager to return a job ID',
  '同步传输中': 'Transferring files',
  '正在准备同步': 'Preparing sync',
  '等待 runner 落盘': 'Waiting for runner to apply files',
  '正在扫描/打包': 'Scanning/packing',
  '传输已完成': 'Transfer complete',
  '已发送（不代表 runner 已应用）': 'Sent (runner may not have applied it yet)',
  '提交': 'Submit',
  '同步': 'Sync',
  '拉产物': 'Fetch artifacts',
  '环境': 'Environment',
  '事件': 'Events',
  '同步文件': 'Synced files',
  '本次耗时': 'Build duration',
  '查看原始事件流（含重复）': 'View raw event stream (including duplicates)',
  '正在读取同步清单…': 'Reading sync manifest…',
  '这次构建没有同步清单': 'This build has no sync manifest',
  '同步清单读取失败（不影响这次构建的结论）': 'Failed to read the sync manifest (the build result is unaffected)',
  '这次构建没有需要同步的文件': 'This build had no files to sync',
  '还有': 'Plus',
  '个文件未列出': 'files not listed',
  '已在本机文件管理器里打开': 'Opened in the local file manager',
  '记录': 'Record',
  '网络': 'Network',
  'runner': 'runner',
  '未分配 runner': 'Runner not assigned',
  '直连/自动选路': 'direct/automatic route',
  '路径历史已截断': 'route history truncated',
  '没有可用的 task 预设': 'No task presets available',
  '暂无进行中的构建': 'No builds in progress',
  '可重试': 'Retryable',
  '重跑不会变好': 'Retrying will not help',
  '正在重试…': 'Retrying…',
  '立即重试': 'Retry now',
  '与本机 forge 失去连接': 'Connection to local forge lost',
  '发起、取消、重跑暂时不可用。': 'Start, cancel, and rerun are temporarily unavailable.',
  '已显示的数据仍然有效；发起、取消、重跑暂时不可用。': 'Displayed data is still valid; starting, canceling, and rerunning are temporarily unavailable.',
  '复制失败': 'Copy failed',
  '加载中…': 'Loading…',
  '还没有工作目录': 'No workspaces yet',
  '在任意工程目录跑一次 forge，这里就会出现该目录的卡片。': 'Run forge once in any project directory and its workspace card appears here.',
  '没有匹配的构建': 'No matching builds',
  '还没有构建记录': 'No build records yet',
  '正在读构建记录……': 'Reading build records…',
  '正在读取构建记录…': 'Reading build records…',
  '读不到构建记录': 'Cannot read build records',
  '复制 events.ndjson 路径': 'Copy events.ndjson path',
  'events.ndjson 路径': 'events.ndjson path',
  '标出重复': 'Mark duplicates',

  // ── 网络连通性自诊断（T6，2026-09-15）─────────────────────────────────────────
  //
  // 这 8 条是**展示分类的标签**（`lib/network-check.ts` 的 `LABELS`），四种是 `Diagnosis` 的
  // 真结论、四种是"都不是结论"的兜底。**它们之间互不相同是刻意的**（`network-check.test.ts`
  // 用集合大小钉住）——把"本平台不支持"和"没能完成"说成同一句话，用户会去查一个不存在的问题。
  //
  // ⚠️ 服务端给的那句结论文案**不在这个表里、也不翻译**（英文界面同样显示中文原文）：
  // 它由 Rust 的 `format_diagnosis_message` 产出，是本仓库唯一一份；在界面上再组织一遍
  // 就长出第二种说法（§67/§㉞）。
  '全部可达': 'All reachable',
  '部分目标不可达（不下结论）': 'Some targets unreachable (no conclusion drawn)',
  '真实网络故障': 'Real network problem',
  '疑似本地网络权限未开启': 'Local Network permission looks blocked',
  '本平台不支持这项诊断': 'Not supported on this platform',
  '这项诊断没能完成': 'The check did not complete',
  '请求失败': 'Request failed',
  '响应格式无法识别': 'Unrecognized response shape',
  '网络连通性': 'Network connectivity',
  '结论': 'Conclusion',
  '涉及目标': 'Targets',
  '（无）': '(none)',
  '（未关联构建）': '(no build associated)',
  '工程目录': 'Workspace',
  '未知': 'unknown',
  // ── 排障抽屉：上报诊断报告 / 本机自检（设计稿 §11，2026-09-15）──────────────────
  //
  // 两块**互不依赖**的能力。文案分三组：抽屉本身、上报卡（含五种失败分型）、自检卡。
  //
  // ⚠️ **失败分型那 24 条不能合并**：五种的下一步动作完全不同（换网络 / 改成小包 / 等维护者
  // 清盘 / 等 manager 起来 / 让维护者发 token）。说成同一句"上传失败"会让用户照着一条错的
  // 指引去试，失败之后还怀疑是自己做错了（本仓库 §㉞ 那一族）。
  // 失败卡上的**码 chip 直接显示服务端给的稳定码**（`network` / `413` / …），不翻译——
  // 它是要贴给别人看的机器标识。
  '排障': 'Troubleshoot',
  '上报会把本机日志打包上传、给你一个编号；自检只在本机跑、什么都不上传。两件事各用各的，不用先后。':
    'Uploading packs this machine’s logs and gives you a report ID; the self-check only reads this machine and uploads nothing. They are independent — no required order.',
  '关闭（Esc）': 'Close (Esc)',
  '上报诊断报告': 'Upload diagnostic report',
  '报告挂在哪里': 'What the report is attached to',
  '挂在这条构建上': 'Attached to this build',
  '不挂构建（整机）': 'Not attached to a build (machine-wide)',
  '只能靠编号找回': 'only the report ID can find it again',
  '这次会打包 · 预估': 'Will be packed · est.',
  '上限': 'limit',
  '内部排障工具，内容不脱敏：本地路径、工程配置原样上传。':
    'Internal troubleshooting tool; contents are not redacted — local paths and project config go up as-is.',
  '当前工程没有配置 project token —— 上传接口要拿它鉴权，所以上报用不了。':
    'This workspace has no project token, and the upload endpoint authenticates with it — so uploading is unavailable.',
  '让维护者下发 token 写进工程配置后重试；自检不受影响，可以先跑自检。':
    'Ask a maintainer to issue a token into the project config, then retry. The self-check is unaffected and can run now.',
  // 没见过的阻断原因：前缀之后**原样跟服务端给的码**（不改写、不落到 no-token 的文案上）。
  '上报被阻断：': 'Uploading is blocked: ',
  '打包并上传': 'Pack and upload',
  '上传中可以取消；页面其它地方照常用。': 'You can cancel while uploading; the rest of the page keeps working.',
  '正在打包本机日志…': 'Packing local logs…',
  '正在上传到 manager…': 'Uploading to the manager…',
  '中途取消不会动本地日志。': 'Cancelling does not touch the local log.',
  '取消上传': 'Cancel upload',
  '已取消上传，本地日志没有改动': 'Upload cancelled; the local log is untouched',
  '已上传': 'Uploaded',
  '复制编号': 'Copy report ID',
  '已复制编号': 'Report ID copied',
  '复制查看命令': 'Copy view command',
  '已复制查看命令': 'View command copied',
  '再上报一份': 'Upload another',
  '把这个编号发给排查问题的人，对方用': 'Send this ID to whoever is troubleshooting; they open it with',
  '这份报告没有挂在任何 jobId 上 —— 编号是唯一能找回它的钥匙，别关掉页面前先复制走。':
    'This report is not attached to any jobId — the ID is the only key back to it. Copy it before closing the page.',
  '日志还在本机': 'The log is still on this machine at',
  '—— 上传失败不会丢内容，重试的是同一份。': ' — a failed upload loses nothing; a retry sends the same bytes.',
  '重试上传': 'Retry upload',
  '复制本地日志路径': 'Copy local log path',
  '已复制本地日志路径': 'Local log path copied',
  '日志过大，已截断前面的内容': 'log was too large; earlier content truncated',
  '这是一次仍在进行中的构建的快照': 'snapshot of a build that was still running',
  '打开': 'to open it',
  '下一步：': 'Next: ',
  // 五种失败分型（+ 两个兜底）各三条：标题 / 说明 / 下一步。
  '上传失败：连接中断': 'Upload failed: connection dropped',
  '上传失败：连接中断·说明': 'The bundle was packed, but the connection to the manager was reset mid-upload (Connection reset by peer) — common for large payloads over tunnels or relays.',
  '上传失败：连接中断·下一步': 'Try another network or retry later. A retry sends the same content — nothing is uploaded twice.',
  '被拒绝：报告太大': 'Rejected: report too large',
  '被拒绝：报告太大·说明': 'The server has a size cap for a single report, and this bundle exceeded it even after local truncation.',
  '被拒绝：报告太大·下一步': 'Run forge history gc to drop old build.log bodies, or attach the report to this specific build instead.',
  '被拒绝：服务端报告存储已满': 'Rejected: server report storage is full',
  '被拒绝：报告存储已满·说明': 'The manager’s report storage is full — this is not a problem on your machine.',
  '被拒绝：报告存储已满·下一步': 'Contact the forge maintainer to clean it up, then retry the same report.',
  '上传失败：manager 暂时不可用': 'Upload failed: manager temporarily unavailable',
  '上传失败：manager 暂时不可用·说明': 'The manager is restarting or overloaded and the reports endpoint did not take this request.',
  '上传失败：manager 暂时不可用·下一步': 'Retry in a minute or two; meanwhile you can run the local self-check to see whether this side is healthy.',
  '不能上传：这个工程没有配置 project token': 'Cannot upload: this workspace has no project token',
  '不能上传：没有 token·说明': 'The upload endpoint authenticates with the project token, and this workspace does not have one.',
  '不能上传：没有 token·下一步': 'Ask a maintainer to issue a token into the project config, then retry. The self-check needs no token and can run now.',
  '上传被服务端拒绝': 'Upload rejected by the server',
  '被服务端拒绝·说明': 'The server refused this upload for a reason this page does not recognise (raw response below).',
  '被服务端拒绝·下一步': 'Send the raw response below to a maintainer; retrying unchanged will not help.',
  '打包失败：这份报告没能生成': 'Packing failed: the report could not be produced',
  '打包失败·说明': 'The bundle failed to build on this machine, so nothing was uploaded.',
  '打包失败·下一步': 'Check the log path below is readable, then retry. Ask a maintainer if it keeps failing.',
  '上传失败': 'Upload failed',
  '未知失败·说明': 'The server reported a failure code this page does not recognise (raw response below).',
  '未知失败·下一步': 'Send the raw response below to a maintainer.',
  // 预检（`GET /api/report/preview`）失败的三档——**与上面那张上传失败表是两个阶段**，
  // 文案不能互相套用（上面那些讲的是"包已经打好了、上传走到一半"，而这里一个字节都没发）。
  '还不能打包：这台机器上没有任何客户端日志': 'Cannot pack yet: this machine has no client logs at all',
  '整机范围会自动挑最近的一份日志，而这台机器眼下没有任何一份可以打包的——常驻 daemon 自己这次运行的 session 日志会被排除在外。':
    'The machine-wide scope picks the most recent log, and this machine has none to pack right now — the daemon’s own session log for this run is excluded.',
  '先在任意工程里跑一次构建（forge run）或 forge pull 产生日志；急着给维护者一份现场的话，可以跑上面的自检并把结果复制成纯文本发过去。':
    'Run a build in any workspace (forge run) or forge pull to produce a log. If you need to hand a maintainer something now, run the self-check above and copy its plain-text results across.',
  '还不能打包：这条构建在本机没有客户端日志': 'Cannot pack yet: this build has no client log on this machine',
  '服务端只认本机这一份日志，而两处都没找到：这条构建自己工程的 .forge/logs/，以及 ~/.forge/logs/。常见原因是日志已被清理，或这次运行没跑到拿到 jobId 那一步。':
    'The server only accepts this machine’s copy, and it was found in neither place: this build’s own .forge/logs/ nor ~/.forge/logs/. Usually the log was cleaned up, or that run never got as far as a jobId.',
  '改成「不挂构建（整机）」传整机范围，或在本机重跑一次这条构建再看。':
    'Switch to “Machine-wide (no build)” to send the machine scope instead, or re-run this build here and try again.',
  '还不能打包：这次上报没能开始': 'Cannot pack yet: the upload never started',
  '上报在打包之前就停住了，原因不在本页认识的这几种里（原话见下）。此刻一个字节都没有发出去，所以这不是"上传失败"。':
    'The upload stopped before packing began, for a reason this page does not recognise (the exact wording is below). Not a single byte has been sent, so this is not an upload failure.',
  '把下面这段原话发给维护者；在原因消除之前，重试同样的输入不会变好。':
    'Send the wording below to a maintainer; retrying the same input will not help until the cause is gone.',
  // 自检卡
  '本机自检': 'Local self-check',
  '只读本机 · 不上传任何内容': 'reads this machine only · uploads nothing',
  '运行自检': 'Run self-check',
  '几秒钟跑完，结果全部摊开显示在这里，可以一键复制成纯文本。':
    'Takes a few seconds; every result is shown here and can be copied as plain text in one click.',
  '正在检查本机…': 'Checking this machine…',
  '通常 1–3 秒': 'usually 1–3 s',
  '重新运行': 'Run again',
  '复制全部结果': 'Copy all results',
  '已复制自检结果': 'Self-check results copied',
  '跑完 · 纯文本，直接贴给别人': 'done · plain text, ready to paste',
  '自检只看本机，看不到 runner 和 manager 上发生了什么；那部分要靠上报后让排查者按编号取报告。两者没有先后依赖，也可以只做其中一件。':
    'The self-check only sees this machine — what happened on the runner or manager is only visible in an uploaded report. Neither depends on the other; you can do just one.',
  'forge 版本': 'forge version',
  'daemon': 'daemon',
  'proxy': 'proxy',
  'deviceId': 'deviceId',
  '当前工程': 'Workspace',
  'manager': 'manager',
  'git': 'git',
  '~/.forge 占用': '~/.forge usage',
  '构建': 'Build',
  // 远程求助卡（docs/design/36 §9.4）
  //
  // ⚠️ **风险提示与结束原因那两句不在这个表里**，它们是**服务端给的整句**
  //（`debug_session/text.rs` 的 `risk_lines` / `end_reason_sentence`），前端原样渲染。
  // 往这里加一个同名 key 就等于造了第二份真相源——两份里漏掉一句不会有任何东西报错。
  //
  // 🔴 **上面这条的后果是具体的、今天就成立的：切到 en-US 时那两句仍然是中文**
  //（服务端只有中文一份 ⇒ `translateAny` 对它们没有可接的东西，界面中英混排）。
  // 这不是"以后再说"，是**已经如此**——所以别加一个"看起来能翻、实际翻不动的 key"，
  // 那只会让下一个人以为这块处理过了。要真翻，先决定英文版归谁：服务端按 locale 返回
  // （动 `manager/schema` + `text.rs`），或前端补一份对照表（即回到"第二份真相源"，
  // 那就必须配一条把两份钉在一起的断言，见本文件 `translateRequired` 的用法）。
  '远程求助': 'Remote help',
  '等待使用': 'Waiting to be used',
  '已连接': 'Connected',
  '配对码': 'Pairing code',
  '后过期': 'until it expires',
  '来自': 'from',
  '剩余': 'left',
  '实时': 'live',
  '事件流未连接，重连中': 'Event stream disconnected, reconnecting',
  '把下面整段发给同事': 'Send the whole block below to your colleague',
  '复制求助文本': 'Copy help text',
  '结束求助': 'End session',
  '刷新或关页面不会结束它': 'Refreshing or closing the page does not end it',
  '对方执行过的命令': 'Commands they ran',
  '还没有执行过命令': 'No commands have run yet',
  '收到一条本版本不认识的事件': 'Received an event this version does not know',
  '本版本不认识的事件': 'Event unknown to this version',
  '审计日志': 'Audit log',
  '工程目录（从构建历史里选）': 'Workspace (pick from build history)',
  '本机还没有构建记录，先在工程目录里发起一次构建。':
    'No build records on this machine yet; start a build in a workspace first.',
  '求助时长': 'Session length',
  '5 分钟': '5 minutes',
  '30 分钟': '30 minutes',
  '1 小时': '1 hour',
  '4 小时': '4 hours',
  '24 小时': '24 hours',
  '正在发起…': 'Starting…',
  '发起求助': 'Start remote help',
  '哪里不对（可选，一句话就够）': 'What is wrong? (optional, one line is enough)',
  '例：构建卡在 syncing 不动': 'e.g. the build is stuck at syncing',
  '发起之后把上面那段文本发给同事；结束求助会立刻断开对方。':
    'After starting, send the block above to your colleague. Ending the session disconnects them immediately.',
  '已请求结束求助，等对方那边的连接断开': 'Requested to end the session; waiting for the peer to disconnect',
  '更早的若干条事件已经不在缓冲区里了（命令列表仍然是全量，它来自会话快照）':
    'Some earlier events are no longer in the buffer (the command list is still complete — it comes from the session snapshot)',
  '求助已结束（服务端给的原因）': 'Session ended (reason reported by the server)',
  '求助已结束': 'The session has ended',
  '已结束': 'Ended',

  // ── APK 一键安装（docs/todo/2026-09-20-Forge-Client-UI-APK-一键安装与参数记忆.md）───
  '安装到设备': 'Install to device',
  '安装将在运行 daemon 的那台电脑上执行；下面是那台电脑能看到的 adb 设备，不是这部手机':
    'Installation runs on the computer where daemon is running; the devices below are what that computer can see via adb, not this phone',
  '安装': 'Install',
  '安装中…': 'Installing…',
  '安装失败': 'Install failed',
  '完成': 'Done',
  '列出设备失败': 'Failed to list devices',
  '正在查找已连接的设备…': 'Looking for connected devices…',
  '没有找到任何设备——检查 USB 连接与授权': 'No devices found — check the USB connection and authorization',
  '离线': 'Offline',
  '未授权（去设备上确认调试授权）': 'Unauthorized (confirm USB debugging on the device)',
  '覆盖安装（保留数据）': 'Reinstall (keep data)',
  '安装时授予全部运行时权限': 'Grant all runtime permissions on install',
  '安装成功后以 Debug 方式启动': 'Launch in debug mode after a successful install',
  '安装成功': 'Install succeeded',
  '已安装，但 Debug 启动未成功': 'Installed, but debug launch did not succeed',
  '已以 Debug 方式启动': 'Launched in debug mode',
  'Debug 启动未成功': 'Debug launch did not succeed',
  '未知原因': 'Unknown reason',
  '已安装，但保存这次的参数选择失败（下次要重新选）': 'Installed, but saving this choice of options failed (you will need to choose again next time)',
} satisfies Record<string, string>

const defaultText: Partial<Record<keyof typeof translations, string>> = {
  'list.unreachableHint': 'daemon 没就绪时会这样；它起来之后这里会自动出现，不用刷新。',
}

/** 编译期 key 类型；开放字符串通过 `raw()` 处理运行期/外部值。 */
export type I18nKey = keyof typeof translations

const patterns: Array<[RegExp, (match: RegExpMatchArray) => string]> = [
  [/^(\d+) 个构建进行中 · (\d+) 个排队$/, (m) => `${m[1]} builds in progress · ${m[2]} queued`],
  [/^主题：(.+) · 点击切到「(.+)」$/, (m) => `Theme: ${translateAny(m[1])} · click to switch to “${translateAny(m[2])}”`],
  [/^主题：(.+)$/, (m) => `Theme: ${translateAny(m[1])}`],
  [/^本机 (.+)$/, (m) => `Local ${m[1]}`],
  [/^ · daemon 运行中$/, () => ' · daemon running'],
  [/^第 (\d+) 位$/, (m) => `Position ${m[1]}`],
  [/^预计 (.+) 后开始$/, (m) => `Starts in ${m[1]}`],
  [/^排队第 (\d+) 位(?: · (.+))?$/, (m) => `Queued at position ${m[1]}${m[2] ? ` · ${m[2]}` : ''}`],
  [/^同步 (\d+)%((?: · ETA .+)?)$/, (m) => `Syncing ${m[1]}%${m[2]}`],
  [/^构建中 · (\d+) 行日志$/, (m) => `Building · ${m[1]} log lines`],
  [/^已用 (.+)$/, (m) => `Used ${m[1]}`],
  [/^上限 (.+)$/, (m) => `Limit ${m[1]}`],
  [/^(\d+) 条$/, (m) => `${m[1]} records`],
  [/^(\d+) 个项目$/, (m) => `${m[1]} projects`],
  [/^(\d+) 个工作目录$/, (m) => `${m[1]} workspaces`],
  [/^(\d+) 次成功构建$/, (m) => `${m[1]} successful builds`],
  [/^(\d+) 产物$/, (m) => `${m[1]} artifacts`],
  [/^已复制 (.+)$/, (m) => `Copied ${m[1]}`],
  [/^预计 (.+) 后开始$/, (m) => `Starts in ${m[1]}`],
  [/^将按 (\d+) 个参数执行：(.*)$/, (m) => `Will run with ${m[1]} arguments: ${m[2]}`],
  [/^这台机器$/, () => 'This machine'],
  [/^失败在「(.+)」$/, (m) => `Failed at “${m[1]}”`],
  [/^查看原始输出（(.+)）$/, (m) => `View raw output (${m[1]})`],
  [/^复制 (.+)$/, (m) => `Copy ${m[1]}`],
  [/^下载 (.+)$/, (m) => `Download ${m[1]}`],
  [/^重跑失败：(.*)$/, (m) => `Rerun failed: ${m[1]}`],
  [/^发起失败：(.*)$/, (m) => `Start failed: ${m[1]}`],
  [/^取消失败：(.*)$/, (m) => `Cancel failed: ${m[1]}`],
  [/^已复制：(.*)$/, (m) => `Copied: ${m[1]}`],
  [/^显示 (\d+)\/(\d+) 行$/, (m) => `Showing ${m[1]}/${m[2]} lines`],
  [/^(\d+) 行$/, (m) => `${m[1]} lines`],
  [/^新增 (\d+)$/, (m) => `${m[1]} new`],
  [/^无事件 (.+)$/, (m) => `No events for ${m[1]}`],
  [/^约 (.+)$/, (m) => `About ${m[1]}`],
  [/^已用 (.+) · (.+)$/, (m) => `Elapsed ${m[1]} · ${m[2]}`],
  [/^(\d+) 秒前$/, (m) => `${m[1]}s ago`],
  [/^(\d+) 分钟前$/, (m) => `${m[1]}m ago`],
  [/^(\d+) 小时前$/, (m) => `${m[1]}h ago`],
  [/^(\d+) 天前$/, (m) => `${m[1]}d ago`],
  [/^(\d+)月(\d+)日$/, (m) => `${m[1]}/${m[2]}`],
  [/^(\d+) 分 (\d+) 秒$/, (m) => `${m[1]}m ${m[2]}s`],
  [/^(\d+) 小时 (\d+) 分$/, (m) => `${m[1]}h ${m[2]}m`],
  [/^(\d+) 天 (\d+) 小时$/, (m) => `${m[1]}d ${m[2]}h`],
  [/^今天$/, () => 'Today'],
  [/^昨天$/, () => 'Yesterday'],
  [/^离线 · 数据截至 (.+)$/, (m) => `Offline · data through ${m[1]}`],
  [/^SSE 已连接 · 等待第一条记录$/, () => 'SSE connected · waiting for the first record'],
  [/^SSE 已连接 · 最后事件 刚刚$/, () => 'SSE connected · last event just now'],
  [/^最后一条事件 —$/, () => 'Last event —'],
  [/^最后一条事件 (.+)$/, (m) => `Last event ${m[1]}`],
  [/^已复制(?:：| )?(.*)$/, (m) => `Copied${m[1] ? `: ${m[1]}` : ''}`],
  [/^复制失败.*$/, () => 'Copy failed; check browser permissions'],
  [/^加载失败：(.*)$/, (m) => `Load failed: ${m[1]}`],
]

export function isLocale(value: unknown): value is Locale {
  return value === 'zh-CN' || value === 'en-US'
}

export function browserLocale(): Locale {
  if (typeof navigator === 'undefined' || /jsdom/i.test(navigator.userAgent || '')) return 'zh-CN'
  const candidates = navigator.languages?.length ? navigator.languages : [navigator.language]
  return candidates.some((value) => /^zh(?:-|$)/i.test(value || '')) ? 'zh-CN' : 'en-US'
}

export function readLocale(): Locale {
  try {
    const value = window.localStorage.getItem(LOCALE_STORAGE_KEY)
    return isLocale(value) ? value : browserLocale()
  } catch {
    return browserLocale()
  }
}

let currentLocale: Locale = 'zh-CN'
const listeners = new Set<() => void>()

export function getLocale(): Locale {
  return currentLocale
}

export function setLocale(locale: Locale): void {
  currentLocale = locale
  try {
    window.localStorage.setItem(LOCALE_STORAGE_KEY, locale)
  } catch {
    // 本次会话仍然切换，存储不可用时下次回到浏览器语言。
  }
  listeners.forEach((listener) => listener())
  if (typeof window !== 'undefined') window.dispatchEvent(new CustomEvent(LOCALE_EVENT, { detail: locale }))
}

export function subscribeLocale(listener: () => void): () => void {
  listeners.add(listener)
  return () => listeners.delete(listener)
}

export function translate(value: I18nKey, locale: Locale = currentLocale): string {
  if (locale === 'zh-CN') return defaultText[value] ?? value
  const exact = (translations as Record<string, string>)[value]
  if (exact) return exact
  return value
}

/** 运行期字符串（状态表/配置文本）仅做精确 key 查找，未知值按原值透传。 */
export function translateAny(value: string, locale: Locale = currentLocale): string {
  if (locale === 'zh-CN') return defaultText[value as I18nKey] ?? value
  return Object.hasOwn(translations, value) ? translate(value as I18nKey, locale) : value
}

export function translateRequired(value: string, locale: Locale = currentLocale): string {
  if (locale === 'zh-CN') return defaultText[value as I18nKey] ?? value
  if (!Object.hasOwn(translations, value)) throw new Error(`未登记的 UI 翻译 key: ${value}`)
  return (translations as Record<string, string>)[value]
}

/** 命令输入解析错误的显式双语出口；命令本身和服务端原始输出不经过这里。 */
export function translateInputError(value: string | null | undefined, locale: Locale = currentLocale): string | null {
  if (!value) return null
  if (locale === 'zh-CN') return value
  if (value.startsWith('命令结尾是一个反斜杠')) return 'The command ends with a backslash; add an escaped character or remove it.'
  if (value.includes('没配对的双引号')) return 'Unmatched double quote; close it or remove it.'
  if (value.includes('没配对的单引号')) return "Unmatched single quote; close it or remove it."
  return value
}
