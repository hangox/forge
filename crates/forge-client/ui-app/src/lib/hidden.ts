/**
 * 「这条记录被隐藏了吗」+「隐藏名单里有几项」——「管理构建历史」MVP v1 的两条口径。
 *
 * 🔴 **为什么值得单独一个文件**：这条判据原先只写在 `components/Sidebar.tsx` 里（未导出），
 * 而移动端（`mobile/useMobileModel.ts`）需要**逐字相同**的那一条。两端各写一遍的结果不是
 * "多一行代码"，是**分叉**：同一台机器、同一份 `prefs.json`，电脑上隐藏掉的目录在手机上
 * 照样显示，而它**不会报任何错**（CLAUDE.md §67：同一个动作的 N 个调用点，形态必须一致）。
 *
 * 语义（设计稿 §9.1）：**隐藏项目 = 该项目下所有目录都不显示** ⇒ 项目或所在目录任一命中
 * 隐藏名单即算隐藏。键的归一化与分组用的是同一份（`UNKNOWN_*_LABEL`）。
 */
import type { Prefs } from '@/lib/api'
import { UNKNOWN_CWD_LABEL, UNKNOWN_PROJECT_LABEL } from '@/lib/route'
import type { Job } from '@/lib/types'

/** 项目或所在目录任一命中隐藏名单 ⇒ 这条记录被隐藏。 */
export function isHiddenJob(job: Job, prefs: Prefs): boolean {
  return (
    prefs.hiddenProjects.includes(job.project || UNKNOWN_PROJECT_LABEL) ||
    prefs.hiddenCwds.includes(job.cwd || UNKNOWN_CWD_LABEL)
  )
}

/**
 * 隐藏名单的项数（项目 + 目录）。
 *
 * ⚠️ 两个数**相加**成一个，是既有口径（PC 侧底栏「已隐藏 N」就是这么算的）：
 * 用户点进去要看到的是"我一共藏了几样"，拆成两个数反而要他自己加。
 * ⇒ 界面上的 N 与名单里的行数**必须等于这个函数**，否则会出现"写着 2、点进去只有 1 条"。
 */
export function hiddenCount(prefs: Prefs): number {
  return prefs.hiddenProjects.length + prefs.hiddenCwds.length
}
